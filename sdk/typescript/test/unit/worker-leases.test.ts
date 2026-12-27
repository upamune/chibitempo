import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { type AnyWorkflow, Client, defineWorkflow, Worker } from '../../src/index.js';
import { busy, captureLogger, createHarness, delay, type Harness } from '../support/harness.js';

let h: Harness;

beforeEach(() => {
  h = createHarness();
});

afterEach(async () => {
  await h.cleanup();
});

describe('leases', () => {
  /** A client whose first poll response with tasks arrives `ms` late (as if the process had been frozen). */
  function lateFirstTasks(ms: number): Client {
    let delayed = false;
    return new Client({
      baseUrl: 'http://chibitempo.test',
      fetch: async (input, init) => {
        const request = input instanceof Request ? input : new Request(input, init);
        const response = await h.server.fetch(request);
        if (!delayed && new URL(request.url).pathname === '/v1/worker/poll') {
          const body = (await response.clone().json()) as { tasks: unknown[] };
          if (body.tasks.length > 0) {
            delayed = true;
            await delay(ms);
          }
        }
        return response;
      },
    });
  }

  /** Starts a worker (fast test settings) on `client`; returns it. */
  function startOn(client: Client, workflows: AnyWorkflow[]): Worker {
    const worker = new Worker({
      client,
      workflows,
      logger: captureLogger(h.logs),
      handleSignals: false,
      pollWaitMs: 200,
      leaseMs: 1_000,
    });
    void worker.run();
    return worker;
  }

  it('drops a task whose lease expired before its poll response was processed', async () => {
    const client = lateFirstTasks(1_300);
    const attempts: number[] = [];
    const wf = defineWorkflow({ name: 'late', run: (ctx) => ctx.step('s', () => attempts.push(ctx.attempt)) });
    const worker = startOn(client, [wf]);
    try {
      const handle = await client.start(wf);
      await expect(handle.result()).resolves.toBe(1);
      // Not started with the expired lease: only the next lease executed the step.
      expect(attempts).toEqual([2]);
      expect(h.logs).toContainEqual({
        level: 'warn',
        message:
          'dropping a task whose lease expired before it could be started (was the process frozen, or its event loop blocked?)',
        fields: {
          run_id: handle.id,
          workflow: 'late',
          lease_expired_ms_ago: expect.any(Number),
          run_status: 'pending',
        },
      });
    } finally {
      await worker.shutdown();
    }
  });

  it('starts a late task once a heartbeat confirms that the server still leases it to the worker', async () => {
    // The server has not reclaimed the lease yet (its timer has not run).
    h.server.reapLeases = false;
    const client = lateFirstTasks(1_300);
    const attempts: number[] = [];
    const wf = defineWorkflow({ name: 'late', run: (ctx) => ctx.step('s', () => attempts.push(ctx.attempt)) });
    const worker = startOn(client, [wf]);
    try {
      const handle = await client.start(wf);
      await expect(handle.result()).resolves.toBe(1);
      expect(attempts).toEqual([1]);
      expect(h.logs.some((l) => l.message.startsWith('dropping a task'))).toBe(false);
    } finally {
      await worker.shutdown();
    }
  });

  it('confirms the lease before starting a step once it may have expired', async () => {
    h.server.reapLeases = false;
    const ran: string[] = [];
    const wf = defineWorkflow({
      name: 'slow-code',
      async run(ctx) {
        await ctx.step('a', () => ran.push('a'));
        // Workflow code blocks the event loop past the lease (1 s): no heartbeat meanwhile.
        busy(1_300);
        await ctx.step('b', () => ran.push('b'));
        return 'done';
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await expect(handle.result()).resolves.toBe('done');
    expect(ran).toEqual(['a', 'b']);
    expect(h.server.run(handle.id).attempt).toBe(1);
    expect(h.logs).toContainEqual(expect.objectContaining({ message: 'lease confirmed before starting a step' }));
  });

  it('does not start a step once the lease turns out to be lost', async () => {
    const ran: Array<[string, number]> = [];
    const wf = defineWorkflow({
      name: 'too-slow',
      async run(ctx) {
        await ctx.step('a', () => ran.push(['a', ctx.attempt]));
        if (ctx.attempt === 1) {
          // Past the lease: the server has handed the run out again by now.
          busy(1_300);
        }
        await ctx.step('b', () => ran.push(['b', ctx.attempt]));
        return 'done';
      },
    });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await expect(handle.result()).resolves.toBe('done');
    // `b` never ran with the lost lease.
    expect(ran).toEqual([
      ['a', 1],
      ['b', 2],
    ]);
    expect(h.logs.some((l) => /^lease lost/.test(l.message))).toBe(true);
  });
});
