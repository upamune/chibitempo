import { randomBytes } from 'node:crypto';
import { hostname } from 'node:os';
import { type Client, scheduleRequest } from './client.js';
import { toMillis } from './duration.js';
import { isApiError, LeaseLostError } from './errors.js';
import type { LeaseStatus, PollRequest, PollResponse, PollWorkflow, RunStatus, Task } from './gen/types.gen.js';
import { linkSignals, sleep } from './internal/async.js';
import { DEFAULT_STEP_STOP_TIMEOUT_MS, Execution, leaseMarginMs, stepStopTimeoutOf } from './internal/execution.js';
import { BLOCK_SETTLE_MS, type BlockActivity, EventLoopDelayMonitor, HeartbeatThread } from './internal/heartbeat.js';
import {
  isInsufficientStorage,
  isTransient,
  retryTransient,
  type Transport,
  transientRetryDelayMs,
} from './internal/transport.js';
import { consoleLoggerSettings, createConsoleLogger, type LogFields, type Logger, withFields } from './logger.js';
import { backoffMs, TRANSIENT_BACKOFF } from './retry.js';
import { type AnyWorkflow, validateName } from './workflow.js';

/** Options of {@link Worker}. */
export interface WorkerOptions {
  /** Client used to talk to the server. */
  client: Client;
  /** Workflows this worker executes. */
  workflows: ReadonlyArray<AnyWorkflow>;
  /**
   * Queue to poll. Defaults to the queue declared by the workflows (they must
   * all agree), then `default`. Run one worker per queue.
   *
   * Prefer declaring the queue with `defineWorkflow({ queue })`: `client.start`
   * and `ctx.invoke` start runs of a workflow that declares none on
   * `default` unless they pass a `queue` themselves, so a worker polling
   * another queue would not see them (it logs a warning on start).
   */
  queue?: string;
  /** Maximum number of runs executing at once. Default `10`. */
  concurrency?: number;
  /**
   * Lease duration requested from the server (1000-3600000). Default `30000`.
   * Always sent, so the server's `--lease-timeout` (the lease of workers that
   * request none) does not apply to this worker; set this instead.
   */
  leaseMs?: number;
  /** Long-poll duration when no work is available (100-60000). Default `30000`. */
  pollWaitMs?: number;
  /**
   * On shutdown, how long to wait for executing runs before stopping them
   * and handing them back to the server. Default `30000`. Meanwhile, runs do
   * not start new steps: a run whose next step would start is handed back
   * at that step boundary (steps already running finish and are recorded).
   */
  shutdownGraceMs?: number;
  /**
   * When a run's execution is stopped (cancelled, lease lost, shutdown),
   * how long to wait at most for its step functions still running (their
   * `signal` is aborted) to return. Until then the run keeps its slot (and
   * its workflow's `concurrency` slot), and on shutdown it is handed back to
   * the server only afterwards, with its lease kept alive: so that the same
   * step is not started again while the attempt it replaces is still
   * running. Default `15000`; shell workflows (`@upamune/pulse/shell`) raise it
   * for their runs to their kill grace period plus a few seconds. Set it
   * above the time your step functions need to stop.
   */
  stepStopTimeoutMs?: number;
  /**
   * Worker identifier reported to the server. Default
   * `<hostname>:<pid>:<random>`. Must be unique per `Worker` instance, also
   * between two Workers of one process (e.g. one per queue): on shutdown the
   * worker deregisters, which releases every run still leased to this id,
   * including runs another Worker with the same id is executing. `run()`
   * rejects if another running Worker of this process uses the same id
   * against the same server.
   */
  workerId?: string;
  /** Logger for worker messages and `ctx.log`. Default: console. */
  logger?: Logger;
  /**
   * Shut down gracefully on SIGINT / SIGTERM / SIGHUP (closing the terminal
   * or tmux session sends SIGHUP; a second signal skips the grace period).
   * If step functions that ignore their `signal` are still running once the
   * worker has stopped (after `stepStopTimeoutMs`), it logs an error and
   * exits the process 1 s after `run()` resolved, since they would keep
   * running next to the next attempt of their steps. Default `true`.
   */
  handleSignals?: boolean;
  /**
   * Extend the leases from a separate thread (`node:worker_threads`) with a
   * connection of its own, so that a step blocking the event loop
   * (synchronous CPU work, a huge `JSON.parse`) does not cost the leases of
   * every run of this worker (which other workers would then execute a
   * second time). Default `true`. The thread costs about 15 MB of memory.
   * Not possible when the client was given its own `fetch`, or outside
   * Node.js: then, as with `false`, the leases are extended from the event
   * loop, and a step must not block it for more than about two thirds of
   * `leaseMs`.
   */
  heartbeatThread?: boolean;
  /**
   * With the heartbeat thread: once the event loop has not run for this
   * long, the thread stops extending the leases, so that the runs of a stuck
   * process go to other workers after all (it logs why). Until then a run
   * blocking the event loop keeps its lease. Default `300000` (5 minutes).
   */
  maxEventLoopBlockMs?: number;
  /**
   * After upserting the declared schedules on start, delete every other
   * schedule on the server that starts one of this worker's workflows on its
   * queue, so that schedules removed from the code (or renamed) stop firing.
   * Only enable this if all schedules of these workflows are declared in code:
   * schedules created with `client.schedules.upsert()` for them are deleted
   * too. Default `false` (schedules are never deleted automatically).
   */
  pruneSchedules?: boolean;
}

const DEFAULT_CONCURRENCY = 10;
const DEFAULT_LEASE_MS = 30_000;
const DEFAULT_POLL_WAIT_MS = 30_000;
const DEFAULT_SHUTDOWN_GRACE_MS = 30_000;
const DEFAULT_MAX_EVENT_LOOP_BLOCK_MS = 300_000;
/** Warnings about a blocked event loop are logged at most this often (debug in between). */
const EVENT_LOOP_WARNING_INTERVAL_MS = 60_000;
/** Timeout of the heartbeat that confirms the leases of tasks that arrived late. */
const CONFIRM_TIMEOUT_MS = 5_000;
/**
 * After a shutdown that a signal asked for, with step functions that ignored
 * their abort signal still running, the process exits this long after
 * `run()` resolved.
 */
