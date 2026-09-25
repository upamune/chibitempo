import { afterAll, afterEach, beforeAll, describe, expect, it } from 'vitest';
import {
  type AnyWorkflow,
  ChildRunFailedError,
  type Client,
  createConsoleLogger,
  defineWorkflow,
  IdempotencyConflictError,
  NonRetryableError,
  RunCancelledError,
  RunFailedError,
  SignalTimeoutError,
  type StepFailedError,
  Worker,
  type WorkerOptions,
} from '../../src/index.js';
import { delay, serverAvailable, TestServer, waitFor } from './harness.js';

describe.skipIf(!serverAvailable)('features (real server)', () => {
  let server: TestServer;
  let client: Client;
  const workers: Worker[] = [];

  function startWorker(workflows: AnyWorkflow[], options: Partial<WorkerOptions> = {}): Worker {
    const worker = new Worker({
      client,
      workflows,
      handleSignals: false,
      leaseMs: 5_000,
      pollWaitMs: 1_000,
      shutdownGraceMs: 2_000,
      logger: createConsoleLogger({ level: 'warn' }),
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

  afterEach(async () => {
    await Promise.all(workers.splice(0).map((w) => w.shutdown()));
  });

  afterAll(async () => {
    await server?.dispose();
  });

  it('runs a basic workflow and records its history', async () => {
    const wf = defineWorkflow({
      name: 'e2e-basic',
      async run(ctx, input: { a: number; b: number }) {
        const sum = await ctx.step('add', () => input.a + input.b);
        const doubled = await ctx.step('double', () => sum * 2);
        return { sum, doubled };
      },
    });
    startWorker([wf]);
    const handle = await client.start(wf, { a: 2, b: 3 }, { metadata: { source: 'e2e' } });
    expect(handle.created).toBe(true);
    await expect(handle.result({ timeout: '30s' })).resolves.toEqual({ sum: 5, doubled: 10 });

    const run = await client.runs.get(handle.id);
    expect(run).toMatchObject({ status: 'completed', input: { a: 2, b: 3 }, metadata: { source: 'e2e' }, attempt: 1 });
    const steps = await client.runs.steps(handle.id);
    expect(steps.map((s) => [s.key, s.status, s.output])).toEqual([
      ['add', 'completed', 5],
      ['double', 'completed', 10],
    ]);
    const events = await client.runs.events(handle.id);
    const types = events.items.map((e) => e.type);
    expect(types[0]).toBe('run.created');
    expect(types).toContain('run.started');
    expect(types.at(-1)).toBe('run.completed');

    const listed: string[] = [];
    for await (const summary of client.runs.iterate({ workflow: 'e2e-basic', pageSize: 1 })) {
      listed.push(summary.id);
    }
    expect(listed).toEqual([handle.id]);
    const finished = await client.runs.list({ workflow: 'e2e-basic', status: ['completed', 'failed'] });
    expect(finished.items.map((r) => r.id)).toEqual([handle.id]);
    const unfinished = await client.runs.list({ workflow: 'e2e-basic', status: ['pending', 'running', 'suspended'] });
    expect(unfinished.items).toEqual([]);
  });

  it('runs parallel branches with Promise.all while one branch sleeps durably', async () => {
    const executions: string[] = [];
    const wf = defineWorkflow({
      name: 'e2e-parallel',
      async run(ctx, input: { items: number[] }) {
        const [squares, waited, label] = await Promise.all([
          Promise.all(
            input.items.map((n) =>
              ctx.step(`square-${n}`, () => {
                executions.push(`square-${n}`);
                return n * n;
              }),
            ),
          ),
          ctx.sleep('cool-down', '1s').then(() => 'slept'),
          ctx.step('label', async () => {
            executions.push('label');
            await delay(50);
            return 'squares';
          }),
        ]);
        const total = await ctx.step('sum', () => {
          executions.push('sum');
          return squares.reduce((a, b) => a + b, 0);
        });
        return { [label]: squares, total, waited };
      },
    });
    startWorker([wf]);
    const handle = await client.start(wf, { items: [1, 2, 3] });
    // The other branches finish first; then the run waits for the sleep without holding a worker slot.
    await waitFor(async () => (await handle.describe()).status === 'suspended', 20_000, 'suspension');
    await expect(handle.result({ timeout: '30s' })).resolves.toEqual({
      squares: [1, 4, 9],
      total: 14,
      waited: 'slept',
    });
    // Every step ran exactly once although the workflow function was executed twice.
    expect(executions.sort()).toEqual(['label', 'square-1', 'square-2', 'square-3', 'sum']);
    expect((await handle.describe()).attempt).toBe(2);
    const steps = await client.runs.steps(handle.id);
    expect(steps.map((s) => s.key).sort()).toEqual(['cool-down', 'label', 'square-1', 'square-2', 'square-3', 'sum']);
    expect(steps.every((s) => s.status === 'completed')).toBe(true);
  });

  it('de-duplicates starts with an idempotency key', async () => {
    const first = await client.start('e2e-idempotent', { n: 1 }, { idempotencyKey: 'e2e:order-42' });
    const second = await client.start('e2e-idempotent', { n: 2 }, { idempotencyKey: 'e2e:order-42' });
    expect(second.id).toBe(first.id);
    expect([first.created, second.created]).toEqual([true, false]);
    expect((await second.describe()).input).toEqual({ n: 1 });
    await first.cancel();
  });

  it("refuses to return another workflow's run for a reused idempotency key", async () => {
    const a = defineWorkflow({ name: 'e2e-idem-a', run: () => ({ invoice: 1 }) });
    const b = defineWorkflow({ name: 'e2e-idem-b', run: () => ({ receipt: 'r' }) });
    const first = await client.start(a, undefined, { idempotencyKey: 'e2e-order-42', delay: '1h' });
    const err = await client.start(b, undefined, { idempotencyKey: 'e2e-order-42' }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(IdempotencyConflictError);
    expect(err).toMatchObject({ existingRunId: first.id, existingWorkflow: 'e2e-idem-a', workflow: 'e2e-idem-b' });
    await first.cancel();
  });

  describe('replay determinism', () => {
    it('does not crash the worker when a step fails before it is awaited', async () => {
      const unhandled: unknown[] = [];
      const onUnhandled = (reason: unknown): void => {
        unhandled.push(reason);
      };
      process.on('unhandledRejection', onUnhandled);
      try {
        const wf = defineWorkflow({
          name: 'e2e-late-await',
          async run(ctx) {
            const slow = ctx.step('slow', async () => {
              await delay(300);
              return 1;
            });
            const failing = ctx.step('fail', () => {
              throw new NonRetryableError('nope');
            });
            try {
              await slow;
              await failing;
              return 'unreachable';
            } catch (err) {
              await ctx.sleep('nap', '100ms');
              return (err as StepFailedError).stepKey;
            }
          },
        });
        startWorker([wf]);
        const handle = await client.start(wf);
        await expect(handle.result({ timeout: '30s' })).resolves.toBe('fail');
        expect((await handle.describe()).attempt).toBe(2);
        expect(unhandled).toEqual([]);
      } finally {
        process.off('unhandledRejection', onUnhandled);
      }
    });

    it('records an in-flight step before failing the run', async () => {
      let charges = 0;
      const wf = defineWorkflow({
        name: 'e2e-charge-then-fail',
        async run(ctx) {
          ctx
            .step('charge', async () => {
              await delay(300);
              charges++;
              return 'charged';
            })
            .catch(() => {});
          if (!(await ctx.step('validate', () => false))) {
            throw new Error('validation failed');
          }
        },
      });
      startWorker([wf]);
      const handle = await client.start(wf);
      await expect(handle.result({ timeout: '30s' })).rejects.toThrow(/validation failed/);
      const steps = await client.runs.steps(handle.id);
      expect(steps.map((s) => [s.key, s.status])).toEqual([
        ['validate', 'completed'],
        ['charge', 'completed'],
      ]);
      await handle.retry();
      await expect(handle.result({ timeout: '30s' })).rejects.toThrow(/validation failed/);
      expect(charges).toBe(1);
    });

    it('gives the results of concurrent branches to the same items on replay', async () => {
      const wf = defineWorkflow({
        name: 'e2e-per-item',
        async run(ctx, input: { ids: number[] }) {
          const items = await Promise.all(
            input.ids.map(async (id) => {
              const fetched = await ctx.step('fetch', async () => {
                await delay(id === 1 ? 400 : 50);
                return id;
              });
              const doubled = await ctx.step('double', () => ({ id: fetched, doubled: fetched * 2 }));
              return { id, fetched, doubled };
            }),
          );
          await ctx.sleep('pause', '300ms');
          return items;
        },
      });
      startWorker([wf]);
      const handle = await client.start(wf, { ids: [1, 2] });
      await expect(handle.result({ timeout: '30s' })).resolves.toEqual([
        { id: 1, fetched: 1, doubled: { id: 1, doubled: 2 } },
        { id: 2, fetched: 2, doubled: { id: 2, doubled: 4 } },
      ]);
      expect((await handle.describe()).attempt).toBe(2);
    });

    it('takes the same Promise.race branch on replay', async () => {
      const wf = defineWorkflow({
        name: 'e2e-signal-race',
        async run(ctx) {
          const decision = await Promise.race([
            ctx.waitForSignal('cancel', { timeout: '1500ms' }).then(
              () => 'cancelled',
              () => 'timeout',
            ),
            ctx.waitForSignal('approve').then(() => 'approved'),
          ]);
          const recorded = await ctx.step('act', () => decision);
          await ctx.sleep('later', '2500ms');
          return { now: decision, recorded };
        },
      });
      startWorker([wf]);
      const handle = await client.start(wf);
      await waitFor(async () => (await handle.describe()).status === 'suspended', 20_000, 'suspension');
      await handle.signal('approve');
      await expect(handle.result({ timeout: '30s' })).resolves.toEqual({ now: 'approved', recorded: 'approved' });
      const steps = await client.runs.steps(handle.id);
      expect(steps.find((s) => s.key === 'signal:cancel')?.status).toBe('timed_out');
    });
  });

  describe('signals', () => {
    const approval = defineWorkflow({
      name: 'e2e-approval',
      async run(ctx, input: { timeoutMs?: number }) {
        const decision = await ctx.waitForSignal<{ approved: boolean }>(
          'decision',
          input.timeoutMs === undefined ? {} : { timeout: input.timeoutMs },
        );
        return decision.approved ? 'approved' : 'rejected';
      },
    });

    it('delivers a signal sent before the workflow waits', async () => {
      const handle = await client.start(approval, {}, { delay: '500ms' });
      const sent = await handle.signal('decision', { approved: true });
      expect(sent.delivered_to_step).toBeNull();
      startWorker([approval]);
      await expect(handle.result({ timeout: '30s' })).resolves.toBe('approved');
    });

    it('wakes a suspended run when the signal arrives', async () => {
      startWorker([approval]);
      const handle = await client.start(approval, {});
      await waitFor(async () => (await handle.describe()).status === 'suspended', 20_000, 'suspension');
      const sent = await handle.signal('decision', { approved: false }, { idempotencyKey: 'once' });
      expect(sent.delivered_to_step).toBe('signal:decision');
      await expect(handle.result({ timeout: '30s' })).resolves.toBe('rejected');
      // Retrying the delivery (its response lost) after the run finished.
      const again = await handle.signal('decision', { approved: false }, { idempotencyKey: 'once' });
      expect(again).toEqual({ ...sent, duplicate: true });
    });

    it('throws SignalTimeoutError when the wait times out', async () => {
      startWorker([approval]);
      const handle = await client.start(approval, { timeoutMs: 500 });
      const err = await handle.result({ timeout: '30s' }).catch((e: unknown) => e);
      expect(err).toBeInstanceOf(RunFailedError);
      expect((err as RunFailedError).info).toMatchObject({
        name: 'SignalTimeoutError',
        data: { signal: 'decision', step_key: 'signal:decision', timeout_ms: 500 },
      });
      const [step] = await client.runs.steps(handle.id);
      expect(step?.status).toBe('timed_out');
    });

    it('tells a signal without payload apart from a timeout', async () => {
      const wf = defineWorkflow({
        name: 'e2e-payloadless-signal',
        async run(ctx) {
          try {
            return { payload: await ctx.waitForSignal('go', { timeout: '1h' }) };
          } catch (err) {
            if (err instanceof SignalTimeoutError) return 'timed out';
            throw err;
          }
        },
      });
      startWorker([wf]);
      const handle = await client.start(wf);
      await waitFor(async () => (await handle.describe()).status === 'suspended', 20_000, 'suspension');
      await handle.signal('go');
      await expect(handle.result({ timeout: '30s' })).resolves.toEqual({ payload: null });
    });
  });

  describe('child workflows', () => {
    const child = defineWorkflow({
      name: 'e2e-child',
      async run(ctx, input: { n: number }) {
        if (input.n < 0) {
          throw new RangeError('n must not be negative');
        }
        return ctx.step('square', () => input.n * input.n);
      },
    });
    const parent = defineWorkflow({
      name: 'e2e-parent',
      async run(ctx, input: { n: number }) {
        try {
          const squared = await ctx.invoke('child', child, { n: input.n });
          return { ok: squared };
        } catch (err) {
          if (err instanceof ChildRunFailedError) {
            return { failed: err.childError?.message ?? err.message };
          }
          throw err;
        }
      },
    });

    it('returns the child output', async () => {
      startWorker([parent, child], { concurrency: 2 });
      const handle = await client.start(parent, { n: 7 });
      await expect(handle.result({ timeout: '30s' })).resolves.toEqual({ ok: 49 });
      const children = await client.runs.list({ parentRunId: handle.id });
      expect(children.items).toHaveLength(1);
      expect(children.items[0]).toMatchObject({ workflow: 'e2e-child', status: 'completed', parent_step_key: 'child' });
    });

    it('surfaces child failures as ChildRunFailedError', async () => {
      startWorker([parent, child], { concurrency: 2 });
      const handle = await client.start(parent, { n: -1 });
      await expect(handle.result({ timeout: '30s' })).resolves.toEqual({ failed: 'n must not be negative' });
      const children = await client.runs.list({ parentRunId: handle.id });
      expect(children.items[0]).toMatchObject({ workflow: 'e2e-child', status: 'failed' });
    });

    it('cancels the child when the waiting parent is cancelled', async () => {
      // Only the parent's workflow is served, so the child stays pending.
      startWorker([parent]);
      const handle = await client.start(parent, { n: 3 });
      await waitFor(async () => (await handle.describe()).status === 'suspended', 20_000, 'parent suspension');
      const [pending] = (await client.runs.list({ parentRunId: handle.id })).items;
      expect(pending?.status).toBe('pending');

      await handle.cancel('no longer needed');
      await expect(handle.result()).rejects.toBeInstanceOf(RunCancelledError);
      const cancelledChild = await client.runs.get(pending?.id ?? '');
      expect(cancelledChild.status).toBe('cancelled');
      expect(cancelledChild.error?.message).toBe('parent run cancelled');
    });
  });

  it('fires, pauses, resumes and triggers a schedule managed with the client', async () => {
    const fired: string[] = [];
    const report = defineWorkflow({
      name: 'e2e-report',
      run: (ctx, input: { kind: string }) => {
        fired.push(ctx.runId);
        return `${input.kind} report`;
      },
    });
    startWorker([report]);
    const id = 'e2e-client-schedule';
    try {
      const created = await client.schedules.upsert(id, {
        workflow: report,
        cron: '* * * * * *',
        input: { kind: 'hourly' },
        timezone: 'Asia/Tokyo',
      });
      expect(created).toMatchObject({ id, workflow: 'e2e-report', timezone: 'Asia/Tokyo', paused: false });
      expect(created.next_fire_at).not.toBeNull();
      await waitFor(() => fired.length >= 1, 20_000, 'first firing');

      const paused = await client.schedules.pause(id);
      expect(paused).toMatchObject({ paused: true, next_fire_at: null });
      // A run fired just before the pause may still be queued or executing.
      await waitFor(
        async () => {
          const runs = await client.runs.list({ scheduleId: id });
          return runs.items.every((r) => r.status === 'completed');
        },
        10_000,
        'scheduled runs to finish',
      );
      const firedBefore = fired.length;

      const triggered = await client.schedules.trigger<string>(id);
      await expect(triggered.result({ timeout: '30s' })).resolves.toBe('hourly report');
      expect(fired).toHaveLength(firedBefore + 1);
      expect((await client.schedules.get(id)).last_run_id).toBe(triggered.id);

      const reasoned = await client.schedules.pause(id, { reason: 'e2e maintenance' });
      expect(reasoned).toMatchObject({ paused: true, paused_reason: 'e2e maintenance' });
      const resumed = await client.schedules.resume(id);
      expect(resumed).toMatchObject({ paused: false, paused_reason: null });
      await waitFor(() => fired.length >= firedBefore + 2, 20_000, 'a firing after resume');
      expect((await client.schedules.list()).map((s) => s.id)).toContain(id);
    } finally {
      await client.schedules.delete(id);
    }
    await expect(client.schedules.get(id)).rejects.toMatchObject({ status: 404, code: 'not_found' });
  });

  it('fires cron schedules declared on a workflow', async () => {
    const ticks: number[] = [];
    const tick = defineWorkflow({
      name: 'e2e-tick',
      schedules: [{ id: 'e2e-every-second', cron: '* * * * * *', input: { from: 'cron' } }],
      async run(ctx, input: { from: string }) {
        expect(input.from).toBe('cron');
        ticks.push(await ctx.step('tick', () => Date.now()));
      },
    });
    startWorker([tick]);
    try {
      await waitFor(() => ticks.length >= 2, 20_000, 'two schedule firings');
      const schedule = await client.schedules.get('e2e-every-second');
      expect(schedule).toMatchObject({ workflow: 'e2e-tick', cron: '* * * * * *', paused: false });
      const runs = await client.runs.list({ scheduleId: 'e2e-every-second' });
      expect(runs.items.length).toBeGreaterThanOrEqual(2);
    } finally {
      await client.schedules.delete('e2e-every-second');
    }
  });

  it('enforces worker and per-workflow concurrency limits', async () => {
    const probe = { limited: 0, limitedMax: 0, all: 0, allMax: 0 };
    const busy = async (limited: boolean): Promise<void> => {
      probe.all++;
      probe.allMax = Math.max(probe.allMax, probe.all);
      if (limited) {
        probe.limited++;
        probe.limitedMax = Math.max(probe.limitedMax, probe.limited);
      }
      await delay(150);
      probe.all--;
      if (limited) {
        probe.limited--;
      }
    };
    const serial = defineWorkflow({
      name: 'e2e-serial',
      concurrency: 1,
      run: (ctx) => ctx.step('w', () => busy(true)),
    });
    const free = defineWorkflow({ name: 'e2e-free', run: (ctx) => ctx.step('w', () => busy(false)) });
    startWorker([serial, free], { concurrency: 3 });
    const handles = await Promise.all([
      ...Array.from({ length: 4 }, () => client.start(serial)),
      ...Array.from({ length: 6 }, () => client.start(free)),
    ]);
    await Promise.all(handles.map((h) => h.result({ timeout: '30s' })));
    // Each run was leased exactly once: none was lost with an abandoned poll
    // response (it would have waited for its lease to expire and be leased again).
    const attempts = await Promise.all(handles.map(async (h) => (await h.describe()).attempt));
    expect(attempts).toEqual(handles.map(() => 1));
    expect(probe.limitedMax).toBe(1);
    expect(probe.allMax).toBeLessThanOrEqual(3);
    expect(probe.allMax).toBeGreaterThan(1);
  });

  it('lists the worker and reports stats', async () => {
    const wf = defineWorkflow({ name: 'e2e-stats', run: () => 'ok' });
    const worker = startWorker([wf]);
    await expect((await client.start(wf)).result({ timeout: '30s' })).resolves.toBe('ok');
    const workersSeen = await client.workers();
    expect(workersSeen.map((w) => w.worker_id)).toContain(worker.workerId);
    const stats = await client.stats();
    expect(stats.runs.completed).toBeGreaterThanOrEqual(1);
  });
});
