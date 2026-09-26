import { type Duration, toMillis } from './duration.js';
import type { OverlapPolicy } from './gen/types.gen.js';
import type { ChangesInJson, Jsonify } from './json.js';
import type { Logger } from './logger.js';
import { type ResolvedRetryPolicy, type RetryPolicy, resolveRetryPolicy } from './retry.js';

/** What a step function receives. */
export interface StepContext {
  /**
   * 1-based attempt number of this execution of the step. Counts only the
   * attempts whose outcome was reported to the server: an attempt cut short
   * because the worker crashed or lost the run's lease is not recorded, so
   * the step's next execution has the same `attempt` (and the retry policy's
   * `maxAttempts` and back-off do not see it). See {@link runAttempt}.
   */
  readonly attempt: number;
  /**
   * How many times the run has been leased to a worker (`ctx.attempt`; 1 on
   * the first execution). It grows with every lease: after each suspension
   * (sleep, signal wait, child run, retry back-off), and also after an
   * execution cut short by a crash or a lost lease, which {@link attempt}
   * does not count. Two executions of a step with the same `attempt` but
   * different `runAttempt`s mean that the earlier one was interrupted (e.g.
   * noticed in a record the step keeps under its `idempotencyKey`, to clean
   * up after it or to give up after too many).
   */
  readonly runAttempt: number;
  /**
   * Aborted when the step times out, the run is cancelled, the lease is lost
   * or the worker shuts down. Pass it to `fetch`, child processes etc.
   */
  readonly signal: AbortSignal;
  /** Id of the run executing the step. */
  readonly runId: string;
  /** The step's key (including any `#n` suffix). */
  readonly stepKey: string;
  /**
   * `"<runId>:<stepKey>"` — stable across attempts and workers. Pass it to
   * external APIs that support idempotency keys, since steps may execute more
   * than once (at-least-once).
   */
  readonly idempotencyKey: string;
}

/** Options of `ctx.step`. */
export interface StepOptions {
  /** Retry policy; merged over the workflow's `retry` and the defaults. */
  retry?: RetryPolicy;
  /**
   * Maximum duration of one attempt. When exceeded the step's signal is
   * aborted and the attempt fails with `StepTimeoutError` (which is retried
   * according to the retry policy).
   */
  timeout?: Duration;
}

/** Options of `ctx.waitForSignal`. */
export interface WaitForSignalOptions {
  /** Step key. Defaults to `signal:<name>`. */
  key?: string;
  /** Give up after this long and throw `SignalTimeoutError`. Default: wait forever. */
  timeout?: Duration;
}

/** Options of `ctx.invoke`. */
export interface InvokeOptions {
  /** Queue of the child run. Defaults to the child workflow's `queue`, then `default`. */
  queue?: string;
  /** Timeout of the child run. Defaults to the child workflow's `timeout`. */
  timeout?: Duration;
  /** Metadata stored with the child run. */
  metadata?: unknown;
}

/**
 * The API available to workflow code. Everything that must survive a crash
 * goes through the `step`, `sleep`, `waitForSignal` and `invoke` methods: their
 * results are checkpointed on the server and replayed on later executions.
 *
 * Workflow code outside steps runs again on every execution and therefore
 * must be deterministic with respect to the step keys it produces.
 *
 * Results are handed to workflow code in the order in which the server
 * resolved the steps (`Step.seq`), on the first execution and on every
 * replay, so code that races operations (`Promise.race`) or
 * continues per item as results come in (`Promise.all` over items with
 * follow-up steps) takes the same path each time. Code between operations
 * must not wait for timers or I/O outside steps for this to hold.
 */
export interface WorkflowContext<In = unknown> {
  /** Id of the run being executed. */
  readonly runId: string;
  /** Workflow name. */
  readonly workflow: string;
  /**
   * How many times the run has been leased to a worker (1 on the first
   * execution). Grows on every lease: after each suspension, and also after
   * an execution cut short by a crash or a lost lease, which the steps' own
   * `attempt` does not count (see {@link StepContext.runAttempt}).
   */
  readonly attempt: number;
  /**
   * The run's input (JSON-decoded). Same as the `input` argument of `run`.
   * `undefined` when the run was started without an input; a `null` input
   * arrives as `undefined` too (JSON cannot tell them apart).
   */
  readonly input: In;
  /**
   * Aborted when the run is cancelled, its lease is lost (e.g. it timed out)
   * or the worker shuts down before the run could finish.
   */
  readonly signal: AbortSignal;
  /**
   * Logger bound to this run. Messages are suppressed while the execution is
   * replaying already recorded steps, so each message is logged once.
   */
  readonly log: Logger;
  /** `true` while the execution is still replaying recorded steps. */
  readonly isReplaying: boolean;

