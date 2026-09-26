/**
 * The heartbeat thread of a `Worker` (started by `HeartbeatThread` in
 * `heartbeat.ts`): extends the worker's leases from a `node:worker_threads`
 * thread with its own connection to the server, so that a step that blocks
 * the event loop (a synchronous computation, a huge `JSON.parse`) does not
 * cost the leases of every run of the worker.
 *
 * The main thread tells it which leases to keep alive (`add` / `remove`) and
 * writes a timestamp into a shared buffer every second. While that timestamp
 * is older than `maxEventLoopBlockMs`, the main thread is stuck, and the
 * thread stops extending leases: runs of a process that no longer makes
 * progress go to another worker after all. It says so on stderr at once
 * (its log messages reach the worker's logger only through the stuck main
 * thread). In the same buffer the thread records when it last extended
 * leases and when it last could not run itself (the whole process was
 * stopped), so that the main thread can tell what a block of its event
 * loop cost.
 *
 * Deliberately self-contained: this file imports nothing but Node.js
 * built-ins and uses only TypeScript syntax that type stripping erases, so
 * that Node.js runs it as it is when the SDK is used from its sources (the
 * tests), and as compiled JavaScript from `dist`.
 */

import { writeSync } from 'node:fs';
import http from 'node:http';
import https from 'node:https';
import { isMainThread, type MessagePort, parentPort, workerData } from 'node:worker_threads';

/** Key in `workerData` that marks a heartbeat thread (holding its {@link HeartbeatThreadConfig}). */
export const HEARTBEAT_THREAD_KEY = 'chibitempoHeartbeatThread';

/** Configuration of a heartbeat thread (its `workerData[HEARTBEAT_THREAD_KEY]`). */
export interface HeartbeatThreadConfig {
  /** Server URL without trailing slashes. */
  readonly baseUrl: string;
  readonly token: string | undefined;
  readonly headers: Readonly<Record<string, string>> | undefined;
  readonly workerId: string;
  readonly leaseMs: number;
  /** The thread stops extending leases while the main thread's tick is older than this. */
  readonly maxEventLoopBlockMs: number;
  /**
   * {@link CLOCK_SLOTS} signed 64-bit slots of `process.hrtime.bigint()`
   * nanoseconds (a monotonic clock shared by all threads of the process),
   * see the `CLOCK_*` indices. (A buffer of one slot has the main thread's
   * tick only.)
   */
  readonly clock: SharedArrayBuffer;
  /**
   * How to write the messages about a stuck event loop straight to stderr
   * (as the worker's console logger would; `undefined`: text, from `warn`).
   */
  readonly stderr?: StderrFormat | undefined;
}

/** The format and minimum level of the lines the thread writes to stderr itself. */
export interface StderrFormat {
  readonly format: 'text' | 'json';
  readonly level: 'debug' | 'info' | 'warn' | 'error';
}

/** Slot of {@link HeartbeatThreadConfig.clock}: the main thread's last tick (written every second). */
export const CLOCK_TICK = 0;
/**
 * Slot: when the thread last sent a heartbeat that extended a lease (not
 * right after it could not run itself: that one says nothing about a block).
 */
export const CLOCK_EXTENDED = 1;
/** Slot: when the thread last woke up after it could not run for a while (the whole process was stopped). */
export const CLOCK_STALL_END = 2;
/** Slot: how long (ns) that was. */
export const CLOCK_STALL_NS = 3;
/** Slots of {@link HeartbeatThreadConfig.clock}. */
export const CLOCK_SLOTS = 4;
/**
 * The thread woke up this much later than it planned: it could not run
 * meanwhile (SIGSTOP, a VM pause, swapping, CPU starvation), and neither
 * could the main thread.
 */
export const THREAD_STALL_MS = 250;

/** Messages from the main thread. */
export type ToHeartbeatThread =
  /** Keep this lease alive (replaces an earlier lease of the run). */
  | { readonly type: 'add'; readonly runId: string; readonly leaseId: string }
  /** Stop extending this lease (ignored if the run has another lease by now). */
  | { readonly type: 'remove'; readonly runId: string; readonly leaseId: string };

/** A lease that a heartbeat extended. */
export interface ExtendedLease {
  readonly runId: string;
  readonly leaseId: string;
  /** The new expiry (the server's clock), as the server reported it. */
  readonly expiresAt: string | null;
}

/** Messages to the main thread. */
export type FromHeartbeatThread =
  /** A heartbeat was answered: these leases were extended. */
  | { readonly type: 'extended'; readonly leases: ReadonlyArray<ExtendedLease> }
  /** The server no longer accepts this lease (the thread stopped extending it). */
  | { readonly type: 'lost'; readonly runId: string; readonly leaseId: string; readonly runStatus: string | null }
  /** Something to log with the worker's logger. */
  | {
      readonly type: 'log';
      readonly level: 'debug' | 'info' | 'warn' | 'error';
      readonly message: string;
      readonly fields: Readonly<Record<string, unknown>>;
      /** Already written to stderr (in {@link HeartbeatThreadConfig.stderr}'s format). */
      readonly onStderr?: boolean;
    };

