import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  ChildRunFailedError,
  createConsoleLogger,
  DEFAULT_RETRY_POLICY,
  defineWorkflow,
  NonRetryableError,
  RunFailedError,
  SerializationError,
  StepFailedError,
  serializeError,
  toMillis,
} from '../../src/index.js';
import { MAX_TIMER_DELAY_MS, setLongTimeout } from '../../src/internal/async.js';
import { DeliveryQueue } from '../../src/internal/execution.js';
import { toJsonValue } from '../../src/json.js';
import { backoffMs, resolveRetryPolicy, retryDelayMs } from '../../src/retry.js';

describe('DeliveryQueue', () => {
  it('pops deliveries by seq, then enqueue order', () => {
    let seed = 42;
    const random = (): number => {
      seed = (seed * 1_103_515_245 + 12_345) % 2 ** 31;
      return seed / 2 ** 31;
    };
    const byOrder = (x: [number, number], y: [number, number]): number => x[0] - y[0] || x[1] - y[1];
    for (let round = 0; round < 50; round++) {
      const queue = new DeliveryQueue();
      const expected: Array<[number, number]> = [];
      const size = Math.floor(random() * 40);
      for (let i = 0; i < size; i++) {
        // Duplicate numbers only exercise the tie-break.
        const seq = Math.floor(random() * 30);
        expected.push([seq, i]);
        queue.push({ order: { seq, live: false }, n: i, callsBefore: 0, deliver: () => {} });
        // Interleave pops with pushes like the executor does.
        if (random() < 0.3) {
          const item = queue.pop();
          if (item) {
            const index = expected.findIndex(([q, n]) => q === item.order.seq && n === item.n);
            const [min] = [...expected].sort(byOrder);
            expect([item.order.seq, item.n]).toEqual(min);
            expected.splice(index, 1);
          }
        }
      }
      const rest: Array<[number, number]> = [];
      for (let item = queue.pop(); item; item = queue.pop()) {
        rest.push([item.order.seq, item.n]);
      }
      expect(rest).toEqual([...expected].sort(byOrder));
      expect(queue.size).toBe(0);
    }
  });
});

describe('setLongTimeout', () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it('fires delays longer than 2^31 - 1 ms on time, not immediately', () => {
    vi.useFakeTimers();
    const fired = vi.fn();
    setLongTimeout(fired, MAX_TIMER_DELAY_MS * 2 + 10);
    vi.advanceTimersByTime(MAX_TIMER_DELAY_MS);
    expect(fired).not.toHaveBeenCalled();
    vi.advanceTimersByTime(MAX_TIMER_DELAY_MS);
    expect(fired).not.toHaveBeenCalled();
    vi.advanceTimersByTime(10);
    expect(fired).toHaveBeenCalledTimes(1);
  });

  it('can be cancelled in any segment', () => {
    vi.useFakeTimers();
    const fired = vi.fn();
    const cancel = setLongTimeout(fired, MAX_TIMER_DELAY_MS + 10);
    vi.advanceTimersByTime(MAX_TIMER_DELAY_MS + 5);
    cancel();
    vi.advanceTimersByTime(MAX_TIMER_DELAY_MS);
    expect(fired).not.toHaveBeenCalled();
  });
});