const ABANDONED_STEPS_EXIT_DELAY_MS = 1_000;
/** Signals that shut the worker down gracefully (with `handleSignals`). */
const SHUTDOWN_SIGNALS: ReadonlyArray<NodeJS.Signals> = ['SIGINT', 'SIGTERM', 'SIGHUP'];
/** The server hands out at most this many tasks per poll. */
const MAX_TASKS_PER_POLL = 100;
/** Extra time granted to a poll request on top of its long-poll duration. */
const POLL_TIMEOUT_MARGIN_MS = 15_000;
/** Heartbeat requests get at least this long (or one heartbeat interval, if shorter). */
const MIN_HEARTBEAT_TIMEOUT_MS = 1_000;
/** Shutdown waits at most this long for the server to acknowledge the deregistration. */
const DEREGISTER_TIMEOUT_MS = 2_000;

/**
 * `<server URL> <worker id>` of every Worker of this process between `run()`
 * and the end of its shutdown.
 */
const workerIdsInUse = new Set<string>();

/** A poll request in flight and the worker capacity it reserves. */
interface InflightPoll {
  /** Aborted only when the worker shuts down. */
  readonly controller: AbortController;
  /** Worker slots reserved: the most tasks the poll can return. */
  readonly maxTasks: number;
  /**
   * The workflows asked for. For workflows with a concurrency limit, the
   * value is the number of their slots reserved by this poll.
   */
  readonly workflows: ReadonlyMap<string, number | undefined>;
}

/**
 * Polls the server for runs of its workflows and executes them.
 *
 * @example
 * const worker = new Worker({ client, workflows: [sendReport] });
 * await worker.run(); // until SIGINT / SIGTERM / SIGHUP or worker.shutdown()
 */
export class Worker {
  /** Identifier reported to the server. */
  readonly workerId: string;
  /** Queue this worker polls. */
  readonly queue: string;

  private readonly transport: Transport;
  private readonly client: Client;
  private readonly workflows: ReadonlyMap<string, AnyWorkflow>;
  private readonly concurrency: number;
  private readonly leaseMs: number;
  private readonly pollWaitMs: number;
  private readonly shutdownGraceMs: number;
  private readonly stepStopTimeoutMs: number;
  private readonly logger: Logger;
  private readonly handleSignals: boolean;
  private readonly pruneSchedules: boolean;
  private readonly useHeartbeatThread: boolean;
  private readonly maxEventLoopBlockMs: number;

  private readonly executions = new Map<string, Execution>();
  /** The heartbeat thread, while it extends the leases. */
  private heartbeatThread: HeartbeatThread | undefined;
  /** The heartbeat loop on the event loop, once started (no thread, or it failed). */
  private heartbeatLoopDone: Promise<void> | undefined;
  private eventLoopMonitor: EventLoopDelayMonitor | undefined;
  private lastEventLoopWarningAt = Number.NEGATIVE_INFINITY;
  /** Workflows with runs executing at some point since the event loop monitor's last check. */
  private workflowsSinceCheck = new Set<string>();
  /** Cleared when the server rejects `default_timeout_ms` in polls (it predates it). */
  private sendDefaultTimeouts = true;
  private state: 'idle' | 'running' | 'stopped' = 'idle';
  /** Aborted to stop polling (first phase of shutdown). */
  private readonly stopController = new AbortController();
  /** Aborted to skip the rest of the shutdown grace period. */
  private readonly forceController = new AbortController();
  /** Aborted to stop the heartbeat loop (after all runs are gone). */
  private readonly heartbeatController = new AbortController();
  /** Resolved (and cleared) whenever a run finishes or a poll ends. */
  private wakeups: Array<() => void> = [];
  /** Poll requests in flight. */
  private readonly polls = new Set<InflightPoll>();
  /** Consecutive polls that failed (no response or an error status). */
  private pollFailures = 0;
  /** Consecutive polls answered at once without tasks (a shutting-down server). */
  private earlyEmptyPolls = 0;
  /** No poll is started before this time (`Date.now()` ms); set by back-off. */
  private pollBackoffUntil = 0;
  private stopped: Promise<void> | undefined;
  private removeSignalHandlers: (() => void) | undefined;
  /** The signal that asked this worker to shut down (with `handleSignals`). */
  private stopSignal: NodeJS.Signals | undefined;
  /** Stopped executions that finished while step functions of theirs were still running. */
  private readonly abandoned = new Set<Execution>();
  /** Ids of the declared schedules upserted so far. */
  private readonly upsertedSchedules = new Set<string>();
  /** Upserting the schedules, while it goes on in the background (see {@link upsertSchedules}). */
  private schedulesLater: Promise<void> | undefined;
  /** Set when upserting the schedules in the background failed: the worker stops and `run()` rejects with it. */
  private scheduleFailure: { readonly error: unknown } | undefined;

  constructor(options: WorkerOptions) {
    this.client = options.client;
    this.transport = options.client.transport;
    this.logger = options.logger ?? createConsoleLogger();
    if (options.workflows.length === 0) {
      throw new RangeError('Worker: at least one workflow is required');
    }
    const workflows = new Map<string, AnyWorkflow>();
    for (const workflow of options.workflows) {
      if (workflows.has(workflow.name)) {
        throw new RangeError(`Worker: workflow "${workflow.name}" is registered twice`);
      }
      workflows.set(workflow.name, workflow);
    }
    this.workflows = workflows;
    this.queue = resolveQueue(options.queue, options.workflows);
    this.concurrency = positiveInteger(
      'concurrency',
      options.concurrency ?? DEFAULT_CONCURRENCY,
      1,
      Number.MAX_SAFE_INTEGER,
    );
    this.leaseMs = positiveInteger('leaseMs', options.leaseMs ?? DEFAULT_LEASE_MS, 1_000, 3_600_000);
    this.pollWaitMs = positiveInteger('pollWaitMs', options.pollWaitMs ?? DEFAULT_POLL_WAIT_MS, 100, 60_000);
    this.shutdownGraceMs = positiveInteger(
      'shutdownGraceMs',
      options.shutdownGraceMs ?? DEFAULT_SHUTDOWN_GRACE_MS,
      0,
      Number.MAX_SAFE_INTEGER,
    );
    this.stepStopTimeoutMs = positiveInteger(
      'stepStopTimeoutMs',
      options.stepStopTimeoutMs ?? DEFAULT_STEP_STOP_TIMEOUT_MS,
      0,
      2_147_483_647,
    );
    this.workerId = options.workerId ?? `${hostname()}:${process.pid}:${randomBytes(3).toString('hex')}`;
    validateName('workerId', this.workerId);
    this.handleSignals = options.handleSignals ?? true;
    this.pruneSchedules = options.pruneSchedules ?? false;
    this.useHeartbeatThread = options.heartbeatThread ?? true;
    this.maxEventLoopBlockMs = positiveInteger(
      'maxEventLoopBlockMs',
      options.maxEventLoopBlockMs ?? DEFAULT_MAX_EVENT_LOOP_BLOCK_MS,
      1_000,
      Number.MAX_SAFE_INTEGER,
    );
  }

