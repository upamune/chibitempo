import type { ErrorCode, ErrorInfo, Problem, RunStatus } from './gen/types.gen.js';

/** Base class of every error thrown by this SDK. `name` is the concrete class name. */
export class ChibitempoError extends Error {
  constructor(message: string, options?: ErrorOptions) {
    super(message, options);
    this.name = new.target.name;
  }
}

/**
 * The server answered with an error status (4xx / 5xx).
 *
 * `503 unavailable` (shutting down, or too busy to take the request) and
 * `507 insufficient_storage` (the server's disk is nearly full) mean that the
 * server did not process the request; both usually carry a `Retry-After`
 * ({@link ApiError.retryAfterMs}).
 */
export class ApiError extends ChibitempoError {
  /** HTTP status code. */
  readonly status: number;
  /**
   * Machine readable error code from the problem document, if the body was
   * one. Codes newer than this SDK (e.g. `insufficient_storage` for 507)
   * arrive as they are.
   */
  readonly code: ErrorCode | undefined;
  /** The RFC 9457 problem document returned by the server, if any. */
  readonly problem: Problem | undefined;
  /** How long the server asked the client to wait before retrying (`Retry-After`), in milliseconds, if it said. */
  readonly retryAfterMs: number | undefined;

  constructor(status: number, problem: Problem | undefined, body?: unknown, options?: { retryAfterMs?: number }) {
    const detail = problem?.detail ?? (typeof body === 'string' && body !== '' ? body : 'request failed');
    super(`${status}${problem ? ` ${problem.code}` : ''}: ${detail}`);
    this.status = status;
    this.code = problem?.code;
    this.problem = problem;
    this.retryAfterMs = options?.retryAfterMs;
  }
}

/**
 * The request did not produce a complete HTTP response: connection refused /
 * reset, DNS failure, the per-request timeout elapsed, or the connection broke
 * while the body of a success response was read (the server may have
 * processed the request). Always transient.
 */
export class ConnectionError extends ChibitempoError {}

/**
 * A step failed permanently (its retry policy was exhausted or it threw a
 * non-retryable error). Thrown into workflow code by `ctx.step`; the workflow
 * may catch it and compensate.
 */
export class StepFailedError extends ChibitempoError {
  /** Key of the failed step (including any `#n` suffix). */
  readonly stepKey: string;
  /** Number of attempts that were made. */
  readonly attempts: number;
  /** The error of the last attempt. */
  readonly info: ErrorInfo;
  /** Structured details, stored with the run if the workflow fails with this error. */
  readonly data: { step_key: string; attempts: number; error: ErrorInfo };

  constructor(stepKey: string, attempts: number, info: ErrorInfo, message?: string) {
    super(message ?? `step "${stepKey}" failed after ${attempts} attempt(s): ${info.name}: ${info.message}`, {
      cause: info,
    });
    this.stepKey = stepKey;
    this.attempts = attempts;
    this.info = info;
    this.data = { step_key: stepKey, attempts, error: info };
  }
}

/** A child run started with `ctx.invoke` failed, timed out or was cancelled. */
export class ChildRunFailedError extends StepFailedError {
  /** Id of the child run. */
  readonly childRunId: string | undefined;
  /** `true` if the child was cancelled rather than failed. */
  readonly cancelled: boolean;
  /** The child run's own error, if reported. */
  readonly childError: ErrorInfo | undefined;

  constructor(stepKey: string, info: ErrorInfo) {
    const details = isRecord(info.data) ? info.data : {};
    const childRunId = typeof details['child_run_id'] === 'string' ? details['child_run_id'] : undefined;
    const childError = isErrorInfo(details['error']) ? details['error'] : undefined;
    const cause = childError ?? info;
    super(
      stepKey,
      1,
      info,
      `child run ${childRunId ?? '(unknown)'} of step "${stepKey}" ${
        info.name === 'ChildRunCancelled' ? 'was cancelled' : 'failed'
      }: ${cause.name}: ${cause.message}`,
    );
    this.childRunId = childRunId;
    this.cancelled = info.name === 'ChildRunCancelled';
    this.childError = childError;
  }
}

/** Thrown by `RunHandle.result()` when the run failed (including the server-set `RunTimedOut` and `LeaseExpiredRepeatedly`). */
export class RunFailedError extends ChibitempoError {
  /** Id of the failed run. */
  readonly runId: string;
  /** The run's error as stored by the server. */
  readonly info: ErrorInfo;
  /** Structured details (the run id and its error), stored if a workflow fails with this error. */
  readonly data: { run_id: string; error: ErrorInfo };

  constructor(runId: string, info: ErrorInfo) {
    super(`run ${runId} failed: ${info.name}: ${info.message}`, { cause: info });
    this.runId = runId;
    this.info = info;
    this.data = { run_id: runId, error: info };
  }
}

/** Thrown by `RunHandle.result()` when the run was cancelled. */
export class RunCancelledError extends ChibitempoError {
  /** Id of the cancelled run. */
  readonly runId: string;
  /** The cancellation details (`name: "RunCancelled"`, `message`: the reason). */
  readonly info: ErrorInfo;
  /** Structured details (the run id and the cancellation), stored if a workflow fails with this error. */
  readonly data: { run_id: string; error: ErrorInfo };