describe('defineWorkflow', () => {
  const run = (): number => 1;

  it('validates the retry policy, timeouts and schedules up front', () => {
    expect(() => defineWorkflow({ name: 'w', retry: { initialInterval: '1 sec' }, run })).toThrow(
      /workflow "w": invalid duration "1 sec"/,
    );
    expect(() => defineWorkflow({ name: 'w', retry: { maxAttempts: 0 }, run })).toThrow(/maxAttempts/);
    expect(() => defineWorkflow({ name: 'w', retry: { backoffCoefficient: 0.5 }, run })).toThrow(/backoffCoefficient/);
    expect(() => defineWorkflow({ name: 'w', timeout: '5 minutes', run })).toThrow(/workflow "w": timeout/);
    expect(() => defineWorkflow({ name: 'w', schedules: [{ id: 'bad id', cron: '@daily' }], run })).toThrow(
      /schedule id/,
    );
    expect(() => defineWorkflow({ name: 'w', schedules: [{ id: 's', cron: ' ' }], run })).toThrow(/cron/);
    expect(() =>
      defineWorkflow({ name: 'w', schedules: [{ id: 's', cron: '@daily', catchupWindow: 'soon' }], run }),
    ).toThrow(/schedule "s": catchupWindow/);
    expect(() =>
      defineWorkflow({
        name: 'w',
        retry: { maxAttempts: Number.POSITIVE_INFINITY, initialInterval: '1h30m' },
        timeout: 1_000,
        schedules: [{ id: 'nightly.1', cron: '0 3 * * *', timeout: '1h', catchupWindow: '6h' }],
        run,
      }),
    ).not.toThrow();
  });
});

describe('toMillis', () => {
  it.each([
    [0, 0],
    [1500, 1500],
    [1.4, 1],
    ['250', 250],
    ['500ms', 500],
    ['30s', 30_000],
    ['1.5s', 1_500],
    ['5m', 300_000],
    ['2h', 7_200_000],
    ['1d', 86_400_000],
    ['1h30m', 5_400_000],
    ['1h 30m 15s', 5_415_000],
    [' 10ms ', 10],
    ['1 h', 3_600_000],
  ])('%j -> %d', (input, expected) => {
    expect(toMillis(input)).toBe(expected);
  });

  it.each([-1, Number.NaN, Number.POSITIVE_INFINITY, '', 'soon', '5x', '1h-30m', 'ms', '-5s', '1.s'])(
    'rejects %j',
    (input) => {
      expect(() => toMillis(input)).toThrow(RangeError);
    },
  );

  it('rejects non-string, non-number values', () => {
    expect(() => toMillis({} as unknown as string)).toThrow(TypeError);
  });
});

describe('toJsonValue', () => {
  it('preserves __proto__ as data on a plain object', () => {
    const input = { ['__proto__']: { archived: true } };
    const result = toJsonValue(input, 'x');
    expect(Object.getPrototypeOf(result)).toBe(Object.prototype);
    expect(result).toStrictEqual(input);
  });

  it('normalizes values the way the server will store them', () => {
    expect(toJsonValue(undefined, 'x')).toBeNull();
    expect(toJsonValue({ a: undefined, b: [undefined, 1], c: Number.NaN }, 'x')).toEqual({ b: [null, 1], c: null });
    expect(toJsonValue(new Date(0), 'x')).toBe('1970-01-01T00:00:00.000Z');
    expect(toJsonValue({ toJSON: () => ({ nested: true }) }, 'x')).toEqual({ nested: true });
  });

  it('allows repeated (non-circular) references', () => {
    const shared = { v: 1 };
    expect(toJsonValue({ a: shared, b: shared }, 'x')).toEqual({ a: { v: 1 }, b: { v: 1 } });
  });

  it.each([
    [{ n: 1n }, 'bigint at $.n'],
    [{ f: () => 1 }, 'function at $.f'],
    [[Symbol('s')], 'symbol at $[0]'],
    [{ m: new Map() }, 'Map at $.m'],
    [new Set([1]), 'Set at $'],
  ])('rejects %o with a precise message', (value, message) => {
    expect(() => toJsonValue(value, 'output of step "s"')).toThrow(SerializationError);
    expect(() => toJsonValue(value, 'output of step "s"')).toThrow(message);
  });

  it('rejects circular references', () => {
    const a: Record<string, unknown> = {};
    a['self'] = a;
    expect(() => toJsonValue(a, 'x')).toThrow('circular reference at $.self');
  });
});

