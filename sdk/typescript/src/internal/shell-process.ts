import { type ChildProcess, spawn } from 'node:child_process';
import { constants } from 'node:fs';
import { access, readFile, stat, writeFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import type { Duplex } from 'node:stream';
import { StringDecoder } from 'node:string_decoder';
import { ChibitempoError } from '../errors.js';
import { setLongTimeout } from './async.js';

/** Default number of bytes of stdout / stderr kept for the step output (each). */
export const DEFAULT_TAIL_BYTES = 4096;
/** Default time between SIGTERM and SIGKILL when a command is stopped. */
export const DEFAULT_KILL_GRACE_MS = 10_000;
/**
 * Default `oom_score_adj` of commands (Linux; only ever raised): under memory
 * pressure the kernel kills a command rather than the worker running it.
 */
export const DEFAULT_OOM_SCORE_ADJ = 500;
/** Longest line handed to the output callback; longer lines are split. */
const MAX_LINE_CHARS = 8192;
/** After the command exited, how long its output pipes may stay open (held by a process outside its group). */
export const PIPE_DRAIN_MS = 2_000;
/** The shell that runs command lines and the orphan guard. */
const SHELL = '/bin/sh';
/** Where a program without `/` is looked up when the command's environment has no `PATH` (that of dash, a superset of execvp's). */
const DEFAULT_PATH = '/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin';

/**
 * The orphan guard, run as `/bin/sh -c GUARD_SCRIPT chibitempo-guard <kill
 * grace in s> <oom_score_adj or ""> <program> <args...>` with fd 3 a pipe
 * (socket) to this process that only this process holds the other end of.
 *
 * It raises its own `oom_score_adj` (inherited by the command), forks the
 * guard, closes fd 3 and executes the command in its place, so the command
 * keeps the pid, process group, exit status and signal handling it would
 * have had without it. The guard is forked from a subshell that exits at
 * once, so it is no child of the command (a command that waits for all its
 * children never waits for it); it stays in the command's process group,
 * away from the output pipes and the working directory, ignoring SIGHUP,
 * SIGINT and SIGTERM, and blocks reading fd 3. When the command has ended,
 * this process writes `ok` (and kills the group anyway): the guard exits.
 * When this process dies without stopping the command (SIGKILL, OOM kill,
 * a crash), the kernel closes its end, the read sees end-of-file, and the
 * guard sends SIGTERM to its process group (the command and everything it
 * started there), then SIGKILL after the kill grace period, itself
 * included. Without it, such commands would keep running with nobody to
 * record their results, next to the new attempt of their step.
 */
const GUARD_SCRIPT = `g=$1 a=$2; shift 2
[ -z "$a" ] || { IFS= read -r o </proc/self/oom_score_adj && [ "$o" -lt "$a" ] && echo "$a" >/proc/self/oom_score_adj; } 2>/dev/null
( ( trap '' HUP INT TERM; cd /; exec </dev/null >/dev/null 2>&1; PATH=/usr/bin:/bin:$PATH
IFS= read -r v <&3; [ "$v" = ok ] || { kill -s TERM 0; sleep "$g" || sleep "\${g%.*}"; kill -s KILL 0; } ) & )
exec 3<&-; exec "$@"`;

/** The `$0` of the guard shell (shown by `ps`). */
const GUARD_NAME = 'chibitempo-guard';

/**
 * The arguments of `/bin/sh` that run `file` with `args` under the orphan
 * guard ({@link GUARD_SCRIPT}; fd 3 must be the guard's pipe).
 */
export function guardArgs(
  file: string,
  args: readonly string[],
  killGraceMs: number,
  oomScoreAdj: number | null,
): string[] {
  return [
    '-c',
    GUARD_SCRIPT,
    GUARD_NAME,
    String(killGraceMs / 1000),
    oomScoreAdj === null ? '' : String(oomScoreAdj),
    file,
    ...args,
  ];
}

/**
 * A command failed: it exited with a non-zero code, was killed by a signal,
 * timed out or could not be started. Retryable like any other step error;
 * `data` carries the exit code, signal and the tails of its output.
 */
export class ShellCommandFailed extends ChibitempoError {
  /** Structured details, stored with the step error. */
  readonly data: ShellCommandFailure;

  constructor(message: string, data: ShellCommandFailure) {
    super(message);
    this.data = data;
    // Where in the runner it was thrown says nothing about the command.
    this.stack = `${this.name}: ${message}`;
  }
}

/** The `data` of a {@link ShellCommandFailed} error. */
export interface ShellCommandFailure {
  /** Exit code, or `null` if the command was killed by a signal or did not start. */
  readonly exitCode: number | null;
  /** Signal that killed the command (e.g. `"SIGKILL"`), or `null`. */
  readonly signal: string | null;
  /** `true` if the command was stopped because its `timeout` elapsed. */
  readonly timedOut: boolean;
  /** How long the command ran, in milliseconds. */
  readonly durationMs: number;
  /** The end of what the command wrote to stdout (UTF-8, at most the tail size in bytes). */
  readonly stdoutTail: string;
  /** The end of what the command wrote to stderr. */
  readonly stderrTail: string;
  /** Error code of a command that could not be started (e.g. `"ENOENT"`). */
  readonly code?: string;
}

/** What a successful command produced (the recorded step output of a shell step). */
export interface ShellCommandResult {
  /** Always `0` (other exit codes fail the command). */
  readonly exitCode: number;
  /** How long the command ran, in milliseconds. */
  readonly durationMs: number;
  /** The end of what the command wrote to stdout (UTF-8, at most the tail size in bytes). */
  readonly stdoutTail: string;
  /** The end of what the command wrote to stderr. */
  readonly stderrTail: string;
}

/**
 * Environment variables of the worker's process that commands do not
 * inherit: the worker's own credentials. (`CHIBITEMPO_AUTH_TOKEN_FILE` and
 * `CHIBITEMPO_URL` stay, so that a command can start other runs with a
 * token the operator chose to share through a file.)
 */
export const WITHHELD_ENV: readonly string[] = ['CHIBITEMPO_AUTH_TOKEN'];

/** `process.env` without the {@link WITHHELD_ENV} variables. */
export function inheritedEnv(): Record<string, string | undefined> {
  const env: Record<string, string | undefined> = { ...process.env };
  for (const name of WITHHELD_ENV) {
    delete env[name];
  }
  return env;
}

/** Options of {@link runShellCommand}. */
export interface ShellCommandOptions {
  /** A command line run with `/bin/sh -c`, or an argument vector executed directly (no shell). */
  readonly run: string | readonly string[];
  /** Working directory. Default: the current directory of the process. */
  readonly cwd?: string | undefined;
  /**
   * The complete environment of the command. Default: `process.env` without
   * `CHIBITEMPO_AUTH_TOKEN` (the worker's API token is not handed to
   * commands; pass it here explicitly if a command needs it).
   */
  readonly env?: Readonly<Record<string, string | undefined>> | undefined;
  /** Stop the command (like an abort) after this many milliseconds and fail with `timedOut`. */
  readonly timeoutMs?: number | undefined;
  /** Time between SIGTERM and SIGKILL when the command is stopped. Default 10 s. */
  readonly killGraceMs?: number | undefined;
  /** Bytes of stdout and of stderr kept for the result (each). Default 4096. */
  readonly tailBytes?: number | undefined;
  /**
   * `oom_score_adj` of the command (Linux, best effort; a higher inherited
   * value is kept). Default 500, so that under memory pressure the kernel
   * kills the command rather than this process; `null`: leave it as
   * inherited.
   */
  readonly oomScoreAdj?: number | null | undefined;
  /**
   * Stops the command: SIGTERM to its process group, SIGKILL after
   * `killGraceMs`. The returned promise then rejects with `signal.reason`
   * once the command has exited.
   */
  readonly signal?: AbortSignal | undefined;
  /** Receives the command's output line by line (without the line break). */
  readonly onOutput?: ((stream: 'stdout' | 'stderr', line: string) => void) | undefined;
}

/**
 * Runs a command in its own process group and waits for it.
 *
 * The command gets `/dev/null` as stdin; stdout and stderr are piped: their
 * lines go to `onOutput` and their last `tailBytes` bytes (cut at a UTF-8
 * character boundary) are returned. When the command exits, processes it
 * left behind in its process group are killed, so a finished command leaves
 * nothing running. A process that has moved to a session of its own by
 * then is not affected, but the output pipes are closed 2 s after the
 * command exited, so it must not hold them. Detach it with all three
 * standard streams redirected, and so that the command returns only once
 * it has left the group: `setsid -f -w sh -c 'daemon </dev/null >/dev/null
 * 2>&1 &' </dev/null >/dev/null 2>&1` (`setsid -w` waits for the new
 * session's shell, which has started the daemon in the background; plain
 * `setsid -f` returns right after forking, and `setsid daemon &` at once,
 * so the command can exit, and the group be killed, before the daemon has
 * left it). Stopping it (`signal`, `timeoutMs`) sends SIGTERM to the whole
 * group and SIGKILL after `killGraceMs`; the promise settles only once the
 * command has exited.
 *
 * If this process dies while the command runs (SIGKILL, OOM kill), the
 * command does not outlive it for long: a small `/bin/sh` guard in the
 * command's process group notices that its pipe to this process was
 * closed and stops the group, SIGTERM and SIGKILL after `killGraceMs`. (The
 * command itself is executed in place of the guard's shell, so it keeps its
 * pid and exit status. Commands run unguarded without `/bin/sh`, and where
 * this process is PID 1 of a container, whose end kills them anyway.)
 *
 * @throws {ShellCommandFailed} if the command exits with a non-zero code, is
 *   killed by a signal, times out or cannot be started.
 */
export async function runShellCommand(options: ShellCommandOptions): Promise<ShellCommandResult> {
  const tailBytes = options.tailBytes ?? DEFAULT_TAIL_BYTES;
  const killGraceMs = options.killGraceMs ?? DEFAULT_KILL_GRACE_MS;
  const signal = options.signal;
  signal?.throwIfAborted();
  const [file, ...args] = typeof options.run === 'string' ? ['/bin/sh', '-c', options.run] : options.run;
  const stdout = new TailBuffer(tailBytes);
  const stderr = new TailBuffer(tailBytes);
  const startedAt = Date.now();
  const failure = (message: string, extra: Partial<ShellCommandFailure>): ShellCommandFailed =>
    new ShellCommandFailed(message, {
      exitCode: null,
      signal: null,
      timedOut: false,
      durationMs: Date.now() - startedAt,
      stdoutTail: stdout.toString(),
      stderrTail: stderr.toString(),
      ...extra,
    });

  if (file === undefined || file === '') {
    throw failure('empty command', { code: 'EINVAL' });
  }
  if (options.cwd !== undefined) {
    // Otherwise spawn reports a missing directory as a missing /bin/sh.
    const info = await stat(options.cwd).catch(() => undefined);
    if (!info?.isDirectory()) {
      throw failure(`working directory ${options.cwd} does not exist`, { code: 'ENOENT' });
    }
  }
  const env = options.env ?? inheritedEnv();
  const oomScoreAdj = options.oomScoreAdj === undefined ? DEFAULT_OOM_SCORE_ADJ : options.oomScoreAdj;
  if (oomScoreAdj !== null && !(Number.isInteger(oomScoreAdj) && oomScoreAdj >= -1000 && oomScoreAdj <= 1000)) {
    throw new RangeError(`oomScoreAdj must be an integer between -1000 and 1000 or null, got ${oomScoreAdj}`);
  }
  // A program named like an option would be taken for one by bash's `exec`.
  const guarded = !file.startsWith('-') && (await guardAvailable());
  if (guarded) {
    // The guard's shell executes the program: report a missing one as
    // spawn would have, not as a shell error.
    const problem = await cannotExecute(file, env['PATH'], options.cwd);
    if (problem !== undefined) {
      throw failure(`command could not be started: spawn ${file} ${problem}`, { code: problem });
    }
  }
  signal?.throwIfAborted();

  let child: ChildProcess;
  try {
    child = guarded
      ? spawn(SHELL, guardArgs(file, args, killGraceMs, oomScoreAdj), {
          cwd: options.cwd,
          env: env as NodeJS.ProcessEnv,
          // fd 3: the guard's pipe.
          stdio: ['ignore', 'pipe', 'pipe', 'pipe'],
          // A new session and process group, so the whole tree can be signalled.
          detached: true,
        })
      : spawn(file, args, {
          cwd: options.cwd,
          env: env as NodeJS.ProcessEnv,
          stdio: ['ignore', 'pipe', 'pipe'],
          detached: true,
        });
  } catch (err) {
    throw failure(`command could not be started: ${describe(err)}`, { code: errorCode(err) });
  }
  const guard = guarded ? (child.stdio[3] as Duplex | null | undefined) : undefined;
  // EPIPE if the guard is gone (killed with the group): nothing to do.
  guard?.on('error', () => {});
  if (!guarded && oomScoreAdj !== null && child.pid !== undefined) {
    void raiseOomScoreAdj(child.pid, oomScoreAdj);
  }

  const lines = {
    stdout: new LineSplitter((line) => options.onOutput?.('stdout', line)),
    stderr: new LineSplitter((line) => options.onOutput?.('stderr', line)),
  };
  child.stdout?.on('data', (chunk: Buffer) => {
    stdout.push(chunk);
    lines.stdout.push(chunk);
  });
  child.stderr?.on('data', (chunk: Buffer) => {
    stderr.push(chunk);
    lines.stderr.push(chunk);
  });

  const pid = child.pid;
  let stopReason: 'abort' | 'timeout' | undefined;
  let cancelKill: (() => void) | undefined;
  let exited = false;
  const signalGroup = (sig: NodeJS.Signals): void => {
    if (pid === undefined) {
      return;
    }
    try {
      process.kill(-pid, sig);
    } catch {
      // ESRCH: the group is gone.
    }
  };
  const stop = (reason: 'abort' | 'timeout'): void => {
    if (stopReason !== undefined || exited) {
      return;
    }
    stopReason = reason;
    signalGroup('SIGTERM');
    cancelKill = setLongTimeout(() => signalGroup('SIGKILL'), killGraceMs);
  };
  const onAbort = (): void => stop('abort');
  signal?.addEventListener('abort', onAbort, { once: true });
  const cancelTimeout =
    options.timeoutMs === undefined ? undefined : setLongTimeout(() => stop('timeout'), options.timeoutMs);

  let tracked = pid === undefined ? undefined : track(pid);
  const untrack = (): void => {
    tracked?.();
    tracked = undefined;
  };
  try {
    const outcome = await new Promise<
      { kind: 'exit'; code: number | null; signal: NodeJS.Signals | null } | { kind: 'error'; error: unknown }
    >((resolve) => {
      child.once('error', (error) => resolve({ kind: 'error', error }));
      child.once('exit', (code, sig) => resolve({ kind: 'exit', code, signal: sig }));
    });
    exited = true;
    // The guard may go (it is killed with the group anyway), and whatever
    // the command left running in its group ends with it.
    guard?.end('ok\n');
    signalGroup('SIGKILL');
    untrack();
    await drainPipes(child);
    lines.stdout.end();
    lines.stderr.end();
    const durationMs = Date.now() - startedAt;
    if (outcome.kind === 'error') {
      throw failure(`command could not be started: ${describe(outcome.error)}`, { code: errorCode(outcome.error) });
    }
    if (stopReason === 'abort') {
      throw signal?.reason ?? new Error('aborted');
    }
    if (stopReason === 'timeout') {
      throw failure(`command timed out after ${options.timeoutMs} ms${lastLine(stderr)}`, {
        exitCode: outcome.code,
        signal: outcome.signal,
        timedOut: true,
        durationMs,
      });
    }
    if (outcome.code === 0) {
      return { exitCode: 0, durationMs, stdoutTail: stdout.toString(), stderrTail: stderr.toString() };
    }
    const how = outcome.code === null ? `was killed by ${outcome.signal}` : `exited with code ${outcome.code}`;
    throw failure(`command ${how}${lastLine(stderr)}`, {
      exitCode: outcome.code,
      signal: outcome.signal,
      durationMs,
    });
  } finally {
    exited = true;
    untrack();
    signal?.removeEventListener('abort', onAbort);
    cancelTimeout?.();
    cancelKill?.();
    guard?.destroy();
  }
}

let guardShell: Promise<boolean> | undefined;

/**
 * Whether commands run under the orphan guard: on a POSIX system with
 * `/bin/sh` (checked once), unless this process is the init process of its
 * PID namespace (a container without an init): when it dies, the kernel
 * kills the other processes of the namespace anyway, and it would not reap
 * the guards (which are no children of its own) when they exit.
 */
function guardAvailable(): Promise<boolean> {
  guardShell ??=
    process.platform === 'win32' || process.pid === 1
      ? Promise.resolve(false)
      : access(SHELL, constants.X_OK).then(
          () => true,
          () => false,
        );
  return guardShell;
}

/**
 * Why `file` cannot be executed (`ENOENT` or `EACCES`), looked up as
 * `execvp` and the shell do (a name without `/` in `path`, whose empty
 * entries mean the working directory), or `undefined` if it can.
 */
async function cannotExecute(
  file: string,
  path: string | undefined,
  cwd: string | undefined,
): Promise<string | undefined> {
  const base = cwd ?? process.cwd();
  if (file.includes('/')) {
    return executableProblem(resolve(base, file));
  }
  let problem = 'ENOENT';
  for (const dir of (path ?? DEFAULT_PATH).split(':')) {
    const found = await executableProblem(resolve(base, dir, file));
    if (found === undefined) {
      return undefined;
    }
    if (found === 'EACCES') {
      problem = found;
    }
  }
  return problem;
}

async function executableProblem(path: string): Promise<string | undefined> {
  try {
    if (!(await stat(path)).isFile()) {
      return 'EACCES';
    }
    await access(path, constants.X_OK);
    return undefined;
  } catch (err) {
    return errorCode(err) === 'EACCES' ? 'EACCES' : 'ENOENT';
  }
}

/** Raises the `oom_score_adj` of process `pid` to `value` (best effort; Linux). */
async function raiseOomScoreAdj(pid: number, value: number): Promise<void> {
  try {
    const file = `/proc/${pid}/oom_score_adj`;
    if (Number((await readFile(file, 'utf8')).trim()) < value) {
      await writeFile(file, String(value));
    }
  } catch {
    // Not Linux, or the process is gone.
  }
}

/** Waits (up to `ms`) until the output pipes of an exited child are closed, then closes them. */
async function drainPipes(child: ChildProcess): Promise<void> {
  const streams = [child.stdout, child.stderr].filter((s) => s !== null && !s.destroyed && !s.readableEnded);
  if (streams.length === 0) {
    return;
  }
  let timer: ReturnType<typeof setTimeout> | undefined;
  await Promise.race([
    Promise.all(streams.map((s) => new Promise<void>((resolve) => s?.once('close', resolve)))),
    new Promise<void>((resolve) => {
      timer = setTimeout(resolve, PIPE_DRAIN_MS);
    }),
  ]);
  clearTimeout(timer);
  for (const s of streams) {
    s?.destroy();
  }
}

// -----------------------------------------------------------------------------
// Commands still running in this process
// -----------------------------------------------------------------------------

/** Process groups of running commands, with the waiters of their exit. */
const running = new Map<number, Array<() => void>>();
let exitHookInstalled = false;

/** Registers a running process group; returns the function that unregisters it. */
function track(pid: number): () => void {
  running.set(pid, []);
  if (!exitHookInstalled) {
    exitHookInstalled = true;
    // Nobody would collect the results of commands still running when the
    // process exits: do not leave them behind.
    process.once('exit', () => {
      killShellCommands();
    });
  }
  return () => {
    const waiters = running.get(pid);
    running.delete(pid);
    for (const wake of waiters ?? []) {
      wake();
    }
  };
}

/**
 * Kills the process groups of all commands started by
 * {@link runShellCommand} that are still running (SIGKILL). Returns their
 * number.
 */
export function killShellCommands(): number {
  let n = 0;
  for (const group of running.keys()) {
    try {
      process.kill(-group, 'SIGKILL');
      n++;
    } catch {
      // already gone
    }
  }
  return n;
}

/** Number of commands started by {@link runShellCommand} that are still running. */
export function runningShellCommands(): number {
  return running.size;
}

/**
 * Resolves once every command started by {@link runShellCommand} has exited,
 * or after `timeoutMs`. Returns the number still running.
 */
export async function waitForShellCommands(timeoutMs: number): Promise<number> {
  if (running.size === 0) {
    return 0;
  }
  let timer: ReturnType<typeof setTimeout> | undefined;
  const all = Promise.all(
    [...running.values()].map((waiters) => new Promise<void>((resolve) => waiters.push(resolve))),
  );
  await Promise.race([
    all,
    new Promise<void>((resolve) => {
      timer = setTimeout(resolve, timeoutMs);
    }),
  ]);
  clearTimeout(timer);
  return running.size;
}

// -----------------------------------------------------------------------------
// Output handling
// -----------------------------------------------------------------------------

/**
 * Keeps the last `limit` bytes written to it. {@link toString} decodes them as
 * UTF-8 starting at a character boundary (a character cut in half at the
 * start is dropped; invalid bytes become U+FFFD).
 */
export class TailBuffer {
  private chunks: Buffer[] = [];
  private length = 0;
  /** Total number of bytes written. */
  total = 0;

  constructor(private readonly limit: number) {}

  push(chunk: Buffer): void {
    this.total += chunk.length;
    if (this.limit <= 0) {
      return;
    }
    this.chunks.push(chunk);
    this.length += chunk.length;
    // Drop whole chunks that lie entirely before the tail.
    while (this.chunks.length > 1 && this.length - (this.chunks[0]?.length ?? 0) >= this.limit) {
      this.length -= this.chunks.shift()?.length ?? 0;
    }
  }

  toString(): string {
    if (this.length === 0) {
      return '';
    }
    let bytes = Buffer.concat(this.chunks, this.length);
    if (bytes.length > this.limit) {
      bytes = bytes.subarray(bytes.length - this.limit);
      // Skip continuation bytes (10xxxxxx) of a character cut at the start.
      let start = 0;
      while (start < bytes.length && start < 3 && ((bytes[start] ?? 0) & 0xc0) === 0x80) {
        start++;
      }
      bytes = bytes.subarray(start);
    }
    return bytes.toString('utf8');
  }
}

/** Splits a byte stream into UTF-8 lines (without `\n` / `\r\n`), splitting very long lines. */
export class LineSplitter {
  private readonly decoder = new StringDecoder('utf8');
  private partial = '';

  constructor(private readonly emit: (line: string) => void) {}

  push(chunk: Buffer): void {
    this.feed(this.decoder.write(chunk));
  }

  /** Emits what is left (a last line without line break). */
  end(): void {
    this.feed(this.decoder.end());
    if (this.partial !== '') {
      this.emitLine(this.partial);
      this.partial = '';
    }
  }

  private feed(text: string): void {
    if (text === '') {
      return;
    }
    const data = this.partial + text;
    let start = 0;
    for (let newline = data.indexOf('\n'); newline !== -1; newline = data.indexOf('\n', start)) {
      this.emitLine(data.slice(start, newline));
      start = newline + 1;
    }
    while (data.length - start > MAX_LINE_CHARS) {
      this.emitLine(data.slice(start, start + MAX_LINE_CHARS));
      start += MAX_LINE_CHARS;
    }
    this.partial = data.slice(start);
  }

  private emitLine(line: string): void {
    this.emit(line.endsWith('\r') ? line.slice(0, -1) : line);
  }
}

/** `": <last non-empty stderr line>"` (shortened), or `""`. */
function lastLine(stderr: TailBuffer): string {
  const lines = stderr.toString().split('\n');
  for (let i = lines.length - 1; i >= 0; i--) {
    const line = lines[i]?.trim() ?? '';
    if (line !== '') {
      return `: ${line.length > 200 ? `${line.slice(0, 200)}…` : line}`;
    }
  }
  return '';
}

function describe(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

function errorCode(err: unknown): string | undefined {
  const code = (err as { code?: unknown } | null)?.code;
  return typeof code === 'string' ? code : undefined;
}
