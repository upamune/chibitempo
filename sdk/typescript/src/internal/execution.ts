import { type Duration, toMillis } from '../duration.js';
import {
  ApiError,
  ChildRunFailedError,
  LeaseLostError,
  NonDeterminismError,
  NonRetryableError,
  SerializationError,
  StepFailedError,
  StepTimeoutError,
  serializeError,
  WorkerShutdownError,
} from '../errors.js';
import type { ErrorInfo, Step, StepKind, Task } from '../gen/types.gen.js';
import { toJsonValue } from '../json.js';
import { type Logger, withFields } from '../logger.js';
import { type ResolvedRetryPolicy, resolveRetryPolicy, retryDelayMs } from '../retry.js';
import type {
  AnyWorkflow,
  InvokeOptions,
  StepContext,
  StepOptions,
  WaitForSignalOptions,
  WorkflowContext,
} from '../workflow.js';
import { hasControlChars, validateName } from '../workflow.js';
import { never, nextMacrotask } from './async.js';
import { type CallData, type CallResult, retryTransient, type Transport } from './transport.js';

/** How an execution ended. */
export type ExecutionOutcome =
  /** The workflow returned and the run was completed. */
  | 'completed'
  /** The workflow threw (or was non-deterministic) and the run was failed. */
  | 'failed'
  /** Every branch is blocked; the run was suspended until something happens. */
  | 'suspended'
  /** The execution was discarded (lease lost, cancelled, shutdown, unexpected server state). */
  | 'aborted';

/** Dependencies of an {@link Execution}. */
export interface ExecutionOptions {
  readonly transport: Transport;
  readonly task: Task;
  readonly workflow: AnyWorkflow;
  /** Logger for SDK messages about this run. */
  readonly logger: Logger;
  /** Logger handed to workflow code as `ctx.log` (replay-aware wrapper added here). */
  readonly userLogger: Logger;
  /** Source of randomness for retry jitter (tests inject a fixed one). */
  readonly random?: () => number;
}

/** What a step operation resolved to. */
type Resolution<T> =
  | { readonly type: 'value'; readonly value: T }
  | { readonly type: 'error'; readonly error: unknown }
  | { readonly type: 'blocked' };

const BLOCKED: Resolution<never> = Object.freeze({ type: 'blocked' });

function value<T>(v: T): Resolution<T> {
  return { type: 'value', value: v };
}

function failure<T>(error: unknown): Resolution<T> {
  return { type: 'error', error };
}

/**
 * Thrown internally after the execution has been stopped (lease lost, fatal
 * error, abandoned). Operations that see it leave the workflow's promise
 * pending forever instead of surfacing anything to workflow code.
 */
class Stopped extends Error {
  constructor() {
    super('execution stopped');
    this.name = 'Stopped';
  }
}

/** Maximum length of a step key (including `#n` suffixes). */
const STEP_KEY_MAX = 512;
/** Delay before a run is offered again after the execution was abandoned. */
const ABANDON_RELEASE_DELAY_MS = 5_000;
/** Message length used when a run's full error details were rejected by the server. */
const MINIMAL_MESSAGE_CHARS = 1_000;
/** Timeout of the best-effort `releaseRun` call on shutdown / abandonment. */
const RELEASE_TIMEOUT_MS = 5_000;
/**
 * Consecutive quiet rounds (setImmediate → setTimeout(0) → setImmediate)
 * required before an idle execution is suspended. Gives workflow code that
 * awaits already-resolved or immediately-resolving promises a chance to reach
 * its next step first.
 */
const IDLE_SETTLE_ROUNDS = 2;

/**
 * Executes one leased run: replays the recorded steps, runs new ones and
 * finally completes, fails or suspends the run (DESIGN.md §3).
 *
 * Bookkeeping for suspension: `activity` counts step functions currently
 * executing plus API calls in flight; `blocked` counts branches waiting on a
 * timer, retry back-off, signal or child run (their promises never settle in
 * this execution). When `activity === 0 && blocked > 0` persists for a few
 * event-loop turns while the workflow promise is unsettled, the run is
 * suspended and the execution discarded.
 */
export class Execution {
  readonly runId: string;
  readonly leaseId: string;
  readonly workflowName: string;

  private readonly transport: Transport;
  private readonly workflow: AnyWorkflow;
  private readonly task: Task;
  private readonly log: Logger;
  private readonly userLogger: Logger;
  private readonly random: () => number;
  private readonly serverTimeMs: number;

