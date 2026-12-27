import { readFileSync } from 'node:fs';
import { type Duration, toMillis } from './duration.js';
import {
  type ApiError,
  IdempotencyConflictError,
  isApiError,
  RunCancelledError,
  RunFailedError,
  WaitTimeoutError,
} from './errors.js';
import type { ChibitempoApi } from './gen/sdk.gen.js';
import type {
  EventList,
  ListRunsData,
  OverlapPolicy,
  Run,
  RunList,
  RunStatus,
  RunSummary,
  Schedule,
  SendSignalResponse,
  StartRunResponse,
  Stats,
  Step,
  StepStatus,
  UpsertScheduleRequest,
  WorkerInfo,
} from './gen/types.gen.js';
import { linkSignals, setLongTimeout, sleep } from './internal/async.js';
import { RunWaiter } from './internal/run-waiter.js';
import { retryTransient, Transport } from './internal/transport.js';
import { toJsonValue } from './json.js';
import { backoffMs, TRANSIENT_BACKOFF } from './retry.js';
import { type AnyWorkflow, type InputArgs, validateName, type WorkflowInput, type WorkflowOutput } from './workflow.js';

/** Server address used when neither `baseUrl` nor `CHIBITEMPO_URL` is set. */
export const DEFAULT_BASE_URL = 'http://127.0.0.1:7777';

/** Options of {@link Client}. */
export interface ClientOptions {
  /** Server URL. Defaults to the `CHIBITEMPO_URL` environment variable, then `http://127.0.0.1:7777`. */
  baseUrl?: string;
  /**
   * Bearer token. Defaults to the `CHIBITEMPO_AUTH_TOKEN` environment
   * variable, then to the contents of the file named by
   * `CHIBITEMPO_AUTH_TOKEN_FILE` (surrounding whitespace removed; e.g. a
   * systemd credential).
   */
  token?: string;
  /** Custom `fetch` implementation (e.g. for proxies or tests). */
  fetch?: typeof fetch;
  /** Extra headers sent with every request. */
  headers?: Record<string, string>;
  /** Timeout of ordinary requests (long-polls get their own). Default `"30s"`. */
  requestTimeout?: Duration;
  /**
   * How long a call that is safe to repeat keeps being retried while the
   * server answers that it did not process it: `503` (it shuts down, or is
   * too busy to take the request) or `507` (its disk is nearly full). Each
   * retry waits for the back-off or the server's `Retry-After`, whichever is
   * longer; after this long in all the `ApiError` is thrown. Safe to repeat:
   * reads, `cancel`, `delete`, the schedule operations other than `trigger`,
   * and `start` / `signal` with an `idempotencyKey`. Default `"30s"`; `0`
   * throws at once.
   */
  retryUnavailableFor?: Duration;
}

/** Options of {@link Client.start}. */
export interface StartOptions {
  /** Queue to start the run on. Defaults to the workflow's `queue`, then `default`. */
  queue?: string;
  /**
   * De-duplication key: starting again with the same key returns the existing
   * run instead of creating a new one (`handle.created` is then `false`, and
   * `input` and the other options of the repeated call are ignored). Keys are
   * unique per server across all workflows: reusing a key of another
   * workflow's run throws `IdempotencyConflictError`, so include the workflow
   * in the key (e.g. `"send-report:u-123"`). Makes `start()` safe to retry.
   */
  idempotencyKey?: string;
  /** Do not start before this time. Mutually exclusive with `delay`. */
  startAt?: Date | string;
  /** Do not start before this much time has passed. Mutually exclusive with `startAt`. */
  delay?: Duration;
  /** Fail the run with `RunTimedOut` if not finished in time. Defaults to the workflow's `timeout`. */
  timeout?: Duration;
  /** Arbitrary JSON metadata stored with the run. */
  metadata?: unknown;
}

/** Filters of {@link RunsApi.list} / {@link RunsApi.iterate}. All given filters must match. */
export interface ListRunsFilter {
  /**
   * Only runs in this status, or in any of these statuses (at least one):
   * `['pending', 'running', 'suspended']` lists the unfinished runs.
   */
  status?: RunStatus | readonly RunStatus[];
  /** Only runs of this workflow. */
  workflow?: string;
  /** Only runs on this queue. */
  queue?: string;
  /** Only runs started by this schedule. */
  scheduleId?: string;
  /** Only child runs of this run (started with `ctx.invoke`). */
  parentRunId?: string;
}

