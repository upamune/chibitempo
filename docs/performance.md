# Performance

**English** · [日本語](performance.ja.md) · [Documentation](README.md)

> This page covers the released server. This branch requires a fresh database and disables `backup` and `restore`. See [the bsqlite comparison](bsqlite.md).

These measurements used a release build on a Linux x86_64 cloud VM with four vCPUs and a local
SSD (about 0.25 ms per `fsync`). Clients shared the same CPU as the server. The server-only
benchmark starts a run over HTTP, leases it, records five steps, and completes it. The SDK
benchmark uses one TypeScript worker process with concurrency 64.

| Workload | SQLite sync mode | Runs/s | Steps/s |
|---|---|---:|---:|
| HTTP, 8 concurrent clients | `full` (default) | 630–750 | 3,100–3,800 |
| HTTP, 8 concurrent clients | `normal` | 970–1,140 | 4,900–5,700 |
| HTTP, 64 concurrent clients | `full` | 1,160–1,430 | 5,800–7,100 |
| HTTP, 64 concurrent clients | `normal` | 1,640–1,770 | 8,200–8,900 |
| SDK, 2,000 runs of 3 steps | `full` | 1,060–1,170 | 3,200–3,500 |
| SDK, 500 runs of 20 steps | `full` | — | 5,100–5,600 |

Group commit averaged about four operations per transaction with eight clients and 40 with
64 clients. Each transaction required one `fsync`. See [how runs work](concepts.md#how-a-run-moves-through-the-system)
and the [durability settings](operations.md#configuration).

- Server RSS was about 6–8 MB idle and peaked near 17 MB under this load. Each long-poll
  connection added about 90 KiB.
- The compressed Docker image was about 3.4 MB. The binary was about 5.5 MB, or 6.9 MB
  statically linked, including the CLI, MCP server, and HTTPS support.

The ranges reflect repeated measurements. VM contention can shift results by another 30%
between days. The difference between the static and `make build` binaries fell within that
variation. For small deployments, the time spent running the job itself usually dominates.

## Reproduce the benchmarks

Use [stress_tests.blood](../tests/stress_tests.blood) for HTTP and
[throughput.ts](../sdk/typescript/bench/throughput.ts) for the SDK. Set `BENCH_WORKERS=64` to
increase HTTP concurrency. The SDK benchmark accepts `RUNS`, `STEPS`, and `CONCURRENCY`.

```sh
make build
BENCH_RUNS=2000 CHIBITEMPO_BIN=$PWD/build/chibitempo blood test tests/stress_tests.blood -k benchmark --show-output
./build/chibitempo serve --db /tmp/bench.db &
cd sdk/typescript && npm run bench
```
