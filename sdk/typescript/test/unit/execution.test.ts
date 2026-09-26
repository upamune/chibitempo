import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  type AnyWorkflow,
  ChildRunFailedError,
  defineWorkflow,
  NonRetryableError,
  RunFailedError,
  SignalTimeoutError,
  type StepContext,
  StepFailedError,
  silentLogger,
} from '../../src/index.js';
import { Execution } from '../../src/internal/execution.js';
import { captureLogger, createHarness, delay, type Harness, type LogEntry } from '../support/harness.js';

let h: Harness;

beforeEach(() => {
  h = createHarness();
});

afterEach(async () => {
  await h.cleanup();
});

/** Fast retries for tests. */
const FAST_RETRY = { initialInterval: 10, maxInterval: 50 } as const;

describe('basic execution', () => {
  it('runs steps and completes the run with the workflow output', async () => {
    const wf = defineWorkflow({
      name: 'greet',
      async run(ctx, input: { name: string }) {
        const greeting = await ctx.step('greet', () => `hello ${input.name}`);
        return { greeting, runId: ctx.runId, workflow: ctx.workflow, attempt: ctx.attempt };
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf, { name: 'ada' });
    const result = await handle.result();
    expect(result).toEqual({ greeting: 'hello ada', runId: handle.id, workflow: 'greet', attempt: 1 });
    const steps = await h.client.runs.steps(handle.id);
    expect(steps.map((s) => [s.key, s.kind, s.status, s.attempts, s.output])).toEqual([
      ['greet', 'run', 'completed', 1, 'hello ada'],
    ]);
  });

  it('hands undefined to workflow code for a run started without an input', async () => {
    const seen: unknown[] = [];
    const wf = defineWorkflow({
      name: 'optional-input',
      async run(ctx, input?: { n: number }) {
        seen.push(input, ctx.input);
        const { n = 7 } = input ?? {};
        return n;
      },
    });
    const byName = defineWorkflow({
      name: 'invokes-without-input',
      run: (ctx) => ctx.invoke('child', wf),
    });
    h.startWorker([wf, byName], { concurrency: 2 });
    await expect((await h.client.start(wf)).result()).resolves.toBe(7);
    await expect((await h.client.start('optional-input', null)).result()).resolves.toBe(7);
    await expect((await h.client.start(byName)).result()).resolves.toBe(7);
    await expect((await h.client.start(wf, { n: 2 })).result()).resolves.toBe(2);
    expect(seen).toEqual([undefined, undefined, undefined, undefined, undefined, undefined, { n: 2 }, { n: 2 }]);
  });

  it('stores undefined step and workflow results as null', async () => {
    const wf = defineWorkflow({
      name: 'void',
      async run(ctx) {
        const v = await ctx.step('nothing', () => undefined);
        expect(v).toBeNull();
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await expect(handle.result()).resolves.toBeNull();
    expect(h.server.stepsOf(handle.id)[0]?.output).toBeNull();
  });

  it('passes the JSON-normalized value to the workflow on the first execution too', async () => {
    const at = new Date('2026-01-02T03:04:05.000Z');
    const wf = defineWorkflow({
      name: 'dates',
      run: (ctx) => ctx.step('now', () => ({ at, skip: undefined, list: [undefined, 1] })),
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await expect(handle.result()).resolves.toEqual({ at: '2026-01-02T03:04:05.000Z', list: [null, 1] });
  });

  it('gives step functions their context', async () => {
    const seen: Array<Omit<StepContext, 'signal'>> = [];
    const wf = defineWorkflow({
      name: 'step-context',
      async run(ctx) {
        await ctx.step('a', ({ attempt, runAttempt, runId, stepKey, idempotencyKey, signal }) => {
          expect(signal).toBeInstanceOf(AbortSignal);
          seen.push({ attempt, runAttempt, runId, stepKey, idempotencyKey });
        });
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await handle.result();
    expect(seen).toEqual([
      { attempt: 1, runAttempt: 1, runId: handle.id, stepKey: 'a', idempotencyKey: `${handle.id}:a` },
    ]);
  });

  it('counts interrupted executions in runAttempt, but not in the step attempt', async () => {
    const seen: Array<[number, number]> = [];
    let first = true;
    const wf = defineWorkflow({
      name: 'interrupted',
      async run(ctx) {
        return ctx.step('a', async ({ attempt, runAttempt, signal }) => {
          seen.push([attempt, runAttempt]);
          if (first) {
            first = false;
            // This execution is cut short (like a crash): its lease is lost
            // and nothing is reported for the attempt.
            await new Promise((resolve) => signal.addEventListener('abort', resolve));
            throw signal.reason;
          }
          return 'done';
        });
      },
    });
    h.startWorker([wf], { stepStopTimeoutMs: 1_000 });
    const handle = await h.client.start(wf);
    await h.server.until(() => seen.length === 1);
    // The lease expires (as if the worker had frozen); the run is leased again.
    const run = h.server.run(handle.id);
    run.lease_id = 'expired-elsewhere';
    await expect(handle.result()).resolves.toBe('done');
    expect(seen).toEqual([
      [1, 1],
      [1, 2],
    ]);
  });

  it('fails the run with the serialized error when the workflow throws', async () => {
    class PaymentError extends Error {
      readonly data = { invoice: 42 };
      constructor(message: string) {
        super(message);
        this.name = 'PaymentError';
      }
    }
    const wf = defineWorkflow({
      name: 'throws',
      async run() {
        throw new PaymentError('card declined');
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    const err = await handle.result().catch((e: unknown) => e);
    expect(err).toBeInstanceOf(RunFailedError);
    const info = (err as RunFailedError).info;
    expect(info).toMatchObject({ name: 'PaymentError', message: 'card declined', data: { invoice: 42 } });
    expect(info.stack).toContain('PaymentError: card declined');
  });

  it('fails the run when the workflow output is not serializable', async () => {
    const wf = defineWorkflow({ name: 'bad-output', run: () => ({ n: 10n }) });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    const err = (await handle.result().catch((e: unknown) => e)) as RunFailedError;
    expect(err.info.name).toBe('SerializationError');
    expect(err.info.message).toContain('bigint at $.n');
  });
});

describe('memoized replay', () => {
  it('skips steps that already completed and returns their recorded output', async () => {
    const calls: string[] = [];
    const wf = defineWorkflow({
      name: 'replay',
      async run(ctx) {
        const a = await ctx.step('a', () => {
          calls.push('a');
          return 'fresh-a';
        });
        const b = await ctx.step('b', () => {
          calls.push('b');
          return `${a}+b`;
        });
        return b;
      },
    });
    const run = h.server.startRun('replay');
    h.server.addStep(run.id, { key: 'a', kind: 'run', status: 'completed', attempts: 1, output: 'recorded-a' });
    h.startWorker([wf]);
    await expect(h.client.getHandle(run.id).result()).resolves.toBe('recorded-a+b');
    expect(calls).toEqual(['b']);
  });

  it('resumes after a durable sleep without re-running earlier steps', async () => {
    const calls: string[] = [];
    const wf = defineWorkflow({
      name: 'sleepy',
      async run(ctx) {
        await ctx.step('before', () => calls.push('before'));
        await ctx.sleep('nap', 80);
        await ctx.step('after', () => calls.push('after'));
        return ctx.attempt;
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await h.server.until(() => h.server.run(handle.id).status === 'suspended');
    expect(calls).toEqual(['before']);
    const attempt = await handle.result();
    expect(calls).toEqual(['before', 'after']);
    expect(attempt).toBe(2);
    expect(h.server.callsOf('suspendRun')).toHaveLength(1);
    expect(h.server.stepsOf(handle.id).map((s) => [s.key, s.kind, s.status])).toEqual([
      ['before', 'run', 'completed'],
      ['nap', 'sleep', 'completed'],
      ['after', 'run', 'completed'],
    ]);
  });

  it('completes immediately for a zero-length sleep', async () => {
    const wf = defineWorkflow({
      name: 'zero-sleep',
      async run(ctx) {
        await ctx.sleep('none', 0);
        await ctx.sleepUntil('past', new Date(Date.now() - 1000));
        return 'done';
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await expect(handle.result()).resolves.toBe('done');
    expect(h.server.callsOf('suspendRun')).toHaveLength(0);
  });

  it('suppresses ctx.log output while replaying', async () => {
    const wf = defineWorkflow({
      name: 'logging',
      async run(ctx) {
        ctx.log.info('start', { replaying: ctx.isReplaying });
        await ctx.step('one', () => 1);
        ctx.log.info('after one');
        await ctx.sleep('nap', 30);
        ctx.log.info('after nap');
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await handle.result();
    const messages = h.logs
      .filter((l) => l.fields?.['run_id'] === handle.id && l.level === 'info')
      .map((l) => l.message);
    expect(messages.filter((m) => m === 'start')).toHaveLength(1);
    expect(messages.filter((m) => m === 'after one')).toHaveLength(1);
    expect(messages.filter((m) => m === 'after nap')).toHaveLength(1);
  });
});

describe('step keys', () => {
  it('suffixes duplicate keys deterministically (#2, #3) and avoids explicit collisions', async () => {
    const wf = defineWorkflow({
      name: 'dupes',
      async run(ctx) {
        const out: number[] = [];
        for (let i = 0; i < 3; i++) {
          out.push(await ctx.step('item', () => i));
        }
        out.push(await ctx.step('item#2', () => 99));
        return out;
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await expect(handle.result()).resolves.toEqual([0, 1, 2, 99]);
    expect(h.server.stepsOf(handle.id).map((s) => s.key)).toEqual(['item', 'item#2', 'item#3', 'item#2#2']);
  });

  it('rejects invalid keys without breaking the run', async () => {
    const wf = defineWorkflow({
      name: 'bad-key',
      async run(ctx) {
        const err = await ctx.step('', () => 1).catch((e: unknown) => e);
        expect(err).toBeInstanceOf(RangeError);
        return ctx.step('good', () => 2);
      },
    });
    h.startWorker([wf]);
    await expect((await h.client.start(wf)).result()).resolves.toBe(2);
  });
});

describe('retries', () => {
  it('retries a failing step durably with back-off, then succeeds', async () => {
    let calls = 0;
    const attempts: number[] = [];
    const wf = defineWorkflow({
      name: 'flaky',
      retry: FAST_RETRY,
      async run(ctx) {
        return ctx.step('flaky', ({ attempt }) => {
          calls++;
          attempts.push(attempt);
          if (attempt < 3) {
            throw new Error(`boom ${attempt}`);
          }
          return 'ok';
        });
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await expect(handle.result()).resolves.toBe('ok');
    expect(calls).toBe(3);
    expect(attempts).toEqual([1, 2, 3]);
    const fails = h.server.callsOf('failStep').map((c) => c.body);
    expect(fails.map((b) => b?.['attempt'])).toEqual([1, 2]);
    for (const body of fails) {
      expect(body?.['retry_delay_ms']).toEqual(expect.any(Number));
    }
    // Each retry suspends the run until the back-off elapsed.
    expect(h.server.callsOf('suspendRun')).toHaveLength(2);
    const step = h.server.stepsOf(handle.id)[0];
    expect(step).toMatchObject({ status: 'completed', attempts: 3, error: null });
  });

  it('computes exponential back-off delays within the jitter bounds', async () => {
    const wf = defineWorkflow({
      name: 'backoff',
      async run(ctx) {
        return ctx.step(
          's',
          { retry: { maxAttempts: 4, initialInterval: 20, backoffCoefficient: 2 } },
          ({ attempt }) => {
            if (attempt < 4) throw new Error('again');
            return attempt;
          },
        );
      },
    });
    h.startWorker([wf]);
    await expect((await h.client.start(wf)).result()).resolves.toBe(4);
    const delays = h.server.callsOf('failStep').map((c) => c.body?.['retry_delay_ms'] as number);
    expect(delays).toHaveLength(3);
    [20, 40, 80].forEach((base, i) => {
      expect(delays[i]).toBeGreaterThanOrEqual(Math.floor(base * 0.9));
      expect(delays[i]).toBeLessThanOrEqual(Math.ceil(base * 1.1));
    });
  });

  it('throws StepFailedError into the workflow once attempts are exhausted', async () => {
    const wf = defineWorkflow({
      name: 'exhausted',
      async run(ctx) {
        try {
          await ctx.step('always-fails', { retry: { ...FAST_RETRY, maxAttempts: 2 } }, () => {
            throw new TypeError('nope');
          });
          return 'unreachable';
        } catch (err) {
          expect(err).toBeInstanceOf(StepFailedError);
          const e = err as StepFailedError;
          return { key: e.stepKey, attempts: e.attempts, name: e.info.name, message: e.info.message };
        }
      },
    });
    h.startWorker([wf]);
    await expect((await h.client.start(wf)).result()).resolves.toEqual({
      key: 'always-fails',
      attempts: 2,
      name: 'TypeError',
      message: 'nope',
    });
    const last = h.server.callsOf('failStep').at(-1)?.body;
    expect(last?.['retry_delay_ms']).toBeUndefined();
  });

  it('replays a permanently failed step as StepFailedError without running it', async () => {
    let calls = 0;
    const wf = defineWorkflow({
      name: 'replay-failed',
      async run(ctx) {
        return ctx.step('x', () => ++calls);
      },
    });
    const run = h.server.startRun('replay-failed');
    h.server.addStep(run.id, {
      key: 'x',
      kind: 'run',
      status: 'failed',
      attempts: 3,
      error: { name: 'Error', message: 'old failure' },
    });
    h.startWorker([wf]);
    const err = (await h.client
      .getHandle(run.id)
      .result()
      .catch((e: unknown) => e)) as RunFailedError;
    expect(err.info.name).toBe('StepFailedError');
    expect(err.info.data).toMatchObject({ step_key: 'x', attempts: 3, error: { message: 'old failure' } });
    expect(calls).toBe(0);
  });

  it('does not retry NonRetryableError or error names listed in nonRetryableErrors', async () => {
    let a = 0;
    let b = 0;
    const wf = defineWorkflow({
      name: 'non-retryable',
      retry: { ...FAST_RETRY, maxAttempts: 5, nonRetryableErrors: ['ValidationError'] },
      async run(ctx) {
        const results: string[] = [];
        for (const [key, fn] of [
          [
            'a',
            () => {
              a++;
              throw new NonRetryableError('bad input', { data: { field: 'x' } });
            },
          ],
          [
            'b',
            () => {
              b++;
              const e = new Error('invalid');
              e.name = 'ValidationError';
              throw e;
            },
          ],
        ] as const) {
          try {
            await ctx.step(key, fn);
          } catch (err) {
            results.push((err as StepFailedError).info.name);
          }
        }
        return results;
      },
    });
    h.startWorker([wf]);
    await expect((await h.client.start(wf)).result()).resolves.toEqual(['NonRetryableError', 'ValidationError']);
    expect([a, b]).toEqual([1, 1]);
    const step = h.server.stepsOf(h.server.callsOf('failStep')[0]?.runId ?? '')[0];
    expect(step?.error).toMatchObject({ name: 'NonRetryableError', data: { field: 'x' } });
  });

  it('times out an attempt, aborts its signal and retries', async () => {
    const aborted: unknown[] = [];
    const wf = defineWorkflow({
      name: 'timeout',
      async run(ctx) {
        return ctx.step('slow', { timeout: 30, retry: FAST_RETRY }, async ({ attempt, signal }) => {
          if (attempt === 1) {
            await new Promise((resolve) => setTimeout(resolve, 300));
            aborted.push(signal.reason);
            return 'too late';
          }
          return 'fast';
        });
      },
    });
    h.startWorker([wf]);
    await expect((await h.client.start(wf)).result()).resolves.toBe('fast');
    const fail = h.server.callsOf('failStep')[0]?.body;
    expect(fail?.['error']).toMatchObject({ name: 'StepTimeoutError', data: { step_key: 'slow', timeout_ms: 30 } });
    await h.server.until(() => aborted.length === 1);
    expect((aborted[0] as Error).name).toBe('StepTimeoutError');
  });

  it('fails a step whose output is not JSON-serializable without retrying', async () => {
    let calls = 0;
    const wf = defineWorkflow({
      name: 'bad-step-output',
      async run(ctx) {
        return ctx
          .step('map', () => {
            calls++;
            return new Map([[1, 2]]);
          })
          .catch((e: StepFailedError) => e.info.name);
      },
    });
    h.startWorker([wf]);
    await expect((await h.client.start(wf)).result()).resolves.toBe('SerializationError');
    expect(calls).toBe(1);
  });

  for (const limit of ['body', 'history'] as const) {
    it(`fails a step whose output exceeds the server's ${limit} limit at once, as StepOutputTooLargeError`, async () => {
      if (limit === 'body') {
        h.server.maxBodyBytes = 16 * 1024;
      } else {
        h.server.maxHistoryBytes = 16 * 1024;
      }
      let calls = 0;
      const wf = defineWorkflow({
        name: `too-large-${limit}`,
        retry: { ...FAST_RETRY, maxAttempts: 5 },
        async run(ctx) {
          const small = await ctx.step('small', () => 'ok');
          try {
            await ctx.step('huge', () => {
              calls++;
              return 'x'.repeat(20 * 1024);
            });
            return 'unreachable';
          } catch (err) {
            expect(err).toBeInstanceOf(StepFailedError);
            const failed = err as StepFailedError;
            return {
              small,
              key: failed.stepKey,
              attempts: failed.attempts,
              name: failed.info.name,
              data: failed.info.data,
            };
          }
        },
      });
      h.startWorker([wf]);
      const handle = await h.client.start(wf);
      await expect(handle.result()).resolves.toEqual({
        small: 'ok',
        key: 'huge',
        attempts: 1,
        name: 'StepOutputTooLargeError',
        data: { step_key: 'huge', detail: expect.any(String) },
      });
      expect(calls).toBe(1);
      const huge = h.server.stepsOf(handle.id).find((s) => s.key === 'huge');
      expect(huge).toMatchObject({ status: 'failed', attempts: 1, error: { name: 'StepOutputTooLargeError' } });
      expect(huge?.error?.message).toMatch(/^output of step "huge" is too large for the server: /);
      // Failed for good: no retry was scheduled.
      expect(h.server.callsOf('failStep').map((c) => c.body?.['retry_delay_ms'])).toEqual([undefined]);
    });
  }

  it('still retries when the error details are too large for the server', async () => {
    h.server.maxBodyBytes = 64 * 1024;
    let calls = 0;
    const wf = defineWorkflow({
      name: 'huge-error',
      async run(ctx) {
        return ctx.step('call', { retry: { ...FAST_RETRY, maxAttempts: 5 } }, ({ attempt }) => {
          calls++;
          if (attempt === 1) {
            throw Object.assign(new Error(`upstream 503: ${'x'.repeat(60_000)}`), {
              data: { body: 'y'.repeat(60_000) },
            });
          }
          return 'ok';
        });
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await expect(handle.result()).resolves.toBe('ok');
    expect(calls).toBe(2);
    const fails = h.server.callsOf('failStep').map((c) => c.body);
    expect(fails).toHaveLength(2);
    // The shortened report kept the retry delay, so the step was retried.
    const shortened = fails[1] as { error: { name: string; message: string }; retry_delay_ms: number };
    expect(shortened.error).toEqual({ name: 'Error', message: expect.stringMatching(/^upstream 503: x+$/) });
    expect(shortened.error.message).toHaveLength(1_000);
    expect(shortened.retry_delay_ms).toEqual(expect.any(Number));
  });

  it('supports step timeouts longer than the maximum timer delay', async () => {
    const wf = defineWorkflow({
      name: 'long-timeout',
      run: (ctx) =>
        ctx.step('slowish', { timeout: '30d', retry: { maxAttempts: 1 } }, async () => {
          await delay(30);
          return 'done';
        }),
    });
    h.startWorker([wf]);
    await expect((await h.client.start(wf)).result()).resolves.toBe('done');
  });
});

describe('parallelism and suspension', () => {
  it('runs Promise.all branches concurrently', async () => {
    let running = 0;
    let maxRunning = 0;
    const work = async (value: number): Promise<number> => {
      running++;
      maxRunning = Math.max(maxRunning, running);
      await delay(30);
      running--;
      return value;
    };
    const wf = defineWorkflow({
      name: 'parallel',
      run: (ctx) => Promise.all([1, 2, 3].map((n) => ctx.step(`item-${n}`, () => work(n)))),
    });
    h.startWorker([wf]);
    await expect((await h.client.start(wf)).result()).resolves.toEqual([1, 2, 3]);
    expect(maxRunning).toBe(3);
  });

  it('waits for running branches before suspending on a blocked one', async () => {
    const calls: string[] = [];
    const wf = defineWorkflow({
      name: 'mixed',
      async run(ctx) {
        const [, value] = await Promise.all([
          ctx.sleep('timer', 60),
          ctx.step('work', async () => {
            await delay(40);
            calls.push('work');
            return 7;
          }),
        ]);
        return value;
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await expect(handle.result()).resolves.toBe(7);
    expect(calls).toEqual(['work']);
    // The step finished before the execution suspended on the timer.
    const ops = h.server.calls.filter((c) => c.runId === handle.id).map((c) => c.op);
    expect(ops.indexOf('completeStep')).toBeLessThan(ops.indexOf('suspendRun'));
  });

  it('does not suspend while the workflow awaits plain promises and nothing is blocked', async () => {
    const wf = defineWorkflow({
      name: 'plain-timer',
      async run(ctx) {
        await ctx.step('a', () => 1);
        await delay(100);
        return ctx.step('b', () => 2);
      },
    });
    h.startWorker([wf]);
    await expect((await h.client.start(wf)).result()).resolves.toBe(2);
    expect(h.server.callsOf('suspendRun')).toHaveLength(0);
  });

  it('continues after microtask-only gaps without suspending', async () => {
    const wf = defineWorkflow({
      name: 'microtasks',
      async run(ctx) {
        const timer = ctx.sleep('long', 60_000);
        await ctx.step('a', () => 1);
        await Promise.resolve();
        await new Promise((resolve) => setTimeout(resolve, 0));
        const b = await ctx.step('b', () => 2);
        void timer;
        return b;
      },
    });
    h.startWorker([wf]);
    await expect((await h.client.start(wf)).result()).resolves.toBe(2);
    expect(h.server.callsOf('suspendRun')).toHaveLength(0);
  });

  it('completes a run whose Promise.race winner resolved while another branch is blocked', async () => {
    const wf = defineWorkflow({
      name: 'race',
      run: (ctx) => Promise.race([ctx.sleep('deadline', '1h').then(() => 'timeout'), ctx.step('work', () => 'done')]),
    });
    h.startWorker([wf]);
    await expect((await h.client.start(wf)).result()).resolves.toBe('done');
  });
});

describe('signals', () => {
  const approval = defineWorkflow({
    name: 'approval',
    async run(ctx, input: { timeout?: number }) {
      const decision = await ctx.waitForSignal<{ ok: boolean }>(
        'approve',
        input.timeout === undefined ? {} : { timeout: input.timeout },
      );
      return decision;
    },
  });

  it('returns a signal that was sent before the workflow waited', async () => {
    const handle = await h.client.start(approval, {});
    await handle.signal('approve', { ok: true });
    h.startWorker([approval]);
    await expect(handle.result()).resolves.toEqual({ ok: true });
    expect(h.server.callsOf('suspendRun')).toHaveLength(0);
  });

  it('suspends until the signal arrives', async () => {
    h.startWorker([approval]);
    const handle = await h.client.start(approval, {});
    await h.server.until(() => h.server.run(handle.id).status === 'suspended');
    expect(h.server.run(handle.id).wake_at).toBeNull();
    const sent = await handle.signal('approve', { ok: false });
    expect(sent.delivered_to_step).toBe('signal:approve');
    await expect(handle.result()).resolves.toEqual({ ok: false });
  });

  it('throws SignalTimeoutError when the wait times out, also on replay', async () => {
    const seen: unknown[] = [];
    const wf = defineWorkflow({
      name: 'approval-timeout',
      async run(ctx) {
        try {
          await ctx.waitForSignal('approve', { timeout: 50 });
          return 'approved';
        } catch (err) {
          seen.push(err);
          if (!(err instanceof SignalTimeoutError)) throw err;
          await ctx.sleep('after', 10);
          return { signal: err.signalName, key: err.stepKey, timeoutMs: err.timeoutMs };
        }
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await expect(handle.result()).resolves.toEqual({ signal: 'approve', key: 'signal:approve', timeoutMs: 50 });
    expect(h.server.stepsOf(handle.id)[0]?.status).toBe('timed_out');
    expect(seen).toHaveLength(2);
  });

  it('tells a signal without payload apart from a timeout', async () => {
    const wf = defineWorkflow({
      name: 'payloadless',
      async run(ctx) {
        try {
          const payload = await ctx.waitForSignal('go', { timeout: '1h' });
          return { received: true, payload };
        } catch (err) {
          if (err instanceof SignalTimeoutError) return { received: false };
          throw err;
        }
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await h.server.until(() => h.server.run(handle.id).status === 'suspended');
    await handle.signal('go');
    await expect(handle.result()).resolves.toEqual({ received: true, payload: null });
  });

  it('fails the run with SignalTimeoutError if the timeout is not caught', async () => {
    h.startWorker([approval]);
    const handle = await h.client.start(approval, { timeout: 50 });
    const err = (await handle.result().catch((e: unknown) => e)) as RunFailedError;
    expect(err).toBeInstanceOf(RunFailedError);
    expect(err.info).toMatchObject({
      name: 'SignalTimeoutError',
      data: { signal: 'approve', step_key: 'signal:approve', timeout_ms: 50 },
    });
  });

  it('uses the custom key and de-duplicates repeated waits', async () => {
    const wf = defineWorkflow({
      name: 'two-signals',
      async run(ctx) {
        const a = await ctx.waitForSignal<number>('n');
        const b = await ctx.waitForSignal<number>('n');
        const c = await ctx.waitForSignal<number>('n', { key: 'third' });
        return [a, b, c];
      },
    });
    const handle = await h.client.start(wf);
    for (const n of [1, 2, 3]) {
      await handle.signal('n', n);
    }
    h.startWorker([wf]);
    await expect(handle.result()).resolves.toEqual([1, 2, 3]);
    expect(h.server.stepsOf(handle.id).map((s) => s.key)).toEqual(['signal:n', 'signal:n#2', 'third']);
  });
});

describe('child workflows', () => {
  const child = defineWorkflow({
    name: 'child',
    async run(ctx, input: { n: number }) {
      if (input.n < 0) {
        throw new RangeError('negative');
      }
      return ctx.step('double', () => input.n * 2);
    },
  });

  it('invokes a child run and returns its output', async () => {
    const parent = defineWorkflow({
      name: 'parent',
      async run(ctx, input: { n: number }) {
        const doubled = await ctx.invoke('child', child, { n: input.n });
        return doubled + 1;
      },
    });
    h.startWorker([parent, child], { concurrency: 2 });
    const handle = await h.client.start(parent, { n: 20 });
    await expect(handle.result()).resolves.toBe(41);
    const step = h.server.stepsOf(handle.id)[0];
    expect(step).toMatchObject({ kind: 'invoke', status: 'completed', output: 40 });
    expect(h.server.run(step?.child_run_id ?? '').parent_run_id).toBe(handle.id);
  });

  it('throws ChildRunFailedError when the child fails', async () => {
    const parent = defineWorkflow({
      name: 'parent-of-failing',
      async run(ctx) {
        try {
          await ctx.invoke('child', child, { n: -1 });
          return 'unreachable';
        } catch (err) {
          expect(err).toBeInstanceOf(ChildRunFailedError);
          const e = err as ChildRunFailedError;
          return { cancelled: e.cancelled, child: e.childError?.name, hasId: typeof e.childRunId === 'string' };
        }
      },
    });
    h.startWorker([parent, child], { concurrency: 2 });
    await expect((await h.client.start(parent)).result()).resolves.toEqual({
      cancelled: false,
      child: 'RangeError',
      hasId: true,
    });
  });

  it('invokes by workflow name', async () => {
    const parent = defineWorkflow({
      name: 'parent-by-name',
      run: (ctx) => ctx.invoke<number>('c', 'child', { n: 1 }, { queue: 'default', timeout: '1m' }),
    });
    h.startWorker([parent, child], { concurrency: 2 });
    const handle = await h.client.start(parent);
    await expect(handle.result()).resolves.toBe(2);
    expect(h.server.callsOf('invokeStep')[0]?.body).toMatchObject({ workflow: 'child', timeout_ms: 60_000 });
  });
});

describe('server interaction edge cases', () => {
  it('uses the stored output when another execution completed the step first', async () => {
    const wf = defineWorkflow({
      name: 'race-complete',
      async run(ctx) {
        return ctx.step('s', () => {
          h.server.completeStepDirect(ctx.runId, 's', 'stored-first');
          return 'mine';
        });
      },
    });
    h.startWorker([wf]);
    await expect((await h.client.start(wf)).result()).resolves.toBe('stored-first');
  });

  it('retries transient failures (503, network errors, lost responses)', async () => {
    h.server.inject('completeStep', 503);
    h.server.inject('completeStep', 'network');
    h.server.inject('completeRun', 'network-after');
    let calls = 0;
    const wf = defineWorkflow({ name: 'transient', run: (ctx) => ctx.step('s', () => ++calls) });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    // `completeRun` succeeded on the server although the response was lost;
    // the retry then sees `lease_lost` and the execution stops quietly.
    await expect(handle.result()).resolves.toBe(1);
    expect(calls).toBe(1);
    expect(h.server.callsOf('completeStep')).toHaveLength(3);
    expect(h.server.callsOf('failRun')).toHaveLength(0);
  });

  it('retries calls whose response body was cut off instead of failing the run', async () => {
    h.server.inject('completeStep', 'truncated');
    h.server.inject('sleepStep', 'truncated');
    let calls = 0;
    const wf = defineWorkflow({
      name: 'truncated',
      async run(ctx) {
        const a = await ctx.step('a', () => ++calls);
        await ctx.sleep('nap', 1);
        const b = await ctx.step('b', () => ++calls);
        return [a, b];
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await expect(handle.result()).resolves.toEqual([1, 2]);
    expect(calls).toBe(2);
    expect(h.server.callsOf('completeStep')).toHaveLength(3);
    expect(h.server.callsOf('failRun')).toHaveLength(0);
  });

  it('fails the run as non-deterministic when a key is reused with another kind', async () => {
    const wf = defineWorkflow({
      name: 'nondeterministic',
      run: (ctx) => ctx.step('a', () => 1),
    });
    const run = h.server.startRun('nondeterministic');
    h.server.addStep(run.id, { key: 'a', kind: 'sleep', status: 'completed' });
    h.startWorker([wf]);
    const err = (await h.client
      .getHandle(run.id)
      .result()
      .catch((e: unknown) => e)) as RunFailedError;
    expect(err.info).toMatchObject({ name: 'NonDeterminismError', data: { step_key: 'a' } });
  });

  it('maps a server step_conflict to NonDeterminismError', async () => {
    const wf = defineWorkflow({
      name: 'conflict',
      async run(ctx) {
        return ctx.step('a', () => {
          // Another kind of step with this key appears on the server.
          h.server.addStep(ctx.runId, { key: 'a', kind: 'signal', status: 'waiting' });
          return 1;
        });
      },
    });
    h.startWorker([wf]);
    const err = (await (await h.client.start(wf)).result().catch((e: unknown) => e)) as RunFailedError;
    expect(err.info.name).toBe('NonDeterminismError');
  });

  it('aborts silently when the lease is lost (run cancelled mid-step)', async () => {
    let stepSignal: AbortSignal | undefined;
    let workflowSignal: AbortSignal | undefined;
    const wf = defineWorkflow({
      name: 'cancel-me',
      async run(ctx) {
        workflowSignal = ctx.signal;
        await ctx.step('long', async ({ signal }) => {
          stepSignal = signal;
          await new Promise((resolve) => signal.addEventListener('abort', resolve));
          throw signal.reason;
        });
        return 'unreachable';
      },
    });
    const worker = h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await h.server.until(() => stepSignal !== undefined);
    await handle.cancel('user request');
    await h.server.until(() => stepSignal?.aborted === true);
    expect(workflowSignal?.aborted).toBe(true);
    expect((stepSignal?.reason as Error | undefined)?.name).toBe('LeaseLostError');
    await h.server.until(() => worker.activeRuns === 0);
    await delay(50);
    expect(h.server.callsOf('failStep')).toHaveLength(0);
    expect(h.server.callsOf('failRun')).toHaveLength(0);
    expect(h.server.run(handle.id)).toMatchObject({ status: 'cancelled', error: { message: 'user request' } });
  });

  it('stops the execution when a call reports lease_lost', async () => {
    const wf = defineWorkflow({
      name: 'lease-lost',
      async run(ctx) {
        await ctx.step('a', () => {
          // Simulate the lease expiring and being taken over.
          const run = h.server.run(ctx.runId);
          run.lease_id = 'someone-else';
          return 1;
        });
        return 'unreachable';
      },
    });
    const worker = h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await h.server.until(() => h.server.callsOf('completeStep').length === 1);
    await h.server.until(() => worker.activeRuns === 0);
    expect(h.server.callsOf('completeRun')).toHaveLength(0);
    expect(h.server.callsOf('failRun')).toHaveLength(0);
    expect(h.server.run(handle.id).status).toBe('running');
  });
});

describe('retry storm warnings', () => {
  it('warns at definition time about a workflow retry policy that retries forever without pause', () => {
    const emitted = vi.spyOn(process, 'emitWarning').mockImplementation(() => {});
    try {
      defineWorkflow({ name: 'storm', retry: { maxAttempts: Infinity, initialInterval: '200ms' }, run: () => 1 });
      defineWorkflow({ name: 'patient', retry: { maxAttempts: Infinity, initialInterval: '1s' }, run: () => 1 });
      defineWorkflow({ name: 'finite', retry: { maxAttempts: 5, initialInterval: 0 }, run: () => 1 });
      expect(emitted).toHaveBeenCalledTimes(1);
      expect(emitted).toHaveBeenCalledWith(
        expect.stringMatching(
          /^workflow "storm": retry.maxAttempts is Infinity with an initialInterval of 200 ms: .*initialInterval of at least 1s/,
        ),
        { type: 'ChibitempoWarning', code: 'CHIBITEMPO_RETRY_STORM' },
      );
    } finally {
      emitted.mockRestore();
    }
  });

  it('warns once per step key about a step retry policy that retries forever without pause', async () => {
    const wf = defineWorkflow({
      name: 'step-storm',
      async run(ctx) {
        for (let i = 0; i < 3; i++) {
          await ctx.step('poll', { retry: { maxAttempts: Infinity, initialInterval: '100ms' } }, () => i);
        }
        await ctx.step('calm', { retry: { maxAttempts: Infinity } }, () => 'calm');
        return 'ok';
      },
    });
    h.startWorker([wf]);
    await expect((await h.client.start(wf)).result()).resolves.toBe('ok');
    expect(h.logs.filter((l) => l.level === 'warn')).toEqual([
      {
        level: 'warn',
        message: expect.stringMatching(
          /^ctx.step\("poll"\): retry.maxAttempts is Infinity with an initialInterval of 100 ms/,
        ),
        fields: expect.objectContaining({ workflow: 'step-storm', step: 'poll' }),
      },
    ]);
  });
});

describe('awaiting outside ctx', () => {
  /** Leases a run of `workflow` from the fake and returns an execution of it (outside a worker). */
  async function executionOf(workflow: AnyWorkflow, logs: LogEntry[], stallWarningMs: number): Promise<Execution> {
    h.server.startRun(workflow.name);
    const { tasks } = await h.client.transport.call((signal) =>
      h.client.api.pollTasks({
        body: { worker_id: 'direct', workflows: [{ name: workflow.name }], wait_ms: 0 },
        signal,
      }),
    );
    const task = tasks[0];
    if (task === undefined) {
      throw new Error('no task');
    }
    return new Execution({
      transport: h.client.transport,
      task,
      workflow,
      logger: captureLogger(logs),
      userLogger: silentLogger,
      stallWarningMs,
    });
  }

  it('warns once when workflow code awaits something other than a ctx operation for a while', async () => {
    let release = (): void => {};
    const outside = new Promise<void>((resolve) => {
      release = resolve;
    });
    const wf = defineWorkflow({
      name: 'awaits-outside',
      async run(ctx) {
        await ctx.step('a', () => 1);
        // E.g. a fetch outside ctx.step: the run neither progresses nor suspends.
        await outside;
        return ctx.step('b', () => 'done');
      },
    });
    const logs: LogEntry[] = [];
    const execution = await executionOf(wf, logs, 200);
    const done = execution.run();
    await delay(600);
    const warnings = (): LogEntry[] => logs.filter((l) => l.level === 'warn');
    expect(warnings()).toEqual([
      {
        level: 'warn',
        message: expect.stringMatching(
          /^workflow code has been awaiting something other than a ctx operation for a while: the run keeps its lease and its worker slot/,
        ),
        fields: { waited_ms: 200 },
      },
    ]);
    release();
    await expect(done).resolves.toBe('completed');
    expect(warnings()).toHaveLength(1);
  });

  it('does not warn while steps run or once the run is suspended', async () => {
    const wf = defineWorkflow({
      name: 'busy-but-fine',
      async run(ctx) {
        await ctx.step('slow', () => delay(500).then(() => 1));
        await ctx.sleep('nap', '1h');
      },
    });
    const logs: LogEntry[] = [];
    const execution = await executionOf(wf, logs, 200);
    await expect(execution.run()).resolves.toBe('suspended');
    await delay(300);
    expect(logs.filter((l) => l.level === 'warn')).toEqual([]);
  });
});
