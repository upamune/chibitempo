/**
 * An in-memory implementation of the Pulse HTTP API, exposed as a
 * `fetch` function. It follows the operation semantics of docs/DESIGN.md §4
 * closely enough to exercise the SDK's client, worker and executor without a
 * real server, and supports fault injection.
 */

import type {
  ErrorInfo,
  Run,
  RunStatus,
  Schedule,
  Step,
  StepKind,
  StepStatus,
  Task,
  UpsertScheduleRequest,
} from '../../src/gen/types.gen.js';
import { hasControlChars } from '../../src/workflow.js';

type Json = unknown;

interface FakeRun {
  id: string;
  workflow: string;
  queue: string;
  status: RunStatus;
  input: Json;
  output: Json;
  error: ErrorInfo | null;
  metadata: Json;
  idempotency_key: string | null;
  parent_run_id: string | null;
  parent_step_key: string | null;
  schedule_id: string | null;
  attempt: number;
  wake_at: number | null;
  wake_pending: boolean;
  timeout_ms: number | null;
  deadline_at: number | null;
  lease_id: string | null;
  lease_ms: number | null;
  lease_expires_at: number | null;
  worker_id: string | null;
  created_at: number;
  updated_at: number;
  started_at: number | null;
  completed_at: number | null;
  /** Last step resolution number handed out (`runs.step_seq`). */
  step_seq: number;
}

interface FakeStep {
  key: string;
  kind: StepKind;
  status: StepStatus;
  attempts: number;
  output: Json;
  error: ErrorInfo | null;
  wake_at: number | null;
  signal: string | null;
  child_run_id: string | null;
  created_at: number;
  updated_at: number;
  completed_at: number | null;
  seq: number | null;
}

interface FakeSignal {
  id: number;
  run_id: string;
  name: string;
  payload: Json;
  idempotency_key: string | null;
  consumed_by_step: string | null;
}

/** A recorded API call. */
export interface FakeCall {
  readonly op: string;
  readonly runId: string | undefined;
  readonly body: Record<string, unknown> | undefined;
}

/** How an injected fault manifests. */
export type Fault =
  /** fetch rejects before the server processes the request. */
  | 'network'
  /** The server processes the request, then the response is lost. */
  | 'network-after'
  /**
   * The server processes the request and the response headers arrive, then
   * the connection breaks while the body is read (e.g. a restart mid-body).
   */
  | 'truncated'
  /** HTTP 503 without processing. */
  | 503
  /** HTTP 507 `insufficient_storage` without processing (the server's disk is nearly full). */
  | 507
  /** HTTP 500 without processing. */
  | 500
  /** HTTP 405 without processing (a server that predates the operation). */
  | 405;

class HttpError extends Error {
  constructor(
    readonly status: number,
    readonly code: string,
    detail: string,
    /** Problem extension member `run_id`, if any. */
    readonly runId?: string,
  ) {
    super(detail);
  }
}

const TERMINAL: ReadonlySet<RunStatus> = new Set(['completed', 'failed', 'cancelled']);
const STATUSES: ReadonlySet<string> = new Set(['pending', 'running', 'suspended', ...TERMINAL]);
const RESOLVED: ReadonlySet<StepStatus> = new Set(['completed', 'failed', 'timed_out']);

/** The fake server. Use {@link FakeServer.fetch} as the client's `fetch`. */
export class FakeServer {
  readonly runs = new Map<string, FakeRun>();
  readonly steps = new Map<string, FakeStep[]>();
  readonly signals: FakeSignal[] = [];
  readonly schedules = new Map<string, Schedule>();
  readonly calls: FakeCall[] = [];
  /** Worker ids seen by poll / heartbeat. */
  readonly workers = new Set<string>();
  /** Paths of requests the client aborted before receiving the response. */
  readonly abortedRequests: string[] = [];
  /**
   * Time a response spends "on the wire" after the server produced it. A
   * request aborted during that time loses its response while the server
   * keeps its effects, exactly like a real server (e.g. claimed runs stay
   * leased until the lease expires).
   */
  responseLatencyMs = 0;
  /** Request bodies larger than this are rejected with `413 payload_too_large` (like `--max-body-bytes`). */
  maxBodyBytes = Number.POSITIVE_INFINITY;
  /**
   * Run ids that `waitRuns` rejects with `400 invalid_request` (failing the
   * whole request), besides those the real server rejects: ids that are not
   * 1-128 characters, contain control characters or are not well-formed
   * UTF-16 (the real server cannot parse such a body).
   */
  rejectRunId: (id: string) => boolean = () => false;
  /** Requests being handled right now, per operation. */
  readonly active = new Map<string, number>();
  /** The most requests of one operation handled at the same time. */
  readonly maxActive = new Map<string, number>();
  /**
   * Added to the time the fake records on steps (`created_at`, `updated_at`,
   * `completed_at`); set it to a negative value to simulate a server clock
   * that steps backwards.
   */
  stepClockOffsetMs = 0;
  /**
   * `completeStep` is rejected with `413 payload_too_large` when it would grow
   * the run's step history beyond this (like `--max-history-bytes`).
   */
  maxHistoryBytes = Number.POSITIVE_INFINITY;
  /** `Retry-After` header of injected 503 / 507 faults (none if `undefined`). */
  faultRetryAfter: string | undefined = undefined;
  /**
   * Expired leases are reclaimed on every request, like the server's timer
   * would. Set to `false` to model the time between a lease's expiry and the
   * timer's next pass, during which the server still accepts the lease.
   */
  reapLeases = true;
  private readonly faults: Array<{ op: string; fault: Fault; remaining: number }> = [];
  private readonly listeners = new Set<() => void>();
  private seq = 0;
  private signalSeq = 0;
  private closed = false;

  /** A `fetch` implementation backed by this fake. */
  readonly fetch: typeof fetch = (input, init) => {
    const request = input instanceof Request ? input : new Request(input, init);
    const signal = request.signal;
    if (signal.aborted) {
      return Promise.reject(signal.reason);
    }
    // Like a real fetch: reject as soon as the request is aborted.
    return new Promise<Response>((resolve, reject) => {
      const onAbort = (): void => {
        this.abortedRequests.push(new URL(request.url).pathname);
        reject(signal.reason);
      };
      signal.addEventListener('abort', onAbort, { once: true });
      this.handle(request)
        .then(resolve, reject)
        .finally(() => signal.removeEventListener('abort', onAbort));
    });
  };

