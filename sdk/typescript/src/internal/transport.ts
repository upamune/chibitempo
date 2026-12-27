import { ApiError, ConnectionError } from '../errors.js';
import { createClient, createConfig } from '../gen/client/index.js';
import { ChibitempoApi } from '../gen/sdk.gen.js';
import type { Problem } from '../gen/types.gen.js';
import type { Logger } from '../logger.js';
import { backoffMs, TRANSIENT_BACKOFF } from '../retry.js';
import { linkSignals, setLongTimeout, sleep } from './async.js';
import { createNodeClient } from './node-client.js';
import { createNodeFetch, DEFAULT_IDLE_SOCKET_MS, DEFAULT_MAX_SOCKETS, isNode, NodeHttp } from './node-fetch.js';

/** Options of {@link Transport}. */
export interface TransportOptions {
  readonly baseUrl: string;
  readonly token: string | undefined;
  readonly fetch: typeof fetch | undefined;
  readonly headers: Record<string, string> | undefined;
  readonly requestTimeoutMs: number;
  /**
   * How long {@link Transport.callIdempotent} keeps retrying requests the
   * server did not process (503 / 507). Default {@link DEFAULT_UNPROCESSED_RETRY_MS}.
   */
  readonly unprocessedRetryMs?: number | undefined;
}

/** What another thread needs to reach the server the way a {@link Transport} does. */
export interface ConnectionInfo {
  readonly baseUrl: string;
  readonly token: string | undefined;
  readonly headers: Readonly<Record<string, string>> | undefined;
}

/** Default of {@link TransportOptions.unprocessedRetryMs}. */
export const DEFAULT_UNPROCESSED_RETRY_MS = 30_000;
/** A `Retry-After` longer than this is not waited for in one go (the retry comes after this long). */
export const MAX_RETRY_AFTER_MS = 60_000;

/** The result shape of a generated SDK call (`responseStyle: 'fields'`, `throwOnError: false`). */
export type CallResult<T> = ({ data: T; error: undefined } | { data: undefined; error: unknown }) & {
  response?: Response;
};

/** The success data type of a {@link CallResult}. */
export type CallData<R> = R extends { data: infer D; error: undefined } ? D : never;

/** Per-call options of {@link Transport.call}. */
export interface CallOptions {
  /** Aborts the request; the call then rejects with `signal.reason`. */
  readonly signal?: AbortSignal | undefined;
  /** Overrides the default request timeout (e.g. for long-polls). */
  readonly timeoutMs?: number | undefined;
}

/**
 * Wraps the generated SDK: owns the configured fetch client and turns error
 * results into typed exceptions ({@link ApiError} / {@link ConnectionError}).
 */
export class Transport {
  /** The generated SDK for this transport's own calls (only `data`, `error` and part of `response` are there). */
  readonly api: ChibitempoApi;
  /** The generated SDK for users, with everything it documents. */
  readonly publicApi: ChibitempoApi;
  /** The server URL (without trailing slashes). */
  readonly baseUrl: string;
  /**
   * How another thread can reach the server with the same URL, token and
   * headers, or `undefined` when it cannot: requests go through a `fetch`
   * passed by the caller (which cannot be handed to another thread), or the
   * runtime is not Node.js.
   */
  readonly connection: ConnectionInfo | undefined;
  private readonly requestTimeoutMs: number;
  private readonly unprocessedRetryMs: number;

  constructor(options: TransportOptions) {
    // On Node.js, requests go through `node:http` keep-alive agents rather
    // than the built-in `fetch` (see createNodeFetch and createNodeClient).
    const connections =
      options.fetch === undefined && isNode()
        ? new NodeHttp({ maxSockets: DEFAULT_MAX_SOCKETS, idleSocketMs: DEFAULT_IDLE_SOCKET_MS })
        : undefined;
    const fetchImpl = options.fetch ?? (connections && createNodeFetch(connections));
    this.connection =
      connections !== undefined
        ? { baseUrl: options.baseUrl, token: options.token, headers: options.headers }
        : undefined;
    this.unprocessedRetryMs = options.unprocessedRetryMs ?? DEFAULT_UNPROCESSED_RETRY_MS;
    const client = createClient(
      createConfig({
        baseUrl: options.baseUrl,
        ...(fetchImpl ? { fetch: fetchImpl } : {}),
        ...(options.headers ? { headers: options.headers } : {}),
        ...(options.token ? { auth: options.token } : {}),
      }),
    );
    this.publicApi = new ChibitempoApi({ client });
    this.api = connections
      ? new ChibitempoApi({ client: createNodeClient(client, connections, options.token) })
      : this.publicApi;
    this.baseUrl = options.baseUrl;
    this.requestTimeoutMs = options.requestTimeoutMs;
  }