/** Options of {@link RunsApi.list}. */
export interface ListRunsOptions extends ListRunsFilter {
  /** Page size (1-500, default 50). */
  limit?: number;
  /** `next_cursor` of the previous page. */
  cursor?: string;
}

/** Options of {@link RunHandle.result}. */
export interface ResultOptions {
  /** Give up waiting after this long (throws `WaitTimeoutError`). Default: wait forever. */
  timeout?: Duration;
  /** Stops waiting (rejecting with the signal's reason) when aborted. */
  signal?: AbortSignal;
}

/** Options of {@link RunsApi.signal} / {@link RunHandle.signal}. */
export interface SignalOptions {
  /**
   * De-duplication key, unique per run: re-sending with the same key delivers
   * nothing again and returns the first delivery (`duplicate: true`), also
   * after that signal let the run finish. Makes `signal()` safe to retry.
   * The key identifies that signal: with the same name the first delivery
   * stands whatever the payload (the first payload wins); sending a signal
   * of another name with it throws `ApiError` 409 `idempotency_conflict`.
   */
  idempotencyKey?: string;
}

/** Options of {@link RunsApi.steps}. */
export interface ListStepsOptions {
  /**
   * Only the steps resolved after the step with this `seq` (`Step.seq`), in
   * `seq` order: pass the highest `seq` seen so far to read just what
   * completed, failed or timed out since (open steps have no `seq` and are
   * left out).
   */
  afterSeq?: number;
  /**
   * Only steps in this status, or in any of these statuses (at least one):
   * `['waiting', 'retrying']` gives the open steps, what a suspended run
   * waits for, without the outputs of the others. Applies together with
   * `afterSeq`.
   */
  status?: StepStatus | readonly StepStatus[];
}

/** Options of {@link SchedulesApi.pause}. */
export interface PauseScheduleOptions {
  /**
   * Why the schedule is paused (1-1024 characters, no control characters),
   * kept in its `paused_reason` until it is resumed. Without one, pausing an
   * already paused schedule keeps its reason.
   */
  reason?: string;
}

/**
 * Definition passed to {@link SchedulesApi.upsert}. With a workflow
 * definition, `input` is typed (and required) like the workflow's input.
 */
export type ScheduleOptions<W extends AnyWorkflow | string = AnyWorkflow | string> = ScheduleOptionFields & {
  /** Workflow (definition or name) to start. */
  workflow: W;
} & ScheduleInput<W>;

/** The `input` of a schedule of workflow `W`. */
type ScheduleInput<W> = W extends AnyWorkflow
  ? undefined extends WorkflowInput<W>
    ? {
        /** Input of started runs. */
        input?: WorkflowInput<W>;
      }
    : {
        /** Input of started runs. */
        input: WorkflowInput<W>;
      }
  : {
      /** Input of started runs. */
      input?: unknown;
    };

/** The fields of {@link ScheduleOptions} other than `workflow` and `input`. */
export interface ScheduleOptionFields {
  /** Cron expression (5 or 6 fields, or a macro such as `@daily`). */
  cron: string;
  /** IANA time zone. Default `UTC`. */
  timezone?: string;
  /** Queue of started runs. Defaults to the workflow's `queue`, then `default`. */
  queue?: string;
  /** Timeout of started runs. Defaults to the workflow's `timeout`. */
  timeout?: Duration;
  /** Metadata of started runs. */
  metadata?: unknown;
  /** What to do when the previous run is still going. Default `skip`. */
  overlapPolicy?: OverlapPolicy;
  /** Still fire a missed occurrence at most this late. Default 24h. */
  catchupWindow?: Duration;
  /** Create / keep the schedule paused. Omit to keep the current state. */
  paused?: boolean;
}

/** Longest single `waitRun` long-poll the server accepts. */
const MAX_WAIT_MS = 60_000;
/** Extra time granted to long-poll requests on top of their wait time. */
const LONG_POLL_MARGIN_MS = 15_000;

/**
 * Client for starting and managing runs.
 *
 * Each method makes one request and throws `ConnectionError` (no complete
 * response, e.g. while the server restarts) or `ApiError` (error status) on failure;
 * only `RunHandle.result()` retries by itself, except that calls which are
 * safe to repeat are retried for a while when the server answers 503 / 507
 * (see {@link ClientOptions.retryUnavailableFor}). Retry `start()` only with an
 * `idempotencyKey`, so that a request whose response was lost does not start
 * a second run.
 *
 * @example
 * const client = new Client({ baseUrl: 'http://127.0.0.1:7777' });
 * const handle = await client.start(sendReport, { userId: 'u1' });
 * const result = await handle.result();
 */
