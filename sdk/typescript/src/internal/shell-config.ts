/**
 * Validation of shell steps (options of `defineShellWorkflow`, run inputs)
 * and of the job files of `chibitempo-shell`. Every error names the path of
 * the offending field, e.g. `jobs[1].steps[0].run`.
 */

import { dirname, isAbsolute, resolve } from 'node:path';
import { type Duration, toMillis } from '../duration.js';
import type { OverlapPolicy } from '../gen/types.gen.js';
import { type RetryPolicy, resolveRetryPolicy } from '../retry.js';
import type { ShellStep } from '../shell.js';
import { hasControlChars } from '../workflow.js';

/** A shell step definition or job file is invalid. `path` names the field (e.g. `jobs[0].steps[1].run`). */
export class ShellConfigError extends TypeError {
  /** The offending field, e.g. `jobs[0].steps[1].run` (empty for the document itself). */
  readonly path: string;
  /** What is wrong with it. */
  readonly problem: string;

  constructor(path: string, problem: string) {
    super(path === '' ? problem : `${path}: ${problem}`);
    this.name = 'ShellConfigError';
    this.path = path;
    this.problem = problem;
  }
}

/** Environment variables the runner sets for every command; they cannot be configured. */
export const RESERVED_ENV = [
  'CHIBITEMPO_RUN_ID',
  'CHIBITEMPO_WORKFLOW',
  'CHIBITEMPO_STEP_KEY',
  'CHIBITEMPO_ATTEMPT',
  'CHIBITEMPO_RUN_ATTEMPT',
  'CHIBITEMPO_IDEMPOTENCY_KEY',
] as const;

const ENV_NAME = /^[A-Za-z_][A-Za-z0-9_]*$/;
const SCHEDULE_ID = /^[A-Za-z0-9._:-]{1,128}$/;
const NAME_MAX = 256;
const STEP_KEY_MAX = 512;
/** Largest configurable output tail (per stream). */
export const MAX_TAIL_BYTES = 1024 * 1024;

/** A cron schedule of a job in a job file. */
export interface ShellJobSchedule {
  readonly id: string;
  readonly cron: string;
  readonly timezone?: string;
  readonly overlapPolicy?: OverlapPolicy;
  readonly catchupWindow?: Duration;
  readonly timeout?: Duration;
  readonly paused?: boolean;
  /** Environment of the runs it starts (their input's `env`). */
  readonly env?: Readonly<Record<string, string>>;
}

/** A job of a job file: a workflow with fixed shell steps. */
export interface ShellJob {
  readonly name: string;
  readonly description?: string;
  readonly queue?: string;
  readonly concurrency?: number;
  readonly timeout?: Duration;
  readonly retry?: RetryPolicy;
  readonly env?: Readonly<Record<string, string>>;
  /** Variables a run's input (`env`) may set (see {@link InputEnv}). Default: none. */
  readonly inputEnv?: InputEnv;
  readonly cwd?: string;
  readonly killGracePeriod?: Duration;
  /** Bytes of stdout and of stderr kept in each step's recorded output (the end of it). */
  readonly outputTailBytes?: number;
  /** Which output lines of the commands are logged (see {@link LogOutput}). */
  readonly logOutput?: LogOutput;
  readonly schedules: readonly ShellJobSchedule[];
  readonly steps: readonly ShellStep[];
}

/**
 * Which output lines of a command are logged (at info level, rate limited):
 * `true` all, `"stderr"` only those written to stderr, `false` none. The
 * recorded output tail of the step does not depend on it.
 */
export type LogOutput = boolean | 'stderr';

/**
 * The variables a run's input (`env`) may set for fixed steps: a list of
 * names; an object mapping each name to a regular expression its whole
 * value must match (`""` for any value); or `true` for any variable.
 */
export type InputEnv = readonly string[] | Readonly<Record<string, string>> | true;

/** A validated job file. */
export interface ShellJobsConfig {
  readonly jobs: readonly ShellJob[];
}

type Obj = Record<string, unknown>;

/** `path` extended by an object key or array index. */
export function at(path: string, key: string | number): string {
  if (typeof key === 'number') {
    return `${path}[${key}]`;
  }
  return path === '' ? key : `${path}.${key}`;
}