/** A response of the server, as far as the heartbeat needs it. */
export interface HeartbeatHttpResponse {
  readonly status: number;
  /** The parsed JSON body (`undefined` if there was none or it was not JSON). */
  readonly body: unknown;
  /** The `Retry-After` header, if any. */
  readonly retryAfter: string | undefined;
}

/** Sends one JSON `POST` and resolves with the response; rejects when there is none (in time). */
export type HeartbeatHttpPost = (
  path: string,
  body: unknown,
  timeoutMs: number,
  signal: AbortSignal,
) => Promise<HeartbeatHttpResponse>;

/** Heartbeat requests get at least this long (or one heartbeat interval, if shorter). */
const MIN_HEARTBEAT_TIMEOUT_MS = 1_000;
/** While the main thread is stuck, its tick is checked this often. */
const BLOCKED_RECHECK_MS = 1_000;
/** Back-off of failed heartbeats: 100 ms doubling up to 10 s (as the SDK's other transient retries). */
const BACKOFF_INITIAL_MS = 100;
const BACKOFF_MAX_MS = 10_000;
/** A `Retry-After` longer than this is not waited for in one go. */
const MAX_RETRY_AFTER_MS = 60_000;
/** An idle keep-alive connection is closed after this long (before the server's 15 s idle timeout). */
const IDLE_SOCKET_MS = 5_000;

/**
 * Runs the heartbeat loop until `stop` is aborted: every `leaseMs / 3`, one
 * `heartbeat` request for all leases added (and not removed) over `port`.
 * Resolves once stopped. Exported for tests, which run it on the main thread.
 */
