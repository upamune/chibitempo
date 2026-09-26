import { afterAll, afterEach, beforeAll, describe, expect, it } from 'vitest';
import {
  type AnyWorkflow,
  ApiError,
  type Client,
  defineWorkflow,
  RunFailedError,
  StepFailedError,
  Worker,
} from '../../src/index.js';
import { recordingLogger, serverAvailable, TestServer } from './harness.js';

/** Starts a worker for `workflows` against `client`; stopped by `stopAll`. */
function workerPool(): { start(client: Client, workflows: AnyWorkflow[]): Worker; stopAll(): Promise<void> } {
  const workers: Worker[] = [];
  return {
    start(client, workflows) {
      const worker = new Worker({
        client,
        workflows,
        handleSignals: false,
        pollWaitMs: 1_000,
        // Errors on the console; every line in the logs kept if a test fails.
        logger: recordingLogger(),
      });
      workers.push(worker);
      void worker.run();
      return worker;
    },
    async stopAll() {
      await Promise.all(workers.splice(0).map((w) => w.shutdown()));
    },
  };
}

describe.skipIf(!serverAvailable)('server with an auth token (real server)', () => {
  const TOKEN = 'e2e-secret-token';
  let server: TestServer;
  const pool = workerPool();

  beforeAll(async () => {
    server = await TestServer.start(['--auth-token', TOKEN]);
  });

  afterEach(() => pool.stopAll());

  afterAll(async () => {
    await server?.dispose();
  });

  it('rejects clients without the token with ApiError 401', async () => {
    const anonymous = server.client();
    const err = await anonymous.runs.list().catch((e: unknown) => e);
    expect(err).toBeInstanceOf(ApiError);
    expect(err).toMatchObject({ status: 401, code: 'unauthorized' });

    const wrong = server.client({ token: 'not-the-token' });
    await expect(wrong.stats()).rejects.toMatchObject({ status: 401, code: 'unauthorized' });
  });

  it('runs workflows end to end when client and worker send the token', async () => {
    const client = server.client({ token: TOKEN });
    const wf = defineWorkflow({
      name: 'e2e-auth',
      async run(ctx, input: { n: number }) {
        await ctx.sleep('nap', '100ms');
        return ctx.step('double', () => input.n * 2);
      },
    });
    pool.start(client, [wf]);
    const handle = await client.start(wf, { n: 21 });
    await expect(handle.result({ timeout: '30s' })).resolves.toBe(42);
  });
});