function describe(value: unknown): string {
  if (value === null) return 'null';
  if (Array.isArray(value)) return 'an array';
  if (typeof value === 'string')
    return `the string ${JSON.stringify(value.length > 40 ? `${value.slice(0, 40)}…` : value)}`;
  return typeof value === 'object' ? 'an object' : `${typeof value} ${String(value)}`;
}

export function expectObject(value: unknown, path: string): Obj {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) {
    throw new ShellConfigError(path, `expected an object, got ${describe(value)}`);
  }
  return value as Obj;
}

/** Rejects keys other than `allowed` (keys starting with `//` are comments). */
function checkKeys(obj: Obj, allowed: readonly string[], path: string): void {
  for (const key of Object.keys(obj)) {
    if (!allowed.includes(key) && !key.startsWith('//')) {
      throw new ShellConfigError(at(path, key), `unknown field (expected one of: ${allowed.join(', ')})`);
    }
  }
}

/** Parses `obj[key]` with `parse` unless it is absent (`undefined` or `null`). */
function optional<T>(obj: Obj, key: string, path: string, parse: (value: unknown, path: string) => T): T | undefined {
  const value = obj[key];
  return value === undefined || value === null ? undefined : parse(value, at(path, key));
}

function required<T>(obj: Obj, key: string, path: string, parse: (value: unknown, path: string) => T): T {
  const value = obj[key];
  if (value === undefined || value === null) {
    throw new ShellConfigError(at(path, key), 'required');
  }
  return parse(value, at(path, key));
}

function parseString(value: unknown, path: string, max: number, what = 'string'): string {
  if (typeof value !== 'string' || value.length === 0 || value.length > max || hasControlChars(value)) {
    throw new ShellConfigError(
      path,
      `expected a ${what} of 1-${max} characters without control characters, got ${describe(value)}`,
    );
  }
  return value;
}

export function parseName(value: unknown, path: string): string {
  return parseString(value, path, NAME_MAX, 'name');
}

function parseText(value: unknown, path: string): string {
  if (typeof value !== 'string') {
    throw new ShellConfigError(path, `expected a string, got ${describe(value)}`);
  }
  return value;
}

function parseBoolean(value: unknown, path: string): boolean {
  if (typeof value !== 'boolean') {
    throw new ShellConfigError(path, `expected true or false, got ${describe(value)}`);
  }
  return value;
}

/** `true`, `false` or `"stderr"` (see {@link LogOutput}). */
export function parseLogOutput(value: unknown, path: string): LogOutput {
  if (value !== true && value !== false && value !== 'stderr') {
    throw new ShellConfigError(path, `expected true, false or "stderr", got ${describe(value)}`);
  }
  return value;
}

function parsePositiveInteger(value: unknown, path: string): number {
  if (typeof value !== 'number' || !Number.isInteger(value) || value < 1) {
    throw new ShellConfigError(path, `expected a positive integer, got ${describe(value)}`);
  }
  return value;
}

/** A duration (milliseconds or a string like `"30s"`); `positive`: more than zero. */
export function parseDuration(value: unknown, path: string, positive = false): Duration {
  if (typeof value !== 'number' && typeof value !== 'string') {
    throw new ShellConfigError(
      path,
      `expected a duration (milliseconds or e.g. "30s", "5m", "1h30m"), got ${describe(value)}`,
    );
  }
  let ms: number;
  try {
    ms = toMillis(value);
  } catch (err) {
    throw new ShellConfigError(path, err instanceof Error ? err.message : String(err));
  }
  if (positive && ms <= 0) {
    throw new ShellConfigError(path, 'must be longer than zero');
  }
  return value;
}

/** Environment variables: names like shell variables, string values without NUL characters. */
export function parseEnv(value: unknown, path: string): Record<string, string> {
  const obj = expectObject(value, path);
  const env: Record<string, string> = {};
  for (const [name, v] of Object.entries(obj)) {
    const p = at(path, name);
    if (!ENV_NAME.test(name)) {
      throw new ShellConfigError(
        p,
        'invalid environment variable name (expected letters, digits and _, not starting with a digit)',
      );
    }
    if ((RESERVED_ENV as readonly string[]).includes(name)) {
      throw new ShellConfigError(p, 'is set by the runner for every command and cannot be configured');
    }
    if (typeof v !== 'string' || v.includes('\0')) {
      throw new ShellConfigError(p, `expected a string without NUL characters, got ${describe(v)}`);
    }
    env[name] = v;
  }
  return env;
}

