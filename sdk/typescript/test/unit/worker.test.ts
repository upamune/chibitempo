import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { Client, defineWorkflow, silentLogger, Worker } from '../../src/index.js';
import { createHarness, delay, type Harness } from '../support/harness.js';

let h: Harness;

beforeEach(() => {
  h = createHarness();
});

afterEach(async () => {
  await h.cleanup();
});

/** Tracks how many step functions run at the same time. */
function concurrencyProbe() {
  const probe = {
    running: 0,
    max: 0,
    async work(ms: number): Promise<void> {
      probe.running++;
      probe.max = Math.max(probe.max, probe.running);
      await delay(ms);
      probe.running--;
    },
  };
  return probe;
}

describe('Worker configuration', () => {
  const a = defineWorkflow({ name: 'a', queue: 'q1', run: () => 1 });
  const b = defineWorkflow({ name: 'b', queue: 'q2', run: () => 2 });
  const c = defineWorkflow({ name: 'c', run: () => 3 });

  it('derives the queue from the workflows', () => {
    expect(new Worker({ client: h.client, workflows: [a, c], handleSignals: false }).queue).toBe('q1');
    expect(new Worker({ client: h.client, workflows: [c], handleSignals: false }).queue).toBe('default');
  });

  it('rejects invalid configurations', () => {
    expect(() => new Worker({ client: h.client, workflows: [] })).toThrow(/at least one workflow/);
    expect(() => new Worker({ client: h.client, workflows: [a, b] })).toThrow(/one Worker per queue/);
    expect(() => new Worker({ client: h.client, workflows: [c, c] })).toThrow(/registered twice/);
    expect(() => new Worker({ client: h.client, workflows: [c], leaseMs: 10 })).toThrow(/leaseMs/);
    expect(() => new Worker({ client: h.client, workflows: [c], concurrency: 0 })).toThrow(/concurrency/);
  });

  it('warns when runs of a workflow would be started on a queue it does not poll', async () => {
    const emails = defineWorkflow({ name: 'send-email', queue: 'emails', run: () => 1 });
    const undeclared = defineWorkflow({ name: 'no-queue', run: () => 2 });
    const worker = h.startWorker([undeclared], { queue: 'emails' });
    await h.server.until(() => h.server.callsOf('pollTasks').length > 0);
    expect(h.logs).toContainEqual({
      level: 'warn',
      message: expect.stringMatching(/"no-queue" declares no queue.*polls "emails"; declare queue: "emails"/),
      fields: { workflow: 'no-queue', queue: 'emails' },
    });
    // Indeed: started without a queue, the run is not picked up.
    const handle = await h.client.start(undeclared);
    await expect(handle.result({ timeout: 300 })).rejects.toThrow(/timed out|did not finish|WaitTimeout/i);
    await worker.shutdown();
    h.logs.length = 0;
    h.startWorker([emails, c], {});
    h.startWorker([c], { queue: 'default' });
    await h.server.until(() => h.server.callsOf('pollTasks').length > 3);
    expect(h.logs.filter((l) => l.level === 'warn')).toEqual([
      expect.objectContaining({ fields: { workflow: 'c', queue: 'emails' } }),
    ]);
  });

  it('generates a worker id and polls with it', async () => {
    const worker = h.startWorker([c]);
    expect(worker.workerId).toMatch(/^.+:\d+:[0-9a-f]{6}$/);
    await h.server.until(() => h.server.workers.has(worker.workerId));
  });
});

