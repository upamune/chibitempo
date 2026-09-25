import http from 'node:http';
import type { AddressInfo } from 'node:net';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { ApiError, Client, ConnectionError } from '../../src/index.js';

/** A local HTTP server whose handler each test sets. */
let server: http.Server;
let baseUrl: string;
let handler: (req: http.IncomingMessage, body: string, res: http.ServerResponse) => void;
let connections: number;
let requests: Array<{ method: string; url: string; headers: http.IncomingHttpHeaders; body: string }>;

beforeEach(async () => {
  connections = 0;
  requests = [];
  handler = (_req, _body, res) => json(res, 200, {});
  server = http.createServer((req, res) => {
    let body = '';
    req.on('data', (chunk: Buffer) => {
      body += chunk.toString();
    });
    req.on('end', () => {
      requests.push({ method: req.method ?? '', url: req.url ?? '', headers: req.headers, body });
      handler(req, body, res);
    });
  });
  server.on('connection', (socket) => {
    connections++;
    // Only the client's sockets may keep the process alive in these tests.
    socket.unref();
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  server.unref();
  baseUrl = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
});

afterEach(async () => {
  server.closeAllConnections();
  await new Promise((resolve) => server.close(resolve));
});

function json(res: http.ServerResponse, status: number, body: unknown, contentType = 'application/json'): void {
  const text = JSON.stringify(body);
  res.writeHead(status, { 'content-type': contentType, 'content-length': Buffer.byteLength(text) });
  res.end(text);
}

const stats = { runs: { pending: 1 }, queues: [], workers: 0, version: 'test' };

describe('the default transport on Node.js (node:http)', () => {
  it('sends requests with headers and body and reads JSON responses', async () => {
    handler = (req, body, res) =>
      req.url === '/v1/stats'
        ? json(res, 200, stats)
        : json(res, 201, { run: { id: 'r1', workflow: 'w' }, created: true, echo: JSON.parse(body) });
    const client = new Client({ baseUrl, token: 'secret', headers: { 'x-extra': '1' } });
    await expect(client.stats()).resolves.toEqual(stats);
    const handle = await client.start('w', { a: 'ü' }, { idempotencyKey: 'k' });
    expect(handle).toMatchObject({ id: 'r1', created: true });
    expect(requests[1]).toMatchObject({
      method: 'POST',
      url: '/v1/runs',
      headers: { authorization: 'Bearer secret', 'x-extra': '1', 'content-type': 'application/json' },
    });
    expect(JSON.parse(requests[1]?.body ?? '')).toEqual({ workflow: 'w', input: { a: 'ü' }, idempotency_key: 'k' });
    // Not the built-in fetch (undici adds `sec-fetch-mode`).
    expect(requests[0]?.headers['sec-fetch-mode']).toBeUndefined();
  });

  it('reuses connections and does not keep the process alive when idle', async () => {
    handler = (_req, _body, res) => json(res, 200, stats);
    const client = new Client({ baseUrl });
    for (let i = 0; i < 5; i++) {
      await client.stats();
    }
    await Promise.all(Array.from({ length: 5 }, () => client.stats()));
    expect(connections).toBeLessThanOrEqual(5);
    await new Promise((resolve) => setImmediate(resolve));
    const alive = process.getActiveResourcesInfo().filter((r) => r.startsWith('TCP'));
    expect(alive).toEqual([]);
  });

  it('handles responses without a body and error statuses', async () => {
    handler = (req, _body, res) => {
      if (req.method === 'DELETE') {
        res.writeHead(204).end();
      } else {
        json(
          res,
          409,
          { type: 'about:blank', title: 'Conflict', status: 409, detail: 'run is running', code: 'invalid_state' },
          'application/problem+json',
        );
      }
    };
    const client = new Client({ baseUrl });
    await expect(client.runs.delete('r1')).resolves.toBeUndefined();
    const err = await client.runs.retry('r1').catch((e: unknown) => e);
    expect(err).toBeInstanceOf(ApiError);
    expect(err).toMatchObject({ status: 409, code: 'invalid_state' });
  });

  it('reports refused connections, timeouts and aborts', async () => {
    const closed = http.createServer();
    await new Promise<void>((resolve) => closed.listen(0, '127.0.0.1', resolve));
    const port = (closed.address() as AddressInfo).port;
    await new Promise((resolve) => closed.close(resolve));
    const refused = await new Client({ baseUrl: `http://127.0.0.1:${port}` }).stats().catch((e: unknown) => e);
    expect(refused).toBeInstanceOf(ConnectionError);
    expect((refused as Error).message).toMatch(/ECONNREFUSED/);

    handler = () => {}; // never answers
    const hanging = new Client({ baseUrl, requestTimeout: 50 });
    await expect(hanging.stats()).rejects.toThrow(/timed out after 50 ms/);
    const controller = new AbortController();
    const waiting = hanging.runs.wait('r1', { timeout: '10s', signal: controller.signal });
    controller.abort(new Error('stop'));
    await expect(waiting).rejects.toThrow('stop');
  });

  it('reports a response cut off mid-body as ConnectionError', async () => {
    handler = (_req, _body, res) => {
      res.writeHead(200, { 'content-type': 'application/json', 'content-length': '1000' });
      res.write('{"runs":');
      setTimeout(() => res.destroy(), 10);
    };
    const err = await new Client({ baseUrl }).stats().catch((e: unknown) => e);
    expect(err).toBeInstanceOf(ConnectionError);
  });

  it('is not used when a fetch is passed', async () => {
    let calls = 0;
    const client = new Client({
      baseUrl,
      fetch: async (input, init) => {
        calls++;
        return fetch(input, init);
      },
    });
    handler = (_req, _body, res) => json(res, 200, stats);
    await client.stats();
    expect(calls).toBe(1);
  });
});
