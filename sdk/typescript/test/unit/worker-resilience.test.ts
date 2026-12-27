import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { Client, defineWorkflow, silentLogger, Worker } from '../../src/index.js';
import { captureLogger, createHarness, delay, type Harness, type LogEntry } from '../support/harness.js';

let h: Harness;

beforeEach(() => {
  h = createHarness();
});

afterEach(async () => {
  await h.cleanup();
});

describe('resilience', () => {
  it('keeps polling through transient server errors', async () => {
    h.server.inject('pollTasks', 503, 2);
    h.server.inject('pollTasks', 'network');
    const wf = defineWorkflow({ name: 'resilient', run: () => 'ok' });
    h.startWorker([wf]);
    const handle = await h.client.start(wf);
    await expect(handle.result()).resolves.toBe('ok');
    expect(h.logs.some((l) => l.level === 'warn' && l.message === 'poll failed, retrying')).toBe(true);
  });

  it('backs off when a shutting-down server answers polls immediately', async () => {
    const wf = defineWorkflow({ name: 'idle', run: () => 1 });
    h.startWorker([wf], { pollWaitMs: 1_000 });
    await h.server.until(() => h.server.callsOf('pollTasks').length > 0);
    h.server.close();
    const before = h.server.callsOf('pollTasks').length;
    await delay(1_000);
    // Without back-off this would be hundreds of requests.
    expect(h.server.callsOf('pollTasks').length - before).toBeLessThan(15);
  });

  it('does not crash when a workflow throws synchronously', async () => {
    const wf = defineWorkflow({
      name: 'sync-throw',
      run: () => {
        throw new Error('sync');
      },
    });
    const ok = defineWorkflow({ name: 'fine', run: () => 'fine' });
    h.startWorker([wf, ok]);
    const bad = await h.client.start(wf);
    await expect(bad.result()).rejects.toThrow(/sync/);
    await expect((await h.client.start(ok)).result()).resolves.toBe('fine');
  });

  it('retries a hung heartbeat before the leases expire', async () => {
    let heartbeats = 0;
    // Held here: a `Request`'s signal follows the caller's only through a weak
    // reference, so a hung request nothing else refers to could be garbage
    // collected before its timeout aborts it, and then it would never settle.
    const hung: Request[] = [];
    // The second heartbeat request never gets an answer.
    const fetchWithHungHeartbeat: typeof fetch = (input, init) => {
      const request = input instanceof Request ? input : new Request(input, init);
      if (new URL(request.url).pathname === '/v1/worker/heartbeat' && ++heartbeats === 2) {
        hung.push(request);
        return new Promise((_, reject) =>
          request.signal.addEventListener('abort', () => reject(request.signal.reason), { once: true }),
        );
      }
      return h.server.fetch(request);
    };
    const client = new Client({ baseUrl: 'http://chibitempo.test', fetch: fetchWithHungHeartbeat });
    let executions = 0;
    const wf = defineWorkflow({
      name: 'hung-heartbeat',
      run: (ctx) =>
        ctx.step('long', async () => {
          executions++;
          await delay(2_000);
          return 'ok';
        }),
    });
    const worker = new Worker({
      client,
      workflows: [wf],
      logger: silentLogger,
      handleSignals: false,
      leaseMs: 1_000,
      pollWaitMs: 200,
    });
    void worker.run();
    try {
      const handle = await client.start(wf);
      await expect(handle.result()).resolves.toBe('ok');
      expect(executions).toBe(1);
      expect(h.server.run(handle.id).attempt).toBe(1);
      expect(heartbeats).toBeGreaterThan(2);
    } finally {
      await worker.shutdown();
    }
  });

  it('heartbeats leases while a long step runs', async () => {
    const wf = defineWorkflow({ name: 'long-step', run: (ctx) => ctx.step('w', () => delay(1_200).then(() => 'ok')) });
    h.startWorker([wf], { leaseMs: 1_000 });
    const handle = await h.client.start(wf);
    // The lease (1 s) would expire during the step without heartbeats.
    await expect(handle.result()).resolves.toBe('ok');
    expect(h.server.run(handle.id).attempt).toBe(1);
    expect(h.server.callsOf('heartbeat').some((c) => (c.body?.['leases'] as unknown[] | undefined)?.length === 1)).toBe(
      true,
    );
  });
});

