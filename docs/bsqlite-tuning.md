# Profiling and tuning the bsqlite port

**English** · [日本語](bsqlite-tuning.ja.md) · [Initial results and feature differences](bsqlite.md) · [Individual trials](../verification/bsqlite-tuning/trials.csv) · [SQL and sync timings](../verification/bsqlite-tuning/profile.json)

> The current branch uses schema 1002. See [the second tuning pass](bsqlite-performance.md) for the latest measurements and reproduction steps.

**The server used 38% less CPU time with one client and 35% less with four clients per 1,000 jobs.** Median job latency also fell in all six rounds at both concurrency levels. With four clients, throughput rose from 1,125 to 1,155 jobs/s, a small difference compared with the variation between trials. Median p95 latency got worse. SQLite handled 1,636 jobs/s under the same conditions.

## Where the time went

### Looking up one run triggered schema parsing

I built the original port with `blood build --symbols` and captured stacks with macOS `sample` under four clients. Of 117 samples in the lexer (`lex_at_inner`), 115 passed through `read_catalog_with_key`. After another connection commits, a bsqlite reader reloads table and index definitions in `refresh_session_state`. Preparing the query in advance still leaves this work on the read path.

[Single-run lookups](../src/engine/writer.blood) now reuse the writer connection only when idle, with no pending work. If the lock is unavailable or a transaction is open, the lookup uses the existing reader pool. A [regression test](../tests/writer_tests.blood) checks that a read during a group commit sees the prior state whether the cancellation eventually commits or rolls back.

- Before tuning, all 2,040 lookups used the reader pool. The median was 311.4 µs and the total was 658.81 ms.
- After tuning, 1,842 lookups (90%) used the idle writer with a median of 12.25 µs. The remaining 198 used the pool with a median of 393.15 µs. Combined time fell 82% to 118.34 ms.

### Looking for children slowed down as history grew

Finishing a run checks for children even when it has none. The median grew from 11.06 µs for the first 250 of 2,040 runs to 80.02 µs for the last 250. The [query](../src/engine/runs.blood) now includes the partial index predicate `parent_run_id IS NOT NULL` and specifies `INDEXED BY runs_parent`. Those medians fell to 4.21 µs and 4.00 µs. The overall median fell from 44.50 µs to 4.08 µs.

### WAL sync and commit can still stall

Of the stacks in `__fcntl`, 1,580 passed through `std.os.sync_ordered`. After tuning, the median journal sync took 136 µs, the longest took 67 ms and the longest `COMMIT` took 80 ms. Periodic commit spikes are consistent with WAL auto-checkpoints. How much they contribute to p95 variability remains open. The server still uses `--synchronous full`.

The SQL diagnostics used one separate four-client run per build with 2,000 jobs plus 40 warmups. Temporary instrumentation timed `Stmt.execute` from statement lookup through draining and resetting the statement, and `Fs.sync` in the journal. Elapsed times on different threads can overlap. Stack counts include waiting and do not measure CPU utilization.

## One-step job results

| HTTP clients | Engine | Median jobs/s (min–max) | Median latency | p95 | Server CPU time | Peak RSS |
|---:|---|---:|---:|---:|---:|---:|
| 1 | SQLite | 805 (762–995) | 0.99 ms | 3.15 ms | 0.402 s | 9.0 MiB |
| 1 | before | 567 (457–609) | 1.54 ms | 2.27 ms | 0.788 s | 18.3 MiB |
| 1 | after | 607 (586–615) | 1.20 ms | 2.44 ms | 0.491 s | 17.0 MiB |
| 4 | SQLite | 1,636 (1,504–1,981) | 2.28 ms | 3.61 ms | 0.375 s | 9.6 MiB |
| 4 | before | 1,125 (746–1,283) | 2.86 ms | 3.91 ms | 0.849 s | 20.3 MiB |
| 4 | after | 1,155 (871–1,361) | 2.60 ms | 4.64 ms | 0.551 s | 19.2 MiB |

Each column reports the median of six trial values. The original port did not reproduce the initial four-client result of 713 jobs/s and 19.05 ms p95. All changes above compare builds measured in the same session.

- **Larger inputs.** With an extra 16 KiB ASCII string in each input, step result and final output, four clients ran 300 jobs. CPU time fell from 0.494 s to 0.317 s and peak RSS from 41.1 MiB to 35.8 MiB. Throughput ranged from 239 to 810 jobs/s before and 249 to 810 after.
- **Page size stays at 4 KiB.** A separate comparison tried 2 KiB pages and raised the auto-checkpoint threshold from 4,000 to 8,000 pages. Single-client p95 increased from 2.37 ms for the original port to 4.65 ms. With 16 KiB payloads and four clients, throughput fell from 752 to 708 jobs/s. The CSV labels this comparison `experiment=2k`, where only `bsqlite` used smaller pages. The table above uses `experiment=4k` and `extra_bytes=0`.

## Method and reproduction

I measured SQLite 3.53.2 (`9b0e128`), the original port (`6ebb342`) and the tuned port (`37a089a`) in all six possible orders on an Apple M3 (8 cores, 24 GiB), macOS 27.2, Blood 0.0.23 and Python 3.13.5. The servers ran without diagnostic instrumentation.

1. Each trial used a fresh database with WAL, two readers, a 4 MiB page cache per connection and a 192-statement limit. Each client warmed up its own queue with 10 jobs before the 1,000 timed jobs across all clients. CPU time and peak RSS cover the entire server process, including startup and shutdown.
2. Each client created a run, polled, saved a step, completed the run and fetched the result over loopback HTTP. All 41,400 timed jobs across both payload sizes in the 4 KiB comparison succeeded. Python's SQLite checked integrity, foreign keys, results and event counts after shutdown.
3. In three additional trials per engine, the harness sent `SIGKILL` after saving a step and suspending the run. After restart, a replacement worker finished without repeating the saved step. The experiment did not test power loss, Linux or sustained production traffic.

Run the following from the branch root to repeat the 4 KiB comparison.

```sh
work=$(mktemp -d)
for revision in 9b0e128 6ebb342 37a089a; do
  mkdir "$work/$revision"
  git archive "$revision" | tar -x -C "$work/$revision"
  make -C "$work/$revision" build
done
compare_storage() {
  python3 scripts/bench-storage.py \
    --sqlite "$work/9b0e128/build/chibitempo" \
    --previous-bsqlite "$work/6ebb342/build/chibitempo" \
    --bsqlite "$work/37a089a/build/chibitempo" "$@"
}
compare_storage --out "$work/small.json"
compare_storage --payload-bytes 16384 --lanes 4 --runs 300 --recovery 0 \
  --out "$work/large.json"
```