describe('concurrency', () => {
  it('never runs more than `concurrency` runs at once', async () => {
    const probe = concurrencyProbe();
    const wf = defineWorkflow({ name: 'busy', run: (ctx) => ctx.step('work', () => probe.work(40)) });
    h.startWorker([wf], { concurrency: 2 });
    const handles = await Promise.all(Array.from({ length: 6 }, () => h.client.start(wf)));
    await Promise.all(handles.map((x) => x.result()));
    expect(probe.max).toBe(2);
    for (const call of h.server.callsOf('pollTasks')) {
      expect(call.body?.['max_tasks']).toBeLessThanOrEqual(2);
    }
  });

  it('enforces per-workflow concurrency with per-workflow max_tasks', async () => {
    const limited = concurrencyProbe();
    const free = concurrencyProbe();
    const one = defineWorkflow({
      name: 'one-at-a-time',
      concurrency: 1,
      run: (ctx) => ctx.step('w', () => limited.work(30)),
    });
    const many = defineWorkflow({ name: 'many', run: (ctx) => ctx.step('w', () => free.work(60)) });
    h.startWorker([one, many], { concurrency: 5 });
    const handles = await Promise.all([
      ...Array.from({ length: 3 }, () => h.client.start(one)),
      ...Array.from({ length: 3 }, () => h.client.start(many)),
    ]);
    await Promise.all(handles.map((x) => x.result()));
    expect(limited.max).toBe(1);
    expect(free.max).toBeGreaterThan(1);
    const polls = h.server.callsOf('pollTasks').map((c) => c.body?.['workflows']);
    expect(polls).toContainEqual([{ name: 'one-at-a-time', max_tasks: 1 }, { name: 'many' }]);
  });

  it('re-polls promptly when a workflow slot frees up during a long-poll', async () => {
    const one = defineWorkflow({ name: 'single', concurrency: 1, run: (ctx) => ctx.step('w', () => delay(20)) });
    h.startWorker([one], { concurrency: 5, pollWaitMs: 30_000 });
    const first = await h.client.start(one);
    const second = await h.client.start(one);
    const started = Date.now();
    await Promise.all([first.result(), second.result()]);
    // Without an extra poll the second run would wait for the 30 s long-poll.
    expect(Date.now() - started).toBeLessThan(2_000);
  });

  it('never abandons a poll response when a limited workflow frees up', async () => {
    // Claimed runs whose response is lost stay leased until the lease expires:
    // with a 60 s lease, any abandoned poll response stalls a run past the timeout below.
    h.server.responseLatencyMs = 5;
    const limited = concurrencyProbe();
    const all = concurrencyProbe();
    const serial = defineWorkflow({
      name: 'serial',
      concurrency: 1,
      run: (ctx) => ctx.step('w', () => Promise.all([limited.work(15), all.work(15)])),
    });
    const free = defineWorkflow({ name: 'free', run: (ctx) => ctx.step('w', () => all.work(15)) });
    h.startWorker([serial, free], { concurrency: 3, leaseMs: 60_000, pollWaitMs: 30_000 });
    for (let round = 0; round < 5; round++) {
      const handles = await Promise.all([
        ...Array.from({ length: 4 }, () => h.client.start(serial)),
        ...Array.from({ length: 6 }, () => h.client.start(free)),
      ]);
      await Promise.all(handles.map((x) => x.result({ timeout: '3s' })));
    }
    expect(limited.max).toBe(1);
    expect(all.max).toBeLessThanOrEqual(3);
    expect(h.server.abortedRequests.filter((path) => path.endsWith('/worker/poll'))).toEqual([]);
    for (const run of h.server.runs.values()) {
      expect(run.attempt).toBe(1);
    }
  });
});

