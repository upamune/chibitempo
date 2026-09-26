/**
 * Durable shell jobs: workflows whose steps are shell commands
 * (`chibitempo/shell`).
 *
 * Every command runs as a durable step: it is recorded once it succeeded, so
 * a run resumed after a crash, deploy or reboot skips the commands that
 * already ran; failed commands are retried with back-off; runs can be
 * scheduled with cron and cancelled from the dashboard or API. The
 * `chibitempo-shell` command runs such workflows from a JSON file without
 * writing TypeScript.
 *
 * @example
 * import { Client, Worker } from 'chibitempo';
 * import { defineShellWorkflow } from 'chibitempo/shell';
 *
 * const backup = defineShellWorkflow({
 *   name: 'backup',
 *   schedules: [{ id: 'backup-nightly', cron: '0 3 * * *', timezone: 'Asia/Tokyo' }],
 *   steps: [
 *     { name: 'dump', run: 'pg_dump mydb > /srv/backup/mydb.sql', timeout: '30m' },
 *     { name: 'upload', run: ['rclone', 'copy', '/srv/backup', 'remote:backup'], retry: { maxAttempts: 5 } },
 *   ],
 * });
 * await new Worker({ client: new Client(), workflows: [backup] }).run();
 *
 * @packageDocumentation
 */

import { type Duration, toMillis } from './duration.js';
import { StepFailedError } from './errors.js';
import { setStepStopTimeout } from './internal/execution.js';
import {
  checkInputEnv,
  expectObject,
  type InputEnv,
  type LogOutput,
  parseDuration,
  parseEnv,
  parseInputEnv,
  parseLogOutput,
  parseSteps,
  parseTailBytes,
  type RESERVED_ENV,
  ShellConfigError,
} from './internal/shell-config.js';
import { OutputLogLimiter } from './internal/shell-log.js';
import {
  DEFAULT_KILL_GRACE_MS,
  DEFAULT_TAIL_BYTES,
  inheritedEnv,
  PIPE_DRAIN_MS,
  runShellCommand,
  type ShellCommandFailure,
} from './internal/shell-process.js';
import type { RetryPolicy } from './retry.js';
import { defineWorkflow, type ScheduleDefinition, type WorkflowContext, type WorkflowDefinition } from './workflow.js';

export { type InputEnv, type LogOutput, ShellConfigError } from './internal/shell-config.js';
export {
  killShellCommands,
  runningShellCommands,
  runShellCommand,
  ShellCommandFailed,
  type ShellCommandFailure,
  type ShellCommandOptions,
  type ShellCommandResult,
  waitForShellCommands,
} from './internal/shell-process.js';

/** One command of a shell workflow, run as a durable step. */
export interface ShellStep {
  /** Step name: the durable step key, unique within the workflow (1-512 characters). */
  readonly name: string;
  /**
   * The command: a string run with `/bin/sh -c`, or an argument vector
   * (`["rsync", "-a", src, dst]`) executed directly, without a shell.
   */
  readonly run: string | readonly string[];
  /** Working directory. Default: the workflow's `cwd`, then the worker's current directory. */
  readonly cwd?: string;
  /** Environment variables of this step (over the workflow's `env`, under the run input's `env`). */
  readonly env?: Readonly<Record<string, string>>;
  /**
   * Maximum duration of one attempt. When it elapses the command's process
   * group gets SIGTERM (SIGKILL after the kill grace period) and the attempt
   * fails with `ShellCommandFailed` (`data.timedOut`), which is retried.
   */
  readonly timeout?: Duration;
  /** Retry policy of the step, merged over the workflow's `retry` and the defaults (3 attempts). */
  readonly retry?: RetryPolicy;
  /**
   * Go on with the next step when this one has failed for good (after its
   * retries) instead of failing the run. The failure is listed in the run
   * output. Default `false`.
   */
  readonly continueOnError?: boolean;
  /** Bytes of stdout and of stderr kept in the recorded output. Default: the workflow's `outputTailBytes`. */
  readonly outputTailBytes?: number;
  /** Which output lines are logged. Default: the workflow's `logOutput`. */
  readonly logOutput?: LogOutput;
}

/** Input of a shell workflow run. */
export interface ShellWorkflowInput {
  /**
   * The steps to run, for workflows defined without fixed `steps` (not
   * allowed otherwise). Whoever can start runs can then run any command on
   * the worker's machine: see the security notes in the README.
   */
  readonly steps?: readonly ShellStep[];
  /**
   * Environment variables for every step of this run (over the
   * definition's). With fixed steps, only those named in the definition's
   * `inputEnv`.
   */
  readonly env?: Readonly<Record<string, string>>;
}