  /** Number of runs currently executing. */
  get activeRuns(): number {
    return this.executions.size;
  }

  /**
   * Starts the worker: upserts the workflows' schedules (and, with
   * `pruneSchedules`, deletes undeclared ones), then polls and executes runs
   * until {@link shutdown} is called (or SIGINT / SIGTERM / SIGHUP is received).
   * Resolves once the worker has fully stopped. While the server's disk is
   * nearly full (it answers `507`), the schedules are registered in the
   * background and the worker polls meanwhile.
   *
   * @throws if a schedule definition is rejected by the server.
   */
  run(): Promise<void> {
    if (this.state !== 'idle') {
      return Promise.reject(new Error('Worker.run() can only be called once'));
    }
    const idKey = `${this.transport.baseUrl} ${this.workerId}`;
    if (workerIdsInUse.has(idKey)) {
      return Promise.reject(
        new RangeError(
          `Worker: workerId "${this.workerId}" is already used by another running Worker of this process; give every Worker its own id (its shutdown would release this worker's runs)`,
        ),
      );
    }
    workerIdsInUse.add(idKey);
    this.state = 'running';
    this.stopped = this.runLoops().finally(() => workerIdsInUse.delete(idKey));
    return this.stopped;
  }

  /**
   * Stops the worker gracefully: stops polling and starting new steps, waits
   * up to `shutdownGraceMs` for executing runs, then aborts the rest and
   * releases them to the server once their step functions have returned
   * (see `stepStopTimeoutMs`). Resolves once the worker has stopped. Safe to
   * call more than once.
   */
  shutdown(): Promise<void> {
    if (this.state === 'idle') {
      this.state = 'stopped';
      return Promise.resolve();
    }
    this.stopController.abort();
    return (this.stopped ?? Promise.resolve()).catch(() => {});
  }

  private async runLoops(): Promise<void> {
    this.installSignalHandlers();
    // From the start of the shutdown on, runs start no new steps.
    this.stopController.signal.addEventListener(
      'abort',
      () => {
        for (const execution of this.executions.values()) {
          execution.drain();
        }
      },
      { once: true },
    );
    this.logger.info('worker started', {
      worker_id: this.workerId,
      queue: this.queue,
      workflows: [...this.workflows.keys()],
      concurrency: this.concurrency,
    });
    this.warnAboutUndeclaredQueues();
    this.warnAboutUnlimitedWorkflows();
    this.startHeartbeats();
    this.startEventLoopMonitor();
    try {
      await this.upsertSchedules(false);
      await this.pollLoop();
    } finally {
      await this.drain();
      await this.schedulesLater;
      await this.stopHeartbeats();
      this.eventLoopMonitor?.stop();
      await this.deregister();
      this.removeSignalHandlers?.();
      this.state = 'stopped';
      this.logger.info('worker stopped', { worker_id: this.workerId });
      this.reportAbandonedSteps();
    }
    if (this.scheduleFailure !== undefined) {
      throw this.scheduleFailure.error;
    }
  }

  /**
   * Warns when two or more workflows share this worker and none of them
   * limits its concurrency. The server hands out the runs of the least busy
   * workflow first, so a backlog of one (a bulk start, a backfill) no longer
   * holds up the others; but long-running runs of one workflow can still
   * take every slot of this worker, and the others wait until a slot frees
   * up. A server that hands out runs oldest first (`--dispatch-order fifo`,
   * or one older than fair dispatch) also makes them wait until a backlog is
   * worked off.
   */
  private warnAboutUnlimitedWorkflows(): void {
    const workflows = [...this.workflows.values()];
    if (workflows.length < 2 || workflows.some((w) => w.concurrency !== undefined)) {
      return;
    }
    this.logger.warn(
      `none of the ${workflows.length} workflows of this worker limits its concurrency, so long-running runs of one of them can take all ${this.concurrency} slots of this worker, and the runs of the others wait until a slot frees up (with a server that hands out runs oldest first, --dispatch-order fifo or an older version, also until a backlog of one of them is worked off); set defineWorkflow({ concurrency }) on the workflows that can pile up or run long, or give them a queue and Worker of their own`,
      { workflows: workflows.map((w) => w.name), concurrency: this.concurrency },
    );
  }

  /**
   * Warns about workflows that declare no queue while this worker polls a
   * queue other than `default`: runs started without an explicit queue go to
   * `default`, where this worker never looks.
   */
  private warnAboutUndeclaredQueues(): void {
    if (this.queue === 'default') {
      return;
    }
    for (const workflow of this.workflows.values()) {
      if (workflow.queue === undefined) {
        this.logger.warn(
          `workflow "${workflow.name}" declares no queue, so client.start() and ctx.invoke() start its runs on "default" unless they pass a queue, but this worker polls "${this.queue}"; declare queue: "${this.queue}" in defineWorkflow()`,
          { workflow: workflow.name, queue: this.queue },
        );
      }
    }
  }