describe('graceful shutdown', () => {
  it('waits for executing runs to finish within the grace period', async () => {
    const wf = defineWorkflow({ name: 'short', run: (ctx) => ctx.step('w', () => delay(100).then(() => 'ok')) });
    const worker = h.startWorker([wf], { shutdownGraceMs: 2_000 });
    const handle = await h.client.start(wf);
    await h.server.until(() => worker.activeRuns === 1);
    await worker.shutdown();
    expect(h.server.run(handle.id).status).toBe('completed');
    expect(h.server.callsOf('releaseRun')).toHaveLength(0);
  });

  it('aborts and releases runs that outlive the grace period', async () => {
    let stepSignal: AbortSignal | undefined;
    const wf = defineWorkflow({
      name: 'long',
      run: (ctx) =>
        ctx.step('w', ({ signal }) => {
          stepSignal = signal;
          return new Promise((_, reject) => signal.addEventListener('abort', () => reject(signal.reason)));
        }),
    });
    const worker = h.startWorker([wf], { shutdownGraceMs: 100 });
    const handle = await h.client.start(wf);
    await h.server.until(() => stepSignal !== undefined);
    const polls = h.server.callsOf('pollTasks').length;
    await worker.shutdown();
    expect(stepSignal?.aborted).toBe(true);
    expect((stepSignal?.reason as Error | undefined)?.name).toBe('WorkerShutdownError');
    expect(h.server.callsOf('releaseRun')).toHaveLength(1);
    expect(h.server.callsOf('failStep')).toHaveLength(0);
    expect(h.server.run(handle.id)).toMatchObject({ status: 'pending', lease_id: null });
    // Polling stopped.
    await delay(50);
    expect(h.server.callsOf('pollTasks').length).toBeLessThanOrEqual(polls + 1);
    // Another worker resumes the run.
    const resumed = defineWorkflow({ name: 'long', run: () => 'resumed' });
    h.startWorker([resumed]);
    await expect(handle.result()).resolves.toBe('resumed');
  });

  it('shuts down on SIGTERM when handleSignals is enabled', async () => {
    const wf = defineWorkflow({ name: 'sig', run: () => 1 });
    const before = process.listenerCount('SIGTERM');
    const worker = new Worker({ client: h.client, workflows: [wf], logger: silentLogger, pollWaitMs: 100 });
    const running = worker.run();
    expect(process.listenerCount('SIGTERM')).toBe(before + 1);
    process.emit('SIGTERM', 'SIGTERM');
    await running;
    expect(process.listenerCount('SIGTERM')).toBe(before);
  });

  it('supports grace periods longer than the maximum timer delay', async () => {
    const wf = defineWorkflow({
      name: 'long-grace',
      run: (ctx) => ctx.step('work', () => delay(150).then(() => 'finished')),
    });
    const worker = h.startWorker([wf], { shutdownGraceMs: 1e12 });
    const handle = await h.client.start(wf);
    await h.server.until(() => worker.activeRuns === 1);
    await worker.shutdown();
    expect(h.server.callsOf('releaseRun')).toHaveLength(0);
    await expect(handle.result()).resolves.toBe('finished');
  });

  it('deregisters last, releasing runs leased to a poll it aborted', async () => {
    const wf = defineWorkflow({ name: 'late', run: () => 'done' });
    const worker = h.startWorker([wf], { pollWaitMs: 5_000, leaseMs: 60_000 });
    await h.server.until(() => h.server.callsOf('pollTasks').length > 0);
    // The poll's response spends a while on the wire; shutdown aborts the
    // poll before it arrives, so the server keeps the run leased.
    h.server.responseLatencyMs = 300;
    const run = h.server.startRun('late');
    await h.server.until(() => h.server.run(run.id).status === 'running');
    await worker.shutdown();
    h.server.responseLatencyMs = 0;
    expect(h.server.abortedRequests).toContain('/v1/worker/poll');
    expect(h.server.calls.at(-1)).toMatchObject({ op: 'deregisterWorker', body: { worker_id: worker.workerId } });
    expect(h.server.callsOf('deregisterWorker')).toHaveLength(1);
    expect(h.server.run(run.id)).toMatchObject({ status: 'pending', lease_id: null, worker_id: worker.workerId });
    expect(h.logs).toContainEqual({
      level: 'info',
      message: 'deregistered; released runs still leased to this worker id',
      fields: { runs: [run.id] },
    });
    // Another worker gets the run right away, not after its 60 s lease.
    h.startWorker([wf]);
    await expect(h.client.getHandle(run.id).result({ timeout: 2_000 })).resolves.toBe('done');
  });

  it('finishes shutting down when deregistering fails', async () => {
    const wf = defineWorkflow({ name: 'offline', run: () => 1 });
    const worker = h.startWorker([wf]);
    await h.server.until(() => h.server.callsOf('pollTasks').length > 0);
    h.server.inject('deregisterWorker', 'network');
    await worker.shutdown();
    expect(h.server.callsOf('deregisterWorker')).toHaveLength(1);
    expect(h.logs.some((l) => l.level === 'debug' && l.message === 'deregistering the worker failed')).toBe(true);
    expect(h.logs.at(-1)?.message).toBe('worker stopped');
  });

  it('refuses to share a worker id with another running Worker of the process', async () => {
    const q1 = defineWorkflow({ name: 'on-q1', queue: 'q1', run: () => 1 });
    const q2 = defineWorkflow({ name: 'on-q2', queue: 'q2', run: () => 2 });
    const a = h.startWorker([q1], { workerId: 'host-a:1' });
    const b = new Worker({ client: h.client, workflows: [q2], workerId: 'host-a:1', handleSignals: false });
    // Shutting down `a` would release the runs `b` executes (deregistration
    // is per worker id), so they would run twice.
    await expect(b.run()).rejects.toThrow(/workerId "host-a:1" is already used by another running Worker/);
    // The same id against another server is fine.
    const other = new Client({ baseUrl: 'http://other.test', fetch: h.server.fetch });
    const c = new Worker({ client: other, workflows: [q2], workerId: 'host-a:1', handleSignals: false });
    const cRun = c.run();
    await c.shutdown();
    await cRun;
    // Once `a` has stopped, the id is free again.
    await a.shutdown();
    const again = h.startWorker([q2], { workerId: 'host-a:1' });
    await expect((await h.client.start(q2)).result({ timeout: 2_000 })).resolves.toBe(2);
    await again.shutdown();
  });

  it('can be shut down before it was started', async () => {
    const worker = new Worker({ client: h.client, workflows: [defineWorkflow({ name: 'x', run: () => 1 })] });
    await worker.shutdown();
    await expect(worker.run()).rejects.toThrow(/only be called once/);
  });
});