/** How one step of a shell workflow run ended (see {@link ShellWorkflowOutput}). */
export interface ShellStepSummary {
  /** Step name. */
  readonly name: string;
  /** `false`: the step failed and was skipped over (`continueOnError`). */
  readonly ok: boolean;
  /** Exit code (`null` if killed by a signal, timed out or not started). */
  readonly exitCode: number | null;
  /** Duration of the successful (or last) attempt, if known. */
  readonly durationMs: number | null;
  /** For failed steps: the error message. */
  readonly error?: string;
}

/** Output of a shell workflow run: one entry per step, in order. */
export interface ShellWorkflowOutput {
  readonly steps: readonly ShellStepSummary[];
}

/** Options of {@link defineShellWorkflow}. */
export interface ShellWorkflowOptions {
  /** Workflow name (runs are routed to workers by it). */
  readonly name: string;
  /** Queue its runs are started on. Default `default`. */
  readonly queue?: string;
  /** Maximum number of runs of this workflow executing at once on one worker. */
  readonly concurrency?: number;
  /** Default retry policy of the steps. */
  readonly retry?: RetryPolicy;
  /** Run timeout (the run fails with `RunTimedOut` and its command is stopped). */
  readonly timeout?: Duration;
  /** Cron schedules that start the workflow (`input` optional: e.g. `{ env: {...} }`). */
  readonly schedules?: ReadonlyArray<ScheduleDefinition<ShellWorkflowInput | undefined>>;
  /**
   * The steps. Without them, every run brings its own in its input
   * (`{ steps: [...] }`).
   */
  readonly steps?: readonly ShellStep[];
  /** Environment variables of every step (over the worker's environment). */
  readonly env?: Readonly<Record<string, string>>;
  /**
   * With fixed `steps`: the variables a run's input (`env`) may set, as a
   * list of names, or as an object mapping each name to a regular expression
   * (JavaScript syntax) that its whole value must match (`""`: any value);
   * or `true` for any variable. Default: none. Whoever can start runs
   * chooses the input, and variables such as `PATH`, `LD_PRELOAD`,
   * `BASH_ENV` or `GIT_SSH_COMMAND` can make a fixed command run anything, so
   * list only plain parameters. Their values reach the commands verbatim:
   * give them a pattern (e.g. `{ KEEP: "[0-9]{1,3}" }`), quote them in the
   * command, and never use them in `$((...))` (bash evaluates the value as an
   * expression, which can run commands), `eval` or unquoted. A run whose
   * input sets another variable, or a value that does not match, fails.
   * (Without fixed steps, the input chooses the commands anyway.)
   */
  readonly inputEnv?: InputEnv;
  /** Working directory of every step. Default: the worker's current directory. */
  readonly cwd?: string;
  /** Time between SIGTERM and SIGKILL when a command is stopped. Default `"10s"`. */
  readonly killGracePeriod?: Duration;
  /** Bytes of stdout and of stderr kept in each step's recorded output (the end of it). Default 4096. */
  readonly outputTailBytes?: number;
  /**
   * Log the output lines of the commands at info level (with the step name
   * and stream): `true` all (default), `"stderr"` only stderr, `false` none.
   * At most 100 lines per second per step (bursts of 1,000) and 250 per
   * second per process are logged, and none while more than 1 MiB waits to
   * be written to stdout; the others are dropped, and their number is
   * logged every 5 s (`<n> lines suppressed (stdout)`). The recorded output
   * tail is not affected.
   */
  readonly logOutput?: LogOutput;
}