  /**
   * Runs `fn` once and records its (JSON-serializable) result under `key`.
   * On later executions the recorded result is returned without running `fn`.
   * Failed attempts are retried durably according to the retry policy; when
   * it is exhausted, a `StepFailedError` is thrown.
   *
   * The result is the JSON form of what `fn` returned ({@link Jsonify}):
   * e.g. a `Date` becomes a string and `undefined` becomes `null`, on the
   * first execution as on replays.
   *
   * Using the same key twice in one execution is allowed: the second use gets
   * the key `key#2`, the third `key#3` and so on (in call order).
   */
  step<T>(key: string, fn: (step: StepContext) => Promise<T> | T): Promise<Jsonify<T>>;
  step<T>(key: string, options: StepOptions, fn: (step: StepContext) => Promise<T> | T): Promise<Jsonify<T>>;

  /** Durable sleep: the run is suspended and resumed after `duration`. */
  sleep(key: string, duration: Duration): Promise<void>;

  /** Durable sleep until `until` (a `Date`, or an ISO 8601 string / epoch milliseconds). */
  sleepUntil(key: string, until: Date | string | number): Promise<void>;

  /**
   * Waits for a signal named `name` sent with `client.runs.signal()` /
   * `handle.signal()` and returns its payload (`null` for a signal sent
   * without one). Signals sent before the workflow waits are buffered.
   * `T` is not checked: it describes what senders send.
   *
   * @throws {SignalTimeoutError} if `timeout` elapses first.
   *
   * @example
   * try {
   *   const decision = await ctx.waitForSignal<{ approved: boolean }>('decision', { timeout: '1d' });
   * } catch (err) {
   *   if (!(err instanceof SignalTimeoutError)) throw err;
   *   // nobody decided within a day
   * }
   */
  waitForSignal<T = unknown>(name: string, options?: WaitForSignalOptions): Promise<T>;

  /**
   * Starts a child run of `workflow` and waits for its result. Throws
   * `ChildRunFailedError` if the child fails or is cancelled.
   */
  invoke<W extends AnyWorkflow>(
    key: string,
    workflow: W,
    ...args: InputArgs<WorkflowInput<W>, InvokeOptions>
  ): Promise<WorkflowOutput<W>>;
  invoke<Out = unknown>(key: string, workflow: string, input?: unknown, options?: InvokeOptions): Promise<Out>;
}

/**
 * A cron schedule declared on a workflow. Upserted by workers on start.
 * `input` is required when the workflow requires an input.
 *
 * Removing a schedule from the code (or renaming its id) does not delete it
 * on the server: delete it with `client.schedules.delete(id)`, or start the
 * worker with `pruneSchedules: true`.
 */
export type ScheduleDefinition<In = unknown> = ScheduleFields<In> &
  (undefined extends In
    ? {
        /** Input of started runs. */
        input?: In;
      }
    : {
        /** Input of started runs. */
        input: In;
      });

/** The fields of a {@link ScheduleDefinition} other than `input`. */
export interface ScheduleFields<_In = unknown> {
  /** Schedule id (1-128 characters of `A-Za-z0-9._:-`), unique per server. */
  id: string;
  /**
   * Cron expression with 5 fields (minute precision), 6 fields (leading
   * seconds) or a macro such as `@hourly` / `@daily`.
   */
  cron: string;
  /** IANA time zone the expression is evaluated in. Default `UTC`. */
  timezone?: string;
  /** Run timeout. Defaults to the workflow's `timeout`. */
  timeout?: Duration;
  /** Metadata of started runs. */
  metadata?: unknown;
  /** What to do if the previous run is still going. Default `skip`. */
  overlapPolicy?: OverlapPolicy;
  /** Still fire a missed occurrence at most this late (e.g. after downtime). Default 24h. */
  catchupWindow?: Duration;
  /** Keep the schedule paused. Omit to keep the server's current state. */
  paused?: boolean;
}

/**
 * `unknown` if `In` can be a workflow's input type; otherwise an object type
 * with a required property that explains why, so that `defineWorkflow`
 * reports the mistake at compile time. The input is stored as JSON, so the
 * workflow receives its JSON form: types that JSON changes (`Date`, `Map`,
 * class instances with methods, ...) would not match what `run` declares.
 * A `null` input arrives as `undefined` (see {@link WorkflowContext.input}),
 * so `null` is only allowed together with `undefined`.
 */
