/**
 * Rate limits for the output lines of shell steps written to the log.
 *
 * A command can write lines far faster than a log can take them (`tar -v`,
 * `rsync -av`): formatting and buffering them all costs the worker memory
 * and CPU its other runs need (a million lines exhausted a 384 MB heap),
 * and journald drops a service's messages beyond 10,000 per 30 s anyway,
 * other jobs' included. So each step may log {@link STEP_LINES_PER_S} lines
 * per second (bursts of {@link STEP_BURST}), the whole process
 * {@link PROCESS_LINES_PER_S} (bursts of {@link PROCESS_BURST}: at most
 * 9,500 lines per 30 s), and no lines are logged while more than
 * {@link MAX_STDOUT_BACKLOG} bytes wait to be written to stdout. Lines over
 * the limits are dropped and counted; every {@link REPORT_INTERVAL_MS} (and
 * when the command ends) one line says how many. The recorded output tail
 * of a step does not depend on any of this.
 */

/** Output lines a step may log per second (sustained). */
export const STEP_LINES_PER_S = 100;
/** Output lines a step may log at once. */
export const STEP_BURST = 1_000;
/** Output lines all steps of the process together may log per second. */
export const PROCESS_LINES_PER_S = 250;
/** Output lines all steps of the process together may log at once. */
export const PROCESS_BURST = 2_000;
/** Bytes waiting to be written to stdout above which no output lines are logged. */
export const MAX_STDOUT_BACKLOG = 1024 * 1024;
/** How often the number of lines not logged is reported (at most). */
export const REPORT_INTERVAL_MS = 5_000;

/** A monotonic clock in milliseconds. */
export type Clock = () => number;

const monotonic: Clock = () => performance.now();

/** A token bucket: `rate` tokens per second, holding at most `burst`; starts full. */
export class TokenBucket {
  private tokens: number;
  private last: number;

  constructor(
    private readonly rate: number,
    private readonly burst: number,
    private readonly now: Clock = monotonic,
  ) {
    this.tokens = burst;
    this.last = now();
  }

  /** Whether a token is available (without taking it). */
  available(): boolean {
    this.refill();
    return this.tokens >= 1;
  }

  /** Takes a token if one is available. */
  take(): boolean {
    if (!this.available()) {
      return false;
    }
    this.tokens -= 1;
    return true;
  }

  private refill(): void {
    const now = this.now();
    this.tokens = Math.min(this.burst, this.tokens + ((now - this.last) / 1000) * this.rate);
    this.last = now;
  }
}

/** The bucket shared by all steps of this process. */
const processBucket = new TokenBucket(PROCESS_LINES_PER_S, PROCESS_BURST);

/** Options of {@link OutputLogLimiter} (for tests; the defaults are the documented limits). */
export interface OutputLogLimiterOptions {
  readonly rate?: number;
  readonly burst?: number;
  /** Bucket shared with other limiters. Default: the process-wide one. */
  readonly shared?: TokenBucket;
  /** Bytes waiting to be written to the log. Default: `process.stdout.writableLength`. */
  readonly backlog?: () => number;
  readonly clock?: Clock;
  readonly reportIntervalMs?: number;
}

type Stream = 'stdout' | 'stderr';

/**
 * Passes the output lines of one step to `log` within the limits (see the
 * module documentation) and reports the lines it dropped to `report`, per
 * stream, at most every {@link REPORT_INTERVAL_MS} and on {@link end}.
 */
export class OutputLogLimiter {
  private readonly bucket: TokenBucket;
  private readonly shared: TokenBucket;
  private readonly backlog: () => number;
  private readonly reportIntervalMs: number;
  private readonly dropped: Record<Stream, number> = { stdout: 0, stderr: 0 };
  private timer: ReturnType<typeof setTimeout> | undefined;

  constructor(
    private readonly log: (stream: Stream, line: string) => void,
    private readonly report: (stream: Stream, dropped: number) => void,
    options: OutputLogLimiterOptions = {},
  ) {
    const clock = options.clock ?? monotonic;
    this.bucket = new TokenBucket(options.rate ?? STEP_LINES_PER_S, options.burst ?? STEP_BURST, clock);
    this.shared = options.shared ?? processBucket;
    this.backlog = options.backlog ?? (() => process.stdout.writableLength);
    this.reportIntervalMs = options.reportIntervalMs ?? REPORT_INTERVAL_MS;
  }

  /** One output line of the command. */
  line(stream: Stream, line: string): void {
    if (this.backlog() <= MAX_STDOUT_BACKLOG && this.bucket.available() && this.shared.available()) {
      this.bucket.take();
      this.shared.take();
      this.log(stream, line);
      return;
    }
    this.dropped[stream]++;
    this.timer ??= setTimeout(() => {
      this.timer = undefined;
      this.flush();
    }, this.reportIntervalMs).unref();
  }

  /** The command has ended: reports what was dropped since the last report. */
  end(): void {
    clearTimeout(this.timer);
    this.timer = undefined;
    this.flush();
  }

  private flush(): void {
    for (const stream of ['stdout', 'stderr'] as const) {
      const dropped = this.dropped[stream];
      if (dropped > 0) {
        this.dropped[stream] = 0;
        this.report(stream, dropped);
      }
    }
  }
}