export class Client {
  /** The generated low-level SDK, configured with this client's URL, token and fetch. */
  readonly api: ChibitempoApi;
  /** Run operations. */
  readonly runs: RunsApi;
  /** Schedule operations. */
  readonly schedules: SchedulesApi;
  /** @internal Shared with workers created from this client. */
  readonly transport: Transport;
  /** @internal Waits for runs on behalf of every `RunHandle.result()` of this client. */
  readonly runWaiter: RunWaiter;

  constructor(options: ClientOptions = {}) {
    const env = globalThis.process?.env ?? {};
    const baseUrl = (options.baseUrl ?? env['CHIBITEMPO_URL'] ?? DEFAULT_BASE_URL).replace(/\/+$/, '');
    if (!URL.canParse(baseUrl) || !/^https?:$/.test(new URL(baseUrl).protocol)) {
      throw new TypeError(
        `invalid chibitempo server URL ${JSON.stringify(baseUrl)}: expected e.g. http://127.0.0.1:7777`,
      );
    }
    this.transport = new Transport({
      baseUrl,
      token: options.token ?? env['CHIBITEMPO_AUTH_TOKEN'] ?? readTokenFile(env['CHIBITEMPO_AUTH_TOKEN_FILE']),
      fetch: options.fetch,
      headers: options.headers,
      requestTimeoutMs: toMillis(options.requestTimeout ?? '30s'),
      unprocessedRetryMs: toMillis(options.retryUnavailableFor ?? '30s'),
    });
    this.api = this.transport.publicApi;
    this.runWaiter = new RunWaiter(this.transport, (runId, signal) => waitForRun(this.transport, runId, signal));
    this.runs = new RunsApi(this);
    this.schedules = new SchedulesApi(this);
  }

  /**
   * Starts a run and returns a handle to it.
   *
   * @param workflow A definition from `defineWorkflow` (typed input / output) or a workflow name.
   * @throws {IdempotencyConflictError} if `idempotencyKey` belongs to a run of another workflow.
   */
  start<W extends AnyWorkflow>(
    workflow: W,
    ...args: InputArgs<WorkflowInput<W>, StartOptions>
  ): Promise<RunHandle<WorkflowOutput<W>>>;
  start<Out = unknown>(workflow: string, input?: unknown, options?: StartOptions): Promise<RunHandle<Out>>;
  async start(
    workflow: AnyWorkflow | string,
    input?: unknown,
    options: StartOptions = {},
  ): Promise<RunHandle<unknown>> {
    const definition = typeof workflow === 'string' ? undefined : workflow;
    const name = typeof workflow === 'string' ? workflow : workflow.name;
    validateName('workflow name', name);
    if (options.startAt !== undefined && options.delay !== undefined) {
      throw new RangeError('startAt and delay are mutually exclusive');
    }
    const queue = options.queue ?? definition?.queue;
    const timeout = options.timeout ?? definition?.timeout;
    const request = (signal: AbortSignal) =>
      this.transport.api.startRun({
        body: {
          workflow: name,
          ...(input === undefined ? {} : { input: toJsonValue(input, `input of workflow "${name}"`) }),
          ...(queue === undefined ? {} : { queue }),
          ...(options.idempotencyKey === undefined ? {} : { idempotency_key: options.idempotencyKey }),
          ...(options.startAt === undefined ? {} : { start_at: new Date(options.startAt).toISOString() }),
          ...(options.delay === undefined ? {} : { delay_ms: toMillis(options.delay) }),
          ...(timeout === undefined ? {} : { timeout_ms: Math.max(1, toMillis(timeout)) }),
          ...(options.metadata === undefined ? {} : { metadata: toJsonValue(options.metadata, 'run metadata') }),
        },
        signal,
      });
    let response: StartRunResponse;
    try {
      // Only a start with an idempotency key is safe to send twice.
      response = await (options.idempotencyKey === undefined
        ? this.transport.call(request)
        : this.transport.callIdempotent(request));
    } catch (err) {
      if (options.idempotencyKey !== undefined && isApiError(err) && err.code === 'idempotency_conflict') {
        throw await this.idempotencyConflict(options.idempotencyKey, name, err);
      }
      throw err;
    }
    // Servers that predate `idempotency_conflict` answered with the other
    // workflow's run instead of an error.
    if (!response.created && options.idempotencyKey !== undefined && response.run.workflow !== name) {
      throw new IdempotencyConflictError(options.idempotencyKey, name, response.run.id, response.run.workflow);
    }
    return new RunHandle(this, response.run.id, response.created);
  }