describe.skipIf(!serverAvailable)('server with a small body limit (real server)', () => {
  const LIMIT = 16 * 1024;
  let server: TestServer;
  let client: Client;
  const pool = workerPool();

  beforeAll(async () => {
    server = await TestServer.start(['--max-body-bytes', String(LIMIT)]);
    client = server.client();
  });

  afterEach(() => pool.stopAll());

  afterAll(async () => {
    await server?.dispose();
  });

  it('rejects an oversized start request with a typed 413', async () => {
    const err = await client.start('e2e-big-input', { blob: 'x'.repeat(LIMIT) }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(ApiError);
    expect(err).toMatchObject({ status: 413, code: 'payload_too_large' });
  });

  it('fails a step permanently when its output exceeds the limit, without retrying', async () => {
    let attempts = 0;
    const wf = defineWorkflow({
      name: 'e2e-big-output',
      retry: { maxAttempts: 5, initialInterval: '100ms' },
      async run(ctx) {
        try {
          await ctx.step('huge', () => {
            attempts++;
            return 'x'.repeat(LIMIT);
          });
        } catch (err) {
          if (err instanceof StepFailedError) {
            // The workflow can catch the failure and carry on.
            return { caught: err.info.name };
          }
          throw err;
        }
        return { caught: null };
      },
    });
    pool.start(client, [wf]);
    const handle = await client.start(wf);
    await expect(handle.result({ timeout: '30s' })).resolves.toEqual({ caught: 'StepOutputTooLargeError' });
    expect(attempts).toBe(1);
    const [step] = await client.runs.steps(handle.id);
    expect(step).toMatchObject({ key: 'huge', status: 'failed', attempts: 1 });
    expect(step?.error).toMatchObject({ name: 'StepOutputTooLargeError', data: { step_key: 'huge' } });
    expect(step?.error?.message).toContain('request body too large');
  });

  it('survives bodies far over the limit, which the server rejects before reading them', async () => {
    // The server answers 413 and closes the connection while the client is
    // still writing the body: the late write error must neither crash the
    // process nor break the next request of the same client.
    const huge = 'x'.repeat(16 * 1024 * 1024);
    await expect(client.start('e2e-huge-input', { blob: huge })).rejects.toMatchObject({ status: 413 });
    await expect(client.stats()).resolves.toBeDefined();
    const wf = defineWorkflow({
      name: 'e2e-huge-output',
      retry: { maxAttempts: 1 },
      async run(ctx) {
        try {
          await ctx.step('huge', () => huge);
        } catch (err) {
          return { caught: err instanceof StepFailedError ? err.info.name : String(err) };
        }
        return { caught: null };
      },
    });
    pool.start(client, [wf]);
    const handle = await client.start(wf);
    await expect(handle.result({ timeout: '30s' })).resolves.toEqual({ caught: 'StepOutputTooLargeError' });
  });

  it('still retries a step whose error details are too large', async () => {
    let attempts = 0;
    const wf = defineWorkflow({
      name: 'e2e-big-step-error',
      retry: { maxAttempts: 3, initialInterval: '100ms' },
      run: (ctx) =>
        ctx.step('call', ({ attempt }) => {
          attempts++;
          if (attempt === 1) {
            throw Object.assign(new Error(`upstream 503 ${'z'.repeat(LIMIT)}`), { data: { body: 'b'.repeat(LIMIT) } });
          }
          return 'ok';
        }),
    });
    pool.start(client, [wf]);
    const handle = await client.start(wf);
    await expect(handle.result({ timeout: '30s' })).resolves.toBe('ok');
    expect(attempts).toBe(2);
    const [step] = await client.runs.steps(handle.id);
    expect(step).toMatchObject({ key: 'call', status: 'completed', attempts: 2 });
  });

  it('fails the run with a truncated error when the full error is too large', async () => {
    const wf = defineWorkflow({
      name: 'e2e-big-error',
      run() {
        throw new Error(`boom ${'y'.repeat(LIMIT)}`);
      },
    });
    pool.start(client, [wf]);
    const handle = await client.start(wf);
    const err = await handle.result({ timeout: '30s' }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(RunFailedError);
    const info = (err as RunFailedError).info;
    expect(info.name).toBe('Error');
    expect(info.message.startsWith('boom yyy')).toBe(true);
    expect(info.message.length).toBeLessThan(LIMIT);
  });
});

describe.skipIf(!serverAvailable)('server with a small step history limit (real server)', () => {
  const LIMIT = 64 * 1024;
  let server: TestServer;
  let client: Client;
  const pool = workerPool();

  beforeAll(async () => {
    server = await TestServer.start(['--max-history-bytes', String(LIMIT)]);
    client = server.client();
  });

  afterEach(() => pool.stopAll());

  afterAll(async () => {
    await server?.dispose();
  });

  it('fails the step that would exceed the history limit at once, and the workflow can carry on', async () => {
    const calls = new Map<string, number>();
    const wf = defineWorkflow({
      name: 'e2e-history-limit',
      retry: { maxAttempts: 5, initialInterval: '100ms' },
      async run(ctx) {
        const stored: number[] = [];
        for (let i = 0; i < 5; i++) {
          try {
            const chunk = await ctx.step('chunk', ({ stepKey }) => {
              calls.set(stepKey, (calls.get(stepKey) ?? 0) + 1);
              return 'x'.repeat(20 * 1024);
            });
            stored.push(chunk.length);
          } catch (err) {
            if (err instanceof StepFailedError) {
              return { stored, failed: { key: err.stepKey, attempts: err.attempts, name: err.info.name } };
            }
            throw err;
          }
        }
        return { stored, failed: null };
      },
    });
    pool.start(client, [wf]);
    const handle = await client.start(wf);
    await expect(handle.result({ timeout: '30s' })).resolves.toEqual({
      stored: [20 * 1024, 20 * 1024, 20 * 1024],
      failed: { key: 'chunk#4', attempts: 1, name: 'StepOutputTooLargeError' },
    });
    // The rejected step ran once: retrying cannot make its output fit.
    expect(calls.get('chunk#4')).toBe(1);
    const steps = await client.runs.steps(handle.id);
    expect(steps.map((s) => [s.key, s.status, s.seq])).toEqual([
      ['chunk', 'completed', 1],
      ['chunk#2', 'completed', 2],
      ['chunk#3', 'completed', 3],
      ['chunk#4', 'failed', 4],
    ]);
    expect(steps[3]?.error?.message).toContain('--max-history-bytes');
  });
});