  /** Makes the next `count` calls of `op` (an operationId such as `completeStep`) fail. */
  inject(op: string, fault: Fault, count = 1): void {
    this.faults.push({ op, fault, remaining: count });
  }

  /** Recorded calls of one operation. */
  callsOf(op: string): FakeCall[] {
    return this.calls.filter((c) => c.op === op);
  }

  /** Stops long-polls (they return empty / current state immediately). */
  close(): void {
    this.closed = true;
    this.notify();
  }

  // ---------------------------------------------------------------------------
  // Direct state manipulation for tests
  // ---------------------------------------------------------------------------

  /** Starts a run directly (like `POST /v1/runs`). */
  startRun(workflow: string, input?: Json, extra: Partial<FakeRun> = {}): FakeRun {
    const now = Date.now();
    const run: FakeRun = {
      id: this.nextId(),
      workflow,
      queue: 'default',
      status: 'pending',
      input: input === undefined ? null : input,
      output: null,
      error: null,
      metadata: null,
      idempotency_key: null,
      parent_run_id: null,
      parent_step_key: null,
      schedule_id: null,
      attempt: 0,
      wake_at: now,
      wake_pending: false,
      timeout_ms: null,
      deadline_at: null,
      lease_id: null,
      lease_ms: null,
      lease_expires_at: null,
      worker_id: null,
      created_at: now,
      updated_at: now,
      started_at: null,
      completed_at: null,
      step_seq: 0,
      ...extra,
    };
    this.runs.set(run.id, run);
    this.steps.set(run.id, []);
    this.notify();
    return run;
  }

  /** Records a step as completed directly (simulates another execution winning). */
  completeStepDirect(runId: string, key: string, output: Json): void {
    const steps = this.stepsOf(runId);
    const existing = steps.find((s) => s.key === key);
    if (existing) {
      this.resolve(runId, existing, { status: 'completed', output, attempts: existing.attempts + 1 });
    } else {
      steps.push(this.resolve(runId, this.newStep(key, 'run', 'completed'), { attempts: 1, output }));
    }
  }

  /**
   * Inserts a recorded step directly. A resolved step without an explicit
   * `seq` takes the run's next one.
   */
  addStep(runId: string, step: Partial<FakeStep> & Pick<FakeStep, 'key' | 'kind' | 'status'>): void {
    const created = { ...this.newStep(step.key, step.kind, step.status), ...step };
    const run = this.runs.get(runId);
    if (created.seq === null && RESOLVED.has(created.status)) {
      created.seq = run ? ++run.step_seq : null;
    } else if (run && created.seq !== null) {
      run.step_seq = Math.max(run.step_seq, created.seq);
    }
    this.stepsOf(runId).push(created);
  }

  /** Resolves when `predicate` holds (checked after every state change and every 10 ms). */
  /** Wakes long-polls at once after a test changed runs directly. */
  notifyChange(): void {
    this.notify();
  }

  async until(predicate: () => boolean, timeoutMs = 5_000): Promise<void> {
    const deadline = Date.now() + timeoutMs;
    while (!predicate()) {
      if (Date.now() > deadline) {
        throw new Error('FakeServer.until: timed out');
      }
      await this.waitForChange(10);
    }
  }

  run(id: string): FakeRun {
    const run = this.runs.get(id);
    if (!run) {
      throw new Error(`no run ${id}`);
    }
    return run;
  }

  stepsOf(runId: string): FakeStep[] {
    let steps = this.steps.get(runId);
    if (!steps) {
      steps = [];
      this.steps.set(runId, steps);
    }
    return steps;
  }

  // ---------------------------------------------------------------------------
  // HTTP handling
  // ---------------------------------------------------------------------------

  private async handle(request: Request): Promise<Response> {
    const url = new URL(request.url);
    const text = request.method === 'GET' || request.method === 'DELETE' ? '' : await request.text();
    const body = text ? (JSON.parse(text) as Record<string, unknown>) : undefined;
    const route = this.route(request.method, url.pathname);
    if (!route) {
      return problem(404, 'not_found', 'no such endpoint');
    }
    this.calls.push({ op: route.op, runId: route.runId, body });
    if (Buffer.byteLength(text) > this.maxBodyBytes) {
      return problem(413, 'payload_too_large', `request body exceeds ${this.maxBodyBytes} bytes`);
    }
    const fault = this.takeFault(route.op);
    if (fault === 'network') {
      throw new TypeError('fetch failed', { cause: new Error('connect ECONNREFUSED') });
    }
    if (fault === 503 || fault === 500 || fault === 507) {
      const code = fault === 503 ? 'unavailable' : fault === 507 ? 'insufficient_storage' : 'internal';
      const headers: Record<string, string> =
        fault !== 500 && this.faultRetryAfter !== undefined ? { 'retry-after': this.faultRetryAfter } : {};
      return problem(fault, code, 'injected fault', undefined, headers);
    }
    if (fault === 405) {
      return problem(405, 'method_not_allowed', `method ${request.method} is not allowed on this endpoint`);
    }
    this.reap();
    const active = (this.active.get(route.op) ?? 0) + 1;
    this.active.set(route.op, active);
    this.maxActive.set(route.op, Math.max(active, this.maxActive.get(route.op) ?? 0));
    try {
      const result = await route.handler(body ?? {}, url.searchParams, request.signal);
      if (this.responseLatencyMs > 0) {
        await new Promise((resolve) => setTimeout(resolve, this.responseLatencyMs));
      }
      if (fault === 'network-after') {
        throw new TypeError('fetch failed', { cause: new Error('socket hang up') });
      }
      if (result.status === 204) {
        return new Response(null, { status: 204 });
      }
      if (fault === 'truncated') {
        const bytes = new TextEncoder().encode(JSON.stringify(result.body));
        const stream = new ReadableStream<Uint8Array>({
          start(controller) {
            controller.enqueue(bytes.slice(0, Math.min(10, bytes.length - 1)));
            controller.error(new TypeError('terminated', { cause: new Error('other side closed') }));
          },
        });
        return new Response(stream, { status: result.status, headers: { 'content-type': 'application/json' } });
      }
      return new Response(JSON.stringify(result.body), {
        status: result.status,
        headers: { 'content-type': 'application/json' },
      });
    } catch (err) {
      if (err instanceof HttpError) {
        return problem(err.status, err.code, err.message, err.runId);
      }
      throw err;
    } finally {
      this.active.set(route.op, (this.active.get(route.op) ?? 1) - 1);
    }
  }