/**
 * Defines a workflow whose steps are shell commands. Each step runs as a
 * durable `ctx.step` named after it: in its own process group, with
 * `/dev/null` as stdin, its output logged line by line (rate limited, see
 * `logOutput`) and its last bytes (`outputTailBytes`) recorded as the step
 * output `{ exitCode, durationMs, stdoutTail, stderrTail }`. A non-zero
 * exit, a signal or a timeout fails the attempt with `ShellCommandFailed`
 * (exit code, signal and output tails in its `data`), which is retried by
 * the retry policy. Cancelling the run, losing its lease or stopping the
 * worker sends SIGTERM to the command's process group, then SIGKILL after
 * `killGracePeriod`; so does a guard in the group if the worker process
 * dies (see {@link runShellCommand}).
 *
 * Commands get the worker's environment (without `CHIBITEMPO_AUTH_TOKEN`),
 * then `env` of the definition, of the step and of the run input (later
 * ones win), and `CHIBITEMPO_RUN_ID`, `CHIBITEMPO_WORKFLOW`,
 * `CHIBITEMPO_STEP_KEY`, `CHIBITEMPO_ATTEMPT` (the attempt of the step,
 * counting only attempts whose failure was recorded: an attempt cut short
 * by a crash of the worker is not counted), `CHIBITEMPO_RUN_ATTEMPT` (how
 * many times the run has been leased to a worker, `ctx.attempt`: it grows
 * with every take-over after a crash) and `CHIBITEMPO_IDEMPOTENCY_KEY`
 * (`<run id>:<step key>`, stable across attempts) so that scripts can make
 * their effects idempotent: a step runs at least once, and again if the
 * worker dies before its result is recorded.
 *
 * @throws {ShellConfigError} (a `TypeError`) / {RangeError} for invalid options.
 */
export function defineShellWorkflow(
  options: ShellWorkflowOptions,
): WorkflowDefinition<ShellWorkflowInput | undefined, ShellWorkflowOutput> {
  const where = `workflow ${JSON.stringify(options.name)}`;
  const check = <T>(parse: () => T): T => {
    try {
      return parse();
    } catch (err) {
      if (err instanceof ShellConfigError) {
        throw new ShellConfigError(err.path === '' ? where : `${where}: ${err.path}`, err.problem);
      }
      throw err;
    }
  };
  const fixedSteps = options.steps === undefined ? undefined : check(() => parseSteps(options.steps, 'steps'));
  const baseEnv = options.env === undefined ? {} : check(() => parseEnv(options.env, 'env'));
  const inputEnv =
    options.inputEnv === undefined ? undefined : check(() => parseInputEnv(options.inputEnv, 'inputEnv'));
  if (options.cwd !== undefined && (typeof options.cwd !== 'string' || options.cwd === '')) {
    throw new ShellConfigError(`${where}: cwd`, 'expected a directory path');
  }
  const killGraceMs =
    options.killGracePeriod === undefined
      ? DEFAULT_KILL_GRACE_MS
      : toMillis(check(() => parseDuration(options.killGracePeriod, 'killGracePeriod')));
  const tailBytes =
    options.outputTailBytes === undefined
      ? DEFAULT_TAIL_BYTES
      : check(() => parseTailBytes(options.outputTailBytes, 'outputTailBytes'));
  const logOutput =
    options.logOutput === undefined ? true : check(() => parseLogOutput(options.logOutput, 'logOutput'));
  // A schedule's input is checked like any run's, but better now than at every fire.
  options.schedules?.forEach((schedule, i) => {
    if (schedule.input !== undefined) {
      check(() => parseInput(schedule.input, fixedSteps, inputEnv, `schedules[${i}].input`));
    }
  });

  const workflow = defineWorkflow<ShellWorkflowInput | undefined, ShellWorkflowOutput>({
    name: options.name,
    ...(options.queue === undefined ? {} : { queue: options.queue }),
    ...(options.concurrency === undefined ? {} : { concurrency: options.concurrency }),
    ...(options.retry === undefined ? {} : { retry: options.retry }),
    ...(options.timeout === undefined ? {} : { timeout: options.timeout }),
    ...(options.schedules === undefined ? {} : { schedules: options.schedules }),
    async run(ctx: WorkflowContext<ShellWorkflowInput | undefined>, input?: ShellWorkflowInput) {
      const { steps, env: runEnv } = parseInput(input, fixedSteps, inputEnv);
      const summaries: ShellStepSummary[] = [];
      for (const step of steps) {
        try {
          const result = await ctx.step(
            step.name,
            step.retry === undefined ? {} : { retry: step.retry },
            async ({ signal, runId, stepKey, attempt, idempotencyKey }) => {
              const logged = step.logOutput ?? logOutput;
              const limiter =
                logged === false
                  ? undefined
                  : new OutputLogLimiter(
                      (stream, line) => ctx.log.info(line, { step: step.name, stream }),
                      (stream, suppressed) =>
                        ctx.log.info(`${suppressed} lines suppressed (${stream})`, {
                          step: step.name,
                          stream,
                          suppressed,
                        }),
                    );
              try {
                return await runShellCommand({
                  run: step.run,
                  cwd: step.cwd ?? options.cwd,
                  env: commandEnv([baseEnv, step.env, runEnv], {
                    CHIBITEMPO_RUN_ID: runId,
                    CHIBITEMPO_WORKFLOW: ctx.workflow,
                    CHIBITEMPO_STEP_KEY: stepKey,
                    CHIBITEMPO_ATTEMPT: String(attempt),
                    CHIBITEMPO_RUN_ATTEMPT: String(ctx.attempt),
                    CHIBITEMPO_IDEMPOTENCY_KEY: idempotencyKey,
                  }),
                  timeoutMs: step.timeout === undefined ? undefined : toMillis(step.timeout),
                  killGraceMs,
                  tailBytes: step.outputTailBytes ?? tailBytes,
                  signal,
                  onOutput:
                    limiter === undefined
                      ? undefined
                      : (stream, line) => {
                          if (logged === true || stream === 'stderr') {
                            limiter.line(stream, line);
                          }
                        },
                });
              } finally {
                limiter?.end();
              }
            },
          );
          summaries.push({ name: step.name, ok: true, exitCode: result.exitCode, durationMs: result.durationMs });
        } catch (err) {
          if (!(step.continueOnError === true && err instanceof StepFailedError)) {
            throw err;
          }
          const data = (err.info.data ?? {}) as Partial<ShellCommandFailure>;
          ctx.log.warn('step failed; continuing with the next one', { step: step.name, error: err.info.message });
          summaries.push({
            name: step.name,
            ok: false,
            // A timed-out command's own exit code (e.g. 0 from a SIGTERM trap) is no result.
            exitCode: typeof data.exitCode === 'number' && data.timedOut !== true ? data.exitCode : null,
            durationMs: typeof data.durationMs === 'number' ? data.durationMs : null,
            error: `${err.info.name}: ${err.info.message}`,
          });
        }
      }
      return { steps: summaries };
    },
  });
  // A stopped command gets its kill grace period (and its pipes a moment to
  // drain) before its step function returns: the worker waits that long
  // before the run's slot is reused or the run handed back.
  setStepStopTimeout(workflow, killGraceMs + PIPE_DRAIN_MS + STOP_MARGIN_MS);
  return workflow;
}

