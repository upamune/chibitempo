import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { ChibitempoApi, createClient, createConfig } from '../../src/api.js';
import {
  ApiError,
  Client,
  ConnectionError,
  defineWorkflow,
  IdempotencyConflictError,
  isApiError,
  RunCancelledError,
  RunFailedError,
  WaitTimeoutError,
} from '../../src/index.js';
import { createHarness, type Harness } from '../support/harness.js';

let h: Harness;

beforeEach(() => {
  h = createHarness();
});

afterEach(async () => {
  await h.cleanup();
});

const report = defineWorkflow({
  name: 'report',
  queue: 'reports',
  timeout: '10m',
  run: (_ctx, input: { day: string }) => ({ day: input.day, rows: 3 }),
});

describe('Client.start', () => {
  it('maps options onto the startRun request', async () => {
    const handle = await h.client.start(
      report,
      { day: 'mon' },
      {
        idempotencyKey: 'report:mon',
        delay: '5s',
        metadata: { requestedBy: 'cron' },
      },
    );
    expect(handle.created).toBe(true);
    expect(h.server.callsOf('startRun')[0]?.body).toEqual({
      workflow: 'report',
      input: { day: 'mon' },
      queue: 'reports',
      idempotency_key: 'report:mon',
      delay_ms: 5_000,
      timeout_ms: 600_000,
      metadata: { requestedBy: 'cron' },
    });
    const run = await handle.describe();
    expect(run).toMatchObject({ id: handle.id, workflow: 'report', queue: 'reports', status: 'pending' });
  });

  it('returns the existing run for a repeated idempotency key', async () => {
    const first = await h.client.start('job', 1, { idempotencyKey: 'k' });
    const second = await h.client.start('job', 2, { idempotencyKey: 'k' });
    expect(second.id).toBe(first.id);
    expect(second.created).toBe(false);
  });

  it('refuses to return a run of another workflow for a reused idempotency key', async () => {
    const first = await h.client.start(report, { day: 'mon' }, { idempotencyKey: 'order-42' });
    const err = await h.client.start('invoice', undefined, { idempotencyKey: 'order-42' }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(IdempotencyConflictError);
    expect(err).toMatchObject({
      idempotencyKey: 'order-42',
      workflow: 'invoice',
      existingRunId: first.id,
      existingWorkflow: 'report',
    });
    expect(h.server.runs.size).toBe(1);
  });

  it('sends startAt as an RFC 3339 timestamp and omits undefined input', async () => {
    await h.client.start('job', undefined, { startAt: new Date('2030-01-01T00:00:00Z') });
    expect(h.server.callsOf('startRun')[0]?.body).toEqual({ workflow: 'job', start_at: '2030-01-01T00:00:00.000Z' });
  });

  it('validates arguments before sending', async () => {
    await expect(h.client.start('job', 1, { startAt: new Date(), delay: 1 })).rejects.toThrow(/mutually exclusive/);
    await expect(h.client.start('', 1)).rejects.toThrow(RangeError);
    await expect(h.client.start('job', { f: () => 1 })).rejects.toThrow(/not JSON-serializable/);
    expect(h.server.callsOf('startRun')).toHaveLength(0);
  });
});

describe('RunHandle.result', () => {
  it('returns the output of a completed run', async () => {
    const run = h.server.startRun('x');
    setTimeout(() => Object.assign(run, { status: 'completed', output: { ok: 1 } }), 30);
    await expect(h.client.getHandle<{ ok: number }>(run.id).result()).resolves.toEqual({ ok: 1 });
  });

  it('throws RunFailedError with the error info', async () => {
    const run = h.server.startRun('x', null, {
      status: 'failed',
      error: { name: 'RunTimedOut', message: 'too slow' },
    });
    const err = await h.client
      .getHandle(run.id)
      .result()
      .catch((e: unknown) => e);
    expect(err).toBeInstanceOf(RunFailedError);
    expect((err as RunFailedError).info).toEqual({ name: 'RunTimedOut', message: 'too slow' });
    expect((err as RunFailedError).runId).toBe(run.id);
  });

  it('throws RunCancelledError for cancelled runs', async () => {
    const handle = await h.client.start('x');
    await handle.cancel('no longer needed');
    const err = await handle.result().catch((e: unknown) => e);
    expect(err).toBeInstanceOf(RunCancelledError);
    expect((err as RunCancelledError).info).toEqual({ name: 'RunCancelled', message: 'no longer needed' });
  });

  it('throws WaitTimeoutError when the timeout elapses', async () => {
    const handle = await h.client.start('x');
    const started = Date.now();
    await expect(handle.result({ timeout: 100 })).rejects.toBeInstanceOf(WaitTimeoutError);
    expect(Date.now() - started).toBeGreaterThanOrEqual(90);
  });

  it('supports timeouts longer than the maximum timer delay', async () => {
    const run = h.server.startRun('x');
    setTimeout(() => Object.assign(run, { status: 'completed', output: 'late' }), 100);
    await expect(h.client.getHandle(run.id).result({ timeout: '30d' })).resolves.toBe('late');
  });

  it('honours the timeout while the server is unreachable', async () => {
    const handle = await h.client.start('x');
    h.server.inject('waitRun', 'network', 1_000);
    const started = Date.now();
    const err = await handle.result({ timeout: 300 }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(WaitTimeoutError);
    // Without the deadline the back-off would keep retrying until the faults run out.
    expect(Date.now() - started).toBeLessThan(1_000);
  });

  it('keeps waiting through transient errors', async () => {
    const run = h.server.startRun('x');
    h.server.inject('waitRun', 'network');
    h.server.inject('waitRun', 503);
    setTimeout(() => Object.assign(run, { status: 'completed', output: 5 }), 50);
    await expect(h.client.getHandle(run.id).result()).resolves.toBe(5);
  });

  it('can be aborted', async () => {
    const handle = await h.client.start('x');
    const controller = new AbortController();
    setTimeout(() => controller.abort(new Error('stop waiting')), 30);
    await expect(handle.result({ signal: controller.signal })).rejects.toThrow('stop waiting');
  });

  it('retries a failed run', async () => {
    const run = h.server.startRun('x', null, { status: 'failed', error: { name: 'E', message: 'm' } });
    const retried = await h.client.getHandle(run.id).retry();
    expect(retried.status).toBe('pending');
  });
});

describe('runs API', () => {
  it('iterates over all pages', async () => {
    for (let i = 0; i < 7; i++) {
      h.server.startRun('bulk');
    }
    const ids: string[] = [];
    for await (const run of h.client.runs.iterate({ workflow: 'bulk', pageSize: 3 })) {
      ids.push(run.id);
    }
    expect(ids).toHaveLength(7);
    expect([...ids].sort().reverse()).toEqual(ids);
    expect(h.server.callsOf('listRuns')).toHaveLength(3);
  });

  it('sends signals with idempotency keys', async () => {
    const handle = await h.client.start('x');
    const first = await h.client.runs.signal(handle.id, 'go', { n: 1 }, { idempotencyKey: 'once' });
    const again = await handle.signal('go', { n: 1 }, { idempotencyKey: 'once' });
    expect(first.duplicate).toBe(false);
    expect(again).toEqual({ ...first, duplicate: true });
  });

  it('deletes terminal runs', async () => {
    const run = h.server.startRun('x', null, { status: 'completed' });
    await h.client.runs.delete(run.id);
    expect(h.server.runs.has(run.id)).toBe(false);
  });

  it('surfaces problems as ApiError with status and code', async () => {
    const err = await h.client.runs.get('missing').catch((e: unknown) => e);
    expect(err).toBeInstanceOf(ApiError);
    expect(isApiError(err, 'not_found')).toBe(true);
    expect((err as ApiError).status).toBe(404);
    expect((err as ApiError).problem?.detail).toBe('run missing not found');
    const conflict = await h.client.runs.retry(h.server.startRun('x').id).catch((e: unknown) => e);
    expect(isApiError(conflict, 'invalid_state')).toBe(true);
  });
});

describe('schedules API', () => {
  it('upserts, pauses, triggers and deletes', async () => {
    const created = await h.client.schedules.upsert('daily-report', {
      workflow: report,
      cron: '0 9 * * *',
      input: { day: 'today' },
    });
    expect(created).toMatchObject({ id: 'daily-report', workflow: 'report', queue: 'reports', timeout_ms: 600_000 });
    expect((await h.client.schedules.pause('daily-report')).paused).toBe(true);
    expect((await h.client.schedules.resume('daily-report')).paused).toBe(false);
    const handle = await h.client.schedules.trigger('daily-report');
    expect(h.server.run(handle.id).schedule_id).toBe('daily-report');
    expect(await h.client.schedules.list()).toHaveLength(1);
    await h.client.schedules.delete('daily-report');
    await expect(h.client.schedules.get('daily-report')).rejects.toBeInstanceOf(ApiError);
  });
});

describe('chibitempo/api', () => {
  it('exports what is needed to use the generated SDK on its own', async () => {
    const api = new ChibitempoApi({
      client: createClient(createConfig({ baseUrl: 'http://chibitempo.test', fetch: h.server.fetch })),
    });
    const { data, error } = await api.getStats();
    expect(error).toBeUndefined();
    expect(data).toEqual({ version: 'fake' });
  });
});

describe('transport', () => {
  it('sends the bearer token and custom headers', async () => {
    const seen: Request[] = [];
    const client = new Client({
      baseUrl: 'http://example.test/',
      token: 'secret',
      headers: { 'x-trace': 'abc' },
      fetch: async (input, init) => {
        const request = input instanceof Request ? input : new Request(input, init);
        seen.push(request);
        return new Response(JSON.stringify({ items: [] }), { headers: { 'content-type': 'application/json' } });
      },
    });
    await client.workers();
    expect(seen[0]?.url).toBe('http://example.test/v1/workers');
    expect(seen[0]?.headers.get('authorization')).toBe('Bearer secret');
    expect(seen[0]?.headers.get('x-trace')).toBe('abc');
  });

  it('rejects invalid server URLs up front', () => {
    expect(() => new Client({ baseUrl: 'localhost:7777' })).toThrow(/invalid chibitempo server URL/);
    expect(() => new Client({ baseUrl: 'not a url' })).toThrow(TypeError);
  });

  it('reports network failures and timeouts as ConnectionError', async () => {
    const refused = new Client({
      baseUrl: 'http://example.test',
      fetch: async () => {
        throw new TypeError('fetch failed');
      },
    });
    await expect(refused.stats()).rejects.toBeInstanceOf(ConnectionError);
    const hanging = new Client({
      baseUrl: 'http://example.test',
      requestTimeout: 30,
      fetch: (input) =>
        new Promise((_, reject) => {
          const signal = (input as Request).signal;
          signal.addEventListener('abort', () => reject(signal.reason));
        }),
    });
    await expect(hanging.stats()).rejects.toThrow(/timed out after 30 ms/);
  });
});
