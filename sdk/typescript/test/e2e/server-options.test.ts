import { afterAll, afterEach, beforeAll, describe, expect, it } from 'vitest';
import {
  type AnyWorkflow,
  ApiError,
  type Client,
  createConsoleLogger,
  defineWorkflow,
  RunFailedError,
  StepFailedError,
  Worker,
} from '../../src/index.js';
import { serverAvailable, TestServer } from './harness.js';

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
        logger: createConsoleLogger({ level: 'error' }),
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
    await expect(handle.result({ timeout: '30s' })).resolves.toEqual({ caught: 'ApiError' });
    expect(attempts).toBe(1);
    const [step] = await client.runs.steps(handle.id);
    expect(step).toMatchObject({ key: 'huge', status: 'failed', attempts: 1 });
    expect(step?.error?.message).toContain('413');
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
