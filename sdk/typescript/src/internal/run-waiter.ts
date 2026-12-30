import { ApiError } from '../errors.js';
import type { Run } from '../gen/types.gen.js';
import { backoffMs, TRANSIENT_BACKOFF } from '../retry.js';
import { hasControlChars } from '../workflow.js';
import { isTransient, type Transport, transientRetryDelayMs } from './transport.js';

/** Most run ids the server accepts in one `waitRuns` request. */
export const MAX_IDS_PER_REQUEST = 1_000;
/**
 * Requests allowed in flight beyond the `ceil(ids / 1000)` that the awaited
 * runs need, so that runs awaited while requests are in flight are watched
 * at once by an additional request instead of aborting one in flight.
 */
export const EXTRA_REQUESTS = 2;
/** Long-poll duration of one `waitRuns` request (the server's maximum). */
const WAIT_MS = 60_000;
/** Extra time granted to a request on top of its long-poll duration. */
const LONG_POLL_MARGIN_MS = 15_000;
/**
 * With every allowed request in flight, newly awaited runs wait this long
 * for one of them to return before the smallest is aborted and re-sent
 * together with them.
 */
const MERGE_DELAY_MS = 100;
/**
 * After a request returned finished runs, the runs still awaited are sent
 * again this much later rather than at once: a request returns as soon as
 * one of its runs finishes, so with many runs finishing one after another,
 * re-sending at once would send (and make the server look up) every
 * remaining id once per finished run. Runs finishing meanwhile are returned
 * by the next request right away, so this only delays their results by up
 * to this long.
 */
const RESEND_DELAY_MS = 50;

/** One pending wait for a run (a `RunHandle.result()` call). */
interface Waiter {
  readonly signal: AbortSignal;
  resolve(run: Run): void;
  reject(err: unknown): void;
}

/** A `waitRuns` request in flight. */
interface WaitRequest {
  readonly ids: readonly string[];
  /** How many of `ids` somebody still waits for; aborted at zero. */
  live: number;
  readonly controller: AbortController;
  /** Set when this client aborted the request (its ids are not lost). */
  aborted: boolean;
}

/** Waits for a run the pre-`waitRuns` way (one `waitRun` long-poll per run). */
export type LegacyWait = (runId: string, signal: AbortSignal) => Promise<Run>;

/** Counters for tests: everything is zero once nobody waits. */
export interface RunWaiterStats {
  readonly runs: number;
  readonly waiters: number;
  readonly unsent: number;
  readonly requests: number;
  readonly timers: number;
}

/**
 * Multiplexes the waits of all `RunHandle.result()` calls of a client onto
 * a few `POST /v1/runs/wait` long-polls (at most 1000 runs each), instead
 * of one connection per awaited run.
 *
 * Runs awaited while requests are in flight go into an additional request;
 * requests in flight are not aborted for them unless `ceil(runs / 1000) + 2`
 * requests are already in flight (then, after a short delay, the smallest
 * is re-sent together with them). A request returns as soon as one of its
 * runs finishes; its other runs are sent again 50 ms later (so that runs
 * finishing one after another do not cost a request, and a lookup of every
 * other awaited run, each), together with whatever was awaited meanwhile. Transient failures are retried with back-off;
 * against a server without `waitRuns` it falls back to per-run `waitRun`.
 */
export class RunWaiter {
  private readonly transport: Transport;
  private readonly legacyWait: LegacyWait;
  /** Waiters per awaited run id. */
  private readonly waiters = new Map<string, Set<Waiter>>();
  /** Awaited ids that no request in flight covers, in the order to send them. */
  private readonly unsent = new Set<string>();
  /** The request in flight that covers an id. */
  private readonly coveredBy = new Map<string, WaitRequest>();
  private readonly requests = new Set<WaitRequest>();
  /** Ids per request; halved when the server rejects a request as too large. */
  private maxIds = MAX_IDS_PER_REQUEST;
  private sendScheduled = false;
  /** No request is sent before this time (`Date.now()` ms); set by back-off. */
  private retryAt = 0;
  private retryTimer: ReturnType<typeof setTimeout> | undefined;
  private mergeTimer: ReturnType<typeof setTimeout> | undefined;
  private failures = 0;
  private earlyReturns = 0;
  /** The server has no `waitRuns`: every wait uses {@link legacyWait}. */
  private legacy = false;

  constructor(transport: Transport, legacyWait: LegacyWait) {
    this.transport = transport;
    this.legacyWait = legacyWait;
  }

