import diagnosticsChannel from 'node:diagnostics_channel';
import http from 'node:http';
import net, { type AddressInfo } from 'node:net';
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
  it('keeps the path of the server URL and the authorization the caller chose', async () => {
    handler = (_req, _body, res) => json(res, 200, stats);
    const client = new Client({
      baseUrl: `${baseUrl}/behind/proxy/`,
      token: 'secret',
      headers: { Authorization: 'Basic abc' },
    });
    await client.stats();
    await client.runs.list({ workflow: 'a b&c' });
    expect(requests.map((r) => r.url)).toEqual(['/behind/proxy/v1/stats', '/behind/proxy/v1/runs?workflow=a%20b%26c']);
    expect(requests.map((r) => r.headers.authorization)).toEqual(['Basic abc', 'Basic abc']);
    expect(requests[0]?.headers['content-type']).toBeUndefined();
  });

  it('gives users of the generated SDK real Request and Response objects', async () => {
    handler = (_req, _body, res) => json(res, 200, stats);
    const client = new Client({ baseUrl, token: 'secret' });
    const { data, request, response } = await client.api.getStats();
    expect(data).toEqual(stats);
    expect(request).toBeInstanceOf(Request);
    expect(response).toBeInstanceOf(Response);
    expect(response?.headers.get('content-type')).toBe('application/json');
    expect(requests[0]?.headers.authorization).toBe('Bearer secret');
  });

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

  describe('a server that rejects a large body without reading it (like the real one: 413, then it closes)', () => {
    /**
     * A raw server: answers requests with a body over 1000 bytes with 413 as
     * soon as their headers arrived, without reading the body, then closes
     * the connection after `closeAfterMs` (half-close first, then reset,
     * like hyper). Other requests get 201. No `Connection: close` header.
     */
    async function rejectingServer(
      halfCloseAfterMs: number,
      closeAfterMs: number,
    ): Promise<{ url: string; close: () => void }> {
      const raw = net.createServer((socket) => {
        let head = '';
        let length = -1;
        let read = 0;
        let rejected = false;
        socket.on('error', () => {});
        socket.on('data', (chunk: Buffer) => {
          if (rejected) {
            return;
          }
          if (length < 0) {
            head += chunk.toString('latin1');
            const end = head.indexOf('\r\n\r\n');
            if (end === -1) {
              return;
            }
            length = Number(/content-length: (\d+)/i.exec(head)?.[1] ?? 0);
            read = head.length - end - 4;
          } else {
            read += chunk.length;
          }
          if (length > 1000) {
            rejected = true;
            socket.pause();
            const body = JSON.stringify({ type: 'about:blank', title: 'Payload Too Large', status: 413 });
            socket.write(
              `HTTP/1.1 413 Payload Too Large\r\ncontent-type: application/problem+json\r\ncontent-length: ${body.length}\r\n\r\n${body}`,
            );
            setTimeout(() => socket.end(), halfCloseAfterMs);
            setTimeout(() => socket.destroy(), closeAfterMs);
          } else if (read >= length) {
            const body = JSON.stringify({ run: { id: 'r1', workflow: 'w' }, created: true });
            socket.write(
              `HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: ${body.length}\r\n\r\n${body}`,
            );
            head = '';
            length = -1;
          }
        });
      });
      await new Promise<void>((resolve) => raw.listen(0, '127.0.0.1', resolve));
      raw.unref();
      return { url: `http://127.0.0.1:${(raw.address() as AddressInfo).port}`, close: () => raw.close() };
    }

    it('does not crash the process when the rest of the body cannot be written', async () => {
      const raw = await rejectingServer(0, 20);
      try {
        const client = new Client({ baseUrl: raw.url });
        const err = await client.start('w', 'x'.repeat(20_000_000)).catch((e: unknown) => e);
        expect(err).toBeInstanceOf(ApiError);
        expect(err).toMatchObject({ status: 413 });
        // A late write error on the socket must not surface as an uncaught exception.
        await new Promise((resolve) => setTimeout(resolve, 200));
        await expect(client.start('w', 'small')).resolves.toMatchObject({ id: 'r1' });
      } finally {
        raw.close();
      }
    });

    it('does not reuse the connection for the next request', async () => {
      const raw = await rejectingServer(200, 200);
      try {
        const client = new Client({ baseUrl: raw.url });
        await expect(client.start('w', 'x'.repeat(100_000))).rejects.toMatchObject({ status: 413 });
        // Sent at once, while the server has not closed the rejected connection yet.
        await expect(client.start('w', 'small')).resolves.toMatchObject({ id: 'r1' });
      } finally {
        raw.close();
      }
    });
  });

  describe('a connection that the server closes before the request could be written', () => {
    /**
     * A raw server that answers GET requests (keep-alive) and hands out its
     * end of each connection, so that a test can make the server answer and
     * close a connection at a chosen moment.
     */
    async function keepAliveServer(): Promise<{ url: string; sockets: net.Socket[]; close: () => void }> {
      const sockets: net.Socket[] = [];
      const raw = net.createServer((socket) => {
        sockets.push(socket);
        socket.on('error', () => {});
        let head = '';
        socket.on('data', (chunk: Buffer) => {
          head += chunk.toString('latin1');
          if (head.startsWith('GET') && head.includes('\r\n\r\n')) {
            head = '';
            const body = JSON.stringify(stats);
            socket.write(
              `HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: ${body.length}\r\n\r\n${body}`,
            );
          }
        });
      });
      await new Promise<void>((resolve) => raw.listen(0, '127.0.0.1', resolve));
      raw.unref();
      return { url: `http://127.0.0.1:${(raw.address() as AddressInfo).port}`, sockets, close: () => raw.close() };
    }

    /**
     * Opens a keep-alive connection and starts a run with `input`. Once the
     * client has picked the idle connection for it, but before it has written
     * the request (and before it can read anything), the server sends
     * `response` on that connection and resets it: writing the request fails
     * (ECONNRESET) before the client has read what the server sent. (Node.js
     * looks for unread input when it picks an idle connection, and does not
     * use one that has any, so an earlier reset would not test this.) This is the order in which a real server's early 413
     * sometimes arrives: it answers once it has the headers and closes the
     * connection while the client is still writing a large body.
     */
    async function startOnResetConnection(response: string, input: unknown): Promise<unknown> {
      const raw = await keepAliveServer();
      try {
        const client = new Client({ baseUrl: raw.url });
        await client.stats();
        expect(raw.sockets).toHaveLength(1);
        const socket = raw.sockets[0] as net.Socket;
        const channel = 'http.client.request.created';
        const onRequest = (message: unknown): void => {
          diagnosticsChannel.unsubscribe(channel, onRequest);
          (message as { request: http.ClientRequest }).request.once('socket', () => {
            socket.write(response);
            socket.resetAndDestroy();
          });
        };
        diagnosticsChannel.subscribe(channel, onRequest);
        const outcome = await client.start('w', input).catch((e: unknown) => e);
        // The request went out on the connection that was reset.
        expect(raw.sockets).toHaveLength(1);
        return outcome;
      } finally {
        raw.close();
      }
    }

    it('returns the response that arrived before the connection was closed', async () => {
      const problem = JSON.stringify({ type: 'about:blank', title: 'Payload Too Large', status: 413 });
      const err = await startOnResetConnection(
        `HTTP/1.1 413 Payload Too Large\r\ncontent-type: application/problem+json\r\ncontent-length: ${problem.length}\r\n\r\n${problem}`,
        'x'.repeat(5_000_000),
      );
      expect(err).toBeInstanceOf(ApiError);
      expect(err).toMatchObject({ status: 413 });
    });

    it('fails with the write error when no response arrived', async () => {
      const err = await startOnResetConnection('', 'x');
      expect(err).toBeInstanceOf(ConnectionError);
      expect((err as Error).message).toMatch(/write (ECONNRESET|EPIPE)/);
    });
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