  private route(
    method: string,
    path: string,
  ):
    | {
        op: string;
        runId?: string;
        handler: (
          body: Record<string, unknown>,
          query: URLSearchParams,
          signal: AbortSignal,
        ) => Promise<{ status: number; body?: unknown }> | { status: number; body?: unknown };
      }
    | undefined {
    const parts = path.split('/').filter(Boolean).map(decodeURIComponent);
    if (parts[0] !== 'v1') {
      return undefined;
    }
    const [, a, id, b, c] = parts;
    if (a === 'runs' && id === undefined) {
      if (method === 'POST') return { op: 'startRun', handler: (body) => this.opStartRun(body) };
      if (method === 'GET') return { op: 'listRuns', handler: (_, q) => this.opListRuns(q) };
    }
    if (a === 'runs' && id === 'wait' && b === undefined && method === 'POST') {
      return { op: 'waitRuns', handler: (body, _, s) => this.opWaitRuns(body, s) };
    }
    if (a === 'runs' && id !== undefined) {
      const runId = id;
      if (b === undefined && method === 'GET')
        return { op: 'getRun', runId, handler: () => ok(this.toRun(this.mustRun(runId))) };
      if (b === undefined && method === 'DELETE')
        return { op: 'deleteRun', runId, handler: () => this.opDeleteRun(runId) };
      if (b === 'steps' && c === undefined) {
        return {
          op: 'listRunSteps',
          runId,
          handler: (_, q) => {
            let steps = this.stepsOf(this.mustRun(runId).id);
            const status = q.get('status');
            if (status !== null) {
              const wanted = status.split(',');
              steps = steps.filter((s) => wanted.includes(s.status));
            }
            const after = q.get('after_seq');
            if (after === null) {
              return ok({ items: steps.map(toStep) });
            }
            const afterSeq = Number(after);
            if (!Number.isInteger(afterSeq) || afterSeq < 0) {
              throw new HttpError(400, 'invalid_request', 'after_seq must be a non-negative integer');
            }
            const later = steps.filter((s): s is FakeStep & { seq: number } => s.seq !== null && s.seq > afterSeq);
            return ok({ items: later.sort((x, y) => x.seq - y.seq).map(toStep) });
          },
        };
      }
      if (b === 'summary' && method === 'GET') {
        return {
          op: 'getRunSummary',
          runId,
          handler: () => {
            const { input: _input, output: _output, ...summary } = this.toRun(this.mustRun(runId));
            return ok(summary);
          },
        };
      }
      if (b === 'events') return { op: 'listRunEvents', runId, handler: () => ok({ items: [], next_after: null }) };
      if (b === 'cancel') return { op: 'cancelRun', runId, handler: (body) => this.opCancel(runId, body) };
      if (b === 'retry') return { op: 'retryRun', runId, handler: () => this.opRetry(runId) };
      if (b === 'signals') return { op: 'sendSignal', runId, handler: (body) => this.opSignal(runId, body) };
      if (b === 'wait') return { op: 'waitRun', runId, handler: (_, q, s) => this.opWait(runId, q, s) };
      if (b === 'steps' && c === 'complete')
        return { op: 'completeStep', runId, handler: (body) => this.opCompleteStep(runId, body) };
      if (b === 'steps' && c === 'fail')
        return { op: 'failStep', runId, handler: (body) => this.opFailStep(runId, body) };
      if (b === 'steps' && c === 'sleep')
        return { op: 'sleepStep', runId, handler: (body) => this.opSleep(runId, body) };
      if (b === 'steps' && c === 'wait-signal')
        return { op: 'waitSignalStep', runId, handler: (body) => this.opWaitSignal(runId, body) };
      if (b === 'steps' && c === 'invoke')
        return { op: 'invokeStep', runId, handler: (body) => this.opInvoke(runId, body) };
      if (b === 'suspend') return { op: 'suspendRun', runId, handler: (body) => this.opSuspend(runId, body) };
      if (b === 'complete') return { op: 'completeRun', runId, handler: (body) => this.opCompleteRun(runId, body) };
      if (b === 'fail') return { op: 'failRun', runId, handler: (body) => this.opFailRun(runId, body) };
      if (b === 'release') return { op: 'releaseRun', runId, handler: (body) => this.opRelease(runId, body) };
    }
    if (a === 'worker' && id === 'poll') return { op: 'pollTasks', handler: (body, _, s) => this.opPoll(body, s) };
    if (a === 'worker' && id === 'heartbeat') return { op: 'heartbeat', handler: (body) => this.opHeartbeat(body) };
    if (a === 'worker' && id === 'deregister') {
      return { op: 'deregisterWorker', handler: (body) => this.opDeregister(body) };
    }
    if (a === 'schedules' && id === undefined) {
      return { op: 'listSchedules', handler: () => ok({ items: [...this.schedules.values()] }) };
    }
    if (a === 'schedules' && id !== undefined) {
      const sid = id;
      if (b === undefined && method === 'PUT')
        return { op: 'upsertSchedule', handler: (body) => this.opUpsertSchedule(sid, body) };
      if (b === undefined && method === 'GET') return { op: 'getSchedule', handler: () => ok(this.mustSchedule(sid)) };
      if (b === undefined && method === 'DELETE') {
        return {
          op: 'deleteSchedule',
          handler: () => {
            this.mustSchedule(sid);
            this.schedules.delete(sid);
            return { status: 204 };
          },
        };
      }
      if (b === 'pause') {
        return {
          op: 'pauseSchedule',
          handler: (body) => {
            const s = this.mustSchedule(sid);
            const reason = (body['reason'] as string | null | undefined) ?? null;
            return ok(Object.assign(s, { paused: true, paused_reason: reason ?? (s.paused ? s.paused_reason : null) }));
          },
        };
      }
      if (b === 'resume') {
        return {
          op: 'resumeSchedule',
          handler: () => ok(Object.assign(this.mustSchedule(sid), { paused: false, paused_reason: null })),
        };
      }
      if (b === 'trigger') {
        return {
          op: 'triggerSchedule',
          handler: () => {
            const s = this.mustSchedule(sid);
            const run = this.startRun(s.workflow, s.input, { queue: s.queue, schedule_id: sid });
            s.last_run_id = run.id;
            return { status: 201, body: { run: this.toRun(run), created: true } };
          },
        };
      }
    }
    if (a === 'workers') return { op: 'listWorkers', handler: () => ok({ items: [] }) };
    if (a === 'stats') return { op: 'getStats', handler: () => ok({ version: 'fake' }) };
    return undefined;
  }

