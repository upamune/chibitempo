import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { Client, defineWorkflow, silentLogger, Worker } from '../../src/index.js';
import { captureLogger, createHarness, delay, type Harness } from '../support/harness.js';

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
    // (With a concurrency limit, so that the worker does not warn about the lack of one.)
    const emails = defineWorkflow({ name: 'send-email', queue: 'emails', concurrency: 5, run: () => 1 });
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

  it('warns when several workflows share it and none limits its concurrency', async () => {
    const x = defineWorkflow({ name: 'x', run: () => 1 });
    const y = defineWorkflow({ name: 'y', run: () => 2 });
    h.startWorker([x, y]);
    await h.server.until(() => h.server.callsOf('pollTasks').length > 1);
    expect(h.logs.filter((l) => l.level === 'warn')).toEqual([
      {
        level: 'warn',
        message: expect.stringMatching(
          /^none of the 2 workflows of this worker limits its concurrency, so long-running runs of one of them can take all 10 slots of this worker, and the runs of the others wait until a slot frees up .* set defineWorkflow\(\{ concurrency \}\)/,
        ),
        fields: { workflows: ['x', 'y'], concurrency: 10 },
      },
    ]);
  });

  it('does not warn about concurrency for a single workflow, or when one of them is limited', async () => {
    const x = defineWorkflow({ name: 'x', run: () => 1 });
    const limited = defineWorkflow({ name: 'limited', concurrency: 2, run: () => 2 });
    h.startWorker([x]);
    h.startWorker([x, limited], { workerId: 'second' });
    await h.server.until(() => h.server.callsOf('pollTasks').length > 3);
    expect(h.logs.filter((l) => l.level === 'warn')).toEqual([]);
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

  it('shuts down gracefully on SIGHUP (a closed terminal) too', async () => {
    const wf = defineWorkflow({ name: 'hup', run: (ctx) => ctx.step('w', () => delay(300).then(() => 'ok')) });
    const before = process.listenerCount('SIGHUP');
    const worker = new Worker({ client: h.client, workflows: [wf], logger: captureLogger(h.logs), pollWaitMs: 100 });
    const running = worker.run();
    expect(process.listenerCount('SIGHUP')).toBe(before + 1);
    const handle = await h.client.start(wf);
    await h.server.until(() => worker.activeRuns === 1);
    process.emit('SIGHUP', 'SIGHUP');
    await running;
    // Gracefully: the run in progress finished first.
    expect(h.server.run(handle.id).status).toBe('completed');
    expect(process.listenerCount('SIGHUP')).toBe(before);
    expect(h.logs).toContainEqual(
      expect.objectContaining({ level: 'info', message: expect.stringMatching(/^received SIGHUP, shutting down/) }),
    );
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

  /** A step function that takes `stopMs` to return once its signal is aborted (like a command in its kill grace). */
  function slowToStop(events: string[], label: string, stopMs: number) {
    return ({ signal }: { signal: AbortSignal }): Promise<string> => {
      events.push(`${label}:start`);
      return new Promise((_, reject) =>
        signal.addEventListener('abort', () =>
          setTimeout(() => {
            events.push(`${label}:stopped`);
            reject(signal.reason);
          }, stopMs),
        ),
      );
    };
  }

  it('hands a run back only once its stopped step has returned, keeping the lease until then', async () => {
    const events: string[] = [];
    const slow = defineWorkflow({ name: 'slow-stop', run: (ctx) => ctx.step('w', slowToStop(events, 'a', 1_500)) });
    const a = h.startWorker([slow], { shutdownGraceMs: 50 });
    const handle = await h.client.start(slow);
    await h.server.until(() => events.includes('a:start'));
    const other = defineWorkflow({
      name: 'slow-stop',
      run: (ctx) =>
        ctx.step('w', () => {
          events.push('b:start');
          return 'b';
        }),
    });
    h.startWorker([other], { workerId: 'b' });
    // The stop takes longer than the 1 s lease: it is kept alive meanwhile.
    await a.shutdown();
    expect(events.slice(0, 2)).toEqual(['a:start', 'a:stopped']);
    await expect(handle.result()).resolves.toBe('b');
    expect(events).toEqual(['a:start', 'a:stopped', 'b:start']);
    expect(h.server.callsOf('releaseRun')).toHaveLength(1);
    expect(h.server.callsOf('failStep')).toHaveLength(0);
  });

  it('does not wait longer than stepStopTimeoutMs for a step that ignores its signal', async () => {
    const wf = defineWorkflow({ name: 'stubborn', run: (ctx) => ctx.step('w', () => new Promise<never>(() => {})) });
    const worker = h.startWorker([wf], { shutdownGraceMs: 50, stepStopTimeoutMs: 200 });
    const handle = await h.client.start(wf);
    await h.server.until(() => worker.activeRuns === 1);
    const startedAt = Date.now();
    await worker.shutdown();
    expect(Date.now() - startedAt).toBeLessThan(1_000);
    expect(h.server.run(handle.id)).toMatchObject({ status: 'pending', lease_id: null });
    expect(h.logs).toContainEqual(
      expect.objectContaining({
        level: 'warn',
        message: 'steps still running after the run was stopped; not waiting for them any longer',
        fields: expect.objectContaining({ steps: ['w'], waited_ms: 200 }),
      }),
    );
    // Once stopped, the worker says that the step still runs in this process
    // (without handleSignals, it does not exit the process itself).
    expect(h.logs.filter((l) => l.level === 'error')).toEqual([
      {
        level: 'error',
        message: expect.stringMatching(
          /^1 step function\(s\) ignored their abort signal for longer than stepStopTimeoutMs and still run in this process, .* exit the process now/,
        ),
        fields: { steps: [`${handle.id}/w`] },
      },
    ]);
  });

  it('reports the functions of timed-out steps that still run when the worker stops, and only those', async () => {
    for (const returns of [true, false]) {
      let finish: () => void = () => {};
      // The step times out and the run fails, while its function keeps running.
      const wf = defineWorkflow({
        name: `timed-out-step-${returns}`,
        run: (ctx) =>
          ctx.step(
            'w',
            { timeout: '100ms', retry: { maxAttempts: 1 } },
            () => new Promise<void>((resolve) => (finish = resolve)),
          ),
      });
      const worker = h.startWorker([wf]);
      const handle = await h.client.start(wf);
      await expect(handle.result()).rejects.toThrow();
      await h.server.until(() => worker.activeRuns === 0);
      if (returns) {
        finish();
        await delay(50);
      }
      const errors = h.logs.length;
      await worker.shutdown();
      expect(h.logs.slice(errors).filter((l) => l.level === 'error')).toEqual(
        returns ? [] : [expect.objectContaining({ fields: { steps: [`${handle.id}/w`] } })],
      );
      finish();
    }
  });

  it("keeps a stopped run's concurrency slot until its step has returned", async () => {
    const events: string[] = [];
    const wf = defineWorkflow<string>({
      name: 'one-at-a-time',
      concurrency: 1,
      run: (ctx, label) => ctx.step('w', label === 'first' ? slowToStop(events, 'first', 500) : () => 'second'),
    });
    h.startWorker([wf]);
    const first = await h.client.start(wf, 'first');
    await h.server.until(() => events.includes('first:start'));
    await first.cancel('enough');
    const second = await h.client.start(wf, 'second');
    await expect(second.result()).resolves.toBe('second');
    expect(events).toEqual(['first:start', 'first:stopped']);
    // The second run was leased only once the cancelled one had stopped its step.
    expect(
      h.logs.findIndex((l) => l.message === 'execution finished' && l.fields?.['run_id'] === first.id),
    ).toBeLessThan(h.logs.findIndex((l) => l.message === 'run leased' && l.fields?.['run_id'] === second.id));
  });

  it('starts a run leased again only once the stale execution of it has stopped its step', async () => {
    const events: string[] = [];
    let calls = 0;
    const wf = defineWorkflow({
      name: 'leased-again',
      run: (ctx) =>
        ctx.step('w', async () => {
          const n = ++calls;
          events.push(`start:${n}`);
          // Ignores its signal, like a command in its kill grace period.
          await delay(600);
          events.push(`end:${n}`);
          return n;
        }),
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await h.server.until(() => events.includes('start:1'));
    // The lease expires (e.g. heartbeats were lost) and the run is leased to this worker again.
    h.server.run(handle.id).lease_expires_at = Date.now() - 1;
    h.server.notifyChange();
    await expect(handle.result()).resolves.toBe(2);
    expect(events).toEqual(['start:1', 'end:1', 'start:2', 'end:2']);
  });

  it('starts no new step once shutdown began: the run is handed back at the step boundary', async () => {
    const events: string[] = [];
    const wf = defineWorkflow({
      name: 'two-steps',
      async run(ctx) {
        await ctx.step('one', () => delay(200).then(() => events.push('one')));
        await ctx.step('two', () => events.push('two'));
        return 'done';
      },
    });
    const worker = h.startWorker([wf], { shutdownGraceMs: 5_000 });
    const handle = await h.client.start(wf);
    await h.server.until(() => worker.activeRuns === 1);
    const startedAt = Date.now();
    await worker.shutdown();
    // Did not wait for the grace period, and step one finished and was recorded.
    expect(Date.now() - startedAt).toBeLessThan(2_000);
    expect(events).toEqual(['one']);
    expect(h.server.stepsOf(handle.id).map((s) => [s.key, s.status])).toEqual([['one', 'completed']]);
    expect(h.server.run(handle.id)).toMatchObject({ status: 'pending', lease_id: null });
    expect(h.server.callsOf('suspendRun')).toHaveLength(0);
    // The next worker goes on with step two.
    h.startWorker([wf]);
    await expect(handle.result()).resolves.toBe('done');
    expect(events).toEqual(['one', 'two']);
  });

  it('can be shut down before it was started', async () => {
    const worker = new Worker({ client: h.client, workflows: [defineWorkflow({ name: 'x', run: () => 1 })] });
    await worker.shutdown();
    await expect(worker.run()).rejects.toThrow(/only be called once/);
  });
});
