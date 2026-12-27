import { join } from 'node:path';
import { describe, expect } from 'vitest';
import { createConsoleLogger, defineWorkflow } from '../../src/index.js';
import { delay, readLines, serverAvailable, WorkerProcess, waitFor } from './harness.js';
import { isolated } from './suite.js';

const it = isolated({ shutdownGraceMs: 5_000, logger: createConsoleLogger({ level: 'error' }) });

describe.skipIf(!serverAvailable)('heartbeats of worker processes (real server)', { concurrent: true }, () => {
  it('applies the definition timeout to runs started without one, where the server supports it', async ({
    server,
    client,
    startWorker,
  }) => {
    // Servers that predate `default_timeout_ms` in polls reject it; the worker then leaves it out.
    const probe = await fetch(`${server.url}/v1/worker/poll`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        worker_id: 'probe',
        queue: 'probe-only',
        workflows: [{ name: 'probe', default_timeout_ms: 1_000 }],
        wait_ms: 0,
      }),
    });
    const supported = probe.ok;
    const timed = defineWorkflow({
      name: 'e2e-timed',
      timeout: '2s',
      async run(ctx) {
        await ctx.step('first', () => 1);
        if (supported) {
          // Hangs outside ctx: only the deadline ends the run.
          await new Promise(() => {});
        }
        return 'ok';
      },
    });
    startWorker([timed], { leaseMs: 1_000 });
    // Started by name, without a timeout (like the CLI or the dashboard do).
    const handle = await client.start<string>('e2e-timed');
    if (supported) {
      await expect(handle.result({ timeout: '30s' })).rejects.toMatchObject({ info: { name: 'RunTimedOut' } });
    } else {
      await expect(handle.result({ timeout: '30s' })).resolves.toBe('ok');
    }
  });

  it('says on stderr at once, while its event loop is still blocked, that the heartbeat thread gives up (worker process)', async ({
    server,
    client,
    side,
  }) => {
    const channel = join(side, 'busy.log');
    const worker = new WorkerProcess(server.url, { SIDE_CHANNEL: channel, MAX_BLOCK_MS: '1500' });
    try {
      const handle = await client.start<number>('e2e-busy', { ms: 6_000 });
      await waitFor(() => readLines(channel).includes('busy-start'), 20_000, 'the busy step');
      await waitFor(() => worker.log.includes('no longer extending leases'), 5_500, 'the error on stderr');
      // Still blocked: before, it appeared only once the event loop ran again.
      expect(readLines(channel)).not.toContain('busy-done');
      await expect(handle.result({ timeout: '60s' })).resolves.toBe(6_000);
      await waitFor(() => worker.log.includes('the event loop responds again'), 5_000, 'the warning');
      // Once each: the default console logger does not log them a second time.
      expect(worker.log.split('no longer extending leases').length).toBe(2);
      expect(worker.log.split('the event loop responds again').length).toBe(2);
    } finally {
      await worker.kill('SIGTERM');
    }
  });

  it('warns that the whole process stood still after a SIGSTOP, not that the leases were kept alive', async ({
    server,
    client,
    side,
  }) => {
    const channel = join(side, 'stop.log');
    const worker = new WorkerProcess(server.url, { SIDE_CHANNEL: channel });
    try {
      // Once the worker has polled, and its heartbeat thread has started
      // (a stop while it is still starting goes unnoticed by it).
      await waitFor(async () => (await client.workers()).length > 0, 20_000, 'the worker to poll');
      await delay(1_000);
      const handle = await client.start<number>('e2e-wait', { ms: 3_000 });
      await waitFor(() => readLines(channel).includes('wait-start'), 20_000, 'the step');
      worker.signal('SIGSTOP');
      await delay(3_500);
      worker.signal('SIGCONT');
      await waitFor(() => worker.log.includes('and so did the heartbeat thread'), 10_000, 'the warning');
      expect(worker.log).toMatch(
        /the event loop stood still for \d+ ms, and so did the heartbeat thread: the whole process was stopped/,
      );
      expect(worker.log).not.toMatch(/kept alive from the heartbeat thread/);
      // The lease expired meanwhile: the step ran again.
      await expect(handle.result({ timeout: '60s' })).resolves.toBe(3_000);
      expect(readLines(channel).filter((l) => l === 'wait-start').length).toBeGreaterThan(1);
    } finally {
      await worker.kill('SIGTERM');
    }
  });

  it('exits a worker process stopped by SIGTERM whose step ignores its signal, instead of letting the step run on', async ({
    server,
    client,
    side,
  }) => {
    const channel = join(side, 'stubborn.log');
    const worker = new WorkerProcess(server.url, {
      SIDE_CHANNEL: channel,
      SHUTDOWN_GRACE_MS: '500',
      STEP_STOP_TIMEOUT_MS: '500',
    });
    const handle = await client.start<number>('e2e-stubborn', { ms: 30_000 });
    try {
      await waitFor(() => readLines(channel).includes('stubborn-start'), 20_000, 'the step');
      const stopping = Date.now();
      // Before, the process stayed alive, the step running, until it returned.
      expect(await worker.kill('SIGTERM')).toBe(1);
      expect(Date.now() - stopping).toBeLessThan(10_000);
      expect(worker.log).toMatch(
        /1 step function\(s\) ignored their abort signal for longer than stepStopTimeoutMs and still run in this process, .* exiting the process in 1000 ms \(it received SIGTERM\)/,
      );
      expect(readLines(channel)).not.toContain('stubborn-done');
      // Handed back to the server before the exit.
      expect((await handle.describe()).status).toBe('pending');
    } finally {
      await handle.cancel().catch(() => {});
    }
  });

  it('shuts a worker process (built SDK) down gracefully on SIGHUP, stopping its heartbeat thread', async ({
    server,
    client,
    side,
  }) => {
    const channel = join(side, 'sighup.log');
    const handle = await client.start<number>('e2e-crashy', { base: 1 });
    const worker = new WorkerProcess(server.url, { SIDE_CHANNEL: channel, HANG_STEP: '0' });
    await expect(handle.result({ timeout: '30s' })).resolves.toBe(4);
    // Exits by itself (code 0): nothing, such as the heartbeat thread, keeps the process alive.
    expect(await worker.kill('SIGHUP')).toBe(0);
    expect(readLines(channel)).toEqual(['one', 'two-start', 'two-done', 'three']);
  });
});