  // ----- client operations ---------------------------------------------------

  private opStartRun(body: Record<string, unknown>): { status: number; body: unknown } {
    const key = body['idempotency_key'] as string | undefined;
    if (key !== undefined) {
      const existing = [...this.runs.values()].find((r) => r.idempotency_key === key);
      if (existing) {
        if (existing.workflow !== body['workflow']) {
          throw new HttpError(
            409,
            'idempotency_conflict',
            `idempotency key ${JSON.stringify(key)} is already used by run ${existing.id} of workflow ${JSON.stringify(existing.workflow)}`,
            existing.id,
          );
        }
        return { status: 200, body: { run: this.toRun(existing), created: false } };
      }
    }
    if (body['start_at'] != null && body['delay_ms'] != null) {
      throw new HttpError(400, 'invalid_request', 'start_at and delay_ms are mutually exclusive');
    }
    const now = Date.now();
    const wakeAt =
      body['start_at'] != null
        ? Math.max(now, Date.parse(body['start_at'] as string))
        : now + ((body['delay_ms'] as number | undefined) ?? 0);
    const timeout = (body['timeout_ms'] as number | undefined) ?? null;
    const run = this.startRun(body['workflow'] as string, body['input'], {
      queue: (body['queue'] as string | undefined) ?? 'default',
      idempotency_key: key ?? null,
      metadata: body['metadata'] ?? null,
      wake_at: wakeAt,
      timeout_ms: timeout,
      deadline_at: timeout === null ? null : wakeAt + timeout,
    });
    return { status: 201, body: { run: this.toRun(run), created: true } };
  }

  private opListRuns(query: URLSearchParams): { status: number; body: unknown } {
    const limit = Number(query.get('limit') ?? 50);
    const cursor = query.get('cursor');
    // One status or several, comma-separated (like the real server).
    const statuses = query.get('status')?.split(',');
    if (statuses?.some((s) => !STATUSES.has(s))) {
      throw new HttpError(400, 'invalid_request', `unknown status in ${query.get('status')}`);
    }
    const filters: Array<[string, (r: FakeRun) => unknown]> = [
      ['workflow', (r) => r.workflow],
      ['queue', (r) => r.queue],
      ['schedule_id', (r) => r.schedule_id],
      ['parent_run_id', (r) => r.parent_run_id],
    ];
    const items = [...this.runs.values()]
      .filter((r) => statuses === undefined || statuses.includes(r.status))
      .filter((r) => filters.every(([name, field]) => query.get(name) === null || field(r) === query.get(name)))
      .sort((x, y) => (x.id < y.id ? 1 : -1))
      .filter((r) => (cursor ? r.id < cursor : true));
    const page = items.slice(0, limit);
    return ok({
      items: page.map((r) => this.toSummary(r)),
      next_cursor: items.length > limit ? (page[page.length - 1]?.id ?? null) : null,
    });
  }

  private opDeleteRun(runId: string): { status: number } {
    const run = this.mustRun(runId);
    if (!TERMINAL.has(run.status)) {
      throw new HttpError(409, 'invalid_state', 'run is not terminal');
    }
    this.runs.delete(runId);
    this.steps.delete(runId);
    return { status: 204 };
  }

  private opCancel(runId: string, body: Record<string, unknown>): { status: number; body: unknown } {
    const run = this.mustRun(runId);
    if (run.status === 'cancelled') {
      return ok(this.toRun(run));
    }
    if (TERMINAL.has(run.status)) {
      throw new HttpError(409, 'invalid_state', `run is ${run.status}`);
    }
    this.cancelTree(run, (body['reason'] as string | undefined) ?? 'cancelled');
    this.notify();
    return ok(this.toRun(run));
  }

  private opRetry(runId: string): { status: number; body: unknown } {
    const run = this.mustRun(runId);
    if (run.status !== 'failed' && run.status !== 'cancelled') {
      throw new HttpError(409, 'invalid_state', `run is ${run.status}`);
    }
    const kept = this.stepsOf(runId).filter((s) => s.status !== 'failed');
    this.steps.set(runId, kept);
    // Close the gaps in `seq`, keeping the order (like the real server).
    const resolved = kept.filter((s) => s.seq !== null).sort((x, y) => (x.seq ?? 0) - (y.seq ?? 0));
    resolved.forEach((s, i) => {
      s.seq = i + 1;
    });
    run.step_seq = resolved.length;
    const now = Date.now();
    Object.assign(run, {
      status: 'pending',
      wake_at: now,
      output: null,
      error: null,
      completed_at: null,
      deadline_at: run.timeout_ms === null ? null : now + run.timeout_ms,
      updated_at: now,
    });
    this.notify();
    return ok(this.toRun(run));
  }

  private opSignal(runId: string, body: Record<string, unknown>): { status: number; body: unknown } {
    const run = this.mustRun(runId);
    // A delivered key answers before the state check (also on a finished run).
    const key = (body['idempotency_key'] as string | undefined) ?? null;
    const dup = key === null ? undefined : this.signals.find((s) => s.run_id === runId && s.idempotency_key === key);
    if (dup && dup.name !== body['name']) {
      throw new HttpError(
        409,
        'idempotency_conflict',
        `idempotency key "${key}" was already used for signal "${dup.name}"`,
      );
    }
    if (dup) {
      return { status: 200, body: { signal_id: dup.id, delivered_to_step: dup.consumed_by_step, duplicate: true } };
    }
    if (TERMINAL.has(run.status)) {
      throw new HttpError(409, 'invalid_state', `run is ${run.status}`);
    }
    const name = body['name'] as string;
    const payload = body['payload'] ?? null;
    const waiting = this.stepsOf(runId).find((s) => s.kind === 'signal' && s.status === 'waiting' && s.signal === name);
    const signal: FakeSignal = {
      id: ++this.signalSeq,
      run_id: runId,
      name,
      payload,
      idempotency_key: key,
      consumed_by_step: waiting?.key ?? null,
    };
    this.signals.push(signal);
    if (waiting) {
      this.resolve(runId, waiting, { status: 'completed', output: payload });
      this.wake(run);
    }
    this.notify();
    return { status: 202, body: { signal_id: signal.id, delivered_to_step: waiting?.key ?? null, duplicate: false } };
  }

