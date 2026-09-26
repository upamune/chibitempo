import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { createServer, type IncomingMessage } from 'node:http';
import type { AddressInfo } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { MessageChannel } from 'node:worker_threads';
import { describe, expect, it } from 'vitest';
import { Client, defineWorkflow, Worker } from '../../src/index.js';
import { EventLoopDelayMonitor, HeartbeatThread, heartbeatThreadScript } from '../../src/internal/heartbeat.js';
import {
  type ExtendedLease,
  type FromHeartbeatThread,
  type HeartbeatHttpPost,
  type HeartbeatHttpResponse,
  runHeartbeatThread,
  type ToHeartbeatThread,
} from '../../src/internal/heartbeat-thread.js';
import { FakeServer } from '../support/fake-server.js';
import { captureLogger, delay, type LogEntry } from '../support/harness.js';
import { serveOverHttp } from '../support/http.js';

/** Blocks the event loop for `ms`, like a synchronous computation in a step. */
function busy(ms: number): void {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    // spin
  }
}

async function until(predicate: () => boolean, timeoutMs = 5_000, what = 'condition'): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!predicate()) {
    if (Date.now() > deadline) {
      throw new Error(`timed out waiting for ${what}`);
    }
    await delay(10);
  }
}

interface LeaseRef {
  readonly run_id: string;
  readonly lease_id: string;
}

/** Answers a heartbeat: every lease is extended, except those of runs named `lost-…`. */
function answer(leases: ReadonlyArray<LeaseRef>): unknown {
  return {
    leases: leases.map((l) =>
      l.run_id.startsWith('lost')
        ? { run_id: l.run_id, ok: false, lease_expires_at: null, run_status: 'cancelled' }
        : { run_id: l.run_id, ok: true, lease_expires_at: '2030-01-01T00:00:00.000Z', run_status: 'running' },
    ),
  };
}

/**
 * Runs the heartbeat thread's loop on this thread (with a message channel,
 * a clock this test controls and a fake `post`).
 */
function loopUnderTest(options: {
  leaseMs: number;
  maxEventLoopBlockMs?: number;
  respond?: (leases: ReadonlyArray<LeaseRef>, index: number) => HeartbeatHttpResponse;
}) {
  const { port1, port2 } = new MessageChannel();
  const clock = new SharedArrayBuffer(8);
  const view = new BigInt64Array(clock);
  let frozen = false;
  const tick = (): void => {
    if (!frozen) {
      Atomics.store(view, 0, process.hrtime.bigint());
    }
  };
  tick();
  const ticker = setInterval(tick, 20);
  const requests: Array<{ at: number; leases: LeaseRef[] }> = [];
  const received: FromHeartbeatThread[] = [];
  port1.on('message', (message: FromHeartbeatThread) => received.push(message));
  const post: HeartbeatHttpPost = async (path, body) => {
    expect(path).toBe('/v1/worker/heartbeat');
    const { worker_id, leases } = body as { worker_id: string; leases: LeaseRef[] };
    expect(worker_id).toBe('w-loop');
    requests.push({ at: Date.now(), leases });
    return (
      options.respond?.(leases, requests.length - 1) ?? { status: 200, body: answer(leases), retryAfter: undefined }
    );
  };
  const stop = new AbortController();
  const done = runHeartbeatThread(
    port2,
    {
      baseUrl: 'http://unused.test',
      token: undefined,
      headers: undefined,
      workerId: 'w-loop',
      leaseMs: options.leaseMs,
      maxEventLoopBlockMs: options.maxEventLoopBlockMs ?? 60_000,
      clock,
    },
    stop.signal,
    post,
  );
  return {
    requests,
    received,
    send: (message: ToHeartbeatThread) => port1.postMessage(message),
    /** Makes the "main thread" look blocked since `ms` ago, until {@link thaw}. */
    freeze(ms: number): void {
      frozen = true;
      Atomics.store(view, 0, process.hrtime.bigint() - BigInt(ms) * 1_000_000n);
    },
    thaw(): void {
      frozen = false;
      tick();
    },
    logs: (level: string) =>
      received.filter((m): m is Extract<FromHeartbeatThread, { type: 'log' }> => m.type === 'log' && m.level === level),
    async stop(): Promise<void> {
      stop.abort();
      clearInterval(ticker);
      await done;
      port1.close();
    },
  };
}

