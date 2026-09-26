import { beforeEach } from 'vitest';
import { recordFailure } from './harness.js';

/**
 * Setup file of the end-to-end tests (vitest.e2e.config.ts): a failed test is
 * recorded, so that the servers of its file keep their logs for diagnosis
 * (see TestServer.dispose in harness.ts).
 */
beforeEach(({ onTestFailed, task }) => {
  onTestFailed(() => recordFailure(task.fullName));
});