  private async opWait(
    runId: string,
    query: URLSearchParams,
    signal: AbortSignal,
  ): Promise<{ status: number; body: unknown }> {
    const deadline = Date.now() + Math.min(Number(query.get('timeout_ms') ?? 30_000), 60_000);
    for (;;) {
      this.reap();
      const run = this.mustRun(runId);
      if (TERMINAL.has(run.status) || Date.now() >= deadline || this.closed) {
        return ok(this.toRun(run));
      }
      await this.waitForChange(Math.min(25, deadline - Date.now()), signal);
      if (signal.aborted) {
        throw signal.reason;
      }
    }
  }

  private async opWaitRuns(
    body: Record<string, unknown>,
    signal: AbortSignal,
  ): Promise<{ status: number; body: unknown }> {
    const ids = body['run_ids'];
    if (!Array.isArray(ids) || ids.length === 0 || ids.length > 1_000) {
      throw new HttpError(400, 'invalid_request', 'run_ids must list 1-1000 runs');
    }
    const timeout = (body['timeout_ms'] as number | undefined) ?? 30_000;
    if (timeout < 0 || timeout > 60_000) {
      throw new HttpError(400, 'invalid_request', 'timeout_ms must be between 0 and 60000');
    }
    for (const id of ids as string[]) {
      if (
        [...id].length === 0 ||
        [...id].length > 128 ||
        hasControlChars(id) ||
        /\p{Surrogate}/u.test(id) ||
        this.rejectRunId(id)
      ) {
        throw new HttpError(400, 'invalid_request', `invalid run id ${JSON.stringify(id)}`);
      }
    }
    const unique = [...new Set(ids as string[])];
    const deadline = Date.now() + timeout;
    for (;;) {
      this.reap();
      const runs: Run[] = [];
      const missing: string[] = [];
      for (const id of unique) {
        const run = this.runs.get(id);
        if (run === undefined) {
          missing.push(id);
        } else if (TERMINAL.has(run.status)) {
          runs.push(this.toRun(run));
        }
      }
      if (runs.length > 0 || missing.length > 0 || Date.now() >= deadline || this.closed) {
        return ok({ runs, missing });
      }
      await this.waitForChange(Math.min(25, deadline - Date.now()), signal);
      if (signal.aborted) {
        throw signal.reason;
      }
    }
  }

  // ----- worker operations ---------------------------------------------------

  private async opPoll(body: Record<string, unknown>, signal: AbortSignal): Promise<{ status: number; body: unknown }> {
    const workerId = body['worker_id'] as string;
    this.workers.add(workerId);
    const queue = (body['queue'] as string | undefined) ?? 'default';
    const workflows = body['workflows'] as Array<{ name: string; max_tasks?: number }>;
    const maxTasks = (body['max_tasks'] as number | undefined) ?? 1;
    const leaseMs = (body['lease_ms'] as number | undefined) ?? 30_000;
    const deadline = Date.now() + ((body['wait_ms'] as number | undefined) ?? 30_000);
    for (;;) {
      if (this.closed) {
        return ok({ tasks: [] });
      }
      this.reap();
      const tasks = this.claim(queue, workflows, maxTasks, leaseMs, workerId);
      if (signal.aborted) {
        // Lost response (DESIGN §4.2): hand the claimed runs back.
        for (const task of tasks) {
          Object.assign(this.run(task.run.id), { status: 'pending', wake_at: Date.now(), lease_id: null });
        }
        throw signal.reason;
      }
      if (tasks.length > 0 || Date.now() >= deadline) {
        return ok({ tasks });
      }
      await this.waitForChange(Math.min(25, deadline - Date.now()), signal);
      if (signal.aborted) {
        // The client went away: nothing was claimed in this iteration.
        throw signal.reason;
      }
    }
  }

  private claim(
    queue: string,
    workflows: Array<{ name: string; max_tasks?: number }>,
    maxTasks: number,
    leaseMs: number,
    workerId: string,
  ): Task[] {
    const now = Date.now();
    const limits = new Map(workflows.map((w) => [w.name, w.max_tasks ?? Number.POSITIVE_INFINITY]));
    const candidates = [...this.runs.values()]
      .filter((r) => r.queue === queue && r.wake_at !== null && r.wake_at <= now && limits.has(r.workflow))
      .sort((x, y) => (x.wake_at ?? 0) - (y.wake_at ?? 0) || (x.id < y.id ? -1 : 1));
    const tasks: Task[] = [];
    for (const run of candidates) {
      if (tasks.length >= maxTasks) {
        break;
      }
      const left = limits.get(run.workflow) ?? 0;
      if (left <= 0) {
        continue;
      }
      limits.set(run.workflow, left - 1);
      Object.assign(run, {
        status: 'running',
        wake_at: null,
        wake_pending: false,
        attempt: run.attempt + 1,
        lease_id: `lease-${++this.seq}`,
        lease_ms: leaseMs,
        lease_expires_at: now + leaseMs,
        worker_id: workerId,
        started_at: run.started_at ?? now,
        updated_at: now,
      });
      // Due timers resolve in (wake_at, creation) order.
      const due = this.stepsOf(run.id)
        .map((step, index) => ({ step, index }))
        .filter(
          ({ step }) =>
            step.status === 'waiting' &&
            (step.kind === 'sleep' || step.kind === 'signal') &&
            step.wake_at !== null &&
            step.wake_at <= now,
        )
        .sort((x, y) => (x.step.wake_at ?? 0) - (y.step.wake_at ?? 0) || x.index - y.index);
      for (const { step } of due) {
        this.resolve(run.id, step, { status: step.kind === 'sleep' ? 'completed' : 'timed_out' });
      }
      tasks.push({
        run: this.toRun(run),
        lease_id: run.lease_id as string,
        lease_expires_at: iso(run.lease_expires_at) as string,
        steps: this.stepsOf(run.id).map(toStep),
        server_time: iso(now) as string,
      });
    }
    return tasks;
  }