  /** Recorded steps by key (updated with every server response). */
  private readonly steps = new Map<string, Step>();
  /** Per base key: how many times it has been used in this execution. */
  private readonly keyCounts = new Map<string, number>();
  /** Every final step key handed out in this execution. */
  private readonly usedKeys = new Set<string>();

  /** Aborted for workflow code: cancellation, lease loss, shutdown, fatal errors. */
  private readonly ctxController = new AbortController();
  /** Aborted when the execution is discarded; cancels in-flight API calls. */
  private readonly lifeController = new AbortController();

  /**
   * `running`: workflow executing. `finishing`: the outcome is being reported
   * (workflow settled, suspending or fatal); no new operations start.
   * `done`: nothing more happens.
   */
  private state: 'running' | 'finishing' | 'done' = 'running';
  private terminating = false;
  private activity = 0;
  private blocked = 0;
  /** Bumped on every change of `activity` / `blocked`; used by the idle check. */
  private progress = 0;
  private idleCheckScheduled = false;
  private activityWaiters: Array<() => void> = [];

  /** Recorded steps that already have a final result (replayed without work). */
  private readonly resolvedRecorded: number;
  private replayedResolved = 0;
  private newWorkStarted = false;

  private resolveDone: (outcome: ExecutionOutcome) => void = () => {};
  private readonly done: Promise<ExecutionOutcome>;

  constructor(options: ExecutionOptions) {
    this.transport = options.transport;
    this.workflow = options.workflow;
    this.task = options.task;
    this.runId = options.task.run.id;
    this.leaseId = options.task.lease_id;
    this.workflowName = options.task.run.workflow;
    this.log = options.logger;
    this.userLogger = options.userLogger;
    this.random = options.random ?? Math.random;
    this.serverTimeMs = Date.parse(options.task.server_time);
    for (const step of options.task.steps) {
      this.steps.set(step.key, step);
    }
    this.resolvedRecorded = options.task.steps.filter((s) => isResolved(s)).length;
    this.done = new Promise((resolve) => {
      this.resolveDone = resolve;
    });
  }

  /** Aborted when workflow code must stop (see {@link WorkflowContext.signal}). */
  get signal(): AbortSignal {
    return this.ctxController.signal;
  }

  /** `true` once the execution has finished or been discarded. */
  get isDone(): boolean {
    return this.state === 'done';
  }

  /**
   * Starts the workflow function. Resolves once the run has been completed,
   * failed or suspended, or the execution was aborted. Never rejects.
   */
  run(): Promise<ExecutionOutcome> {
    const ctx = this.createContext();
    let result: Promise<unknown>;
    try {
      result = Promise.resolve(this.workflow.run(ctx, ctx.input));
    } catch (err) {
      result = Promise.reject(err);
    }
    result.then(
      (output) => this.onSettled({ ok: true, value: output }),
      (error: unknown) => this.onSettled({ ok: false, error }),
    );
    return this.done;
  }

  /**
   * Discards the execution: aborts workflow and step signals and in-flight API
   * calls. Makes no further API calls. Idempotent.
   */
  abort(reason: unknown): void {
    if (this.state === 'done') {
      return;
    }
    this.log.debug('execution aborted', { reason: reason instanceof Error ? reason.message : String(reason) });
    this.state = 'done';
    this.ctxController.abort(reason);
    this.lifeController.abort(reason);
    this.flushActivityWaiters();
    this.resolveDone('aborted');
  }

  /**
   * Aborts the execution because the worker shuts down and hands the run back
   * to the server (`releaseRun`) so another worker can resume it right away.
   */
  async shutdown(): Promise<void> {
    if (this.state === 'done') {
      return;
    }
    this.abort(new WorkerShutdownError());
    await this.release(0);
  }

  // ---------------------------------------------------------------------------
  // Workflow context
  // ---------------------------------------------------------------------------