export type ValidInput<In> =
  true extends ChangesInJson<In>
    ? {
        'the workflow input type must be plain JSON (e.g. an ISO string instead of a Date; no Map, Set, functions or class instances)': never;
      }
    : null extends In
      ? undefined extends In
        ? unknown
        : {
            'a workflow input of null arrives as undefined: declare the input as optional (input?: T) instead of T | null': never;
          }
      : unknown;

/** Options of {@link defineWorkflow}. */
export interface WorkflowOptions<In, Out> {
  /** Unique workflow name. Runs are routed to workers by this name. */
  name: string;
  /** Queue that runs are started on by default. Default `default`. */
  queue?: string;
  /** Maximum number of runs of this workflow executing at once on one worker. */
  concurrency?: number;
  /** Default retry policy for the workflow's steps. */
  retry?: RetryPolicy;
  /** Default run timeout (from the scheduled start until it must be finished). */
  timeout?: Duration;
  /**
   * Cron schedules that start this workflow. Their `input` must match the
   * input type of `run` (and is required if `run` requires an input).
   */
  schedules?: ReadonlyArray<ScheduleDefinition<In>>;
  /**
   * The workflow function. Annotate `input` to declare the workflow's input
   * type. It must be plain JSON, since that is what the workflow receives
   * (`defineWorkflow` rejects e.g. a `Date` in it at compile time, see
   * {@link ValidInput}); make it optional (`input?: T`) if runs may be
   * started without one.
   */
  run: (ctx: WorkflowContext<In>, input: In) => Promise<Out> | Out;
}

/** A workflow definition returned by {@link defineWorkflow}. */
export interface WorkflowDefinition<In = unknown, Out = unknown> {
  /** Unique workflow name; runs are routed to workers by it. */
  readonly name: string;
  /** Queue that runs are started on by default; `undefined` means `default` (or the worker's queue). */
  readonly queue: string | undefined;
  /** Maximum number of runs of this workflow executing at once on one worker; `undefined`: no limit. */
  readonly concurrency: number | undefined;
  /** Default retry policy of the workflow's steps; `undefined`: the SDK defaults (`DEFAULT_RETRY_POLICY`). */
  readonly retry: RetryPolicy | undefined;
  /** Default run timeout; `undefined`: runs never time out. */
  readonly timeout: Duration | undefined;
  /** Cron schedules that start this workflow (upserted by workers on start). */
  readonly schedules: ReadonlyArray<ScheduleDefinition<In>>;
  /** The workflow function. */
  readonly run: (ctx: WorkflowContext<In>, input: In) => Promise<Out> | Out;
}

/** Any workflow definition. */
// biome-ignore lint/suspicious/noExplicitAny: required for variance-agnostic matching of definitions.
export type AnyWorkflow = WorkflowDefinition<any, any>;

/** Input type of a workflow definition. */
export type WorkflowInput<W> = W extends WorkflowDefinition<infer In, unknown> ? In : never;

/**
 * Output type of a workflow definition, as callers receive it: the JSON form
 * ({@link Jsonify}) of what `run` returns.
 */
export type WorkflowOutput<W> = W extends WorkflowDefinition<infer _In, infer Out> ? Jsonify<Out> : never;

/**
 * Argument tuple `[input, options?]` that makes `input` optional when the
 * workflow accepts `undefined` / `void`.
 */
export type InputArgs<In, Opts> = undefined extends In ? [input?: In, options?: Opts] : [input: In, options?: Opts];

const NAME_MAX = 256;
const SCHEDULE_ID = /^[A-Za-z0-9._:-]{1,128}$/;

/**
 * Defines a workflow. The input and output types are inferred from `run`.
 * The options are validated here, so that a mistake (e.g. an invalid
 * duration) fails at start-up rather than in every run.
 *
 * @example
 * export const sendReport = defineWorkflow({
 *   name: 'send-report',
 *   retry: { maxAttempts: 5 },
 *   async run(ctx, input: { userId: string }) {
 *     const data = await ctx.step('load', () => loadData(input.userId));
 *     await ctx.step('send', () => sendMail(data));
 *     return { sent: true };
 *   },
 * });
 *
 * @throws {RangeError} / {TypeError} for invalid options.
 */