  private opHeartbeat(body: Record<string, unknown>): { status: number; body: unknown } {
    this.workers.add(body['worker_id'] as string);
    const leases = (body['leases'] as Array<{ run_id: string; lease_id: string }> | undefined) ?? [];
    return ok({
      leases: leases.map((l) => {
        const run = this.runs.get(l.run_id);
        if (run && run.status === 'running' && run.lease_id === l.lease_id) {
          this.extend(run);
          return { run_id: l.run_id, ok: true, lease_expires_at: iso(run.lease_expires_at), run_status: run.status };
        }
        return { run_id: l.run_id, ok: false, lease_expires_at: null, run_status: run?.status ?? null };
      }),
    });
  }

  private opDeregister(body: Record<string, unknown>): { status: number; body: unknown } {
    const workerId = body['worker_id'] as string;
    this.workers.delete(workerId);
    const released: string[] = [];
    const now = Date.now();
    for (const run of this.runs.values()) {
      if (run.status === 'running' && run.worker_id === workerId) {
        Object.assign(run, {
          status: 'pending',
          wake_at: now,
          wake_pending: false,
          lease_id: null,
          lease_ms: null,
          lease_expires_at: null,
          updated_at: now,
        });
        released.push(run.id);
      }
    }
    this.notify();
    return ok({ released });
  }

  private opCompleteStep(runId: string, body: Record<string, unknown>): { status: number; body: unknown } {
    this.leaseCheck(runId, body);
    const key = body['key'] as string;
    const step = this.findStep(runId, key);
    if (step?.status !== 'completed') {
      const size = (s: { key: string; output?: Json; error?: Json }): number =>
        256 + Buffer.byteLength(s.key) + jsonBytes(s.output) + jsonBytes(s.error);
      const history = this.stepsOf(runId).reduce((sum, s) => sum + size(s), 0);
      if (history + size({ key, output: body['output'] }) > this.maxHistoryBytes) {
        throw new HttpError(413, 'payload_too_large', `step ${key}: the run's step history would exceed its limit`);
      }
    }
    if (!step) {
      const created = this.resolve(runId, this.newStep(key, 'run', 'completed'), {
        attempts: 1,
        output: body['output'] ?? null,
      });
      this.stepsOf(runId).push(created);
      return ok(toStep(created));
    }
    if (step.kind !== 'run') {
      throw new HttpError(409, 'step_conflict', `step ${key} is a ${step.kind} step`);
    }
    if (step.status === 'failed') {
      throw new HttpError(409, 'invalid_state', `step ${key} failed`);
    }
    if (step.status === 'retrying') {
      this.resolve(runId, step, {
        status: 'completed',
        attempts: step.attempts + 1,
        output: body['output'] ?? null,
        error: null,
        wake_at: null,
      });
    }
    return ok(toStep(step));
  }

  private opFailStep(runId: string, body: Record<string, unknown>): { status: number; body: unknown } {
    this.leaseCheck(runId, body);
    const key = body['key'] as string;
    const attempt = body['attempt'] as number;
    const now = Date.now();
    let step = this.findStep(runId, key);
    if (step && step.kind !== 'run') {
      throw new HttpError(409, 'step_conflict', `step ${key} is a ${step.kind} step`);
    }
    if (step && (step.status === 'completed' || step.status === 'failed')) {
      throw new HttpError(409, 'invalid_state', `step ${key} is ${step.status}`);
    }
    if (step && step.attempts >= attempt) {
      return ok(toStep(step));
    }
    if (!step) {
      step = this.newStep(key, 'run', 'retrying');
      this.stepsOf(runId).push(step);
    }
    const delay = body['retry_delay_ms'] as number | undefined;
    Object.assign(step, { attempts: attempt, error: body['error'] as ErrorInfo, updated_at: now });
    if (delay !== undefined && delay !== null) {
      Object.assign(step, { status: 'retrying', wake_at: now + delay });
    } else {
      this.resolve(runId, step, { status: 'failed', wake_at: null });
    }
    return ok(toStep(step));
  }

  private opSleep(runId: string, body: Record<string, unknown>): { status: number; body: unknown } {
    this.leaseCheck(runId, body);
    const key = body['key'] as string;
    const existing = this.findStep(runId, key);
    if (existing) {
      if (existing.kind !== 'sleep') {
        throw new HttpError(409, 'step_conflict', `step ${key} is a ${existing.kind} step`);
      }
      return ok(toStep(existing));
    }
    const now = Date.now();
    const wake = body['until'] != null ? Date.parse(body['until'] as string) : now + (body['duration_ms'] as number);
    const step =
      wake <= now
        ? this.resolve(runId, this.newStep(key, 'sleep', 'completed'), { wake_at: wake })
        : this.newStep(key, 'sleep', 'waiting', { wake_at: wake });
    this.stepsOf(runId).push(step);
    return ok(toStep(step));
  }

  private opWaitSignal(runId: string, body: Record<string, unknown>): { status: number; body: unknown } {
    this.leaseCheck(runId, body);
    const key = body['key'] as string;
    const existing = this.findStep(runId, key);
    if (existing) {
      if (existing.kind !== 'signal') {
        throw new HttpError(409, 'step_conflict', `step ${key} is a ${existing.kind} step`);
      }
      return ok(toStep(existing));
    }
    const now = Date.now();
    const name = body['signal'] as string;
    const buffered = this.signals.find((s) => s.run_id === runId && s.name === name && s.consumed_by_step === null);
    let step: FakeStep;
    if (buffered) {
      buffered.consumed_by_step = key;
      step = this.resolve(runId, this.newStep(key, 'signal', 'completed', { signal: name }), {
        output: buffered.payload,
      });
    } else {
      const timeout = body['timeout_ms'] as number | undefined;
      step = this.newStep(key, 'signal', 'waiting', {
        signal: name,
        wake_at: timeout === undefined || timeout === null ? null : now + timeout,
      });
    }
    this.stepsOf(runId).push(step);
    return ok(toStep(step));
  }

