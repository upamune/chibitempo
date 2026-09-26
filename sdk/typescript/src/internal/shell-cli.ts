/**
 * `chibitempo-shell`: runs the shell jobs of a JSON file as durable
 * workflows, and starts runs of them from the command line.
 */

import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { parseArgs } from 'node:util';
import { Client } from '../client.js';
import { toMillis } from '../duration.js';
import {
  ApiError,
  ConnectionError,
  IdempotencyConflictError,
  RunCancelledError,
  RunFailedError,
  WaitTimeoutError,
} from '../errors.js';
import { createConsoleLogger, type Logger, type LogLevel } from '../logger.js';
import { defineShellWorkflow, type ShellWorkflowInput } from '../shell.js';
import { Worker } from '../worker.js';
import type { AnyWorkflow } from '../workflow.js';
import {
  checkInputEnv,
  parseDuration,
  parseEnv,
  parseJobsConfig,
  ShellConfigError,
  type ShellJob,
  type ShellJobsConfig,
} from './shell-config.js';
import { killShellCommands, waitForShellCommands } from './shell-process.js';

/** Exit codes. */
export const EXIT = {
  ok: 0,
  /** The run failed or was cancelled (`start --wait`), or the worker stopped with an error. */
  failed: 1,
  /** Invalid arguments or job file. */
  usage: 2,
  /** The server rejected a request or could not be reached. */
  server: 3,
  /** `start --wait --timeout`: the run did not finish in time (it keeps going). */
  timeout: 124,
  /** `start --wait` was interrupted (the run keeps going). */
  interrupted: 130,
} as const;

/**
 * Set by the worker for its commands: the absolute path of its job file.
 * `start` takes the job's queue and timeout from it when `--config` is not
 * given, so that a step can start another job of the same file.
 */
export const CONFIG_ENV = 'CHIBITEMPO_SHELL_CONFIG';

/** Default number of runs a worker executes at once (per queue). */
const DEFAULT_CONCURRENCY = 4;

const USAGE = `Usage:
  chibitempo-shell [run] --config <file> [options]   run the jobs of <file> (a worker)
  chibitempo-shell start <job> [options]             start a run of <job>
  chibitempo-shell validate --config <file>          check <file> and exit
  chibitempo-shell --help | --version

Connection:
  --url <url>              server URL (env CHIBITEMPO_URL, default http://127.0.0.1:7777)
  --token <token>          bearer token (env CHIBITEMPO_AUTH_TOKEN); visible in ps, prefer --token-file
  --token-file <file>      file holding the token (env CHIBITEMPO_AUTH_TOKEN_FILE)

run:
  -c, --config <file>      job file (JSON)
  --concurrency <n>        runs executing at once, per queue (default ${DEFAULT_CONCURRENCY})
  --prune-schedules        delete schedules of these jobs that the file no longer declares
  --shutdown-grace <time>  on SIGTERM / SIGINT / SIGHUP, let running steps finish this long
                           (starting no new ones) before stopping them (default 30s; a
                           second SIGTERM / SIGINT stops them at once, a third kills them)
  --lease <time>           lease duration (default 30s)
  --worker-id <id>         worker id (default <hostname>:<pid>:<random>)
  --log-level <level>      debug, info, warn or error (env CHIBITEMPO_LOG_LEVEL, default info)
  --log-format <format>    text or json (default text)

start <job>:
  -c, --config <file>      take the job's queue and timeout from this file (and check the input);
                           default: env CHIBITEMPO_SHELL_CONFIG (set for the commands of a worker)
  --queue <queue>          queue of the run (default: from the job file, else "default")
  --input <json>           run input, e.g. '{"env":{"TARGET":"/srv/data"}}'
  -e, --env <KEY=VALUE>    add a variable to the input's env (repeatable)
  --idempotency-key <key>  start at most one run with this key (a second start returns it)
  --wait                   wait for the run, print its output (JSON) and exit with its result
  --timeout <time>         with --wait: stop waiting after this long

Exit codes: 0 success; 1 run failed or cancelled (--wait) or worker error; 2 invalid usage or
job file; 3 server error or unreachable; 124 --wait timed out; 130 --wait interrupted.
Times: milliseconds or e.g. 500ms, 30s, 5m, 2h, 1d, 1h30m.`;