/** A command: a non-empty string for `/bin/sh -c`, or an argument vector. */
function parseRun(value: unknown, path: string): string | string[] {
  if (typeof value === 'string') {
    if (value.trim() === '' || value.includes('\0')) {
      throw new ShellConfigError(path, 'expected a non-empty command without NUL characters');
    }
    return value;
  }
  if (Array.isArray(value)) {
    if (value.length === 0) {
      throw new ShellConfigError(path, 'expected a non-empty array (the program and its arguments)');
    }
    return value.map((arg, i) => {
      if (typeof arg !== 'string' || arg.includes('\0') || (i === 0 && arg === '')) {
        throw new ShellConfigError(
          at(path, i),
          i === 0
            ? 'expected the program to run (a non-empty string)'
            : `expected a string without NUL characters, got ${describe(arg)}`,
        );
      }
      return arg;
    });
  }
  throw new ShellConfigError(
    path,
    `expected a command string (run with /bin/sh -c) or an array of strings (program and arguments), got ${describe(value)}`,
  );
}

/** A working directory; relative paths are resolved against `baseDir` when given. */
function parseCwd(value: unknown, path: string, baseDir: string | undefined): string {
  if (typeof value !== 'string' || value === '' || value.includes('\0')) {
    throw new ShellConfigError(path, `expected a directory path, got ${describe(value)}`);
  }
  return baseDir !== undefined && !isAbsolute(value) ? resolve(baseDir, value) : value;
}

const RETRY_KEYS = ['maxAttempts', 'initialInterval', 'backoffCoefficient', 'maxInterval', 'nonRetryableErrors'];

export function parseRetry(value: unknown, path: string): RetryPolicy {
  const obj = expectObject(value, path);
  checkKeys(obj, RETRY_KEYS, path);
  const policy: RetryPolicy = {};
  const maxAttempts = optional(obj, 'maxAttempts', path, parsePositiveInteger);
  if (maxAttempts !== undefined) policy.maxAttempts = maxAttempts;
  const initialInterval = optional(obj, 'initialInterval', path, (v, p) => parseDuration(v, p));
  if (initialInterval !== undefined) policy.initialInterval = initialInterval;
  const maxInterval = optional(obj, 'maxInterval', path, (v, p) => parseDuration(v, p));
  if (maxInterval !== undefined) policy.maxInterval = maxInterval;
  const coefficient = optional(obj, 'backoffCoefficient', path, (v, p) => {
    if (typeof v !== 'number' || !Number.isFinite(v) || v < 1) {
      throw new ShellConfigError(p, `expected a number >= 1, got ${describe(v)}`);
    }
    return v;
  });
  if (coefficient !== undefined) policy.backoffCoefficient = coefficient;
  const names = optional(obj, 'nonRetryableErrors', path, (v, p) => {
    if (!Array.isArray(v)) {
      throw new ShellConfigError(p, `expected an array of error names, got ${describe(v)}`);
    }
    return v.map((name, i) => parseText(name, at(p, i)));
  });
  if (names !== undefined) policy.nonRetryableErrors = names;
  try {
    resolveRetryPolicy(policy);
  } catch (err) {
    throw new ShellConfigError(path, err instanceof Error ? err.message : String(err));
  }
  return policy;
}

const STEP_KEYS = ['name', 'run', 'cwd', 'env', 'timeout', 'retry', 'continueOnError', 'outputTailBytes', 'logOutput'];

