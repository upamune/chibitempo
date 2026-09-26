import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterAll, beforeAll, describe, expect, it, vi } from 'vitest';
import { e2eLogDir, recordFailure, recordingLogger, serverAvailable, TestServer } from './harness.js';

/**
 * The harness keeps the logs of the servers that saw a failed test, so that a
 * rare failure in CI can be diagnosed. This file records a failure by hand,
 * which only concerns the servers of this file: each test file has its own
 * instance of the harness module.
 */
describe.skipIf(!serverAvailable)('e2e harness: logs of failed tests (real server)', () => {
  const logDir = mkdtempSync(join(tmpdir(), 'chibitempo-e2e-logs-'));
  const previous = process.env['CHIBITEMPO_E2E_LOG_DIR'];

  beforeAll(() => {
    process.env['CHIBITEMPO_E2E_LOG_DIR'] = logDir;
  });

  afterAll(() => {
    if (previous === undefined) {
      delete process.env['CHIBITEMPO_E2E_LOG_DIR'];
    } else {
      process.env['CHIBITEMPO_E2E_LOG_DIR'] = previous;
    }
    rmSync(logDir, { recursive: true, force: true });
  });

  it('removes the server directory and keeps nothing while no test failed', async () => {
    expect(e2eLogDir()).toBe(logDir);
    const server = await TestServer.start();
    await server.client().stats();
    await expect(server.dispose()).resolves.toBeUndefined();
    expect(existsSync(server.dir)).toBe(false);
    expect(readdirSync(logDir)).toEqual([]);
  });

  it('keeps the server log and the worker log lines when a test failed while the server ran', async () => {
    const server = await TestServer.start();
    const logger = recordingLogger('error');
    logger.debug('leased a run', { runId: 'run-1' });
    await server.client().stats();
    recordFailure('harness.test.ts > a test that failed');

    const stderr = vi.spyOn(process.stderr, 'write').mockImplementation(() => true);
    let kept: string | undefined;
    let printed: string[];
    try {
      kept = await server.dispose();
    } finally {
      printed = stderr.mock.calls.map((call) => String(call[0]));
      stderr.mockRestore();
    }
    expect(existsSync(server.dir)).toBe(false);
    expect(kept).toEqual(expect.stringContaining(logDir));
    const dir = String(kept);
    // Says where the logs are.
    expect(printed.join('')).toContain(dir);
    expect(readFileSync(join(dir, 'failed-tests.txt'), 'utf8')).toContain(
      'failed: harness.test.ts > a test that failed',
    );
    // One line per request (tower_http=debug).
    expect(readFileSync(join(dir, 'server.log'), 'utf8')).toContain('/v1/stats');
    const workerLog = readdirSync(dir).find((f) => f.startsWith('worker-logger-'));
    expect(workerLog).toBeDefined();
    expect(readFileSync(join(dir, String(workerLog)), 'utf8')).toMatch(/debug leased a run \{"runId":"run-1"\}/);
  });

  it('keeps nothing for a server started after the failure', async () => {
    const before = readdirSync(logDir).length;
    const server = await TestServer.start();
    await expect(server.dispose()).resolves.toBeUndefined();
    expect(readdirSync(logDir)).toHaveLength(before);
  });
});