/** Where the CLI writes. */
export interface CliIo {
  readonly stdout: (text: string) => void;
  readonly stderr: (text: string) => void;
}

const processIo: CliIo = {
  stdout: (text) => process.stdout.write(text),
  stderr: (text) => process.stderr.write(text),
};

/** A usage error: printed with a hint, exit code 2. */
class UsageError extends Error {}

/**
 * Runs the command line `args` (without `node` and the script) and resolves
 * with the exit code.
 */
export async function main(args: readonly string[], io: CliIo = processIo): Promise<number> {
  try {
    return await dispatch(args, io);
  } catch (err) {
    if (err instanceof UsageError) {
      io.stderr(`chibitempo-shell: ${err.message}\nRun chibitempo-shell --help for usage.\n`);
      return EXIT.usage;
    }
    if (err instanceof ShellConfigError) {
      io.stderr(`chibitempo-shell: ${err.message}\n`);
      return EXIT.usage;
    }
    if (err instanceof ApiError || err instanceof ConnectionError || err instanceof IdempotencyConflictError) {
      io.stderr(`chibitempo-shell: ${err.message}\n`);
      return EXIT.server;
    }
    io.stderr(`chibitempo-shell: ${err instanceof Error ? (err.stack ?? err.message) : String(err)}\n`);
    return EXIT.failed;
  }
}

const OPTIONS = {
  help: { type: 'boolean', short: 'h' },
  version: { type: 'boolean' },
  config: { type: 'string', short: 'c' },
  url: { type: 'string' },
  token: { type: 'string' },
  'token-file': { type: 'string' },
  concurrency: { type: 'string' },
  'prune-schedules': { type: 'boolean' },
  'shutdown-grace': { type: 'string' },
  lease: { type: 'string' },
  'worker-id': { type: 'string' },
  'log-level': { type: 'string' },
  'log-format': { type: 'string' },
  queue: { type: 'string' },
  input: { type: 'string' },
  env: { type: 'string', short: 'e', multiple: true },
  'idempotency-key': { type: 'string' },
  wait: { type: 'boolean' },
  timeout: { type: 'string' },
} as const;

type Values = ReturnType<typeof parseCommandLine>['values'];

function parseCommandLine(args: readonly string[]) {
  try {
    return parseArgs({ args: [...args], options: OPTIONS, allowPositionals: true, strict: true });
  } catch (err) {
    throw new UsageError(err instanceof Error ? err.message : String(err));
  }
}

async function dispatch(args: readonly string[], io: CliIo): Promise<number> {
  const { values, positionals } = parseCommandLine(args);
  if (values.help) {
    io.stdout(`${USAGE}\n`);
    return EXIT.ok;
  }
  if (values.version) {
    io.stdout(`${packageVersion()}\n`);
    return EXIT.ok;
  }
  const [command = 'run', ...rest] = positionals;
  const allowed: Record<string, ReadonlyArray<keyof Values>> = {
    run: [
      'config',
      'url',
      'token',
      'token-file',
      'concurrency',
      'prune-schedules',
      'shutdown-grace',
      'lease',
      'worker-id',
      'log-level',
      'log-format',
    ],
    start: ['config', 'url', 'token', 'token-file', 'queue', 'input', 'env', 'idempotency-key', 'wait', 'timeout'],
    validate: ['config'],
  };
  const options = allowed[command];
  if (options === undefined) {
    throw new UsageError(`unknown command ${JSON.stringify(command)} (expected run, start or validate)`);
  }
  for (const [name, value] of Object.entries(values)) {
    if (value !== undefined && !options.includes(name as keyof Values)) {
      throw new UsageError(`--${name} cannot be used with ${command}`);
    }
  }
  if (command === 'start') {
    if (rest.length !== 1) {
      throw new UsageError('start needs exactly one job name');
    }
    return start(rest[0] as string, values, io);
  }
  if (rest.length > 0) {
    throw new UsageError(`unexpected argument ${JSON.stringify(rest[0])}`);
  }
  if (values.config === undefined) {
    throw new UsageError(`${command} needs --config <file>`);
  }
  const config = loadConfig(values.config);
  if (command === 'validate') {
    const jobs = config.jobs.map(
      (job) =>
        `  ${job.name}: ${job.steps.length} step(s), ${job.schedules.length} schedule(s), queue ${job.queue ?? 'default'}\n`,
    );
    io.stdout(`${values.config}: ${config.jobs.length} job(s)\n${jobs.join('')}`);
    return EXIT.ok;
  }
  return runWorkers(config, values, io);
}