  /**
   * Performs one generated SDK call and returns its data.
   *
   * @param invoke Receives the signal to pass to the generated function.
   * @throws {ApiError} for HTTP error statuses.
   * @throws {ConnectionError} when no (complete) response was received,
   *   including timeouts and a success response whose body was cut off.
   * @throws the reason of `options.signal` if it was aborted.
   */
  async call<R extends CallResult<unknown>>(
    invoke: (signal: AbortSignal) => Promise<R>,
    options: CallOptions = {},
  ): Promise<CallData<R>> {
    options.signal?.throwIfAborted();
    const timeoutMs = options.timeoutMs ?? this.requestTimeoutMs;
    const timeout = new AbortController();
    const cancelTimer = setLongTimeout(
      () => timeout.abort(new ConnectionError(`request timed out after ${timeoutMs} ms`)),
      timeoutMs,
    );
    const linked = linkSignals(options.signal, timeout.signal);
    try {
      let result: R;
      try {
        result = await invoke(linked.signal);
      } catch (err) {
        // The generated client reports failures as results; this only happens
        // for errors thrown while building the request.
        throw abortReason(options.signal, timeout.signal) ?? new ConnectionError(describe(err), { cause: err });
      }
      if (result.error === undefined) {
        return result.data as CallData<R>;
      }
      const reason = abortReason(options.signal, timeout.signal);
      if (reason !== undefined) {
        throw reason;
      }
      if (result.response?.ok) {
        // A success status whose body could not be read or parsed (the
        // connection broke mid-body, e.g. a server restart): the response is
        // lost like any other, although the server has processed the request.
        // Only error statuses are ApiErrors; for those the status alone says
        // what happened even if the problem body is unreadable.
        throw new ConnectionError(`the response body could not be read: ${describe(result.error)}`, {
          cause: result.error,
        });
      }
      if (result.response) {
        const retryAfterMs = parseRetryAfter(result.response.headers.get('retry-after'));
        throw new ApiError(
          result.response.status,
          asProblem(result.error),
          result.error,
          retryAfterMs === undefined ? undefined : { retryAfterMs },
        );
      }
      throw new ConnectionError(`request failed: ${describe(result.error)}`, { cause: result.error });
    } finally {
      cancelTimer();
      linked.dispose();
    }
  }

  /**
   * Like {@link call}, for requests that are safe to send again: while the
   * server answers that it did not process the request ({@link isUnprocessed}:
   * 503, 507), retries it after the back-off or the server's `Retry-After`,
   * whichever is longer, for up to `unprocessedRetryMs` in all (then rethrows
   * the last error). Other errors are thrown at once.
   */
  async callIdempotent<R extends CallResult<unknown>>(
    invoke: (signal: AbortSignal) => Promise<R>,
    options: CallOptions = {},
  ): Promise<CallData<R>> {
    const deadline = Date.now() + this.unprocessedRetryMs;
    for (let failures = 1; ; failures++) {
      try {
        return await this.call(invoke, options);
      } catch (err) {
        const delay = transientRetryDelayMs(err, failures);
        if (!isUnprocessed(err) || options.signal?.aborted || Date.now() + delay > deadline) {
          throw err;
        }
        await sleep(delay, options.signal);
      }
    }
  }
}

/** `true` for failures that are worth retrying: no response, 408, 429 or 5xx (including 503 and 507). */
export function isTransient(err: unknown): boolean {
  if (err instanceof ConnectionError) {
    return true;
  }
  return err instanceof ApiError && (err.status >= 500 || err.status === 408 || err.status === 429);
}