/** Added to the time a stopped command may take to exit (see `setStepStopTimeout`). */
const STOP_MARGIN_MS = 1_000;

/** The steps and environment of a run: validated input (at `path`) over the definition. */
function parseInput(
  input: unknown,
  fixedSteps: readonly ShellStep[] | undefined,
  allowedEnv: InputEnv | undefined,
  path = 'input',
): { steps: readonly ShellStep[]; env: Record<string, string> | undefined } {
  const stepsPath = `${path}.steps`;
  if (input === undefined || input === null) {
    if (fixedSteps === undefined) {
      throw new ShellConfigError(stepsPath, 'required: this workflow has no fixed steps');
    }
    return { steps: fixedSteps, env: undefined };
  }
  const obj = expectObject(input, path);
  for (const key of Object.keys(obj)) {
    if (key !== 'steps' && key !== 'env') {
      throw new ShellConfigError(`${path}.${key}`, 'unknown field (expected steps or env)');
    }
  }
  const env = obj['env'] === undefined || obj['env'] === null ? undefined : parseEnv(obj['env'], `${path}.env`);
  if (obj['steps'] !== undefined && obj['steps'] !== null) {
    if (fixedSteps !== undefined) {
      throw new ShellConfigError(stepsPath, 'not allowed: this workflow has fixed steps');
    }
    return { steps: parseSteps(obj['steps'], stepsPath), env };
  }
  if (fixedSteps === undefined) {
    throw new ShellConfigError(stepsPath, 'required: this workflow has no fixed steps');
  }
  if (env !== undefined) {
    checkInputEnv(env, allowedEnv, `${path}.env`);
  }
  return { steps: fixedSteps, env };
}

/** The environment of a command: the process's (minus credentials), then `layers`, then `fixed`. */
function commandEnv(
  layers: ReadonlyArray<Readonly<Record<string, string>> | undefined>,
  fixed: Readonly<Record<(typeof RESERVED_ENV)[number], string>>,
): Record<string, string | undefined> {
  const env = inheritedEnv();
  for (const layer of layers) {
    Object.assign(env, layer);
  }
  return Object.assign(env, fixed);
}