/** One shell step. Relative `cwd`s are resolved against `baseDir` when given. */
export function parseStep(value: unknown, path: string, baseDir?: string): ShellStep {
  const obj = expectObject(value, path);
  checkKeys(obj, STEP_KEYS, path);
  const step: {
    -readonly [K in keyof ShellStep]: ShellStep[K];
  } = {
    name: required(obj, 'name', path, (v, p) => parseString(v, p, STEP_KEY_MAX, 'step name')),
    run: required(obj, 'run', path, parseRun),
  };
  const cwd = optional(obj, 'cwd', path, (v, p) => parseCwd(v, p, baseDir));
  if (cwd !== undefined) step.cwd = cwd;
  const env = optional(obj, 'env', path, parseEnv);
  if (env !== undefined) step.env = env;
  const timeout = optional(obj, 'timeout', path, (v, p) => parseDuration(v, p, true));
  if (timeout !== undefined) step.timeout = timeout;
  const retry = optional(obj, 'retry', path, parseRetry);
  if (retry !== undefined) step.retry = retry;
  const continueOnError = optional(obj, 'continueOnError', path, parseBoolean);
  if (continueOnError !== undefined) step.continueOnError = continueOnError;
  const outputTailBytes = optional(obj, 'outputTailBytes', path, parseTailBytes);
  if (outputTailBytes !== undefined) step.outputTailBytes = outputTailBytes;
  const logOutput = optional(obj, 'logOutput', path, parseLogOutput);
  if (logOutput !== undefined) step.logOutput = logOutput;
  return step;
}

/**
 * The variables a run's input may set for fixed steps (see {@link InputEnv}),
 * validated: names like environment variables and not reserved, patterns
 * valid regular expressions.
 */
export function parseInputEnv(value: unknown, path: string): InputEnv {
  if (value === true) {
    return true;
  }
  const checkName = (name: unknown, p: string): string => {
    if (typeof name !== 'string' || !ENV_NAME.test(name)) {
      throw new ShellConfigError(p, `expected an environment variable name, got ${describe(name)}`);
    }
    if ((RESERVED_ENV as readonly string[]).includes(name)) {
      throw new ShellConfigError(p, 'is set by the runner for every command and cannot be configured');
    }
    return name;
  };
  if (Array.isArray(value)) {
    return value.map((name, i) => checkName(name, at(path, i)));
  }
  if (typeof value !== 'object' || value === null) {
    throw new ShellConfigError(
      path,
      `expected an array of environment variable names, an object of names and value patterns, or true for any, got ${describe(value)}`,
    );
  }
  const patterns: Record<string, string> = {};
  for (const [name, pattern] of Object.entries(value)) {
    const p = at(path, name);
    checkName(name, p);
    if (typeof pattern !== 'string') {
      throw new ShellConfigError(
        p,
        `expected a regular expression for the value (or "" for any), got ${describe(pattern)}`,
      );
    }
    try {
      valuePattern(pattern);
    } catch (err) {
      throw new ShellConfigError(p, `invalid regular expression: ${err instanceof Error ? err.message : String(err)}`);
    }
    patterns[name] = pattern;
  }
  return patterns;
}

function isNameList(allowed: InputEnv | undefined): allowed is readonly string[] {
  return Array.isArray(allowed);
}

/** The regular expression a whole value must match, or `undefined` for any value. */
function valuePattern(pattern: string): RegExp | undefined {
  return pattern === '' ? undefined : new RegExp(`^(?:${pattern})$`, 'u');
}

/**
 * Checks that the variables of `env` (a run's input) are allowed by
 * `allowed` (the `inputEnv` of the job) and that their values match its
 * patterns.
 *
 * @throws {ShellConfigError} for the first one that is not.
 */
export function checkInputEnv(
  env: Readonly<Record<string, string>>,
  allowed: InputEnv | undefined,
  path: string,
): void {
  if (allowed === true) {
    return;
  }
  const list = isNameList(allowed) ? allowed : undefined;
  const patterns: Readonly<Record<string, string>> = isNameList(allowed) ? {} : (allowed ?? {});
  const names: readonly string[] = list ?? Object.keys(patterns);
  for (const [name, value] of Object.entries(env)) {
    if (!names.includes(name)) {
      throw new ShellConfigError(
        at(path, name),
        names.length === 0
          ? 'not allowed: this job takes no environment variables from its input (see inputEnv)'
          : `not allowed: this job takes only ${names.join(', ')} from its input (see inputEnv)`,
      );
    }
    const pattern = Object.hasOwn(patterns, name) ? patterns[name] : undefined;
    if (pattern !== undefined && valuePattern(pattern)?.test(value) === false) {
      throw new ShellConfigError(
        at(path, name),
        `not allowed: the value must match ${JSON.stringify(pattern)} (see inputEnv)`,
      );
    }
  }
}

