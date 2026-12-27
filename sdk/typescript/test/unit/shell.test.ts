import { type ChildProcess, spawn } from 'node:child_process';
import {
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { CONFIG_ENV, EXIT, jobWorkflow, loadConfig, main, queueWorkflows } from '../../src/internal/shell-cli.js';
import { checkInputEnv, parseInputEnv, parseJobsConfig } from '../../src/internal/shell-config.js';
import { MAX_STDOUT_BACKLOG, OutputLogLimiter, TokenBucket } from '../../src/internal/shell-log.js';
import { guardArgs, LineSplitter, TailBuffer } from '../../src/internal/shell-process.js';
import {
  defineShellWorkflow,
  runningShellCommands,
  runShellCommand,
  ShellCommandFailed,
  ShellConfigError,
  type ShellWorkflowOutput,
  waitForShellCommands,
} from '../../src/shell.js';
import { captureLogger, createHarness, delay, type Harness, type LogEntry } from '../support/harness.js';

const PACKAGE_DIR = resolve(dirname(fileURLToPath(import.meta.url)), '../..');

let dir: string;

beforeEach(() => {
  dir = mkdtempSync(join(tmpdir(), 'chibitempo-shell-'));
});

afterEach(() => {
  rmSync(dir, { recursive: true, force: true });
});

/** `true` while a process with this pid exists and has not terminated (is no zombie). */
function alive(pid: number): boolean {
  try {
    process.kill(pid, 0);
  } catch {
    return false;
  }
  // Outside Linux the signal probe is all we have. Missing /proc is
  // not evidence that a live child has exited.
  if (!linux) return true;
  try {
    // "<pid> (<comm>) <state> ...": a zombie has terminated but was not reaped yet.
    const stat = readFileSync(`/proc/${pid}/stat`, 'utf8');
    return stat.slice(stat.lastIndexOf(')') + 2, stat.lastIndexOf(')') + 3) !== 'Z';
  } catch {
    return false;
  }
}

async function waitUntil(predicate: () => boolean, what: string, timeoutMs = 5_000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!predicate()) {
    if (Date.now() > deadline) {
      throw new Error(`timed out waiting for ${what}`);
    }
    await delay(10);
  }
}

function pidFrom(file: string): number {
  return Number(readFileSync(file, 'utf8').trim());
}

const linux = existsSync('/proc/self/stat');

/** The processes of process group `pgid` that have not terminated. */
function groupMembers(pgid: number): number[] {
  const members: number[] = [];
  for (const entry of readdirSync('/proc')) {
    if (!/^\d+$/.test(entry)) {
      continue;
    }
    try {
      const stat = readFileSync(`/proc/${entry}/stat`, 'utf8');
      // After "(<comm>) ": state, ppid, pgrp, ...
      const [state, , pgrp] = stat.slice(stat.lastIndexOf(')') + 2).split(' ');
      if (Number(pgrp) === pgid && state !== 'Z') {
        members.push(Number(entry));
      }
    } catch {
      // gone
    }
  }
  return members;
}

/**
 * Starts `/bin/sh -c <command>` under the orphan guard from a separate
 * Node.js process standing in for a worker, which holds the guard's pipe and
 * can be killed.
 */
function startGuarded(command: string, killGraceMs: number): ChildProcess {
  const script = `const { spawn } = require('node:child_process');
spawn('/bin/sh', JSON.parse(process.argv[1]), { stdio: ['ignore', 'ignore', 'ignore', 'pipe'], detached: true });
setInterval(() => {}, 60_000);`;
  const args = guardArgs('/bin/sh', ['-c', command], killGraceMs, null);
  return spawn(process.execPath, ['-e', script, JSON.stringify(args)], { stdio: 'ignore' });
}

describe('TailBuffer', () => {
  it('keeps the last bytes written across chunks', () => {
    const tail = new TailBuffer(5);
    for (const chunk of ['abc', 'defg', 'h', 'ijklmnop']) {
      tail.push(Buffer.from(chunk));
    }
    expect(tail.toString()).toBe('lmnop');
    expect(tail.total).toBe(16);
  });

  it('starts at a UTF-8 character boundary', () => {
    const tail = new TailBuffer(5);
    // "xx€€": the last 5 bytes are the end of the first € and the second €.
    tail.push(Buffer.from('xx€'));
    tail.push(Buffer.from('€'));
    expect(tail.toString()).toBe('€');
    const exact = new TailBuffer(6);
    exact.push(Buffer.from('xx€€'));
    expect(exact.toString()).toBe('€€');
    // A 4-byte character cut after its first byte.
    const emoji = new TailBuffer(4);
    emoji.push(Buffer.from('a😀b'));
    expect(emoji.toString()).toBe('b');
  });

  it('keeps nothing with a limit of zero', () => {
    const tail = new TailBuffer(0);
    tail.push(Buffer.from('abc'));
    expect(tail.toString()).toBe('');
    expect(tail.total).toBe(3);
  });
});

describe('LineSplitter', () => {
  it('splits UTF-8 output into lines across chunks', () => {
    const lines: string[] = [];
    const splitter = new LineSplitter((line) => lines.push(line));
    const euro = Buffer.from('€');
    splitter.push(Buffer.from('one\r\ntw'));
    splitter.push(Buffer.concat([Buffer.from('o '), euro.subarray(0, 1)]));
    splitter.push(Buffer.concat([euro.subarray(1), Buffer.from('\n\nlast')]));
    splitter.end();
    expect(lines).toEqual(['one', 'two €', '', 'last']);
  });

  it('splits very long lines', () => {
    const lines: string[] = [];
    const splitter = new LineSplitter((line) => lines.push(line));
    splitter.push(Buffer.from('x'.repeat(20_000)));
    splitter.end();
    expect(lines.map((l) => l.length)).toEqual([8192, 8192, 3616]);
  });
});