export async function runHeartbeatThread(
  port: MessagePort,
  config: HeartbeatThreadConfig,
  stop: AbortSignal,
  post: HeartbeatHttpPost = createHttpPost(config),
  writeStderr: (line: string) => void = writeToStderr,
): Promise<void> {
  /** Lease id per run id. */
  const leases = new Map<string, string>();
  port.on('message', (message: ToHeartbeatThread) => {
    if (message.type === 'add') {
      leases.set(message.runId, message.leaseId);
    } else if (message.type === 'remove' && leases.get(message.runId) === message.leaseId) {
      leases.delete(message.runId);
    }
  });
  const send = (message: FromHeartbeatThread): void => port.postMessage(message);
  const log = (level: 'debug' | 'info' | 'warn' | 'error', message: string, fields: Record<string, unknown>): void =>
    send({ type: 'log', level, message, fields });
  /** Logs, and writes the line to stderr right away (the main thread, which logs, may be stuck). */
  const shout = (level: 'warn' | 'error', message: string, fields: Record<string, unknown>): void => {
    const stderr = config.stderr ?? { format: 'text', level: 'warn' };
    if (LEVELS[level] >= LEVELS[stderr.level]) {
      try {
        writeStderr(`${formatLine(stderr.format, level, message, { ...fields, worker_id: config.workerId })}\n`);
      } catch {
        // Nowhere to report it; the main thread logs it once it runs.
      }
    }
    send({ type: 'log', level, message, fields, onStderr: true });
  };
  const clock = new BigInt64Array(config.clock);
  const record = (slot: number, value: bigint): void => {
    if (slot < clock.length) {
      Atomics.store(clock, slot, value);
    }
  };
  const interval = Math.max(100, Math.floor(config.leaseMs / 3));
  const minTimeout = Math.min(interval, MIN_HEARTBEAT_TIMEOUT_MS);
  // When the last successful heartbeat was sent; leases acquired later expire later.
  let extendedAt = Date.now();
  let failures = 0;
  let retryAfterMs = 0;
  /** Since when (`Date.now()`) the main thread is stuck, while it is. */
  let blockedSince: number | undefined;
  while (!stop.aborted) {
    let delay: number;
    if (blockedSince !== undefined) {
      delay = BLOCKED_RECHECK_MS;
    } else if (failures === 0) {
      delay = extendedAt + interval - Date.now();
    } else {
      delay = Math.min(Math.max(backoff(failures), Math.min(retryAfterMs, MAX_RETRY_AFTER_MS)), interval);
    }
    delay = Math.max(0, delay);
    const sleptFrom = process.hrtime.bigint();
    try {
      await sleep(delay, stop);
    } catch {
      return;
    }
    const now = process.hrtime.bigint();
    // Woken up late: this thread could not run either, so the whole process
    // was stopped (and the main thread's silence meanwhile is no block).
    const stalledNs = now - sleptFrom - BigInt(delay) * 1_000_000n;
    const stalled = stalledNs > BigInt(THREAD_STALL_MS) * 1_000_000n;
    if (stalled) {
      record(CLOCK_STALL_END, now);
      record(CLOCK_STALL_NS, stalledNs);
    }
    const silentNs = now - Atomics.load(clock, CLOCK_TICK) - (stalled ? stalledNs : 0n);
    const blockedMs = Number(silentNs / 1_000_000n);
    if (blockedMs > config.maxEventLoopBlockMs) {
      if (blockedSince === undefined) {
        blockedSince = Date.now() - blockedMs;
        shout(
          'error',
          'the event loop has been blocked for longer than maxEventLoopBlockMs; no longer extending leases, so that other workers can take over the runs of this worker',
          { blocked_ms: blockedMs, max_event_loop_block_ms: config.maxEventLoopBlockMs, leases: leases.size },
        );
      }
      continue;
    }
    if (blockedSince !== undefined) {
      shout('warn', 'the event loop responds again; extending leases again (those that expired meanwhile are lost)', {
        blocked_ms: Date.now() - blockedSince,
      });
      blockedSince = undefined;
    }
    const sent = [...leases];
    const startedAt = Date.now();
    const sentAt = process.hrtime.bigint();
    const timeoutMs = Math.max(minTimeout, Math.min(interval, extendedAt + config.leaseMs - startedAt));
    try {
      const response = await post(
        '/v1/worker/heartbeat',
        { worker_id: config.workerId, leases: sent.map(([runId, leaseId]) => ({ run_id: runId, lease_id: leaseId })) },
        timeoutMs,
        stop,
      );
      if (response.status < 200 || response.status > 299) {
        retryAfterMs = parseRetryAfter(response.retryAfter) ?? 0;
        throw new Error(`${response.status}${describeProblem(response.body)}`);
      }
      extendedAt = startedAt;
      failures = 0;
      retryAfterMs = 0;
      const byRun = new Map(sent);
      const extended: ExtendedLease[] = [];
      for (const lease of leaseStatuses(response.body)) {
        const leaseId = byRun.get(lease.runId);
        if (leaseId === undefined) {
          continue;
        }
        if (lease.ok) {
          extended.push({ runId: lease.runId, leaseId, expiresAt: lease.expiresAt });
        } else {
          if (leases.get(lease.runId) === leaseId) {
            leases.delete(lease.runId);
          }
          send({ type: 'lost', runId: lease.runId, leaseId, runStatus: lease.runStatus });
        }
      }
      if (extended.length > 0) {
        if (!stalled) {
          record(CLOCK_EXTENDED, sentAt);
        }
        send({ type: 'extended', leases: extended });
      }
    } catch (err) {
      if (stop.aborted) {
        return;
      }
      failures++;
      log(failures === 1 || failures % 10 === 0 ? 'warn' : 'debug', 'heartbeat failed, retrying', {
        error: { name: err instanceof Error ? err.name : 'Error', message: describe(err) },
        failures,
        leases_expire_in_ms: extendedAt + config.leaseMs - Date.now(),
      });
    }
  }
}

/** One entry of a heartbeat response. */
interface LeaseStatus {
  readonly runId: string;
  readonly ok: boolean;
  readonly expiresAt: string | null;
  readonly runStatus: string | null;
}

/** The `leases` of a heartbeat response body (entries that do not look right are skipped). */
function leaseStatuses(body: unknown): LeaseStatus[] {
  const leases = isRecord(body) && Array.isArray(body['leases']) ? (body['leases'] as unknown[]) : [];
  const result: LeaseStatus[] = [];
  for (const lease of leases) {
    if (isRecord(lease) && typeof lease['run_id'] === 'string' && typeof lease['ok'] === 'boolean') {
      result.push({
        runId: lease['run_id'],
        ok: lease['ok'],
        expiresAt: typeof lease['lease_expires_at'] === 'string' ? lease['lease_expires_at'] : null,
        runStatus: typeof lease['run_status'] === 'string' ? lease['run_status'] : null,
      });
    }
  }
  return result;
}

/**
 * A JSON `POST` over `node:http` / `node:https` with one keep-alive
 * connection (closed after {@link IDLE_SOCKET_MS} idle), with the token and
 * headers of the worker's client.
 */
