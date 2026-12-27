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

/** Sockets already prepared by {@link guardSocket}. */
const guardedSockets = new WeakSet<object>();

/**
 * Write errors that mean the server closed the connection, possibly right
 * after answering: a server rejects a body it will not read (413 over its
 * limit) as soon as it has the headers, then closes the connection while the
 * body is still being sent.
 */
const CLOSED_BY_PEER: ReadonlySet<string | undefined> = new Set(['EPIPE', 'ECONNRESET']);

/**
 * How long a connection whose write failed with one of {@link CLOSED_BY_PEER}
 * stays open for the response that the server may have sent before closing
 * it. Once it has closed, all that remains is what already arrived, so the
 * connection normally ends on its own right away.
 */
const WRITE_FAILURE_GRACE_MS = 1_000;

/** The first write error of each connection that {@link guardSocket} kept open. */
const writeFailures = new WeakMap<Socket, Error>();

/**
 * Prepares a socket (once) for the connection being closed by the server
 * while a request body is still being written:
 *
 * - The response may already have arrived, but not been read yet, when the
 *   write fails. Node would destroy the socket on the write error, losing the
 *   response (the request then fails with EPIPE / ECONNRESET instead of, say,
 *   the server's 413). Such an error is recorded instead and the rest of the
 *   body dropped, so that the socket reads on: the request gets the response,
 *   or fails with the recorded error when the connection ends without one
 *   (or is still open after {@link WRITE_FAILURE_GRACE_MS}).
 * - An `error` listener of its own: Node detaches a request's listener when
 *   the socket goes back to the keep-alive pool, and without a listener an
 *   error would be thrown as an uncaught exception and end the process. The
 *   request itself has already been settled (or fails through its own
 *   listener).
 */
