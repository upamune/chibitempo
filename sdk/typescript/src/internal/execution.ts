import { type Duration, toMillis } from '../duration.js';
import {
  ApiError,
  ChildRunFailedError,
  LeaseLostError,
  NonDeterminismError,
  NonRetryableError,
  SerializationError,
  SignalTimeoutError,
  StepFailedError,
  StepOutputTooLargeError,
  StepTimeoutError,
  serializeError,
  WorkerShutdownError,
} from '../errors.js';
import type { ErrorInfo, LeaseStatus, Step, StepKind, Task } from '../gen/types.gen.js';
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
import { hasControlChars, retryStormProblem, validateName } from '../workflow.js';
import { never, nextMacrotask, setLongTimeout } from './async.js';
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
  /**
   * After the execution was stopped, how long to wait at most for step
   * functions still running (see {@link Execution.abort}). Default
   * {@link DEFAULT_STEP_STOP_TIMEOUT_MS}.
   */
  readonly stepStopTimeoutMs?: number;
  /**
   * The worker's id. With it, a step does not start while the lease may have
   * expired (see {@link Execution.leaseExtended}): the lease is confirmed
   * with a `heartbeat` first. Without it (tests), no such check is made.
   */
  readonly workerId?: string;
  /** Called once when the execution stops holding the run's lease (see {@link Execution.holdsLease}). */
  readonly onLeaseEnd?: () => void;
  /**
   * Warn once when workflow code has waited this long for something that is
   * not a context operation. Default {@link DEFAULT_STALL_WARNING_MS}.
   */
  readonly stallWarningMs?: number;
}

/** Default of {@link ExecutionOptions.stepStopTimeoutMs}. */
export const DEFAULT_STEP_STOP_TIMEOUT_MS = 15_000;
/** Default of {@link ExecutionOptions.stallWarningMs}. */
export const DEFAULT_STALL_WARNING_MS = 60_000;

/**
 * How long before a lease's (last known) expiry a worker no longer relies on
 * it: a task is not started, and a step not begun, without confirming the
 * lease first. Leaves room for clocks that are slightly apart (a worker on
 * another machine); a clock further behind is caught by the server, whose
 * lease checks refuse the step's result.
 */
export function leaseMarginMs(leaseMs: number): number {
  return Number.isFinite(leaseMs) ? Math.max(0, Math.min(1_000, Math.floor(leaseMs / 10))) : 0;
}

/**
 * How long the step functions of a workflow may take to return once their
 * signal was aborted, where the workflow knows (e.g. a shell workflow: its
 * commands' kill grace period plus a margin). For runs of such a workflow,
 * the worker waits up to this long, or its own `stepStopTimeoutMs` if that
 * is longer, before it gives a stopped run's slot to another run or hands
 * the run back.
 */
const stepStopTimeouts = new WeakMap<AnyWorkflow, number>();

/** Step keys per workflow whose retry policy was warned about (see `warnAboutRetryStorm`). */
const retryStormWarnings = new WeakMap<AnyWorkflow, Set<string>>();
/** At most this many step keys per workflow are warned about. */
const MAX_RETRY_STORM_WARNINGS = 20;

/** Declares how long the step functions of `workflow` take to stop (see {@link stepStopTimeouts}). */
export function setStepStopTimeout(workflow: AnyWorkflow, ms: number): void {
  stepStopTimeouts.set(workflow, ms);
}

/** The time declared with {@link setStepStopTimeout}, if any. */
export function stepStopTimeoutOf(workflow: AnyWorkflow): number | undefined {
  return stepStopTimeouts.get(workflow);
}

/**
 * Position of a step result in the order in which workflow code observes
 * results. See "Result order" on {@link Execution}.
 */
export interface Order {
  /**
   * The step's `seq`: its position in the order in which the server resolved
   * the run's steps (`Infinity` if the server did not report one).
   */
  readonly seq: number;
  /** `true` for results of calls made in this execution (as opposed to recorded ones). */
  readonly live: boolean;
}

/**
 * A blocked `signal` / `invoke` step that the server may resolve while this
 * execution runs (a signal arrives, a child run finishes).
 */
interface External<T> {
  /** Key of the blocked step. */
  readonly key: string;
  /** Maps the step, once the server resolved it, onto what the workflow observes. */
  readonly map: (step: Step) => Resolution<T>;
}

/** A registered {@link External} wait: hands the resolved step to the blocked operation. */
type ExternalWait = (step: Step) => void;

/** What a step operation resolved to. */
type Resolution<T> =
  /** Results of steps carry their {@link Order}. */
  | { readonly type: 'value'; readonly value: T; readonly order: Order }
  | { readonly type: 'error'; readonly error: unknown; readonly order: Order }
  | { readonly type: 'blocked'; readonly external: External<T> | undefined };

const BLOCKED: Resolution<never> = Object.freeze({ type: 'blocked', external: undefined });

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