describe('output log limits', () => {
  it('TokenBucket starts full, refills at its rate and holds at most its burst', () => {
    let now = 0;
    const bucket = new TokenBucket(10, 3, () => now);
    const takeAll = (): boolean[] => [bucket.take(), bucket.take(), bucket.take(), bucket.take()];
    expect(takeAll()).toEqual([true, true, true, false]);
    now += 100; // one token
    expect(bucket.available()).toBe(true);
    expect(takeAll()).toEqual([true, false, false, false]);
    now += 60_000;
    expect(takeAll()).toEqual([true, true, true, false]);
  });

  it('logs the lines of a step within its limit, drops the others and reports their number per stream', () => {
    let now = 0;
    const logged: string[] = [];
    const reports: string[] = [];
    const limiter = new OutputLogLimiter(
      (stream, line) => logged.push(`${stream}:${line}`),
      (stream, dropped) => reports.push(`${stream}:${dropped}`),
      { rate: 10, burst: 5, shared: new TokenBucket(1_000, 1_000, () => now), backlog: () => 0, clock: () => now },
    );
    for (let i = 1; i <= 20; i++) {
      limiter.line(i % 2 === 0 ? 'stderr' : 'stdout', String(i));
    }
    expect(logged).toEqual(['stdout:1', 'stderr:2', 'stdout:3', 'stderr:4', 'stdout:5']);
    now += 200; // two more lines
    limiter.line('stdout', 'a');
    limiter.line('stdout', 'b');
    limiter.line('stdout', 'c');
    expect(logged.slice(5)).toEqual(['stdout:a', 'stdout:b']);
    limiter.end();
    expect(reports).toEqual(['stdout:8', 'stderr:8']);
    // Nothing more to report.
    limiter.end();
    expect(reports).toHaveLength(2);
  });

  it('shares a limit between the steps of the process, and logs nothing while stdout is backed up', () => {
    const now = 0;
    const shared = new TokenBucket(1, 3, () => now);
    let backlog = 0;
    const logged: string[] = [];
    const dropped: number[] = [];
    const limiter = (name: string): OutputLogLimiter =>
      new OutputLogLimiter(
        (_stream, line) => logged.push(`${name}:${line}`),
        (_stream, n) => dropped.push(n),
        { shared, backlog: () => backlog, clock: () => now },
      );
    const [a, b] = [limiter('a'), limiter('b')];
    a.line('stdout', '1');
    a.line('stdout', '2');
    b.line('stdout', '1');
    b.line('stdout', '2');
    expect(logged).toEqual(['a:1', 'a:2', 'b:1']);
    b.end();
    expect(dropped).toEqual([1]);
    // A backlog above the limit drops lines without using up tokens.
    const c = new OutputLogLimiter(
      (_stream, line) => logged.push(`c:${line}`),
      (_stream, n) => dropped.push(n),
      { shared: new TokenBucket(1, 1, () => now), backlog: () => backlog, clock: () => now },
    );
    backlog = MAX_STDOUT_BACKLOG + 1;
    c.line('stdout', 'x');
    backlog = MAX_STDOUT_BACKLOG;
    c.line('stdout', 'y');
    c.end();
    expect(logged.slice(3)).toEqual(['c:y']);
    expect(dropped).toEqual([1, 1]);
  });

  it('reports dropped lines periodically while the command runs', async () => {
    const reports: number[] = [];
    const limiter = new OutputLogLimiter(
      () => {},
      (_stream, n) => reports.push(n),
      { rate: 0, burst: 1, shared: new TokenBucket(1_000, 1_000), backlog: () => 0, reportIntervalMs: 30 },
    );
    for (let i = 0; i < 4; i++) {
      limiter.line('stdout', 'x');
    }
    expect(reports).toEqual([]);
    await waitUntil(() => reports.length === 1, 'the first report');
    expect(reports).toEqual([3]);
    limiter.line('stdout', 'x');
    await waitUntil(() => reports.length === 2, 'the second report');
    limiter.end();
    expect(reports).toEqual([3, 1]);
  });
});

