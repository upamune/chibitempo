import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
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
import { parseRetryAfter, transientRetryDelayMs } from '../../src/internal/transport.js';
import { createHarness, delay, type Harness } from '../support/harness.js';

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
    h.server.inject('waitRuns', 'network', 1_000);
    const started = Date.now();
    const err = await handle.result({ timeout: 300 }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(WaitTimeoutError);
    // Without the deadline the back-off would keep retrying until the faults run out.
    expect(Date.now() - started).toBeLessThan(1_000);
  });

  it('keeps waiting through transient errors', async () => {
    const run = h.server.startRun('x');
    h.server.inject('waitRuns', 'network');
    h.server.inject('waitRuns', 503);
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

describe('RunHandle.result: shared waits', () => {
  const idle = { runs: 0, waiters: 0, unsent: 0, requests: 0, timers: 0 };
  const sentIds = (call: { body?: Record<string, unknown> | undefined } | undefined) =>
    (call?.body?.['run_ids'] as string[] | undefined) ?? [];

  it('waits for many runs with a few waitRuns requests', async () => {
    const runs = Array.from({ length: 50 }, () => h.server.startRun('x'));
    const results = Promise.all(runs.map((r) => h.client.getHandle(r.id).result()));
    await h.server.until(() => h.server.callsOf('waitRuns').length > 0);
    runs.forEach((r, i) => {
      Object.assign(r, { status: 'completed', output: i });
    });
    await expect(results).resolves.toEqual(runs.map((_, i) => i));
    expect(h.server.callsOf('waitRun')).toHaveLength(0);
    expect(h.server.callsOf('waitRuns')).toHaveLength(1);
    expect(sentIds(h.server.callsOf('waitRuns')[0])).toHaveLength(50);
    expect(h.client.runWaiter.stats()).toEqual(idle);
  });

  it('splits more than 1000 runs over a bounded number of requests', async () => {
    const runs = Array.from({ length: 2_500 }, () => h.server.startRun('x'));
    const results = Promise.all(runs.map((r) => h.client.getHandle(r.id).result()));
    await h.server.until(() => h.server.callsOf('waitRuns').length === 3);
    // They finish in waves; the rest is watched again after every answer.
    for (let i = 0; i < runs.length; i++) {
      Object.assign(runs[i] as object, { status: 'completed', output: i });
      if (i % 400 === 399) {
        await delay(30);
      }
    }
    const outputs = await results;
    expect(outputs).toEqual(runs.map((_, i) => i));
    for (const call of h.server.callsOf('waitRuns')) {
      expect(sentIds(call).length).toBeLessThanOrEqual(1_000);
    }
    expect(h.server.maxActive.get('waitRuns')).toBeLessThanOrEqual(Math.ceil(2_500 / 1_000) + 2);
    expect(h.client.runWaiter.stats()).toEqual(idle);
  });

  it('watches runs awaited later with an additional request instead of aborting', async () => {
    const a = h.server.startRun('x');
    const first = h.client.getHandle(a.id).result();
    await h.server.until(() => h.server.callsOf('waitRuns').length === 1);
    const b = h.server.startRun('x');
    const second = h.client.getHandle(b.id).result();
    await h.server.until(() => h.server.callsOf('waitRuns').length === 2);
    expect(sentIds(h.server.callsOf('waitRuns')[1])).toEqual([b.id]);
    expect(h.server.abortedRequests).toEqual([]);
    Object.assign(b, { status: 'completed', output: 'b' });
    await expect(second).resolves.toBe('b');
    Object.assign(a, { status: 'completed', output: 'a' });
    await expect(first).resolves.toBe('a');
    expect(h.server.abortedRequests).toEqual([]);
    expect(h.client.runWaiter.stats()).toEqual(idle);
  });

  it('merges requests when too many are in flight', async () => {
    const runs = [];
    const results = [];
    // One request each, up to ceil(runs / 1000) + 2 = 3 in flight.
    for (let i = 0; i < 3; i++) {
      const run = h.server.startRun('x');
      runs.push(run);
      results.push(h.client.getHandle(run.id).result());
      await h.server.until(() => h.server.callsOf('waitRuns').length === i + 1);
    }
    const late = h.server.startRun('x');
    const lateResult = h.client.getHandle(late.id).result();
    await h.server.until(() => h.server.callsOf('waitRuns').length === 4);
    // The smallest request was re-sent together with the new run.
    expect(h.server.abortedRequests).toEqual(['/v1/runs/wait']);
    expect(sentIds(h.server.callsOf('waitRuns')[3])).toHaveLength(2);
    expect(sentIds(h.server.callsOf('waitRuns')[3])).toContain(late.id);
    Object.assign(late, { status: 'completed', output: 'late' });
    await expect(lateResult).resolves.toBe('late');
    for (const run of runs) {
      Object.assign(run, { status: 'completed', output: run.id });
    }
    await expect(Promise.all(results)).resolves.toEqual(runs.map((r) => r.id));
    expect(h.server.maxActive.get('waitRuns')).toBeLessThanOrEqual(4);
    expect(h.client.runWaiter.stats()).toEqual(idle);
  });

  it('stops waiting for one run without disturbing the others', async () => {
    const a = h.server.startRun('x');
    const b = h.server.startRun('x');
    const controller = new AbortController();
    const aborted = h.client.getHandle(a.id).result({ signal: controller.signal });
    const timedOut = h.client.getHandle(a.id).result({ timeout: 50 });
    const waiting = h.client.getHandle(b.id).result();
    await expect(timedOut).rejects.toBeInstanceOf(WaitTimeoutError);
    controller.abort(new Error('not interested'));
    await expect(aborted).rejects.toThrow('not interested');
    expect(h.client.runWaiter.stats()).toMatchObject({ runs: 1, waiters: 1 });
    Object.assign(b, { status: 'completed', output: 'b' });
    await expect(waiting).resolves.toBe('b');
    expect(h.client.runWaiter.stats()).toEqual(idle);
  });

  it('aborts a request once nobody waits for its runs', async () => {
    const run = h.server.startRun('x');
    await expect(h.client.getHandle(run.id).result({ timeout: 50 })).rejects.toBeInstanceOf(WaitTimeoutError);
    await h.server.until(() => h.server.abortedRequests.includes('/v1/runs/wait'));
    expect(h.client.runWaiter.stats()).toEqual(idle);
    // An already aborted signal does not send anything.
    const calls = h.server.callsOf('waitRuns').length;
    const err = await h.client
      .getHandle(run.id)
      .result({ signal: AbortSignal.abort(new Error('never mind')) })
      .catch((e: unknown) => e);
    expect(err).toEqual(new Error('never mind'));
    await delay(10);
    expect(h.server.callsOf('waitRuns')).toHaveLength(calls);
  });

  it('rejects missing runs like waitRun did, without affecting the others', async () => {
    const run = h.server.startRun('x');
    const missing = h.client
      .getHandle('run-missing')
      .result()
      .catch((e: unknown) => e);
    const invalid = h.client
      .getHandle('')
      .result()
      .catch((e: unknown) => e);
    const found = h.client.getHandle(run.id).result();
    const err = await missing;
    expect(err).toBeInstanceOf(ApiError);
    expect(isApiError(err, 'not_found')).toBe(true);
    expect((err as ApiError).status).toBe(404);
    expect((err as ApiError).problem?.detail).toBe('run run-missing not found');
    expect(await invalid).toMatchObject({ status: 404, code: 'not_found' });
    for (const call of h.server.callsOf('waitRuns')) {
      expect(sentIds(call)).not.toContain('');
    }
    Object.assign(run, { status: 'completed', output: 1 });
    await expect(found).resolves.toBe(1);
    expect(h.client.runWaiter.stats()).toEqual(idle);
  });

  it('rejects ids that are not well-formed UTF-16 locally, without affecting the others', async () => {
    const runs = Array.from({ length: 3 }, () => h.server.startRun('x'));
    const results = Promise.all(runs.map((r) => h.client.getHandle(r.id).result()));
    const lone = h.client
      .getHandle('run-\uD800')
      .result()
      .catch((e: unknown) => e);
    expect(await lone).toMatchObject({ status: 404, code: 'not_found' });
    // A properly paired surrogate (an emoji) is a valid id.
    const emoji = h.client
      .getHandle('run-\u{1F600}')
      .result()
      .catch((e: unknown) => e);
    expect(await emoji).toMatchObject({ status: 404, code: 'not_found' });
    expect(h.server.callsOf('waitRuns').some((c) => sentIds(c).includes('run-\u{1F600}'))).toBe(true);
    runs.forEach((r, i) => {
      Object.assign(r, { status: 'completed', output: i });
    });
    await expect(results).resolves.toEqual([0, 1, 2]);
    expect(h.client.runWaiter.stats()).toEqual(idle);
  });

  it('isolates an id the server rejects instead of failing the whole request', async () => {
    h.server.rejectRunId = (id) => id === 'run-rejected';
    const runs = Array.from({ length: 5 }, () => h.server.startRun('x'));
    const results = Promise.all(runs.map((r) => h.client.getHandle(r.id).result()));
    const rejected = h.client
      .getHandle('run-rejected')
      .result()
      .catch((e: unknown) => e);
    expect(await rejected).toMatchObject({ status: 400, code: 'invalid_request' });
    runs.forEach((r, i) => {
      Object.assign(r, { status: 'completed', output: i });
    });
    await expect(results).resolves.toEqual([0, 1, 2, 3, 4]);
    expect(h.client.runWaiter.stats()).toEqual(idle);
  });

  it('does not re-send every awaited id after each finished run', async () => {
    const runs = Array.from({ length: 200 }, () => h.server.startRun('x'));
    const results = Promise.all(runs.map((r) => h.client.getHandle(r.id).result()));
    await h.server.until(() => h.server.callsOf('waitRuns').length > 0);
    const started = Date.now();
    for (const [i, run] of runs.entries()) {
      Object.assign(run, { status: 'completed', output: i });
      h.server.notifyChange();
      await delay(2);
    }
    await expect(results).resolves.toEqual(runs.map((_, i) => i));
    const calls = h.server.callsOf('waitRuns');
    const ids = calls.reduce((n, call) => n + sentIds(call).length, 0);
    // One request per finished run would send ~200 requests and ~20k ids.
    const windows = Math.ceil((Date.now() - started) / 50);
    expect(calls.length).toBeLessThanOrEqual(windows + 5);
    expect(ids).toBeLessThan(200 * (windows + 5));
    expect(h.client.runWaiter.stats()).toEqual(idle);
  });

  it('keeps every waiter through a server restart', async () => {
    const runs = Array.from({ length: 3 }, () => h.server.startRun('x'));
    h.server.inject('waitRuns', 'network', 2);
    h.server.inject('waitRuns', 503);
    const results = Promise.all(runs.map((r) => h.client.getHandle(r.id).result()));
    await h.server.until(() => h.server.callsOf('waitRuns').length >= 4);
    runs.forEach((r, i) => {
      Object.assign(r, { status: 'completed', output: i });
    });
    await expect(results).resolves.toEqual([0, 1, 2]);
    expect(h.client.runWaiter.stats()).toEqual(idle);
  });

  it('re-sends a request whose response body was cut off', async () => {
    const runs = Array.from({ length: 3 }, () => h.server.startRun('x'));
    h.server.inject('waitRuns', 'truncated');
    const results = Promise.all(runs.map((r) => h.client.getHandle(r.id).result()));
    await h.server.until(() => h.server.callsOf('waitRuns').length >= 1);
    Object.assign(runs[0] as object, { status: 'completed', output: 0 });
    await h.server.until(() => h.server.callsOf('waitRuns').length >= 2);
    runs.forEach((r, i) => {
      Object.assign(r, { status: 'completed', output: i });
    });
    await expect(results).resolves.toEqual([0, 1, 2]);
    expect(h.client.runWaiter.stats()).toEqual(idle);
  });

  it('splits requests the server finds too large', async () => {
    h.server.maxBodyBytes = 2_000;
    const runs = Array.from({ length: 300 }, () => h.server.startRun('x'));
    const results = Promise.all(runs.map((r) => h.client.getHandle(r.id).result()));
    await h.server.until(() => h.server.callsOf('waitRuns').length >= 3);
    expect(sentIds(h.server.callsOf('waitRuns')[0])).toHaveLength(300);
    expect(sentIds(h.server.callsOf('waitRuns')[1])).toHaveLength(150);
    runs.forEach((r, i) => {
      Object.assign(r, { status: 'completed', output: i });
    });
    await expect(results).resolves.toEqual(runs.map((_, i) => i));
    expect(h.client.runWaiter.stats()).toEqual(idle);
  });

  it('falls back to waitRun against servers without waitRuns', async () => {
    h.server.inject('waitRuns', 405);
    const a = h.server.startRun('x');
    const b = h.server.startRun('x');
    const results = Promise.all([h.client.getHandle(a.id).result(), h.client.getHandle(b.id).result()]);
    await h.server.until(() => h.server.callsOf('waitRun').length === 2);
    Object.assign(a, { status: 'completed', output: 'a' });
    Object.assign(b, { status: 'failed', error: { name: 'E', message: 'm' } });
    const settled = await Promise.allSettled([results, h.client.getHandle(a.id).result()]);
    expect(settled[0]).toMatchObject({ status: 'rejected', reason: expect.any(RunFailedError) });
    expect(settled[1]).toEqual({ status: 'fulfilled', value: 'a' });
    expect(h.server.callsOf('waitRuns')).toHaveLength(1);
    await expect(h.client.getHandle('run-missing').result()).rejects.toMatchObject({ status: 404 });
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

  it('lists runs in one or several statuses', async () => {
    const urls: string[] = [];
    const client = new Client({
      baseUrl: 'http://chibitempo.test',
      fetch: (input, init) => {
        urls.push(input instanceof Request ? input.url : String(input));
        return h.server.fetch(input, init);
      },
    });
    const byStatus = Object.fromEntries(
      (['pending', 'running', 'suspended', 'completed', 'failed'] as const).map((status) => [
        status,
        h.server.startRun('x', null, { status }).id,
      ]),
    );
    const unfinished = await client.runs.list({ status: ['pending', 'running', 'suspended'] });
    expect(unfinished.items.map((r) => r.id)).toEqual([
      byStatus['suspended'],
      byStatus['running'],
      byStatus['pending'],
    ]);
    // Sent comma-separated, as the server expects (OpenAPI `explode: false`).
    expect(new URL(urls[0] ?? '').search).toBe('?status=pending,running,suspended');
    const failed = await client.runs.list({ status: 'failed', limit: 5 });
    expect(failed.items.map((r) => r.id)).toEqual([byStatus['failed']]);
    expect(new URL(urls[1] ?? '').search).toBe('?status=failed&limit=5');
    const ids: string[] = [];
    for await (const run of client.runs.iterate({ status: ['completed', 'failed'] as const, pageSize: 1 })) {
      ids.push(run.id);
    }
    expect(ids).toEqual([byStatus['failed'], byStatus['completed']]);
    expect(() => client.runs.list({ status: [] })).toThrow(RangeError);
  });

  it('sends signals with idempotency keys', async () => {
    const handle = await h.client.start('x');
    const first = await h.client.runs.signal(handle.id, 'go', { n: 1 }, { idempotencyKey: 'once' });
    const again = await handle.signal('go', { n: 1 }, { idempotencyKey: 'once' });
    expect(first.duplicate).toBe(false);
    expect(again).toEqual({ ...first, duplicate: true });
    // A retry after the run finished still returns the first delivery.
    h.server.run(handle.id).status = 'completed';
    expect(await handle.signal('go', { n: 1 }, { idempotencyKey: 'once' })).toEqual({ ...first, duplicate: true });
    const err = await handle.signal('go', { n: 2 }, { idempotencyKey: 'twice' }).catch((e: unknown) => e);
    expect(isApiError(err, 'invalid_state')).toBe(true);
  });

  it('deletes terminal runs', async () => {
    const run = h.server.startRun('x', null, { status: 'completed' });
    await h.client.runs.delete(run.id);
    expect(h.server.runs.has(run.id)).toBe(false);
  });

  it('fetches a run summary without the payloads', async () => {
    const run = h.server.startRun('x', { big: 'input' });
    const summary = await h.client.runs.summary(run.id);
    expect(summary.id).toBe(run.id);
    expect(summary.status).toBe('pending');
    expect(summary).not.toHaveProperty('input');
    expect(summary).not.toHaveProperty('output');
    expect(h.server.callsOf('getRunSummary')).toHaveLength(1);
  });

  it('lists the steps resolved after a seq in seq order', async () => {
    const run = h.server.startRun('x');
    h.server.addStep(run.id, { key: 'wait', kind: 'signal', status: 'waiting', signal: 'go' });
    h.server.addStep(run.id, { key: 'a', kind: 'run', status: 'completed', attempts: 1, output: 1 });
    h.server.addStep(run.id, { key: 'b', kind: 'run', status: 'completed', attempts: 1, output: 2 });
    expect((await h.client.runs.steps(run.id)).map((s) => s.key)).toEqual(['wait', 'a', 'b']);
    expect((await h.client.runs.steps(run.id, { afterSeq: 1 })).map((s) => [s.key, s.seq])).toEqual([['b', 2]]);
    const calls = h.server.callsOf('listRunSteps');
    expect(calls).toHaveLength(2);
  });

  it('lists only the steps in the statuses asked for', async () => {
    const run = h.server.startRun('x');
    h.server.addStep(run.id, { key: 'wait', kind: 'signal', status: 'waiting', signal: 'go' });
    h.server.addStep(run.id, { key: 'a', kind: 'run', status: 'completed', attempts: 1, output: 1 });
    // Sent comma-separated (the fake reads one `status` value).
    expect((await h.client.runs.steps(run.id, { status: ['retrying', 'waiting'] })).map((s) => s.key)).toEqual([
      'wait',
    ]);
    expect((await h.client.runs.steps(run.id, { status: 'completed' })).map((s) => s.key)).toEqual(['a']);
    await expect(h.client.runs.steps(run.id, { status: [] })).rejects.toThrow(RangeError);
  });

  it('refuses a signal idempotency key reused for another signal', async () => {
    const run = h.server.startRun('x');
    await h.client.runs.signal(run.id, 'approve', 1, { idempotencyKey: 'k' });
    const dup = await h.client.runs.signal(run.id, 'approve', 2, { idempotencyKey: 'k' });
    expect(dup.duplicate).toBe(true);
    const err = await h.client.runs.signal(run.id, 'reject', 1, { idempotencyKey: 'k' }).catch((e: unknown) => e);
    expect(isApiError(err, 'idempotency_conflict')).toBe(true);
    expect((err as ApiError).status).toBe(409);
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
    const paused = await h.client.schedules.pause('daily-report', { reason: 'disk migration' });
    expect(paused).toMatchObject({ paused: true, paused_reason: 'disk migration' });
    expect(h.server.callsOf('pauseSchedule').map((c) => c.body)).toEqual([{}, { reason: 'disk migration' }]);
    expect((await h.client.schedules.resume('daily-report')).paused_reason).toBeNull();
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

  it('reads the token from CHIBITEMPO_AUTH_TOKEN_FILE', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'chibitempo-token-'));
    const saved = {
      token: process.env['CHIBITEMPO_AUTH_TOKEN'],
      file: process.env['CHIBITEMPO_AUTH_TOKEN_FILE'],
    };
    const restore = (name: string, value: string | undefined): void => {
      if (value === undefined) {
        delete process.env[name];
      } else {
        process.env[name] = value;
      }
    };
    /** The `Authorization` header a client created with `options` sends. */
    const authorization = async (options: { token?: string } = {}): Promise<string | null> => {
      let header: string | null = null;
      await new Client({
        ...options,
        baseUrl: 'http://example.test',
        fetch: async (input, init) => {
          header = (input instanceof Request ? input : new Request(input, init)).headers.get('authorization');
          return new Response(JSON.stringify({ items: [] }), { headers: { 'content-type': 'application/json' } });
        },
      }).workers();
      return header;
    };
    try {
      const file = join(dir, 'token');
      writeFileSync(file, '  file-secret\n');
      delete process.env['CHIBITEMPO_AUTH_TOKEN'];
      process.env['CHIBITEMPO_AUTH_TOKEN_FILE'] = file;
      expect(await authorization()).toBe('Bearer file-secret');
      // CHIBITEMPO_AUTH_TOKEN and the token option take precedence.
      process.env['CHIBITEMPO_AUTH_TOKEN'] = 'env-secret';
      expect(await authorization()).toBe('Bearer env-secret');
      expect(await authorization({ token: 'explicit' })).toBe('Bearer explicit');
      delete process.env['CHIBITEMPO_AUTH_TOKEN'];
      process.env['CHIBITEMPO_AUTH_TOKEN_FILE'] = join(dir, 'missing');
      expect(() => new Client({ token: 'explicit' })).not.toThrow();
      expect(() => new Client()).toThrow(/cannot read the auth token from CHIBITEMPO_AUTH_TOKEN_FILE \(.*missing\)/);
      writeFileSync(file, ' \n');
      process.env['CHIBITEMPO_AUTH_TOKEN_FILE'] = file;
      expect(() => new Client()).toThrow(/is empty/);
    } finally {
      restore('CHIBITEMPO_AUTH_TOKEN', saved.token);
      restore('CHIBITEMPO_AUTH_TOKEN_FILE', saved.file);
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it('rejects invalid server URLs up front', () => {
    expect(() => new Client({ baseUrl: 'localhost:7777' })).toThrow(/invalid chibitempo server URL/);
    expect(() => new Client({ baseUrl: 'not a url' })).toThrow(TypeError);
  });

  it('reports a 200 response whose body cannot be read as ConnectionError, not ApiError', async () => {
    const body = (chunk: string) =>
      new ReadableStream<Uint8Array>({
        start(controller) {
          controller.enqueue(new TextEncoder().encode(chunk));
          controller.error(new TypeError('terminated'));
        },
      });
    const json = { 'content-type': 'application/json' };
    const cut = new Client({
      baseUrl: 'http://example.test',
      fetch: async () => new Response(body('{"runs":{"pen'), { status: 200, headers: json }),
    });
    const err = await cut.stats().catch((e: unknown) => e);
    expect(err).toBeInstanceOf(ConnectionError);
    expect((err as Error).message).toMatch(/response body could not be read.*terminated/);
    const garbled = new Client({
      baseUrl: 'http://example.test',
      fetch: async () => new Response('{"runs":', { status: 200, headers: json }),
    });
    await expect(garbled.stats()).rejects.toBeInstanceOf(ConnectionError);
    // An error status stays an ApiError even if its problem body is cut off.
    const cutProblem = new Client({
      baseUrl: 'http://example.test',
      retryUnavailableFor: 0,
      fetch: async () => new Response(body('{"code":'), { status: 503, headers: json }),
    });
    await expect(cutProblem.stats()).rejects.toMatchObject({ name: 'ApiError', status: 503 });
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

describe('requests the server did not process (503 / 507)', () => {
  it("retries calls that are safe to repeat, after the server's Retry-After", async () => {
    h.server.faultRetryAfter = '1';
    h.server.inject('getStats', 507);
    const started = Date.now();
    await expect(h.client.stats()).resolves.toEqual({ version: 'fake' });
    // The back-off alone would retry after ~0.1 s.
    expect(Date.now() - started).toBeGreaterThanOrEqual(950);
    expect(h.server.callsOf('getStats')).toHaveLength(2);
  });

  it('retries 503 without Retry-After after a short back-off', async () => {
    const run = h.server.startRun('x');
    h.server.inject('getRun', 503, 3);
    await expect(h.client.runs.get(run.id)).resolves.toMatchObject({ id: run.id });
    h.server.inject('cancelRun', 503);
    await expect(h.client.runs.cancel(run.id)).resolves.toMatchObject({ status: 'cancelled' });
  });

  it('repeats a start or a signal only with an idempotency key', async () => {
    h.server.faultRetryAfter = '1';
    h.server.inject('startRun', 507);
    const err = await h.client.start('wf').catch((e: unknown) => e);
    expect(err).toBeInstanceOf(ApiError);
    expect(err).toMatchObject({ status: 507, code: 'insufficient_storage', retryAfterMs: 1_000 });
    // A code of the generated ErrorCode union (typechecked).
    expect(isApiError(err, 'insufficient_storage')).toBe(true);
    expect(h.server.callsOf('startRun')).toHaveLength(1);
    h.server.faultRetryAfter = undefined;
    h.server.inject('startRun', 507);
    const handle = await h.client.start('wf', undefined, { idempotencyKey: 'once' });
    expect(h.server.callsOf('startRun')).toHaveLength(3);
    h.server.inject('sendSignal', 503);
    await expect(h.client.runs.signal(handle.id, 'go', 1)).rejects.toMatchObject({ status: 503 });
    h.server.inject('sendSignal', 503);
    await expect(h.client.runs.signal(handle.id, 'go', 1, { idempotencyKey: 'go-1' })).resolves.toMatchObject({
      duplicate: false,
    });
  });

  it('gives up after retryUnavailableFor', async () => {
    const client = new Client({
      baseUrl: 'http://chibitempo.test',
      fetch: h.server.fetch,
      retryUnavailableFor: '300ms',
    });
    h.server.inject('getStats', 503, 1_000);
    const started = Date.now();
    await expect(client.stats()).rejects.toMatchObject({ name: 'ApiError', status: 503 });
    expect(Date.now() - started).toBeLessThan(1_000);
    const impatient = new Client({ baseUrl: 'http://chibitempo.test', fetch: h.server.fetch, retryUnavailableFor: 0 });
    const calls = h.server.callsOf('getStats').length;
    await expect(impatient.stats()).rejects.toMatchObject({ status: 503 });
    expect(h.server.callsOf('getStats').length).toBe(calls + 1);
  });

  it('reads Retry-After as delay-seconds or an HTTP date', () => {
    expect(parseRetryAfter('3')).toBe(3_000);
    expect(parseRetryAfter(' 0 ')).toBe(0);
    expect(parseRetryAfter(new Date(10_000).toUTCString(), 4_000)).toBe(6_000);
    expect(parseRetryAfter(new Date(1_000).toUTCString(), 4_000)).toBe(0);
    expect(parseRetryAfter('soon')).toBeUndefined();
    expect(parseRetryAfter('-1')).toBeUndefined();
    expect(parseRetryAfter(null)).toBeUndefined();
    const noJitter = (): number => 0.5;
    const backoff = transientRetryDelayMs(new ApiError(503, undefined), 1, noJitter);
    expect(backoff).toBeLessThan(200);
    expect(transientRetryDelayMs(new ApiError(503, undefined, undefined, { retryAfterMs: 5_000 }), 1, noJitter)).toBe(
      5_000,
    );
    // A Retry-After shorter than the back-off does not shorten it; a very long one is capped.
    expect(transientRetryDelayMs(new ApiError(503, undefined, undefined, { retryAfterMs: 0 }), 1, noJitter)).toBe(
      backoff,
    );
    expect(transientRetryDelayMs(new ApiError(507, undefined, undefined, { retryAfterMs: 3_600_000 }), 1)).toBe(60_000);
  });
});