/** A result waiting to be handed to workflow code. */
export interface Delivery {
  readonly order: Order;
  /** Enqueue sequence number. */
  readonly n: number;
  /**
   * For live results: the number of API calls started before the result
   * arrived. Those calls may record results that the server completed
   * earlier, so the result waits for them.
   */
  readonly callsBefore: number;
  readonly deliver: () => void;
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
 * **Bookkeeping for suspension.** `activity` counts context operations being
 * processed (from the call until the result is known, including a step
 * function and the call that records its result) plus other API calls in
 * flight; `blocked` counts branches waiting on a timer, retry back-off,
 * signal or child run (their promises do not settle in this execution unless
 * the server resolves them meanwhile). When `activity === 0 && blocked > 0`
 * persists for a few event-loop turns with no result left to deliver while the
 * workflow promise is unsettled, the run is suspended and the execution
 * discarded. When the workflow settles, the outcome is reported once
 * `activity` has dropped to zero, so in-flight steps are recorded first.
 *
 * **Result order.** Workflow code may start several operations at once and
 * react to whichever finishes first (`Promise.race`, `Promise.all` over items
 * whose follow-up steps get automatic `#n` keys). To make such code take the
 * same path on every execution, results are handed to workflow code one at a
 * time in the order in which the server resolved the steps rather than in
 * call order, on the first execution and on replays alike. That order is
 * `Step.seq`: a per-run counter (1, 2, 3, …) assigned in the transaction that
 * resolves a step, so it does not depend on the server's clock.
 *
 * - Results of recorded steps are queued and released in `seq` order, one per
 *   macrotask, so that workflow code can react to each (and issue the calls
 *   that follow from it) before the next one is released.
 * - Results of calls made in this execution carry the `seq` the server
 *   returned. As the numbers have no gaps, the execution knows whether it has
 *   seen every step resolved before such a result. If it has, the result is
 *   released right away. If not, the missing ones were resolved by a call
 *   whose response has not arrived yet, or by the server itself, and:
 *   - the result is held back until every API call that was already in
 *     flight when it arrived has finished (responses can arrive out of
 *     order, and only a response tells its step's `seq`);
 *   - then the steps the server resolved after the known prefix of `seq`s
 *     are read (one read-only `listRunSteps` with `after_seq`): a signal
 *     or child run may have resolved a blocked `signal` / `invoke` wait
 *     while the run is leased, which nothing else would reveal. Those that
 *     resolved earlier are released first, exactly as a later replay will
 *     order them. The read also reveals recorded waits that workflow code
 *     has not reached yet but the server resolved during this lease: their
 *     results are kept for when the code reaches them, which closes the
 *     gap in `seq` they left (see `refreshExternalWaits`).
 *   Calls started after a result arrived cannot resolve earlier than it.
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
  private readonly stepStopTimeoutMs: number;
  private readonly workerId: string | undefined;
  private onLeaseEnd: (() => void) | undefined;
  /** The lease's expiry as last confirmed by the server (its clock, epoch ms). */
  private leaseExpiresAt: number;
  /** See {@link leaseMarginMs}. */
  private readonly leaseMarginMs: number;
  /** A `heartbeat` confirming the lease before a step starts, while one is in flight. */
  private leaseCheck: Promise<void> | undefined;
  private readonly stallWarningMs: number;
  /** Armed while workflow code awaits something other than a context operation. */
  private stallTimer: ReturnType<typeof setTimeout> | undefined;
  /** {@link progress} when {@link stallTimer} was armed. */
  private stallProgress = 0;
  private stallWarned = false;

  /** Recorded steps by key (updated with every server response). */
  private readonly steps = new Map<string, Step>();
  /** The step objects of the task (to tell recorded results from results of this execution). */
  private readonly recordedSteps: WeakSet<Step>;
  /** Every step `seq` in `1..seqPrefix` has been seen (task steps and responses). */
  private seqPrefix = 0;
  /** Seen `seq` numbers above `seqPrefix + 1`. */
  private readonly seqsAhead = new Set<number>();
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
  /**
   * Set when the worker shuts down: steps that are not running yet are not
   * started; once nothing else is going on, the run is handed back instead
   * (see {@link drain}).
   */
  private draining = false;
  /** Branches waiting for a step that was not started because of {@link draining}. */
  private heldSteps = 0;
  /** Step functions running (by call id: step key), including ones whose result is no longer awaited. */
  private readonly stepFunctions = new Map<number, string>();
  private stepFunctionIds = 0;
  private stepFunctionWaiters: Array<() => void> = [];
  /** `true` while the stopped execution still holds the run's lease (it is releasing the run). */
  private releasing = false;
  private activity = 0;
  private blocked = 0;
  /** Bumped on every change of `activity` / `blocked` / deliveries; used by the idle check. */
  private progress = 0;
  private idleCheckScheduled = false;
  private activityWaiters: Array<() => void> = [];

  /** Results waiting to be handed to workflow code, in {@link Order}. */
  private readonly deliveries = new DeliveryQueue();
  private deliveryScheduled = false;
  /** Number of results queued so far. */
  private enqueued = 0;
  /** Number of lease calls started so far (their ids). */
  private callsStarted = 0;
  /** Ids of the lease calls in flight. */
  private readonly callsInFlight = new Set<number>();
  /** Blocked `signal` / `invoke` operations that the server may resolve during this lease, by step key. */
  private readonly externalWaits = new Map<string, ExternalWait>();
  /**
   * Keys of recorded `signal` / `invoke` steps that were waiting when the run
   * was leased and that workflow code has not reached yet: the server may
   * resolve them during this lease.
   */
  private readonly unreachedWaits = new Set<string>();
  /** Bumped whenever an external wait is added. */
  private externalGeneration = 0;
  /**
   * What the re-reads of the external waits registered at `generation` have
   * ruled out: a `seq` below `below` that is still unknown belongs to no such
   * wait (e.g. a recorded wait the code has not reached yet), so it is no
   * reason to re-read them again. `upTo`: the results queued before the last
   * re-read started (for results without a `seq`).
   */
  private refreshed = { below: 0, upTo: 0, generation: -1 };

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
    this.stepStopTimeoutMs = options.stepStopTimeoutMs ?? DEFAULT_STEP_STOP_TIMEOUT_MS;
    this.serverTimeMs = Date.parse(options.task.server_time);
    this.workerId = options.workerId;
    this.onLeaseEnd = options.onLeaseEnd;
    this.leaseExpiresAt = Date.parse(options.task.lease_expires_at);
    this.leaseMarginMs = leaseMarginMs(this.leaseExpiresAt - this.serverTimeMs);
    this.stallWarningMs = options.stallWarningMs ?? DEFAULT_STALL_WARNING_MS;
    for (const step of options.task.steps) {
      this.steps.set(step.key, step);
      this.noteSeq(step);
      if (step.status === 'waiting' && (step.kind === 'signal' || step.kind === 'invoke')) {
        this.unreachedWaits.add(step.key);
      }
    }
    this.recordedSteps = new WeakSet(options.task.steps);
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

  /** Resolves like {@link run} once the execution has finished (never rejects). */
  get finished(): Promise<ExecutionOutcome> {
    return this.done;
  }

  /**
   * `true` while the lease must be kept alive: the execution runs, or it was
   * stopped and hands the run back once its step functions have returned.
   */
  get holdsLease(): boolean {
    return this.state !== 'done' || this.releasing;
  }

  /**
   * Records that the server extended the lease until `expiresAt` (its
   * clock, epoch ms; from a `heartbeat` answer). Before a step starts, a
   * lease whose last known expiry has passed (or nearly: see
   * {@link leaseMarginMs}) is confirmed with a `heartbeat` of its own, so
   * that an execution that was frozen, or whose event loop was blocked,
   * past its lease does not start a step that another worker may be
   * executing by now.
   */
  leaseExtended(expiresAt: number): void {
    if (expiresAt > this.leaseExpiresAt || Number.isNaN(this.leaseExpiresAt)) {
      this.leaseExpiresAt = expiresAt;
    }
  }

  /**
   * Starts the workflow function. Resolves once the run has been completed,
   * failed or suspended, or the execution was aborted and its step functions
   * have returned (see {@link abort}). Never rejects.
   */
  run(): Promise<ExecutionOutcome> {
    if (this.state === 'done') {
      // Aborted before it started.
      return this.done;
    }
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
    // The workflow may already await something that is not a ctx operation.
    this.updateStallTimer();
    return this.done;
  }

  /**
   * Discards the execution: aborts workflow and step signals and in-flight API
   * calls. Makes no further API calls. Idempotent.
   *
   * A step function still running gets an aborted `signal`, but may take a
   * while to stop (a shell command gets its kill grace period). The
   * execution finishes (the promise of {@link run} resolves, which frees
   * its slot in the worker) only once they have returned, or after
   * `stepStopTimeoutMs`: so that a step is not started again, by this
   * worker, while the attempt it replaces is still running.
   */
  abort(reason: unknown): void {
    this.stop(reason);
  }

  /**
   * The keys of the step functions still running (their result may no
   * longer be awaited: after the execution was stopped, it finishes once they
   * have returned or after `stepStopTimeoutMs`).
   */
  runningStepFunctions(): string[] {
    return [...this.stepFunctions.values()];
  }

  /**
   * Aborts the execution because the worker shuts down and hands the run back
   * to the server (`releaseRun`) so another worker can resume it right away:
   * once its step functions have returned (see {@link abort}), keeping the
   * lease until then, so that no other worker starts a step while the
   * attempt it replaces is still running. Resolves once the execution has
   * finished (also one that was stopped otherwise before).
   */
  async shutdown(): Promise<void> {
    this.stop(new WorkerShutdownError(), () => this.release(0));
    await this.done;
  }

  /**
   * The worker shuts down: from now on, steps that would start (a new step,
   * or the due retry of one) are not started; their branches wait. Steps
   * already running finish and are recorded. Once nothing else is going on,
   * a run with such a waiting branch is handed back to the server (so that
   * the next worker starts the step) instead of being suspended.
   */
  drain(): void {
    this.draining = true;
    // A branch may already be waiting for a step that was not started.
    this.scheduleIdleCheck();
  }

  /**
   * Stops the execution (see {@link abort}); once its step functions have
   * returned, runs `release` (the lease is kept alive meanwhile) and
   * resolves {@link done}.
   */
  private stop(reason: unknown, release?: () => Promise<void>): void {
    if (this.state === 'done') {
      return;
    }
    this.log.debug('execution aborted', { reason: reason instanceof Error ? reason.message : String(reason) });
    this.state = 'done';
    this.releasing = release !== undefined;
    this.ctxController.abort(reason);
    this.lifeController.abort(reason);
    this.deliveries.clear();
    this.externalWaits.clear();
    this.flushActivityWaiters();
    this.updateStallTimer();
    if (!this.releasing) {
      this.leaseEnded();
    }
    void (async () => {
      try {
        await this.stepFunctionsReturned();
        await release?.();
      } finally {
        this.releasing = false;
        this.leaseEnded();
        this.resolveDone('aborted');
      }
    })();
  }

  /** Calls `onLeaseEnd` (once) now that {@link holdsLease} is false. */
  private leaseEnded(): void {
    const onLeaseEnd = this.onLeaseEnd;
    this.onLeaseEnd = undefined;
    onLeaseEnd?.();
  }

  /**
   * Resolves once no step function of this execution is running, or after
   * `stepStopTimeoutMs` (logging the steps still running).
   */
  private stepFunctionsReturned(): Promise<void> {
    if (this.stepFunctions.size === 0) {
      return Promise.resolve();
    }
    this.log.debug('waiting for running steps to stop', { steps: [...this.stepFunctions.values()] });
    return new Promise((resolve) => {
      const done = (): void => {
        clearTimeout(timer);
        resolve();
      };
      const timer = setTimeout(() => {
        this.stepFunctionWaiters = this.stepFunctionWaiters.filter((w) => w !== done);
        this.log.warn('steps still running after the run was stopped; not waiting for them any longer', {
          steps: [...this.stepFunctions.values()],
          waited_ms: this.stepStopTimeoutMs,
        });
        resolve();
      }, this.stepStopTimeoutMs);
      this.stepFunctionWaiters.push(done);
    });
  }

  // ---------------------------------------------------------------------------
  // Workflow context
  // ---------------------------------------------------------------------------

  private createContext(): WorkflowContext<unknown> {
    const exec = this;
    // A run started without an input stores `null` (as does an explicit
    // `null` input): workflow code gets `undefined`, which is what the types
    // of an optional input (`input?: T`) promise.
    const input: unknown = this.task.run.input ?? undefined;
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
    } as unknown as WorkflowContext<unknown>;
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
      if (options.retry !== undefined) {
        this.warnAboutRetryStorm(key, policy);
      }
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
      if (this.draining) {
        // Not started: the run is handed back once nothing else is going on.
        this.heldSteps++;
        return BLOCKED;
      }
      if (this.leaseNeedsConfirmation()) {
        await this.confirmLease();
        if (this.state === 'done') {
          throw new Stopped();
        }
        if (this.draining) {
          this.heldSteps++;
          return BLOCKED;
        }
      }
      return this.executeStep(stepKey, attempt, policy, timeoutMs, fn);
    });
  }

  /** `true` if the lease may have expired by now (see {@link leaseExtended}). */
  private leaseNeedsConfirmation(): boolean {
    return this.workerId !== undefined && Date.now() >= this.leaseExpiresAt - this.leaseMarginMs;
  }

  /**
   * Confirms (and extends) the lease with a `heartbeat` for this run; steps
   * starting meanwhile share it. If the server no longer accepts the lease,
   * aborts the execution and throws {@link Stopped}.
   */
  private confirmLease(): Promise<void> {
    this.leaseCheck ??= this.heartbeatLease().finally(() => {
      this.leaseCheck = undefined;
    });
    return this.leaseCheck;
  }

  private async heartbeatLease(): Promise<void> {
    const workerId = this.workerId as string;
    const signal = this.lifeController.signal;
    let lease: LeaseStatus | undefined;
    try {
      const response = await retryTransient(
        () =>
          this.transport.call(
            (s) =>
              this.transport.api.heartbeat({
                body: { worker_id: workerId, leases: [{ run_id: this.runId, lease_id: this.leaseId }] },
                signal: s,
              }),
            { signal },
          ),
        { signal, logger: this.log, what: 'confirming the lease' },
      );
      lease = response.leases.find((l) => l.run_id === this.runId);
    } catch (err) {
      if (signal.aborted) {
        throw new Stopped();
      }
      throw err;
    }
    if (lease?.ok !== true) {
      this.log.info('lease lost before a step could start; stopping execution', {
        run_status: lease?.run_status ?? null,
      });
      this.abort(new LeaseLostError(this.runId, `the run is ${lease?.run_status ?? 'gone'}`, lease?.run_status));
      throw new Stopped();
    }
    this.log.debug('lease confirmed before starting a step', { lease_expires_at: lease.lease_expires_at });
    if (lease.lease_expires_at !== null) {
      this.leaseExtended(Date.parse(lease.lease_expires_at));
    }
  }

  /** Logs (once per workflow and step key) a step retry policy that {@link retryStormProblem} objects to. */
  private warnAboutRetryStorm(key: string, policy: ResolvedRetryPolicy): void {
    const problem = retryStormProblem(policy);
    if (problem === undefined) {
      return;
    }
    let keys = retryStormWarnings.get(this.workflow);
    if (keys === undefined) {
      keys = new Set();
      retryStormWarnings.set(this.workflow, keys);
    }
    // (Bounded: step keys may be made up at run time, e.g. one per item.)
    if (!keys.has(key) && keys.size < MAX_RETRY_STORM_WARNINGS) {
      keys.add(key);
      this.log.warn(`ctx.step("${key}"): ${problem}`, { step: key });
    }
  }

  private sleep(key: string, target: { duration: Duration } | { until: Date | string | number }): Promise<void> {
    const stepKey = this.nextKey(key);
    return this.op<void>(async () => {
      const body =
        'duration' in target ? { duration_ms: toMillis(target.duration) } : { until: toIsoTimestamp(target.until) };
      const recorded = this.lookup(stepKey);
      if (recorded) {
        return this.resolveStep<void>(recorded, 'sleep');
      }
      const step = await this.leaseCall('sleepStep', stepKey, (signal) =>
        this.transport.api.sleepStep({
          path: { run_id: this.runId },
          body: { lease_id: this.leaseId, key: stepKey, ...body },
          signal,
        }),
      );
      return this.resolveStep<void>(step, 'sleep');
    });
  }

  private waitForSignal<T>(name: string, options: WaitForSignalOptions): Promise<T> {
    const stepKey = this.nextKey(options.key ?? `signal:${name}`);
    return this.op<T>(async () => {
      validateName('signal name', name);
      const timeoutMs = options.timeout === undefined ? undefined : toMillis(options.timeout);
      const call = (): Promise<Step> =>
        this.leaseCall('waitSignalStep', stepKey, (signal) =>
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
      const recorded = this.lookup(stepKey);
      const step = recorded ?? (await call());
      return this.resolveStep<T>(step, 'signal', { timeoutMs });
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
      // Idempotent: for an existing step the server returns it as stored.
      const call = (): Promise<Step> =>
        this.leaseCall('invokeStep', stepKey, (signal) =>
          this.transport.api.invokeStep({ path: { run_id: this.runId }, body, signal }),
        );
      const recorded = this.lookup(stepKey);
      const step = recorded ?? (await call());
      return this.resolveStep<T>(step, 'invoke', {});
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
    this.unreachedWaits.delete(stepKey);
    // A step read during this lease (see `refreshExternalWaits`) is new, not replayed.
    if (recorded && isResolved(recorded) && this.recordedSteps.has(recorded)) {
      this.replayedResolved++;
    } else {
      this.newWorkStarted = true;
    }
    return recorded;
  }

  private isDue(wakeAt: string | null): boolean {
    return wakeAt === null || Date.parse(wakeAt) <= this.serverTimeMs;
  }

  /** Where the result of `step` goes in the order results are handed to workflow code. */
  private orderOf(step: Step): Order {
    // A resolved step always has a `seq`; should one be missing (a server
    // predating it), the result goes last and is treated as having a gap
    // before it, i.e. it is held back and blocked waits are re-read.
    return { seq: step.seq ?? Number.POSITIVE_INFINITY, live: !this.recordedSteps.has(step) };
  }

  /** Records that the step with `step.seq` is known to this execution. */
  private noteSeq(step: Step): void {
    const seq = step.seq;
    if (seq === null || seq === undefined || seq <= this.seqPrefix) {
      return;
    }
    if (seq !== this.seqPrefix + 1) {
      this.seqsAhead.add(seq);
      return;
    }
    this.seqPrefix = seq;
    while (this.seqsAhead.delete(this.seqPrefix + 1)) {
      this.seqPrefix++;
    }
  }

  /**
   * `true` if a step resolved before the one at `order` may be unknown to
   * this execution (see "Result order" on {@link Execution}).
   */
  private hasGapBefore(order: Order): boolean {
    return this.seqPrefix < order.seq - 1;
  }

  /**
   * Maps a recorded step onto what the workflow observes.
   *
   * @param wait For `signal` / `invoke` steps, which the server may resolve
   *   while they are blocked (see {@link External}); with the signal timeout.
   */
  private resolveStep<T>(
    step: Step,
    expected: StepKind,
    wait?: { readonly timeoutMs?: number | undefined },
  ): Resolution<T> {
    this.steps.set(step.key, step);
    this.noteSeq(step);
    if (step.kind !== expected) {
      return this.kindMismatch(step.key, step.kind, expected);
    }
    switch (step.status) {
      case 'completed':
        return {
          type: 'value',
          value: (expected === 'sleep' ? undefined : (step.output ?? null)) as T,
          order: this.orderOf(step),
        };
      case 'timed_out':
        return {
          type: 'error',
          error: new SignalTimeoutError(step.signal ?? step.key, step.key, wait?.timeoutMs),
          order: this.orderOf(step),
        };
      case 'failed': {
        const info = step.error ?? { name: 'Error', message: 'step failed' };
        return {
          type: 'error',
          error:
            expected === 'invoke'
              ? new ChildRunFailedError(step.key, info)
              : new StepFailedError(step.key, step.attempts, info),
          order: this.orderOf(step),
        };
      }
      default:
        // `retrying` / `waiting`: resolved in a later execution, except that a
        // signal or child run may resolve the step while this one runs.
        return step.status === 'waiting' && wait !== undefined && (expected === 'signal' || expected === 'invoke')
          ? {
              type: 'blocked',
              external: {
                key: step.key,
                map: (refreshed) => this.resolveStep<T>(refreshed, expected, wait),
              },
            }
          : BLOCKED;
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
    const outcome = await this.callStepFunction(stepKey, attempt, timeoutMs, fn);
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
      // The output was rejected: too large (for the body limit or the run's
      // history limit) or invalid. Retrying would produce the same output,
      // so fail the step for good.
      if (isRejectedBody(err)) {
        const error =
          err.status === 413
            ? new StepOutputTooLargeError(stepKey, err.problem?.detail ?? err.message, { cause: err })
            : err;
        return this.reportStepFailure<T>(stepKey, attempt, error, policy, true);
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
      runAttempt: this.task.run.attempt,
      signal: controller.signal,
      runId: this.runId,
      stepKey,
      idempotencyKey: `${this.runId}:${stepKey}`,
    };
    let cancelTimer: (() => void) | undefined;
    const id = ++this.stepFunctionIds;
    this.stepFunctions.set(id, stepKey);
    const returned = (): void => {
      this.stepFunctions.delete(id);
      if (this.stepFunctions.size === 0) {
        const waiters = this.stepFunctionWaiters;
        this.stepFunctionWaiters = [];
        for (const wake of waiters) {
          wake();
        }
      }
    };
    try {
      const work = (async () => fn(stepContext))();
      // Tracked until the function really returns, also past a timeout.
      work.then(returned, returned);
      if (timeoutMs === undefined) {
        return { ok: true, value: await work };
      }
      // The step function may keep running after a timeout if it ignores its
      // signal; make sure its eventual rejection is not reported as unhandled.
      work.catch(() => {});
      const timeout = new Promise<never>((_, reject) => {
        cancelTimer = setLongTimeout(() => {
          const error = new StepTimeoutError(stepKey, timeoutMs);
          controller.abort(error);
          reject(error);
        }, timeoutMs);
      });
      return { ok: true, value: await Promise.race([work, timeout]) };
    } catch (error) {
      return { ok: false, error };
    } finally {
      cancelTimer?.();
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
    const send = (details: ErrorInfo): Promise<Step> =>
      this.leaseCall('failStep', stepKey, (signal) =>
        this.transport.api.failStep({
          path: { run_id: this.runId },
          body: {
            lease_id: this.leaseId,
            key: stepKey,
            attempt,
            error: details,
            ...(retryDelay === undefined ? {} : { retry_delay_ms: retryDelay }),
          },
          signal,
        }),
      );
    let step: Step;
    try {
      step = await send(info);
    } catch (err) {
      // The error details were rejected (e.g. larger than the server's body
      // limit): record the attempt with the bare error so the retry policy
      // still applies.
      if (!isRejectedBody(err)) {
        throw err;
      }
      this.log.warn('step error details rejected by the server; recording a shortened error', {
        step: stepKey,
        error: err,
      });
      step = await send(minimalErrorInfo(info));
    }
    // `retrying` blocks until the next execution; a duplicate report may also
    // return a step that was completed / failed by another attempt.
    return this.resolveStep<T>(step, 'run');
  }

  // ---------------------------------------------------------------------------
  // Operation plumbing
  // ---------------------------------------------------------------------------

  /**
   * Runs a context operation and settles the promise handed to workflow code:
   * step results resolve / reject in {@link Order} (see "Result order" on
   * {@link Execution}), other errors (e.g. invalid arguments) reject at once;
   * blocked branches (and stopped executions) never settle, unless the server
   * resolves a blocked signal / child wait meanwhile.
   *
   * The whole operation counts as activity, so the run is not completed,
   * failed or suspended while, e.g., a finished step's result is still being
   * recorded.
   */
  private op<T>(body: () => Promise<Resolution<T>>): Promise<T> {
    if (this.state !== 'running') {
      return never();
    }
    const promise = new Promise<T>((resolve, reject) => {
      const settle = (res: Resolution<T>): void => {
        if (this.state === 'done') {
          return;
        }
        if (res.type === 'blocked') {
          this.blockBranch(res.external, settle);
          return;
        }
        const deliver = (): void => {
          if (this.state === 'done') {
            return;
          }
          if (res.type === 'value') {
            resolve(res.value);
          } else {
            reject(res.error);
          }
        };
        this.enqueueDelivery(res.order, deliver);
      };
      this.track(body).then(settle, (err: unknown) => {
        if (err instanceof Stopped || this.state === 'done') {
          return;
        }
        reject(err);
      });
    });
    // Workflow code often starts several operations and awaits them one after
    // the other (`const a = ctx.step(…); const b = ctx.step(…); await a; await b;`).
    // If `b` fails first, Node.js would report its rejection as unhandled and
    // terminate the worker. Mark the promise as handled; code that awaits it
    // still sees the rejection.
    promise.catch(() => {});
    return promise;
  }

  /** Counts `fn` as activity (the execution is not idle while it runs). */
  private async track<T>(fn: () => Promise<T>): Promise<T> {
    this.activity++;
    this.progress++;
    this.updateStallTimer();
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
    const id = ++this.callsStarted;
    this.callsInFlight.add(id);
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
    } finally {
      this.callsInFlight.delete(id);
      // A result held back for this call may be deliverable now.
      this.scheduleDelivery();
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
  // Result order
  // ---------------------------------------------------------------------------

  /** Queues a result for workflow code; see "Result order" on {@link Execution}. */
  private enqueueDelivery(order: Order, deliver: () => void): void {
    this.deliveries.push({ order, n: ++this.enqueued, callsBefore: this.callsStarted, deliver });
    this.progress++;
    this.scheduleDelivery();
  }

  private scheduleDelivery(): void {
    const next = this.deliveries.peek();
    if (this.deliveryScheduled || next === undefined || this.state === 'done' || this.isHeldBack(next)) {
      return;
    }
    this.deliveryScheduled = true;
    // A macrotask later, workflow code has fully reacted to the previous
    // result, i.e. issued every call that follows from it.
    setImmediate(() => void this.deliverNext());
  }

  /** Hands the earliest queued result to workflow code. */
  private async deliverNext(): Promise<void> {
    try {
      for (;;) {
        const next = this.deliveries.peek();
        if (next === undefined || this.state === 'done') {
          return;
        }
        if (this.isHeldBack(next)) {
          // Rescheduled when the call finishes (see leaseCall).
          return;
        }
        if (
          next.order.live &&
          (this.externalWaits.size > 0 || this.unreachedWaits.size > 0) &&
          this.state === 'running' &&
          this.hasGapBefore(next.order) &&
          this.needsRefresh(next)
        ) {
          // A signal or child run may have resolved a blocked step before this
          // result was produced; then it must be observed first.
          const generation = this.externalGeneration;
          const from = this.refreshed.generation === generation ? this.refreshed.below : 0;
          const seq = next.order.seq;
          this.refreshed = {
            below: Number.isFinite(seq) ? Math.max(from, seq) : from,
            upTo: this.enqueued,
            generation,
          };
          await this.refreshExternalWaits();
          continue;
        }
        this.deliveries.pop();
        this.progress++;
        next.deliver();
        return;
      }
    } finally {
      this.deliveryScheduled = false;
      this.scheduleDelivery();
      this.scheduleIdleCheck();
    }
  }

  /**
   * `true` if the blocked waits must be re-read before `next` (a live result
   * with a gap before it) is released: the waits changed since the last
   * re-read, or a step resolved before it is unknown that the last re-read
   * has not ruled out.
   */
  private needsRefresh(next: Delivery): boolean {
    if (this.refreshed.generation !== this.externalGeneration) {
      return true;
    }
    if (!Number.isFinite(next.order.seq)) {
      return next.n > this.refreshed.upTo;
    }
    return this.hasUnknownSeq(this.refreshed.below, next.order.seq);
  }

  /** `true` if a `seq` in `[from, to)` is unknown to this execution. */
  private hasUnknownSeq(from: number, to: number): boolean {
    const lo = Math.max(from, this.seqPrefix + 1);
    if (lo >= to) {
      return false;
    }
    if (!Number.isFinite(to)) {
      return true;
    }
    let known = 0;
    for (const seq of this.seqsAhead) {
      if (seq >= lo && seq < to) {
        known++;
      }
    }
    return known < to - lo;
  }

  /** `true` if `delivery` is a live result that must wait for an earlier API call to finish. */
  private isHeldBack(delivery: Delivery): boolean {
    if (!delivery.order.live || !this.hasGapBefore(delivery.order)) {
      return false;
    }
    for (const id of this.callsInFlight) {
      if (id <= delivery.callsBefore) {
        return true;
      }
    }
    return false;
  }

  /**
   * Reads the steps the server resolved after the known prefix of `seq`s
   * (one read-only `listRunSteps` with `after_seq`) and hands blocked
   * `signal` / `invoke` waits among them their results. Recorded waits that
   * workflow code has not reached yet keep their result for when it does,
   * which makes their `seq` known. Steps resolved by calls of this
   * execution whose responses have not arrived are left alone: only their
   * responses release their results.
   */
  private async refreshExternalWaits(): Promise<void> {
    const afterSeq = this.seqPrefix;
    const signal = this.lifeController.signal;
    let steps: Step[];
    try {
      const list = await this.track(() =>
        retryTransient(
          () =>
            this.transport.call(
              (s) =>
                this.transport.api.listRunSteps({
                  path: { run_id: this.runId },
                  query: { after_seq: afterSeq },
                  signal: s,
                }),
              { signal },
            ),
          { signal, logger: this.log, what: 'listRunSteps' },
        ),
      );
      steps = list.items;
    } catch (err) {
      if (signal.aborted) {
        return;
      }
      if (err instanceof ApiError && err.status === 404) {
        this.abort(new LeaseLostError(this.runId, err.problem?.detail));
        return;
      }
      this.log.warn('reading the steps resolved during this lease failed', { error: err });
      return;
    }
    for (const step of steps) {
      if (this.state === 'done') {
        return;
      }
      // Servers without `after_seq` return every step.
      if (step.seq === null || step.seq === undefined || step.seq <= afterSeq || !isResolved(step)) {
        continue;
      }
      const wait = this.externalWaits.get(step.key);
      if (wait !== undefined) {
        this.externalWaits.delete(step.key);
        this.blocked--;
        this.progress++;
        wait(step);
      } else if (this.unreachedWaits.delete(step.key)) {
        this.steps.set(step.key, step);
        this.noteSeq(step);
      }
    }
  }

  // ---------------------------------------------------------------------------
  // Suspension and completion
  // ---------------------------------------------------------------------------

  /**
   * Marks a branch as blocked. If the server can resolve it during this lease
   * (`external`), its result is later passed to `settle`.
   */
  private blockBranch<T>(external: External<T> | undefined, settle: (res: Resolution<T>) => void): void {
    this.blocked++;
    this.progress++;
    if (external !== undefined) {
      this.externalWaits.set(external.key, (step) => {
        let res: Resolution<T>;
        try {
          res = external.map(step);
        } catch (err) {
          if (err instanceof Stopped) {
            return;
          }
          throw err;
        }
        settle(res);
      });
      this.externalGeneration++;
    }
    this.scheduleIdleCheck();
  }

  private isIdle(): boolean {
    return this.state === 'running' && this.activity === 0 && this.deliveries.size === 0 && this.blocked > 0;
  }

  private scheduleIdleCheck(): void {
    // Called on every change of `activity`, `blocked` and the deliveries.
    this.updateStallTimer();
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
    if (this.heldSteps > 0) {
      // A step was not started because the worker shuts down: hand the run
      // back rather than suspending it, so the next worker starts the step.
      this.log.info('stopped at a step boundary for shutdown; handing the run back');
      this.stop(new WorkerShutdownError(), () => this.release(0));
      return;
    }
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
    // Operations still in flight (e.g. a step whose promise was not awaited)
    // are recorded before the outcome is reported (DESIGN.md §3).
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
        if (!isRejectedBody(err)) {
          throw err;
        }
        await send(minimalErrorInfo(info));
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
    this.stop(new Error(`execution abandoned: ${reason}`), () => this.release(ABANDON_RELEASE_DELAY_MS));
    await this.done;
  }

  /** Best-effort `releaseRun` after the execution was stopped. */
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
    this.deliveries.clear();
    this.externalWaits.clear();
    this.flushActivityWaiters();
    this.updateStallTimer();
    this.leaseEnded();
    this.resolveDone(outcome);
  }

  // ---------------------------------------------------------------------------
  // Diagnostics
  // ---------------------------------------------------------------------------

  /**
   * `true` while workflow code awaits something that is not a context
   * operation: nothing is in flight, no branch is blocked, no result is
   * waiting to be handed over, and the workflow has not returned. Such a run
   * is neither suspended nor finished; it keeps its lease and its slot.
   */
  private isStalled(): boolean {
    return this.state === 'running' && this.activity === 0 && this.blocked === 0 && this.deliveries.size === 0;
  }

  /**
   * (Re-)arms or clears the timer that warns (once) about workflow code that
   * has been awaiting something other than a context operation for
   * `stallWarningMs`; any progress in between starts the wait over.
   */
  private updateStallTimer(): void {
    const stalled = !this.stallWarned && this.isStalled();
    if (stalled && this.stallTimer !== undefined && this.stallProgress === this.progress) {
      return;
    }
    clearTimeout(this.stallTimer);
    this.stallTimer = undefined;
    if (!stalled) {
      return;
    }
    this.stallProgress = this.progress;
    this.stallTimer = setTimeout(() => {
      this.stallTimer = undefined;
      if (!this.isStalled() || this.stallProgress !== this.progress) {
        this.updateStallTimer();
        return;
      }
      this.stallWarned = true;
      this.log.warn(
        'workflow code has been awaiting something other than a ctx operation for a while: the run keeps its lease and its worker slot but makes no progress, and it is not suspended; do I/O inside ctx.step, wait with ctx.sleep / ctx.waitForSignal, and give the workflow a timeout',
        { waited_ms: this.stallWarningMs },
      );
    }, this.stallWarningMs);
    this.stallTimer.unref?.();
  }
}

/** A binary min-heap of {@link Delivery} by {@link Order} (then enqueue order). Exported for tests. */
export class DeliveryQueue {
  private readonly heap: Delivery[] = [];

  get size(): number {
    return this.heap.length;
  }

  peek(): Delivery | undefined {
    return this.heap[0];
  }

  push(item: Delivery): void {
    const heap = this.heap;
    heap.push(item);
    let i = heap.length - 1;
    while (i > 0) {
      const parent = (i - 1) >> 1;
      if (!before(item, heap[parent] as Delivery)) {
        break;
      }
      heap[i] = heap[parent] as Delivery;
      i = parent;
    }
    heap[i] = item;
  }

  pop(): Delivery | undefined {
    const heap = this.heap;
    const top = heap[0];
    const last = heap.pop();
    if (top === undefined || last === undefined || heap.length === 0) {
      return top;
    }
    let i = 0;
    for (;;) {
      const left = 2 * i + 1;
      const right = left + 1;
      let smallest = last;
      let index = i;
      if (left < heap.length && before(heap[left] as Delivery, smallest)) {
        smallest = heap[left] as Delivery;
        index = left;
      }
      if (right < heap.length && before(heap[right] as Delivery, smallest)) {
        smallest = heap[right] as Delivery;
        index = right;
      }
      if (index === i) {
        break;
      }
      heap[i] = smallest;
      i = index;
    }
    heap[i] = last;
    return top;
  }

  clear(): void {
    this.heap.length = 0;
  }
}

function before(a: Delivery, b: Delivery): boolean {
  return a.order.seq < b.order.seq || (a.order.seq === b.order.seq && a.n < b.n);
}

/** `true` for steps whose outcome is final (replayed without any work). */
function isResolved(step: Step): boolean {
  return step.status === 'completed' || step.status === 'failed' || step.status === 'timed_out';
}

/** `true` if the server rejected a request body as invalid or too large. */
function isRejectedBody(err: unknown): err is ApiError {
  return err instanceof ApiError && (err.status === 400 || err.status === 413);
}

/** The bare error (name and shortened message), for when the full details are rejected. */
function minimalErrorInfo(info: ErrorInfo): ErrorInfo {
  return { name: info.name.slice(0, MINIMAL_MESSAGE_CHARS), message: info.message.slice(0, MINIMAL_MESSAGE_CHARS) };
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
