import { ApiError, ConnectionError } from '../errors.js';
import { createClient, createConfig } from '../gen/client/index.js';
import { ChibitempoApi } from '../gen/sdk.gen.js';
import type { Problem } from '../gen/types.gen.js';
import type { Logger } from '../logger.js';
import { backoffMs, TRANSIENT_BACKOFF } from '../retry.js';
import { linkSignals, setLongTimeout, sleep } from './async.js';
import { createNodeFetch, DEFAULT_IDLE_SOCKET_MS, DEFAULT_MAX_SOCKETS, isNode } from './node-fetch.js';

/** Options of {@link Transport}. */
export interface TransportOptions {
  readonly baseUrl: string;
  readonly token: string | undefined;
  readonly fetch: typeof fetch | undefined;
  readonly headers: Record<string, string> | undefined;
  readonly requestTimeoutMs: number;
}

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
  /** The generated SDK bound to this transport's client. */
  readonly api: ChibitempoApi;
  /** The server URL (without trailing slashes). */
  readonly baseUrl: string;
  private readonly requestTimeoutMs: number;

  constructor(options: TransportOptions) {
    // On Node.js, requests go through `node:http` keep-alive agents rather
    // than the built-in `fetch` (see createNodeFetch).
    const fetchImpl =
      options.fetch ??
      (isNode()
        ? createNodeFetch({ maxSockets: DEFAULT_MAX_SOCKETS, idleSocketMs: DEFAULT_IDLE_SOCKET_MS })
        : undefined);
    const client = createClient(
      createConfig({
        baseUrl: options.baseUrl,
        ...(fetchImpl ? { fetch: fetchImpl } : {}),
        ...(options.headers ? { headers: options.headers } : {}),
        ...(options.token ? { auth: options.token } : {}),
      }),
    );
    this.api = new ChibitempoApi({ client });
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
        throw new ApiError(result.response.status, asProblem(result.error), result.error);
      }
      throw new ConnectionError(`request failed: ${describe(result.error)}`, { cause: result.error });
    } finally {
      cancelTimer();
      linked.dispose();
    }
  }
}

/** `true` for failures that are worth retrying: no response, 408, 429 or 5xx. */
export function isTransient(err: unknown): boolean {
  if (err instanceof ConnectionError) {
    return true;
  }
  return err instanceof ApiError && (err.status >= 500 || err.status === 408 || err.status === 429);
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
 * with exponential back-off and jitter between transient failures.
 */
export async function retryTransient<T>(fn: () => Promise<T>, options: RetryTransientOptions): Promise<T> {
  for (let failures = 1; ; failures++) {
    try {
      return await fn();
    } catch (err) {
      if (!isTransient(err) || options.signal?.aborted) {
        throw err;
      }
      const delay = backoffMs(TRANSIENT_BACKOFF, failures);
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