/** A non-empty list of steps with unique names. */
export function parseSteps(value: unknown, path: string, baseDir?: string): ShellStep[] {
  if (!Array.isArray(value)) {
    throw new ShellConfigError(path, `expected an array of steps, got ${describe(value)}`);
  }
  if (value.length === 0) {
    throw new ShellConfigError(path, 'expected at least one step');
  }
  const names = new Set<string>();
  return value.map((item, i) => {
    const step = parseStep(item, at(path, i), baseDir);
    if (names.has(step.name)) {
      throw new ShellConfigError(at(at(path, i), 'name'), `duplicate step name ${JSON.stringify(step.name)}`);
    }
    names.add(step.name);
    return step;
  });
}

/** Bytes kept of each output stream: an integer between 0 and 1 MiB. */
export function parseTailBytes(value: unknown, path: string): number {
  if (typeof value !== 'number' || !Number.isInteger(value) || value < 0 || value > MAX_TAIL_BYTES) {
    throw new ShellConfigError(path, `expected an integer between 0 and ${MAX_TAIL_BYTES}, got ${describe(value)}`);
  }
  return value;
}

const SCHEDULE_KEYS = ['id', 'cron', 'timezone', 'overlapPolicy', 'catchupWindow', 'timeout', 'paused', 'env'];

function parseSchedule(value: unknown, path: string, jobName: string, index: number, count: number): ShellJobSchedule {
  const obj = expectObject(value, path);
  checkKeys(obj, SCHEDULE_KEYS, path);
  let id = optional(obj, 'id', path, (v, p) => {
    if (typeof v !== 'string' || !SCHEDULE_ID.test(v)) {
      throw new ShellConfigError(p, `expected 1-128 characters of A-Za-z0-9._:-, got ${describe(v)}`);
    }
    return v;
  });
  if (id === undefined) {
    id = count === 1 ? jobName : `${jobName}:${index + 1}`;
    if (!SCHEDULE_ID.test(id)) {
      throw new ShellConfigError(
        at(path, 'id'),
        `required: the job name is not a valid schedule id (1-128 characters of A-Za-z0-9._:-), so give the schedule an id`,
      );
    }
  }
  const cron = required(obj, 'cron', path, (v, p) => {
    if (typeof v !== 'string' || v.trim() === '') {
      throw new ShellConfigError(p, `expected a cron expression (e.g. "0 3 * * *" or "@daily"), got ${describe(v)}`);
    }
    return v;
  });
  const schedule: { -readonly [K in keyof ShellJobSchedule]: ShellJobSchedule[K] } = { id, cron };
  const timezone = optional(obj, 'timezone', path, (v, p) => parseString(v, p, 64, 'time zone'));
  if (timezone !== undefined) schedule.timezone = timezone;
  const overlapPolicy = optional(obj, 'overlapPolicy', path, (v, p) => {
    if (v !== 'skip' && v !== 'allow') {
      throw new ShellConfigError(p, `expected "skip" or "allow", got ${describe(v)}`);
    }
    return v;
  });
  if (overlapPolicy !== undefined) schedule.overlapPolicy = overlapPolicy;
  const catchupWindow = optional(obj, 'catchupWindow', path, (v, p) => parseDuration(v, p));
  if (catchupWindow !== undefined) schedule.catchupWindow = catchupWindow;
  const timeout = optional(obj, 'timeout', path, (v, p) => parseDuration(v, p, true));
  if (timeout !== undefined) schedule.timeout = timeout;
  const paused = optional(obj, 'paused', path, parseBoolean);
  if (paused !== undefined) schedule.paused = paused;
  const env = optional(obj, 'env', path, parseEnv);
  if (env !== undefined) schedule.env = env;
  return schedule;
}

const JOB_KEYS = [
  'name',
  'description',
  'queue',
  'concurrency',
  'timeout',
  'retry',
  'env',
  'inputEnv',
  'cwd',
  'killGracePeriod',
  'outputTailBytes',
  'logOutput',
  'schedules',
  'steps',
];

