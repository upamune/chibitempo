import { defineConfig } from 'vitest/config';

/** Unit tests: no server required (they run against an in-memory fake). */
export default defineConfig({
  test: {
    include: ['test/unit/**/*.test.ts'],
    environment: 'node',
    testTimeout: 10_000,
    // More than there are cores: the slow files mostly wait for timers.
    maxWorkers: 8,
    typecheck: {
      enabled: true,
      include: ['test/unit/**/*.test-d.ts'],
      tsconfig: './tsconfig.json',
    },
  },
});