  /**
   * Resolves with the run once it is terminal. Rejects with an `ApiError`
   * (404 `not_found`) if it does not exist, with `signal.reason` when
   * `signal` is aborted, or with the error of a request the server rejected.
   */
  wait(runId: string, signal: AbortSignal): Promise<Run> {
    if (signal.aborted) {
      return Promise.reject(signal.reason);
    }
    if (!isValidRunId(runId)) {
      // Cannot exist; sending it would make the server reject the whole request.
      return Promise.reject(notFound(runId));
    }
    if (this.legacy) {
      return this.legacyWait(runId, signal);
    }
    return new Promise<Run>((resolve, reject) => {
      const onAbort = (): void => {
        this.remove(runId, waiter);
        reject(signal.reason);
      };
      const waiter: Waiter = {
        signal,
        resolve: (run) => {
          signal.removeEventListener('abort', onAbort);
          resolve(run);
        },
        reject: (err) => {
          signal.removeEventListener('abort', onAbort);
          reject(err);
        },
      };
      signal.addEventListener('abort', onAbort, { once: true });
      let set = this.waiters.get(runId);
      if (set === undefined) {
        set = new Set();
        this.waiters.set(runId, set);
        this.unsent.add(runId);
        this.scheduleSend();
      }
      set.add(waiter);
    });
  }

  /** @internal For tests. */
  stats(): RunWaiterStats {
    let waiters = 0;
    for (const set of this.waiters.values()) {
      waiters += set.size;
    }
    return {
      runs: this.waiters.size,
      waiters,
      unsent: this.unsent.size,
      requests: this.requests.size,
      timers: (this.retryTimer === undefined ? 0 : 1) + (this.mergeTimer === undefined ? 0 : 1),
    };
  }

  private remove(runId: string, waiter: Waiter): void {
    const set = this.waiters.get(runId);
    if (set?.delete(waiter) && set.size === 0) {
      this.forget(runId);
    }
  }

  /** Nobody waits for `runId` any more. */
  private forget(runId: string): void {
    this.waiters.delete(runId);
    this.unsent.delete(runId);
    const request = this.coveredBy.get(runId);
    if (request !== undefined) {
      this.coveredBy.delete(runId);
      request.live--;
      if (request.live === 0) {
        // Do not hold a connection (and keep the process alive) for nobody.
        request.aborted = true;
        request.controller.abort();
      }
    }
    if (this.waiters.size === 0) {
      clearTimeout(this.retryTimer);
      clearTimeout(this.mergeTimer);
      this.retryTimer = undefined;
      this.mergeTimer = undefined;
    }
  }

  /** Settles every waiter of `runId`. */
  private settle(runId: string, settle: (waiter: Waiter) => void): void {
    const set = this.waiters.get(runId);
    if (set === undefined) {
      return;
    }
    this.forget(runId);
    for (const waiter of set) {
      settle(waiter);
    }
  }

  /** Sends requests for unsent ids once the current task is done (batching synchronous waits). */
  private scheduleSend(): void {
    if (!this.sendScheduled) {
      this.sendScheduled = true;
      queueMicrotask(() => {
        this.sendScheduled = false;
        this.send();
      });
    }
  }

  private send(): void {
    if (this.unsent.size === 0) {
      return;
    }
    const wait = this.retryAt - Date.now();
    if (wait > 0) {
      if (this.retryTimer === undefined) {
        this.retryTimer = setTimeout(() => {
          this.retryTimer = undefined;
          this.send();
        }, wait);
      }
      return;
    }
    while (this.unsent.size > 0) {
      const limit = Math.ceil(this.waiters.size / this.maxIds) + EXTRA_REQUESTS;
      if (this.requests.size >= limit) {
        this.scheduleMerge();
        return;
      }
      const ids: string[] = [];
      for (const id of this.unsent) {
        ids.push(id);
        if (ids.length >= this.maxIds) {
          break;
        }
      }
      for (const id of ids) {
        this.unsent.delete(id);
      }
      this.request(ids);
    }
  }

  /**
   * With every allowed request in flight, gives them a moment to return,
   * then aborts the smallest so that its runs are re-sent together with
   * the unsent ones.
   */
  private scheduleMerge(): void {
    if (this.mergeTimer !== undefined) {
      return;
    }
    this.mergeTimer = setTimeout(() => {
      this.mergeTimer = undefined;
      const limit = Math.ceil(this.waiters.size / this.maxIds) + EXTRA_REQUESTS;
      if (this.unsent.size === 0 || this.requests.size < limit) {
        this.send();
        return;
      }
      let smallest: WaitRequest | undefined;
      for (const request of this.requests) {
        if (!request.aborted && (smallest === undefined || request.live < smallest.live)) {
          smallest = request;
        }
      }
      if (smallest !== undefined) {
        smallest.aborted = true;
        smallest.controller.abort();
      }
    }, MERGE_DELAY_MS);
  }