  private createContext(): WorkflowContext<unknown> {
    const exec = this;
    const input: unknown = this.task.run.input ?? null;
    const log = replayAwareLogger(
      withFields(this.userLogger, { run_id: this.runId, workflow: this.workflowName, attempt: this.task.run.attempt }),
      () => this.isReplaying,
    );

    function step<T>(
      key: string,
      optionsOrFn: StepOptions | ((step: StepContext) => Promise<T> | T),
      maybeFn?: (step: StepContext) => Promise<T> | T,
    ): Promise<T> {
      const [options, fn] = typeof optionsOrFn === 'function' ? [{}, optionsOrFn] : [optionsOrFn ?? {}, maybeFn];
      return exec.step(key, options, fn);
    }

    return {
      runId: this.runId,
      workflow: this.workflowName,
      attempt: this.task.run.attempt,
      input,
      signal: this.ctxController.signal,
      log,
      get isReplaying() {
        return exec.isReplaying;
      },
      step,
      sleep: (key: string, duration: Duration) => this.sleep(key, { duration }),
      sleepUntil: (key: string, until: Date | string | number) => this.sleep(key, { until }),
      waitForSignal: <T>(name: string, options?: WaitForSignalOptions) => this.waitForSignal<T>(name, options ?? {}),
      invoke: (key: string, workflow: AnyWorkflow | string, input?: unknown, options?: InvokeOptions) =>
        this.invoke(key, workflow, input, options ?? {}),
    } as WorkflowContext<unknown>;
  }

  /** `true` while workflow code is still re-reaching steps that already have a final result. */
  private get isReplaying(): boolean {
    return !this.newWorkStarted && this.replayedResolved < this.resolvedRecorded;
  }

  private step<T>(
    key: string,
    options: StepOptions,
    fn: ((step: StepContext) => Promise<T> | T) | undefined,
  ): Promise<T> {
    const stepKey = this.nextKey(key);
    return this.op<T>(async () => {
      if (typeof fn !== 'function') {
        throw new TypeError(`ctx.step("${key}"): expected a function`);
      }
      const policy = resolveRetryPolicy(this.workflow.retry, options.retry);
      const timeoutMs = options.timeout === undefined ? undefined : toMillis(options.timeout);
      const recorded = this.lookup(stepKey);
      let attempt = 1;
      if (recorded) {
        if (recorded.kind !== 'run') {
          return this.kindMismatch(stepKey, recorded.kind, 'run');
        }
        if (recorded.status !== 'retrying') {
          return this.resolveStep<T>(recorded, 'run');
        }
        if (!this.isDue(recorded.wake_at)) {
          return BLOCKED;
        }
        attempt = recorded.attempts + 1;
      }
      return this.executeStep(stepKey, attempt, policy, timeoutMs, fn);
    });
  }

  private sleep(key: string, target: { duration: Duration } | { until: Date | string | number }): Promise<void> {
    const stepKey = this.nextKey(key);
    return this.op<unknown>(async () => {
      const body =
        'duration' in target ? { duration_ms: toMillis(target.duration) } : { until: toIsoTimestamp(target.until) };
      const recorded = this.lookup(stepKey);
      if (recorded) {
        return this.resolveStep(recorded, 'sleep');
      }
      const step = await this.leaseCall('sleepStep', stepKey, (signal) =>
        this.transport.api.sleepStep({
          path: { run_id: this.runId },
          body: { lease_id: this.leaseId, key: stepKey, ...body },
          signal,
        }),
      );
      return this.resolveStep(step, 'sleep');
    }).then(() => undefined);
  }

  private waitForSignal<T>(name: string, options: WaitForSignalOptions): Promise<T | null> {
    const stepKey = this.nextKey(options.key ?? `signal:${name}`);
    return this.op<T | null>(async () => {
      validateName('signal name', name);
      const timeoutMs = options.timeout === undefined ? undefined : toMillis(options.timeout);
      const recorded = this.lookup(stepKey);
      if (recorded) {
        return this.resolveStep<T | null>(recorded, 'signal');
      }
      const step = await this.leaseCall('waitSignalStep', stepKey, (signal) =>
        this.transport.api.waitSignalStep({
          path: { run_id: this.runId },
          body: {
            lease_id: this.leaseId,
            key: stepKey,
            signal: name,
            ...(timeoutMs === undefined ? {} : { timeout_ms: timeoutMs }),
          },
          signal,
        }),
      );
      return this.resolveStep<T | null>(step, 'signal');
    });
  }