  /**
   * Upserts the declared schedules (then prunes undeclared ones, with
   * `pruneSchedules`), retrying transient failures.
   *
   * A server whose disk is nearly full refuses new schedules (`507`) until
   * space is freed, but still hands out and accepts work. Rather than
   * waiting for that before polling, the first pass (`background = false`)
   * leaves the rest to a second pass in the background and returns: the
   * worker executes runs meanwhile. Should the server reject a schedule in
   * the background, the worker shuts down and `run()` rejects, as it does
   * when that happens on start.
   */
  private async upsertSchedules(background: boolean): Promise<void> {
    const signal = this.stopController.signal;
    for (const workflow of this.workflows.values()) {
      for (const schedule of workflow.schedules) {
        if (signal.aborted) {
          return;
        }
        if (this.upsertedSchedules.has(schedule.id)) {
          continue;
        }
        const body = scheduleRequest({ ...schedule, workflow, queue: this.queue });
        try {
          await retryTransient(
            async () => {
              try {
                return await this.transport.call(
                  (s) => this.transport.api.upsertSchedule({ path: { schedule_id: schedule.id }, body, signal: s }),
                  { signal },
                );
              } catch (err) {
                throw !background && isInsufficientStorage(err) ? new DiskFull(err) : err;
              }
            },
            { signal, logger: this.logger, what: `upserting schedule "${schedule.id}"` },
          );
          this.upsertedSchedules.add(schedule.id);
          this.logger.info('schedule registered', {
            schedule_id: schedule.id,
            cron: schedule.cron,
            workflow: workflow.name,
          });
        } catch (err) {
          if (signal.aborted) {
            return;
          }
          if (err instanceof DiskFull) {
            this.logger.warn(
              "the server's disk is nearly full, so it takes no new schedules for now: executing runs meanwhile and registering the schedules once it takes them again",
              { schedule_id: schedule.id, error: err.cause },
            );
            this.schedulesLater = this.upsertSchedules(true).catch((error: unknown) => {
              this.scheduleFailure = { error };
              this.stopController.abort();
            });
            return;
          }
          this.logger.error('schedule rejected by the server', { schedule_id: schedule.id, error: err });
          throw err;
        }
      }
    }
    if (this.pruneSchedules && !signal.aborted) {
      await this.deleteUndeclaredSchedules(signal);
    }
  }

  /** Deletes schedules of this worker's workflows (on its queue) that no workflow declares. */
  private async deleteUndeclaredSchedules(signal: AbortSignal): Promise<void> {
    const declared = new Set<string>();
    for (const workflow of this.workflows.values()) {
      for (const schedule of workflow.schedules) {
        declared.add(schedule.id);
      }
    }
    const call = <T>(what: string, fn: (s: AbortSignal) => Promise<T>): Promise<T> =>
      retryTransient(() => fn(signal), { signal, logger: this.logger, what });
    try {
      const list = await call('listing schedules', (s) =>
        this.transport.call((sig) => this.transport.api.listSchedules({ signal: sig }), { signal: s }),
      );
      for (const schedule of list.items) {
        if (declared.has(schedule.id) || schedule.queue !== this.queue || !this.workflows.has(schedule.workflow)) {
          continue;
        }
        await call(`deleting schedule "${schedule.id}"`, (s) =>
          this.transport.call(
            (sig) => this.transport.api.deleteSchedule({ path: { schedule_id: schedule.id }, signal: sig }),
            { signal: s },
          ),
        ).catch((err: unknown) => {
          // Deleted concurrently (e.g. by another worker): nothing to do.
          if (!isApiError(err, 'not_found')) {
            throw err;
          }
        });
        this.logger.info('schedule deleted: no longer declared', {
          schedule_id: schedule.id,
          workflow: schedule.workflow,
        });
      }
    } catch (err) {
      if (signal.aborted) {
        return;
      }
      this.logger.error('pruning schedules failed', { error: err });
      throw err;
    }
  }

  // ---------------------------------------------------------------------------
  // Polling
  // ---------------------------------------------------------------------------

  /**
   * Starts long-polls for free capacity until the worker is stopped.
   *
   * A poll in flight is never aborted to change what it asks for: the server
   * may already have leased runs to it, and a response lost that way would
   * leave those runs stuck until their leases expire. Instead, when a
   * workflow becomes eligible that no poll in flight asks for (a per-workflow
   * concurrency slot freed up), another poll is started for the capacity the
   * polls in flight have not reserved. Polls are only aborted on shutdown.
   */
  private async pollLoop(): Promise<void> {
    const stop = this.stopController.signal;
    while (!stop.aborted) {
      const request = this.nextPollRequest();
      if (request === undefined) {
        await this.waitForWakeup(this.pollBackoffUntil - Date.now(), stop);
      } else {
        this.startPoll(request);
      }
    }
    for (const poll of this.polls) {
      poll.controller.abort(stop.reason);
    }
    while (this.polls.size > 0) {
      await this.waitForWakeup(0);
    }
  }

  /**
   * The poll to start now, or `undefined` if none should start: the worker
   * is backing off, has no unreserved capacity, or the polls in flight
   * already ask for every eligible workflow.
   */
  private nextPollRequest(): PollRequest | undefined {
    if (Date.now() < this.pollBackoffUntil) {
      return undefined;
    }
    const request = this.pollRequest();
    if (request === undefined) {
      return undefined;
    }
    const requested = (name: string): boolean => [...this.polls].some((poll) => poll.workflows.has(name));
    if (this.polls.size > 0 && request.workflows.every((w) => requested(w.name))) {
      return undefined;
    }
    return request;
  }

  /**
   * Builds a poll request for the capacity that neither executing runs nor
   * polls in flight use, or returns `undefined` if there is none.
   */
  private pollRequest(): PollRequest | undefined {
    let reserved = 0;
    for (const poll of this.polls) {
      reserved += poll.maxTasks;
    }
    const free = this.concurrency - this.executions.size - reserved;
    if (free <= 0) {
      return undefined;
    }
    const workflows: PollWorkflow[] = [];
    for (const workflow of this.workflows.values()) {
      // The definition's timeout, for runs started without one (e.g. from
      // the CLI or the dashboard): the server sets their deadline when it
      // leases them. Servers older than the field reject it (see
      // `sendPoll`).
      const timeout =
        this.sendDefaultTimeouts && workflow.timeout !== undefined
          ? { default_timeout_ms: Math.max(1, toMillis(workflow.timeout)) }
          : {};
      if (workflow.concurrency === undefined) {
        workflows.push({ name: workflow.name, ...timeout });
        continue;
      }
      const available = workflow.concurrency - this.activeRunsOf(workflow.name) - this.reservedSlotsOf(workflow.name);
      if (available > 0) {
        workflows.push({ name: workflow.name, max_tasks: Math.min(available, MAX_TASKS_PER_POLL), ...timeout });
      }
    }
    if (workflows.length === 0) {
      return undefined;
    }
    return {
      worker_id: this.workerId,
      queue: this.queue,
      workflows,
      max_tasks: Math.min(free, MAX_TASKS_PER_POLL),
      wait_ms: this.pollWaitMs,
      lease_ms: this.leaseMs,
    };
  }