describe('schedules', () => {
  it('upserts declared schedules on start', async () => {
    const wf = defineWorkflow({
      name: 'nightly',
      queue: 'maintenance',
      timeout: '1h',
      schedules: [
        { id: 'nightly-backup', cron: '0 3 * * *', timezone: 'Asia/Tokyo', input: { full: true } },
        {
          id: 'hourly',
          cron: '@hourly',
          input: { full: false },
          overlapPolicy: 'allow',
          catchupWindow: '10m',
          paused: true,
        },
      ],
      run: (_ctx, _input: { full: boolean }) => 'ok',
    });
    h.startWorker([wf]);
    await h.server.until(() => h.server.schedules.size === 2);
    expect(h.server.schedules.get('nightly-backup')).toMatchObject({
      workflow: 'nightly',
      queue: 'maintenance',
      cron: '0 3 * * *',
      timezone: 'Asia/Tokyo',
      input: { full: true },
      timeout_ms: 3_600_000,
    });
    expect(h.server.callsOf('upsertSchedule')[1]?.body).toEqual({
      workflow: 'nightly',
      cron: '@hourly',
      queue: 'maintenance',
      input: { full: false },
      timeout_ms: 3_600_000,
      overlap_policy: 'allow',
      catchup_window_ms: 600_000,
      paused: true,
    });
  });

  it('deletes undeclared schedules of its workflows only with pruneSchedules', async () => {
    const seed = (id: string, workflow: string, queue = 'default'): void => {
      h.server.schedules.set(id, {
        id,
        cron: '@daily',
        timezone: 'UTC',
        workflow,
        queue,
        input: null,
        timeout_ms: null,
        metadata: null,
        overlap_policy: 'skip',
        catchup_window_ms: 86_400_000,
        paused: false,
        paused_reason: null,
        next_fire_at: null,
        last_fire_at: null,
        last_run_id: null,
        created_at: new Date().toISOString(),
        updated_at: new Date().toISOString(),
      });
    };
    seed('renamed-away', 'backup');
    seed('other-workflow', 'unrelated');
    seed('other-queue', 'backup', 'elsewhere');
    const wf = defineWorkflow({
      name: 'backup',
      schedules: [{ id: 'backup-nightly', cron: '0 3 * * *' }],
      run: () => 1,
    });

    const keeping = h.startWorker([wf]);
    await h.server.until(() => h.server.schedules.has('backup-nightly'));
    await keeping.shutdown();
    expect([...h.server.schedules.keys()].sort()).toEqual([
      'backup-nightly',
      'other-queue',
      'other-workflow',
      'renamed-away',
    ]);

    h.startWorker([wf], { pruneSchedules: true });
    await h.server.until(() => !h.server.schedules.has('renamed-away'));
    expect([...h.server.schedules.keys()].sort()).toEqual(['backup-nightly', 'other-queue', 'other-workflow']);
    expect(h.logs.some((l) => l.message === 'schedule deleted: no longer declared')).toBe(true);
  });
});

describe('requests the server did not process (503 / 507)', () => {
  const nightly = defineWorkflow({
    name: 'nightly',
    schedules: [{ id: 'nightly', cron: '0 3 * * *' }],
    run: () => 'ran',
  });

  it('executes runs while the server takes no schedules (507), and registers them later', async () => {
    h.server.faultRetryAfter = '1';
    h.server.inject('upsertSchedule', 507, 2);
    h.startWorker([nightly]);
    // The worker polls meanwhile.
    const handle = await h.client.start(nightly);
    await expect(handle.result()).resolves.toBe('ran');
    expect(h.server.schedules.has('nightly')).toBe(false);
    expect(h.logs).toContainEqual(
      expect.objectContaining({
        level: 'warn',
        message: expect.stringMatching(/disk is nearly full, so it takes no new schedules for now/),
      }),
    );
    // Retried after the server's Retry-After, until it takes the schedule.
    await h.server.until(() => h.server.schedules.has('nightly'), 5_000);
    expect(h.server.callsOf('upsertSchedule')).toHaveLength(3);
  });

  it('stops, rejecting run(), when the server rejects a schedule registered later', async () => {
    let upserts = 0;
    const client = new Client({
      baseUrl: 'http://chibitempo.test',
      fetch: async (input, init) => {
        const request = input instanceof Request ? input : new Request(input, init);
        if (new URL(request.url).pathname.startsWith('/v1/schedules/') && ++upserts <= 2) {
          const [status, code] = upserts === 1 ? [507, 'insufficient_storage'] : [400, 'invalid_request'];
          return new Response(JSON.stringify({ status, code, title: 'Error', detail: 'no', type: 'about:blank' }), {
            status,
            headers: { 'content-type': 'application/problem+json' },
          });
        }
        return h.server.fetch(request);
      },
    });
    const worker = new Worker({ client, workflows: [nightly], logger: silentLogger, handleSignals: false });
    await expect(worker.run()).rejects.toMatchObject({ name: 'ApiError', status: 400 });
    expect(upserts).toBe(2);
  });

  it("waits for the server's Retry-After before polling again", async () => {
    const polls: number[] = [];
    const client = new Client({
      baseUrl: 'http://chibitempo.test',
      fetch: (input, init) => {
        const request = input instanceof Request ? input : new Request(input, init);
        if (new URL(request.url).pathname === '/v1/worker/poll') {
          polls.push(Date.now());
        }
        return h.server.fetch(request);
      },
    });
    h.server.faultRetryAfter = '1';
    h.server.inject('pollTasks', 503);
    const wf = defineWorkflow({ name: 'patient', run: () => 1 });
    const worker = new Worker({ client, workflows: [wf], logger: silentLogger, handleSignals: false, pollWaitMs: 200 });
    void worker.run();
    try {
      await h.server.until(() => polls.length >= 2, 3_000);
      // Without Retry-After the next poll would follow after ~0.1 s.
      expect((polls[1] ?? 0) - (polls[0] ?? 0)).toBeGreaterThanOrEqual(950);
    } finally {
      await worker.shutdown();
    }
  });
});

