import { randomBytes } from 'node:crypto';
import { hostname } from 'node:os';
import { type Client, scheduleRequest } from './client.js';
import { LeaseLostError } from './errors.js';
import type { PollRequest, PollWorkflow, Task } from './gen/types.gen.js';
import { linkSignals, sleep } from './internal/async.js';
import { Execution } from './internal/execution.js';
import { isTransient, retryTransient, type Transport } from './internal/transport.js';
import { createConsoleLogger, type Logger, withFields } from './logger.js';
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
   */
  queue?: string;
  /** Maximum number of runs executing at once. Default `10`. */
  concurrency?: number;
  /** Lease duration requested from the server (1000-3600000). Default `30000`. */
  leaseMs?: number;
  /** Long-poll duration when no work is available (100-60000). Default `30000`. */
  pollWaitMs?: number;
  /** On shutdown, how long to wait for executing runs before releasing them. Default `30000`. */
  shutdownGraceMs?: number;
  /** Stable worker identifier. Default `<hostname>:<pid>:<random>`. */
  workerId?: string;
  /** Logger for worker messages and `ctx.log`. Default: console. */
  logger?: Logger;
  /** Shut down gracefully on SIGINT / SIGTERM (a second signal skips the grace period). Default `true`. */
  handleSignals?: boolean;
}

const DEFAULT_CONCURRENCY = 10;
const DEFAULT_LEASE_MS = 30_000;
const DEFAULT_POLL_WAIT_MS = 30_000;
const DEFAULT_SHUTDOWN_GRACE_MS = 30_000;
/** The server hands out at most this many tasks per poll. */
const MAX_TASKS_PER_POLL = 100;
/** Extra time granted to a poll request on top of its long-poll duration. */
const POLL_TIMEOUT_MARGIN_MS = 15_000;