  private invoke<T>(key: string, workflow: AnyWorkflow | string, input: unknown, options: InvokeOptions): Promise<T> {
    const stepKey = this.nextKey(key);
    return this.op<T>(async () => {
      const definition = typeof workflow === 'string' ? undefined : workflow;
      const name = typeof workflow === 'string' ? workflow : workflow.name;
      validateName('workflow name', name);
      const queue = options.queue ?? definition?.queue;
      const timeout = options.timeout ?? definition?.timeout;
      const body = {
        lease_id: this.leaseId,
        key: stepKey,
        workflow: name,
        input: toJsonValue(input, `input of child workflow "${name}" (step "${stepKey}")`),
        ...(queue === undefined ? {} : { queue }),
        ...(timeout === undefined ? {} : { timeout_ms: Math.max(1, toMillis(timeout)) }),
        ...(options.metadata === undefined
          ? {}
          : { metadata: toJsonValue(options.metadata, `metadata of step "${stepKey}"`) }),
      };
      const recorded = this.lookup(stepKey);
      if (recorded) {
        return this.resolveStep<T>(recorded, 'invoke');
      }
      const step = await this.leaseCall('invokeStep', stepKey, (signal) =>
        this.transport.api.invokeStep({ path: { run_id: this.runId }, body, signal }),
      );
      return this.resolveStep<T>(step, 'invoke');
    });
  }

  // ---------------------------------------------------------------------------
  // Steps
  // ---------------------------------------------------------------------------

  /**
   * Returns the key for the next use of `key` in this execution: `key`, then
   * `key#2`, `key#3`, … (skipping keys that were used explicitly).
   */
  private nextKey(key: string): string {
    let n = this.keyCounts.get(key) ?? 0;
    let candidate: string;
    do {
      n++;
      candidate = n === 1 ? key : `${key}#${n}`;
    } while (this.usedKeys.has(candidate));
    this.keyCounts.set(key, n);
    this.usedKeys.add(candidate);
    return candidate;
  }

  /** Looks up a recorded step and updates the replay bookkeeping. */
  private lookup(stepKey: string): Step | undefined {
    if (stepKey.length === 0 || stepKey.length > STEP_KEY_MAX || hasControlChars(stepKey)) {
      throw new RangeError(
        `step key must be 1-${STEP_KEY_MAX} characters without control characters, got ${JSON.stringify(stepKey)}`,
      );
    }
    const recorded = this.steps.get(stepKey);
    if (recorded && isResolved(recorded)) {
      this.replayedResolved++;
    } else {
      this.newWorkStarted = true;
    }
    return recorded;
  }

  private isDue(wakeAt: string | null): boolean {
    return wakeAt === null || Date.parse(wakeAt) <= this.serverTimeMs;
  }

  /** Maps a recorded step onto what the workflow observes. */
  private resolveStep<T>(step: Step, expected: StepKind): Resolution<T> {
    this.steps.set(step.key, step);
    if (step.kind !== expected) {
      return this.kindMismatch(step.key, step.kind, expected);
    }
    switch (step.status) {
      case 'completed':
        return value((expected === 'sleep' ? undefined : (step.output ?? null)) as T);
      case 'timed_out':
        return value(null as T);
      case 'failed': {
        const info = step.error ?? { name: 'Error', message: 'step failed' };
        return failure(
          expected === 'invoke'
            ? new ChildRunFailedError(step.key, info)
            : new StepFailedError(step.key, step.attempts, info),
        );
      }
      default:
        // `retrying` / `waiting`: resolved in a later execution.
        return BLOCKED;
    }
  }

  private kindMismatch(stepKey: string, recorded: StepKind, used: StepKind): never {
    void this.fatal(
      new NonDeterminismError(
        stepKey,
        `step "${stepKey}" was recorded as a "${recorded}" step but is now used as "${used}"`,
      ),
    );
    throw new Stopped();
  }

  private async executeStep<T>(
    stepKey: string,
    attempt: number,
    policy: ResolvedRetryPolicy,
    timeoutMs: number | undefined,
    fn: (step: StepContext) => Promise<T> | T,
  ): Promise<Resolution<T>> {
    const outcome = await this.track(() => this.callStepFunction(stepKey, attempt, timeoutMs, fn));
    if (this.state === 'done') {
      throw new Stopped();
    }
    if (!outcome.ok) {
      return this.reportStepFailure<T>(stepKey, attempt, outcome.error, policy, false);
    }
    let output: unknown;
    try {
      output = toJsonValue(outcome.value, `output of step "${stepKey}"`);
    } catch (err) {
      return this.reportStepFailure<T>(stepKey, attempt, err, policy, true);
    }
    let step: Step;
    try {
      step = await this.leaseCall('completeStep', stepKey, (signal) =>
        this.transport.api.completeStep({
          path: { run_id: this.runId },
          body: { lease_id: this.leaseId, key: stepKey, output },
          signal,
        }),
      );
    } catch (err) {
      // The output was rejected (e.g. larger than the server's body limit):
      // retrying would produce the same output, so fail the step for good.
      if (err instanceof ApiError && (err.status === 400 || err.status === 413)) {
        return this.reportStepFailure<T>(stepKey, attempt, err, policy, true);
      }
      throw err;
    }
    // Use the stored output: another execution may have completed the step first.
    return this.resolveStep<T>(step, 'run');
  }