function guardSocket(socket: Socket): void {
  if (guardedSockets.has(socket)) {
    return;
  }
  guardedSockets.add(socket);
  socket.on('error', () => {});
  const keepReading =
    (callback: (err?: Error | null) => void) =>
    (err?: Error | null): void => {
      if (!err || !CLOSED_BY_PEER.has((err as NodeJS.ErrnoException).code)) {
        callback(err);
        return;
      }
      if (!writeFailures.has(socket)) {
        writeFailures.set(socket, err);
        const timer = setTimeout(() => socket.destroy(err), WRITE_FAILURE_GRACE_MS);
        timer.unref();
        socket.once('close', () => clearTimeout(timer));
      }
      callback();
    };
  const write = socket._write.bind(socket);
  socket._write = (chunk, encoding, callback) => write(chunk, encoding, keepReading(callback));
  const writev = socket._writev?.bind(socket);
  if (writev !== undefined) {
    socket._writev = (chunks, callback) => writev(chunks, keepReading(callback));
  }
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

/** A request for {@link NodeHttp.send}. */
export interface RawRequest {
  readonly method: string;
  readonly headers: Record<string, string>;
  readonly body: Uint8Array | string | undefined;
  readonly signal: AbortSignal | undefined;
}

/** A complete response. */
export interface RawResponse {
  readonly status: number;
  readonly statusText: string;
  /** Names and values in turn. */
  readonly rawHeaders: readonly string[];
  readonly body: Buffer;
}

/**
 * `node:http` / `node:https` with keep-alive agents: sends requests with a
 * buffered body and reads responses completely (a connection that breaks
 * mid-body rejects, like one that breaks earlier). It does not follow
 * redirects, decompress or use proxies.
 */
export class NodeHttp {
  private readonly agents: { readonly 'http:': http.Agent; readonly 'https:': https.Agent };

  constructor(options: NodeFetchOptions) {
    const agentOptions = { keepAlive: true, maxSockets: options.maxSockets, timeout: options.idleSocketMs };
    this.agents = { 'http:': new http.Agent(agentOptions), 'https:': new https.Agent(agentOptions) };
  }

  /**
   * @param target The URL, or its parts as `node:http` takes them.
   * @throws the reason of `signal` once it is aborted, a `TypeError` when no
   *   complete response was received.
   */
  send(target: URL | http.RequestOptions, request: RawRequest): Promise<RawResponse> {
    const { body, signal } = request;
    const secure = target.protocol === 'https:';
    if (!secure && target.protocol !== 'http:') {
      return Promise.reject(new TypeError(`fetch failed: unsupported protocol ${target.protocol}`));
    }
    if (signal?.aborted) {
      return Promise.reject(signal.reason);
    }
    const headers =
      body === undefined ? request.headers : { ...request.headers, 'content-length': String(Buffer.byteLength(body)) };
    return new Promise<RawResponse>((resolve, reject) => {
      let socket: Socket | undefined;
      /** The connection broke while the request was being written (see guardSocket). */
      const writeFailed = (): boolean => socket !== undefined && writeFailures.has(socket);
      const fail = (err: unknown): void => {
        // Without a response, a write error that guardSocket held back is
        // the reason, not how the connection ended afterwards.
        const cause = (socket && writeFailures.get(socket)) ?? err;
        reject(signal?.aborted ? signal.reason : new TypeError('fetch failed', { cause }));
      };
      const options = {
        method: request.method,
        headers,
        agent: this.agents[secure ? 'https:' : 'http:'],
        ...(signal ? { signal } : {}),
      };
      const onResponse = (res: http.IncomingMessage): void => {
        // A response that arrives before the request body was sent completely
        // (e.g. a 413 for a body over the server's limit), or that rejects the
        // body unread (413 / 408), leaves the connection unusable: the server
        // closes it without reading the rest of the body, often without
        // saying so (`Connection: close`). Do not hand such a connection back
        // to the pool, where the next request would be written onto it.
        if (!req.writableFinished || writeFailed() || res.statusCode === 413 || res.statusCode === 408) {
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
          resolve({
            status: res.statusCode ?? 0,
            statusText: res.statusMessage ?? '',
            rawHeaders: res.rawHeaders,
            body: chunks.length === 1 ? (chunks[0] as Buffer) : Buffer.concat(chunks),
          });
          if (!req.writableFinished || writeFailed()) {
            // Stop sending the rest of a body nobody reads, and close a
            // connection that the server has closed.
            req.destroy();
          }
        });
      };
      const { request: open } = secure ? https : http;
      const req =
        target instanceof URL ? open(target, options, onResponse) : open({ ...target, ...options }, onResponse);
      req.on('error', fail);
      req.on('socket', (s) => {
        socket = s;
        guardSocket(s);
      });
      req.end(body);
    });
  }
}

/**
 * A minimal `fetch` over {@link NodeHttp}, for the generated client on Node.js
 * unless a `fetch` is passed.
 *
 * Node's built-in `fetch` (undici, WHATWG streams) costs about four times the
 * CPU per request, and much more short-lived memory, than `node:http`. This
 * adapter covers exactly what the SDK needs: the request method, headers, a
 * buffered body and the abort signal.
 */
export function createNodeFetch(options: NodeFetchOptions | NodeHttp): typeof fetch {
  const connections = options instanceof NodeHttp ? options : new NodeHttp(options);
  return (async (input: Request | string | URL, init?: RequestInit): Promise<Response> => {
    const request = input instanceof Request && init === undefined ? input : new Request(input, init);
    const body = request.body === null ? undefined : Buffer.from(await request.arrayBuffer());
    const response = await connections.send(new URL(request.url), {
      method: request.method,
      headers: Object.fromEntries(request.headers),
      body,
      signal: request.signal,
    });
    const headers = new Headers();
    for (let i = 0; i + 1 < response.rawHeaders.length; i += 2) {
      headers.append(response.rawHeaders[i] as string, response.rawHeaders[i + 1] as string);
    }
    const { status, statusText } = response;
    try {
      return new Response(NULL_BODY_STATUSES.has(status) ? null : new Uint8Array(response.body), {
        status,
        statusText,
        headers,
      });
    } catch (err) {
      throw new TypeError('fetch failed', { cause: err });
    }
  }) as typeof fetch;
}