  private activeRunsOf(workflow: string): number {
    let n = 0;
    for (const execution of this.executions.values()) {
      if (execution.workflowName === workflow) {
        n++;
      }
    }
    return n;
  }

  /** Slots of a concurrency-limited workflow reserved by polls in flight. */
  private reservedSlotsOf(workflow: string): number {
    let n = 0;
    for (const poll of this.polls) {
      n += poll.workflows.get(workflow) ?? 0;
    }
    return n;
  }

  /** Sends `request` in the background; its capacity stays reserved until it ends. */
  private startPoll(request: PollRequest): void {
    const maxTasks = request.max_tasks ?? 1;
    const poll: InflightPoll = {
      controller: new AbortController(),
      maxTasks,
      workflows: new Map(
        request.workflows.map((w) => [
          w.name,
          typeof w.max_tasks === 'number' ? Math.min(w.max_tasks, maxTasks) : undefined,
        ]),
      ),
    };
    this.polls.add(poll);
    void this.poll(request, poll.controller.signal).finally(() => {
      this.polls.delete(poll);
      this.wake();
    });
  }

  /** Performs one poll: starts the returned runs, or schedules a back-off. Never rejects. */
  private async poll(request: PollRequest, signal: AbortSignal): Promise<void> {
    const startedAt = Date.now();
    try {
      const response = await this.sendPoll(request, signal);
      this.pollFailures = 0;
      // Started even while shutting down: the drain releases them properly.
      // A task whose lease has (nearly) expired by now, e.g. because the
      // response waited in the socket while the process was frozen or its
      // event loop blocked, is started only once the server has confirmed
      // the lease: another worker may be executing the run by now.
      const late: Task[] = [];
      for (const task of response.tasks) {
        if (Date.now() < Date.parse(task.lease_expires_at) - leaseMarginMs(this.leaseMs)) {
          this.startExecution(task);
        } else {
          late.push(task);
        }
      }
      if (late.length > 0) {
        await this.startLateTasks(late);
      }
      // A shutting-down server answers long-polls immediately with no
      // tasks; back off instead of spinning.
      if (response.tasks.length === 0 && Date.now() - startedAt < this.pollWaitMs / 2) {
        this.earlyEmptyPolls++;
        this.backOff(backoffMs(TRANSIENT_BACKOFF, this.earlyEmptyPolls));
      } else {
        this.earlyEmptyPolls = 0;
      }
    } catch (err) {
      if (signal.aborted) {
        return;
      }
      this.pollFailures++;
      const delay = transientRetryDelayMs(err, this.pollFailures);
      if (isTransient(err)) {
        const failures = this.pollFailures;
        const log = failures === 1 || failures % 10 === 0 ? this.logger.warn : this.logger.debug;
        log.call(this.logger, 'poll failed, retrying', { error: err, failures, retry_in_ms: delay });
      } else {
        this.logger.error('poll rejected by the server, retrying', {
          error: err,
          failures: this.pollFailures,
          retry_in_ms: delay,
        });
      }
      this.backOff(delay);
    }
  }

  /**
   * Sends a poll. A server that predates `default_timeout_ms` in polls
   * rejects the field (400): then the poll is sent again without it, and
   * the field is left out from now on.
   */
  private async sendPoll(request: PollRequest, signal: AbortSignal): Promise<PollResponse> {
    const send = (body: PollRequest): Promise<PollResponse> =>
      this.transport.call((s) => this.transport.api.pollTasks({ body, signal: s }), {
        signal,
        timeoutMs: this.pollWaitMs + POLL_TIMEOUT_MARGIN_MS,
      });
    try {
      return await send(request);
    } catch (err) {
      const withTimeouts = request.workflows.some((w) => 'default_timeout_ms' in w);
      if (!withTimeouts || !isApiError(err) || err.status !== 400 || !/default_timeout_ms/.test(err.message)) {
        throw err;
      }
      if (this.sendDefaultTimeouts) {
        this.sendDefaultTimeouts = false;
        this.logger.info(
          'the server does not know default_timeout_ms in polls (it is older than this SDK): a workflow timeout applies only to runs started with client.start, ctx.invoke or a declared schedule',
          { error: err },
        );
      }
      return send({
        ...request,
        workflows: request.workflows.map(({ name, max_tasks }) =>
          max_tasks === undefined ? { name } : { name, max_tasks },
        ),
      });
    }
  }

  /**
   * Confirms the leases of tasks that arrived (nearly) expired with one
   * `heartbeat`, then starts those the server still leases to this worker.
   * The others are dropped: the server hands them out again, possibly
   * already has.
   */
  private async startLateTasks(tasks: ReadonlyArray<Task>): Promise<void> {
    const statuses = new Map<string, LeaseStatus>();
    try {
      const response = await this.transport.call(
        (signal) =>
          this.transport.api.heartbeat({
            body: { worker_id: this.workerId, leases: tasks.map((t) => ({ run_id: t.run.id, lease_id: t.lease_id })) },
            signal,
          }),
        { timeoutMs: CONFIRM_TIMEOUT_MS },
      );
      for (const lease of response.leases) {
        statuses.set(lease.run_id, lease);
      }
    } catch (err) {
      this.logger.debug('confirming the leases of late tasks failed', { error: err });
    }
    for (const task of tasks) {
      const lease = statuses.get(task.run.id);
      if (lease?.ok === true) {
        this.startExecution(task)?.leaseExtended(Date.parse(lease.lease_expires_at ?? task.lease_expires_at));
        continue;
      }
      this.logger.warn(
        'dropping a task whose lease expired before it could be started (was the process frozen, or its event loop blocked?)',
        {
          run_id: task.run.id,
          workflow: task.run.workflow,
          lease_expired_ms_ago: Date.now() - Date.parse(task.lease_expires_at),
          run_status: lease === undefined ? undefined : lease.run_status,
        },
      );
    }
  }

