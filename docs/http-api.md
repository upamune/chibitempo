# HTTP API

**English** · [日本語](http-api.ja.md) · [Documentation](README.md)

The server exposes a JSON API under `/v1`. Browse the [local API reference](http://127.0.0.1:7777/docs)
or read the [OpenAPI 3.1 specification](../openapi.json), also served at `/openapi.json`.
This request starts a run on a local server with authentication disabled.

```sh
curl -sS -X POST http://127.0.0.1:7777/v1/runs \
  -H 'content-type: application/json' \
  -d '{"workflow":"send-report","input":{"userId":"u-1"}}'
```

## Endpoints

| Resource | Operations |
|---|---|
| Runs | `POST /v1/runs`, `GET /v1/runs`, `GET` or `DELETE /v1/runs/{id}` |
| Run details | `GET /v1/runs/{id}/summary`, `/steps`, `/events` |
| Run actions | `POST /v1/runs/{id}/cancel`, `/retry`, `/signals` |
| Wait | `GET /v1/runs/{id}/wait` for one run, `POST /v1/runs/wait` for several |
| Schedules | `GET /v1/schedules`, `PUT`, `GET` or `DELETE /v1/schedules/{id}`, `POST /v1/schedules/{id}/pause`, `/resume`, `/trigger` |
| Worker leases | `POST /v1/worker/poll`, `/heartbeat`, `/deregister` |
| Step results and waits | `POST /v1/runs/{id}/steps/{complete,fail,sleep,wait-signal,invoke}` |
| Worker run actions | `POST /v1/runs/{id}/{suspend,complete,fail,release}` |
| Server | `GET /v1/workers`, `GET /v1/stats` |
| Operations | `GET /healthz`, `/readyz`, `/metrics`, `/openapi.json`, `/docs`, `/`, and `/ui` |

Filter run lists with `?status=pending,running,suspended`. The summary omits input and output.
On the steps endpoint, `?after_seq=N` returns later commits in sequence order and
`?status=waiting,retrying` selects unfinished steps. An optional `{"reason":"..."}` on pause
appears as `paused_reason` until the schedule resumes.

## Request and response conventions

- Times are UTC RFC 3339 strings. Durations are integer milliseconds with an `_ms` suffix.
  The server stores arbitrary JSON in `input`, `output`, signal `payload`, and `metadata`.
- With authentication enabled, send `Authorization: Bearer <token>` to `/v1/*` and `/metrics`.
  Health checks, the specification, the API reference, and dashboard HTML remain public.
- Errors use RFC 9457 `application/problem+json` with `{type, title, status, detail, code}`.
  Branch on `code`, for example `lease_lost` or `idempotency_conflict`.
  See [error mapping](DESIGN.md#5-error-mapping) and [operation semantics](DESIGN.md#4-operations-engine-methods--http-endpoints).
- Long polls can end early with an empty response to free a connection. Poll again. The SDK handles this automatically.

## Limits and backpressure

Bodies of 64 KiB or more share `--max-inflight-body-bytes` (32 MiB by default). If no space opens
within 10 seconds, the server responds with 503 `unavailable` and `Retry-After: 1` and closes the
connection without processing the request. It drains up to `--max-body-bytes` for at most five seconds
so clients can read the response after sending. A larger or slower upload may see a connection reset.
Use an `idempotency_key` when retrying after a lost response.

The entire body must arrive within `--body-deadline` (60 seconds by default). A 408 `request_timeout`
that mentions this flag in `detail` indicates the total deadline. A 30-second pause can also cause a 408.

Below `--min-free-disk`, run starts, signals, and manual schedule triggers return
507 `insufficient_storage` with `Retry-After: 10`. Scheduled fires pause. Workers, cancellation,
and deletion remain available. See [Free disk space](operations.md#free-disk-space).

Large responses share a task budget (32 MiB by default). While full, `/v1/runs/wait` delays finished
runs but returns missing IDs immediately. Step listings wait for capacity.

## Implement a worker

Generate a client from OpenAPI. The [TypeScript client](../sdk/typescript/src/gen/) uses
[@hey-api/openapi-ts](https://heyapi.dev/). Follow the [execution model](DESIGN.md#3-execution-model-what-the-sdk-does)
and [worker protocol](DESIGN.md#42-worker-operations) when implementing another SDK.

- On `POST /v1/worker/poll`, each workflow can provide `default_timeout_ms` for runs started without
  `timeout_ms`. If an older server rejects the field with HTTP 400, retry without it.
- A 503 or 507 means the server did not process the request. Honor `Retry-After` on heartbeats and polls.
- The server enforces `--min-retry-delay` (one second by default). Consecutive lease expiries without
  progress delay redelivery and eventually fail the run with `LeaseExpiredRepeatedly` at
  `--max-lease-expiries`. Heartbeats alone do not count as progress. Inspect `lease_expiries` on the run
  and `consecutive` on `run.lease_expired` events.
- After two consecutive expiries, a worker can receive only one such run at a time. If a poll returns
  fewer than `max_tasks`, keep polling for free slots.