  constructor(runId: string, info: ErrorInfo) {
    super(`run ${runId} was cancelled: ${info.message}`, { cause: info });
    this.runId = runId;
    this.info = info;
    this.data = { run_id: runId, error: info };
  }
}

/** Thrown by `RunHandle.result({ timeout })` when the run did not finish in time. */
export class WaitTimeoutError extends ChibitempoError {
  /** Id of the run that was waited for (it keeps going). */
  readonly runId: string;
  /** The timeout that elapsed, in milliseconds. */
  readonly timeoutMs: number;

  constructor(runId: string, timeoutMs: number) {
    super(`run ${runId} did not finish within ${timeoutMs} ms`);
    this.runId = runId;
    this.timeoutMs = timeoutMs;
  }
}

/**
 * Throw from a step to fail it immediately, without further retries.
 *
 * @example
 * throw new NonRetryableError('invalid account id', { data: { accountId } });
 */
export class NonRetryableError extends ChibitempoError {
  /** Structured details stored with the step error (must be JSON-serializable). */
  readonly data: unknown;

  constructor(message: string, options?: { cause?: unknown; data?: unknown }) {
    super(message, options?.cause === undefined ? undefined : { cause: options.cause });
    this.data = options?.data;
  }
}

/**
 * The worker no longer holds the lease of a run: it was cancelled, timed out,
 * finished elsewhere, deleted, or the lease expired and another worker took
 * over. Used as the `AbortSignal` reason; the execution stops silently.
 */
export class LeaseLostError extends ChibitempoError {
  /** Id of the run whose lease was lost. */
  readonly runId: string;
  /** The run's status as reported by the server, if known (`null` if deleted). */
  readonly runStatus: RunStatus | null | undefined;

  constructor(runId: string, detail?: string, runStatus?: RunStatus | null) {
    super(`lease of run ${runId} lost${detail ? `: ${detail}` : ''}`);
    this.runId = runId;
    this.runStatus = runStatus;
  }
}

/** `AbortSignal` reason used when a worker shuts down while a run is still executing. */
export class WorkerShutdownError extends ChibitempoError {
  constructor() {
    super('worker is shutting down');
  }
}

/**
 * Workflow code is not deterministic: a step key was reused with a different
 * kind of step (server `409 step_conflict`). The run fails with this error.
 */
export class NonDeterminismError extends ChibitempoError {
  /** The step key that was reused with another kind of step. */
  readonly stepKey: string;
  /** Structured details stored with the run's error. */
  readonly data: { step_key: string };

  constructor(stepKey: string, detail: string) {
    super(`non-deterministic workflow: ${detail}`);
    this.stepKey = stepKey;
    this.data = { step_key: stepKey };
  }
}

/** A step attempt exceeded its `timeout`. Retried according to the step's retry policy. */
export class StepTimeoutError extends ChibitempoError {
  /** Key of the step whose attempt timed out. */
  readonly stepKey: string;
  /** The step's `timeout` in milliseconds. */
  readonly timeoutMs: number;
  /** Structured details stored with the step error. */
  readonly data: { step_key: string; timeout_ms: number };

  constructor(stepKey: string, timeoutMs: number) {
    super(`step "${stepKey}" timed out after ${timeoutMs} ms`);
    this.stepKey = stepKey;
    this.timeoutMs = timeoutMs;
    this.data = { step_key: stepKey, timeout_ms: timeoutMs };
  }
}

/**
 * Thrown into workflow code by `ctx.waitForSignal(name, { timeout })` when no
 * signal arrived in time. The timeout is recorded, so replays throw it again.
 */
export class SignalTimeoutError extends ChibitempoError {
  /** Name of the signal that was waited for. */
  readonly signalName: string;
  /** Key of the signal step (including any `#n` suffix). */
  readonly stepKey: string;
  /** The wait's `timeout` in milliseconds, if known. */
  readonly timeoutMs: number | undefined;
  /** Structured details, stored with the run if the workflow fails with this error. */
  readonly data: { signal: string; step_key: string; timeout_ms: number | null };

  constructor(signalName: string, stepKey: string, timeoutMs: number | undefined) {
    super(
      `signal "${signalName}" was not received ${timeoutMs === undefined ? 'in time' : `within ${timeoutMs} ms`} (step "${stepKey}")`,
    );
    this.signalName = signalName;
    this.stepKey = stepKey;
    this.timeoutMs = timeoutMs;
    this.data = { signal: signalName, step_key: stepKey, timeout_ms: timeoutMs ?? null };
  }
}

/**
 * Thrown by `client.start()` when its `idempotencyKey` already belongs to a
 * run of another workflow. Idempotency keys are unique per server, across all
 * workflows; include the workflow name in the key to keep them apart.
 */
export class IdempotencyConflictError extends ChibitempoError {
  /** The key that is already taken. */
  readonly idempotencyKey: string;
  /** The workflow `start()` was asked to start. */
  readonly workflow: string;
  /** Id of the existing run that owns the key (`undefined` if the server did not say). */
  readonly existingRunId: string | undefined;
  /** Workflow of the existing run (`undefined` if it could not be looked up). */
  readonly existingWorkflow: string | undefined;