  /** Delays the next poll by at least `ms`. */
  private backOff(ms: number): void {
    this.pollBackoffUntil = Math.max(this.pollBackoffUntil, Date.now() + ms);
  }

  /**
   * Resolves on the next {@link wake} (a run finished or a poll ended), when
   * `signal` is aborted, or after `timeoutMs` if it is positive.
   */
  private waitForWakeup(timeoutMs: number, signal?: AbortSignal): Promise<void> {
    return new Promise((resolve) => {
      if (signal?.aborted) {
        resolve();
        return;
      }
      let timer: ReturnType<typeof setTimeout> | undefined;
      const done = (): void => {
        clearTimeout(timer);
        signal?.removeEventListener('abort', done);
        resolve();
      };
      if (timeoutMs > 0) {
        timer = setTimeout(done, timeoutMs);
      }
      signal?.addEventListener('abort', done, { once: true });
      this.wakeups.push(done);
    });
  }

  /** Wakes everything waiting in {@link waitForWakeup}. */
  private wake(): void {
    const waiters = this.wakeups;
    this.wakeups = [];
    for (const wake of waiters) {
      wake();
    }
  }

  // ---------------------------------------------------------------------------
  // Executions
  // ---------------------------------------------------------------------------

  /** Starts executing a leased run; returns its execution (`undefined` for a run of an unknown workflow). */
  private startExecution(task: Task): Execution | undefined {
    const runId = task.run.id;
    const workflow = this.workflows.get(task.run.workflow);
    const log = withFields(this.logger, { run_id: runId, workflow: task.run.workflow });
    if (!workflow) {
      log.error('received a run of an unknown workflow; releasing it');
      void this.transport
        .call((signal) =>
          this.transport.api.releaseRun({ path: { run_id: runId }, body: { lease_id: task.lease_id }, signal }),
        )
        .catch((err: unknown) => log.debug('releaseRun failed', { error: err }));
      return undefined;
    }
    // A run we still consider active was leased to us again (our lease expired
    // in the meantime): the old execution is stale. The new one starts once
    // the old one's step functions have returned, so that a step does not
    // run twice at once.
    const stale = this.executions.get(runId);
    stale?.abort(new LeaseLostError(runId, 'the run was leased again'));
    const execution = new Execution({
      transport: this.transport,
      task,
      workflow,
      logger: log,
      userLogger: this.logger,
      stepStopTimeoutMs: Math.max(this.stepStopTimeoutMs, stepStopTimeoutOf(workflow) ?? 0),
      workerId: this.workerId,
      onLeaseEnd: () => this.heartbeatThread?.remove(runId, task.lease_id),
    });
    this.heartbeatThread?.add(runId, task.lease_id);
    this.executions.set(runId, execution);
    this.workflowsSinceCheck.add(workflow.name);
    if (this.stopController.signal.aborted) {
      execution.drain();
    }
    log.debug('run leased', { attempt: task.run.attempt, recorded_steps: task.steps.length });
    const previous: Promise<unknown> = stale?.finished ?? Promise.resolve();
    void previous
      .then(() => execution.run())
      .then((outcome) => {
        log.debug('execution finished', { outcome });
        for (const earlier of this.abandoned) {
          if (earlier.runningStepFunctions().length === 0) {
            this.abandoned.delete(earlier);
          }
        }
        if (execution.runningStepFunctions().length > 0) {
          this.abandoned.add(execution);
        }
        if (this.executions.get(runId) === execution) {
          this.executions.delete(runId);
        }
        this.wake();
      });
    return execution;
  }

  // ---------------------------------------------------------------------------
  // Heartbeats
  // ---------------------------------------------------------------------------

  /**
   * Starts extending the leases: from the heartbeat thread if possible (see
   * {@link WorkerOptions.heartbeatThread}), otherwise from the event loop.
   */
  private startHeartbeats(): void {
    const connection = this.transport.connection;
    if (this.useHeartbeatThread && connection !== undefined) {
      // A console logger writes to stderr as the thread does when the event
      // loop is stuck: its messages are then not logged a second time.
      const consoleLogger = consoleLoggerSettings(this.logger);
      try {
        this.heartbeatThread = new HeartbeatThread({
          connection,
          workerId: this.workerId,
          leaseMs: this.leaseMs,
          maxEventLoopBlockMs: this.maxEventLoopBlockMs,
          stderr: consoleLogger,
          onExtended: (leases) => {
            for (const lease of leases) {
              const execution = this.executions.get(lease.runId);
              if (execution?.leaseId === lease.leaseId && lease.expiresAt !== null) {
                execution.leaseExtended(Date.parse(lease.expiresAt));
              }
            }
          },
          onLost: (runId, leaseId, runStatus) => {
            const execution = this.executions.get(runId);
            if (execution?.leaseId === leaseId) {
              this.leaseLost(execution, runStatus as RunStatus | null);
            }
          },
          onLog: (level, message, fields, onStderr) => {
            if (!(onStderr && consoleLogger !== undefined)) {
              this.logger[level](message, withErrorField(fields));
            }
          },
          onFailure: (err) => {
            this.heartbeatThread = undefined;
            if (!this.heartbeatController.signal.aborted) {
              this.logger.warn('the heartbeat thread failed; extending leases from the event loop from now on', {
                error: err,
              });
              this.heartbeatLoopDone ??= this.heartbeatLoop(true);
            }
          },
        });
        this.logger.debug('extending leases from a heartbeat thread');
        return;
      } catch (err) {
        this.logger.warn('could not start the heartbeat thread; extending leases from the event loop', {
          error: err,
        });
      }
    } else if (this.useHeartbeatThread) {
      this.logger.debug('extending leases from the event loop: the client has its own fetch');
    }
    this.heartbeatLoopDone = this.heartbeatLoop(false);
  }

  /** Stops extending leases (once no run holds one any more). */
  private async stopHeartbeats(): Promise<void> {
    this.heartbeatController.abort();
    const thread = this.heartbeatThread;
    this.heartbeatThread = undefined;
    await thread?.stop();
    await this.heartbeatLoopDone;
  }

