import { createServer, type IncomingMessage } from 'node:http';
import type { AddressInfo } from 'node:net';
import type { FakeServer } from './fake-server.js';

/** A {@link FakeServer} reachable over HTTP. */
export interface HttpFake {
  /** Base URL (`http://127.0.0.1:<port>`). */
  readonly url: string;
  /** Request headers as received, per path (in order). */
  readonly headers: Array<{ readonly path: string; readonly headers: IncomingMessage['headers'] }>;
  /** Stops listening and closes all connections. */
  close(): Promise<void>;
}

/**
 * Serves `fake` over HTTP on a free local port, for code that reaches the
 * server without the client's `fetch`: a client without its own `fetch`
 * (Node.js requests), and the worker's heartbeat thread.
 */
export async function serveOverHttp(fake: FakeServer): Promise<HttpFake> {
  const headers: Array<{ path: string; headers: IncomingMessage['headers'] }> = [];
  const server = createServer((req, res) => {
    void (async () => {
      const chunks: Buffer[] = [];
      for await (const chunk of req) {
        chunks.push(chunk as Buffer);
      }
      headers.push({ path: new URL(req.url ?? '/', 'http://x').pathname, headers: req.headers });
      // A client that goes away aborts the request, like with a real server.
      const controller = new AbortController();
      res.once('close', () => controller.abort());
      const body = Buffer.concat(chunks);
      const requestHeaders = new Headers();
      for (const [name, value] of Object.entries(req.headers)) {
        if (typeof value === 'string') {
          requestHeaders.set(name, value);
        }
      }
      try {
        const response = await fake.fetch(
          new Request(`http://127.0.0.1${req.url ?? '/'}`, {
            method: req.method ?? 'GET',
            headers: requestHeaders,
            ...(body.length > 0 ? { body } : {}),
            signal: controller.signal,
          }),
        );
        const payload = Buffer.from(await response.arrayBuffer());
        res.writeHead(response.status, Object.fromEntries(response.headers));
        res.end(payload);
      } catch {
        res.destroy();
      }
    })();
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address() as AddressInfo;
  return {
    url: `http://127.0.0.1:${port}`,
    headers,
    close: () =>
      new Promise<void>((resolve) => {
        server.closeAllConnections();
        server.close(() => resolve());
      }),
  };
}
