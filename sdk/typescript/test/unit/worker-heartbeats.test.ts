import { describe, expect, it } from 'vitest';
import { Client, defineWorkflow, Worker } from '../../src/index.js';
import { FakeServer } from '../support/fake-server.js';
import { busy, captureLogger, delay, type LogEntry, until } from '../support/harness.js';
import { serveOverHttp } from '../support/http.js';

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
          // (The fake server answers from the blocked event loop: whether a
          // heartbeat got through in the meantime depends on timing.)
          message: expect.stringMatching(
            /^the event loop was blocked for \d+ ms, more than a third of leaseMs: (the leases were kept alive from the heartbeat thread|the heartbeat thread did not get a lease extended)/,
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
