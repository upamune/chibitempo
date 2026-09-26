import { existsSync } from 'node:fs';
import { type IntervalHistogram, monitorEventLoopDelay } from 'node:perf_hooks';
import { fileURLToPath } from 'node:url';
import { Worker as ThreadWorker } from 'node:worker_threads';
import {
  CLOCK_EXTENDED,
  CLOCK_SLOTS,
  CLOCK_STALL_END,
  CLOCK_TICK,
  type ExtendedLease,
  type FromHeartbeatThread,
  HEARTBEAT_THREAD_KEY,
  type HeartbeatThreadConfig,
  type StderrFormat,
  type ToHeartbeatThread,
} from './heartbeat-thread.js';
import type { ConnectionInfo } from './transport.js';

/** How often the main thread tells the heartbeat thread that its event loop runs. */
const TICK_MS = 1_000;

/**
 * Time the heartbeat thread gets, after the event loop ran again, to record
 * that it could not run itself either (see {@link HeartbeatThread.activityDuring}).
 */
export const BLOCK_SETTLE_MS = 250;

/**
 * The heartbeat thread's script next to this module: the compiled file in
 * `dist`, or, when the SDK runs from its sources (the tests), the TypeScript
 * file, which Node.js runs with type stripping. `undefined` if neither is
 * there (e.g. the SDK was bundled into one file).
 */
export function heartbeatThreadScript(): URL | undefined {
  for (const url of [
    new URL('./heartbeat-thread.js', import.meta.url),
    new URL('./heartbeat-thread.ts', import.meta.url),
  ]) {
    if (url.protocol === 'file:' && existsSync(fileURLToPath(url))) {
      return url;
    }
  }
  return undefined;
}

/** Options of {@link HeartbeatThread}. */
export interface HeartbeatThreadOptions {
  readonly connection: ConnectionInfo;
  readonly workerId: string;
  readonly leaseMs: number;
  readonly maxEventLoopBlockMs: number;
  /** How the thread writes its messages about a stuck event loop to stderr itself (see `HeartbeatThreadConfig`). */
  readonly stderr?: StderrFormat | undefined;
  /** A heartbeat extended these leases. */
  readonly onExtended: (leases: ReadonlyArray<ExtendedLease>) => void;
  /** The server no longer accepts a lease. */
  readonly onLost: (runId: string, leaseId: string, runStatus: string | null) => void;
  /** The thread has something to log (`onStderr`: it wrote it to stderr already, in the `stderr` format). */
  readonly onLog: (
    level: 'debug' | 'info' | 'warn' | 'error',
    message: string,
    fields: Record<string, unknown>,
    onStderr: boolean,
  ) => void;
  /** The thread could not be started or died (it is gone; called at most once, never after {@link HeartbeatThread.stop}). */
  readonly onFailure: (error: unknown) => void;
  /** The script to run (tests). Default {@link heartbeatThreadScript}. */
  readonly script?: URL | undefined;
}

/**
 * What the heartbeat thread did while the event loop was blocked (see
 * {@link HeartbeatThread.activityDuring}).
 * - `stopped`: it could not run either: the whole process was stopped or
 *   frozen (SIGSTOP, a VM pause, swapping), so no lease was extended.
 * - `extended`: it extended the leases meanwhile.
 * - `silent`: it ran, but no heartbeat extended a lease (the server did not
 *   answer in time, or there was no lease to extend).
 */
export type BlockActivity = 'stopped' | 'extended' | 'silent';

/**
 * Runs the heartbeat loop of a worker on a `node:worker_threads` thread (see
 * `heartbeat-thread.ts`), and keeps telling it, through a shared buffer,
 * that this thread's event loop still runs.
 */
export class HeartbeatThread {
  private readonly options: HeartbeatThreadOptions;
  private readonly thread: ThreadWorker;
  private readonly clock: BigInt64Array;
  private readonly ticker: ReturnType<typeof setInterval>;
  private readonly exited: Promise<void>;
  private stopped = false;
  private failed = false;

  /**
   * Starts the thread.
   *
   * @throws if it cannot be started (no script, no worker threads); a
   *   failure while it starts (e.g. the script does not load) is reported
   *   to `onFailure` instead.
   */
  constructor(options: HeartbeatThreadOptions) {
    this.options = options;
    const script = options.script ?? heartbeatThreadScript();
    if (script === undefined) {
      throw new Error(`the heartbeat thread script was not found next to ${import.meta.url}`);
    }
    const buffer = new SharedArrayBuffer(BigInt64Array.BYTES_PER_ELEMENT * CLOCK_SLOTS);
    this.clock = new BigInt64Array(buffer);
    this.tick();
    const config: HeartbeatThreadConfig = {
      baseUrl: options.connection.baseUrl,
      token: options.connection.token,
      headers: options.connection.headers,
      workerId: options.workerId,
      leaseMs: options.leaseMs,
      maxEventLoopBlockMs: options.maxEventLoopBlockMs,
      clock: buffer,
      stderr: options.stderr,
    };
    this.thread = new ThreadWorker(script, {
      name: 'chibitempo-heartbeat',
      workerData: { [HEARTBEAT_THREAD_KEY]: config },
    });
    this.ticker = setInterval(() => this.tick(), TICK_MS);
    this.ticker.unref();
    this.thread.on('message', (message: FromHeartbeatThread) => this.receive(message));
    this.thread.on('error', (err) => this.fail(err));
    this.exited = new Promise((resolve) => {
      this.thread.once('exit', (code) => {
        clearInterval(this.ticker);
        this.fail(new Error(`the heartbeat thread exited with code ${code}`));
        resolve();
      });
    });
  }