describe('heartbeat thread loop', () => {
  it('extends the leases it was given and reports extended and lost ones', async () => {
    const loop = loopUnderTest({ leaseMs: 300 });
    try {
      loop.send({ type: 'add', runId: 'r1', leaseId: 'l1' });
      loop.send({ type: 'add', runId: 'lost-1', leaseId: 'l2' });
      await until(() => loop.received.some((m) => m.type === 'lost'), 5_000, 'a lost lease');
      expect(loop.requests[0]?.leases).toEqual([
        { run_id: 'r1', lease_id: 'l1' },
        { run_id: 'lost-1', lease_id: 'l2' },
      ]);
      expect(loop.received).toContainEqual({ type: 'lost', runId: 'lost-1', leaseId: 'l2', runStatus: 'cancelled' });
      expect(loop.received).toContainEqual({
        type: 'extended',
        leases: [{ runId: 'r1', leaseId: 'l1', expiresAt: '2030-01-01T00:00:00.000Z' }] satisfies ExtendedLease[],
      });
      // A lost lease is not extended any more; removing an older lease of a run keeps the current one.
      loop.send({ type: 'remove', runId: 'r1', leaseId: 'l0' });
      const seen = loop.requests.length;
      await until(() => loop.requests.length > seen + 1);
      expect(loop.requests.at(-1)?.leases).toEqual([{ run_id: 'r1', lease_id: 'l1' }]);
      loop.send({ type: 'remove', runId: 'r1', leaseId: 'l1' });
      const removed = loop.requests.length;
      await until(() => loop.requests.length > removed + 1);
      expect(loop.requests.at(-1)?.leases).toEqual([]);
    } finally {
      await loop.stop();
    }
  });

  it('stops extending leases while the main thread is blocked for longer than maxEventLoopBlockMs', async () => {
    const loop = loopUnderTest({ leaseMs: 300, maxEventLoopBlockMs: 1_000 });
    try {
      loop.send({ type: 'add', runId: 'r1', leaseId: 'l1' });
      await until(() => loop.requests.length > 0);
      loop.freeze(1_500);
      await delay(150);
      const whileBlocked = loop.requests.length;
      await delay(600);
      // (One request may have been under way when the clock froze.)
      expect(loop.requests.length).toBe(whileBlocked);
      expect(loop.logs('error')).toEqual([
        expect.objectContaining({
          message: expect.stringMatching(/blocked for longer than maxEventLoopBlockMs; no longer extending leases/),
          fields: expect.objectContaining({ max_event_loop_block_ms: 1_000, leases: 1 }),
        }),
      ]);
      loop.thaw();
      await until(() => loop.requests.length > whileBlocked, 3_000, 'heartbeats to resume');
      await until(() => loop.logs('warn').length > 0, 1_000, 'the log message');
      expect(loop.logs('warn')).toEqual([
        expect.objectContaining({ message: expect.stringMatching(/event loop responds again; extending leases/) }),
      ]);
    } finally {
      await loop.stop();
    }
  });

  it("waits for the server's Retry-After before retrying a heartbeat it did not process", async () => {
    const loop = loopUnderTest({
      leaseMs: 3_000,
      respond: (leases, index) =>
        index === 0
          ? {
              status: 507,
              body: { code: 'insufficient_storage', detail: 'the disk is nearly full' },
              retryAfter: '1',
            }
          : { status: 200, body: answer(leases), retryAfter: undefined },
    });
    try {
      await until(() => loop.requests.length >= 2, 5_000, 'the retry');
      const [first, second] = loop.requests;
      // Without Retry-After the retry would come after ~0.1 s.
      expect((second?.at ?? 0) - (first?.at ?? 0)).toBeGreaterThanOrEqual(950);
      expect(loop.logs('warn')).toEqual([
        expect.objectContaining({
          message: 'heartbeat failed, retrying',
          fields: expect.objectContaining({
            error: { name: 'Error', message: '507 insufficient_storage: the disk is nearly full' },
            failures: 1,
          }),
        }),
      ]);
    } finally {
      await loop.stop();
    }
  });
});

