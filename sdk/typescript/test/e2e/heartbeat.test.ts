import { rmSync } from 'node:fs';
import { join } from 'node:path';
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it } from 'vitest';
import {
  type AnyWorkflow,
  type Client,
  createConsoleLogger,
  defineWorkflow,
  Worker,
  type WorkerOptions,
} from '../../src/index.js';
import { delay, readLines, serverAvailable, TestServer, tempDir, WorkerProcess, waitFor } from './harness.js';

/** Blocks the event loop for `ms`, like a synchronous computation in a step. */
function busy(ms: number): void {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    // spin
  }
}

/** Resolves after `ms`, or rejects when `signal` is aborted. */
function sleep(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(resolve, ms);
    signal.addEventListener('abort', () => {
      clearTimeout(timer);
      reject(signal.reason);
    });
  });
}

describe.skipIf(!serverAvailable)('heartbeats (real server)', () => {
  let server: TestServer;
  let client: Client;
  let side: string;
  const workers: Worker[] = [];

  function startWorker(workflows: AnyWorkflow[], options: Partial<WorkerOptions> = {}): Worker {
    const worker = new Worker({
      client,
      workflows,
      handleSignals: false,
      pollWaitMs: 1_000,
      shutdownGraceMs: 5_000,
      logger: createConsoleLogger({ level: 'error' }),
      ...options,
    });
    workers.push(worker);
    void worker.run();
    return worker;
  }

  beforeAll(async () => {
    server = await TestServer.start();
    client = server.client();
  });

  beforeEach(() => {
    side = tempDir();
  });

  afterEach(async () => {
    await Promise.all(workers.splice(0).map((w) => w.shutdown()));
    rmSync(side, { recursive: true, force: true });
  });

  afterAll(async () => {
    await server?.dispose();
  });

  /**
   * An unrelated run whose step waits 4 s, and a run whose step blocks the
   * event loop of the same worker for 3.5 s, longer than the lease (2 s).
   * Returns the unrelated run's step executions and history.
   */
  async function blockedNeighbour(name: string, options: Partial<WorkerOptions>) {
    const ioStarts: number[] = [];
    const io = defineWorkflow({
      name: `${name}-io`,
      run: (ctx) =>
        ctx.step('wait', async ({ signal }) => {
          ioStarts.push(ctx.attempt);
          await sleep(4_000, signal);
          return 'io done';
        }),
    });
    const cpu = defineWorkflow({
      name: `${name}-cpu`,
      run: (ctx) =>
        ctx.step('compute', () => {
          // Only on the first lease: without the heartbeat thread, the run
          // would lose its lease and block the event loop again every time.
          busy(ctx.attempt === 1 ? 3_500 : 0);
          return 'cpu done';
        }),
    });
    startWorker([io, cpu], { leaseMs: 2_000, ...options });
    const ioRun = await client.start(io);
    await waitFor(() => ioStarts.length > 0, 20_000, 'the io step to start');
    const cpuRun = await client.start(cpu);
    await expect(ioRun.result({ timeout: '40s' })).resolves.toBe('io done');
    await expect(cpuRun.result({ timeout: '40s' })).resolves.toBe('cpu done');
    const events = await client.runs.events(ioRun.id);
    return {
      ioStarts,
      ioRun: await ioRun.describe(),
      cpuRun: await cpuRun.describe(),
      leaseExpiries: events.items.filter((e) => e.type === 'run.lease_expired').length,
    };
  }

  it('keeps the leases of all runs while a step blocks the event loop past the lease', async () => {
    const result = await blockedNeighbour('thread', {});
    expect(result.leaseExpiries).toBe(0);
    expect(result.ioStarts).toEqual([1]);
    expect(result.ioRun.attempt).toBe(1);
    expect(result.cpuRun.attempt).toBe(1);
  });

  it('loses them with heartbeatThread: false (the heartbeats wait for the event loop)', async () => {
    const result = await blockedNeighbour('loop', { heartbeatThread: false });
    expect(result.leaseExpiries).toBeGreaterThan(0);
    expect(result.ioRun.attempt).toBeGreaterThan(1);
  });

  it('stops extending the leases of a worker whose event loop is blocked for longer than maxEventLoopBlockMs', async () => {
    const executions: number[] = [];
    const stuck = defineWorkflow({
      name: 'stuck',
      run: (ctx) =>
        ctx.step('compute', () => {
          executions.push(ctx.attempt);
          // Blocks for longer than maxEventLoopBlockMs + the lease only the first time.
          busy(ctx.attempt === 1 ? 5_000 : 0);
          return 'computed';
        }),
    });
    startWorker([stuck], { leaseMs: 1_000, maxEventLoopBlockMs: 1_500 });
    const handle = await client.start(stuck);
    await expect(handle.result({ timeout: '40s' })).resolves.toBe('computed');
    const events = await client.runs.events(handle.id);
    // The lease expired once the thread gave up on the blocked event loop: the run went back to the server.
    expect(events.items.filter((e) => e.type === 'run.lease_expired').length).toBeGreaterThan(0);
    expect(executions[0]).toBe(1);
    expect(executions.length).toBeGreaterThan(1);
  });

  it('applies the definition timeout to runs started without one, where the server supports it', async () => {
    // Servers that predate `default_timeout_ms` in polls reject it; the worker then leaves it out.
    const probe = await fetch(`${server.url}/v1/worker/poll`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        worker_id: 'probe',
        queue: 'probe-only',
        workflows: [{ name: 'probe', default_timeout_ms: 1_000 }],
        wait_ms: 0,
      }),
    });
    const supported = probe.ok;
    const timed = defineWorkflow({
      name: 'e2e-timed',
      timeout: '2s',
      async run(ctx) {
        await ctx.step('first', () => 1);
        if (supported) {
          // Hangs outside ctx: only the deadline ends the run.
          await new Promise(() => {});
        }
        return 'ok';
      },
    });
    startWorker([timed], { leaseMs: 1_000 });
    // Started by name, without a timeout (like the CLI or the dashboard do).
    const handle = await client.start<string>('e2e-timed');
    if (supported) {
      await expect(handle.result({ timeout: '30s' })).rejects.toMatchObject({ info: { name: 'RunTimedOut' } });
    } else {
      await expect(handle.result({ timeout: '30s' })).resolves.toBe('ok');
    }
  });

  it('says on stderr at once, while its event loop is still blocked, that the heartbeat thread gives up (worker process)', async () => {
    const channel = join(side, 'busy.log');
    const worker = new WorkerProcess(server.url, { SIDE_CHANNEL: channel, MAX_BLOCK_MS: '1500' });
    try {
      const handle = await client.start<number>('e2e-busy', { ms: 6_000 });
      await waitFor(() => readLines(channel).includes('busy-start'), 20_000, 'the busy step');
      await waitFor(() => worker.log.includes('no longer extending leases'), 5_500, 'the error on stderr');
      // Still blocked: before, it appeared only once the event loop ran again.
      expect(readLines(channel)).not.toContain('busy-done');
      await expect(handle.result({ timeout: '60s' })).resolves.toBe(6_000);
      await waitFor(() => worker.log.includes('the event loop responds again'), 5_000, 'the warning');
      // Once each: the default console logger does not log them a second time.
      expect(worker.log.split('no longer extending leases').length).toBe(2);
      expect(worker.log.split('the event loop responds again').length).toBe(2);
    } finally {
      await worker.kill('SIGTERM');
    }
  });

  it('warns that the whole process stood still after a SIGSTOP, not that the leases were kept alive', async () => {
    const channel = join(side, 'stop.log');
    const worker = new WorkerProcess(server.url, { SIDE_CHANNEL: channel });
    try {
      // Once the worker has polled, and its heartbeat thread has started
      // (a stop while it is still starting goes unnoticed by it).
      await waitFor(async () => (await client.workers()).length > 0, 20_000, 'the worker to poll');
      await delay(1_000);
      const handle = await client.start<number>('e2e-wait', { ms: 3_000 });
      await waitFor(() => readLines(channel).includes('wait-start'), 20_000, 'the step');
      worker.signal('SIGSTOP');
      await delay(2_500);
      worker.signal('SIGCONT');
      await waitFor(() => worker.log.includes('and so did the heartbeat thread'), 10_000, 'the warning');
      expect(worker.log).toMatch(
        /the event loop stood still for \d+ ms, and so did the heartbeat thread: the whole process was stopped/,
      );
      expect(worker.log).not.toMatch(/kept alive from the heartbeat thread/);
      // The lease expired meanwhile: the step ran again.
      await expect(handle.result({ timeout: '60s' })).resolves.toBe(3_000);
      expect(readLines(channel).filter((l) => l === 'wait-start').length).toBeGreaterThan(1);
    } finally {
      await worker.kill('SIGTERM');
    }
  });

  it('exits a worker process stopped by SIGTERM whose step ignores its signal, instead of letting the step run on', async () => {
    const channel = join(side, 'stubborn.log');
    const worker = new WorkerProcess(server.url, {
      SIDE_CHANNEL: channel,
      SHUTDOWN_GRACE_MS: '500',
      STEP_STOP_TIMEOUT_MS: '500',
    });
    const handle = await client.start<number>('e2e-stubborn', { ms: 30_000 });
    try {
      await waitFor(() => readLines(channel).includes('stubborn-start'), 20_000, 'the step');
      const stopping = Date.now();
      // Before, the process stayed alive, the step running, until it returned.
      expect(await worker.kill('SIGTERM')).toBe(1);
      expect(Date.now() - stopping).toBeLessThan(10_000);
      expect(worker.log).toMatch(
        /1 step function\(s\) ignored their abort signal for longer than stepStopTimeoutMs and still run in this process, .* exiting the process in 1000 ms \(it received SIGTERM\)/,
      );
      expect(readLines(channel)).not.toContain('stubborn-done');
      // Handed back to the server before the exit.
      expect((await handle.describe()).status).toBe('pending');
    } finally {
      await handle.cancel().catch(() => {});
    }
  });

  it('shuts a worker process (built SDK) down gracefully on SIGHUP, stopping its heartbeat thread', async () => {
    const channel = join(side, 'sighup.log');
    const handle = await client.start<number>('e2e-crashy', { base: 1 });
    const worker = new WorkerProcess(server.url, { SIDE_CHANNEL: channel, HANG_STEP: '0' });
    await expect(handle.result({ timeout: '30s' })).resolves.toBe(4);
    // Exits by itself (code 0): nothing, such as the heartbeat thread, keeps the process alive.
    expect(await worker.kill('SIGHUP')).toBe(0);
    expect(readLines(channel)).toEqual(['one', 'two-start', 'two-done', 'three']);
  });
});