function parseJob(
  value: unknown,
  path: string,
  baseDir: string,
  sharedEnv: Record<string, string> | undefined,
): ShellJob {
  const obj = expectObject(value, path);
  checkKeys(obj, JOB_KEYS, path);
  const name = required(obj, 'name', path, parseName);
  const job: { -readonly [K in keyof ShellJob]: ShellJob[K] } = {
    name,
    schedules: [],
    steps: required(obj, 'steps', path, (v, p) => parseSteps(v, p, baseDir)),
  };
  const description = optional(obj, 'description', path, parseText);
  if (description !== undefined) job.description = description;
  const queue = optional(obj, 'queue', path, parseName);
  if (queue !== undefined) job.queue = queue;
  const concurrency = optional(obj, 'concurrency', path, parsePositiveInteger);
  if (concurrency !== undefined) job.concurrency = concurrency;
  const timeout = optional(obj, 'timeout', path, (v, p) => parseDuration(v, p, true));
  if (timeout !== undefined) job.timeout = timeout;
  const retry = optional(obj, 'retry', path, parseRetry);
  if (retry !== undefined) job.retry = retry;
  const env = optional(obj, 'env', path, parseEnv);
  if (env !== undefined || sharedEnv !== undefined) job.env = { ...sharedEnv, ...env };
  const inputEnv = optional(obj, 'inputEnv', path, parseInputEnv);
  if (inputEnv !== undefined) job.inputEnv = inputEnv;
  const cwd = optional(obj, 'cwd', path, (v, p) => parseCwd(v, p, baseDir));
  if (cwd !== undefined) job.cwd = cwd;
  const killGracePeriod = optional(obj, 'killGracePeriod', path, (v, p) => parseDuration(v, p));
  if (killGracePeriod !== undefined) job.killGracePeriod = killGracePeriod;
  const outputTailBytes = optional(obj, 'outputTailBytes', path, parseTailBytes);
  if (outputTailBytes !== undefined) job.outputTailBytes = outputTailBytes;
  const logOutput = optional(obj, 'logOutput', path, parseLogOutput);
  if (logOutput !== undefined) job.logOutput = logOutput;
  const schedules = optional(obj, 'schedules', path, (v, p) => {
    if (!Array.isArray(v)) {
      throw new ShellConfigError(p, `expected an array of schedules, got ${describe(v)}`);
    }
    return v.map((s, i) => parseSchedule(s, at(p, i), name, i, v.length));
  });
  if (schedules !== undefined) {
    // A schedule's env becomes the input of the runs it starts.
    schedules.forEach((schedule, i) => {
      if (schedule.env !== undefined) {
        checkInputEnv(schedule.env, inputEnv, at(at(at(path, 'schedules'), i), 'env'));
      }
    });
    job.schedules = schedules;
  }
  return job;
}

/**
 * Parses and validates a job file (JSON). Relative working directories are
 * resolved against the file's directory.
 *
 * @param file Path of the file, for messages and relative `cwd`s.
 * @throws {ShellConfigError} naming the offending field.
 */
export function parseJobsConfig(text: string, file: string): ShellJobsConfig {
  let document: unknown;
  try {
    document = JSON.parse(text);
  } catch (err) {
    throw new ShellConfigError('', `not valid JSON: ${err instanceof Error ? err.message : String(err)}`);
  }
  const root = expectObject(document, '');
  checkKeys(root, ['$schema', 'env', 'jobs'], '');
  const sharedEnv = optional(root, 'env', '', parseEnv);
  const jobs = required(root, 'jobs', '', (v, p) => {
    if (!Array.isArray(v)) {
      throw new ShellConfigError(p, `expected an array of jobs, got ${describe(v)}`);
    }
    if (v.length === 0) {
      throw new ShellConfigError(p, 'expected at least one job');
    }
    return v.map((job, i) => parseJob(job, at(p, i), dirname(resolve(file)), sharedEnv));
  });
  const names = new Map<string, number>();
  const scheduleIds = new Map<string, string>();
  jobs.forEach((job, i) => {
    if (names.has(job.name)) {
      throw new ShellConfigError(
        `jobs[${i}].name`,
        `duplicate job name ${JSON.stringify(job.name)} (also jobs[${names.get(job.name)}])`,
      );
    }
    names.set(job.name, i);
    job.schedules.forEach((schedule, j) => {
      const path = `jobs[${i}].schedules[${j}].id`;
      const other = scheduleIds.get(schedule.id);
      if (other !== undefined) {
        throw new ShellConfigError(
          path,
          `duplicate schedule id ${JSON.stringify(schedule.id)} (also ${other}); schedule ids are unique per server`,
        );
      }
      scheduleIds.set(schedule.id, path);
    });
  });
  return { jobs };
}
