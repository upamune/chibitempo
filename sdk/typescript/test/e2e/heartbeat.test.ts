import { describe, expect } from 'vitest';
import { createConsoleLogger, defineWorkflow } from '../../src/index.js';
import { blockedNeighbour, busy } from './blocking.js';
import { delay, serverAvailable } from './harness.js';
import { isolated } from './suite.js';

const it = isolated({ shutdownGraceMs: 5_000, logger: createConsoleLogger({ level: 'error' }) });

// One after another: the steps block the event loop of this process.
describe.skipIf(!serverAvailable)('heartbeats (real server)', () => {
  it('keeps the lease of a step that runs longer than the lease with heartbeats', async ({ client, startWorker }) => {
    let starts = 0;
    const wf = defineWorkflow({
      name: 'e2e-long-step',
      async run(ctx) {
        return ctx.step('slow', async () => {
          starts += 1;
          await delay(3_500);
          return 'finished';
        });
      },
    });
    startWorker([wf], { leaseMs: 2_000 });
    const handle = await client.start(wf);
    await expect(handle.result({ timeout: '30s' })).resolves.toBe('finished');
    // Leased once (2 s lease, 3.5 s step): no expiry, no second execution.
    expect(starts).toBe(1);
    const run = await handle.describe();
    expect(run.attempt).toBe(1);
    const events = await client.runs.events(handle.id);
    expect(events.items.map((e) => e.type)).not.toContain('run.lease_expired');
  });

  it('keeps the leases of all runs while a step blocks the event loop past the lease', async ({
    client,
    startWorker,
  }) => {
    const result = await blockedNeighbour({ client, startWorker }, 'thread', {});
    expect(result.leaseExpiries).toBe(0);
    expect(result.ioStarts).toEqual([1]);
    expect(result.ioRun.attempt).toBe(1);
    expect(result.cpuRun.attempt).toBe(1);
  });

  it('stops extending the leases of a worker whose event loop is blocked for longer than maxEventLoopBlockMs', async ({
    client,
    startWorker,
  }) => {
    const executions: number[] = [];
    const stuck = defineWorkflow({
      name: 'stuck',
      run: (ctx) =>
        ctx.step('compute', () => {
          executions.push(ctx.attempt);
          // Blocks for longer than maxEventLoopBlockMs + the lease only the first time.
          busy(ctx.attempt === 1 ? 5_000 : 0);
          return 'computed';
        }),
    });
    startWorker([stuck], { leaseMs: 1_000, maxEventLoopBlockMs: 1_500 });
    const handle = await client.start(stuck);
    await expect(handle.result({ timeout: '40s' })).resolves.toBe('computed');
    const events = await client.runs.events(handle.id);
    // The lease expired once the thread gave up on the blocked event loop: the run went back to the server.
    expect(events.items.filter((e) => e.type === 'run.lease_expired').length).toBeGreaterThan(0);
    expect(executions[0]).toBe(1);
    expect(executions.length).toBeGreaterThan(1);
  });
});