export function createHttpPost(config: HeartbeatThreadConfig): HeartbeatHttpPost {
  const secure = new URL(config.baseUrl).protocol === 'https:';
  const agentOptions = { keepAlive: true, maxSockets: 1, timeout: IDLE_SOCKET_MS };
  const agent = secure ? new https.Agent(agentOptions) : new http.Agent(agentOptions);
  return (path, body, timeoutMs, signal) =>
    new Promise<HeartbeatHttpResponse>((resolve, reject) => {
      const payload = Buffer.from(JSON.stringify(body));
      const headers: Record<string, string> = {
        ...config.headers,
        'content-type': 'application/json',
        accept: 'application/json',
        'content-length': String(payload.byteLength),
      };
      if (config.token) {
        headers['authorization'] = `Bearer ${config.token}`;
      }
      const request = (secure ? https : http).request(`${config.baseUrl}${path}`, {
        method: 'POST',
        headers,
        agent,
        signal,
      });
      const timer = setTimeout(() => request.destroy(new Error(`request timed out after ${timeoutMs} ms`)), timeoutMs);
      const fail = (err: unknown): void => {
        clearTimeout(timer);
        reject(err);
      };
      request.on('error', fail);
      request.on('response', (response) => {
        const chunks: Buffer[] = [];
        response.on('data', (chunk: Buffer) => chunks.push(chunk));
        response.on('error', fail);
        response.on('close', () => {
          if (!response.complete) {
            fail(new Error('the connection closed before the response body was complete'));
          }
        });
        response.on('end', () => {
          clearTimeout(timer);
          let parsed: unknown;
          try {
            parsed = chunks.length === 0 ? undefined : JSON.parse(Buffer.concat(chunks).toString('utf8'));
          } catch {
            parsed = undefined;
          }
          const retryAfter = response.headers['retry-after'];
          resolve({ status: response.statusCode ?? 0, body: parsed, retryAfter });
        });
      });
      request.end(payload);
    });
}

const LEVELS: Readonly<Record<'debug' | 'info' | 'warn' | 'error', number>> = {
  debug: 10,
  info: 20,
  warn: 30,
  error: 40,
};

/** Writes to file descriptor 2 at once (the thread's `process.stderr` goes through the main thread). */
function writeToStderr(line: string): void {
  writeSync(2, line);
}

/**
 * One log line as the SDK's console logger writes it (`logger.ts`, which
 * this file does not import): `text` or `json`, fields of plain values.
 */
export function formatLine(
  format: 'text' | 'json',
  level: 'debug' | 'info' | 'warn' | 'error',
  message: string,
  fields: Record<string, unknown>,
): string {
  const time = new Date().toISOString();
  if (format === 'json') {
    return JSON.stringify({ time, level, msg: message, ...fields });
  }
  let line = `${time} ${level.toUpperCase().padEnd(5)} ${message}`;
  for (const [key, value] of Object.entries(fields)) {
    if (value !== undefined) {
      line += ` ${key}=${typeof value === 'string' && /^[\w.:/@#-]+$/.test(value) ? value : JSON.stringify(value)}`;
    }
  }
  return line;
}

/** Resolves after `ms`, or rejects as soon as `signal` is aborted. */
function sleep(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    if (signal.aborted) {
      reject(signal.reason);
      return;
    }
    const onAbort = (): void => {
      clearTimeout(timer);
      reject(signal.reason);
    };
    const timer = setTimeout(() => {
      signal.removeEventListener('abort', onAbort);
      resolve();
    }, ms);
    signal.addEventListener('abort', onAbort, { once: true });
  });
}

/** Exponential back-off with equal jitter for the `failures`-th consecutive failure. */
function backoff(failures: number): number {
  const d = Math.min(BACKOFF_INITIAL_MS * 2 ** Math.min(Math.max(0, failures - 1), 30), BACKOFF_MAX_MS);
  return Math.round(d / 2 + (d / 2) * Math.random());
}

/**
 * `Retry-After` (delay-seconds or an HTTP date) in milliseconds, or
 * `undefined` (as `parseRetryAfter` in `transport.ts`, which this file does
 * not import).
 */
function parseRetryAfter(value: string | undefined): number | undefined {
  const text = value?.trim();
  if (text === undefined || text === '') {
    return undefined;
  }
  if (/^\d+$/.test(text)) {
    return Number(text) * 1000;
  }
  const date = /^[A-Za-z]/.test(text) ? Date.parse(text) : Number.NaN;
  return Number.isNaN(date) ? undefined : Math.max(0, date - Date.now());
}

function describeProblem(body: unknown): string {
  if (isRecord(body) && typeof body['code'] === 'string' && typeof body['detail'] === 'string') {
    return ` ${body['code']}: ${body['detail']}`;
  }
  return '';
}

function describe(err: unknown): string {
  if (err instanceof Error) {
    const cause = err.cause instanceof Error ? `: ${err.cause.message}` : '';
    return `${err.message}${cause}`;
  }
  return String(err);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

// Started as a heartbeat thread: run until the main thread terminates it.
if (!isMainThread && parentPort !== null && isRecord(workerData) && HEARTBEAT_THREAD_KEY in workerData) {
  const config = workerData[HEARTBEAT_THREAD_KEY] as HeartbeatThreadConfig;
  void runHeartbeatThread(parentPort, config, new AbortController().signal);
}
