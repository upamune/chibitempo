import http from 'node:http';
import https from 'node:https';
import type { Socket } from 'node:net';

/** Options of {@link createNodeFetch}. */
export interface NodeFetchOptions {
  /** Most connections open to the server at once; further requests queue. */
  readonly maxSockets: number;
  /**
   * An idle keep-alive connection is closed after this long. Must be shorter
   * than the server's idle timeout (15 s), so that a request is never sent on
   * a connection the server is closing at that moment.
   */
  readonly idleSocketMs: number;
}

/** Most connections one `Client` keeps open (the server's default limit is 256). */
export const DEFAULT_MAX_SOCKETS = 128;
/** See {@link NodeFetchOptions.idleSocketMs}. */
export const DEFAULT_IDLE_SOCKET_MS = 5_000;

/** Sockets that already have the listener of {@link guardSocket}. */
const guardedSockets = new WeakSet<object>();

/**
 * Gives a socket an `error` listener of its own. Node detaches a request's
 * listener when the socket goes back to the keep-alive pool, but a write
 * of that request can still fail afterwards (EPIPE when the server closed
 * the connection early): without a listener, that error would be thrown
 * as an uncaught exception and end the process. The request itself has
 * already been settled (or fails through its own listener).
 */
function guardSocket(socket: Socket): void {
  if (guardedSockets.has(socket)) {
    return;
  }
  guardedSockets.add(socket);
  socket.on('error', () => {});
}

/** Statuses whose responses have no body (`new Response` rejects one). */
const NULL_BODY_STATUSES: ReadonlySet<number> = new Set([204, 205, 304]);

/**
 * `true` when running on Node.js itself (not Bun or Deno, which implement
 * `node:http` on top of their own `fetch`).
 */
export function isNode(): boolean {
  const versions = globalThis.process?.versions as Record<string, string | undefined> | undefined;
  return typeof versions?.['node'] === 'string' && versions['bun'] === undefined && !('Deno' in globalThis);
}

/**
 * A minimal `fetch` over `node:http` / `node:https` with keep-alive agents,
 * used by `Client` on Node.js unless a `fetch` is passed.
 *
 * Node's built-in `fetch` (undici, WHATWG streams) costs about four times the
 * CPU per request, and much more short-lived memory, than `node:http`: for a
 * worker, whose every step is a request, that is most of its CPU time and
 * peak memory. This adapter covers exactly what the SDK needs: the request
 * method, headers, a buffered body and the abort signal, and a response whose
 * body has been read completely (a connection that breaks mid-body rejects,
 * like one that breaks earlier). It does not follow redirects, decompress
 * or use proxies.
 */
export function createNodeFetch(options: NodeFetchOptions): typeof fetch {
  const agentOptions = { keepAlive: true, maxSockets: options.maxSockets, timeout: options.idleSocketMs };
  const agents = { 'http:': new http.Agent(agentOptions), 'https:': new https.Agent(agentOptions) };
  return (async (input: Request | string | URL, init?: RequestInit): Promise<Response> => {
    const request = input instanceof Request && init === undefined ? input : new Request(input, init);
    const url = new URL(request.url);
    const agent = url.protocol === 'https:' ? agents['https:'] : url.protocol === 'http:' ? agents['http:'] : undefined;
    if (agent === undefined) {
      throw new TypeError(`fetch failed: unsupported protocol ${url.protocol}`);
    }
    const body = request.body === null ? undefined : Buffer.from(await request.arrayBuffer());
    request.signal.throwIfAborted();
    const headers: Record<string, string> = {};
    request.headers.forEach((value, name) => {
      headers[name] = value;
    });
    if (body !== undefined) {
      headers['content-length'] = String(body.byteLength);
    }
    return new Promise<Response>((resolve, reject) => {
      const fail = (err: unknown): void => {
        reject(request.signal.aborted ? request.signal.reason : new TypeError('fetch failed', { cause: err }));
      };
      const req = (url.protocol === 'https:' ? https : http).request(
        url,
        { method: request.method, headers, agent, signal: request.signal },
        (res) => {
          // A response that arrives before the request body was sent completely
          // (e.g. a 413 for a body over the server's limit), or that rejects the
          // body unread (413 / 408), leaves the connection unusable: the server
          // closes it without reading the rest of the body, often without
          // saying so (`Connection: close`). Do not hand such a connection back
          // to the pool, where the next request would be written onto it.
          if (!req.writableFinished || res.statusCode === 413 || res.statusCode === 408) {
            req.shouldKeepAlive = false;
          }
          const chunks: Buffer[] = [];
          res.on('data', (chunk: Buffer) => chunks.push(chunk));
          res.on('error', fail);
          res.on('close', () => {
            if (!res.complete) {
              fail(new Error('the connection closed before the response body was complete'));
            }
          });
          res.on('end', () => {
            const status = res.statusCode ?? 0;
            const responseHeaders = new Headers();
            for (let i = 0; i + 1 < res.rawHeaders.length; i += 2) {
              responseHeaders.append(res.rawHeaders[i] as string, res.rawHeaders[i + 1] as string);
            }
            try {
              resolve(
                new Response(NULL_BODY_STATUSES.has(status) ? null : Buffer.concat(chunks), {
                  status,
                  statusText: res.statusMessage ?? '',
                  headers: responseHeaders,
                }),
              );
            } catch (err) {
              fail(err);
            }
            if (!req.writableFinished) {
              // Stop sending the rest of a body nobody reads.
              req.destroy();
            }
          });
        },
      );
      req.on('error', fail);
      req.on('socket', guardSocket);
      req.end(body);
    });
  }) as typeof fetch;
}
