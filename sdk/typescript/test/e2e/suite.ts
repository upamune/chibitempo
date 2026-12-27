import { rmSync } from 'node:fs';
import { it } from 'vitest';
import { type AnyWorkflow, type Client, createConsoleLogger, Worker, type WorkerOptions } from '../../src/index.js';
import { recordFailure, TestServer, tempDir } from './harness.js';

/** Starts a worker in this process, which is shut down after the test. */
export type StartWorker = (workflows: AnyWorkflow[], options?: Partial<WorkerOptions>) => Worker;

/**
 * `it` for tests that share nothing, so that a file can run them concurrently
 * (`{ concurrent: true }`): most of their time they wait for leases, timers
 * and back-offs. Each test that asks for one gets a server of its own, which
 * starts in a few hundredths of a second, and a directory of its own.
 *
 * Tests that block the event loop, or that measure how it is blocked, must not
 * run concurrently: they would disturb the others of their file.
 *
 * @param defaults Options of the workers that `startWorker` starts.
 */
export function isolated(defaults: Partial<WorkerOptions> = {}) {
  return it
    .extend('server', async ({ task }, { onCleanup }) => {
      const server = await TestServer.start();
      onCleanup(async () => {
        // The hook of test/e2e/setup.ts runs only after this.
        if (task.result?.state === 'fail') {
          recordFailure(task.fullName);
        }
        await server.dispose();
      });
      return server;
    })
    .extend('client', ({ server }): Client => server.client())
    .extend('side', ({ task: _ }, { onCleanup }) => {
      const side = tempDir();
      onCleanup(() => rmSync(side, { recursive: true, force: true }));
      return side;
    })
    .extend('startWorker', ({ client }, { onCleanup }): StartWorker => {
      const workers: Worker[] = [];
      onCleanup(async () => {
        await Promise.all(workers.map((w) => w.shutdown()));
      });
      return (workflows, options = {}) => {
        const worker = new Worker({
          client,
          workflows,
          handleSignals: false,
          pollWaitMs: 1_000,
          logger: createConsoleLogger({ level: 'warn' }),
          ...defaults,
          ...options,
        });
        workers.push(worker);
        void worker.run();
        return worker;
      };
    });
}