describe('runShellCommand', () => {
  it('runs a command line with /bin/sh and returns the tails of its output', async () => {
    const lines: string[] = [];
    const result = await runShellCommand({
      run: 'echo "hello $NAME"; echo oops >&2',
      env: { PATH: process.env['PATH'], NAME: 'world' },
      onOutput: (stream, line) => lines.push(`${stream}: ${line}`),
    });
    expect(result).toMatchObject({ exitCode: 0, stdoutTail: 'hello world\n', stderrTail: 'oops\n' });
    expect(result.durationMs).toBeGreaterThanOrEqual(0);
    expect(lines.sort()).toEqual(['stderr: oops', 'stdout: hello world']);
  });

  it("withholds the worker's API token from the default environment", async () => {
    const saved = process.env['CHIBITEMPO_AUTH_TOKEN'];
    process.env['CHIBITEMPO_AUTH_TOKEN'] = 'worker-secret';
    try {
      const inherited = await runShellCommand({
        run: 'echo "token=$CHIBITEMPO_AUTH_TOKEN"; [ -n "$PATH" ] && echo path',
      });
      // The rest of the environment is inherited.
      expect(inherited.stdoutTail).toBe('token=\npath\n');
      // An explicit environment is used as given.
      const explicit = await runShellCommand({
        run: 'echo "token=$CHIBITEMPO_AUTH_TOKEN"',
        env: { CHIBITEMPO_AUTH_TOKEN: 'given' },
      });
      expect(explicit.stdoutTail).toBe('token=given\n');
    } finally {
      if (saved === undefined) {
        delete process.env['CHIBITEMPO_AUTH_TOKEN'];
      } else {
        process.env['CHIBITEMPO_AUTH_TOKEN'] = saved;
      }
    }
  });

  it('runs an argument vector without a shell', async () => {
    const result = await runShellCommand({ run: ['printf', '%s|', 'a b', '$HOME', '*'], cwd: dir });
    expect(result.stdoutTail).toBe('a b|$HOME|*|');
  });

  it('bounds the recorded output to the tail size, cut at a character boundary', async () => {
    const big = await runShellCommand({ run: "head -c 100000 /dev/zero | tr '\\0' x; echo END" });
    expect(Buffer.byteLength(big.stdoutTail)).toBe(4096);
    expect(big.stdoutTail.endsWith('xEND\n')).toBe(true);
    const utf8 = await runShellCommand({ run: ['printf', 'ab€€'], tailBytes: 5 });
    expect(utf8.stdoutTail).toBe('€');
  });

  it('fails with the exit code and the output tails', async () => {
    const err = await runShellCommand({ run: 'echo partial; echo "disk full" >&2; exit 3' }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(ShellCommandFailed);
    const failed = err as ShellCommandFailed;
    expect(failed.name).toBe('ShellCommandFailed');
    expect(failed.message).toBe('command exited with code 3: disk full');
    expect(failed.data).toMatchObject({
      exitCode: 3,
      signal: null,
      timedOut: false,
      stdoutTail: 'partial\n',
      stderrTail: 'disk full\n',
    });
  });

  it('fails with the signal that killed the command', async () => {
    const err = (await runShellCommand({ run: 'kill -KILL $$' }).catch((e: unknown) => e)) as ShellCommandFailed;
    expect(err).toBeInstanceOf(ShellCommandFailed);
    expect(err.data).toMatchObject({ exitCode: null, signal: 'SIGKILL' });
    expect(err.message).toBe('command was killed by SIGKILL');
  });

  it('fails clearly when the program or the directory does not exist', async () => {
    const program = (await runShellCommand({ run: ['/nonexistent/program'] }).catch(
      (e: unknown) => e,
    )) as ShellCommandFailed;
    expect(program).toBeInstanceOf(ShellCommandFailed);
    expect(program.data.code).toBe('ENOENT');
    expect(program.message).toMatch(/could not be started/);
    const cwd = (await runShellCommand({ run: 'true', cwd: join(dir, 'missing') }).catch(
      (e: unknown) => e,
    )) as ShellCommandFailed;
    expect(cwd.message).toBe(`working directory ${join(dir, 'missing')} does not exist`);
  });

  it('stops the whole process group when aborted', async () => {
    const pidFile = join(dir, 'pid');
    const controller = new AbortController();
    const running = runShellCommand({
      run: `sleep 30 & echo $! > "${pidFile}"; wait`,
      signal: controller.signal,
    });
    await waitUntil(() => existsSync(pidFile) && readFileSync(pidFile, 'utf8').includes('\n'), 'the pid file');
    const grandchild = pidFrom(pidFile);
    expect(alive(grandchild)).toBe(true);
    expect(runningShellCommands()).toBe(1);
    const reason = new Error('cancelled');
    controller.abort(reason);
    await expect(running).rejects.toBe(reason);
    await waitUntil(() => !alive(grandchild), 'the background process to be killed');
    expect(runningShellCommands()).toBe(0);
  });

  it('kills a command that ignores SIGTERM after the grace period', async () => {
    const pidFile = join(dir, 'pid');
    const controller = new AbortController();
    const running = runShellCommand({
      run: `trap '' TERM; sleep 30 & echo $! > "${pidFile}"; wait; wait`,
      signal: controller.signal,
      killGraceMs: 300,
    });
    await waitUntil(() => existsSync(pidFile) && readFileSync(pidFile, 'utf8').includes('\n'), 'the pid file');
    const started = Date.now();
    controller.abort(new Error('stop'));
    await expect(running).rejects.toThrow('stop');
    const took = Date.now() - started;
    expect(took).toBeGreaterThanOrEqual(250);
    expect(took).toBeLessThan(5_000);
    await waitUntil(() => !alive(pidFrom(pidFile)), 'the background process to be killed');
  });

  it('times out: stops the process group and fails with timedOut', async () => {
    const pidFile = join(dir, 'pid');
    const err = (await runShellCommand({
      run: `echo started; sleep 30 & echo $! > "${pidFile}"; wait`,
      timeoutMs: 300,
    }).catch((e: unknown) => e)) as ShellCommandFailed;
    expect(err).toBeInstanceOf(ShellCommandFailed);
    expect(err.message).toBe('command timed out after 300 ms');
    expect(err.data).toMatchObject({ timedOut: true, exitCode: null, signal: 'SIGTERM', stdoutTail: 'started\n' });
    await waitUntil(() => !alive(pidFrom(pidFile)), 'the background process to be killed');
  });

  it('supports timeouts longer than the maximum timer delay', async () => {
    const result = await runShellCommand({ run: 'sleep 0.1; echo ok', timeoutMs: 30 * 86_400_000 });
    expect(result.stdoutTail).toBe('ok\n');
  });

  it('kills what the command left running in its process group when it exits', async () => {
    const pidFile = join(dir, 'pid');
    await runShellCommand({ run: `sleep 30 > /dev/null 2>&1 & echo $! > "${pidFile}"` });
    await waitUntil(() => !alive(pidFrom(pidFile)), 'the background process to be killed');
  });

  it('leaves a process detached as documented (setsid -f -w, streams redirected) running, every time', {
    timeout: 60_000,
  }, async () => {
    const probe = await runShellCommand({
      run: 'command -v setsid >/dev/null && setsid -f -w true </dev/null >/dev/null 2>&1 && echo ok || true',
    });
    if (probe.stdoutTail !== 'ok\n') {
      return; // no setsid with -f and -w here
    }
    // `setsid -f` alone returns before the child has left the group, which
    // is killed when the command exits: under load, a good part of these
    // would be lost (9 to 47 of 100 with 8 busy loops on 4 CPUs). Ten at a time
    // for the load.
    const markers = Array.from({ length: 100 }, (_, i) => join(dir, `detached-${i}`));
    for (let batch = 0; batch < markers.length; batch += 10) {
      const results = await Promise.all(
        markers.slice(batch, batch + 10).map((marker) =>
          runShellCommand({
            run: `setsid -f -w sh -c '(sleep 2; touch "${marker}") </dev/null >/dev/null 2>&1 &' </dev/null >/dev/null 2>&1; echo detached`,
          }),
        ),
      );
      // The steps did not wait for the detached processes.
      for (const result of results) {
        expect(result.stdoutTail).toBe('detached\n');
        expect(result.durationMs).toBeLessThan(2_000);
      }
    }
    await waitUntil(() => markers.every((marker) => existsSync(marker)), 'the detached processes to finish', 15_000);
  });

  it.skipIf(!linux)(
    'runs the command in place of its guard: its own pid and process group, no extra descriptors, a raised oom_score_adj',
    async () => {
      const own = Number(readFileSync('/proc/self/oom_score_adj', 'utf8'));
      const show =
        'read -r _ _ _ _ pgrp _ < /proc/$$/stat; echo "$$ $pgrp"; [ -e /proc/$$/fd/3 ] && echo fd3 || echo no-fd3; cat /proc/$$/oom_score_adj';
      const result = await runShellCommand({ run: show });
      const [ids, fd, oom] = result.stdoutTail.trim().split('\n');
      const [pid, pgrp] = (ids ?? '').split(' ');
      // The group leader of a new group, i.e. the process spawned.
      expect(pgrp).toBe(pid);
      expect(fd).toBe('no-fd3');
      expect(Number(oom)).toBe(Math.max(own, 500));
      expect((await runShellCommand({ run: 'cat /proc/$$/oom_score_adj', oomScoreAdj: null })).stdoutTail).toBe(
        `${own}\n`,
      );
      expect((await runShellCommand({ run: 'cat /proc/$$/oom_score_adj', oomScoreAdj: 900 })).stdoutTail).toBe(
        `${Math.max(own, 900)}\n`,
      );
      await expect(runShellCommand({ run: 'true', oomScoreAdj: 2000 })).rejects.toThrow(RangeError);
      // Arguments reach the program unchanged, through the guard's shell.
      expect((await runShellCommand({ run: ['printf', '[%s]', '', ' a ', '$1', '"'] })).stdoutTail).toBe(
        '[][ a ][$1]["]',
      );
      // Nothing of it is left once the command has exited.
      await waitUntil(() => groupMembers(Number(pid)).length === 0, 'the group to be empty');
    },
  );

  it.skipIf(!linux)('stops the command when the process that started it dies (orphan guard)', async () => {
    const pids = join(dir, 'pids');
    const record = `echo "$$ $!" > "${pids}.tmp"; mv "${pids}.tmp" "${pids}"`;
    // Stops on SIGTERM: at once, well within the kill grace period.
    let runner = startGuarded(`sleep 30 & ${record}; wait`, 3_000);
    try {
      await waitUntil(() => existsSync(pids), 'the command to start');
      const [command = 0, background = 0] = readFileSync(pids, 'utf8').trim().split(' ').map(Number);
      expect(alive(command) && alive(background)).toBe(true);
      const killedAt = Date.now();
      runner.kill('SIGKILL');
      await waitUntil(() => !alive(command) && !alive(background), 'the command to be stopped');
      expect(Date.now() - killedAt).toBeLessThan(2_000);
      rmSync(pids);
      // Ignores SIGTERM: SIGKILL after the kill grace period, the guard included.
      runner = startGuarded(`trap '' TERM; sleep 30 & ${record}; wait; wait`, 500);
      await waitUntil(() => existsSync(pids), 'the second command to start');
      const [stubborn = 0, child = 0] = readFileSync(pids, 'utf8').trim().split(' ').map(Number);
      const secondKilledAt = Date.now();
      runner.kill('SIGKILL');
      await waitUntil(() => groupMembers(stubborn).length === 0, 'the whole group to be killed');
      expect(Date.now() - secondKilledAt).toBeGreaterThanOrEqual(400);
      expect(alive(child)).toBe(false);
    } finally {
      runner.kill('SIGKILL');
    }
  });

  it('reports a program it cannot execute as spawn would, and looks programs up on the PATH it is given', async () => {
    const notExecutable = join(dir, 'script.sh');
    writeFileSync(notExecutable, '#!/bin/sh\necho script ran\n');
    const failed = (await runShellCommand({ run: [notExecutable] }).catch((e: unknown) => e)) as ShellCommandFailed;
    expect(failed).toBeInstanceOf(ShellCommandFailed);
    expect(failed.data.code).toBe('EACCES');
    expect(failed.message).toBe(`command could not be started: spawn ${notExecutable} EACCES`);
    const directory = (await runShellCommand({ run: [dir] }).catch((e: unknown) => e)) as ShellCommandFailed;
    expect(directory.data.code).toBe('EACCES');
    const missing = (await runShellCommand({ run: ['no-such-program-anywhere'] }).catch(
      (e: unknown) => e,
    )) as ShellCommandFailed;
    expect(missing.data.code).toBe('ENOENT');
    chmodSync(notExecutable, 0o755);
    expect((await runShellCommand({ run: ['./script.sh'], cwd: dir })).stdoutTail).toBe('script ran\n');
    const bin = join(dir, 'bin');
    mkdirSync(bin);
    writeFileSync(join(bin, 'my-tool'), '#!/bin/sh\necho "tool $1"\n', { mode: 0o755 });
    const onPath = await runShellCommand({ run: ['my-tool', 'x'], env: { PATH: `${bin}:${process.env['PATH']}` } });
    expect(onPath.stdoutTail).toBe('tool x\n');
  });

  it('lets callers wait for commands still running', async () => {
    const controller = new AbortController();
    const running = runShellCommand({ run: 'sleep 30', signal: controller.signal }).catch(() => 'stopped');
    await waitUntil(() => runningShellCommands() === 1, 'the command to start');
    expect(await waitForShellCommands(50)).toBe(1);
    controller.abort();
    expect(await waitForShellCommands(5_000)).toBe(0);
    expect(await running).toBe('stopped');
  });
});

describe('job files', () => {
  it('accepts the example and fills in defaults', () => {
    const config = loadConfig(join(PACKAGE_DIR, 'examples/jobs.json'));
    expect(config.jobs.map((j) => j.name)).toEqual(['nightly-backup', 'scratch-cleanup', 'health-check']);
    const backup = config.jobs[0];
    expect(backup?.schedules[0]?.id).toBe('nightly-backup');
    // The file's env is shared by all jobs, under their own.
    expect(backup?.env).toEqual({ BACKUP_DIR: '/var/backups/app', SOURCE: '/srv/app/data', KEEP: '14' });
    expect(config.jobs[1]?.env).toEqual({ BACKUP_DIR: '/var/backups/app' });
    for (const job of config.jobs) {
      expect(jobWorkflow(job).name).toBe(job.name);
    }
    // Every job of the example is bounded in time: no warning.
    const logs: LogEntry[] = [];
    const byQueue = queueWorkflows(config, 4, captureLogger(logs));
    expect(logs.map((l) => l.level)).toEqual(['info']);
    expect(byQueue.get('shell')?.map((w) => w.concurrency)).toEqual([1, 3, 3]);
  });

  it('keeps the inputs of the example to plain values', () => {
    const backup = loadConfig(join(PACKAGE_DIR, 'examples/jobs.json')).jobs[0];
    const check = (env: Record<string, string>): void => checkInputEnv(env, backup?.inputEnv, 'input.env');
    check({ KEEP: '30', SOURCE: '/srv/app/uploads' });
    // KEEP goes into $((...)): bash would run the command in an array subscript.
    expect(() => check({ KEEP: 'a[$(echo INJECTED >&2)]' })).toThrow('input.env.KEEP: not allowed: the value');
    // Keeping no archive would delete the one just made.
    expect(() => check({ KEEP: '0' })).toThrow('input.env.KEEP: not allowed');
    expect(() => check({ SOURCE: '/etc' })).toThrow('input.env.SOURCE: not allowed');
    expect(() => check({ SOURCE: '/srv/app/../../etc' })).toThrow('input.env.SOURCE: not allowed');
  });

  it('checks the input env against the patterns of inputEnv', () => {
    const allowed = parseInputEnv({ KEEP: '[1-9][0-9]*', NOTE: '' }, 'inputEnv');
    checkInputEnv({ KEEP: '7', NOTE: 'anything $(at all)' }, allowed, 'input.env');
    // The pattern must match the whole value.
    expect(() => checkInputEnv({ KEEP: '7; rm -rf /' }, allowed, 'input.env')).toThrow(
      'input.env.KEEP: not allowed: the value must match "[1-9][0-9]*" (see inputEnv)',
    );
    expect(() => checkInputEnv({ KEEP: '7\n8' }, allowed, 'input.env')).toThrow('input.env.KEEP');
    expect(() => checkInputEnv({ OTHER: '1' }, allowed, 'input.env')).toThrow(
      'input.env.OTHER: not allowed: this job takes only KEEP, NOTE from its input',
    );
    // Alternatives are anchored as a whole.
    const either = parseInputEnv({ MODE: 'fast|slow' }, 'inputEnv');
    checkInputEnv({ MODE: 'slow' }, either, 'input.env');
    expect(() => checkInputEnv({ MODE: 'slow; id' }, either, 'input.env')).toThrow('input.env.MODE');
  });

  it('resolves relative working directories against the file', () => {
    const config = parseJobsConfig(
      JSON.stringify({ jobs: [{ name: 'j', cwd: 'work', steps: [{ name: 's', run: 'true', cwd: '/abs' }] }] }),
      '/etc/jobs/jobs.json',
    );
    expect(config.jobs[0]?.cwd).toBe('/etc/jobs/work');
    expect(config.jobs[0]?.steps[0]?.cwd).toBe('/abs');
  });

  it('numbers the default ids of several schedules', () => {
    const config = parseJobsConfig(
      JSON.stringify({
        jobs: [
          { name: 'j', schedules: [{ cron: '@daily' }, { cron: '@hourly' }], steps: [{ name: 's', run: 'true' }] },
        ],
      }),
      'jobs.json',
    );
    expect(config.jobs[0]?.schedules.map((s) => s.id)).toEqual(['j:1', 'j:2']);
  });

  it('takes logOutput and outputTailBytes for jobs and steps', () => {
    const config = parseJobsConfig(
      JSON.stringify({
        jobs: [
          {
            name: 'j',
            logOutput: 'stderr',
            outputTailBytes: 100,
            steps: [
              { name: 'a', run: 'true', logOutput: false, outputTailBytes: 0 },
              { name: 'b', run: 'true', logOutput: true },
            ],
          },
        ],
      }),
      'jobs.json',
    );
    const job = config.jobs[0];
    expect([job?.logOutput, job?.outputTailBytes]).toEqual(['stderr', 100]);
    expect(job?.steps.map((s) => [s.logOutput, s.outputTailBytes])).toEqual([
      [false, 0],
      [true, undefined],
    ]);
  });

  it('lets jobs without a concurrency of their own take all but one slot of a shared queue, and warns about jobs without a timeout', () => {
    const quick = { name: 's', run: 'true' };
    const config = parseJobsConfig(
      JSON.stringify({
        jobs: [
          { name: 'backlog', queue: 'q', steps: [quick] },
          { name: 'limited', queue: 'q', concurrency: 4, timeout: '1h', steps: [quick] },
          { name: 'step-timeouts', queue: 'q', steps: [{ ...quick, timeout: '1m' }] },
          { name: 'alone', steps: [quick] },
        ],
      }),
      'jobs.json',
    );
    const logs: LogEntry[] = [];
    const byQueue = queueWorkflows(config, 4, captureLogger(logs));
    expect([...byQueue].map(([queue, wfs]) => [queue, wfs.map((w) => [w.name, w.concurrency])])).toEqual([
      [
        'q',
        [
          ['backlog', 3],
          ['limited', 4],
          ['step-timeouts', 3],
        ],
      ],
      ['default', [['alone', undefined]]],
    ]);
    expect(logs).toEqual([
      {
        level: 'info',
        message: expect.stringContaining('at most 3 of the 4 runs of queue q at once'),
        fields: { queue: 'q', jobs: ['backlog', 'step-timeouts'], concurrency: 3 },
      },
      {
        level: 'warn',
        message: expect.stringContaining('jobs without a timeout'),
        fields: { jobs: ['backlog', 'alone'] },
      },
    ]);
    // With a single slot there is none to keep free.
    const single: LogEntry[] = [];
    expect(
      queueWorkflows(config, 1, captureLogger(single))
        .get('q')
        ?.map((w) => w.concurrency),
    ).toEqual([undefined, 4, undefined]);
    expect(single.map((l) => l.level)).toEqual(['warn']);
  });

  const step = { name: 's', run: 'true' };
  const job = (extra: object) => ({ jobs: [{ name: 'j', steps: [step], ...extra }] });
  const cases: Array<[string, unknown, string]> = [
    ['not JSON', '{', 'not valid JSON'],
    ['not an object', [], 'expected an object, got an array'],
    ['no jobs', {}, 'jobs: required'],
    ['empty jobs', { jobs: [] }, 'jobs: expected at least one job'],
    ['unknown top-level field', { jobs: [{ name: 'j', steps: [step] }], job: [] }, 'job: unknown field'],
    ['missing name', { jobs: [{ steps: [step] }] }, 'jobs[0].name: required'],
    ['bad name', { jobs: [{ name: '', steps: [step] }] }, 'jobs[0].name: expected a name'],
    ['missing steps', { jobs: [{ name: 'j' }] }, 'jobs[0].steps: required'],
    ['empty steps', { jobs: [{ name: 'j', steps: [] }] }, 'jobs[0].steps: expected at least one step'],
    ['typo in a job', job({ timout: '1h' }), 'jobs[0].timout: unknown field'],
    ['bad concurrency', job({ concurrency: 0 }), 'jobs[0].concurrency: expected a positive integer'],
    ['bad timeout', job({ timeout: '1 hour' }), 'jobs[0].timeout: invalid duration'],
    ['zero timeout', job({ timeout: 0 }), 'jobs[0].timeout: must be longer than zero'],
    ['bad retry', job({ retry: { maxAttempts: 0 } }), 'jobs[0].retry.maxAttempts: expected a positive integer'],
    ['typo in retry', job({ retry: { attempts: 2 } }), 'jobs[0].retry.attempts: unknown field'],
    [
      'bad backoff',
      job({ retry: { backoffCoefficient: 0.5 } }),
      'jobs[0].retry.backoffCoefficient: expected a number >= 1',
    ],
    ['bad env name', job({ env: { 'BAD-NAME': 'x' } }), 'jobs[0].env.BAD-NAME: invalid environment variable name'],
    ['env value', job({ env: { N: 1 } }), 'jobs[0].env.N: expected a string'],
    ['reserved env', job({ env: { CHIBITEMPO_RUN_ID: 'x' } }), 'jobs[0].env.CHIBITEMPO_RUN_ID: is set by the runner'],
    ['bad inputEnv', job({ inputEnv: 'TARGET' }), 'jobs[0].inputEnv: expected an array of environment variable names'],
    ['bad inputEnv name', job({ inputEnv: ['A B'] }), 'jobs[0].inputEnv[0]: expected an environment variable name'],
    [
      'inputEnv pattern of a wrong type',
      job({ inputEnv: { KEEP: 3 } }),
      'jobs[0].inputEnv.KEEP: expected a regular expression for the value',
    ],
    [
      'invalid inputEnv pattern',
      job({ inputEnv: { KEEP: '[0-9' } }),
      'jobs[0].inputEnv.KEEP: invalid regular expression',
    ],
    ['bad inputEnv name in an object', job({ inputEnv: { 'A B': '' } }), 'jobs[0].inputEnv.A B: expected'],
    [
      'schedule env not matching its inputEnv pattern',
      job({ inputEnv: { KEEP: '[0-9]+' }, schedules: [{ cron: '@daily', env: { KEEP: '1 2' } }] }),
      'jobs[0].schedules[0].env.KEEP: not allowed: the value must match "[0-9]+"',
    ],
    [
      'schedule env not in inputEnv',
      job({ inputEnv: ['A'], schedules: [{ cron: '@daily', env: { A: '1', B: '2' } }] }),
      'jobs[0].schedules[0].env.B: not allowed: this job takes only A from its input',
    ],
    ['step without run', { jobs: [{ name: 'j', steps: [{ name: 's' }] }] }, 'jobs[0].steps[0].run: required'],
    [
      'step run of a wrong type',
      { jobs: [{ name: 'j', steps: [{ name: 's', run: 42 }] }] },
      'jobs[0].steps[0].run: expected a command string',
    ],
    [
      'empty argv',
      { jobs: [{ name: 'j', steps: [{ name: 's', run: [] }] }] },
      'jobs[0].steps[0].run: expected a non-empty array',
    ],
    [
      'argv with a number',
      { jobs: [{ name: 'j', steps: [{ name: 's', run: ['ls', 1] }] }] },
      'jobs[0].steps[0].run[1]: expected a string',
    ],
    [
      'blank command',
      { jobs: [{ name: 'j', steps: [{ name: 's', run: '  ' }] }] },
      'jobs[0].steps[0].run: expected a non-empty command',
    ],
    [
      'duplicate step',
      { jobs: [{ name: 'j', steps: [step, { name: 's', run: 'false' }] }] },
      'jobs[0].steps[1].name: duplicate step name "s"',
    ],
    [
      'typo in a step',
      { jobs: [{ name: 'j', steps: [{ ...step, continue_on_error: true }] }] },
      'jobs[0].steps[0].continue_on_error: unknown field',
    ],
    [
      'bad continueOnError',
      { jobs: [{ name: 'j', steps: [{ ...step, continueOnError: 'yes' }] }] },
      'jobs[0].steps[0].continueOnError: expected true or false',
    ],
    ['bad logOutput', job({ logOutput: 'stdout' }), 'jobs[0].logOutput: expected true, false or "stderr"'],
    ['bad outputTailBytes', job({ outputTailBytes: 1.5 }), 'jobs[0].outputTailBytes: expected an integer between 0'],
    [
      'bad logOutput of a step',
      { jobs: [{ name: 'j', steps: [{ ...step, logOutput: 1 }] }] },
      'jobs[0].steps[0].logOutput: expected true, false or "stderr"',
    ],
    [
      'bad outputTailBytes of a step',
      { jobs: [{ name: 'j', steps: [{ ...step, outputTailBytes: -1 }] }] },
      'jobs[0].steps[0].outputTailBytes: expected an integer between 0',
    ],
    ['schedule without cron', job({ schedules: [{}] }), 'jobs[0].schedules[0].cron: required'],
    ['bad schedule id', job({ schedules: [{ id: 'a b', cron: '@daily' }] }), 'jobs[0].schedules[0].id: expected'],
    [
      'schedule id needed',
      { jobs: [{ name: 'my job', steps: [step], schedules: [{ cron: '@daily' }] }] },
      'jobs[0].schedules[0].id: required',
    ],
    [
      'bad overlap policy',
      job({ schedules: [{ cron: '@daily', overlapPolicy: 'queue' }] }),
      'jobs[0].schedules[0].overlapPolicy: expected "skip" or "allow"',
    ],
    [
      'duplicate job',
      {
        jobs: [
          { name: 'j', steps: [step] },
          { name: 'j', steps: [step] },
        ],
      },
      'jobs[1].name: duplicate job name "j" (also jobs[0])',
    ],
    [
      'duplicate schedule id',
      {
        jobs: [
          { name: 'a', steps: [step], schedules: [{ id: 'x', cron: '@daily' }] },
          { name: 'b', steps: [step], schedules: [{ id: 'x', cron: '@daily' }] },
        ],
      },
      'jobs[1].schedules[0].id: duplicate schedule id "x" (also jobs[0].schedules[0].id)',
    ],
  ];
  for (const [what, document, message] of cases) {
    it(`rejects ${what} with the path of the field`, () => {
      const text = typeof document === 'string' ? document : JSON.stringify(document);
      expect(() => parseJobsConfig(text, 'jobs.json')).toThrow(message);
      try {
        parseJobsConfig(text, 'jobs.json');
      } catch (err) {
        expect(err).toBeInstanceOf(ShellConfigError);
      }
    });
  }

  it('ignores comment fields', () => {
    const config = parseJobsConfig(
      JSON.stringify({ '//': 'top', jobs: [{ '//': 'job', name: 'j', steps: [{ '// why': 'x', ...step }] }] }),
      'jobs.json',
    );
    expect(config.jobs).toHaveLength(1);
  });
});

describe('chibitempo-shell (no server)', () => {
  async function cli(...args: string[]): Promise<{ code: number; stdout: string; stderr: string }> {
    let stdout = '';
    let stderr = '';
    const code = await main(args, {
      stdout: (t) => {
        stdout += t;
      },
      stderr: (t) => {
        stderr += t;
      },
    });
    return { code, stdout, stderr };
  }

  it('validates a job file', async () => {
    const ok = await cli('validate', '--config', join(PACKAGE_DIR, 'examples/jobs.json'));
    expect(ok.code).toBe(EXIT.ok);
    expect(ok.stdout).toContain('3 job(s)');
    expect(ok.stdout).toContain('nightly-backup: 4 step(s), 1 schedule(s), queue shell');
    const file = join(dir, 'bad.json');
    writeFileSync(file, JSON.stringify({ jobs: [{ name: 'j', steps: [{ name: 's', run: 1 }] }] }));
    const bad = await cli('validate', '-c', file);
    expect(bad.code).toBe(EXIT.usage);
    expect(bad.stderr).toContain(`${file}: jobs[0].steps[0].run: expected a command string`);
    const missing = await cli('validate', '-c', join(dir, 'nope.json'));
    expect(missing.code).toBe(EXIT.usage);
    expect(missing.stderr).toContain('cannot read');
  });

  it('rejects invalid usage with exit code 2', async () => {
    const cases: string[][] = [
      [],
      ['frobnicate'],
      ['--bogus'],
      ['start'],
      ['start', 'a', 'b'],
      ['validate', '--config', 'x', '--wait'],
      ['run', '--config', join(PACKAGE_DIR, 'examples/jobs.json'), '--concurrency', '0'],
      ['run', '--config', join(PACKAGE_DIR, 'examples/jobs.json'), '--lease', 'soon'],
      ['start', 'j', '--input', '{nope'],
      ['start', 'j', '--input', '[1]'],
      ['start', 'j', '-e', 'NOEQUALS'],
      ['start', 'j', '-e', '1BAD=x'],
      ['start', 'j', '--timeout', '5s'],
      ['start', 'nightly-backup', '--config', join(PACKAGE_DIR, 'examples/jobs.json'), '--input', '{"steps":[]}'],
      ['start', 'no-such-job', '--config', join(PACKAGE_DIR, 'examples/jobs.json')],
      ['start', 'health-check', '--config', join(PACKAGE_DIR, 'examples/jobs.json'), '-e', 'PATH=/tmp'],
    ];
    for (const args of cases) {
      const result = await cli(...args);
      expect(result.code, args.join(' ')).toBe(EXIT.usage);
      expect(result.stderr, args.join(' ')).toMatch(/^chibitempo-shell: /);
    }
  });

  it('prints help and version', async () => {
    const help = await cli('--help');
    expect(help.code).toBe(EXIT.ok);
    expect(help.stdout).toContain('chibitempo-shell start <job>');
    const version = await cli('--version');
    expect(version.stdout).toMatch(/^\d+\.\d+\.\d+/);
  });

  it('reports an unreachable server with exit code 3', async () => {
    const result = await cli('start', 'j', '--url', 'http://127.0.0.1:9');
    expect(result.code).toBe(EXIT.server);
  });

  it("start without a job file says the run goes to queue default; in a worker's command it uses the worker's file", async () => {
    const unreachable = ['--url', 'http://127.0.0.1:9'];
    const blind = await cli('start', 'nightly-backup', ...unreachable);
    expect(blind.stderr).toContain(
      'no job file (--config) with "nightly-backup" and no --queue: the run goes to queue "default"',
    );
    expect((await cli('start', 'nightly-backup', '--queue', 'shell', ...unreachable)).stderr).not.toContain(
      'no job file',
    );
    const saved = process.env[CONFIG_ENV];
    process.env[CONFIG_ENV] = join(PACKAGE_DIR, 'examples/jobs.json');
    try {
      const inWorker = await cli('start', 'nightly-backup', ...unreachable);
      expect(inWorker.code).toBe(EXIT.server);
      expect(inWorker.stderr).not.toContain('no job file');
      // The job's input rules apply.
      const rejected = await cli('start', 'nightly-backup', '-e', 'KEEP=0', ...unreachable);
      expect(rejected.code).toBe(EXIT.usage);
      expect(rejected.stderr).toContain('input.env.KEEP: not allowed');
      // A job of another file is started as without a file.
      expect((await cli('start', 'elsewhere', ...unreachable)).stderr).toContain('no job file');
    } finally {
      if (saved === undefined) {
        delete process.env[CONFIG_ENV];
      } else {
        process.env[CONFIG_ENV] = saved;
      }
    }
  });
});

describe('defineShellWorkflow', () => {
  let h: Harness;
  const savedToken = process.env['CHIBITEMPO_AUTH_TOKEN'];

  beforeEach(() => {
    h = createHarness();
  });

  afterEach(async () => {
    await h.cleanup();
    if (savedToken === undefined) {
      delete process.env['CHIBITEMPO_AUTH_TOKEN'];
    } else {
      process.env['CHIBITEMPO_AUTH_TOKEN'] = savedToken;
    }
  });

  it('runs the steps in order as durable steps with the run context in their environment', async () => {
    process.env['CHIBITEMPO_AUTH_TOKEN'] = 'worker-secret';
    const wf = defineShellWorkflow({
      name: 'shell-env',
      env: { LAYER: 'definition', FROM_DEF: 'd' },
      inputEnv: ['LAYER'],
      steps: [
        {
          name: 'show',
          env: { LAYER: 'step' },
          run: 'echo "$CHIBITEMPO_RUN_ID|$CHIBITEMPO_WORKFLOW|$CHIBITEMPO_STEP_KEY|$CHIBITEMPO_ATTEMPT|$CHIBITEMPO_RUN_ATTEMPT|$CHIBITEMPO_IDEMPOTENCY_KEY"; echo "$LAYER $FROM_DEF token=$CHIBITEMPO_AUTH_TOKEN"',
        },
        { name: 'second', run: ['echo', 'two'] },
      ],
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf, { env: { LAYER: 'input' } });
    const output = (await handle.result()) as ShellWorkflowOutput;
    expect(output.steps.map((s) => [s.name, s.ok, s.exitCode])).toEqual([
      ['show', true, 0],
      ['second', true, 0],
    ]);
    const steps = h.server.stepsOf(handle.id);
    expect(steps.map((s) => s.key)).toEqual(['show', 'second']);
    const recorded = steps[0]?.output as { stdoutTail: string; exitCode: number };
    expect(recorded.exitCode).toBe(0);
    expect(recorded.stdoutTail).toBe(`${handle.id}|shell-env|show|1|1|${handle.id}:show\ninput d token=\n`);
    // Output lines are logged with the step name.
    expect(h.logs.some((l) => l.message === 'two' && l.fields?.['step'] === 'second')).toBe(true);
  });

  it('takes only the environment variables listed in inputEnv from the input', async () => {
    const strict = defineShellWorkflow({ name: 'shell-no-input-env', steps: [{ name: 'a', run: 'true' }] });
    const listed = defineShellWorkflow({
      name: 'shell-listed-env',
      inputEnv: ['TARGET'],
      steps: [{ name: 'a', run: 'echo "$TARGET"' }],
    });
    const any = defineShellWorkflow({
      name: 'shell-any-env',
      inputEnv: true,
      steps: [{ name: 'a', run: 'echo "$X"' }],
    });
    const patterned = defineShellWorkflow({
      name: 'shell-patterned-env',
      inputEnv: { TARGET: '/srv/[a-z]+' },
      steps: [{ name: 'a', run: 'echo "$TARGET"' }],
    });
    h.startWorker([strict, listed, any, patterned]);
    await expect((await h.client.start(strict, { env: { GIT_SSH_COMMAND: 'evil' } })).result()).rejects.toThrow(
      'input.env.GIT_SSH_COMMAND: not allowed: this job takes no environment variables from its input',
    );
    await expect((await h.client.start(listed, { env: { PATH: '/tmp' } })).result()).rejects.toThrow(
      'input.env.PATH: not allowed: this job takes only TARGET from its input',
    );
    const ok = await h.client.start(listed, { env: { TARGET: '/srv' } });
    await ok.result();
    expect(h.server.stepsOf(ok.id)[0]?.output).toMatchObject({ stdoutTail: '/srv\n' });
    await expect((await h.client.start(patterned, { env: { TARGET: '/etc' } })).result()).rejects.toThrow(
      'input.env.TARGET: not allowed: the value must match "/srv/[a-z]+"',
    );
    const matching = await h.client.start(patterned, { env: { TARGET: '/srv/www' } });
    await matching.result();
    expect(h.server.stepsOf(matching.id)[0]?.output).toMatchObject({ stdoutTail: '/srv/www\n' });
    const anything = await h.client.start(any, { env: { X: 'y' } });
    await anything.result();
    expect(h.server.stepsOf(anything.id)[0]?.output).toMatchObject({ stdoutTail: 'y\n' });
    // Nothing ran for the rejected inputs.
    expect(h.server.callsOf('completeStep')).toHaveLength(3);
    // Schedules are checked when the workflow is defined.
    expect(() =>
      defineShellWorkflow({
        name: 'x',
        steps: [{ name: 'a', run: 'true' }],
        schedules: [{ id: 'x', cron: '@daily', input: { env: { EVIL: '1' } } }],
      }),
    ).toThrow('workflow "x": schedules[0].input.env.EVIL: not allowed');
  });

  it('retries a failing command and records the failure details', async () => {
    const marker = join(dir, 'failed-once');
    const wf = defineShellWorkflow({
      name: 'shell-retry',
      retry: { initialInterval: 50 },
      steps: [
        {
          name: 'flaky',
          run: `if [ ! -f "${marker}" ]; then touch "${marker}"; echo "not yet" >&2; exit 7; fi; echo done`,
        },
      ],
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await expect(handle.result()).resolves.toMatchObject({ steps: [{ name: 'flaky', ok: true }] });
    const step = h.server.stepsOf(handle.id)[0];
    expect(step?.attempts).toBe(2);
    const failed = h.server.callsOf('failStep')[0]?.body as { error: { name: string; data: Record<string, unknown> } };
    expect(failed.error.name).toBe('ShellCommandFailed');
    expect(failed.error.data).toMatchObject({ exitCode: 7, stderrTail: 'not yet\n', timedOut: false });
  });

  it('fails the run when a step keeps failing, unless it may continue', async () => {
    const wf = defineShellWorkflow({
      name: 'shell-continue',
      retry: { maxAttempts: 1 },
      steps: [
        { name: 'optional', run: 'exit 4', continueOnError: true },
        { name: 'after', run: 'echo still here' },
      ],
    });
    const strict = defineShellWorkflow({
      name: 'shell-strict',
      retry: { maxAttempts: 1 },
      steps: [
        { name: 'required', run: 'exit 5' },
        { name: 'never', run: 'echo never' },
      ],
    });
    h.startWorker([wf, strict]);
    const output = (await (await h.client.start(wf)).result()) as ShellWorkflowOutput;
    expect(output.steps).toEqual([
      {
        name: 'optional',
        ok: false,
        exitCode: 4,
        durationMs: expect.any(Number),
        error: 'ShellCommandFailed: command exited with code 4',
      },
      { name: 'after', ok: true, exitCode: 0, durationMs: expect.any(Number) },
    ]);
    const failing = await h.client.start(strict);
    await expect(failing.result()).rejects.toThrow(/step "required" failed after 1 attempt\(s\): ShellCommandFailed/);
    expect(h.server.stepsOf(failing.id).map((s) => s.key)).toEqual(['required']);
  });

  it('reports no exit code for a timed-out step, even if the command exited cleanly when stopped', async () => {
    const wf = defineShellWorkflow({
      name: 'shell-timeout-summary',
      retry: { maxAttempts: 1 },
      steps: [
        { name: 'slow', timeout: '200ms', continueOnError: true, run: "trap 'exit 0' TERM; sleep 5 & wait" },
        { name: 'after', run: 'true' },
      ],
    });
    h.startWorker([wf]);
    const output = (await (await h.client.start(wf)).result()) as ShellWorkflowOutput;
    expect(output.steps[0]).toMatchObject({ name: 'slow', ok: false, exitCode: null });
    expect(output.steps[0]?.error).toMatch(/timed out after 200 ms/);
    // The failure details keep what the command did.
    const failed = h.server.callsOf('failStep')[0]?.body as { error: { data: Record<string, unknown> } };
    expect(failed.error.data).toMatchObject({ timedOut: true, exitCode: 0 });
  });

  it('takes the steps from the input when it has no fixed ones', async () => {
    const adhoc = defineShellWorkflow({ name: 'shell-adhoc' });
    const fixed = defineShellWorkflow({ name: 'shell-fixed', steps: [{ name: 'a', run: 'true' }] });
    h.startWorker([adhoc, fixed]);
    const output = (await (
      await h.client.start(adhoc, { steps: [{ name: 'x', run: ['echo', 'x'] }] })
    ).result()) as ShellWorkflowOutput;
    expect(output.steps.map((s) => s.name)).toEqual(['x']);
    await expect((await h.client.start(adhoc)).result()).rejects.toThrow('input.steps: required');
    await expect((await h.client.start(adhoc, { steps: [{ name: 'x', run: 1 }] } as never)).result()).rejects.toThrow(
      'input.steps[0].run: expected a command string',
    );
    await expect((await h.client.start(fixed, { steps: [{ name: 'b', run: 'true' }] })).result()).rejects.toThrow(
      'input.steps: not allowed',
    );
  });

  it('stops the command when the run is cancelled', async () => {
    const pidFile = join(dir, 'pid');
    const wf = defineShellWorkflow({
      name: 'shell-cancel',
      killGracePeriod: '5s',
      steps: [{ name: 'long', run: `sleep 30 & echo $! > "${pidFile}"; wait` }],
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await waitUntil(() => existsSync(pidFile) && readFileSync(pidFile, 'utf8').includes('\n'), 'the command to start');
    await handle.cancel('enough');
    await waitUntil(() => !alive(pidFrom(pidFile)), 'the command to be stopped');
    expect(h.server.run(handle.id).status).toBe('cancelled');
    // The interrupted attempt is not recorded as a failure.
    expect(h.server.callsOf('failStep')).toHaveLength(0);
  });

  it('passes the run attempt: CHIBITEMPO_ATTEMPT does not count an attempt cut short, CHIBITEMPO_RUN_ATTEMPT does', async () => {
    const seen = join(dir, 'seen');
    const wf = defineShellWorkflow({
      name: 'shell-run-attempt',
      killGracePeriod: '1s',
      steps: [
        {
          name: 'long',
          run: `echo "$CHIBITEMPO_ATTEMPT $CHIBITEMPO_RUN_ATTEMPT" >> "${seen}"; [ "$CHIBITEMPO_RUN_ATTEMPT" -gt 1 ] || sleep 30`,
        },
      ],
    });
    const first = h.startWorker([wf], { shutdownGraceMs: 50 });
    const handle = await h.client.start(wf);
    await waitUntil(() => existsSync(seen), 'the command to start');
    // The worker stops the command and hands the run back, as after a lost lease.
    await first.shutdown();
    h.startWorker([wf]);
    await handle.result();
    expect(readFileSync(seen, 'utf8')).toBe('1 1\n1 2\n');
    expect(h.server.callsOf('failStep')).toHaveLength(0);
  });

  it('logs at most the rate limit of output lines, reports the others, and still records the end of all of it', async () => {
    const wf = defineShellWorkflow({
      name: 'shell-flood',
      steps: [{ name: 'flood', run: 'i=0; while [ $i -lt 5000 ]; do i=$((i + 1)); echo "line $i"; done' }],
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await handle.result();
    const logged = h.logs.filter((l) => l.fields?.['step'] === 'flood' && l.message.startsWith('line '));
    const reports = h.logs.filter((l) => l.fields?.['step'] === 'flood' && l.fields?.['suppressed'] !== undefined);
    const suppressed = reports.reduce((n, l) => n + Number(l.fields?.['suppressed']), 0);
    expect(logged.length).toBeGreaterThan(0);
    // The burst, and what the rate refilled while the command ran.
    expect(logged.length).toBeLessThan(1_500);
    expect(logged.length + suppressed).toBe(5_000);
    expect(reports.at(-1)?.message).toMatch(/^\d+ lines suppressed \(stdout\)$/);
    expect(reports.at(-1)?.fields).toMatchObject({ stream: 'stdout' });
    const recorded = h.server.stepsOf(handle.id)[0]?.output as { stdoutTail: string };
    expect(recorded.stdoutTail.endsWith('line 4999\nline 5000\n')).toBe(true);
  });

  it('logs only stderr or no output lines as logOutput of the job file, job or step says', async () => {
    const config = parseJobsConfig(
      JSON.stringify({
        jobs: [
          {
            name: 'shell-log-output',
            logOutput: 'stderr',
            outputTailBytes: 4,
            steps: [
              { name: 'job-default', run: 'echo out-1; echo err-1 >&2' },
              { name: 'quiet', run: 'echo out-2; echo err-2 >&2', logOutput: false, outputTailBytes: 6 },
              { name: 'all', run: 'echo out-3; echo err-3 >&2', logOutput: true },
            ],
          },
        ],
      }),
      'jobs.json',
    );
    const job = config.jobs[0];
    if (job === undefined) {
      throw new Error('no job');
    }
    const wf = jobWorkflow(job);
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await handle.result();
    const logged = h.logs.filter((l) => /^(out|err)-\d$/.test(l.message)).map((l) => l.message);
    expect(logged.sort()).toEqual(['err-1', 'err-3', 'out-3']);
    // The recorded tails do not depend on it.
    expect(h.server.stepsOf(handle.id).map((s) => (s.output as { stdoutTail: string }).stdoutTail)).toEqual([
      't-1\n',
      'out-2\n',
      't-3\n',
    ]);
  });

  it('validates its options when defined', () => {
    expect(() => defineShellWorkflow({ name: 'x', steps: [] })).toThrow(
      'workflow "x": steps: expected at least one step',
    );
    expect(() =>
      defineShellWorkflow({
        name: 'x',
        steps: [
          { name: 'a', run: 'true' },
          { name: 'a', run: 'true' },
        ],
      }),
    ).toThrow('workflow "x": steps[1].name: duplicate step name "a"');
    expect(() => defineShellWorkflow({ name: 'x', env: { 'A-B': '1' } })).toThrow(ShellConfigError);
    expect(() => defineShellWorkflow({ name: 'x', killGracePeriod: 'later' })).toThrow('killGracePeriod');
    expect(() => defineShellWorkflow({ name: 'x', outputTailBytes: -1 })).toThrow('outputTailBytes');
    expect(() => defineShellWorkflow({ name: 'x', logOutput: 'stdout' as never })).toThrow(
      'workflow "x": logOutput: expected true, false or "stderr"',
    );
    expect(() =>
      defineShellWorkflow({ name: 'x', steps: [{ name: 'a', run: 'true', logOutput: 0 as never }] }),
    ).toThrow('workflow "x": steps[0].logOutput');
    expect(() => defineShellWorkflow({ name: '', steps: [{ name: 'a', run: 'true' }] })).toThrow(RangeError);
  });
});