  private request(ids: string[]): void {
    const request: WaitRequest = { ids, live: ids.length, controller: new AbortController(), aborted: false };
    for (const id of ids) {
      this.coveredBy.set(id, request);
    }
    this.requests.add(request);
    const startedAt = Date.now();
    this.transport
      .call((signal) => this.transport.api.waitRuns({ body: { run_ids: ids, timeout_ms: WAIT_MS }, signal }), {
        signal: request.controller.signal,
        timeoutMs: WAIT_MS + LONG_POLL_MARGIN_MS,
      })
      .then(
        (response) => this.answered(request, response.runs, response.missing, startedAt),
        (err: unknown) => this.failed(request, err),
      );
  }

  /** The request ended: ids still awaited become unsent again. */
  private release(request: WaitRequest): void {
    this.requests.delete(request);
    for (const id of request.ids) {
      if (this.coveredBy.get(id) === request) {
        this.coveredBy.delete(id);
        if (this.waiters.has(id)) {
          this.unsent.add(id);
        }
      }
    }
  }

  private answered(request: WaitRequest, runs: Run[], missing: string[], startedAt: number): void {
    this.release(request);
    this.failures = 0;
    for (const run of runs) {
      this.settle(run.id, (waiter) => waiter.resolve(run));
    }
    for (const id of missing) {
      this.settle(id, (waiter) => waiter.reject(notFound(id)));
    }
    // The server answers at once while it shuts down; do not spin.
    if (runs.length === 0 && missing.length === 0 && Date.now() - startedAt < WAIT_MS / 2 && !request.aborted) {
      this.earlyReturns++;
      this.backOff(backoffMs(TRANSIENT_BACKOFF, this.earlyReturns));
    } else {
      this.earlyReturns = 0;
    }
    if (runs.length > 0 && this.unsent.size > 0) {
      this.backOff(RESEND_DELAY_MS);
    }
    this.send();
  }

  private failed(request: WaitRequest, err: unknown): void {
    this.release(request);
    if (request.aborted) {
      this.send();
      return;
    }
    if (isTransient(err)) {
      this.failures++;
      this.backOff(transientRetryDelayMs(err, this.failures));
      this.send();
      return;
    }
    if (err instanceof ApiError && (err.status === 404 || err.status === 405)) {
      this.switchToLegacy();
      return;
    }
    if (err instanceof ApiError && err.status === 413 && request.ids.length > 1) {
      this.maxIds = Math.max(1, Math.floor(request.ids.length / 2));
      this.send();
      return;
    }
    if (err instanceof ApiError && err.status === 400 && request.ids.length > 1) {
      // An id the server does not accept although it passed the local check
      // (e.g. a server with other rules): find it by bisection so that it
      // does not fail the waits of unrelated runs sharing the request.
      this.bisect(request.ids);
      this.send();
      return;
    }
    // Rejected by the server (e.g. 401): every run of the request fails with it.
    for (const id of request.ids) {
      this.settle(id, (waiter) => waiter.reject(err));
    }
    this.send();
  }

  /** Re-sends the ids of a rejected request that are still awaited, in two halves. */
  private bisect(ids: readonly string[]): void {
    const live = ids.filter((id) => this.unsent.delete(id));
    const half = Math.ceil(live.length / 2);
    for (const part of [live.slice(0, half), live.slice(half)]) {
      if (part.length > 0) {
        this.request(part);
      }
    }
  }

  private backOff(ms: number): void {
    this.retryAt = Math.max(this.retryAt, Date.now() + ms);
  }

  /** The server predates `waitRuns`: hand every waiter over to per-run waits. */
  private switchToLegacy(): void {
    this.legacy = true;
    for (const request of this.requests) {
      request.aborted = true;
      request.controller.abort();
    }
    const waiters = [...this.waiters];
    for (const [runId] of waiters) {
      this.forget(runId);
    }
    for (const [runId, set] of waiters) {
      for (const waiter of set) {
        this.legacyWait(runId, waiter.signal).then(waiter.resolve, waiter.reject);
      }
    }
  }
}

/**
 * What `waitRuns` accepts as a run id: 1-128 characters, no control
 * characters, well-formed UTF-16 (a lone surrogate cannot be encoded as
 * UTF-8, so the server could not parse the request body at all).
 */
function isValidRunId(runId: string): boolean {
  return runId.length > 0 && [...runId].length <= 128 && !hasControlChars(runId) && !LONE_SURROGATE.test(runId);
}

/** Matches an unpaired surrogate (in `u` mode, paired surrogates form one code point). */
const LONE_SURROGATE = /\p{Surrogate}/u;

/** The error `waitRun` answers for a run that does not exist. */
function notFound(runId: string): ApiError {
  const detail = `run ${runId} not found`;
  return new ApiError(404, {
    type: 'https://upamune.github.io/pulse/problems/not_found',
    title: 'Not Found',
    status: 404,
    detail,
    code: 'not_found',
  });
}
