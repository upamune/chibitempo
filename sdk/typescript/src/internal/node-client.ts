import type { Client as GeneratedClient, RequestOptions } from '../gen/client/index.js';
import type { NodeHttp } from './node-fetch.js';

/** What a call through {@link createNodeClient} keeps of an error response. */
interface ErrorResponse {
  readonly ok: boolean;
  readonly status: number;
  readonly headers: { get(name: string): string | null };
}

type Result = { data: unknown; error: undefined } | { data: undefined; error: unknown; response?: ErrorResponse };

/**
 * A client for the generated SDK that skips the Fetch API: the generated one
 * makes a `Request`, a `Response`, their `Headers` and streams for every call,
 * which costs more than the request itself. For a worker, whose every step is
 * a request, that would be most of its CPU time.
 *
 * It is only for the SDK's own calls ({@link Transport}): JSON bodies in, JSON
 * (or nothing) out, and of the response only what the transport looks at.
 *
 * @param client The generated client: builds the URLs, and holds the headers.
 */
export function createNodeClient(
  client: GeneratedClient,
  connections: NodeHttp,
  token: string | undefined,
): GeneratedClient {
  const config = client.getConfig();
  const baseUrl = config.baseUrl as string;
  const base = new URL(baseUrl);
  const server = {
    protocol: base.protocol,
    // As in `urlToHttpOptions`: without the brackets of an IPv6 address.
    hostname: base.hostname.replace(/^\[(.*)\]$/, '$1'),
    ...(base.port === '' ? {} : { port: Number(base.port) }),
  };
  const prefix = base.pathname.replace(/\/+$/, '');
  const common = new Headers(config.headers as Headers);
  common.delete('content-type');
  if (token && !common.has('authorization')) {
    common.set('authorization', `Bearer ${token}`);
  }
  const withoutBody = Object.fromEntries(common);
  const withBody = { ...withoutBody, 'content-type': 'application/json' };

  const call = async (method: string, options: RequestOptions): Promise<Result> => {
    const body = options.body === undefined ? undefined : JSON.stringify(options.body);
    let response: ErrorResponse | undefined;
    try {
      const raw = await connections.send(
        { ...server, path: prefix + client.buildUrl(options).slice(baseUrl.length) },
        { method, headers: body === undefined ? withoutBody : withBody, body, signal: options.signal ?? undefined },
      );
      const { status, rawHeaders } = raw;
      const text = raw.body.toString();
      if (status >= 200 && status < 300) {
        response = { ok: true, status, headers: { get: (name) => header(rawHeaders, name) } };
        // Not JSON: something between here and the server answered.
        const isText = header(rawHeaders, 'content-type')?.startsWith('text/') ?? false;
        return { data: text === '' ? {} : isText ? text : JSON.parse(text), error: undefined };
      }
      response = { ok: false, status, headers: { get: (name) => header(rawHeaders, name) } };
      let error: unknown = text;
      try {
        error = JSON.parse(text);
      } catch {
        // The text says what there is to say.
      }
      return { data: undefined, error: error || {}, response };
    } catch (err) {
      return { data: undefined, error: err || {}, ...(response ? { response } : {}) };
    }
  };
  const method = (name: string) => (options: RequestOptions) => call(name, options);
  return {
    ...client,
    get: method('GET'),
    post: method('POST'),
    put: method('PUT'),
    delete: method('DELETE'),
  } as unknown as GeneratedClient;
}

/** The first value of a header (`name` in lower case). */
function header(rawHeaders: readonly string[], name: string): string | null {
  for (let i = 0; i + 1 < rawHeaders.length; i += 2) {
    if (rawHeaders[i]?.toLowerCase() === name) {
      return rawHeaders[i + 1] as string;
    }
  }
  return null;
}