/**
 * `true` for answers with which the server says it did not process the
 * request and it may be sent again later: 503 (the server shuts down, or is
 * too busy to take the request) and 507 (its disk is nearly full).
 */
export function isUnprocessed(err: unknown): err is ApiError {
  return err instanceof ApiError && (err.status === 503 || err.status === 507);
}

/** `true` for `507 insufficient_storage`: the server's disk is nearly full and it takes no new work for now. */
export function isInsufficientStorage(err: unknown): err is ApiError {
  return err instanceof ApiError && err.status === 507;
}

/**
 * How long to wait before retrying after the `failures`-th consecutive
 * transient failure (1-based): the exponential back-off, but at least the
 * `Retry-After` of an {@link ApiError} (at most {@link MAX_RETRY_AFTER_MS}).
 */
export function transientRetryDelayMs(err: unknown, failures: number, random?: () => number): number {
  const backoff = backoffMs(TRANSIENT_BACKOFF, failures, random);
  const retryAfter = err instanceof ApiError ? err.retryAfterMs : undefined;
  return retryAfter === undefined ? backoff : Math.max(backoff, Math.min(retryAfter, MAX_RETRY_AFTER_MS));
}

/**
 * Parses a `Retry-After` header: delay-seconds or an HTTP date. Returns
 * milliseconds (never negative), or `undefined` if absent or malformed.
 */
export function parseRetryAfter(value: string | null | undefined, now: number = Date.now()): number | undefined {
  const text = value?.trim();
  if (text === undefined || text === '') {
    return undefined;
  }
  if (/^\d+$/.test(text)) {
    return Number(text) * 1000;
  }
  // HTTP dates start with the name of the day ("Sun, 06 Nov 1994 08:49:37 GMT").
  const date = /^[A-Za-z]/.test(text) ? Date.parse(text) : Number.NaN;
  return Number.isNaN(date) ? undefined : Math.max(0, date - now);
}

/** Options of {@link retryTransient}. */
export interface RetryTransientOptions {
  /** Stops retrying (rejecting with its reason) when aborted. */
  readonly signal?: AbortSignal | undefined;
  /** Receives a warning for retried failures. */
  readonly logger?: Logger | undefined;
  /** Describes the operation in log messages. */
  readonly what: string;
}

/**
 * Runs `fn` until it succeeds or fails with a non-transient error, sleeping
 * with exponential back-off and jitter between transient failures (at least
 * as long as the server's `Retry-After`, see {@link transientRetryDelayMs}).
 */
export async function retryTransient<T>(fn: () => Promise<T>, options: RetryTransientOptions): Promise<T> {
  for (let failures = 1; ; failures++) {
    try {
      return await fn();
    } catch (err) {
      if (!isTransient(err) || options.signal?.aborted) {
        throw err;
      }
      const delay = transientRetryDelayMs(err, failures);
      // Warn on the first failure and then every 10th to avoid flooding logs
      // during a longer outage.
      const log = failures === 1 || failures % 10 === 0 ? options.logger?.warn : options.logger?.debug;
      log?.call(options.logger, `${options.what} failed, retrying`, { error: err, failures, retry_in_ms: delay });
      await sleep(delay, options.signal);
    }
  }
}

function abortReason(...signals: ReadonlyArray<AbortSignal | undefined>): unknown {
  for (const signal of signals) {
    if (signal?.aborted) {
      return signal.reason ?? new Error('aborted');
    }
  }
  return undefined;
}

function asProblem(body: unknown): Problem | undefined {
  if (typeof body !== 'object' || body === null) {
    return undefined;
  }
  const p = body as Record<string, unknown>;
  return typeof p['code'] === 'string' && typeof p['status'] === 'number' && typeof p['detail'] === 'string'
    ? (body as Problem)
    : undefined;
}

function describe(err: unknown): string {
  if (err instanceof Error) {
    const cause = err.cause instanceof Error ? `: ${err.cause.message}` : '';
    return `${err.message}${cause}`;
  }
  return String(err);
}