  /** Builds the error for a `409 idempotency_conflict`, looking up the run that owns the key. */
  private async idempotencyConflict(key: string, workflow: string, cause: ApiError): Promise<IdempotencyConflictError> {
    const existingRunId = cause.problem?.run_id;
    let existingWorkflow: string | undefined;
    if (existingRunId !== undefined) {
      try {
        existingWorkflow = (await this.runs.get(existingRunId)).workflow;
      } catch {
        // Best effort: the run may have been deleted in the meantime.
      }
    }
    return new IdempotencyConflictError(key, workflow, existingRunId, existingWorkflow, { cause });
  }

  /** Returns a handle for an existing run (no request is made). */
  getHandle<Out = unknown>(runId: string): RunHandle<Out> {
    return new RunHandle<Out>(this, runId);
  }

  /** Workers seen by the server within the last few minutes. */
  async workers(): Promise<WorkerInfo[]> {
    const list = await this.transport.callIdempotent((signal) => this.transport.api.listWorkers({ signal }));
    return list.items;
  }

  /** Run counts and server information. */
  stats(): Promise<Stats> {
    return this.transport.callIdempotent((signal) => this.transport.api.getStats({ signal }));
  }
}

/** A reference to a run, typed with the workflow's output. */
export class RunHandle<Out = unknown> {
  /** The run id. */
  readonly id: string;
  /**
   * For handles returned by `client.start`: `false` when an existing run was
   * returned because of `idempotencyKey`. `undefined` for `getHandle`.
   */
  readonly created: boolean | undefined;
  private readonly transport: Transport;
  private readonly waiter: RunWaiter;

  /** Usually obtained from `client.start` or `client.getHandle`. */
  constructor(client: Client, id: string, created?: boolean) {
    this.transport = client.transport;
    this.waiter = client.runWaiter;
    this.id = id;
    this.created = created;
  }

  /** Fetches the run's current state. */
  describe(): Promise<Run> {
    return this.transport.callIdempotent((signal) => this.transport.api.getRun({ path: { run_id: this.id }, signal }));
  }

  /**
   * Waits until the run is terminal and returns its output. Survives server
   * restarts and network failures (retrying with back-off).
   *
   * Concurrent calls of one `Client` share a few long-poll requests (up to
   * 1000 runs each), so awaiting thousands of runs needs only a handful of
   * connections.
   *
   * @throws {RunFailedError} if the run failed (including `RunTimedOut` and `LeaseExpiredRepeatedly`).
   * @throws {RunCancelledError} if the run was cancelled.
   * @throws {WaitTimeoutError} if `timeout` elapsed first.
   */
  async result(options: ResultOptions = {}): Promise<Out> {
    const timeoutMs = options.timeout === undefined ? undefined : toMillis(options.timeout);
    // Also bounds retries while the server is unreachable.
    const expired = new AbortController();
    const cancelTimer =
      timeoutMs === undefined
        ? undefined
        : setLongTimeout(() => expired.abort(new WaitTimeoutError(this.id, timeoutMs)), timeoutMs);
    const stop = linkSignals(options.signal, expired.signal);
    try {
      const run = await this.waiter.wait(this.id, stop.signal);
      switch (run.status) {
        case 'completed':
          return run.output as Out;
        case 'cancelled':
          throw new RunCancelledError(this.id, run.error ?? { name: 'RunCancelled', message: 'cancelled' });
        default:
          throw new RunFailedError(this.id, run.error ?? { name: 'Error', message: 'run failed' });
      }
    } finally {
      cancelTimer?.();
      stop.dispose();
    }
  }

  /** Cancels the run (and its child runs). */
  cancel(reason?: string): Promise<Run> {
    return runsCancel(this.transport, this.id, reason);
  }

  /** Re-queues a failed or cancelled run; it resumes from its last completed step. */
  retry(): Promise<Run> {
    return runsRetry(this.transport, this.id);
  }

