import { expect } from 'vitest';
import { type Client, defineWorkflow, type WorkerOptions } from '../../src/index.js';
import { waitFor } from './harness.js';
import type { StartWorker } from './suite.js';

/** Blocks the event loop for `ms`, like a synchronous computation in a step. */
export function busy(ms: number): void {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    // spin
  }
}

/** Resolves after `ms`, or rejects when `signal` is aborted. */
function sleep(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(resolve, ms);
    signal.addEventListener('abort', () => {
      clearTimeout(timer);
      reject(signal.reason);
    });
  });
}

/**
 * An unrelated run whose step waits 4 s, and a run whose step blocks the
 * event loop of the same worker for 3.5 s, longer than the lease (2 s).
 * Returns the unrelated run's step executions and history.
 */
export async function blockedNeighbour(
  { client, startWorker }: { client: Client; startWorker: StartWorker },
  name: string,
  options: Partial<WorkerOptions>,
) {
  const ioStarts: number[] = [];
  const io = defineWorkflow({
    name: `${name}-io`,
    run: (ctx) =>
      ctx.step('wait', async ({ signal }) => {
        ioStarts.push(ctx.attempt);
        await sleep(4_000, signal);
        return 'io done';
      }),
  });
  const cpu = defineWorkflow({
    name: `${name}-cpu`,
    run: (ctx) =>
      ctx.step('compute', () => {
        // Only on the first lease: without the heartbeat thread, the run
        // would lose its lease and block the event loop again every time.
        busy(ctx.attempt === 1 ? 3_500 : 0);
        return 'cpu done';
      }),
  });
  startWorker([io, cpu], { leaseMs: 2_000, ...options });
  const ioRun = await client.start(io);
  await waitFor(() => ioStarts.length > 0, 20_000, 'the io step to start');
  const cpuRun = await client.start(cpu);
  await expect(ioRun.result({ timeout: '40s' })).resolves.toBe('io done');
  await expect(cpuRun.result({ timeout: '40s' })).resolves.toBe('cpu done');
  const events = await client.runs.events(ioRun.id);
  return {
    ioStarts,
    ioRun: await ioRun.describe(),
    cpuRun: await cpuRun.describe(),
    leaseExpiries: events.items.filter((e) => e.type === 'run.lease_expired').length,
  };
}
