import { defineConfig } from 'vitest/config';

/**
 * End-to-end tests against the real server binary (see test/e2e/harness.ts).
 * Files run one after another; each file starts its own server.
 */
export default defineConfig({
  test: {
    include: ['test/e2e/**/*.test.ts'],
    globalSetup: ['test/e2e/global-setup.ts'],
    // Records failed tests, so that the harness keeps their servers' logs.
    setupFiles: ['test/e2e/setup.ts'],
    environment: 'node',
    testTimeout: 60_000,
    hookTimeout: 60_000,
    fileParallelism: false,
  },
});