  /** Sends a signal to the run (see `ctx.waitForSignal`). */
  signal(name: string, payload?: unknown, options?: SignalOptions): Promise<SendSignalResponse> {
    return runsSignal(this.transport, this.id, name, payload, options);
  }
}

/** Run operations (`client.runs`). */
export class RunsApi {
  private readonly transport: Transport;

  /** Usually accessed as `client.runs`. */
  constructor(client: Client) {
    this.transport = client.transport;
  }

  /** Fetches a run including input and output. */
  get(runId: string): Promise<Run> {
    return this.transport.callIdempotent((signal) => this.transport.api.getRun({ path: { run_id: runId }, signal }));
  }

  /** Fetches a run without its input and output, which can be large: cheap to poll for its state. */
  summary(runId: string): Promise<RunSummary> {
    return this.transport.callIdempotent((signal) =>
      this.transport.api.getRunSummary({ path: { run_id: runId }, signal }),
    );
  }

  /**
   * Fetches one page of runs, newest first.
   *
   * @throws {RangeError} if `status` is an empty array.
   */
  list(options: ListRunsOptions = {}): Promise<RunList> {
    const status = options.status === undefined ? undefined : statusList(options.status);
    const query: NonNullable<ListRunsData['query']> = {
      ...(status === undefined ? {} : { status }),
      ...(options.workflow === undefined ? {} : { workflow: options.workflow }),
      ...(options.queue === undefined ? {} : { queue: options.queue }),
      ...(options.scheduleId === undefined ? {} : { schedule_id: options.scheduleId }),
      ...(options.parentRunId === undefined ? {} : { parent_run_id: options.parentRunId }),
      ...(options.limit === undefined ? {} : { limit: options.limit }),
      ...(options.cursor === undefined ? {} : { cursor: options.cursor }),
    };
    return this.transport.callIdempotent((signal) => this.transport.api.listRuns({ query, signal }));
  }

  /**
   * Iterates over all matching runs, newest first, fetching pages lazily.
   *
   * @example
   * for await (const run of client.runs.iterate({ status: 'failed' })) console.log(run.id);
   * for await (const run of client.runs.iterate({ status: ['pending', 'running', 'suspended'] })) console.log(run.id);
   */
  async *iterate(filter: ListRunsFilter & { pageSize?: number } = {}): AsyncGenerator<RunSummary, void, undefined> {
    const { pageSize, ...rest } = filter;
    let cursor: string | undefined;
    do {
      const page = await this.list({
        ...rest,
        ...(pageSize === undefined ? {} : { limit: pageSize }),
        ...(cursor === undefined ? {} : { cursor }),
      });
      yield* page.items;
      cursor = page.next_cursor ?? undefined;
    } while (cursor !== undefined);
  }

  /** Cancels a run and its non-terminal children. Idempotent. */
  cancel(runId: string, reason?: string): Promise<Run> {
    return runsCancel(this.transport, runId, reason);
  }

  /** Re-queues a failed or cancelled run; completed steps are kept. */
  retry(runId: string): Promise<Run> {
    return runsRetry(this.transport, runId);
  }

  /** Sends a signal to a run. */
  signal(runId: string, name: string, payload?: unknown, options?: SignalOptions): Promise<SendSignalResponse> {
    return runsSignal(this.transport, runId, name, payload, options);
  }

  /**
   * One long-poll: waits up to `timeout` (max 60 s, default 30 s) for the run
   * to become terminal and returns it either way. See `RunHandle.result()`.
   */
  wait(runId: string, options: { timeout?: Duration; signal?: AbortSignal } = {}): Promise<Run> {
    const waitMs = Math.min(toMillis(options.timeout ?? '30s'), MAX_WAIT_MS);
    return this.transport.callIdempotent(
      (signal) => this.transport.api.waitRun({ path: { run_id: runId }, query: { timeout_ms: waitMs }, signal }),
      { signal: options.signal, timeoutMs: waitMs + LONG_POLL_MARGIN_MS },
    );
  }

