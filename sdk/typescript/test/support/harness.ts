import { Client } from '../../src/client.js';
import type { LogFields, Logger, LogLevel } from '../../src/logger.js';
import { Worker, type WorkerOptions } from '../../src/worker.js';
import type { AnyWorkflow } from '../../src/workflow.js';
import { FakeServer } from './fake-server.js';

/** A captured log entry. */
export interface LogEntry {
  readonly level: LogLevel;
  readonly message: string;
  readonly fields: LogFields | undefined;
}

/** A logger that records entries in memory. */
export function captureLogger(entries: LogEntry[]): Logger {
  const record =
    (level: LogLevel) =>
    (message: string, fields?: LogFields): void => {
      entries.push({ level, message, fields });
    };
  return { debug: record('debug'), info: record('info'), warn: record('warn'), error: record('error') };
}

/** Test environment: fake server, client and helpers to run workers against it. */
export interface Harness {
  readonly server: FakeServer;
  readonly client: Client;
  readonly logs: LogEntry[];
  /** Starts a worker (not awaited) with fast test defaults. */
  startWorker(workflows: AnyWorkflow[], options?: Partial<WorkerOptions>): Worker;
  /** Shuts down all workers and closes the fake. */
  cleanup(): Promise<void>;
}

export function createHarness(): Harness {
  const server = new FakeServer();
  const client = new Client({ baseUrl: 'http://chibitempo.test', fetch: server.fetch });
  const logs: LogEntry[] = [];
  const workers: Worker[] = [];
  return {
    server,
    client,
    logs,
    startWorker(workflows, options = {}) {
      const worker = new Worker({
        client,
        workflows,
        logger: captureLogger(logs),
        handleSignals: false,
        pollWaitMs: 200,
        leaseMs: 1_000,
        shutdownGraceMs: 1_000,
        ...options,
      });
      workers.push(worker);
      void worker.run();
      return worker;
    },
    async cleanup() {
      await Promise.all(workers.map((w) => w.shutdown()));
      server.close();
    },
  };
}

/** Resolves after `ms` milliseconds. */
export function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/** Blocks the event loop for `ms`, like a synchronous computation in a step. */
export function busy(ms: number): void {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    // spin
  }
}

/** Polls `predicate` until it returns true. */
export async function until(predicate: () => boolean, timeoutMs = 5_000, what = 'condition'): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!predicate()) {
    if (Date.now() > deadline) {
      throw new Error(`timed out waiting for ${what}`);
    }
    await delay(10);
  }
}
