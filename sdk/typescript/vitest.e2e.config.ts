import { defineConfig } from 'vitest/config';

/** Files whose tests keep a core busy, by blocking an event loop or by load. */
const BUSY = ['test/e2e/heartbeat*.test.ts', 'test/e2e/waits.test.ts'];

/**
 * End-to-end tests against the real server binary (see test/e2e/harness.ts).
 *
 * The tests mostly wait, for leases, timers and back-offs, so the files run
 * side by side, and so do the tests of most files (test/e2e/suite.ts). Those
 * that need the CPU run after the others: leases of a second must not expire
 * because a worker got no CPU time.
 */
export default defineConfig({
  test: {
    globalSetup: ['test/e2e/global-setup.ts'],
    projects: [
      {
        extends: true,
        test: {
          name: 'waiting',
          include: ['test/e2e/**/*.test.ts'],
          exclude: BUSY,
          sequence: { groupOrder: 0 },
          maxWorkers: 4,
          maxConcurrency: 6,
        },
      },
      {
        extends: true,
        test: {
          name: 'busy',
          include: BUSY,
          sequence: { groupOrder: 1 },
          maxWorkers: 4,
        },
      },
    ],
    // Records failed tests, so that the harness keeps their servers' logs.
    setupFiles: ['test/e2e/setup.ts'],
    environment: 'node',
    testTimeout: 60_000,
    hookTimeout: 60_000,
  },
});
