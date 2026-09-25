import { type Duration, toMillis } from './duration.js';

/**
 * How a failing step is retried. Retries are durable: between attempts the
 * step is `retrying` on the server and the run is suspended until the delay
 * has elapsed, so a back-off of hours costs nothing.
 *
 * The delay before attempt `n + 1` is
 * `min(initialInterval * backoffCoefficient^(n - 1), maxInterval)`, jittered
 * by ±10 %.
 */
export interface RetryPolicy {
  /** Total number of attempts including the first one. `Infinity` retries forever. Default `3`. */
  maxAttempts?: number;
  /** Delay before the first retry. Default `"1s"`. */
  initialInterval?: Duration;
  /** Multiplier applied to the delay after every retry (≥ 1). Default `2`. */
  backoffCoefficient?: number;
  /** Upper bound of the delay. Default `"5m"`. */
  maxInterval?: Duration;
  /**
   * Error names (`error.name`) that fail the step immediately. Throwing a
   * `NonRetryableError` always does.
   */
  nonRetryableErrors?: readonly string[];
}

/** A {@link RetryPolicy} with all defaults applied and durations in milliseconds. */
export interface ResolvedRetryPolicy {
  readonly maxAttempts: number;
  readonly initialIntervalMs: number;
  readonly backoffCoefficient: number;
  readonly maxIntervalMs: number;
  readonly nonRetryableErrors: ReadonlySet<string>;
}

/** The policy used when neither the step nor its workflow configures one. */
export const DEFAULT_RETRY_POLICY: Readonly<Required<Omit<RetryPolicy, 'nonRetryableErrors'>>> = Object.freeze({
  maxAttempts: 3,
  initialInterval: '1s',
  backoffCoefficient: 2,
  maxInterval: '5m',
});

/** Relative jitter applied to retry delays (±10 %). */
const JITTER = 0.1;

/**
 * Merges retry policies field by field; later policies win. Validates the
 * result.
 *
 * @throws {RangeError} on invalid values.
 */
export function resolveRetryPolicy(...policies: ReadonlyArray<RetryPolicy | undefined>): ResolvedRetryPolicy {
  const merged: RetryPolicy = { ...DEFAULT_RETRY_POLICY };
  for (const policy of policies) {
    if (!policy) {
      continue;
    }
    for (const [key, value] of Object.entries(policy)) {
      if (value !== undefined) {
        (merged as Record<string, unknown>)[key] = value;
      }
    }
  }
  const maxAttempts = merged.maxAttempts ?? DEFAULT_RETRY_POLICY.maxAttempts;
  if (!(maxAttempts === Number.POSITIVE_INFINITY || (Number.isInteger(maxAttempts) && maxAttempts >= 1))) {
    throw new RangeError(`retry.maxAttempts must be a positive integer or Infinity, got ${maxAttempts}`);
  }
  const backoffCoefficient = merged.backoffCoefficient ?? DEFAULT_RETRY_POLICY.backoffCoefficient;
  if (!(Number.isFinite(backoffCoefficient) && backoffCoefficient >= 1)) {
    throw new RangeError(`retry.backoffCoefficient must be a finite number >= 1, got ${backoffCoefficient}`);
  }
  const initialIntervalMs = toMillis(merged.initialInterval ?? DEFAULT_RETRY_POLICY.initialInterval);
  const maxIntervalMs = toMillis(merged.maxInterval ?? DEFAULT_RETRY_POLICY.maxInterval);
  return {
    maxAttempts,
    initialIntervalMs,
    backoffCoefficient,
    maxIntervalMs: Math.max(maxIntervalMs, initialIntervalMs),
    nonRetryableErrors: new Set(merged.nonRetryableErrors ?? []),
  };
}

/**
 * Delay in milliseconds before retrying after attempt `attempt` (1-based)
 * failed.
 *
 * @param random Source of randomness in `[0, 1)`, injectable for tests.
 */
export function retryDelayMs(policy: ResolvedRetryPolicy, attempt: number, random: () => number = Math.random): number {
  const exponent = Math.max(0, attempt - 1);
  const base = Math.min(policy.initialIntervalMs * policy.backoffCoefficient ** exponent, policy.maxIntervalMs);
  const jittered = base * (1 - JITTER + 2 * JITTER * random());
  return Math.max(0, Math.round(jittered));
}

/** Parameters of the back-off used for transient API failures. */
export interface BackoffOptions {
  /** First delay. */
  readonly initialMs: number;
  /** Upper bound. */
  readonly maxMs: number;
}

/** Back-off for transient API errors: 100 ms doubling up to 10 s. */
export const TRANSIENT_BACKOFF: BackoffOptions = Object.freeze({ initialMs: 100, maxMs: 10_000 });

/**
 * Exponential back-off with "equal jitter" for the `failures`-th consecutive
 * failure (1-based): a random delay in `[d/2, d)` where `d` doubles from
 * `initialMs` up to `maxMs`.
 */
export function backoffMs(options: BackoffOptions, failures: number, random: () => number = Math.random): number {
  const exponent = Math.min(Math.max(0, failures - 1), 30);
  const d = Math.min(options.initialMs * 2 ** exponent, options.maxMs);
  return Math.round(d / 2 + (d / 2) * random());
}
