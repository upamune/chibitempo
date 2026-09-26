import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { type AnyWorkflow, Client, defineWorkflow, silentLogger, Worker } from '../../src/index.js';
import { captureLogger, createHarness, delay, type Harness, type LogEntry } from '../support/harness.js';

let h: Harness;

/** Blocks the event loop for `ms`, like a synchronous computation. */
function busy(ms: number): void {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    // spin
  }
}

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
    // Held here: a `Request`'s signal follows the caller's only through a weak
    // reference, so a hung request nothing else refers to could be garbage
    // collected before its timeout aborts it, and then it would never settle.
    const hung: Request[] = [];
    // The second heartbeat request never gets an answer.
    const fetchWithHungHeartbeat: typeof fetch = (input, init) => {
      const request = input instanceof Request ? input : new Request(input, init);
      if (new URL(request.url).pathname === '/v1/worker/heartbeat' && ++heartbeats === 2) {
        hung.push(request);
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
        paused_reason: null,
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

describe('requests the server did not process (503 / 507)', () => {
  const nightly = defineWorkflow({
    name: 'nightly',
    schedules: [{ id: 'nightly', cron: '0 3 * * *' }],
    run: () => 'ran',
  });

  it('executes runs while the server takes no schedules (507), and registers them later', async () => {
    h.server.faultRetryAfter = '1';
    h.server.inject('upsertSchedule', 507, 2);
    h.startWorker([nightly]);
    // The worker polls meanwhile.
    const handle = await h.client.start(nightly);
    await expect(handle.result()).resolves.toBe('ran');
    expect(h.server.schedules.has('nightly')).toBe(false);
    expect(h.logs).toContainEqual(
      expect.objectContaining({
        level: 'warn',
        message: expect.stringMatching(/disk is nearly full, so it takes no new schedules for now/),
      }),
    );
    // Retried after the server's Retry-After, until it takes the schedule.
    await h.server.until(() => h.server.schedules.has('nightly'), 5_000);
    expect(h.server.callsOf('upsertSchedule')).toHaveLength(3);
  });

  it('stops, rejecting run(), when the server rejects a schedule registered later', async () => {
    let upserts = 0;
    const client = new Client({
      baseUrl: 'http://chibitempo.test',
      fetch: async (input, init) => {
        const request = input instanceof Request ? input : new Request(input, init);
        if (new URL(request.url).pathname.startsWith('/v1/schedules/') && ++upserts <= 2) {
          const [status, code] = upserts === 1 ? [507, 'insufficient_storage'] : [400, 'invalid_request'];
          return new Response(JSON.stringify({ status, code, title: 'Error', detail: 'no', type: 'about:blank' }), {
            status,
            headers: { 'content-type': 'application/problem+json' },
          });
        }
        return h.server.fetch(request);
      },
    });
    const worker = new Worker({ client, workflows: [nightly], logger: silentLogger, handleSignals: false });
    await expect(worker.run()).rejects.toMatchObject({ name: 'ApiError', status: 400 });
    expect(upserts).toBe(2);
  });

  it("waits for the server's Retry-After before polling again", async () => {
    const polls: number[] = [];
    const client = new Client({
      baseUrl: 'http://chibitempo.test',
      fetch: (input, init) => {
        const request = input instanceof Request ? input : new Request(input, init);
        if (new URL(request.url).pathname === '/v1/worker/poll') {
          polls.push(Date.now());
        }
        return h.server.fetch(request);
      },
    });
    h.server.faultRetryAfter = '1';
    h.server.inject('pollTasks', 503);
    const wf = defineWorkflow({ name: 'patient', run: () => 1 });
    const worker = new Worker({ client, workflows: [wf], logger: silentLogger, handleSignals: false, pollWaitMs: 200 });
    void worker.run();
    try {
      await h.server.until(() => polls.length >= 2, 3_000);
      // Without Retry-After the next poll would follow after ~0.1 s.
      expect((polls[1] ?? 0) - (polls[0] ?? 0)).toBeGreaterThanOrEqual(950);
    } finally {
      await worker.shutdown();
    }
  });
});

describe('workflow timeouts in polls', () => {
  it('sends the definition timeout of each workflow', async () => {
    const timed = defineWorkflow({ name: 'timed', timeout: '90s', run: () => 1 });
    const limited = defineWorkflow({ name: 'limited', timeout: 1_500, concurrency: 2, run: () => 2 });
    const untimed = defineWorkflow({ name: 'untimed', run: () => 3 });
    h.startWorker([timed, limited, untimed]);
    await h.server.until(() => h.server.callsOf('pollTasks').length > 0);
    expect(h.server.callsOf('pollTasks')[0]?.body?.['workflows']).toEqual([
      { name: 'timed', default_timeout_ms: 90_000 },
      { name: 'limited', max_tasks: 2, default_timeout_ms: 1_500 },
      { name: 'untimed' },
    ]);
  });

  it('leaves default_timeout_ms out once a server rejects it (it predates it)', async () => {
    const polls: Array<Record<string, unknown>> = [];
    // What a server without the field answers (its JSON parser denies unknown fields).
    const olderServer: typeof fetch = async (input, init) => {
      const request = input instanceof Request ? input : new Request(input, init);
      if (new URL(request.url).pathname === '/v1/worker/poll') {
        const body = (await request.clone().json()) as Record<string, unknown>;
        polls.push(body);
        if (JSON.stringify(body).includes('default_timeout_ms')) {
          return new Response(
            JSON.stringify({
              type: 'https://chibitempo.dev/problems/invalid_request',
              title: 'Bad Request',
              status: 400,
              detail:
                'Failed to deserialize the JSON body into the target type: workflows[0].default_timeout_ms: unknown field `default_timeout_ms`, expected `name` or `max_tasks` at line 1 column 80',
              code: 'invalid_request',
            }),
            { status: 400, headers: { 'content-type': 'application/problem+json' } },
          );
        }
      }
      return h.server.fetch(request);
    };
    const client = new Client({ baseUrl: 'http://chibitempo.test', fetch: olderServer });
    const logs: LogEntry[] = [];
    const wf = defineWorkflow({ name: 'timed', timeout: '1m', run: () => 'ok' });
    const worker = new Worker({
      client,
      workflows: [wf],
      logger: captureLogger(logs),
      handleSignals: false,
      pollWaitMs: 200,
    });
    void worker.run();
    try {
      await expect((await client.start(wf)).result()).resolves.toBe('ok');
      expect(polls[0]?.['workflows']).toEqual([{ name: 'timed', default_timeout_ms: 60_000 }]);
      expect(polls.slice(1).every((p) => !JSON.stringify(p).includes('default_timeout_ms'))).toBe(true);
      expect(polls.length).toBeGreaterThan(2);
      expect(logs.filter((l) => /does not know default_timeout_ms/.test(l.message))).toHaveLength(1);
      expect(logs.filter((l) => l.level === 'warn' || l.level === 'error')).toEqual([]);
    } finally {
      await worker.shutdown();
    }
  });
});

describe('leases', () => {
  /** A client whose first poll response with tasks arrives `ms` late (as if the process had been frozen). */
  function lateFirstTasks(ms: number): Client {
    let delayed = false;
    return new Client({
      baseUrl: 'http://chibitempo.test',
      fetch: async (input, init) => {
        const request = input instanceof Request ? input : new Request(input, init);
        const response = await h.server.fetch(request);
        if (!delayed && new URL(request.url).pathname === '/v1/worker/poll') {
          const body = (await response.clone().json()) as { tasks: unknown[] };
          if (body.tasks.length > 0) {
            delayed = true;
            await delay(ms);
          }
        }
        return response;
      },
    });
  }

  /** Starts a worker (fast test settings) on `client`; returns it. */
  function startOn(client: Client, workflows: AnyWorkflow[]): Worker {
    const worker = new Worker({
      client,
      workflows,
      logger: captureLogger(h.logs),
      handleSignals: false,
      pollWaitMs: 200,
      leaseMs: 1_000,
    });
    void worker.run();
    return worker;
  }

  it('drops a task whose lease expired before its poll response was processed', async () => {
    const client = lateFirstTasks(1_300);
    const attempts: number[] = [];
    const wf = defineWorkflow({ name: 'late', run: (ctx) => ctx.step('s', () => attempts.push(ctx.attempt)) });
    const worker = startOn(client, [wf]);
    try {
      const handle = await client.start(wf);
      await expect(handle.result()).resolves.toBe(1);
      // Not started with the expired lease: only the next lease executed the step.
      expect(attempts).toEqual([2]);
      expect(h.logs).toContainEqual({
        level: 'warn',
        message:
          'dropping a task whose lease expired before it could be started (was the process frozen, or its event loop blocked?)',
        fields: {
          run_id: handle.id,
          workflow: 'late',
          lease_expired_ms_ago: expect.any(Number),
          run_status: 'pending',
        },
      });
    } finally {
      await worker.shutdown();
    }
  });

  it('starts a late task once a heartbeat confirms that the server still leases it to the worker', async () => {
    // The server has not reclaimed the lease yet (its timer has not run).
    h.server.reapLeases = false;
    const client = lateFirstTasks(1_300);
    const attempts: number[] = [];
    const wf = defineWorkflow({ name: 'late', run: (ctx) => ctx.step('s', () => attempts.push(ctx.attempt)) });
    const worker = startOn(client, [wf]);
    try {
      const handle = await client.start(wf);
      await expect(handle.result()).resolves.toBe(1);
      expect(attempts).toEqual([1]);
      expect(h.logs.some((l) => l.message.startsWith('dropping a task'))).toBe(false);
    } finally {
      await worker.shutdown();
    }
  });

  it('confirms the lease before starting a step once it may have expired', async () => {
    h.server.reapLeases = false;
    const ran: string[] = [];
    const wf = defineWorkflow({
      name: 'slow-code',
      async run(ctx) {
        await ctx.step('a', () => ran.push('a'));
        // Workflow code blocks the event loop past the lease (1 s): no heartbeat meanwhile.
        busy(1_300);
        await ctx.step('b', () => ran.push('b'));
        return 'done';
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await expect(handle.result()).resolves.toBe('done');
    expect(ran).toEqual(['a', 'b']);
    expect(h.server.run(handle.id).attempt).toBe(1);
    expect(h.logs).toContainEqual(expect.objectContaining({ message: 'lease confirmed before starting a step' }));
  });

  it('does not start a step once the lease turns out to be lost', async () => {
    const ran: Array<[string, number]> = [];
    const wf = defineWorkflow({
      name: 'too-slow',
      async run(ctx) {
        await ctx.step('a', () => ran.push(['a', ctx.attempt]));
        if (ctx.attempt === 1) {
          // Past the lease: the server has handed the run out again by now.
          busy(1_300);
        }
        await ctx.step('b', () => ran.push(['b', ctx.attempt]));
        return 'done';
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await expect(handle.result()).resolves.toBe('done');
    // `b` never ran with the lost lease.
    expect(ran).toEqual([
      ['a', 1],
      ['b', 2],
    ]);
    expect(h.logs.some((l) => /^lease lost/.test(l.message))).toBe(true);
  });
});
