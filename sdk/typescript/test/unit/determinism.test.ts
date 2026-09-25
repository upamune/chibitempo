import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { Client, defineWorkflow, NonRetryableError, StepFailedError, silentLogger, Worker } from '../../src/index.js';
import { createHarness, delay, type Harness } from '../support/harness.js';

let h: Harness;
let unhandled: unknown[];
const onUnhandled = (reason: unknown): void => {
  unhandled.push(reason);
};

beforeEach(() => {
  h = createHarness();
  unhandled = [];
  process.on('unhandledRejection', onUnhandled);
});

afterEach(async () => {
  process.off('unhandledRejection', onUnhandled);
  await h.cleanup();
});

describe('promises handed to workflow code', () => {
  it('do not raise unhandled rejections when they fail before being awaited', async () => {
    const wf = defineWorkflow({
      name: 'late-await',
      async run(ctx) {
        const a = ctx.step('slow', async () => {
          await delay(80);
          return 1;
        });
        const b = ctx.step('fail', () => {
          throw new NonRetryableError('nope');
        });
        try {
          await a;
          await b;
          return 'unreachable';
        } catch (err) {
          return (err as StepFailedError).stepKey;
        }
      },
    });
    h.startWorker([wf]);
    await expect((await h.client.start(wf)).result()).resolves.toBe('fail');
    await delay(20);
    expect(unhandled).toEqual([]);
  });

  it('do not raise unhandled rejections on replay of a recorded failure', async () => {
    const wf = defineWorkflow({
      name: 'late-await-replay',
      async run(ctx) {
        const a = ctx.step('slow', async () => {
          await delay(30);
          return 1;
        });
        const b = ctx.step('fail', () => 0);
        try {
          await a;
          await b;
          return 'unreachable';
        } catch (err) {
          return err instanceof StepFailedError ? err.stepKey : String(err);
        }
      },
    });
    const run = h.server.startRun('late-await-replay');
    h.server.addStep(run.id, {
      key: 'fail',
      kind: 'run',
      status: 'failed',
      attempts: 1,
      error: { name: 'Error', message: 'recorded' },
      completed_at: Date.now(),
    });
    h.startWorker([wf]);
    await expect(h.client.getHandle(run.id).result()).resolves.toBe('fail');
    expect(unhandled).toEqual([]);
  });

  it('do not raise unhandled rejections for a failed durable sleep call', async () => {
    const wf = defineWorkflow({
      name: 'late-await-sleep',
      async run(ctx) {
        const nap = ctx.sleepUntil('nap', 'not a date');
        await ctx.step('a', async () => {
          await delay(20);
        });
        return nap.then(
          () => 'slept',
          (err: unknown) => (err as Error).name,
        );
      },
    });
    h.startWorker([wf]);
    await expect((await h.client.start(wf)).result()).resolves.toBe('RangeError');
    expect(unhandled).toEqual([]);
  });
});

