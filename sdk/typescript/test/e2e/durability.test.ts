import { appendFileSync, existsSync, rmSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it } from 'vitest';
import {
  type AnyWorkflow,
  type Client,
  createConsoleLogger,
  defineWorkflow,
  NonRetryableError,
  RunCancelledError,
  RunFailedError,
  WaitTimeoutError,
  Worker,
  type WorkerOptions,
} from '../../src/index.js';
import { delay, readLines, serverAvailable, TestServer, tempDir, WorkerProcess, waitFor } from './harness.js';

describe.skipIf(!serverAvailable)('durability (real server)', () => {
  let server: TestServer;
  let client: Client;
  let side: string;
  const workers: Worker[] = [];

  function startWorker(workflows: AnyWorkflow[], options: Partial<WorkerOptions> = {}): Worker {
    const worker = new Worker({
      client,
      workflows,
      handleSignals: false,
      leaseMs: 1_000,
      pollWaitMs: 1_000,
      shutdownGraceMs: 2_000,
      logger: createConsoleLogger({ level: 'warn' }),
      ...options,
    });
    workers.push(worker);
    void worker.run();
    return worker;
  }

  function note(file: string, line: string): void {
    appendFileSync(join(side, file), `${line}\n`);
  }

  function lines(file: string): string[] {
    return readLines(join(side, file));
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

  it('does not re-execute completed steps after a worker is killed mid-step', async () => {
    const channel = join(side, 'crash.log');
    const handle = await client.start<number>('e2e-crashy', { base: 10 });
    const doomed = new WorkerProcess(server.url, { SIDE_CHANNEL: channel, HANG_STEP: '1' });
    await waitFor(() => readLines(channel).includes('two-start'), 20_000, 'step two to start');
    await doomed.kill('SIGKILL');

    const rescuer = new WorkerProcess(server.url, { SIDE_CHANNEL: channel, HANG_STEP: '0' });
    try {
      await expect(handle.result({ timeout: '30s' })).resolves.toBe(13);
    } finally {
      expect(await rescuer.kill('SIGTERM')).toBe(0);
    }
    const log = readLines(channel);
    expect(log.filter((l) => l === 'one')).toHaveLength(1);
    expect(log.filter((l) => l === 'two-start')).toHaveLength(2);
    expect(log.filter((l) => l === 'two-done')).toHaveLength(1);
    expect(log.filter((l) => l === 'three')).toHaveLength(1);
    const run = await handle.describe();
    expect(run.attempt).toBeGreaterThanOrEqual(2);
  });

  it('releases runs when a worker process is stopped with SIGTERM twice', async () => {
    const channel = join(side, 'sigterm.log');
    const handle = await client.start<number>('e2e-crashy', { base: 0 });
    const stopping = new WorkerProcess(server.url, { SIDE_CHANNEL: channel, HANG_STEP: '1' });
    await waitFor(() => readLines(channel).includes('two-start'), 20_000, 'step two to start');
    const exit = stopping.kill('SIGTERM');
    await delay(200);
    await stopping.kill('SIGTERM');
    expect(await exit).toBe(0);
    // Released, not left to lease expiry: the run is claimable again at once.
    expect((await handle.describe()).status).toBe('pending');

    const rescuer = new WorkerProcess(server.url, { SIDE_CHANNEL: channel, HANG_STEP: '0' });
    try {
      await expect(handle.result({ timeout: '30s' })).resolves.toBe(3);
    } finally {
      await rescuer.kill('SIGTERM');
    }
    expect(readLines(channel).filter((l) => l === 'one')).toHaveLength(1);
  });

  it('keeps the lease of a step that runs longer than the lease with heartbeats', async () => {
    const wf = defineWorkflow({
      name: 'e2e-long-step',
      async run(ctx) {
        return ctx.step('slow', async () => {
          note('long-step', 'start');
          await delay(3_500);
          return 'finished';
        });
      },
    });
    startWorker([wf]);
    const handle = await client.start(wf);
    await expect(handle.result({ timeout: '30s' })).resolves.toBe('finished');
    // Leased once (1 s lease, 3.5 s step): no expiry, no second execution.
    expect(lines('long-step')).toEqual(['start']);
    const run = await handle.describe();
    expect(run.attempt).toBe(1);
    const events = await client.runs.events(handle.id);
    expect(events.items.map((e) => e.type)).not.toContain('run.lease_expired');
  });

  it('lets executing runs finish during a graceful shutdown', async () => {
    let release: () => void = () => {};
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    const wf = defineWorkflow({
      name: 'e2e-graceful',
      async run(ctx) {
        return ctx.step('work', async () => {
          note('graceful', 'started');
          await gate;
          return 'done';
        });
      },
    });
    const worker = startWorker([wf], { shutdownGraceMs: 20_000 });
    const handle = await client.start(wf);
    await waitFor(() => lines('graceful').includes('started'), 20_000, 'step start');
    const stopped = worker.shutdown();
    release();
    await stopped;
    const run = await handle.describe();
    expect(run).toMatchObject({ status: 'completed', output: 'done', attempt: 1 });
    expect(worker.activeRuns).toBe(0);
  });

  it('releases runs still executing when the shutdown grace period ends', async () => {
    const wf = defineWorkflow({
      name: 'e2e-grace-over',
      async run(ctx) {
        const first = await ctx.step('first', () => {
          note('grace-over', 'first');
          return 1;
        });
        return ctx.step('stuck', ({ signal, attempt }) => {
          note('grace-over', `stuck ${attempt}`);
          if (lines('grace-over').filter((l) => l.startsWith('stuck')).length > 1) {
            return first + 1;
          }
          return new Promise<number>((_, reject) =>
            signal.addEventListener('abort', () => {
              note('grace-over', `aborted: ${(signal.reason as Error).name}`);
              reject(signal.reason);
            }),
          );
        });
      },
    });
    const worker = startWorker([wf], { shutdownGraceMs: 300, leaseMs: 30_000 });
    const handle = await client.start(wf);
    await waitFor(() => lines('grace-over').includes('stuck 1'), 20_000, 'step start');
    await worker.shutdown();
    // Released right away (not left to the 30 s lease) and the aborted attempt is not recorded as a failure.
    const released = await handle.describe();
    expect(released).toMatchObject({ status: 'pending', lease_expires_at: null });
    const events = await client.runs.events(handle.id);
    expect(events.items.map((e) => e.type)).toContain('run.released');
    expect((await client.runs.steps(handle.id)).map((s) => [s.key, s.status])).toEqual([['first', 'completed']]);

    startWorker([wf]);
    await expect(handle.result({ timeout: '30s' })).resolves.toBe(2);
    expect(lines('grace-over')).toEqual(['first', 'stuck 1', 'aborted: WorkerShutdownError', 'stuck 1']);
  });

  it('bounds result() by its timeout while the server is down', async () => {
    const wf = defineWorkflow({ name: 'e2e-outage', run: () => 'after the outage' });
    const handle = await client.start(wf);
    await server.stop('SIGKILL');
    try {
      const started = Date.now();
      await expect(handle.result({ timeout: '1s' })).rejects.toBeInstanceOf(WaitTimeoutError);
      expect(Date.now() - started).toBeLessThan(5_000);
    } finally {
      await server.restart();
    }
    startWorker([wf]);
    await expect(handle.result({ timeout: '30s' })).resolves.toBe('after the outage');
  });

  it('survives a server crash while a step is executing', async () => {
    let restarted = false;
    const wf = defineWorkflow({
      name: 'e2e-server-crash',
      async run(ctx) {
        await ctx.step('before', () => note('server-crash', 'before'));
        await ctx.step('during', async () => {
          note('server-crash', 'during');
          await waitFor(() => restarted, 30_000, 'server restart');
          return 'ok';
        });
        return ctx.step('after', () => {
          note('server-crash', 'after');
          return 'done';
        });
      },
    });
    startWorker([wf], { leaseMs: 10_000 });
    const handle = await client.start(wf);
    await waitFor(() => lines('server-crash').includes('during'), 20_000, 'step during');
    await server.restart('SIGKILL');
    restarted = true;
    await expect(handle.result({ timeout: '30s' })).resolves.toBe('done');
    expect(lines('server-crash')).toEqual(['before', 'during', 'after']);
  });

  it.each(['SIGTERM', 'SIGKILL'] as const)('resumes a durable sleep across a server restart (%s)', async (signal) => {
    const wf = defineWorkflow({
      name: `e2e-sleep-restart-${signal}`,
      async run(ctx) {
        await ctx.step('before', () => note('sleep-restart', 'before'));
        await ctx.sleep('nap', '1500ms');
        await ctx.step('after', () => note('sleep-restart', 'after'));
        return 'awake';
      },
    });
    startWorker([wf]);
    const handle = await client.start(wf);
    await waitFor(async () => (await handle.describe()).status === 'suspended', 20_000, 'suspension');
    await server.restart(signal);
    await expect(handle.result({ timeout: '30s' })).resolves.toBe('awake');
    expect(lines('sleep-restart')).toEqual(['before', 'after']);
  });

  it('sleeps durably: the run is suspended with a wake-up time and resumes later', async () => {
    const wf = defineWorkflow({
      name: 'e2e-sleep',
      async run(ctx) {
        const started = await ctx.step('start', () => Date.now());
        await ctx.sleep('nap', '1s');
        return (await ctx.step('end', () => Date.now())) - started;
      },
    });
    const worker = startWorker([wf]);
    const handle = await client.start(wf);
    await waitFor(async () => (await handle.describe()).status === 'suspended', 20_000, 'suspension');
    const suspended = await handle.describe();
    expect(suspended.wake_at).not.toBeNull();
    expect(worker.activeRuns).toBe(0);
    const elapsed = await handle.result({ timeout: '30s' });
    expect(elapsed).toBeGreaterThanOrEqual(950);
    const steps = await client.runs.steps(handle.id);
    expect(steps.map((s) => [s.key, s.kind, s.status])).toEqual([
      ['start', 'run', 'completed'],
      ['nap', 'sleep', 'completed'],
      ['end', 'run', 'completed'],
    ]);
  });

  it('retries a failing step with back-off until it succeeds', async () => {
    const wf = defineWorkflow({
      name: 'e2e-retry',
      retry: { maxAttempts: 5, initialInterval: '100ms' },
      async run(ctx) {
        return ctx.step('flaky', ({ attempt }) => {
          note('retry', `attempt ${attempt}`);
          if (attempt < 3) {
            throw new Error(`transient failure ${attempt}`);
          }
          return attempt;
        });
      },
    });
    startWorker([wf]);
    const handle = await client.start(wf);
    await expect(handle.result({ timeout: '30s' })).resolves.toBe(3);
    expect(lines('retry')).toEqual(['attempt 1', 'attempt 2', 'attempt 3']);
    const [step] = await client.runs.steps(handle.id);
    expect(step).toMatchObject({ key: 'flaky', status: 'completed', attempts: 3, output: 3 });
  });

  it('resumes a permanently failed run with retry() after the bug is fixed', async () => {
    const fixed = join(side, 'fixed');
    const wf = defineWorkflow({
      name: 'e2e-fix-and-retry',
      async run(ctx) {
        const prepared = await ctx.step('prepare', () => {
          note('fix', 'prepare');
          return 'data';
        });
        return ctx.step('process', () => {
          note('fix', 'process');
          if (!existsSync(fixed)) {
            throw new NonRetryableError('bug in process step');
          }
          return `${prepared} processed`;
        });
      },
    });
    startWorker([wf]);
    const handle = await client.start(wf);
    const err = await handle.result({ timeout: '30s' }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(RunFailedError);
    expect((err as RunFailedError).info).toMatchObject({ name: 'StepFailedError' });

    writeFileSync(fixed, 'yes');
    await handle.retry();
    await expect(handle.result({ timeout: '30s' })).resolves.toBe('data processed');
    expect(lines('fix')).toEqual(['prepare', 'process', 'process']);
  });

  it('cancels a run and aborts its executing step', async () => {
    const wf = defineWorkflow({
      name: 'e2e-cancel',
      async run(ctx) {
        await ctx.step('wait-for-abort', ({ signal }) => {
          note('cancel', 'started');
          return new Promise((_, reject) =>
            signal.addEventListener('abort', () => {
              note('cancel', `aborted: ${(signal.reason as Error).name}`);
              reject(signal.reason);
            }),
          );
        });
      },
    });
    const next = defineWorkflow({ name: 'e2e-after-cancel', run: () => 'still working' });
    const worker = startWorker([wf, next], { concurrency: 1 });
    const handle = await client.start(wf);
    await waitFor(() => lines('cancel').includes('started'), 20_000, 'step start');
    await handle.cancel('changed my mind');
    const err = await handle.result().catch((e: unknown) => e);
    expect(err).toBeInstanceOf(RunCancelledError);
    expect((err as RunCancelledError).info.message).toBe('changed my mind');
    // The next heartbeat reports the lost lease and aborts the step.
    await waitFor(() => lines('cancel').length === 2, 10_000, 'abort');
    expect(lines('cancel')[1]).toBe('aborted: LeaseLostError');
    await waitFor(() => worker.activeRuns === 0, 10_000, 'the worker slot to be freed');
    // Nothing was reported for the aborted step, and the run stays cancelled.
    expect(await client.runs.steps(handle.id)).toEqual([]);
    expect((await handle.describe()).status).toBe('cancelled');

    // The worker's only slot is free again for other runs.
    await expect((await client.start(next)).result({ timeout: '30s' })).resolves.toBe('still working');
  });

  it('fails a run that exceeds its timeout', async () => {
    const wf = defineWorkflow({
      name: 'e2e-timeout',
      timeout: '1s',
      async run(ctx) {
        await ctx.sleep('forever', '1h');
      },
    });
    startWorker([wf]);
    const handle = await client.start(wf);
    const err = await handle.result({ timeout: '30s' }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(RunFailedError);
    expect((err as RunFailedError).info.name).toBe('RunTimedOut');
  });

  it('aborts the executing step when the run times out', async () => {
    const wf = defineWorkflow({
      name: 'e2e-timeout-running',
      timeout: '1s',
      async run(ctx) {
        await ctx.step('endless', ({ signal }) => {
          note('timeout-running', 'started');
          return new Promise((_, reject) =>
            signal.addEventListener('abort', () => {
              note('timeout-running', `aborted: ${(signal.reason as Error).name}`);
              reject(signal.reason);
            }),
          );
        });
      },
    });
    const worker = startWorker([wf]);
    const handle = await client.start(wf);
    const err = await handle.result({ timeout: '30s' }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(RunFailedError);
    expect((err as RunFailedError).info.name).toBe('RunTimedOut');
    await waitFor(() => lines('timeout-running').length === 2, 10_000, 'abort');
    expect(lines('timeout-running')).toEqual(['started', 'aborted: LeaseLostError']);
    await waitFor(() => worker.activeRuns === 0, 10_000, 'the worker slot to be freed');
    expect(await client.runs.steps(handle.id)).toEqual([]);
  });

  it('resumes at once when a signal arrives while the run is executing another branch', async () => {
    let signalSent = false;
    const wf = defineWorkflow({
      name: 'e2e-signal-while-busy',
      async run(ctx) {
        const [decision, work] = await Promise.all([
          ctx.waitForSignal<string>('go'),
          ctx.step('busy', async () => {
            note('busy', 'started');
            await waitFor(() => signalSent, 20_000, 'the signal to be sent');
            return 'worked';
          }),
        ]);
        return `${decision} ${work}`;
      },
    });
    startWorker([wf]);
    const handle = await client.start(wf);
    await waitFor(() => lines('busy').includes('started'), 20_000, 'step start');
    // The signal step is already waiting, so the signal completes it while the run holds a lease.
    const sent = await handle.signal('go', 'yes');
    expect(sent.delivered_to_step).toBe('signal:go');
    signalSent = true;
    await expect(handle.result({ timeout: '30s' })).resolves.toBe('yes worked');
    expect(lines('busy')).toEqual(['started']);
    const run = await handle.describe();
    expect(run.attempt).toBe(2);
    // Suspended with an immediate wake-up because the signal arrived during the lease.
    const events = await client.runs.events(handle.id);
    const suspended = events.items.find((e) => e.type === 'run.suspended');
    const wakeAt = (suspended?.data as { wake_at?: unknown } | null | undefined)?.wake_at;
    expect(typeof wakeAt).toBe('string');
    expect(Date.parse(wakeAt as string)).toBe(Date.parse(suspended?.at ?? ''));
  });

  it('fails the run with NonDeterminismError when a replay uses a step key with another kind', async () => {
    let executions = 0;
    const wf = defineWorkflow({
      name: 'e2e-non-determinism',
      async run(ctx) {
        executions++;
        if (executions === 1) {
          await ctx.step('fetch', () => 'data');
          await ctx.sleep('nap', '100ms');
        } else {
          // A code change between executions turned the step into a sleep.
          await ctx.sleep('fetch', '100ms');
        }
        return 'unreachable';
      },
    });
    startWorker([wf]);
    const handle = await client.start(wf);
    const err = await handle.result({ timeout: '30s' }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(RunFailedError);
    expect((err as RunFailedError).info.name).toBe('NonDeterminismError');
    expect(executions).toBe(2);
  });
});