describe('HeartbeatThread', () => {
  it('finds its script next to its module (the TypeScript source under test, dist/*.js when built)', () => {
    expect(heartbeatThreadScript()?.href).toMatch(/\/src\/internal\/heartbeat-thread\.ts$/);
  });

  it('extends leases from a thread of its own, with the connection settings of the client', async () => {
    const requests: Array<{ headers: IncomingMessage['headers']; body: { worker_id: string; leases: LeaseRef[] } }> =
      [];
    const server = createServer((req, res) => {
      const chunks: Buffer[] = [];
      req.on('data', (chunk: Buffer) => chunks.push(chunk));
      req.on('end', () => {
        const body = JSON.parse(Buffer.concat(chunks).toString('utf8')) as { worker_id: string; leases: LeaseRef[] };
        requests.push({ headers: req.headers, body });
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify(answer(body.leases)));
      });
    });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const extended: ExtendedLease[] = [];
    const lost: unknown[][] = [];
    const failures: unknown[] = [];
    const thread = new HeartbeatThread({
      connection: {
        baseUrl: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
        token: 's3cret',
        headers: { 'x-extra': 'yes' },
      },
      workerId: 'w-thread',
      leaseMs: 1_200,
      maxEventLoopBlockMs: 60_000,
      onExtended: (leases) => extended.push(...leases),
      onLost: (...args) => lost.push(args),
      onLog: () => {},
      onFailure: (err) => failures.push(err),
    });
    try {
      thread.add('r1', 'l1');
      thread.add('lost-2', 'l2');
      await until(() => lost.length > 0 && extended.length > 0, 5_000, 'the first heartbeat');
      expect(lost).toEqual([['lost-2', 'l2', 'cancelled']]);
      expect(extended).toContainEqual({ runId: 'r1', leaseId: 'l1', expiresAt: '2030-01-01T00:00:00.000Z' });
      const request = requests.find((r) => r.body.leases.length > 0);
      expect(request?.body.worker_id).toBe('w-thread');
      expect(request?.headers['authorization']).toBe('Bearer s3cret');
      expect(request?.headers['x-extra']).toBe('yes');
    } finally {
      await thread.stop();
      await new Promise((resolve) => server.close(resolve));
    }
    const count = requests.length;
    await delay(600);
    expect(requests.length).toBe(count);
    expect(failures).toEqual([]);
  });

  it('reports a thread that fails to start', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'chibitempo-heartbeat-'));
    const script = join(dir, 'broken.mjs');
    writeFileSync(script, 'throw new Error("broken heartbeat thread");\n');
    const failures: unknown[] = [];
    const thread = new HeartbeatThread({
      connection: { baseUrl: 'http://127.0.0.1:9', token: undefined, headers: undefined },
      workerId: 'w-broken',
      leaseMs: 1_200,
      maxEventLoopBlockMs: 60_000,
      onExtended: () => {},
      onLost: () => {},
      onLog: () => {},
      onFailure: (err) => failures.push(err),
      script: pathToFileURL(script),
    });
    try {
      await until(() => failures.length > 0, 5_000, 'the failure');
      expect(failures).toEqual([expect.objectContaining({ message: 'broken heartbeat thread' })]);
      // Adding leases to a failed thread is harmless.
      thread.add('r1', 'l1');
    } finally {
      await thread.stop();
      rmSync(dir, { recursive: true, force: true });
    }
    expect(failures).toHaveLength(1);
  });
});

describe('EventLoopDelayMonitor', () => {
  it('reports an event loop blocked for longer than its threshold, once', async () => {
    const checks: Array<number | undefined> = [];
    const monitor = new EventLoopDelayMonitor(100, (ms) => checks.push(ms), 50);
    try {
      await until(() => checks.length >= 2, 2_000, 'the first checks');
      expect(checks.every((ms) => ms === undefined)).toBe(true);
      busy(300);
      await until(() => checks.some((ms) => ms !== undefined), 2_000, 'the report');
      const reports = checks.filter((ms) => ms !== undefined);
      expect(reports).toEqual([expect.any(Number)]);
      expect(reports[0]).toBeGreaterThanOrEqual(250);
      const count = checks.length;
      await until(() => checks.length >= count + 3, 2_000, 'further checks');
      expect(checks.filter((ms) => ms !== undefined)).toHaveLength(1);
    } finally {
      monitor.stop();
    }
  });
});