describe('completion waits for in-flight steps', () => {
  it('records an in-flight step before failing the run', async () => {
    let charges = 0;
    const wf = defineWorkflow({
      name: 'charge-then-fail',
      async run(ctx) {
        const charge = ctx.step('charge', async () => {
          await delay(50);
          charges++;
          return 'charged';
        });
        charge.catch(() => {});
        const valid = await ctx.step('validate', () => false);
        if (!valid) {
          throw new Error('validation failed');
        }
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await expect(handle.result()).rejects.toThrow(/validation failed/);
    expect(h.server.stepsOf(handle.id).map((s) => [s.key, s.status])).toEqual([
      ['validate', 'completed'],
      ['charge', 'completed'],
    ]);
    const ops = h.server.calls.filter((c) => c.runId === handle.id).map((c) => c.op);
    expect(ops.lastIndexOf('completeStep')).toBeLessThan(ops.indexOf('failRun'));
    expect(charges).toBe(1);
  });

  it('records an in-flight failing step before completing the run', async () => {
    const wf = defineWorkflow({
      name: 'fail-in-background',
      async run(ctx) {
        ctx
          .step('background', { retry: { maxAttempts: 1 } }, async () => {
            await delay(30);
            throw new Error('late failure');
          })
          .catch(() => {});
        return 'done';
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await expect(handle.result()).resolves.toBe('done');
    expect(h.server.stepsOf(handle.id).map((s) => [s.key, s.status])).toEqual([['background', 'failed']]);
  });
});

describe('replay delivers results in their recorded order', () => {
  it('gives automatically suffixed keys in concurrent branches to the same items on replay', async () => {
    const wf = defineWorkflow({
      name: 'per-item',
      async run(ctx, input: { ids: number[] }) {
        const items = await Promise.all(
          input.ids.map(async (id) => {
            const fetched = await ctx.step('fetch', async () => {
              await delay(id === 1 ? 60 : 5);
              return id;
            });
            const doubled = await ctx.step('double', () => ({ id: fetched, doubled: fetched * 2 }));
            return { id, fetched, doubled };
          }),
        );
        await ctx.sleep('pause', 30);
        return items;
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf, { ids: [1, 2] });
    await expect(handle.result()).resolves.toEqual([
      { id: 1, fetched: 1, doubled: { id: 1, doubled: 2 } },
      { id: 2, fetched: 2, doubled: { id: 2, doubled: 4 } },
    ]);
    expect(h.server.run(handle.id).attempt).toBe(2);
  });

  it('orders results by resolution order, not by the server clock', async () => {
    const wf = defineWorkflow({
      name: 'clock-steps-back',
      async run(ctx, input: { ids: number[] }) {
        const items = await Promise.all(
          input.ids.map(async (id) => {
            const fetched = await ctx.step('fetch', async () => {
              await delay(id === 1 ? 60 : 5);
              // The server clock steps back an hour before `fetch` (id 1)
              // is recorded, after `fetch#2` (id 2) was.
              if (id === 1) {
                h.server.stepClockOffsetMs = -3_600_000;
              }
              return id;
            });
            const doubled = await ctx.step('double', () => ({ id: fetched, doubled: fetched * 2 }));
            return { id, fetched, doubled };
          }),
        );
        await ctx.sleep('pause', 30);
        return items;
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf, { ids: [1, 2] });
    await expect(handle.result()).resolves.toEqual([
      { id: 1, fetched: 1, doubled: { id: 1, doubled: 2 } },
      { id: 2, fetched: 2, doubled: { id: 2, doubled: 4 } },
    ]);
    expect(h.server.run(handle.id).attempt).toBe(2);
    const steps = new Map(h.server.stepsOf(handle.id).map((s) => [s.key, s]));
    // Recorded later, but with an earlier completion time.
    expect(steps.get('fetch')?.seq).toBeGreaterThan(steps.get('fetch#2')?.seq ?? Number.POSITIVE_INFINITY);
    expect(steps.get('fetch')?.completed_at).toBeLessThan(steps.get('fetch#2')?.completed_at ?? 0);
  });

  it('releases a result at once when every earlier resolution is known', async () => {
    // Recording `a` reaches the server only after `b` was recorded.
    let aRecordedAt = Number.POSITIVE_INFINITY;
    const slowA: typeof fetch = async (input, init) => {
      const request = input instanceof Request ? input : new Request(input, init);
      const isA =
        request.method === 'POST' &&
        new URL(request.url).pathname.endsWith('/steps/complete') &&
        ((await request.clone().json()) as { key: string }).key === 'a';
      if (isA) {
        await delay(300);
      }
      const response = await h.server.fetch(request);
      if (isA) {
        aRecordedAt = Date.now();
      }
      return response;
    };
    const client = new Client({ baseUrl: 'http://chibitempo.test', fetch: slowA });
    let bSeenAt = 0;
    const wf = defineWorkflow({
      name: 'no-hold-back',
      async run(ctx) {
        const a = ctx.step('a', () => 'a');
        const b = ctx.step('b', async () => {
          await delay(20);
          return 'b';
        });
        const first = await Promise.race([a, b]);
        bSeenAt = Date.now();
        return { first, both: await Promise.all([a, b]) };
      },
    });
    const worker = new Worker({ client, workflows: [wf], logger: silentLogger, handleSignals: false, pollWaitMs: 200 });
    void worker.run();
    try {
      const handle = await client.start(wf);
      await expect(handle.result()).resolves.toEqual({ first: 'b', both: ['a', 'b'] });
      // `b` (seq 1) was handed over while the call recording `a` was still in flight.
      expect(bSeenAt).toBeLessThan(aRecordedAt);
      const seqs = h.server.stepsOf(handle.id).map((s) => [s.key, s.seq]);
      expect(seqs).toEqual([
        ['b', 1],
        ['a', 2],
      ]);
    } finally {
      await worker.shutdown();
    }
  });

  it('re-reads blocked waits only when an earlier resolution may be unknown', async () => {
    const wf = defineWorkflow({
      name: 'no-needless-rereads',
      async run(ctx) {
        const cancel = ctx.waitForSignal('cancel').then(() => -1);
        const work = (async () => {
          let sum = 0;
          for (let i = 1; i <= 5; i++) {
            sum += await ctx.step('n', () => i);
          }
          return sum;
        })();
        return Promise.race([cancel, work]);
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await expect(handle.result()).resolves.toBe(15);
    // Only the call that started the wait: no step resolved behind the executor's back.
    expect(h.server.callsOf('waitSignalStep')).toHaveLength(1);
  });

  it('orders results by server completion even when responses arrive out of order', async () => {
    // The response to recording `fetch:1` (completed first) arrives after the one for `fetch:2`.
    const reordering: typeof fetch = async (input, init) => {
      const request = input instanceof Request ? input : new Request(input, init);
      const url = new URL(request.url);
      const delayed =
        request.method === 'POST' &&
        url.pathname.endsWith('/steps/complete') &&
        ((await request.clone().json()) as { key: string }).key === 'fetch:1';
      const response = await h.server.fetch(request);
      if (delayed) {
        await delay(80);
      }
      return response;
    };
    const client = new Client({ baseUrl: 'http://chibitempo.test', fetch: reordering });
    const wf = defineWorkflow({
      name: 'reordered',
      async run(ctx) {
        const items = await Promise.all(
          [1, 2].map(async (id) => {
            const fetched = await ctx.step(`fetch:${id}`, async () => {
              await delay(id === 1 ? 0 : 20);
              return id;
            });
            const saved = await ctx.step('save', () => fetched);
            return { id, saved };
          }),
        );
        await ctx.sleep('pause', 20);
        return items;
      },
    });
    const worker = new Worker({ client, workflows: [wf], logger: silentLogger, handleSignals: false, pollWaitMs: 200 });
    void worker.run();
    try {
      const handle = await client.start(wf);
      await expect(handle.result()).resolves.toEqual([
        { id: 1, saved: 1 },
        { id: 2, saved: 2 },
      ]);
      expect(h.server.stepsOf(handle.id).find((s) => s.key === 'save')?.output).toBe(1);
    } finally {
      await worker.shutdown();
    }
  });

  it('takes the same Promise.race branch on replay as when the signals arrived', async () => {
    const wf = defineWorkflow({
      name: 'signal-race',
      async run(ctx) {
        const decision = await Promise.race([
          ctx.waitForSignal('cancel', { timeout: 150 }).then(
            () => 'cancelled',
            () => 'timeout',
          ),
          ctx.waitForSignal('approve').then(() => 'approved'),
        ]);
        const recorded = await ctx.step('act', () => decision);
        await ctx.sleep('later', 300);
        return { now: decision, recorded };
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await h.server.until(() => h.server.run(handle.id).status === 'suspended');
    await handle.signal('approve');
    await expect(handle.result()).resolves.toEqual({ now: 'approved', recorded: 'approved' });
    expect(h.server.stepsOf(handle.id).find((s) => s.key === 'signal:cancel')?.status).toBe('timed_out');
  });

  for (const order of ['signal-first', 'step-first'] as const) {
    it(`observes a signal that arrives while a racing step runs consistently (${order})`, async () => {
      const wf = defineWorkflow({
        name: `race-${order}`,
        async run(ctx) {
          const work = ctx.step('work', async () => {
            await delay(150);
            return 'work';
          });
          const cancel = ctx.waitForSignal('cancel').then(() => 'cancel');
          const winner = await Promise.race(order === 'signal-first' ? [cancel, work] : [work, cancel]);
          const recorded = await ctx.step('seen', () => winner);
          await ctx.sleep('later', 20);
          return { now: winner, recorded };
        },
      });
      h.startWorker([wf]);
      const handle = await h.client.start(wf);
      await h.server.until(() => h.server.stepsOf(handle.id).some((s) => s.key === 'signal:cancel'));
      await delay(30);
      await handle.signal('cancel');
      // The signal arrived before the step finished, so it wins, now and on replay.
      await expect(handle.result()).resolves.toEqual({ now: 'cancel', recorded: 'cancel' });
    });
  }

  it('replays long step sequences quickly', async () => {
    const wf = defineWorkflow({
      name: 'many-steps',
      async run(ctx) {
        let sum = 0;
        for (let i = 0; i < 500; i++) {
          sum += await ctx.step('n', () => i);
        }
        return sum;
      },
    });
    const run = h.server.startRun('many-steps');
    const now = Date.now();
    for (let i = 0; i < 500; i++) {
      h.server.addStep(run.id, {
        key: i === 0 ? 'n' : `n#${i + 1}`,
        kind: 'run',
        status: 'completed',
        attempts: 1,
        output: i,
        completed_at: now + i,
      });
    }
    h.startWorker([wf]);
    const started = Date.now();
    await expect(h.client.getHandle(run.id).result()).resolves.toBe((499 * 500) / 2);
    expect(Date.now() - started).toBeLessThan(2_000);
  });
});