  /** Aborts an execution whose lease the server no longer accepts. */
  private leaseLost(execution: Execution, runStatus: RunStatus | null | undefined): void {
    if (execution.isDone) {
      return;
    }
    this.logger.info('lease lost; stopping execution', {
      run_id: execution.runId,
      workflow: execution.workflowName,
      run_status: runStatus,
    });
    execution.abort(new LeaseLostError(execution.runId, `the run is ${runStatus ?? 'gone'}`, runStatus));
  }

  /**
   * Warns when the event loop was blocked for more than a third of the
   * lease (the heartbeat interval), naming the workflows that were running
   * (the one that blocked it may have finished by the time it is noticed),
   * and saying what it cost: with the heartbeat thread, whether that
   * extended the leases meanwhile, or could not run either because the
   * whole process was stopped.
   */
  private startEventLoopMonitor(): void {
    try {
      this.eventLoopMonitor = new EventLoopDelayMonitor(Math.floor(this.leaseMs / 3), (blockedMs) => {
        const running = [...this.executions.values()].map((e) => e.workflowName);
        const workflows = [...new Set([...this.workflowsSinceCheck, ...running])];
        this.workflowsSinceCheck = new Set(running);
        if (blockedMs === undefined) {
          return;
        }
        const now = Date.now();
        const warn = now - this.lastEventLoopWarningAt >= EVENT_LOOP_WARNING_INTERVAL_MS;
        if (warn) {
          this.lastEventLoopWarningAt = now;
        }
        const report = (activity: BlockActivity | undefined): void => {
          (warn ? this.logger.warn : this.logger.debug).call(
            this.logger,
            blockedEventLoopMessage(blockedMs, activity),
            {
              blocked_ms: blockedMs,
              lease_ms: this.leaseMs,
              workflows,
            },
          );
        };
        const thread = this.heartbeatThread;
        if (thread === undefined) {
          report(undefined);
          return;
        }
        // Right away if that is settled (the event loop may be blocked again
        // soon); otherwise once the thread, if the whole process was
        // stopped, has run again and recorded that it could not run either.
        const activity = thread.activityDuring(blockedMs);
        if (activity !== 'silent') {
          report(activity);
          return;
        }
        setTimeout(() => report(thread.activityDuring(blockedMs, true)), BLOCK_SETTLE_MS).unref();
      });
    } catch (err) {
      this.logger.debug('cannot monitor the event loop delay', { error: err });
    }
  }

  /**
   * Extends all leases every `leaseMs / 3` from the event loop (without the
   * heartbeat thread). The leases were last extended
   * when the last successful heartbeat was sent, so each request is given at
   * most the time left until they expire (and at most one interval), and a
   * failed heartbeat is retried after a short back-off rather than a full
   * interval: one hung request must not cost every lease on the worker.
   *
   * @param immediate Send the first heartbeat right away (taking over from a failed thread).
   */
  private async heartbeatLoop(immediate: boolean): Promise<void> {
    const signal = this.heartbeatController.signal;
    const interval = Math.max(100, Math.floor(this.leaseMs / 3));
    const minTimeout = Math.min(interval, MIN_HEARTBEAT_TIMEOUT_MS);
    // When the last successful heartbeat was sent; leases acquired later expire later.
    let extendedAt = immediate ? Date.now() - interval : Date.now();
    let failures = 0;
    let lastError: unknown;
    while (!signal.aborted) {
      const delay =
        failures === 0
          ? extendedAt + interval - Date.now()
          : Math.min(transientRetryDelayMs(lastError, failures), interval);
      try {
        await sleep(Math.max(0, delay), signal);
      } catch {
        return;
      }
      const sent = [...this.executions.values()].filter((e) => e.holdsLease);
      const startedAt = Date.now();
      const timeoutMs = Math.max(minTimeout, Math.min(interval, extendedAt + this.leaseMs - startedAt));
      try {
        const response = await this.transport.call(
          (s) =>
            this.transport.api.heartbeat({
              body: { worker_id: this.workerId, leases: sent.map((e) => ({ run_id: e.runId, lease_id: e.leaseId })) },
              signal: s,
            }),
          { signal, timeoutMs },
        );
        extendedAt = startedAt;
        failures = 0;
        const byRun = new Map(sent.map((e) => [e.runId, e]));
        for (const lease of response.leases) {
          const execution = byRun.get(lease.run_id);
          if (execution === undefined) {
            continue;
          }
          if (!lease.ok) {
            this.leaseLost(execution, lease.run_status);
          } else if (lease.lease_expires_at !== null) {
            execution.leaseExtended(Date.parse(lease.lease_expires_at));
          }
        }
      } catch (err) {
        if (signal.aborted) {
          return;
        }
        failures++;
        lastError = err;
        const log = failures === 1 || failures % 10 === 0 ? this.logger.warn : this.logger.debug;
        log.call(this.logger, 'heartbeat failed, retrying', {
          error: err,
          failures,
          leases_expire_in_ms: extendedAt + this.leaseMs - Date.now(),
        });
      }
    }
  }

  /**
   * After the worker stopped: step functions that ignored their abort signal
   * for longer than `stepStopTimeoutMs` keep running in this process,
   * although their runs were handed back and another worker may be running
   * the same steps. Logs them as an error, and when a signal asked for the
   * shutdown (`handleSignals`), exits the process shortly after `run()`
   * resolved: the signal would have ended it without a handler, and
   * nothing else stops them (measured: a step ignoring its signal ran next
   * to the next attempt for 42 s after `run()` resolved).
   */
  private reportAbandonedSteps(): void {
    const steps = [...this.abandoned].flatMap((e) => e.runningStepFunctions().map((step) => `${e.runId}/${step}`));
    this.abandoned.clear();
    if (steps.length === 0) {
      return;
    }
    const exiting = this.stopSignal !== undefined;
    this.logger.error(
      `${steps.length} step function(s) ignored their abort signal for longer than stepStopTimeoutMs and still run in this process, while their runs are back with the server: another worker may run the same steps at the same time; ${
        exiting
          ? `exiting the process in ${ABANDONED_STEPS_EXIT_DELAY_MS} ms (it received ${this.stopSignal})`
          : 'exit the process now (process.exit()), and make the step functions honour their signal'
      }`,
      { steps },
    );
    if (exiting) {
      setTimeout(() => process.exit(process.exitCode ?? 1), ABANDONED_STEPS_EXIT_DELAY_MS).unref();
    }
  }