describe('Worker heartbeats', () => {
  /** A worker on a fake server reached over HTTP (so that it can use the heartbeat thread). */
  async function httpWorker(
    workflows: ConstructorParameters<typeof Worker>[0]['workflows'],
    options: Partial<ConstructorParameters<typeof Worker>[0]> = {},
  ) {
    const fake = new FakeServer();
    const http = await serveOverHttp(fake);
    const client = new Client({ baseUrl: http.url, token: 'tok', headers: { 'x-custom': 'v' } });
    const logs: LogEntry[] = [];
    const worker = new Worker({
      client,
      workflows,
      logger: captureLogger(logs),
      handleSignals: false,
      pollWaitMs: 200,
      leaseMs: 1_000,
      shutdownGraceMs: 1_000,
      ...options,
    });
    const running = worker.run();
    return {
      fake,
      http,
      client,
      logs,
      async close(): Promise<void> {
        await worker.shutdown();
        await running;
        fake.close();
        await http.close();
      },
    };
  }

  it('extends the leases from a heartbeat thread by default', async () => {
    const wf = defineWorkflow({
      name: 'long-io',
      run: (ctx) => ctx.step('wait', () => delay(1_500).then(() => 'ok')),
    });
    const w = await httpWorker([wf]);
    try {
      const handle = await w.client.start(wf);
      // The lease (1 s) would expire during the step without heartbeats.
      await expect(handle.result()).resolves.toBe('ok');
      expect(w.fake.run(handle.id).attempt).toBe(1);
      expect(w.logs).toContainEqual(
        expect.objectContaining({ level: 'debug', message: 'extending leases from a heartbeat thread' }),
      );
      expect(w.fake.callsOf('heartbeat').some((c) => (c.body?.['leases'] as unknown[] | undefined)?.length === 1)).toBe(
        true,
      );
      // With the client's token and headers.
      const heartbeat = w.http.headers.find((r) => r.path === '/v1/worker/heartbeat');
      expect(heartbeat?.headers['authorization']).toBe('Bearer tok');
      expect(heartbeat?.headers['x-custom']).toBe('v');
    } finally {
      await w.close();
    }
  });

  it('warns, naming the running workflows, when a step blocks the event loop for over a third of the lease', async () => {
    const wf = defineWorkflow({
      name: 'cpu-bound',
      run: (ctx) =>
        ctx.step('compute', () => {
          busy(900);
          return 'ok';
        }),
    });
    const w = await httpWorker([wf], { leaseMs: 1_500 });
    try {
      // (The event loop's delay is measured from the monitor's first tick on.)
      await delay(100);
      await expect((await w.client.start(wf)).result()).resolves.toBe('ok');
      await until(() => w.logs.some((l) => l.level === 'warn'), 3_000, 'the warning');
      expect(w.logs.filter((l) => l.level === 'warn')).toEqual([
        {
          level: 'warn',
          message: expect.stringMatching(
            /^the event loop was blocked for \d+ ms, more than a third of leaseMs: the leases were kept alive from the heartbeat thread/,
          ),
          fields: { blocked_ms: expect.any(Number), lease_ms: 1_500, workflows: ['cpu-bound'] },
        },
      ]);
    } finally {
      await w.close();
    }
  });

  it('extends the leases from the event loop with heartbeatThread: false', async () => {
    const wf = defineWorkflow({
      name: 'long-io-loop',
      run: (ctx) => ctx.step('wait', () => delay(1_500).then(() => 'ok')),
    });
    const w = await httpWorker([wf], { heartbeatThread: false });
    try {
      const handle = await w.client.start(wf);
      await expect(handle.result()).resolves.toBe('ok');
      expect(w.fake.run(handle.id).attempt).toBe(1);
      expect(w.logs.some((l) => l.message === 'extending leases from a heartbeat thread')).toBe(false);
      expect(w.fake.callsOf('heartbeat').length).toBeGreaterThan(0);
    } finally {
      await w.close();
    }
  });

  it('rejects an invalid maxEventLoopBlockMs', () => {
    const wf = defineWorkflow({ name: 'x', run: () => 1 });
    const client = new Client({ baseUrl: 'http://unused.test' });
    expect(() => new Worker({ client, workflows: [wf], maxEventLoopBlockMs: 10 })).toThrow(/maxEventLoopBlockMs/);
  });
});