  private async callStepFunction<T>(
    stepKey: string,
    attempt: number,
    timeoutMs: number | undefined,
    fn: (step: StepContext) => Promise<T> | T,
  ): Promise<{ ok: true; value: T } | { ok: false; error: unknown }> {
    const controller = new AbortController();
    const parent = this.ctxController.signal;
    const onAbort = (): void => controller.abort(parent.reason);
    if (parent.aborted) {
      onAbort();
    } else {
      parent.addEventListener('abort', onAbort, { once: true });
    }
    const stepContext: StepContext = {
      attempt,
      signal: controller.signal,
      runId: this.runId,
      stepKey,
      idempotencyKey: `${this.runId}:${stepKey}`,
    };
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      const work = (async () => fn(stepContext))();
      if (timeoutMs === undefined) {
        return { ok: true, value: await work };
      }
      // The step function may keep running after a timeout if it ignores its
      // signal; make sure its eventual rejection is not reported as unhandled.
      work.catch(() => {});
      const timeout = new Promise<never>((_, reject) => {
        timer = setTimeout(() => {
          const error = new StepTimeoutError(stepKey, timeoutMs);
          controller.abort(error);
          reject(error);
        }, timeoutMs);
      });
      return { ok: true, value: await Promise.race([work, timeout]) };
    } catch (error) {
      return { ok: false, error };
    } finally {
      clearTimeout(timer);
      parent.removeEventListener('abort', onAbort);
    }
  }

  /**
   * Records a failed attempt: schedules a durable retry (the branch blocks) or
   * fails the step permanently (`StepFailedError` is thrown into the workflow).
   */
  private async reportStepFailure<T>(
    stepKey: string,
    attempt: number,
    error: unknown,
    policy: ResolvedRetryPolicy,
    forceNonRetryable: boolean,
  ): Promise<Resolution<T>> {
    if (this.ctxController.signal.aborted) {
      // The failure is most likely a consequence of the abort; do not record it.
      throw new Stopped();
    }
    const info: ErrorInfo = serializeError(error);
    const retryable =
      !forceNonRetryable &&
      !(error instanceof NonRetryableError || info.name === 'NonRetryableError') &&
      !(error instanceof SerializationError) &&
      !policy.nonRetryableErrors.has(info.name) &&
      attempt < policy.maxAttempts;
    const retryDelay = retryable ? retryDelayMs(policy, attempt, this.random) : undefined;
    if (retryDelay === undefined) {
      this.log.warn('step failed permanently', { step: stepKey, attempt, error });
    } else {
      this.log.info('step attempt failed, retry scheduled', { step: stepKey, attempt, retry_in_ms: retryDelay, error });
    }
    const step = await this.leaseCall('failStep', stepKey, (signal) =>
      this.transport.api.failStep({
        path: { run_id: this.runId },
        body: {
          lease_id: this.leaseId,
          key: stepKey,
          attempt,
          error: info,
          ...(retryDelay === undefined ? {} : { retry_delay_ms: retryDelay }),
        },
        signal,
      }),
    );
    // `retrying` blocks until the next execution; a duplicate report may also
    // return a step that was completed / failed by another attempt.
    return this.resolveStep<T>(step, 'run');
  }

  // ---------------------------------------------------------------------------
  // Operation plumbing
  // ---------------------------------------------------------------------------

  /**
   * Runs a context operation and settles the promise handed to workflow code:
   * values resolve, errors reject, blocked branches (and stopped executions)
   * never settle.
   */
  private op<T>(body: () => Promise<Resolution<T>>): Promise<T> {
    if (this.state !== 'running') {
      return never();
    }
    return new Promise<T>((resolve, reject) => {
      body().then(
        (res) => {
          if (this.state === 'done') {
            return;
          }
          if (res.type === 'value') {
            resolve(res.value);
          } else if (res.type === 'error') {
            reject(res.error);
          } else {
            this.block();
          }
        },
        (err: unknown) => {
          if (err instanceof Stopped || this.state === 'done') {
            return;
          }
          reject(err);
        },
      );
    });
  }

  /** Counts `fn` as activity (the execution is not idle while it runs). */
  private async track<T>(fn: () => Promise<T>): Promise<T> {
    this.activity++;
    this.progress++;
    try {
      return await fn();
    } finally {
      this.activity--;
      this.progress++;
      if (this.activity === 0) {
        this.flushActivityWaiters();
      }
      this.scheduleIdleCheck();
    }
  }

  /**
   * Performs a lease-authenticated API call, retrying transient failures.
   * Lease loss aborts the execution, `step_conflict` fails the run as
   * non-deterministic and `invalid_state` abandons the execution; in these
   * cases {@link Stopped} is thrown. Other API errors are rethrown.
   */
  private async leaseCall<R extends CallResult<unknown>>(
    what: string,
    stepKey: string | undefined,
    invoke: (signal: AbortSignal) => Promise<R>,
  ): Promise<CallData<R>> {
    const signal = this.lifeController.signal;
    try {
      return await this.track(() =>
        retryTransient(() => this.transport.call(invoke, { signal }), {
          signal,
          logger: this.log,
          what,
        }),
      );
    } catch (err) {
      if (signal.aborted) {
        throw new Stopped();
      }
      if (err instanceof ApiError) {
        if (err.status === 404 || err.code === 'lease_lost') {
          this.abort(new LeaseLostError(this.runId, err.problem?.detail));
          throw new Stopped();
        }
        if (err.code === 'step_conflict') {
          void this.fatal(new NonDeterminismError(stepKey ?? '', err.problem?.detail ?? err.message));
          throw new Stopped();
        }
        if (err.code === 'invalid_state') {
          void this.abandon(`${what} was rejected: ${err.message}`);
          throw new Stopped();
        }
      }
      throw err;
    }
  }

  private flushActivityWaiters(): void {
    const waiters = this.activityWaiters;
    this.activityWaiters = [];
    for (const wake of waiters) {
      wake();
    }
  }

  private waitForActivities(): Promise<void> {
    if (this.activity === 0 || this.state === 'done') {
      return Promise.resolve();
    }
    return new Promise((resolve) => this.activityWaiters.push(resolve));
  }

  // ---------------------------------------------------------------------------
  // Suspension and completion
  // ---------------------------------------------------------------------------

  private block(): void {
    this.blocked++;
    this.progress++;
    this.scheduleIdleCheck();
  }

  private isIdle(): boolean {
    return this.state === 'running' && this.activity === 0 && this.blocked > 0;
  }

  private scheduleIdleCheck(): void {
    if (this.idleCheckScheduled || !this.isIdle()) {
      return;
    }
    this.idleCheckScheduled = true;
    void this.idleCheck();
  }

  /**
   * Waits until the execution has been idle for a few event-loop turns
   * without any progress, then suspends the run.
   */
  private async idleCheck(): Promise<void> {
    let quietRounds = 0;
    while (this.isIdle() && quietRounds < IDLE_SETTLE_ROUNDS) {
      const before = this.progress;
      await nextMacrotask();
      await new Promise<void>((resolve) => setTimeout(resolve, 0));
      await nextMacrotask();
      quietRounds = this.progress === before ? quietRounds + 1 : 0;
    }
    this.idleCheckScheduled = false;
    if (this.isIdle()) {
      await this.suspend();
    }
  }

  private async suspend(): Promise<void> {
    this.state = 'finishing';
    this.terminating = true;
    try {
      const run = await this.leaseCall('suspendRun', undefined, (signal) =>
        this.transport.api.suspendRun({ path: { run_id: this.runId }, body: { lease_id: this.leaseId }, signal }),
      );
      this.log.debug('run suspended', { wake_at: run.wake_at, blocked_branches: this.blocked });
      this.finish('suspended');
    } catch (err) {
      if (!(err instanceof Stopped)) {
        await this.abandon(`suspendRun failed: ${describe(err)}`);
      }
    }
  }

  private async onSettled(result: { ok: true; value: unknown } | { ok: false; error: unknown }): Promise<void> {
    if (this.state !== 'running') {
      return;
    }
    this.state = 'finishing';
    await this.waitForActivities();
    if (this.isDone || this.terminating) {
      return;
    }
    this.terminating = true;
    let outcome = result;
    if (outcome.ok) {
      try {
        const output = toJsonValue(outcome.value, `output of workflow "${this.workflowName}"`);
        await this.leaseCall('completeRun', undefined, (signal) =>
          this.transport.api.completeRun({
            path: { run_id: this.runId },
            body: { lease_id: this.leaseId, output },
            signal,
          }),
        );
        this.log.info('run completed');
        this.finish('completed');
        return;
      } catch (err) {
        if (err instanceof Stopped) {
          return;
        }
        outcome = { ok: false, error: err };
      }
    }
    await this.failRun(serializeError(outcome.error));
  }

  /** Fails the run because workflow code is not deterministic. */
  private async fatal(error: NonDeterminismError): Promise<void> {
    if (this.state === 'done' || this.terminating) {
      return;
    }
    this.log.error('non-deterministic workflow; failing the run', { error });
    this.state = 'finishing';
    this.terminating = true;
    this.ctxController.abort(error);
    await this.failRun(serializeError(error));
  }

  private async failRun(info: ErrorInfo): Promise<void> {
    const send = (error: ErrorInfo) =>
      this.leaseCall('failRun', undefined, (signal) =>
        this.transport.api.failRun({
          path: { run_id: this.runId },
          body: { lease_id: this.leaseId, error },
          signal,
        }),
      );
    try {
      try {
        await send(info);
      } catch (err) {
        // The error details were rejected (e.g. too large): report the bare error.
        if (!(err instanceof ApiError && (err.status === 400 || err.status === 413))) {
          throw err;
        }
        await send({ name: info.name, message: info.message.slice(0, MINIMAL_MESSAGE_CHARS) });
      }
      this.log.info('run failed', { error_name: info.name, error_message: info.message });
      this.finish('failed');
    } catch (err) {
      if (!(err instanceof Stopped)) {
        await this.abandon(`failRun failed: ${describe(err)}`);
      }
    }
  }

  /**
   * Gives up on this execution after an unexpected server response: aborts it
   * and releases the run with a delay so that a fresh execution replays it.
   */
  private async abandon(reason: string): Promise<void> {
    if (this.state === 'done') {
      return;
    }
    this.log.error('abandoning execution; the run will be retried', { reason });
    this.abort(new Error(`execution abandoned: ${reason}`));
    await this.release(ABANDON_RELEASE_DELAY_MS);
  }

  /** Best-effort `releaseRun` after the execution was aborted. */
  private async release(delayMs: number): Promise<void> {
    try {
      await this.transport.call(
        (signal) =>
          this.transport.api.releaseRun({
            path: { run_id: this.runId },
            body: { lease_id: this.leaseId, ...(delayMs > 0 ? { delay_ms: delayMs } : {}) },
            signal,
          }),
        { timeoutMs: RELEASE_TIMEOUT_MS },
      );
      this.log.debug('run released', { delay_ms: delayMs });
    } catch (err) {
      // The lease expires on its own; nothing is lost.
      this.log.debug('releaseRun failed', { error: err });
    }
  }

  private finish(outcome: ExecutionOutcome): void {
    if (this.state === 'done') {
      return;
    }
    this.state = 'done';
    this.flushActivityWaiters();
    this.resolveDone(outcome);
  }
}

/** `true` for steps whose outcome is final (replayed without any work). */
function isResolved(step: Step): boolean {
  return step.status === 'completed' || step.status === 'failed' || step.status === 'timed_out';
}

function toIsoTimestamp(until: Date | string | number): string {
  const date = until instanceof Date ? until : new Date(until);
  if (Number.isNaN(date.getTime())) {
    throw new RangeError(`invalid sleepUntil time: ${String(until)}`);
  }
  return date.toISOString();
}

function describe(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

/** Wraps `logger` so that nothing is logged while `replaying()` returns true. */
function replayAwareLogger(logger: Logger, replaying: () => boolean): Logger {
  return {
    debug: (message, fields) => {
      if (!replaying()) logger.debug(message, fields);
    },
    info: (message, fields) => {
      if (!replaying()) logger.info(message, fields);
    },
    warn: (message, fields) => {
      if (!replaying()) logger.warn(message, fields);
    },
    error: (message, fields) => {
      if (!replaying()) logger.error(message, fields);
    },
  };
}
