import { type ChildProcess, spawn } from 'node:child_process';
import { existsSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { describe, expect } from 'vitest';
import { ApiError } from '../../src/index.js';
import { readLines, serverAvailable, waitFor } from './harness.js';
import { isolated } from './suite.js';

const PACKAGE_DIR = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
/** The built command (`npm run test:e2e` builds first). */
const CLI = join(PACKAGE_DIR, 'dist/bin/chibitempo-shell.js');

/** `chibitempo-shell` running as a worker in a child process. */
class ShellWorker {
  private readonly child: ChildProcess;
  private readonly exited: Promise<number | null>;
  private output = '';

  constructor(
    serverUrl: string,
    config: string,
    args: readonly string[] = [],
    env: Readonly<Record<string, string>> = {},
  ) {
    this.child = spawn(process.execPath, [CLI, '--config', config, '--lease', '2s', ...args], {
      env: { ...process.env, CHIBITEMPO_URL: serverUrl, CHIBITEMPO_LOG_LEVEL: 'info', ...env },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    this.child.stdout?.on('data', (d: Buffer) => {
      this.output += d.toString();
    });
    this.child.stderr?.on('data', (d: Buffer) => {
      this.output += d.toString();
    });
    this.exited = new Promise((r) => this.child.once('exit', (code) => r(code)));
  }

  get log(): string {
    return this.output;
  }

  /** Sends `signal` (without waiting for anything). */
  send(signal: NodeJS.Signals): void {
    this.child.kill(signal);
  }

  /** Sends `signal` and waits for the process to exit; returns the exit code. */
  async kill(signal: NodeJS.Signals): Promise<number | null> {
    if (this.child.exitCode === null && this.child.signalCode === null) {
      this.child.kill(signal);
    }
    return this.exited;
  }
}

/** `true` while a process with this pid exists and has not terminated (is no zombie). */
function isRunning(pid: number): boolean {
  try {
    process.kill(pid, 0);
  } catch {
    return false;
  }
  try {
    const stat = readFileSync(`/proc/${pid}/stat`, 'utf8');
    return stat.slice(stat.lastIndexOf(')') + 2, stat.lastIndexOf(')') + 3) !== 'Z';
  } catch {
    return false;
  }
}

/** Runs `chibitempo-shell <args>` to completion. */
function cli(
  serverUrl: string,
  args: readonly string[],
): Promise<{ code: number | null; stdout: string; stderr: string }> {
  return new Promise((resolveRun) => {
    const child = spawn(process.execPath, [CLI, ...args], {
      env: { ...process.env, CHIBITEMPO_URL: serverUrl },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let stdout = '';
    let stderr = '';
    child.stdout?.on('data', (d: Buffer) => {
      stdout += d.toString();
    });
    child.stderr?.on('data', (d: Buffer) => {
      stderr += d.toString();
    });
    child.once('exit', (code) => resolveRun({ code, stdout, stderr }));
  });
}

const it = isolated()
  /** Starts `chibitempo-shell` as a worker, which is stopped after the test. */
  .extend('worker', ({ server }, { onCleanup }) => {
    const workers: ShellWorker[] = [];
    onCleanup(async () => {
      await Promise.all(workers.map((w) => w.kill('SIGTERM')));
    });
    return (config: string, args: readonly string[] = [], env: Readonly<Record<string, string>> = {}): ShellWorker => {
      const w = new ShellWorker(server.url, config, args, env);
      workers.push(w);
      return w;
    };
  })
  /** Writes a job file into the test's directory; `SIDE` in the jobs' env points there. */
  .extend('jobFile', ({ side }) => (jobs: object[], name = 'jobs.json'): string => {
    const file = join(side, name);
    writeFileSync(file, JSON.stringify({ env: { SIDE: side }, jobs }));
    return file;
  })
  .extend(
    'lines',
    ({ side }) =>
      (): string[] =>
        readLines(join(side, 'log')),
  );

describe.skipIf(!serverAvailable)('chibitempo-shell (real server)', { concurrent: true }, () => {
  it('runs a three-step job whose second step fails once and succeeds on its retry', async ({
    server,
    client,
    worker,
    jobFile,
    lines,
  }) => {
    const config = jobFile([
      {
        name: 'e2e-three-steps',
        retry: { initialInterval: '100ms' },
        steps: [
          { name: 'one', run: 'echo one >> "$SIDE/log"' },
          {
            name: 'two',
            run: 'if [ ! -f "$SIDE/marker" ]; then touch "$SIDE/marker"; echo two-failed >> "$SIDE/log"; echo "not ready yet" >&2; exit 3; fi; echo two >> "$SIDE/log"',
          },
          { name: 'three', run: ['sh', '-c', 'echo three >> "$SIDE/log"; echo finished'] },
        ],
      },
    ]);
    const w = worker(config);
    const started = await cli(server.url, [
      'start',
      'e2e-three-steps',
      '--config',
      config,
      '--wait',
      '--timeout',
      '30s',
    ]);
    expect(started.code, started.stderr + w.log).toBe(0);
    const output = JSON.parse(started.stdout) as { steps: Array<{ name: string; ok: boolean; exitCode: number }> };
    expect(output.steps.map((s) => [s.name, s.ok, s.exitCode])).toEqual([
      ['one', true, 0],
      ['two', true, 0],
      ['three', true, 0],
    ]);
    expect(lines()).toEqual(['one', 'two-failed', 'two', 'three']);

    const runId = /run (\S+)/.exec(started.stderr)?.[1] ?? '';
    const steps = await client.runs.steps(runId);
    expect(steps.map((s) => [s.key, s.status, s.attempts])).toEqual([
      ['one', 'completed', 1],
      ['two', 'completed', 2],
      ['three', 'completed', 1],
    ]);
    expect(steps[2]?.output).toMatchObject({ exitCode: 0, stdoutTail: 'finished\n', stderrTail: '' });
    const events = await client.runs.events(runId, { limit: 1000 });
    const retry = events.items.find((e) => e.type === 'step.retry_scheduled');
    // The retry event keeps the error's name and message only (the step
    // row holds the whole error, data included, until the step resolves).
    const retryError = (retry?.data as { error?: Record<string, unknown> } | undefined)?.error;
    expect(retryError).toEqual({ name: 'ShellCommandFailed', message: expect.any(String) });
    expect(retryError?.['message']).toContain('exited with code 3');
    expect(retryError?.['message']).toContain('not ready yet');
    // Output lines are logged with the step.
    await waitFor(() => w.log.includes('finished'), 5_000, 'the output to be logged');
    expect(w.log).toMatch(/INFO {2}finished .*step=three stream=stdout/);
  });

  it('resumes after the worker is killed with SIGKILL during step two, without re-running step one; the command is stopped first', async ({
    server,
    client,
    side,
    worker,
    jobFile,
    lines,
  }) => {
    const config = jobFile([
      {
        name: 'e2e-crash',
        steps: [
          { name: 'one', run: 'echo one >> "$SIDE/log"' },
          {
            name: 'two',
            run: [
              'echo "two-start $CHIBITEMPO_ATTEMPT $CHIBITEMPO_RUN_ATTEMPT" >> "$SIDE/log"',
              `trap 'echo two-stopped >> "$SIDE/log"; exit 143' TERM`,
              'if [ "$CHIBITEMPO_RUN_ATTEMPT" = 1 ]; then sleep 60 & echo "$$ $!" > "$SIDE/pids.tmp"; mv "$SIDE/pids.tmp" "$SIDE/pids"; wait; fi',
              'echo two-done >> "$SIDE/log"',
            ].join('; '),
          },
          { name: 'three', run: 'echo three >> "$SIDE/log"' },
        ],
      },
    ]);
    const doomed = worker(config);
    const handle = client.getHandle<unknown>(
      (await cli(server.url, ['start', 'e2e-crash', '--config', config])).stdout.trim(),
    );
    await waitFor(() => existsSync(join(side, 'pids')), 20_000, 'step two to start');
    const [command = 0, background = 0] = (readLines(join(side, 'pids'))[0] ?? '').split(' ').map(Number);
    // Another worker takes the run over once its lease has expired.
    worker(config);
    const killedAt = Date.now();
    await doomed.kill('SIGKILL');
    // Without systemd to kill the unit's cgroup: the orphan guard in the
    // command's process group stops it (SIGTERM, here at once).
    await waitFor(() => !isRunning(command) && !isRunning(background), 5_000, 'the command to be stopped');
    expect(Date.now() - killedAt).toBeLessThan(3_000);

    await expect(handle.result({ timeout: '30s' })).resolves.toMatchObject({ steps: [{ name: 'one' }, {}, {}] });
    // The interrupted attempt is not counted, the take-over is; and the
    // two copies of step two did not overlap.
    expect(lines()).toEqual(['one', 'two-start 1 1', 'two-stopped', 'two-start 1 2', 'two-done', 'three']);
    expect((await handle.describe()).attempt).toBe(2);
  });

  it('fires cron schedules and prunes them once the file no longer declares them', async ({
    client,
    worker,
    jobFile,
    lines,
  }) => {
    const job = {
      name: 'e2e-cron',
      steps: [{ name: 'tick', run: 'echo tick >> "$SIDE/log"' }],
    };
    const config = jobFile([{ ...job, schedules: [{ id: 'e2e-cron-every-second', cron: '* * * * * *' }] }]);
    const first = worker(config);
    await waitFor(() => lines().length >= 2, 20_000, 'two scheduled runs');
    const runs = await client.runs.list({ scheduleId: 'e2e-cron-every-second' });
    expect(runs.items.length).toBeGreaterThanOrEqual(2);
    expect(runs.items.some((r) => r.status === 'completed')).toBe(true);
    expect((await client.schedules.get('e2e-cron-every-second')).workflow).toBe('e2e-cron');
    expect(await first.kill('SIGTERM')).toBe(0);

    const pruned = jobFile([job], 'pruned.json');
    worker(pruned, ['--prune-schedules']);
    await waitFor(
      () =>
        client.schedules.get('e2e-cron-every-second').then(
          () => false,
          (err: unknown) => err instanceof ApiError && err.status === 404,
        ),
      20_000,
      'the schedule to be pruned',
    );
  });

  it('start --wait exits with the run result', async ({ server, client, side, worker, jobFile }) => {
    const config = jobFile([
      {
        name: 'e2e-greet',
        inputEnv: ['WHO'],
        steps: [{ name: 'greet', run: 'echo "hello $WHO"' }],
      },
      {
        name: 'e2e-broken',
        retry: { maxAttempts: 1 },
        steps: [{ name: 'fail', run: 'echo "cannot connect" >&2; exit 1' }],
      },
      {
        name: 'e2e-slow',
        killGracePeriod: '1s',
        steps: [{ name: 'sleep', run: 'echo $$ > "$SIDE/slow-pid"; sleep 60' }],
      },
    ]);
    worker(config);
    const ok = await cli(server.url, ['start', 'e2e-greet', '-c', config, '-e', 'WHO=world', '--wait']);
    expect(ok.code, ok.stderr).toBe(0);
    const okId = /run (\S+)/.exec(ok.stderr)?.[1] ?? '';
    expect((await client.runs.steps(okId))[0]?.output).toMatchObject({ stdoutTail: 'hello world\n' });

    const failed = await cli(server.url, ['start', 'e2e-broken', '-c', config, '--wait']);
    expect(failed.code).toBe(1);
    expect(failed.stderr).toMatch(
      /failed: StepFailedError: .*ShellCommandFailed: command exited with code 1: cannot connect/,
    );

    const slow = await cli(server.url, ['start', 'e2e-slow', '-c', config, '--wait', '--timeout', '1s']);
    expect(slow.code).toBe(124);
    expect(slow.stderr).toContain('keeps going');
    const slowId = /run (\S+)/.exec(slow.stderr)?.[1] ?? '';
    await waitFor(() => existsSync(join(side, 'slow-pid')), 10_000, 'the slow command to start');
    const pid = Number(readLines(join(side, 'slow-pid'))[0]);
    // Cancelling the run stops its command.
    await client.runs.cancel(slowId, 'test over');
    await waitFor(
      () => {
        try {
          process.kill(pid, 0);
          return false;
        } catch {
          return true;
        }
      },
      10_000,
      'the cancelled command to be stopped',
    );

    // Without --wait: the run id; the same idempotency key gives the same run.
    const a = await cli(server.url, ['start', 'e2e-greet', '--idempotency-key', 'greet-once']);
    const b = await cli(server.url, ['start', 'e2e-greet', '--idempotency-key', 'greet-once']);
    expect(a.code).toBe(0);
    expect(a.stdout.trim()).toMatch(/^[0-9a-f-]{36}$/);
    expect(b.stdout).toBe(a.stdout);
    const again = await cli(server.url, ['start', 'e2e-greet', '--idempotency-key', 'greet-once', '--wait']);
    expect(again.code).toBe(0);
    expect(again.stderr).toContain('waiting for existing run');
  });

  it('lets a step start another job of the same file, on its queue, with the connection the worker was given', async ({
    server,
    client,
    worker,
    jobFile,
    lines,
  }) => {
    const config = jobFile([
      {
        name: 'e2e-parent',
        queue: 'e2e-shell-queue',
        steps: [
          {
            name: 'start-child',
            // No --config, --queue or --url: all come from the worker.
            run: [process.execPath, CLI, 'start', 'e2e-child', '-e', 'WHO=parent', '--wait', '--timeout', '20s'],
          },
        ],
      },
      {
        name: 'e2e-child',
        queue: 'e2e-shell-queue',
        timeout: '1h',
        inputEnv: { WHO: '[a-z]+' },
        steps: [{ name: 'greet', run: 'echo "child of $WHO" >> "$SIDE/log"' }],
      },
    ]);
    // The worker gets its server by option only (the environment points nowhere).
    worker(config, ['--url', server.url], { CHIBITEMPO_URL: 'http://127.0.0.1:9' });
    const started = await cli(server.url, ['start', 'e2e-parent', '--config', config, '--wait', '--timeout', '30s']);
    expect(started.code, started.stderr).toBe(0);
    expect(lines()).toEqual(['child of parent']);
    const children = await client.runs.list({ workflow: 'e2e-child' });
    expect(children.items.map((r) => [r.queue, r.status])).toEqual([['e2e-shell-queue', 'completed']]);
  });

  it('hands a stopped step to another worker only once its command has exited', async ({
    server,
    client,
    side,
    worker,
    jobFile,
    lines,
  }) => {
    const config = jobFile([
      {
        name: 'e2e-overlap',
        killGracePeriod: '2s',
        steps: [
          {
            name: 'work',
            // Ignores SIGTERM: it ends only with the SIGKILL after the kill grace period.
            run: 'echo "start $$" >> "$SIDE/log"; if [ -f "$SIDE/release" ]; then exit 0; fi; trap \'\' TERM; sleep 60 & wait',
          },
        ],
      },
    ]);
    const a = worker(config, ['--shutdown-grace', '200ms']);
    const handle = client.getHandle<unknown>((await cli(server.url, ['start', 'e2e-overlap'])).stdout.trim());
    await waitFor(() => lines().length === 1, 20_000, 'the step to start on worker A');
    const first = Number(lines()[0]?.split(' ')[1]);
    worker(config);
    writeFileSync(join(side, 'release'), '');
    const stoppedAt = Date.now();
    const stopping = a.kill('SIGTERM');
    await waitFor(() => lines().length === 2, 20_000, 'the step to start again on worker B');
    // Not before A's command was gone (SIGKILL after its 2 s kill grace period).
    expect(isRunning(first)).toBe(false);
    expect(Date.now() - stoppedAt).toBeGreaterThanOrEqual(1_900);
    expect(await stopping).toBe(0);
    await expect(handle.result({ timeout: '30s' })).resolves.toMatchObject({ steps: [{ name: 'work', ok: true }] });
  });

  it('starts no new step after SIGTERM: the run is handed back at the step boundary', async ({
    server,
    client,
    worker,
    jobFile,
    lines,
  }) => {
    const config = jobFile([
      {
        name: 'e2e-boundary',
        steps: [
          { name: 'one', run: 'echo one-start >> "$SIDE/log"; sleep 1; echo one >> "$SIDE/log"' },
          { name: 'two', run: 'echo two >> "$SIDE/log"' },
        ],
      },
    ]);
    const first = worker(config, ['--shutdown-grace', '20s']);
    const handle = client.getHandle<unknown>((await cli(server.url, ['start', 'e2e-boundary'])).stdout.trim());
    await waitFor(() => lines().includes('one-start'), 20_000, 'step one to start');
    const stoppedAt = Date.now();
    expect(await first.kill('SIGTERM')).toBe(0);
    // Step one finished and was recorded; step two was not started, and the
    // worker did not wait for the grace period.
    expect(Date.now() - stoppedAt).toBeLessThan(10_000);
    expect(lines()).toEqual(['one-start', 'one']);
    expect((await client.runs.steps(handle.id)).map((s) => [s.key, s.status])).toEqual([['one', 'completed']]);
    expect((await handle.describe()).status).toBe('pending');
    worker(config);
    await expect(handle.result({ timeout: '30s' })).resolves.toMatchObject({ steps: [{ ok: true }, { ok: true }] });
    expect(lines()).toEqual(['one-start', 'one', 'two']);
  });

  it('kills the commands on a third signal, and shuts down gracefully on SIGHUP', async ({
    server,
    client,
    side,
    worker,
    jobFile,
  }) => {
    const config = jobFile([
      {
        name: 'e2e-stubborn',
        killGracePeriod: '60s',
        steps: [{ name: 'work', run: 'echo $$ >> "$SIDE/pids"; trap \'\' TERM; sleep 120 & wait' }],
      },
      {
        name: 'e2e-hangup',
        steps: [{ name: 'work', run: 'echo $$ >> "$SIDE/hangup-pid"; sleep 120' }],
      },
    ]);
    const pids = (): number[] => readLines(join(side, 'pids')).map(Number);
    const stubborn = worker(config, ['--shutdown-grace', '100ms']);
    const stubbornRun = (await cli(server.url, ['start', 'e2e-stubborn'])).stdout.trim();
    await waitFor(() => pids().length === 1, 20_000, 'the stubborn command to start');
    stubborn.send('SIGINT');
    await new Promise((r) => setTimeout(r, 300));
    stubborn.send('SIGINT');
    await new Promise((r) => setTimeout(r, 300));
    const killedAt = Date.now();
    expect(await stubborn.kill('SIGINT')).toBe(0);
    // Not after the 60 s kill grace period, and nothing is left behind.
    expect(Date.now() - killedAt).toBeLessThan(10_000);
    expect(isRunning(pids()[0] ?? 0)).toBe(false);
    expect(stubborn.log).toContain('killing the commands still running');
    await client.runs.cancel(stubbornRun, 'test over');

    // The step ignores nothing: it is stopped once the grace period is over.
    const hangup = worker(config, ['--shutdown-grace', '300ms']);
    await cli(server.url, ['start', 'e2e-hangup']);
    const hangupPid = (): number => Number(readLines(join(side, 'hangup-pid'))[0] ?? 0);
    await waitFor(() => hangupPid() > 0, 20_000, 'the second command to start');
    expect(await hangup.kill('SIGHUP')).toBe(0);
    expect(hangup.log).toContain('received SIGHUP, shutting down gracefully');
    expect(isRunning(hangupPid())).toBe(false);
  });

  it('hands a running step back on SIGTERM and finishes it after a restart', async ({
    server,
    client,
    side,
    worker,
    jobFile,
    lines,
  }) => {
    const config = jobFile([
      {
        name: 'e2e-graceful',
        steps: [
          {
            name: 'work',
            run: 'echo start >> "$SIDE/log"; trap \'echo term >> "$SIDE/log"; exit 143\' TERM; if [ ! -f "$SIDE/release" ]; then sleep 60 & wait; fi; echo done >> "$SIDE/log"',
          },
        ],
      },
    ]);
    const first = worker(config, ['--shutdown-grace', '300ms']);
    const handle = client.getHandle<unknown>((await cli(server.url, ['start', 'e2e-graceful'])).stdout.trim());
    await waitFor(() => lines().includes('start'), 20_000, 'the step to start');
    const stoppedAt = Date.now();
    expect(await first.kill('SIGTERM')).toBe(0);
    expect(Date.now() - stoppedAt).toBeLessThan(10_000);
    expect(lines()).toContain('term');
    // Released at once rather than left to lease expiry, and the attempt
    // interrupted by the shutdown is not recorded as a failure.
    expect((await handle.describe()).status).toBe('pending');
    expect(await client.runs.steps(handle.id)).toEqual([]);

    writeFileSync(join(side, 'release'), '');
    worker(config);
    await expect(handle.result({ timeout: '30s' })).resolves.toMatchObject({ steps: [{ name: 'work', ok: true }] });
    expect(lines().filter((l) => l === 'done')).toHaveLength(1);
  });
});
