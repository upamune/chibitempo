import { describe, expect } from 'vitest';
import { createConsoleLogger } from '../../src/index.js';
import { blockedNeighbour } from './blocking.js';
import { serverAvailable } from './harness.js';
import { isolated } from './suite.js';

const it = isolated({ shutdownGraceMs: 5_000, logger: createConsoleLogger({ level: 'error' }) });

// In a file of its own, and so a process of its own: its step blocks the event loop.
describe.skipIf(!serverAvailable)('heartbeats from the event loop (real server)', () => {
  it('loses them with heartbeatThread: false (the heartbeats wait for the event loop)', async ({
    client,
    startWorker,
  }) => {
    const result = await blockedNeighbour({ client, startWorker }, 'loop', { heartbeatThread: false });
    expect(result.leaseExpiries).toBeGreaterThan(0);
    expect(result.ioRun.attempt).toBeGreaterThan(1);
  });
});