/** Reads and validates a job file. */
export function loadConfig(file: string): ShellJobsConfig {
  let text: string;
  try {
    text = readFileSync(file, 'utf8');
  } catch (err) {
    throw new UsageError(`cannot read ${file}: ${err instanceof Error ? err.message : String(err)}`);
  }
  try {
    return parseJobsConfig(text, file);
  } catch (err) {
    if (err instanceof ShellConfigError) {
      throw new ShellConfigError(err.path === '' ? file : `${file}: ${err.path}`, err.problem);
    }
    throw err;
  }
}

/**
 * The workflow of a job of a job file. `defaultConcurrency`: its
 * `concurrency` if the job has none.
 */
export function jobWorkflow(job: ShellJob, defaultConcurrency?: number): AnyWorkflow {
  const concurrency = job.concurrency ?? defaultConcurrency;
  return defineShellWorkflow({
    name: job.name,
    ...(job.queue === undefined ? {} : { queue: job.queue }),
    ...(concurrency === undefined ? {} : { concurrency }),
    ...(job.timeout === undefined ? {} : { timeout: job.timeout }),
    ...(job.retry === undefined ? {} : { retry: job.retry }),
    ...(job.env === undefined ? {} : { env: job.env }),
    ...(job.inputEnv === undefined ? {} : { inputEnv: job.inputEnv }),
    ...(job.cwd === undefined ? {} : { cwd: job.cwd }),
    ...(job.killGracePeriod === undefined ? {} : { killGracePeriod: job.killGracePeriod }),
    ...(job.outputTailBytes === undefined ? {} : { outputTailBytes: job.outputTailBytes }),
    ...(job.logOutput === undefined ? {} : { logOutput: job.logOutput }),
    steps: job.steps,
    schedules: job.schedules.map((s) => ({
      id: s.id,
      cron: s.cron,
      ...(s.timezone === undefined ? {} : { timezone: s.timezone }),
      ...(s.overlapPolicy === undefined ? {} : { overlapPolicy: s.overlapPolicy }),
      ...(s.catchupWindow === undefined ? {} : { catchupWindow: s.catchupWindow }),
      ...(s.timeout === undefined ? {} : { timeout: s.timeout }),
      ...(s.paused === undefined ? {} : { paused: s.paused }),
      ...(s.env === undefined ? {} : { input: { env: s.env } }),
    })),
  });
}

function client(values: Values): Client {
  let token = values.token;
  if (token === undefined && values['token-file'] !== undefined) {
    const file = values['token-file'];
    try {
      token = readFileSync(file, 'utf8').trim();
    } catch (err) {
      throw new UsageError(`cannot read the token file ${file}: ${err instanceof Error ? err.message : String(err)}`);
    }
    if (token === '') {
      throw new UsageError(`the token file ${file} is empty`);
    }
  }
  try {
    return new Client({
      ...(values.url === undefined ? {} : { baseUrl: values.url }),
      ...(token === undefined ? {} : { token }),
    });
  } catch (err) {
    throw new UsageError(err instanceof Error ? err.message : String(err));
  }
}

function duration(value: string | undefined, option: string): number | undefined {
  if (value === undefined) {
    return undefined;
  }
  try {
    return toMillis(parseDuration(/^\d+$/.test(value) ? Number(value) : value, `--${option}`));
  } catch (err) {
    throw new UsageError(err instanceof Error ? err.message : String(err));
  }
}

function positiveInteger(value: string | undefined, option: string): number | undefined {
  if (value === undefined) {
    return undefined;
  }
  const n = Number(value);
  if (!/^\d+$/.test(value) || !Number.isSafeInteger(n) || n < 1) {
    throw new UsageError(`--${option} must be a positive integer, got ${JSON.stringify(value)}`);
  }
  return n;
}