  /** Keeps the lease of a run alive (replacing an earlier lease of the run). */
  add(runId: string, leaseId: string): void {
    this.send({ type: 'add', runId, leaseId });
  }

  /** Stops extending a lease (unless the run has another lease by now). */
  remove(runId: string, leaseId: string): void {
    this.send({ type: 'remove', runId, leaseId });
  }

  /** Stops the thread; resolves once it has exited. */
  async stop(): Promise<void> {
    this.stopped = true;
    clearInterval(this.ticker);
    await this.thread.terminate();
    await this.exited;
  }

  /**
   * What the thread did while the event loop was blocked for `blockedMs`
   * (see {@link blockActivity}). The thread records that it could not run
   * itself only once it runs again, so a `silent` answer right after the
   * event loop ran again is not final: ask again {@link BLOCK_SETTLE_MS}
   * later, with `settled`.
   *
   * @param settled Asked {@link BLOCK_SETTLE_MS} after
   *   {@link EventLoopDelayMonitor} reported the block: the block may have
   *   begun up to one check interval, plus that, earlier than `blockedMs`
   *   ago. Without it, only what happened within the last `blockedMs` counts
   *   (nothing from before the block).
   */
  activityDuring(blockedMs: number, settled = false): BlockActivity {
    const slackMs = settled ? TICK_MS + BLOCK_SETTLE_MS : 0;
    return blockActivity(this.clock, process.hrtime.bigint(), blockedMs, slackMs);
  }

  /** Records that the event loop runs (see `HeartbeatThreadConfig.clock`). */
  private tick(): void {
    Atomics.store(this.clock, CLOCK_TICK, process.hrtime.bigint());
  }

  private send(message: ToHeartbeatThread): void {
    if (!this.stopped && !this.failed) {
      this.thread.postMessage(message);
    }
  }

  private receive(message: FromHeartbeatThread): void {
    if (this.stopped) {
      return;
    }
    switch (message.type) {
      case 'extended':
        this.options.onExtended(message.leases);
        break;
      case 'lost':
        this.options.onLost(message.runId, message.leaseId, message.runStatus);
        break;
      case 'log':
        this.options.onLog(message.level, message.message, { ...message.fields }, message.onStderr === true);
        break;
    }
  }

  private fail(error: unknown): void {
    if (this.stopped || this.failed) {
      return;
    }
    this.failed = true;
    clearInterval(this.ticker);
    void this.thread.terminate();
    this.options.onFailure(error);
  }
}

/**
 * {@link HeartbeatThread.activityDuring} on the thread's `clock` at `now`
 * (`process.hrtime.bigint()`): the block began no earlier than `blockedMs +
 * slackMs` before `now`.
 */
export function blockActivity(clock: BigInt64Array, now: bigint, blockedMs: number, slackMs: number): BlockActivity {
  const since = now - BigInt(Math.round(blockedMs + slackMs)) * 1_000_000n;
  if (Atomics.load(clock, CLOCK_STALL_END) >= since) {
    return 'stopped';
  }
  return Atomics.load(clock, CLOCK_EXTENDED) >= since ? 'extended' : 'silent';
}

/**
 * Watches the event loop's delay (`perf_hooks.monitorEventLoopDelay`) and
 * checks about once a second whether it was blocked for longer than
 * `thresholdMs` since the last report.
 */
export class EventLoopDelayMonitor {
  private readonly histogram: IntervalHistogram;
  private readonly timer: ReturnType<typeof setInterval>;

  /**
   * @param onCheck Called on every check: with the longest delay (ms) if it
   *   exceeded `thresholdMs`, otherwise with `undefined`.
   * @throws if the runtime cannot monitor the event loop's delay.
   */
  constructor(thresholdMs: number, onCheck: (blockedMs: number | undefined) => void, checkEveryMs = TICK_MS) {
    this.histogram = monitorEventLoopDelay({ resolution: 20 });
    this.histogram.enable();
    this.timer = setInterval(() => {
      const maxMs = this.histogram.max / 1e6;
      if (maxMs <= thresholdMs) {
        onCheck(undefined);
        return;
      }
      // Reset only once a delay was reported: when the event loop was
      // blocked, this check may run before the histogram has recorded the
      // delay, and a reset would drop it.
      this.histogram.reset();
      onCheck(Math.round(maxMs));
    }, checkEveryMs);
    this.timer.unref();
  }

  stop(): void {
    clearInterval(this.timer);
    this.histogram.disable();
  }
}