/**
 * Polls the server for runs of its workflows and executes them.
 *
 * @example
 * const worker = new Worker({ client, workflows: [sendReport] });
 * await worker.run(); // until SIGINT / SIGTERM or worker.shutdown()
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
  private readonly logger: Logger;
  private readonly handleSignals: boolean;

  private readonly executions = new Map<string, Execution>();
  private state: 'idle' | 'running' | 'stopped' = 'idle';
  /** Aborted to stop polling (first phase of shutdown). */
  private readonly stopController = new AbortController();
  /** Aborted to skip the rest of the shutdown grace period. */
  private readonly forceController = new AbortController();
  /** Aborted to stop the heartbeat loop (after all runs are gone). */
  private readonly heartbeatController = new AbortController();
  private capacityWaiters: Array<() => void> = [];
  private currentPoll: { readonly controller: AbortController; readonly eligible: ReadonlySet<string> } | undefined;
  private stopped: Promise<void> | undefined;
  private removeSignalHandlers: (() => void) | undefined;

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
    this.workerId = options.workerId ?? `${hostname()}:${process.pid}:${randomBytes(3).toString('hex')}`;
    validateName('workerId', this.workerId);
    this.handleSignals = options.handleSignals ?? true;
  }

  /** Number of runs currently executing. */
  get activeRuns(): number {
    return this.executions.size;
  }

  /**
   * Starts the worker: upserts the workflows' schedules, then polls and
   * executes runs until {@link shutdown} is called (or SIGINT / SIGTERM is
   * received). Resolves once the worker has fully stopped.
   *
   * @throws if a schedule definition is rejected by the server.
   */
  run(): Promise<void> {
    if (this.state !== 'idle') {
      return Promise.reject(new Error('Worker.run() can only be called once'));
    }
    this.state = 'running';
    this.stopped = this.runLoops();
    return this.stopped;
  }

  /**
   * Stops the worker gracefully: stops polling, waits up to `shutdownGraceMs`
   * for executing runs, then aborts the rest and releases them to the server.
   * Resolves once the worker has stopped. Safe to call more than once.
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
    this.logger.info('worker started', {
      worker_id: this.workerId,
      queue: this.queue,
      workflows: [...this.workflows.keys()],
      concurrency: this.concurrency,
    });
    const heartbeats = this.heartbeatLoop();
    try {
      await this.upsertSchedules();
      await this.pollLoop();
    } finally {
      await this.drain();
      this.heartbeatController.abort();
      await heartbeats;
      this.removeSignalHandlers?.();
      this.state = 'stopped';
      this.logger.info('worker stopped', { worker_id: this.workerId });
    }
  }

  private async upsertSchedules(): Promise<void> {
    const signal = this.stopController.signal;
    for (const workflow of this.workflows.values()) {
      for (const schedule of workflow.schedules) {
        if (signal.aborted) {
          return;
        }
        const body = scheduleRequest({ ...schedule, workflow, queue: this.queue });
        try {
          await retryTransient(
            () =>
              this.transport.call(
                (s) => this.client.api.upsertSchedule({ path: { schedule_id: schedule.id }, body, signal: s }),
                { signal },
              ),
            { signal, logger: this.logger, what: `upserting schedule "${schedule.id}"` },
          );
          this.logger.info('schedule registered', {
            schedule_id: schedule.id,
            cron: schedule.cron,
            workflow: workflow.name,
          });
        } catch (err) {
          if (signal.aborted) {
            return;
          }
          this.logger.error('schedule rejected by the server', { schedule_id: schedule.id, error: err });
          throw err;
        }
      }
    }
  }

  // ---------------------------------------------------------------------------
  // Polling
  // ---------------------------------------------------------------------------

  private async pollLoop(): Promise<void> {
    const stop = this.stopController.signal;
    let failures = 0;
    let earlyEmpty = 0;
    while (!stop.aborted) {
      const request = this.pollRequest();
      if (!request) {
        await this.waitForCapacity();
        continue;
      }
      const controller = new AbortController();
      this.currentPoll = { controller, eligible: new Set(request.workflows.map((w) => w.name)) };
      const onStop = (): void => controller.abort(stop.reason);
      stop.addEventListener('abort', onStop, { once: true });
      try {
        const startedAt = Date.now();
        const response = await this.transport.call((signal) => this.client.api.pollTasks({ body: request, signal }), {
          signal: controller.signal,
          timeoutMs: this.pollWaitMs + POLL_TIMEOUT_MARGIN_MS,
        });
        failures = 0;
        for (const task of response.tasks) {
          this.startExecution(task);
        }
        // A shutting-down server answers long-polls immediately with no
        // tasks; back off instead of spinning.
        if (response.tasks.length === 0 && Date.now() - startedAt < this.pollWaitMs / 2) {
          earlyEmpty++;
          await sleep(backoffMs(TRANSIENT_BACKOFF, earlyEmpty), stop).catch(() => {});
        } else {
          earlyEmpty = 0;
        }
      } catch (err) {
        if (controller.signal.aborted) {
          // Stopped, or re-polling because capacity changed.
          continue;
        }
        failures++;
        const delay = backoffMs(TRANSIENT_BACKOFF, failures);
        if (isTransient(err)) {
          const log = failures === 1 || failures % 10 === 0 ? this.logger.warn : this.logger.debug;
          log.call(this.logger, 'poll failed, retrying', { error: err, failures, retry_in_ms: delay });
        } else {
          this.logger.error('poll rejected by the server, retrying', { error: err, failures, retry_in_ms: delay });
        }
        await sleep(delay, stop).catch(() => {});
      } finally {
        stop.removeEventListener('abort', onStop);
        this.currentPoll = undefined;
      }
    }
  }

  /** Builds the next poll request from the free slots, or `undefined` if there are none. */
  private pollRequest(): PollRequest | undefined {
    const free = this.concurrency - this.executions.size;
    if (free <= 0) {
      return undefined;
    }
    const workflows: PollWorkflow[] = [];
    for (const workflow of this.workflows.values()) {
      if (workflow.concurrency === undefined) {
        workflows.push({ name: workflow.name });
        continue;
      }
      const available = workflow.concurrency - this.activeRunsOf(workflow.name);
      if (available > 0) {
        workflows.push({ name: workflow.name, max_tasks: Math.min(available, MAX_TASKS_PER_POLL) });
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

  /** Resolves when a run finishes or the worker stops. */
  private waitForCapacity(): Promise<void> {
    const stop = this.stopController.signal;
    if (stop.aborted) {
      return Promise.resolve();
    }
    return new Promise((resolve) => {
      const done = (): void => {
        stop.removeEventListener('abort', done);
        resolve();
      };
      stop.addEventListener('abort', done, { once: true });
      this.capacityWaiters.push(done);
    });
  }

  /**
   * Called whenever a run finishes: wakes a poll loop waiting for capacity and
   * restarts an in-flight long-poll if a workflow that was excluded from it
   * (per-workflow concurrency) became eligible again.
   */
  private onCapacityChanged(): void {
    const waiters = this.capacityWaiters;
    this.capacityWaiters = [];
    for (const wake of waiters) {
      wake();
    }
    const poll = this.currentPoll;
    if (!poll || this.stopController.signal.aborted) {
      return;
    }
    const next = this.pollRequest();
    if (next?.workflows.some((w) => !poll.eligible.has(w.name))) {
      poll.controller.abort();
    }
  }

  // ---------------------------------------------------------------------------
  // Executions
  // ---------------------------------------------------------------------------

  private startExecution(task: Task): void {
    const runId = task.run.id;
    const workflow = this.workflows.get(task.run.workflow);
    const log = withFields(this.logger, { run_id: runId, workflow: task.run.workflow });
    if (!workflow) {
      log.error('received a run of an unknown workflow; releasing it');
      void this.transport
        .call((signal) =>
          this.client.api.releaseRun({ path: { run_id: runId }, body: { lease_id: task.lease_id }, signal }),
        )
        .catch((err: unknown) => log.debug('releaseRun failed', { error: err }));
      return;
    }
    // A run we still consider active was leased to us again (our lease expired
    // in the meantime): the old execution is stale.
    this.executions.get(runId)?.abort(new LeaseLostError(runId, 'the run was leased again'));
    const execution = new Execution({
      transport: this.transport,
      task,
      workflow,
      logger: log,
      userLogger: this.logger,
    });
    this.executions.set(runId, execution);
    log.debug('run leased', { attempt: task.run.attempt, recorded_steps: task.steps.length });
    void execution.run().then((outcome) => {
      log.debug('execution finished', { outcome });
      if (this.executions.get(runId) === execution) {
        this.executions.delete(runId);
      }
      this.onCapacityChanged();
    });
  }

  private async heartbeatLoop(): Promise<void> {
    const signal = this.heartbeatController.signal;
    const interval = Math.max(100, Math.floor(this.leaseMs / 3));
    let failures = 0;
    while (!signal.aborted) {
      try {
        await sleep(interval, signal);
      } catch {
        return;
      }
      const sent = [...this.executions.values()].filter((e) => !e.isDone);
      try {
        const response = await this.transport.call(
          (s) =>
            this.client.api.heartbeat({
              body: { worker_id: this.workerId, leases: sent.map((e) => ({ run_id: e.runId, lease_id: e.leaseId })) },
              signal: s,
            }),
          { signal, timeoutMs: Math.max(interval, 5_000) },
        );
        failures = 0;
        const byRun = new Map(sent.map((e) => [e.runId, e]));
        for (const lease of response.leases) {
          const execution = byRun.get(lease.run_id);
          if (!lease.ok && execution && !execution.isDone) {
            this.logger.info('lease lost; stopping execution', {
              run_id: lease.run_id,
              workflow: execution.workflowName,
              run_status: lease.run_status,
            });
            execution.abort(
              new LeaseLostError(lease.run_id, `the run is ${lease.run_status ?? 'gone'}`, lease.run_status),
            );
          }
        }
      } catch (err) {
        if (signal.aborted) {
          return;
        }
        failures++;
        const log = failures === 1 || failures % 10 === 0 ? this.logger.warn : this.logger.debug;
        log.call(this.logger, 'heartbeat failed', { error: err, failures });
      }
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
          const finished = new Promise<void>((resolve) => this.capacityWaiters.push(resolve));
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
      this.logger.warn('releasing runs that did not finish in time', { runs: remaining.map((e) => e.runId) });
      await Promise.all(remaining.map((e) => e.shutdown()));
      this.executions.clear();
    }
  }

  private installSignalHandlers(): void {
    if (!this.handleSignals) {
      return;
    }
    const handler = (signal: NodeJS.Signals): void => {
      if (!this.stopController.signal.aborted) {
        this.logger.info(`received ${signal}, shutting down gracefully (send again to stop immediately)`);
        this.stopController.abort();
      } else {
        this.logger.warn(`received ${signal} again, releasing runs now`);
        this.forceController.abort();
      }
    };
    process.on('SIGINT', handler);
    process.on('SIGTERM', handler);
    this.removeSignalHandlers = () => {
      process.off('SIGINT', handler);
      process.off('SIGTERM', handler);
    };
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