function logger(values: Values): Logger {
  const level = values['log-level'];
  if (level !== undefined && !['debug', 'info', 'warn', 'error'].includes(level)) {
    throw new UsageError(`--log-level must be debug, info, warn or error, got ${JSON.stringify(level)}`);
  }
  const format = values['log-format'];
  if (format !== undefined && format !== 'text' && format !== 'json') {
    throw new UsageError(`--log-format must be text or json, got ${JSON.stringify(format)}`);
  }
  return createConsoleLogger({
    ...(level === undefined ? {} : { level: level as LogLevel }),
    ...(format === undefined ? {} : { format }),
  });
}

/**
 * The workflows of the jobs of a job file by queue, for workers running
 * `concurrency` runs at once each. Where a queue has several jobs, a job
 * without a `concurrency` of its own may take all but one of them
 * (`max(1, concurrency - 1)`), so that a backlog of one job cannot hold up
 * the others' runs; this, and jobs without a timeout, are logged.
 */
export function queueWorkflows(config: ShellJobsConfig, concurrency: number, log: Logger): Map<string, AnyWorkflow[]> {
  const jobsByQueue = new Map<string, ShellJob[]>();
  for (const job of config.jobs) {
    const queue = job.queue ?? 'default';
    jobsByQueue.set(queue, [...(jobsByQueue.get(queue) ?? []), job]);
  }
  const byQueue = new Map<string, AnyWorkflow[]>();
  for (const [queue, jobs] of jobsByQueue) {
    const shared = Math.max(1, concurrency - 1);
    const limited = jobs.length > 1 && shared < concurrency ? jobs.filter((job) => job.concurrency === undefined) : [];
    if (limited.length > 0) {
      log.info(
        `jobs without a concurrency of their own run at most ${shared} of the ${concurrency} runs of queue ${queue} at once, so that the other jobs of the queue can start`,
        { queue, jobs: limited.map((job) => job.name), concurrency: shared },
      );
    }
    byQueue.set(
      queue,
      jobs.map((job) => jobWorkflow(job, limited.includes(job) ? shared : undefined)),
    );
  }
  const unbounded = config.jobs.filter(
    (job) => job.timeout === undefined && job.steps.some((step) => step.timeout === undefined),
  );
  if (unbounded.length > 0) {
    log.warn(
      'jobs without a timeout: a command that hangs keeps its run (and a slot of the worker) until the run is cancelled; give the job a "timeout" (or each of its steps)',
      { jobs: unbounded.map((job) => job.name) },
    );
  }
  return byQueue;
}

