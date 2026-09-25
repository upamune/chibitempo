import type { Duration } from './duration.js';
import type { OverlapPolicy } from './gen/types.gen.js';
import type { Logger } from './logger.js';
import type { RetryPolicy } from './retry.js';

/** What a step function receives. */
export interface StepContext {
  /** 1-based attempt number of this execution of the step. */
  readonly attempt: number;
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
  /** Give up after this long and resolve to `null`. Default: wait forever. */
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
 */
export interface WorkflowContext<In = unknown> {
  /** Id of the run being executed. */
  readonly runId: string;
  /** Workflow name. */
  readonly workflow: string;
  /** How many times the run has been leased to a worker (1 on the first execution). */
  readonly attempt: number;
  /** The run's input (JSON-decoded). Same as the `input` argument of `run`. */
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
   * Using the same key twice in one execution is allowed: the second use gets
   * the key `key#2`, the third `key#3` and so on (in call order).
   */
  step<T>(key: string, fn: (step: StepContext) => Promise<T> | T): Promise<T>;
  step<T>(key: string, options: StepOptions, fn: (step: StepContext) => Promise<T> | T): Promise<T>;

  /** Durable sleep: the run is suspended and resumed after `duration`. */
  sleep(key: string, duration: Duration): Promise<void>;

  /** Durable sleep until `until` (a `Date`, or an ISO 8601 string / epoch milliseconds). */
  sleepUntil(key: string, until: Date | string | number): Promise<void>;

  /**
   * Waits for a signal named `name` sent with `client.runs.signal()` /
   * `handle.signal()` and returns its payload. Signals sent before the
   * workflow waits are buffered. Resolves to `null` if `timeout` elapses first.
   */
  waitForSignal<T = unknown>(name: string, options?: WaitForSignalOptions): Promise<T | null>;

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

/** A cron schedule declared on a workflow. Upserted by workers on start. */
export interface ScheduleDefinition<In = unknown> {
  /** Schedule id (1-128 characters of `A-Za-z0-9._:-`), unique per server. */
  id: string;
  /**
   * Cron expression with 5 fields (minute precision), 6 fields (leading
   * seconds) or a macro such as `@hourly` / `@daily`.
   */
  cron: string;
  /** IANA time zone the expression is evaluated in. Default `UTC`. */
  timezone?: string;
  /** Input of started runs. */
  input?: In;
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
  /** Cron schedules that start this workflow. */
  schedules?: ReadonlyArray<ScheduleDefinition<In>>;
  /** The workflow function. */
  run: (ctx: WorkflowContext<In>, input: In) => Promise<Out> | Out;
}

/** A workflow definition returned by {@link defineWorkflow}. */
export interface WorkflowDefinition<In = unknown, Out = unknown> {
  readonly name: string;
  readonly queue: string | undefined;
  readonly concurrency: number | undefined;
  readonly retry: RetryPolicy | undefined;
  readonly timeout: Duration | undefined;
  readonly schedules: ReadonlyArray<ScheduleDefinition<In>>;
  readonly run: (ctx: WorkflowContext<In>, input: In) => Promise<Out> | Out;
}

/** Any workflow definition. */
// biome-ignore lint/suspicious/noExplicitAny: required for variance-agnostic matching of definitions.
export type AnyWorkflow = WorkflowDefinition<any, any>;

/** Input type of a workflow definition. */
export type WorkflowInput<W> = W extends WorkflowDefinition<infer In, unknown> ? In : never;

/** Output type of a workflow definition. */
export type WorkflowOutput<W> = W extends WorkflowDefinition<infer _In, infer Out> ? Out : never;

/**
 * Argument tuple `[input, options?]` that makes `input` optional when the
 * workflow accepts `undefined` / `void`.
 */
export type InputArgs<In, Opts> = undefined extends In ? [input?: In, options?: Opts] : [input: In, options?: Opts];

const NAME_MAX = 256;

/**
 * Defines a workflow. The input and output types are inferred from `run`.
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
 */
export function defineWorkflow<In = void, Out = unknown>(
  options: WorkflowOptions<In, Out>,
): WorkflowDefinition<In, Awaited<Out>> {
  validateName('workflow name', options.name);
  if (options.queue !== undefined) {
    validateName('queue', options.queue);
  }
  if (options.concurrency !== undefined && !(Number.isInteger(options.concurrency) && options.concurrency >= 1)) {
    throw new RangeError(`workflow "${options.name}": concurrency must be a positive integer`);
  }
  const ids = new Set<string>();
  for (const schedule of options.schedules ?? []) {
    if (ids.has(schedule.id)) {
      throw new RangeError(`workflow "${options.name}": duplicate schedule id "${schedule.id}"`);
    }
    ids.add(schedule.id);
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