  /**
   * All steps of a run in creation order. With `afterSeq`, only the steps
   * resolved after the step with that `seq` (`Step.seq`), in `seq` order:
   * pass the highest `seq` seen so far to read just what completed, failed
   * or timed out since (open steps have no `seq` and are left out). With
   * `status`, only the steps in those statuses.
   *
   * @throws {RangeError} if `status` is an empty array.
   */
  async steps(runId: string, options: ListStepsOptions = {}): Promise<Step[]> {
    const status = options.status === undefined ? undefined : nonEmpty(options.status, 'step status');
    const query = {
      ...(options.afterSeq === undefined ? {} : { after_seq: options.afterSeq }),
      ...(status === undefined ? {} : { status }),
    };
    const list = await this.transport.callIdempotent((signal) =>
      this.transport.api.listRunSteps({
        path: { run_id: runId },
        ...(Object.keys(query).length === 0 ? {} : { query }),
        signal,
      }),
    );
    return list.items;
  }

  /** One page of a run's history, oldest first. */
  events(runId: string, options: { after?: number; limit?: number } = {}): Promise<EventList> {
    return this.transport.callIdempotent((signal) =>
      this.transport.api.listRunEvents({
        path: { run_id: runId },
        query: {
          ...(options.after === undefined ? {} : { after: options.after }),
          ...(options.limit === undefined ? {} : { limit: options.limit }),
        },
        signal,
      }),
    );
  }

  /** Permanently deletes a terminal run with its steps and history. */
  async delete(runId: string): Promise<void> {
    await this.transport.callIdempotent((signal) => this.transport.api.deleteRun({ path: { run_id: runId }, signal }));
  }
}

/** Schedule operations (`client.schedules`). */
export class SchedulesApi {
  private readonly client: Client;
  private readonly transport: Transport;

  /** Usually accessed as `client.schedules`. */
  constructor(client: Client) {
    this.client = client;
    this.transport = client.transport;
  }

  /**
   * Creates or updates a schedule. Re-submitting an unchanged definition keeps
   * its next fire time, so this is safe to call on every start-up.
   */
  upsert<W extends AnyWorkflow | string>(id: string, options: ScheduleOptions<W>): Promise<Schedule> {
    const body = scheduleRequest(options);
    return this.transport.callIdempotent((signal) =>
      this.transport.api.upsertSchedule({ path: { schedule_id: id }, body, signal }),
    );
  }

  /** Fetches a schedule, including its next fire time. */
  get(id: string): Promise<Schedule> {
    return this.transport.callIdempotent((signal) =>
      this.transport.api.getSchedule({ path: { schedule_id: id }, signal }),
    );
  }

  /** All schedules ordered by id. */
  async list(): Promise<Schedule[]> {
    const list = await this.transport.callIdempotent((signal) => this.transport.api.listSchedules({ signal }));
    return list.items;
  }

  /** Deletes a schedule; runs it already started are not affected. */
  async delete(id: string): Promise<void> {
    await this.transport.callIdempotent((signal) =>
      this.transport.api.deleteSchedule({ path: { schedule_id: id }, signal }),
    );
  }

  /** Stops firing until resumed, optionally recording why (`Schedule.paused_reason`). Idempotent. */
  pause(id: string, options: PauseScheduleOptions = {}): Promise<Schedule> {
    return this.transport.callIdempotent((signal) =>
      this.transport.api.pauseSchedule({
        path: { schedule_id: id },
        body: options.reason === undefined ? {} : { reason: options.reason },
        signal,
      }),
    );
  }

  /** Resumes a paused schedule (missed occurrences are not caught up). Idempotent. */
  resume(id: string): Promise<Schedule> {
    return this.transport.callIdempotent((signal) =>
      this.transport.api.resumeSchedule({ path: { schedule_id: id }, signal }),
    );
  }

  /** Starts a run from the schedule right now, ignoring cron, pause and overlap policy. */
  async trigger<Out = unknown>(id: string): Promise<RunHandle<Out>> {
    const response = await this.transport.call((signal) =>
      this.transport.api.triggerSchedule({ path: { schedule_id: id }, signal }),
    );
    return new RunHandle<Out>(this.client, response.run.id, response.created);
  }
}

/**
 * Waits for one run with `waitRun` long-polls until it is terminal (for
 * servers without `waitRuns`), retrying transient failures.
 */
