/**
 * The generated low-level client of the Pulse HTTP API (`@upamune/pulse/api`):
 * one method per operation of the OpenAPI document, request / response types
 * with the server's snake_case field names, and the fetch client to configure
 * it with. Most applications use `Client` and `Worker` from `pulse`
 * instead; `new Client().api` is this SDK configured with the client's
 * server URL, token and fetch.
 *
 * Methods do not throw on HTTP errors: they resolve to `{ data, error, response }`.
 *
 * @example
 * import { PulseApi, createClient, createConfig } from '@upamune/pulse/api';
 *
 * const api = new PulseApi({
 *   client: createClient(createConfig({ baseUrl: 'http://127.0.0.1:7777', auth: process.env.TOKEN })),
 * });
 * const { data: stats, error } = await api.getStats();
 *
 * @packageDocumentation
 */

export type { Auth, Client, Config, RequestResult } from './gen/client/index.js';
export { createClient, createConfig } from './gen/client/index.js';
export * from './gen/index.js';