/** Runs one worker per queue of the job file until SIGINT / SIGTERM. */
async function runWorkers(config: ShellJobsConfig, values: Values, io: CliIo): Promise<number> {
  const log = logger(values);
  const concurrency = positiveInteger(values.concurrency, 'concurrency') ?? DEFAULT_CONCURRENCY;
  const shutdownGraceMs = duration(values['shutdown-grace'], 'shutdown-grace');
  const leaseMs = duration(values.lease, 'lease');
  const byQueue = queueWorkflows(config, concurrency, log);
  let killGraceMs = 10_000;
  for (const job of config.jobs) {
    if (job.killGracePeriod !== undefined) {
      killGraceMs = Math.max(killGraceMs, toMillis(job.killGracePeriod));
    }
  }
  const api = client(values);
  exportToCommands(values);
  const workerId = values['worker-id'];
  let workers: Worker[];
  try {
    workers = [...byQueue].map(
      ([queue, workflows]) =>
        new Worker({
          client: api,
          workflows,
          queue,
          concurrency,
          logger: log,
          pruneSchedules: values['prune-schedules'] === true,
          ...(shutdownGraceMs === undefined ? {} : { shutdownGraceMs }),
          ...(leaseMs === undefined ? {} : { leaseMs }),
          ...(workerId === undefined ? {} : { workerId: byQueue.size > 1 ? `${workerId}/${queue}` : workerId }),
        }),
    );
  } catch (err) {
    throw new UsageError(err instanceof Error ? err.message : String(err));
  }
  // The workers handle SIGINT / SIGTERM (graceful, then without grace).
  // Here: SIGHUP (the terminal went away) shuts down gracefully too, a third
  // signal kills the commands still running, and so does any signal once
  // the workers have stopped. Without a handler, a signal would end the
  // process at once, leaving its commands (in sessions of their own)
  // running with nobody to record their results.
  let signals = 0;
  let workersStopped = false;
  const onSignal = (signal: NodeJS.Signals): void => {
    signals++;
    if (!workersStopped && signals < 3) {
      if (signal === 'SIGHUP') {
        log.info('received SIGHUP, shutting down gracefully');
        for (const worker of workers) {
          void worker.shutdown();
        }
      }
      return;
    }
    const killed = killShellCommands();
    log.warn(`received ${signal}; killing the commands still running`, { commands: killed });
  };
  const handled: NodeJS.Signals[] = ['SIGINT', 'SIGTERM', 'SIGHUP'];
  for (const signal of handled) {
    process.on(signal, onSignal);
  }
  try {
    const results = await Promise.allSettled(
      workers.map((worker) =>
        worker.run().catch((err: unknown) => {
          // One queue's worker failed to start (e.g. a schedule was rejected): stop the others too.
          for (const other of workers) {
            void other.shutdown();
          }
          throw err;
        }),
      ),
    );
    workersStopped = true;
    // The workers hand runs back once their commands have exited; wait for
    // any command that outlived that (up to its kill grace period).
    const left = await waitForShellCommands(killGraceMs + 1_000);
    if (left > 0) {
      log.warn('commands still running at exit; killing them', { commands: left });
    }
    return exitCode(results, io);
  } finally {
    for (const signal of handled) {
      process.off(signal, onSignal);
    }
  }
}

/** The exit code of a worker process, from the outcomes of its workers. */
function exitCode(results: ReadonlyArray<PromiseSettledResult<void>>, io: CliIo): number {
  const failure = results.find((r): r is PromiseRejectedResult => r.status === 'rejected');
  if (failure !== undefined) {
    const err = failure.reason;
    io.stderr(`chibitempo-shell: worker failed: ${err instanceof Error ? err.message : String(err)}\n`);
    return err instanceof ApiError || err instanceof ConnectionError ? EXIT.server : EXIT.failed;
  }
  return EXIT.ok;
}

/**
 * Makes the worker's connection and job file known to its commands, whose
 * environment is the worker's (without `CHIBITEMPO_AUTH_TOKEN`): the
 * `--url` and `--token-file` given as options, and the job file as
 * `CHIBITEMPO_SHELL_CONFIG`. A step can then run `chibitempo-shell start
 * <job>` against the same server, and the run gets the job's queue and
 * timeout.
 */
function exportToCommands(values: Values): void {
  if (values.config !== undefined) {
    process.env[CONFIG_ENV] = resolve(values.config);
  }
  if (values.url !== undefined) {
    process.env['CHIBITEMPO_URL'] = values.url;
  }
  if (values['token-file'] !== undefined) {
    process.env['CHIBITEMPO_AUTH_TOKEN_FILE'] = resolve(values['token-file']);
  }
}

