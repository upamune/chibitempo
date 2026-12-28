# Tuning chibitempo with an unchanged bsqlite

**English** · [日本語](bsqlite-performance.ja.md) · [All 108 trials](../verification/bsqlite-tuning/chibitempo.csv) · [First tuning pass](bsqlite-tuning.md) · [Initial port and feature differences](bsqlite.md)

**With four clients, throughput rose from 1,246 to 1,587 jobs/s and p95 latency fell from 5.53 to 3.20 ms.** Both improved over the previous port in every round. Bundled SQLite handled 1,537 jobs/s. Its range overlaps the tuned port's, so the two were comparable on this workload.

chibitempo uses bsqlite from Blood v0.0.23, WAL, 4 KiB pages, a 4,000-page auto-checkpoint threshold and `--synchronous full`. Use a fresh database. The new layout uses schema 1002 and rejects both schema 1001 and databases from the original SQLite server without migrating them.

## One-step jobs over HTTP

| Clients | Engine | Median jobs/s (min–max) | Median latency | p95 | Server CPU time | Peak RSS |
|---:|---|---:|---:|---:|---:|---:|
| 1 | SQLite | 849 (618–973) | 1.00 ms | 2.08 ms | 0.406 s | 9.0 MiB |
| 1 | Before | 700 (447–762) | 1.16 ms | 1.95 ms | 0.500 s | 17.0 MiB |
| 1 | After | 741 (506–783) | 1.15 ms | 1.41 ms | 0.492 s | 16.6 MiB |
| 4 | SQLite | 1,537 (1,484–1,806) | 2.47 ms | 3.74 ms | 1.363 s | 12.5 MiB |
| 4 | Before | 1,246 (1,111–1,329) | 2.34 ms | 5.53 ms | 1.897 s | 20.4 MiB |
| 4 | After | 1,587 (1,481–1,678) | 2.00 ms | 3.20 ms | 1.654 s | 19.4 MiB |
| 16 | SQLite | 2,972 (2,694–3,202) | 5.20 ms | 7.06 ms | 1.230 s | 13.6 MiB |
| 16 | Before | 1,834 (1,200–1,963) | 5.77 ms | 25.56 ms | 2.522 s | 25.0 MiB |
| 16 | After | 2,157 (1,510–2,473) | 5.08 ms | 18.22 ms | 1.447 s | 18.3 MiB |

Each column reports the median of six trial values. Each trial measured 1,000 jobs with one client or 4,000 jobs total with four or sixteen clients. CPU time and peak RSS cover the server's lifetime, including startup, warmup and shutdown.

- **One client** leaves no opportunity to group commits. Variation between trials was too large to establish a throughput gain.
- **Sixteen clients** used 43% less server CPU time and 27% less peak RSS. Median throughput increased 18% with substantial variation and reached 73% of SQLite's throughput. The port's p95 was still about 2.6 times SQLite's.
- **Larger payloads.** Four clients ran 300 jobs with an additional 16 KiB string in each input, step result and final output. Throughput rose from 783 to 897 jobs/s. Peak RSS fell from 35.7 to 25.3 MiB.
- **Busy background queue.** With 256 other jobs leased throughout the trial, four clients ran 600 jobs. Median latency fell from 2.85 to 2.10 ms. Throughput ranged from 604 to 1,242 jobs/s before and 628 to 1,676 after.
- **Combined load after the HTTP fix** (`0f5d4d5`). Sixteen clients ran 400 jobs with 16 KiB payloads while eight unrelated leases remained active. Peak RSS fell from 44.4 to 27.4 MiB and CPU time fell 26%. Throughput varied widely (1,019–1,423 jobs/s before and 955–1,312 after). The trial medians of 1,222 and 1,284 jobs/s do not establish a speedup.

## What changed

1. With up to eight connections, the [HTTP reactor](../src/http/reactor.blood) checks each remaining socket once without blocking after serving the ready peers. Writes already waiting can join the same transaction. With other peers connected, even a single response can overlap its sync with the next request. For four clients, about 16,162 write operations took 9,058 batches, down from about 11,287. Successful responses still wait for durability.
2. With more peers, the reactor serves ready single-run GETs on separate connections before starting writes. Requests on each connection stay in order. Once the batch has accumulated 16 KiB of responses, further reads go to worker threads. In a separate 16-client diagnostic run before reordering, 1,196 of 2,160 lookups used the reader pool, which can reload the schema. After reordering all 2,160 used the idle writer in that run. The pool remains available under contention.
3. The [claim path](../src/engine/worker.blood) skips loading steps and timers on a run's first lease. It also skips the load comparison when only one workflow has candidates. On subsequent leases it resolves due timers and reads the saved steps for replay.
4. The [schema](../src/migrations.blood) stores inputs and outputs in `WITHOUT ROWID` tables and removes the status column from the workflow index. A partial index by worker covers only running jobs with previous lease expiries.

## Reproduce the comparison

I measured bundled SQLite 3.53.2 (`9b0e128`), the previous port (`35ab968`) and the tuned build (`5a1c133`) in all six possible orders on an Apple M3 (8 cores, 24 GiB), macOS 27.2, Blood 0.0.23 and Python 3.13.5. A subsequent fix handles buffered HTTP pipeline data before a peer's write-side shutdown. Each benchmark client waits for its response before sending the next request.

Each trial used a fresh local database and 10 warmups per client. Each job made five loopback HTTP requests to create, poll, save a step, finish and fetch the result. All 185,400 timed jobs succeeded. Python's SQLite checked integrity, foreign keys, inputs, outputs and event counts. Each build also recovered from three `SIGKILL` tests. This run did not cover power loss, Linux or long-term production traffic.

```sh
work=$(mktemp -d)
for revision in 9b0e128 35ab968 5a1c133 0f5d4d5; do
  mkdir "$work/$revision"
  git archive "$revision" | tar -x -C "$work/$revision"
  make -C "$work/$revision" build
done
compare_storage() {
  python3 scripts/bench-storage.py \
    --sqlite "$work/9b0e128/build/chibitempo" \
    --previous-bsqlite "$work/35ab968/build/chibitempo" \
    --bsqlite "$work/5a1c133/build/chibitempo" "$@"
}
compare_storage --runs 4000 --lanes 4 16 --out "$work/parallel.json"
compare_storage --runs 1000 --lanes 1 --recovery 0 --out "$work/serial.json"
compare_storage --runs 300 --lanes 4 --recovery 0 --payload-bytes 16384 \
  --out "$work/payload.json"
compare_storage --runs 600 --lanes 4 --recovery 0 --held 256 \
  --out "$work/leases.json"
python3 scripts/bench-storage.py \
  --sqlite "$work/9b0e128/build/chibitempo" \
  --previous-bsqlite "$work/35ab968/build/chibitempo" \
  --bsqlite "$work/0f5d4d5/build/chibitempo" \
  --lanes 16 --runs 400 --recovery 0 --held 8 --payload-bytes 16384 \
  --out "$work/combined.json"
```