async function waitForRun(transport: Transport, runId: string, signal: AbortSignal): Promise<Run> {
  let earlyReturns = 0;
  for (;;) {
    const startedAt = Date.now();
    const run = await retryTransient(
      () =>
        transport.call(
          (s) => transport.api.waitRun({ path: { run_id: runId }, query: { timeout_ms: MAX_WAIT_MS }, signal: s }),
          { signal, timeoutMs: MAX_WAIT_MS + LONG_POLL_MARGIN_MS },
        ),
      { signal, what: 'waitRun' },
    );
    if (run.status === 'completed' || run.status === 'failed' || run.status === 'cancelled') {
      return run;
    }
    // The server answers early while it shuts down; do not spin.
    if (Date.now() - startedAt < MAX_WAIT_MS / 2) {
      earlyReturns++;
      await sleep(backoffMs(TRANSIENT_BACKOFF, earlyReturns), signal);
    } else {
      earlyReturns = 0;
    }
  }
}

/**
 * Reads the auth token from `CHIBITEMPO_AUTH_TOKEN_FILE`, if set.
 *
 * @throws {Error} if the file cannot be read or is empty.
 */
function readTokenFile(path: string | undefined): string | undefined {
  if (path === undefined || path === '') {
    return undefined;
  }
  let token: string;
  try {
    token = readFileSync(path, 'utf8').trim();
  } catch (err) {
    throw new Error(
      `cannot read the auth token from CHIBITEMPO_AUTH_TOKEN_FILE (${path}): ${err instanceof Error ? err.message : String(err)}`,
      { cause: err },
    );
  }
  if (token === '') {
    throw new Error(`the auth token file CHIBITEMPO_AUTH_TOKEN_FILE (${path}) is empty`);
  }
  return token;
}

/** Builds the `upsertSchedule` request body. */
export function scheduleRequest(
  options: ScheduleOptionFields & { workflow: AnyWorkflow | string; input?: unknown },
): UpsertScheduleRequest {
  const definition = typeof options.workflow === 'string' ? undefined : options.workflow;
  const workflow = typeof options.workflow === 'string' ? options.workflow : options.workflow.name;
  const queue = options.queue ?? definition?.queue;
  const timeout = options.timeout ?? definition?.timeout;
  return {
    workflow,
    cron: options.cron,
    ...(options.timezone === undefined ? {} : { timezone: options.timezone }),
    ...(queue === undefined ? {} : { queue }),
    ...(options.input === undefined
      ? {}
      : { input: toJsonValue(options.input, `input of schedule for "${workflow}"`) }),
    ...(timeout === undefined ? {} : { timeout_ms: Math.max(1, toMillis(timeout)) }),
    ...(options.metadata === undefined ? {} : { metadata: toJsonValue(options.metadata, 'schedule metadata') }),
    ...(options.overlapPolicy === undefined ? {} : { overlap_policy: options.overlapPolicy }),
    ...(options.catchupWindow === undefined ? {} : { catchup_window_ms: toMillis(options.catchupWindow) }),
    ...(options.paused === undefined ? {} : { paused: options.paused }),
  };
}

/** The `status` query parameter of `listRuns`: one or more statuses, sent comma-separated. */
function statusList(status: RunStatus | readonly RunStatus[]): RunStatus[] {
  return nonEmpty(status, 'run status');
}

/** A `status` query parameter: one or more values, sent comma-separated. */
function nonEmpty<T extends string>(status: T | readonly T[], what: string): T[] {
  const list = typeof status === 'string' ? [status as T] : [...(status as readonly T[])];
  if (list.length === 0) {
    throw new RangeError(`status must name at least one ${what}`);
  }
  return list;
}

function runsCancel(transport: Transport, runId: string, reason: string | undefined): Promise<Run> {
  return transport.callIdempotent((signal) =>
    transport.api.cancelRun({
      path: { run_id: runId },
      body: reason === undefined ? {} : { reason },
      signal,
    }),
  );
}

function runsRetry(transport: Transport, runId: string): Promise<Run> {
  return transport.call((signal) => transport.api.retryRun({ path: { run_id: runId }, signal }));
}

function runsSignal(
  transport: Transport,
  runId: string,
  name: string,
  payload: unknown,
  options: SignalOptions | undefined,
): Promise<SendSignalResponse> {
  validateName('signal name', name);
  const body = {
    name,
    ...(payload === undefined ? {} : { payload: toJsonValue(payload, `payload of signal "${name}"`) }),
    ...(options?.idempotencyKey === undefined ? {} : { idempotency_key: options.idempotencyKey }),
  };
  const request = (signal: AbortSignal) => transport.api.sendSignal({ path: { run_id: runId }, body, signal });
  // Only a signal with an idempotency key is safe to send twice.
  return options?.idempotencyKey === undefined ? transport.call(request) : transport.callIdempotent(request);
}