describe('resilience', () => {
  it('keeps polling through transient server errors', async () => {
    h.server.inject('pollTasks', 503, 2);
    h.server.inject('pollTasks', 'network');
    const wf = defineWorkflow({ name: 'resilient', run: () => 'ok' });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await expect(handle.result()).resolves.toBe('ok');
    expect(h.logs.some((l) => l.level === 'warn' && l.message === 'poll failed, retrying')).toBe(true);
  });

  it('backs off when a shutting-down server answers polls immediately', async () => {
    const wf = defineWorkflow({ name: 'idle', run: () => 1 });
    h.startWorker([wf], { pollWaitMs: 1_000 });
    await h.server.until(() => h.server.callsOf('pollTasks').length > 0);
    h.server.close();
    const before = h.server.callsOf('pollTasks').length;
    await delay(1_000);
    // Without back-off this would be hundreds of requests.
    expect(h.server.callsOf('pollTasks').length - before).toBeLessThan(15);
  });

  it('does not crash when a workflow throws synchronously', async () => {
    const wf = defineWorkflow({
      name: 'sync-throw',
      run: () => {
        throw new Error('sync');
      },
    });
    const ok = defineWorkflow({ name: 'fine', run: () => 'fine' });
    h.startWorker([wf, ok]);
    const bad = await h.client.start(wf);
    await expect(bad.result()).rejects.toThrow(/sync/);
    await expect((await h.client.start(ok)).result()).resolves.toBe('fine');
  });

  it('retries a hung heartbeat before the leases expire', async () => {
    let heartbeats = 0;
    // The second heartbeat request never gets an answer.
    const fetchWithHungHeartbeat: typeof fetch = (input, init) => {
      const request = input instanceof Request ? input : new Request(input, init);
      if (new URL(request.url).pathname === '/v1/worker/heartbeat' && ++heartbeats === 2) {
        return new Promise((_, reject) =>
          request.signal.addEventListener('abort', () => reject(request.signal.reason), { once: true }),
        );
      }
      return h.server.fetch(request);
    };
    const client = new Client({ baseUrl: 'http://chibitempo.test', fetch: fetchWithHungHeartbeat });
    let executions = 0;
    const wf = defineWorkflow({
      name: 'hung-heartbeat',
      run: (ctx) =>
        ctx.step('long', async () => {
          executions++;
          await delay(2_000);
          return 'ok';
        }),
    });
    const worker = new Worker({
      client,
      workflows: [wf],
      logger: silentLogger,
      handleSignals: false,
      leaseMs: 1_000,
      pollWaitMs: 200,
    });
    void worker.run();
    try {
      const handle = await client.start(wf);
      await expect(handle.result()).resolves.toBe('ok');
      expect(executions).toBe(1);
      expect(h.server.run(handle.id).attempt).toBe(1);
      expect(heartbeats).toBeGreaterThan(2);
    } finally {
      await worker.shutdown();
    }
  });

  it('heartbeats leases while a long step runs', async () => {
    const wf = defineWorkflow({ name: 'long-step', run: (ctx) => ctx.step('w', () => delay(1_200).then(() => 'ok')) });
    h.startWorker([wf], { leaseMs: 1_000 });
    const handle = await h.client.start(wf);
    // The lease (1 s) would expire during the step without heartbeats.
    await expect(handle.result()).resolves.toBe('ok');
    expect(h.server.run(handle.id).attempt).toBe(1);
    expect(h.server.callsOf('heartbeat').some((c) => (c.body?.['leases'] as unknown[] | undefined)?.length === 1)).toBe(
      true,
    );
  });
});