  constructor(
    idempotencyKey: string,
    workflow: string,
    existingRunId: string | undefined,
    existingWorkflow: string | undefined,
    options?: ErrorOptions,
  ) {
    const owner =
      existingRunId === undefined
        ? 'a run of another workflow'
        : `run ${existingRunId}${existingWorkflow === undefined ? '' : ` of workflow "${existingWorkflow}"`}`;
    super(
      `idempotency key ${JSON.stringify(idempotencyKey)} already belongs to ${owner}, not to "${workflow}"`,
      options,
    );
    this.idempotencyKey = idempotencyKey;
    this.workflow = workflow;
    this.existingRunId = existingRunId;
    this.existingWorkflow = existingWorkflow;
  }
}

/**
 * The server refused to store a step's output as too large (`413
 * payload_too_large`): the request exceeded its body limit
 * (`--max-body-bytes`), or the output would grow the run's step history
 * beyond `--max-history-bytes`. Retrying would produce the same output, so
 * the step fails at once, without further attempts: workflow code sees a
 * {@link StepFailedError} whose `info.name` is `"StepOutputTooLargeError"`.
 * Return large data by reference (e.g. a key in a blob store) instead.
 */
export class StepOutputTooLargeError extends ChibitempoError {
  /** Key of the step whose output was rejected. */
  readonly stepKey: string;
  /** Structured details stored with the step error (`detail`: the server's explanation). */
  readonly data: { step_key: string; detail: string };

  constructor(stepKey: string, detail: string, options?: ErrorOptions) {
    super(`output of step "${stepKey}" is too large for the server: ${detail}`, options);
    this.stepKey = stepKey;
    this.data = { step_key: stepKey, detail };
  }
}

/** A value that must be stored (input, step output, run output, payload) is not JSON-serializable. */
export class SerializationError extends ChibitempoError {}

/** Maximum stored length of stack traces, to keep error payloads small. */
const MAX_STACK_CHARS = 16 * 1024;
/** Maximum stored length of error messages. */
const MAX_MESSAGE_CHARS = 64 * 1024;
/** Maximum size of an error's `data` as JSON; larger data is replaced by a note. */
const MAX_DATA_CHARS = 64 * 1024;

/**
 * Converts anything that was thrown into the wire representation of an error.
 *
 * `data` is taken from an own `data` property (as on {@link NonRetryableError})
 * if it is JSON-serializable, otherwise from a Node.js style `code` property.
 * Data larger than 64 KiB as JSON is replaced by `{ truncated: true, json_length }`,
 * so that an error carrying e.g. a whole HTTP response body can still be recorded.
 */
export function serializeError(err: unknown): ErrorInfo {
  if (err instanceof Error) {
    const info: ErrorInfo = {
      name: err.name || 'Error',
      message: truncate(err.message, MAX_MESSAGE_CHARS),
    };
    if (typeof err.stack === 'string') {
      info.stack = truncate(err.stack, MAX_STACK_CHARS);
    }
    const record = err as unknown as Record<string, unknown>;
    const data = jsonSafe(record['data']);
    if (data !== undefined) {
      info.data = data;
    } else if (typeof record['code'] === 'string' || typeof record['code'] === 'number') {
      info.data = { code: record['code'] };
    }
    return info;
  }
  if (typeof err === 'string') {
    return { name: 'Error', message: truncate(err, MAX_MESSAGE_CHARS) };
  }
  const data = jsonSafe(err);
  const info: ErrorInfo = { name: 'Error', message: truncate(describe(err), MAX_MESSAGE_CHARS) };
  if (data !== undefined) {
    info.data = data;
  }
  return info;
}

/** Type guard for {@link ErrorInfo}-shaped values. */
export function isErrorInfo(value: unknown): value is ErrorInfo {
  return isRecord(value) && typeof value['name'] === 'string' && typeof value['message'] === 'string';
}

/** `true` if `err` is an {@link ApiError}, optionally with the given code. */
export function isApiError(err: unknown, code?: ErrorCode): err is ApiError {
  return err instanceof ApiError && (code === undefined || err.code === code);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function truncate(s: string, max: number): string {
  return s.length <= max ? s : `${s.slice(0, max)}…`;
}

function describe(value: unknown): string {
  try {
    const json = JSON.stringify(value);
    if (typeof json === 'string') {
      return json;
    }
  } catch {
    // fall through to String()
  }
  return String(value);
}

/**
 * Returns a JSON round-tripped copy of `value` (or a size note if it is larger
 * than {@link MAX_DATA_CHARS}), or `undefined` if it cannot be serialized.
 */
function jsonSafe(value: unknown): unknown {
  if (value === undefined) {
    return undefined;
  }
  try {
    const json = JSON.stringify(value);
    if (json === undefined) {
      return undefined;
    }
    if (json.length > MAX_DATA_CHARS) {
      return { truncated: true, json_length: json.length };
    }
    return JSON.parse(json) as unknown;
  } catch {
    return undefined;
  }
}