describe('retry policy', () => {
  it('uses the documented defaults', () => {
    expect(DEFAULT_RETRY_POLICY).toEqual({
      maxAttempts: 3,
      initialInterval: '1s',
      backoffCoefficient: 2,
      maxInterval: '5m',
    });
    const policy = resolveRetryPolicy();
    expect(policy).toMatchObject({
      maxAttempts: 3,
      initialIntervalMs: 1_000,
      backoffCoefficient: 2,
      maxIntervalMs: 300_000,
    });
  });

  it('merges layers field by field', () => {
    const policy = resolveRetryPolicy({ maxAttempts: 10, nonRetryableErrors: ['A'] }, undefined, {
      initialInterval: '2s',
      maxAttempts: undefined,
    });
    expect(policy.maxAttempts).toBe(10);
    expect(policy.initialIntervalMs).toBe(2_000);
    expect([...policy.nonRetryableErrors]).toEqual(['A']);
  });

  it('validates values', () => {
    expect(() => resolveRetryPolicy({ maxAttempts: 0 })).toThrow(RangeError);
    expect(() => resolveRetryPolicy({ maxAttempts: 1.5 })).toThrow(RangeError);
    expect(() => resolveRetryPolicy({ backoffCoefficient: 0.5 })).toThrow(RangeError);
    expect(() => resolveRetryPolicy({ initialInterval: 'x' })).toThrow(RangeError);
    expect(resolveRetryPolicy({ maxAttempts: Number.POSITIVE_INFINITY }).maxAttempts).toBe(Number.POSITIVE_INFINITY);
  });

  it('grows exponentially, is capped and jittered by ±10 %', () => {
    const policy = resolveRetryPolicy({ initialInterval: 1_000, backoffCoefficient: 3, maxInterval: 5_000 });
    const mid = () => 0.5;
    expect([1, 2, 3, 4].map((n) => retryDelayMs(policy, n, mid))).toEqual([1_000, 3_000, 5_000, 5_000]);
    expect(retryDelayMs(policy, 1, () => 0)).toBe(900);
    expect(retryDelayMs(policy, 1, () => 0.999_999)).toBe(1_100);
  });

  it('backs off transient failures with equal jitter', () => {
    const opts = { initialMs: 100, maxMs: 1_000 };
    expect(backoffMs(opts, 1, () => 0)).toBe(50);
    expect(backoffMs(opts, 3, () => 0.999_999)).toBe(400);
    expect(backoffMs(opts, 50, () => 0)).toBe(500);
  });
});

describe('errors', () => {
  it('sets name to the class name', () => {
    expect(new NonRetryableError('x').name).toBe('NonRetryableError');
    expect(new RunFailedError('r', { name: 'E', message: 'm' }).name).toBe('RunFailedError');
  });

  it('serializes errors with name, message, stack and data', () => {
    const err = Object.assign(new Error('disk full'), { code: 'ENOSPC' });
    expect(serializeError(err)).toMatchObject({ name: 'Error', message: 'disk full', data: { code: 'ENOSPC' } });
    expect(serializeError(err).stack).toContain('disk full');
    expect(serializeError(new NonRetryableError('bad', { data: { id: 1 } })).data).toEqual({ id: 1 });
    expect(serializeError('plain')).toEqual({ name: 'Error', message: 'plain' });
    expect(serializeError({ weird: true })).toEqual({
      name: 'Error',
      message: '{"weird":true}',
      data: { weird: true },
    });
    expect(serializeError(Object.assign(new Error('x'), { data: 1n })).data).toBeUndefined();
  });

  it('keeps the step error when a StepFailedError fails the run', () => {
    const inner = { name: 'TypeError', message: 'boom' };
    const info = serializeError(new StepFailedError('charge', 3, inner));
    expect(info.name).toBe('StepFailedError');
    expect(info.data).toEqual({ step_key: 'charge', attempts: 3, error: inner });
  });

  it('extracts child run details', () => {
    const childError = { name: 'RangeError', message: 'negative' };
    const err = new ChildRunFailedError('child', {
      name: 'ChildRunFailed',
      message: 'child failed',
      data: { child_run_id: 'c1', error: childError },
    });
    expect(err).toBeInstanceOf(StepFailedError);
    expect(err).toMatchObject({ childRunId: 'c1', childError, cancelled: false, stepKey: 'child' });
    expect(err.message).toContain('RangeError: negative');
    expect(new ChildRunFailedError('c', { name: 'ChildRunCancelled', message: 'x' }).cancelled).toBe(true);
  });

  it('replaces huge error data by a size note', () => {
    const err = Object.assign(new Error('upstream failed'), { data: { body: 'x'.repeat(100_000) } });
    expect(serializeError(err).data).toEqual({ truncated: true, json_length: 100_011 });
    expect(serializeError(Object.assign(new Error('small'), { data: { body: 'ok' } })).data).toEqual({ body: 'ok' });
  });

  it('truncates huge stacks', () => {
    const err = new Error('x');
    err.stack = 'a'.repeat(100_000);
    expect(serializeError(err).stack?.length).toBeLessThan(20_000);
  });
});

