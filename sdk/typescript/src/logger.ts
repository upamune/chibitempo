import { serializeError } from './errors.js';

/** Log severity, from most to least verbose. */
export type LogLevel = 'debug' | 'info' | 'warn' | 'error';

/** Structured context attached to a log entry. `error` may hold an `Error`. */
export type LogFields = Record<string, unknown>;

/**
 * A minimal structured logger. Any object with these four methods can be
 * plugged in (pino, winston and bunyan loggers can be adapted in one line).
 */
export interface Logger {
  /** Details for debugging (e.g. every lease, suspension and retried API call). */
  debug(message: string, fields?: LogFields): void;
  /** Normal operation (e.g. worker started, run completed). */
  info(message: string, fields?: LogFields): void;
  /** Something failed but is retried or handled (e.g. a step attempt, a transient API error). */
  warn(message: string, fields?: LogFields): void;
  /** Something failed that needs attention (e.g. a schedule rejected by the server). */
  error(message: string, fields?: LogFields): void;
}

/** Options of {@link createConsoleLogger}. */
export interface ConsoleLoggerOptions {
  /**
   * Minimum level to print. Defaults to the `CHIBITEMPO_LOG_LEVEL` environment
   * variable, or `info`.
   */
  level?: LogLevel;
  /** `text` (default): human readable lines; `json`: one JSON object per line. */
  format?: 'text' | 'json';
}

const LEVELS: Readonly<Record<LogLevel, number>> = { debug: 10, info: 20, warn: 30, error: 40 };

function isLogLevel(value: unknown): value is LogLevel {
  return typeof value === 'string' && Object.hasOwn(LEVELS, value);
}

/**
 * Creates the default logger, which writes to the console (`debug`/`info` to
 * stdout, `warn`/`error` to stderr).
 */
export function createConsoleLogger(options: ConsoleLoggerOptions = {}): Logger {
  const envLevel = globalThis.process?.env['CHIBITEMPO_LOG_LEVEL']?.toLowerCase();
  const level = options.level ?? (isLogLevel(envLevel) ? envLevel : 'info');
  const threshold = LEVELS[level];
  const format = options.format ?? 'text';

  const write = (lvl: LogLevel, message: string, fields: LogFields | undefined): void => {
    if (LEVELS[lvl] < threshold) {
      return;
    }
    const line = format === 'json' ? jsonLine(lvl, message, fields) : textLine(lvl, message, fields);
    if (lvl === 'error') {
      console.error(line);
    } else if (lvl === 'warn') {
      console.warn(line);
    } else {
      console.log(line);
    }
  };

  const logger: Logger = {
    debug: (message, fields) => write('debug', message, fields),
    info: (message, fields) => write('info', message, fields),
    warn: (message, fields) => write('warn', message, fields),
    error: (message, fields) => write('error', message, fields),
  };
  Object.defineProperty(logger, CONSOLE_LOGGER, { value: { format, level } satisfies ConsoleLoggerSettings });
  return logger;
}

/** How a logger made by {@link createConsoleLogger} writes. */
export interface ConsoleLoggerSettings {
  readonly format: 'text' | 'json';
  readonly level: LogLevel;
}

/** Key of the {@link ConsoleLoggerSettings} of a console logger (not part of the `Logger` interface). */
const CONSOLE_LOGGER: unique symbol = Symbol('chibitempo.consoleLogger');

/**
 * The settings of a logger made by {@link createConsoleLogger}, `undefined`
 * for any other logger. (The Worker's heartbeat thread writes a few lines
 * straight to stderr, in the same format.)
 */
export function consoleLoggerSettings(logger: Logger): ConsoleLoggerSettings | undefined {
  return (logger as { [CONSOLE_LOGGER]?: ConsoleLoggerSettings })[CONSOLE_LOGGER];
}

/** A logger that discards everything. */
export const silentLogger: Logger = {
  debug: () => {},
  info: () => {},
  warn: () => {},
  error: () => {},
};

/** Returns a logger that adds `bound` to the fields of every entry. */
export function withFields(logger: Logger, bound: LogFields): Logger {
  const merge = (fields: LogFields | undefined): LogFields => (fields ? { ...bound, ...fields } : bound);
  return {
    debug: (message, fields) => logger.debug(message, merge(fields)),
    info: (message, fields) => logger.info(message, merge(fields)),
    warn: (message, fields) => logger.warn(message, merge(fields)),
    error: (message, fields) => logger.error(message, merge(fields)),
  };
}

/**
 * Control characters other than tab: C0, DEL and C1. Messages and values
 * often carry text nobody controls (a command's output lines, error
 * messages), and a raw `\r`, `\n` or escape sequence could forge log lines
 * or drive the terminal (e.g. set its title or clipboard).
 */
// biome-ignore lint/suspicious/noControlCharactersInRegex: matching them is the point
const CONTROL_CHARS = /[\u0000-\u0008\u000a-\u001f\u007f-\u009f]/g;

/** `text` with control characters (except tab) written as `\xNN`. */
function escapeControlChars(text: string): string {
  return text.replace(CONTROL_CHARS, (c) => `\\x${c.charCodeAt(0).toString(16).padStart(2, '0')}`);
}

/**
 * A human-readable line. Control characters in it are escaped (the stack
 * trace keeps its line breaks), so that each entry stays one line (plus its
 * indented stack) and cannot drive the terminal.
 */
function textLine(level: LogLevel, message: string, fields: LogFields | undefined): string {
  let line = `${new Date().toISOString()} ${level.toUpperCase().padEnd(5)} ${message}`;
  let stack: string | undefined;
  for (const [key, value] of Object.entries(fields ?? {})) {
    if (value === undefined) {
      continue;
    }
    if (value instanceof Error) {
      line += ` ${key}=${formatValue(`${value.name}: ${value.message}`)}`;
      // Stack traces only where they help: errors and debugging. Warnings are
      // mostly expected, retried failures and stay on one line.
      if (level === 'error' || level === 'debug') {
        stack = value.stack;
      }
      continue;
    }
    line += ` ${key}=${formatValue(value)}`;
  }
  line = escapeControlChars(line);
  return stack ? `${line}\n${indent(stack.split('\n').map(escapeControlChars).join('\n'))}` : line;
}

function jsonLine(level: LogLevel, message: string, fields: LogFields | undefined): string {
  const entry: Record<string, unknown> = { time: new Date().toISOString(), level, msg: message };
  for (const [key, value] of Object.entries(fields ?? {})) {
    entry[key] = value instanceof Error ? serializeError(value) : value;
  }
  try {
    return JSON.stringify(entry);
  } catch {
    return JSON.stringify({ time: entry['time'], level, msg: message, note: 'fields not serializable' });
  }
}

function formatValue(value: unknown): string {
  if (typeof value === 'string') {
    return /^[\w.:/@#-]+$/.test(value) ? value : JSON.stringify(value);
  }
  if (typeof value === 'number' || typeof value === 'boolean' || value === null) {
    return String(value);
  }
  try {
    return JSON.stringify(value) ?? String(value);
  } catch {
    return String(value);
  }
}

function indent(text: string): string {
  return text
    .split('\n')
    .map((l) => `    ${l}`)
    .join('\n');
}