/** `start <job>`: starts a run and, with `--wait`, waits for its result. */
async function start(name: string, values: Values, io: CliIo): Promise<number> {
  let job: ShellJob | undefined;
  if (values.config !== undefined) {
    job = loadConfig(values.config).jobs.find((j) => j.name === name);
    if (job === undefined) {
      throw new UsageError(`${values.config} has no job named ${JSON.stringify(name)}`);
    }
  } else {
    // In a command of a worker: the worker's job file, if it has the job
    // (the job may as well belong to another worker's file).
    const inherited = process.env[CONFIG_ENV];
    if (inherited !== undefined && inherited !== '') {
      job = loadConfig(inherited).jobs.find((j) => j.name === name);
    }
  }
  if (job === undefined && values.queue === undefined) {
    io.stderr(
      `chibitempo-shell: no job file (--config) with ${JSON.stringify(name)} and no --queue: the run goes to queue "default", without the job's timeout\n`,
    );
  }
  const input = startInput(values, job);
  const waitTimeoutMs = duration(values.timeout, 'timeout');
  if (waitTimeoutMs !== undefined && values.wait !== true) {
    throw new UsageError('--timeout only applies with --wait');
  }
  const api = client(values);
  const queue = values.queue ?? job?.queue;
  const handle = await api.start(name, input, {
    ...(queue === undefined ? {} : { queue }),
    ...(job?.timeout === undefined ? {} : { timeout: job.timeout }),
    ...(values['idempotency-key'] === undefined ? {} : { idempotencyKey: values['idempotency-key'] }),
  });
  if (values.wait !== true) {
    io.stdout(`${handle.id}\n`);
    return EXIT.ok;
  }
  io.stderr(`${handle.created === false ? 'waiting for existing' : 'started'} run ${handle.id} of ${name}\n`);
  const interrupted = new AbortController();
  const onSignal = (): void => interrupted.abort();
  process.once('SIGINT', onSignal);
  process.once('SIGTERM', onSignal);
  try {
    const output = await handle.result({
      signal: interrupted.signal,
      ...(waitTimeoutMs === undefined ? {} : { timeout: waitTimeoutMs }),
    });
    io.stdout(`${JSON.stringify(output)}\n`);
    return EXIT.ok;
  } catch (err) {
    if (err instanceof RunFailedError || err instanceof RunCancelledError) {
      io.stderr(`chibitempo-shell: ${err.message}\n`);
      return EXIT.failed;
    }
    if (err instanceof WaitTimeoutError) {
      io.stderr(`chibitempo-shell: ${err.message}; it keeps going\n`);
      return EXIT.timeout;
    }
    if (interrupted.signal.aborted) {
      io.stderr(`chibitempo-shell: stopped waiting for run ${handle.id}; it keeps going\n`);
      return EXIT.interrupted;
    }
    throw err;
  } finally {
    process.off('SIGINT', onSignal);
    process.off('SIGTERM', onSignal);
  }
}

/** The run input from `--input` and `-e KEY=VALUE`. */
function startInput(values: Values, job: ShellJob | undefined): ShellWorkflowInput | undefined {
  let input: Record<string, unknown> | undefined;
  if (values.input !== undefined) {
    let parsed: unknown;
    try {
      parsed = JSON.parse(values.input);
    } catch (err) {
      throw new UsageError(`--input is not valid JSON: ${err instanceof Error ? err.message : String(err)}`);
    }
    if (typeof parsed !== 'object' || parsed === null || Array.isArray(parsed)) {
      throw new UsageError('--input must be a JSON object, e.g. {"env":{"KEY":"value"}}');
    }
    input = parsed as Record<string, unknown>;
  }
  if (values.env !== undefined && values.env.length > 0) {
    const env: Record<string, unknown> = { ...((input?.['env'] as Record<string, unknown> | undefined) ?? {}) };
    for (const pair of values.env) {
      const eq = pair.indexOf('=');
      if (eq <= 0) {
        throw new UsageError(`--env expects KEY=VALUE, got ${JSON.stringify(pair)}`);
      }
      env[pair.slice(0, eq)] = pair.slice(eq + 1);
    }
    input = { ...input, env };
  }
  if (input !== undefined) {
    for (const key of Object.keys(input)) {
      if (key !== 'env' && key !== 'steps') {
        throw new ShellConfigError(`input.${key}`, 'unknown field (expected steps or env)');
      }
    }
    if (input['env'] !== undefined) {
      const env = parseEnv(input['env'], 'input.env');
      if (job !== undefined) {
        checkInputEnv(env, job.inputEnv, 'input.env');
      }
    }
    if (job !== undefined && input['steps'] !== undefined) {
      throw new ShellConfigError('input.steps', 'not allowed: the job has fixed steps');
    }
  }
  return input as ShellWorkflowInput | undefined;
}

function packageVersion(): string {
  try {
    const pkg = JSON.parse(readFileSync(new URL('../../package.json', import.meta.url), 'utf8')) as {
      version?: unknown;
    };
    return typeof pkg.version === 'string' ? pkg.version : 'unknown';
  } catch {
    return 'unknown';
  }
}
