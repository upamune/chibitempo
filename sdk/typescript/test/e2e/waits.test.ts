import { afterAll, afterEach, beforeAll, describe, expect, it } from 'vitest';
import type { Task } from '../../src/gen/types.gen.js';
import {
  type AnyWorkflow,
  type Client,
  type ClientOptions,
  createConsoleLogger,
  defineWorkflow,
  Worker,
  type WorkerOptions,
} from '../../src/index.js';
import { serverAvailable, TestServer, waitFor } from './harness.js';

describe.skipIf(!serverAvailable)('waiting for many runs (real server)', () => {
  const MAX_CONNECTIONS = 32;
  let server: TestServer;
  let client: Client;
  const workers: Worker[] = [];

  function startWorker(workflows: AnyWorkflow[], options: Partial<WorkerOptions> = {}): Worker {
    const worker = new Worker({
      client,
      workflows,
      handleSignals: false,
      pollWaitMs: 1_000,
      logger: createConsoleLogger({ level: 'warn' }),
      ...options,
    });
    workers.push(worker);
    void worker.run();
    return worker;
  }

  beforeAll(async () => {
    server = await TestServer.start(['--max-connections', String(MAX_CONNECTIONS)]);
    client = server.client();
  });

  afterEach(async () => {
    await Promise.all(workers.splice(0).map((w) => w.shutdown()));
  });

  afterAll(async () => {
    await server?.dispose();
  });

  it('awaits 1500 runs concurrently over a few connections without starving the worker', async () => {
    const RUNS = 1_500;
    const wf = defineWorkflow({
      name: 'e2e-many-waits',
      async run(ctx, input: { i: number }) {
        const a = await ctx.step('a', () => input.i);
        const b = await ctx.step('b', () => a + 1);
        return ctx.step('c', () => b * 2);
      },
    });
    startWorker([wf], { concurrency: 16 });
    const started = Date.now();
    const handles = [];
    // A few at once: the server closes no idle connection to let another one
    // in, so with more than it has slots for, the rest would wait for that.
    for (let i = 0; i < RUNS; i += 10) {
      const batch = Array.from({ length: Math.min(10, RUNS - i) }, (_, j) => client.start(wf, { i: i + j }));
      handles.push(...(await Promise.all(batch)));
    }
    // Every result is awaited at once while the worker executes the runs.
    const results = await Promise.all(handles.map((h) => h.result({ timeout: '50s' })));
    const elapsed = Date.now() - started;
    expect(results).toEqual(handles.map((_, i) => (i + 1) * 2));
    // One long-poll per run would exhaust the 32 connections and starve the
    // worker's step calls until the long-polls time out (minutes).
    expect(elapsed).toBeLessThan(30_000);
    expect(client.runWaiter.stats()).toMatchObject({ runs: 0, requests: 0 });
  });
});

describe.skipIf(!serverAvailable)('worker deregistration (real server)', () => {
  let server: TestServer;

  beforeAll(async () => {
    server = await TestServer.start();
  });

  afterAll(async () => {
    await server?.dispose();
  });

  it('hands runs leased to an aborted poll to another worker at once', async () => {
    const client = server.client();
    const wf = defineWorkflow({ name: 'e2e-deregister', run: () => 'resumed' });
    let hook: (() => Promise<void>) | undefined;
    let lastPoll: Promise<{ tasks: Task[] }> | undefined;
    // A poll aborted by the worker keeps going on the wire, like a response
    // the server already sent when the worker gave up on it: the server
    // leases runs to it that the worker never sees.
    const leakyFetch: typeof fetch = async (input, init) => {
      const request = input instanceof Request ? input : new Request(input, init);
      const path = new URL(request.url).pathname;
      if (path === '/v1/worker/poll') {
        const detached = fetch(request.url, {
          method: 'POST',
          headers: request.headers,
          body: await request.text(),
        });
        lastPoll = detached.then((r) => r.clone().json() as Promise<{ tasks: Task[] }>);
        return new Promise<Response>((resolve, reject) => {
          request.signal.addEventListener('abort', () => reject(request.signal.reason), { once: true });
          detached.then(resolve, reject);
        });
      }
      if (path === '/v1/worker/deregister') {
        await hook?.();
      }
      return fetch(request);
    };
    const options: ClientOptions = { fetch: leakyFetch };
    const leaving = new Worker({
      client: server.client(options),
      workflows: [wf],
      handleSignals: false,
      leaseMs: 60_000,
      pollWaitMs: 20_000,
      logger: createConsoleLogger({ level: 'warn' }),
    });
    const running = leaving.run();
    await waitFor(
      async () => (await client.workers()).some((w) => w.worker_id === leaving.workerId),
      10_000,
      'the worker to poll',
    );

    // Deterministic order: the worker aborts its poll (shutdown), then a run
    // arrives and the server leases it to that poll, then the worker
    // deregisters.
    let runId: string | undefined;
    let leased: Task[] = [];
    hook = async () => {
      hook = undefined;
      runId = (await client.start(wf)).id;
      leased = (await lastPoll)?.tasks ?? [];
    };
    await leaving.shutdown();
    await running;
    expect(leased.map((t) => t.run.id)).toEqual([runId]);
    const run = await client.runs.get(runId as string);
    expect(run).toMatchObject({ status: 'pending', worker_id: leaving.workerId, lease_expires_at: null });
    const events = await client.runs.events(runId as string);
    expect(events.items.at(-1)).toMatchObject({ type: 'run.released', data: { reason: 'worker deregistered' } });
    expect((await client.workers()).some((w) => w.worker_id === leaving.workerId)).toBe(false);

    // Another worker finishes it right away instead of after the 60 s lease.
    const next = new Worker({
      client,
      workflows: [wf],
      handleSignals: false,
      pollWaitMs: 1_000,
      logger: createConsoleLogger({ level: 'warn' }),
    });
    void next.run();
    try {
      const started = Date.now();
      await expect(client.getHandle(runId as string).result({ timeout: '20s' })).resolves.toBe('resumed');
      expect(Date.now() - started).toBeLessThan(10_000);
    } finally {
      await next.shutdown();
    }
  });
});