  private opInvoke(runId: string, body: Record<string, unknown>): { status: number; body: unknown } {
    this.leaseCheck(runId, body);
    const key = body['key'] as string;
    const existing = this.findStep(runId, key);
    if (existing) {
      if (existing.kind !== 'invoke') {
        throw new HttpError(409, 'step_conflict', `step ${key} is a ${existing.kind} step`);
      }
      return ok(toStep(existing));
    }
    const now = Date.now();
    const timeout = (body['timeout_ms'] as number | undefined) ?? null;
    const child = this.startRun(body['workflow'] as string, body['input'], {
      queue: (body['queue'] as string | undefined) ?? 'default',
      parent_run_id: runId,
      parent_step_key: key,
      metadata: body['metadata'] ?? null,
      timeout_ms: timeout,
      deadline_at: timeout === null ? null : now + timeout,
    });
    const step = this.newStep(key, 'invoke', 'waiting', { child_run_id: child.id });
    this.stepsOf(runId).push(step);
    return ok(toStep(step));
  }

  private opSuspend(runId: string, body: Record<string, unknown>): { status: number; body: unknown } {
    const run = this.leaseCheck(runId, body);
    const now = Date.now();
    const steps = this.stepsOf(runId);
    let wake: number | null = null;
    if (run.wake_pending) {
      wake = now;
    } else {
      for (const s of steps) {
        if ((s.status === 'waiting' || s.status === 'retrying') && s.wake_at !== null) {
          wake = wake === null ? s.wake_at : Math.min(wake, s.wake_at);
        }
      }
      if (wake === null && !steps.some((s) => s.status === 'waiting' && s.wake_at === null)) {
        throw new HttpError(409, 'invalid_state', 'nothing to wait for');
      }
    }
    Object.assign(run, {
      status: 'suspended',
      wake_at: wake,
      wake_pending: false,
      lease_id: null,
      lease_ms: null,
      lease_expires_at: null,
      updated_at: now,
    });
    this.notify();
    return ok(this.toSummary(run));
  }

  private opCompleteRun(runId: string, body: Record<string, unknown>): { status: number; body: unknown } {
    const run = this.leaseCheck(runId, body);
    this.terminate(run, 'completed', body['output'] ?? null, null);
    return ok(this.toSummary(run));
  }

  private opFailRun(runId: string, body: Record<string, unknown>): { status: number; body: unknown } {
    const run = this.leaseCheck(runId, body);
    this.terminate(run, 'failed', null, body['error'] as ErrorInfo);
    return ok(this.toSummary(run));
  }

  private opRelease(runId: string, body: Record<string, unknown>): { status: number; body: unknown } {
    const run = this.leaseCheck(runId, body);
    const now = Date.now();
    Object.assign(run, {
      status: 'pending',
      wake_at: now + ((body['delay_ms'] as number | undefined) ?? 0),
      lease_id: null,
      lease_ms: null,
      lease_expires_at: null,
      updated_at: now,
    });
    this.notify();
    return ok(this.toSummary(run));
  }

  private opUpsertSchedule(id: string, body: Record<string, unknown>): { status: number; body: unknown } {
    const req = body as unknown as UpsertScheduleRequest;
    const existing = this.schedules.get(id);
    const now = iso(Date.now()) as string;
    const schedule: Schedule = {
      id,
      cron: req.cron,
      timezone: req.timezone ?? 'UTC',
      workflow: req.workflow,
      queue: req.queue ?? 'default',
      input: req.input ?? null,
      timeout_ms: req.timeout_ms ?? null,
      metadata: req.metadata ?? null,
      overlap_policy: req.overlap_policy ?? 'skip',
      catchup_window_ms: req.catchup_window_ms ?? 86_400_000,
      paused: req.paused ?? existing?.paused ?? false,
      paused_reason: (req.paused ?? existing?.paused) ? (existing?.paused_reason ?? null) : null,
      next_fire_at: null,
      last_fire_at: existing?.last_fire_at ?? null,
      last_run_id: existing?.last_run_id ?? null,
      created_at: existing?.created_at ?? now,
      updated_at: now,
    };
    this.schedules.set(id, schedule);
    return { status: existing ? 200 : 201, body: schedule };
  }

  // ----- helpers -------------------------------------------------------------

  private leaseCheck(runId: string, body: Record<string, unknown>): FakeRun {
    const run = this.mustRun(runId);
    if (run.status !== 'running' || run.lease_id !== body['lease_id']) {
      throw new HttpError(409, 'lease_lost', `lease of run ${runId} lost`);
    }
    this.extend(run);
    return run;
  }

  private extend(run: FakeRun): void {
    run.lease_expires_at = Math.max(run.lease_expires_at ?? 0, Date.now() + (run.lease_ms ?? 30_000));
  }

  /** Expires leases and enforces run deadlines. */
  private reap(): void {
    const now = Date.now();
    for (const run of this.runs.values()) {
      if (this.reapLeases && run.status === 'running' && run.lease_expires_at !== null && run.lease_expires_at <= now) {
        Object.assign(run, { status: 'pending', wake_at: now, lease_id: null, lease_ms: null, lease_expires_at: null });
        this.notify();
      }
      if (!TERMINAL.has(run.status) && run.deadline_at !== null && run.deadline_at <= now) {
        this.terminate(run, 'failed', null, {
          name: 'RunTimedOut',
          message: `run exceeded its timeout of ${run.timeout_ms} ms`,
        });
      }
    }
  }

  private terminate(run: FakeRun, status: RunStatus, output: Json, error: ErrorInfo | null): void {
    const now = Date.now();
    Object.assign(run, {
      status,
      output,
      error,
      completed_at: now,
      wake_at: null,
      lease_id: null,
      lease_ms: null,
      lease_expires_at: null,
      deadline_at: null,
      updated_at: now,
    });
    for (const child of this.runs.values()) {
      if (child.parent_run_id === run.id && !TERMINAL.has(child.status)) {
        this.cancelTree(child, 'parent run finished');
      }
    }
    this.propagate(run);
    this.notify();
  }