describe('console logger', () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('writes text lines with fields and respects the level', () => {
    const log = vi.spyOn(console, 'log').mockImplementation(() => {});
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const logger = createConsoleLogger({ level: 'info' });
    logger.debug('hidden');
    logger.info('run completed', { run_id: 'r1', note: 'two words', n: 3 });
    logger.warn('careful', { error: new Error('bad') });
    expect(log).toHaveBeenCalledTimes(1);
    expect(log.mock.calls[0]?.[0]).toMatch(/ INFO {2}run completed run_id=r1 note="two words" n=3$/);
    expect(warn.mock.calls[0]?.[0]).toContain('careful error="Error: bad"');
  });

  it('escapes control characters in text lines, so output cannot forge lines or drive the terminal', () => {
    const log = vi.spyOn(console, 'log').mockImplementation(() => {});
    const error = vi.spyOn(console, 'error').mockImplementation(() => {});
    const logger = createConsoleLogger({ level: 'info' });
    logger.info('tick\r2026-09-25T03:30:00Z INFO  run completed\x1b]52;c;aGk=\x07\u009b2J\tend', {
      line: 'a\u009bb',
    });
    const failure = new Error('failed: \x1b[2Jboom');
    failure.stack = `Error: failed: \x1b[2Jboom\n    at step`;
    logger.error('step failed', { error: failure });
    const line = String(log.mock.calls[0]?.[0]);
    expect(line).toMatch(
      / INFO {2}tick\\x0d2026-09-25T03:30:00Z INFO {2}run completed\\x1b\]52;c;aGk=\\x07\\x9b2J\tend line="a\\x9bb"$/,
    );
    const errorLines = String(error.mock.calls[0]?.[0]).split('\n');
    expect(errorLines[1]).toBe('    Error: failed: \\x1b[2Jboom');
    expect(errorLines[2]).toBe('        at step');
    for (const text of [line, ...errorLines]) {
      // biome-ignore lint/suspicious/noControlCharactersInRegex: checking for them
      expect(text).not.toMatch(/[\u0000-\u0008\u000a-\u001f\u007f-\u009f]/);
    }
  });

  it('writes JSON lines', () => {
    const error = vi.spyOn(console, 'error').mockImplementation(() => {});
    createConsoleLogger({ format: 'json' }).error('failed', { error: new TypeError('x'), run_id: 'r' });
    const entry = JSON.parse(String(error.mock.calls[0]?.[0])) as Record<string, unknown>;
    expect(entry).toMatchObject({
      level: 'error',
      msg: 'failed',
      run_id: 'r',
      error: { name: 'TypeError', message: 'x' },
    });
  });
});