  /** Waits for executing runs (up to the grace period), then aborts and releases the rest. */
  private async drain(): Promise<void> {
    if (this.executions.size > 0) {
      this.logger.info('waiting for executing runs to finish', {
        runs: this.executions.size,
        grace_ms: this.shutdownGraceMs,
      });
      // One timer for the whole grace period, cancelled as soon as all runs
      // are done so it does not keep the process alive.
      const graceOver = new AbortController();
      const wait = linkSignals(this.forceController.signal, graceOver.signal);
      const grace = sleep(this.shutdownGraceMs, wait.signal).catch(() => {});
      try {
        while (this.executions.size > 0 && !wait.signal.aborted) {
          const finished = new Promise<void>((resolve) => this.wakeups.push(resolve));
          if ((await Promise.race([finished.then(() => false), grace.then(() => true)])) === true) {
            break;
          }
        }
      } finally {
        graceOver.abort();
        wait.dispose();
      }
    }
    const remaining = [...this.executions.values()];
    if (remaining.length > 0) {
      this.logger.warn('stopping runs that did not finish in time; releasing them once their steps have stopped', {
        runs: remaining.map((e) => e.runId),
      });
      await Promise.all(remaining.map((e) => e.shutdown()));
      for (const execution of remaining) {
        if (execution.runningStepFunctions().length > 0) {
          this.abandoned.add(execution);
        }
      }
      this.executions.clear();
    }
  }

  /**
   * Last step of shutdown, after the known runs were released and the polls
   * aborted: tells the server this worker is gone, so that runs it leased
   * to an aborted poll (whose response never arrived) become claimable now
   * instead of when their leases expire. The server releases every run
   * leased to this worker id, which is why ids must not be shared. Best effort: an unreachable (or
   * older) server leaves them to lease expiry.
   */
  private async deregister(): Promise<void> {
    try {
      const response = await this.transport.call(
        (signal) => this.transport.api.deregisterWorker({ body: { worker_id: this.workerId }, signal }),
        { timeoutMs: DEREGISTER_TIMEOUT_MS },
      );
      if (response.released.length > 0) {
        this.logger.info('deregistered; released runs still leased to this worker id', { runs: response.released });
      }
    } catch (err) {
      this.logger.debug('deregistering the worker failed', { error: err });
    }
  }

  private installSignalHandlers(): void {
    if (!this.handleSignals) {
      return;
    }
    const handler = (signal: NodeJS.Signals): void => {
      if (!this.stopController.signal.aborted) {
        this.logger.info(`received ${signal}, shutting down gracefully (send again to stop immediately)`);
        this.stopSignal = signal;
        this.stopController.abort();
      } else {
        this.logger.warn(`received ${signal} again, releasing runs now`);
        this.forceController.abort();
      }
    };
    for (const signal of SHUTDOWN_SIGNALS) {
      process.on(signal, handler);
    }
    this.removeSignalHandlers = () => {
      for (const signal of SHUTDOWN_SIGNALS) {
        process.off(signal, handler);
      }
    };
  }
}

const CPU_WORK_ADVICE =
  'run CPU-heavy work in worker_threads or a child process, or give its workflow a Worker process of its own';

/**
 * The warning about an event loop blocked for `blockedMs`, by what the
 * heartbeat thread did meanwhile (`undefined`: there is none, the leases
 * are extended from the event loop).
 */
export function blockedEventLoopMessage(blockedMs: number, activity: BlockActivity | undefined): string {
  const blocked = `the event loop was blocked for ${blockedMs} ms, more than a third of leaseMs`;
  const mayBeLost = 'runs of this worker may have lost their leases, and another worker may execute their steps again';
  switch (activity) {
    case 'stopped':
      return `the event loop stood still for ${blockedMs} ms, and so did the heartbeat thread: the whole process was stopped or could not run (SIGSTOP, a VM pause, swapping, CPU starvation), so no lease was extended meanwhile; ${mayBeLost}`;
    case 'extended':
      return `${blocked}: the leases were kept alive from the heartbeat thread (up to maxEventLoopBlockMs), but every run of this worker stood still; ${CPU_WORK_ADVICE}`;
    case 'silent':
      return `${blocked}: the heartbeat thread did not get a lease extended meanwhile (see its warnings: the server did not answer?), so ${mayBeLost}; ${CPU_WORK_ADVICE}`;
    default:
      return `${blocked}: no heartbeat could be sent meanwhile: ${mayBeLost}; ${CPU_WORK_ADVICE}`;
  }
}

/**
 * Log fields from the heartbeat thread: an `error` arrives as `{ name,
 * message }` and is logged as an `Error` again (without a stack trace,
 * which would point here).
 */
function withErrorField(fields: LogFields): LogFields {
  const error = fields['error'];
  if (typeof error !== 'object' || error === null || !('message' in error)) {
    return fields;
  }
  const { name, message } = error as { name?: unknown; message?: unknown };
  const err = new Error(String(message));
  err.name = typeof name === 'string' ? name : 'Error';
  err.stack = `${err.name}: ${err.message}`;
  return { ...fields, error: err };
}

/** A `507` in the first pass of `Worker.upsertSchedules`, which leaves the schedules to a later pass. */
class DiskFull extends Error {
  constructor(cause: unknown) {
    super("the server's disk is nearly full", { cause });
  }
}

function resolveQueue(explicit: string | undefined, workflows: ReadonlyArray<AnyWorkflow>): string {
  const declared = new Set(workflows.map((w) => w.queue).filter((q): q is string => q !== undefined));
  const queue = explicit ?? (declared.size === 1 ? [...declared][0] : undefined) ?? 'default';
  validateName('queue', queue);
  for (const workflow of workflows) {
    if (workflow.queue !== undefined && workflow.queue !== queue) {
      throw new RangeError(
        `Worker: workflow "${workflow.name}" runs on queue "${workflow.queue}" but this worker polls "${queue}"; use one Worker per queue`,
      );
    }
  }
  return queue;
}

function positiveInteger(name: string, value: number, min: number, max: number): number {
  if (!Number.isInteger(value) || value < min || value > max) {
    throw new RangeError(`Worker: ${name} must be an integer between ${min} and ${max}, got ${value}`);
  }
  return value;
}
