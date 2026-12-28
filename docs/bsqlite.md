# Comparing bsqlite with bundled SQLite

**English** · [日本語](bsqlite.ja.md) · [Per-trial measurements](../verification/bsqlite-results.json)

> The current branch uses schema 1002. See [the second tuning pass](bsqlite-performance.md) for the latest measurements and reproduction steps.

**Bundled SQLite completed more workflows and used about half as much peak memory on this workload.** The `experiment/bsqlite` branch runs the storage engine in Blood and recovers saved steps after a process crash. Use a new database path. Published binaries and images still use bundled SQLite.

## Single-step workflow results

| HTTP clients | Engine | Median runs/s (min–max) | Median latency | p95 | Peak RSS | Server CPU time |
|---:|---|---:|---:|---:|---:|---:|
| 1 | SQLite 3.53.2 | 865 (752–958) | 1.01 ms | 2.12 ms | 8.9 MiB | 0.40 s |
| 1 | bsqlite | 522 (375–619) | 1.81 ms | 2.50 ms | 18.2 MiB | 0.81 s |
| 4 | SQLite 3.53.2 | 1,549 (1,459–1,630) | 2.47 ms | 3.65 ms | 9.6 MiB | 0.38 s |
| 4 | bsqlite | 713 (544–747) | 2.83 ms | 19.05 ms | 20.6 MiB | 0.94 s |

Each column reports the median of six trial values. Within each trial the p95 is the 950th fastest of 1,000 runs. CPU time and peak RSS cover the whole server process, including startup, warmup and shutdown.

Throughput with bsqlite reached 60% of the baseline with one client and 46% with four. With four clients the difference in median latency was only 0.35 ms, while p95 increased by a factor of 5.2. The executable grew from 4.92 to 8.21 MiB.

A separate diagnostic pass used macOS `sample` and per-request timings over 4,000 runs per engine with four clients. Both profiles frequently showed lock waits and `fcntl`. Slow requests in the port occurred on reads and writes. The data does not identify a single cause. A follow-up could measure WAL sync and reader wait time separately.

## Method

The test machine was an Apple M3 with eight cores and 24 GiB of memory running macOS 27.2. We used Python 3.13.5 and Blood 0.0.23. Both [the baseline](https://github.com/upamune/chibitempo/commit/9b0e128) and [the port](https://github.com/upamune/chibitempo/commit/3561728) used `blood build`.

1. Start each trial with a fresh local database, `--synchronous full`, WAL, two readers, a 4,096 KiB page cache setting and up to 192 cached statements per connection. Alternate which server runs first.
2. Use a separate queue per client. Warm up with ten runs per client, then time 1,000 runs in total. Each client finishes a run before starting another.
3. Send five loopback HTTP requests per run to create, poll, save a step, finish and read the result. Check the leased run, input, output, attempt and completion counts.
4. After shutdown, use Python's SQLite 3.50.1 to check `integrity_check`, `foreign_key_check`, saved inputs and outputs, and event counts. All 24,000 timed workflows succeeded.

This is a short end-to-end measurement with the clients on the same machine. The numbers include HTTP, group commit, SQL rewrites and the port's in-memory result buffers. Linux performance, large histories, long-running loads and power loss remain untested here.

## Recovery and scope

- Each server passed three independent crash trials. After saving a step, scheduling a sleep and receiving the suspend response, the harness killed the server with `SIGKILL`. A replacement worker picked up the original run after restart and completed it with the saved result. The original step still had one attempt.
- The port passed 308 Blood tests, 66 TypeScript SDK end-to-end tests, five Blood SDK unit tests and seven consumer tests. It also replayed 132 recovery traces covering 3,271 states checked against Lean and Quint. The Linux-specific thread count and `/dev/full` checks do not run on macOS.
- `package.lock` pins `pkg/bsqlite` from Blood 0.0.23. The port removes the C SQLite code and its FFI. The server still calls operating system functions through FFI.
- The branch initializes schema 1001 on fresh databases. It omits legacy migrations, `backup`, `restore`, memory mapping, incremental vacuum and `PRAGMA optimize`. Tests for the old migrations, snapshot tools and query plans are retired here. New tests check refusal of older schemas and unsupported commands. Retention still deletes expired runs.
- Cancellation traverses descendants breadth first. Timer order and retry sequence numbers are calculated in the writer transaction.

## Reproduce

Run at the root of this branch with Blood 0.0.23 and Python 3. No existing database or running service is needed.

```sh
base=$(mktemp -d)
git archive 9b0e128 | tar -x -C "$base"
port=$(mktemp -d)
git archive 6ebb342 | tar -x -C "$port"
make -C "$base" build
make -C "$port" build
python3 "$port/scripts/bench-storage.py" \
  --sqlite "$base/build/chibitempo" --bsqlite "$port/build/chibitempo" \
  --runs 1000 --warmup 10 --lanes 1 4 --repeat 6 --recovery 3 \
  --out "$base/results.json"
```