  private cancelTree(run: FakeRun, reason: string): void {
    const now = Date.now();
    Object.assign(run, {
      status: 'cancelled',
      error: { name: 'RunCancelled', message: reason },
      completed_at: now,
      wake_at: null,
      lease_id: null,
      lease_ms: null,
      lease_expires_at: null,
      deadline_at: null,
      updated_at: now,
    });
    for (const child of this.runs.values()) {
      if (child.parent_run_id === run.id && !TERMINAL.has(child.status)) {
        this.cancelTree(child, 'parent run cancelled');
      }
    }
    this.propagate(run);
  }

  /** Parent propagation (DESIGN §4.4). */
  private propagate(child: FakeRun): void {
    if (child.parent_run_id === null || child.parent_step_key === null) {
      return;
    }
    const parent = this.runs.get(child.parent_run_id);
    const step = this.findStep(child.parent_run_id, child.parent_step_key);
    if (!parent || !step || step.status !== 'waiting') {
      return;
    }
    if (child.status === 'completed') {
      this.resolve(parent.id, step, { status: 'completed', output: child.output });
    } else {
      this.resolve(parent.id, step, {
        status: 'failed',
        error: {
          name: child.status === 'cancelled' ? 'ChildRunCancelled' : 'ChildRunFailed',
          message: `child run ${child.id} ${child.status}`,
          data: { child_run_id: child.id, error: child.error },
        },
      });
    }
    if (!TERMINAL.has(parent.status)) {
      this.wake(parent);
    }
  }

  private wake(run: FakeRun): void {
    if (run.status === 'suspended') {
      run.wake_at = Date.now();
    } else if (run.status === 'running') {
      run.wake_pending = true;
    }
  }

  private findStep(runId: string, key: string): FakeStep | undefined {
    return this.stepsOf(runId).find((s) => s.key === key);
  }

  /** The time recorded on steps (see {@link stepClockOffsetMs}). */
  private now(): number {
    return Date.now() + this.stepClockOffsetMs;
  }

  /**
   * Applies `patch` to a step that becomes resolved and gives it the run's
   * next `seq` (like the real server, in the same "transaction").
   */
  private resolve(runId: string, step: FakeStep, patch: Partial<FakeStep>): FakeStep {
    const now = this.now();
    const run = this.runs.get(runId);
    Object.assign(step, { completed_at: now, updated_at: now }, patch);
    if (step.seq === null) {
      step.seq = run ? ++run.step_seq : null;
    }
    return step;
  }

  private newStep(key: string, kind: StepKind, status: StepStatus, extra: Partial<FakeStep> = {}): FakeStep {
    const now = this.now();
    return {
      key,
      kind,
      status,
      attempts: 0,
      output: null,
      error: null,
      wake_at: null,
      signal: null,
      child_run_id: null,
      created_at: now,
      updated_at: now,
      completed_at: null,
      seq: null,
      ...extra,
    };
  }

  private mustRun(runId: string): FakeRun {
    const run = this.runs.get(runId);
    if (!run) {
      throw new HttpError(404, 'not_found', `run ${runId} not found`);
    }
    return run;
  }

  private mustSchedule(id: string): Schedule {
    const schedule = this.schedules.get(id);
    if (!schedule) {
      throw new HttpError(404, 'not_found', `schedule ${id} not found`);
    }
    return schedule;
  }

  private takeFault(op: string): Fault | undefined {
    const index = this.faults.findIndex((f) => f.op === op && f.remaining > 0);
    const entry = this.faults[index];
    if (!entry) {
      return undefined;
    }
    entry.remaining--;
    if (entry.remaining === 0) {
      this.faults.splice(index, 1);
    }
    return entry.fault;
  }

  private nextId(): string {
    return `run-${String(++this.seq).padStart(6, '0')}`;
  }

  private notify(): void {
    for (const listener of [...this.listeners]) {
      listener();
    }
  }

  private waitForChange(ms: number, signal?: AbortSignal): Promise<void> {
    return new Promise((resolve) => {
      const done = (): void => {
        clearTimeout(timer);
        this.listeners.delete(done);
        signal?.removeEventListener('abort', done);
        resolve();
      };
      const timer = setTimeout(done, Math.max(0, ms));
      this.listeners.add(done);
      signal?.addEventListener('abort', done, { once: true });
    });
  }

  private toSummary(run: FakeRun): Run {
    return {
      id: run.id,
      workflow: run.workflow,
      queue: run.queue,
      status: run.status,
      attempt: run.attempt,
      idempotency_key: run.idempotency_key,
      parent_run_id: run.parent_run_id,
      parent_step_key: run.parent_step_key,
      schedule_id: run.schedule_id,
      metadata: run.metadata,
      error: run.error,
      wake_at: iso(run.wake_at),
      timeout_ms: run.timeout_ms,
      deadline_at: iso(run.deadline_at),
      worker_id: run.worker_id,
      lease_expires_at: iso(run.lease_expires_at),
      created_at: iso(run.created_at) as string,
      updated_at: iso(run.updated_at) as string,
      started_at: iso(run.started_at),
      completed_at: iso(run.completed_at),
      input: undefined,
      output: undefined,
    };
  }

  private toRun(run: FakeRun): Run {
    return { ...this.toSummary(run), input: run.input, output: run.output };
  }
}

function toStep(step: FakeStep): Step {
  return {
    ...step,
    wake_at: iso(step.wake_at),
    created_at: iso(step.created_at) as string,
    updated_at: iso(step.updated_at) as string,
    completed_at: iso(step.completed_at),
  };
}

/** Size of a stored JSON column (`null` is not stored). */
function jsonBytes(value: Json): number {
  return value === null || value === undefined ? 0 : Buffer.byteLength(JSON.stringify(value));
}

function iso(ms: number | null): string | null {
  return ms === null ? null : new Date(ms).toISOString();
}

function ok(body: unknown): { status: number; body: unknown } {
  return { status: 200, body };
}

function problem(
  status: number,
  code: string,
  detail: string,
  runId?: string,
  headers: Record<string, string> = {},
): Response {
  return new Response(
    JSON.stringify({
      type: `https://upamune.github.io/pulse/problems/${code}`,
      title: 'Error',
      status,
      detail,
      code,
      ...(runId === undefined ? {} : { run_id: runId }),
    }),
    {
      status,
      headers: { 'content-type': 'application/problem+json', ...headers },
    },
  );
}
