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

  it('resumes a durable sleep across a server restart', async () => {
    const wf = defineWorkflow({
      name: 'e2e-sleep-restart',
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
    await server.restart('SIGTERM');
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
    startWorker([wf]);
    const handle = await client.start(wf);
    await waitFor(() => lines('cancel').includes('started'), 20_000, 'step start');
    await handle.cancel('changed my mind');
    const err = await handle.result().catch((e: unknown) => e);
    expect(err).toBeInstanceOf(RunCancelledError);
    expect((err as RunCancelledError).info.message).toBe('changed my mind');
    await waitFor(() => lines('cancel').length === 2, 10_000, 'abort');
    expect(lines('cancel')[1]).toBe('aborted: LeaseLostError');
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
});