describe('schedules', () => {
  it('upserts declared schedules on start', async () => {
    const wf = defineWorkflow({
      name: 'nightly',
      queue: 'maintenance',
      timeout: '1h',
      schedules: [
        { id: 'nightly-backup', cron: '0 3 * * *', timezone: 'Asia/Tokyo', input: { full: true } },
        {
          id: 'hourly',
          cron: '@hourly',
          input: { full: false },
          overlapPolicy: 'allow',
          catchupWindow: '10m',
          paused: true,
        },
      ],
      run: (_ctx, _input: { full: boolean }) => 'ok',
    });
    h.startWorker([wf]);
    await h.server.until(() => h.server.schedules.size === 2);
    expect(h.server.schedules.get('nightly-backup')).toMatchObject({
      workflow: 'nightly',
      queue: 'maintenance',
      cron: '0 3 * * *',
      timezone: 'Asia/Tokyo',
      input: { full: true },
      timeout_ms: 3_600_000,
    });
    expect(h.server.callsOf('upsertSchedule')[1]?.body).toEqual({
      workflow: 'nightly',
      cron: '@hourly',
      queue: 'maintenance',
      input: { full: false },
      timeout_ms: 3_600_000,
      overlap_policy: 'allow',
      catchup_window_ms: 600_000,
      paused: true,
    });
  });

  it('deletes undeclared schedules of its workflows only with pruneSchedules', async () => {
    const seed = (id: string, workflow: string, queue = 'default'): void => {
      h.server.schedules.set(id, {
        id,
        cron: '@daily',
        timezone: 'UTC',
        workflow,
        queue,
        input: null,
        timeout_ms: null,
        metadata: null,
        overlap_policy: 'skip',
        catchup_window_ms: 86_400_000,
        paused: false,
        next_fire_at: null,
        last_fire_at: null,
        last_run_id: null,
        created_at: new Date().toISOString(),
        updated_at: new Date().toISOString(),
      });
    };
    seed('renamed-away', 'backup');
    seed('other-workflow', 'unrelated');
    seed('other-queue', 'backup', 'elsewhere');
    const wf = defineWorkflow({
      name: 'backup',
      schedules: [{ id: 'backup-nightly', cron: '0 3 * * *' }],
      run: () => 1,
    });

    const keeping = h.startWorker([wf]);
    await h.server.until(() => h.server.schedules.has('backup-nightly'));
    await keeping.shutdown();
    expect([...h.server.schedules.keys()].sort()).toEqual([
      'backup-nightly',
      'other-queue',
      'other-workflow',
      'renamed-away',
    ]);

    h.startWorker([wf], { pruneSchedules: true });
    await h.server.until(() => !h.server.schedules.has('renamed-away'));
    expect([...h.server.schedules.keys()].sort()).toEqual(['backup-nightly', 'other-queue', 'other-workflow']);
    expect(h.logs.some((l) => l.message === 'schedule deleted: no longer declared')).toBe(true);
  });
});