describe('workflow timeouts in polls', () => {
  it('sends the definition timeout of each workflow', async () => {
    const timed = defineWorkflow({ name: 'timed', timeout: '90s', run: () => 1 });
    const limited = defineWorkflow({ name: 'limited', timeout: 1_500, concurrency: 2, run: () => 2 });
    const untimed = defineWorkflow({ name: 'untimed', run: () => 3 });
    h.startWorker([timed, limited, untimed]);
    await h.server.until(() => h.server.callsOf('pollTasks').length > 0);
    expect(h.server.callsOf('pollTasks')[0]?.body?.['workflows']).toEqual([
      { name: 'timed', default_timeout_ms: 90_000 },
      { name: 'limited', max_tasks: 2, default_timeout_ms: 1_500 },
      { name: 'untimed' },
    ]);
  });

  it('leaves default_timeout_ms out once a server rejects it (it predates it)', async () => {
    const polls: Array<Record<string, unknown>> = [];
    // What a server without the field answers (its JSON parser denies unknown fields).
    const olderServer: typeof fetch = async (input, init) => {
      const request = input instanceof Request ? input : new Request(input, init);
      if (new URL(request.url).pathname === '/v1/worker/poll') {
        const body = (await request.clone().json()) as Record<string, unknown>;
        polls.push(body);
        if (JSON.stringify(body).includes('default_timeout_ms')) {
          return new Response(
            JSON.stringify({
              type: 'https://chibitempo.dev/problems/invalid_request',
              title: 'Bad Request',
              status: 400,
              detail:
                'Failed to deserialize the JSON body into the target type: workflows[0].default_timeout_ms: unknown field `default_timeout_ms`, expected `name` or `max_tasks` at line 1 column 80',
              code: 'invalid_request',
            }),
            { status: 400, headers: { 'content-type': 'application/problem+json' } },
          );
        }
      }
      return h.server.fetch(request);
    };
    const client = new Client({ baseUrl: 'http://chibitempo.test', fetch: olderServer });
    const logs: LogEntry[] = [];
    const wf = defineWorkflow({ name: 'timed', timeout: '1m', run: () => 'ok' });
    const worker = new Worker({
      client,
      workflows: [wf],
      logger: captureLogger(logs),
      handleSignals: false,
      pollWaitMs: 200,
    });
    void worker.run();
    try {
      await expect((await client.start(wf)).result()).resolves.toBe('ok');
      expect(polls[0]?.['workflows']).toEqual([{ name: 'timed', default_timeout_ms: 60_000 }]);
      expect(polls.slice(1).every((p) => !JSON.stringify(p).includes('default_timeout_ms'))).toBe(true);
      expect(polls.length).toBeGreaterThan(2);
      expect(logs.filter((l) => /does not know default_timeout_ms/.test(l.message))).toHaveLength(1);
      expect(logs.filter((l) => l.level === 'warn' || l.level === 'error')).toEqual([]);
    } finally {
      await worker.shutdown();
    }
  });
});