export function defineWorkflow<In = void, Out = unknown>(
  options: WorkflowOptions<In, Out> & ValidInput<In>,
): WorkflowDefinition<In, Awaited<Out>> {
  validateName('workflow name', options.name);
  const where = `workflow "${options.name}"`;
  if (options.queue !== undefined) {
    validateName('queue', options.queue);
  }
  if (options.concurrency !== undefined && !(Number.isInteger(options.concurrency) && options.concurrency >= 1)) {
    throw new RangeError(`${where}: concurrency must be a positive integer`);
  }
  if (typeof options.run !== 'function') {
    throw new TypeError(`${where}: run must be a function`);
  }
  check(where, () => resolveRetryPolicy(options.retry));
  warnAboutRetryStorm(where, options.retry);
  checkDuration(where, 'timeout', options.timeout);
  const ids = new Set<string>();
  for (const schedule of options.schedules ?? []) {
    if (typeof schedule.id !== 'string' || !SCHEDULE_ID.test(schedule.id)) {
      throw new RangeError(
        `${where}: schedule id must be 1-128 characters of A-Za-z0-9._:-, got ${JSON.stringify(schedule.id)}`,
      );
    }
    if (ids.has(schedule.id)) {
      throw new RangeError(`${where}: duplicate schedule id "${schedule.id}"`);
    }
    ids.add(schedule.id);
    const at = `${where}, schedule "${schedule.id}"`;
    if (typeof schedule.cron !== 'string' || schedule.cron.trim() === '') {
      throw new RangeError(`${at}: cron must be a non-empty string`);
    }
    checkDuration(at, 'timeout', schedule.timeout);
    checkDuration(at, 'catchupWindow', schedule.catchupWindow);
  }
  return Object.freeze({
    name: options.name,
    queue: options.queue,
    concurrency: options.concurrency,
    retry: options.retry,
    timeout: options.timeout,
    schedules: Object.freeze([...(options.schedules ?? [])]),
    run: options.run as WorkflowDefinition<In, Awaited<Out>>['run'],
  });
}

/** Retry intervals below this are a retry storm when combined with endless attempts. */
export const MIN_ENDLESS_RETRY_INTERVAL_MS = 1_000;

/**
 * The problem with a retry policy that retries forever almost without
 * pausing (`maxAttempts: Infinity` with an `initialInterval` under 1 s), or
 * `undefined` if there is none. Such a step that keeps failing retries
 * several times a second for as long as the run exists, and a few of them
 * keep the server's single writer and the disk busy for everyone.
 */
export function retryStormProblem(policy: ResolvedRetryPolicy): string | undefined {
  if (policy.maxAttempts !== Number.POSITIVE_INFINITY || policy.initialIntervalMs >= MIN_ENDLESS_RETRY_INTERVAL_MS) {
    return undefined;
  }
  return `retry.maxAttempts is Infinity with an initialInterval of ${policy.initialIntervalMs} ms: a step that keeps failing retries without pause for as long as the run exists, which loads the server for every other workflow; use an initialInterval of at least 1s (or a finite maxAttempts)`;
}

/** Emits a process warning for a workflow retry policy that {@link retryStormProblem} objects to. */
function warnAboutRetryStorm(where: string, retry: RetryPolicy | undefined): void {
  const problem = retryStormProblem(resolveRetryPolicy(retry));
  if (problem !== undefined) {
    globalThis.process?.emitWarning?.(`${where}: ${problem}`, {
      type: 'ChibitempoWarning',
      code: 'CHIBITEMPO_RETRY_STORM',
    });
  }
}

/** Runs `validate`, prefixing the message of an error it throws with `where`. */
function check(where: string, validate: () => unknown): void {
  try {
    validate();
  } catch (err) {
    if (err instanceof RangeError) {
      throw new RangeError(`${where}: ${err.message}`, { cause: err });
    }
    if (err instanceof TypeError) {
      throw new TypeError(`${where}: ${err.message}`, { cause: err });
    }
    throw err;
  }
}

function checkDuration(where: string, what: string, value: Duration | undefined): void {
  if (value !== undefined) {
    check(`${where}: ${what}`, () => toMillis(value));
  }
}

/**
 * Validates a workflow / queue / signal name like the server does.
 *
 * @throws {RangeError} if invalid.
 */
export function validateName(what: string, name: string): void {
  if (typeof name !== 'string' || name.length === 0 || name.length > NAME_MAX || hasControlChars(name)) {
    throw new RangeError(
      `${what} must be 1-${NAME_MAX} characters without control characters, got ${JSON.stringify(name)}`,
    );
  }
}

/** `true` if `s` contains ASCII control characters. */
export function hasControlChars(s: string): boolean {
  for (let i = 0; i < s.length; i++) {
    const c = s.charCodeAt(i);
    if (c < 0x20 || c === 0x7f) {
      return true;
    }
  }
  return false;
}
