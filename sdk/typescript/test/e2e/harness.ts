/**
 * Helpers for end-to-end tests: start / stop the real server binary on a free
 * port with a temporary database, and run worker processes.
 *
 * The binary is taken from `CHIBITEMPO_BIN` (default: the cargo debug build at
 * `../../target/debug/chibitempo`). When it does not exist the suites are
 * skipped with a message.
 */

import { type ChildProcess, spawn } from 'node:child_process';
import { existsSync, mkdtempSync, openSync, readFileSync, rmSync } from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { Client, type ClientOptions } from '../../src/index.js';

const PACKAGE_DIR = resolve(dirname(fileURLToPath(import.meta.url)), '../..');

/** Path of the server binary under test. */
export const SERVER_BIN = resolve(PACKAGE_DIR, process.env['CHIBITEMPO_BIN'] ?? '../../target/debug/chibitempo');

/** `true` if the server binary exists; suites use `describe.skipIf(!serverAvailable)`. */
export const serverAvailable = existsSync(SERVER_BIN);

/** Resolves after `ms` milliseconds. */
export function delay(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

/** Polls `predicate` until it returns true. */
export async function waitFor(
  predicate: () => boolean | Promise<boolean>,
  timeoutMs = 20_000,
  what = 'condition',
): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!(await predicate())) {
    if (Date.now() > deadline) {
      throw new Error(`timed out waiting for ${what}`);
    }
    await delay(25);
  }
}

async function freePort(): Promise<number> {
  return new Promise((resolvePort, reject) => {
    const server = createServer();
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const address = server.address();
      server.close(() => {
        if (address && typeof address === 'object') {
          resolvePort(address.port);
        } else {
          reject(new Error('could not determine a free port'));
        }
      });
    });
  });
}

/** A running server process with its own temporary directory and database. */
export class TestServer {
  readonly dir: string;
  readonly port: number;
  readonly url: string;
  private readonly extraArgs: ReadonlyArray<string>;
  private child: ChildProcess | undefined;

  private constructor(dir: string, port: number, extraArgs: ReadonlyArray<string>) {
    this.dir = dir;
    this.port = port;
    this.url = `http://127.0.0.1:${port}`;
    this.extraArgs = extraArgs;
  }

  /**
   * Starts a fresh server (new temporary directory, free port).
   *
   * @param extraArgs Additional `serve` flags, kept across restarts (e.g. `['--auth-token', 's3cret']`).
   */
  static async start(extraArgs: ReadonlyArray<string> = []): Promise<TestServer> {
    const server = new TestServer(mkdtempSync(join(tmpdir(), 'chibitempo-e2e-')), await freePort(), extraArgs);
    await server.spawn();
    return server;
  }

  get dbPath(): string {
    return join(this.dir, 'chibitempo.db');
  }

  /** A client for this server. */
  client(options: Omit<ClientOptions, 'baseUrl'> = {}): Client {
    return new Client({ ...options, baseUrl: this.url });
  }

  /** Stops the server (`SIGTERM` = graceful, `SIGKILL` = crash). */
  async stop(signal: NodeJS.Signals = 'SIGTERM'): Promise<void> {
    const child = this.child;
    this.child = undefined;
    if (!child || child.exitCode !== null) {
      return;
    }
    const exited = new Promise<void>((r) => child.once('exit', () => r()));
    child.kill(signal);
    await Promise.race([exited, delay(15_000)]);
    if (child.exitCode === null && child.signalCode === null) {
      child.kill('SIGKILL');
      await exited;
    }
  }

  /** Stops and starts the server on the same port and database. */
  async restart(signal: NodeJS.Signals = 'SIGTERM'): Promise<void> {
    await this.stop(signal);
    await this.spawn();
  }

  /** Stops the server and removes its directory. */
  async dispose(): Promise<void> {
    await this.stop();
    rmSync(this.dir, { recursive: true, force: true });
  }

  /** The server's log output so far (for debugging failed tests). */
  log(): string {
    try {
      return readFileSync(join(this.dir, 'server.log'), 'utf8');
    } catch {
      return '';
    }
  }

  private async spawn(): Promise<void> {
    const log = openSync(join(this.dir, 'server.log'), 'a');
    const child = spawn(
      SERVER_BIN,
      [
        'serve',
        '--listen',
        `127.0.0.1:${this.port}`,
        '--db',
        this.dbPath,
        '--log',
        'warn',
        '--no-ui',
        ...this.extraArgs,
      ],
      { stdio: ['ignore', log, log], env: serverEnv() },
    );
    this.child = child;
    const deadline = Date.now() + 20_000;
    for (;;) {
      if (child.exitCode !== null) {
        throw new Error(`server exited with code ${child.exitCode}:\n${this.log()}`);
      }
      try {
        const res = await fetch(`${this.url}/readyz`);
        if (res.ok) {
          return;
        }
      } catch {
        // not listening yet
      }
      if (Date.now() > deadline) {
        throw new Error(`server did not become ready:\n${this.log()}`);
      }
      await delay(50);
    }
  }
}

/** The test process environment without `CHIBITEMPO_*` settings that could change the server's behaviour. */
function serverEnv(): NodeJS.ProcessEnv {
  return Object.fromEntries(Object.entries(process.env).filter(([key]) => !key.startsWith('CHIBITEMPO_')));
}

/** A worker running in a child process (test/e2e/fixtures/worker.mjs, built SDK). */
export class WorkerProcess {
  private readonly child: ChildProcess;
  private readonly exited: Promise<number | null>;
  private output = '';

  constructor(serverUrl: string, env: Record<string, string>) {
    const script = join(PACKAGE_DIR, 'test/e2e/fixtures/worker.mjs');
    this.child = spawn(process.execPath, [script], {
      env: { ...process.env, CHIBITEMPO_URL: serverUrl, CHIBITEMPO_LOG_LEVEL: 'warn', ...env },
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

  /** Everything the process printed. */
  get log(): string {
    return this.output;
  }

  /** Sends `signal` and waits for the process to exit; returns the exit code. */
  async kill(signal: NodeJS.Signals): Promise<number | null> {
    if (this.child.exitCode === null && this.child.signalCode === null) {
      this.child.kill(signal);
    }
    return this.exited;
  }
}

/** Reads the side-channel file written by workflows (one entry per line). */
export function readLines(path: string): string[] {
  try {
    return readFileSync(path, 'utf8').split('\n').filter(Boolean);
  } catch {
    return [];
  }
}

/** Creates a temporary directory for a test's side-channel files. */
export function tempDir(): string {
  return mkdtempSync(join(tmpdir(), 'chibitempo-e2e-side-'));
}
