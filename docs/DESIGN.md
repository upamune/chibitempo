# chibitempo — design

> This document records the design of the SQLite server in v0.1.1. For the current bsqlite storage engine, see [storage and upgrades](operations.md#retention-and-upgrades) and [implementation and benchmarks](bsqlite-performance.md).

chibitempo is a single-node durable execution engine in the spirit of Temporal,
sized for a hobby server: one static-ish binary, one SQLite file, a few MB of
RAM. Clients start **runs** of named **workflows**; **workers** (usually the
TypeScript SDK) long-poll for runs, execute the workflow function and
checkpoint every **step** through the HTTP API. A run interrupted by a crash,
deploy or reboot resumes from its last completed step. The same binary is
also a command line client and an MCP server for that API (§7).

This document is the implementation contract. `openapi.json` (written by
hand, embedded in the binary) is normative for shapes, and `src/model.blood`
holds the wire types; this document is normative for behaviour.

---------------------------------------------------------------------------

## 1. Architecture

```
               +---------------------------- chibitempo (Blood) --------------------------+
 clients  ---> | HTTP       --->  Engine  ---> writer (1 conn, group commit)         ---> | SQLite
 workers  ---> | (/v1/*)          |   ^   ---> reader pool (N read-only conns)        ---> | (WAL)
 browser  ---> | UI, /metrics     |   |                                                  |
               |                  v   |                                                  |
               |       notifiers (per queue / per run), timer loop, worker registry     |
               +---------------------------------------------------------------------------+
```

* **Language / runtime**: [Blood](https://github.com/anomalyco/blood), with
  SQLite's C amalgamation (`vendor/sqlite/`) called through its FFI. The
  server is synchronous: one thread owns all connections and answers the short
  requests (see "HTTP server"), a pool of threads that grows and shrinks with
  the need does what may have to wait (with a 512 KiB stack each, of which
  only what is touched takes memory), one syncs and sends, and one runs the timer loop. A failed assertion of the language (an index out of bounds, an
  integer overflow) ends the process, not just the request; the service
  manager restarts it, and nothing acknowledged is lost.
* **Single writer, group commit.** All mutations go through the only read-write
  connection, one job at a time. The thread that owns the connections runs the
  jobs of all requests that have arrived in one transaction, commits it, and
  only then sends their responses (`Engine.together`); a job of another
  thread leaves the transaction open for the callers already waiting for the
  connection, and the last of them (at most 256 jobs) commits for all: one
  `BEGIN IMMEDIATE … COMMIT`, each job but the first inside its own
  `SAVEPOINT` so one failing job cannot poison the others (the first is undone
  by rolling the transaction back: a savepoint copies every page changed
  within it). The most frequent jobs (claims, step results, the end of a run)
  check everything before their first write and go without a savepoint; should
  one fail after all once it has written (a full disk), the whole
  transaction is undone and every job in it receives the error. Every caller
  gets its result **only after COMMIT succeeded** and, with `--synchronous
  full`, the log has been synced (if either fails, every job in the batch
  receives the error). Under load this amortises `fsync` over many
  operations; idle latency is a single transaction.
* **Syncing next to the work** (`src/engine/journal.blood`). With
  `--synchronous full` SQLite would sync the write-ahead log within `COMMIT`,
  while nobody else can write. Instead the write connection runs with
  `synchronous = NORMAL`, and whoever is about to tell a client about a commit
  (its own, or one it may have read) first syncs the log itself. So the next
  transaction is under way meanwhile, and one sync covers all commits before
  it. If the log cannot be opened for that, `synchronous = FULL` stays.
* **Readers.** A small pool of read-only connections (`query_only=ON`) serves
  GET endpoints. WAL gives readers snapshot isolation and
  they never block the writer.
* **Notifications are in-memory**, state is not. After a commit, the engine
  wakes long-polls of the affected queue and `wait_run` waiters of the affected
  run. On restart nothing is lost because pollers always re-query the DB.

* **Cheap statements.** Statements are prepared once per connection. Hot
  paths avoid what makes SQLite set up a temporary table for each execution
  (`RETURNING`, recursive queries), and SQLite is built with
  `SQLITE_ENABLE_QPSG`: otherwise binding a new value for the column of a
  partial index parses the statement again.

### SQLite configuration (write connection; readers the same where applicable)

```
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL | NORMAL;     -- --synchronous, default FULL (then NORMAL, with syncs of our own: see above)
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
PRAGMA temp_store = MEMORY;
PRAGMA cache_size = -<cache_size_kib>;
PRAGMA mmap_size = <mmap_size_bytes>;
PRAGMA journal_size_limit = 67108864;   -- keep the WAL file bounded (64 MiB)
PRAGMA wal_autocheckpoint = 4000;       -- 16 MiB: fewer writes of the same pages than at 1000
PRAGMA auto_vacuum = INCREMENTAL;       -- only effective on a new DB, set before creating tables
```

Use `prepare_cached` for every statement (statement cache capacity ~64).
Run `PRAGMA optimize` on shutdown and every 6 hours. Return free pages to the
file system with `PRAGMA incremental_vacuum(1000)` jobs whenever the free list
exceeds `max(1024 pages, page_count / 16)` (see 4.3).

Migrations: `PRAGMA user_version` + ordered list of SQL scripts embedded in the
binary, applied in a transaction at startup.

---------------------------------------------------------------------------

## 2. Data model

All timestamps are `INTEGER` milliseconds since the Unix epoch (UTC). JSON
payloads are stored as `TEXT` exactly as received (validated JSON, never
re-serialised). IDs are UUIDv7 strings (lower-case, hyphenated); they sort
lexicographically in creation order, which the list endpoints rely on
(generate with `uuid::Uuid::now_v7()`, which is monotonic within the process).

```sql
CREATE TABLE runs (
  id               TEXT PRIMARY KEY,
  workflow         TEXT NOT NULL,
  queue            TEXT NOT NULL,
  status           TEXT NOT NULL,          -- pending|running|suspended|completed|failed|cancelled
                                           -- (input / output: see run_inputs / run_outputs)
  error            TEXT,                   -- ErrorInfo JSON or NULL
  metadata         TEXT,                   -- JSON or NULL
  idempotency_key  TEXT,
  parent_run_id    TEXT,
  parent_step_key  TEXT,
  schedule_id      TEXT,
  attempt          INTEGER NOT NULL DEFAULT 0,
  wake_at          INTEGER,                -- NOT NULL <=> claimable at/after this time
  wake_pending     INTEGER NOT NULL DEFAULT 0, -- something resolved while running; wake on suspend
  timeout_ms       INTEGER,
  deadline_at      INTEGER,                -- NULL once terminal
  lease_id         TEXT,
  lease_ms         INTEGER,
  lease_expires_at INTEGER,
  worker_id        TEXT,
  created_at       INTEGER NOT NULL,
  updated_at       INTEGER NOT NULL,
  started_at       INTEGER,
  completed_at     INTEGER,
  history_bytes    INTEGER NOT NULL DEFAULT 0, -- size of the step history, see below
  step_seq         INTEGER NOT NULL DEFAULT 0, -- last steps.seq handed out, see below
  lease_expiries   INTEGER NOT NULL DEFAULT 0  -- consecutive lease expiries without progress (4.3)
);
CREATE UNIQUE INDEX runs_idempotency ON runs(idempotency_key) WHERE idempotency_key IS NOT NULL;
CREATE INDEX runs_ready     ON runs(queue, wake_at)          WHERE wake_at IS NOT NULL;
CREATE INDEX runs_lease     ON runs(lease_expires_at)        WHERE status = 'running';
CREATE INDEX runs_deadline  ON runs(deadline_at)             WHERE deadline_at IS NOT NULL;
CREATE INDEX runs_status    ON runs(status, id);
CREATE INDEX runs_workflow  ON runs(workflow, id);
CREATE INDEX runs_parent    ON runs(parent_run_id)           WHERE parent_run_id IS NOT NULL;
CREATE INDEX runs_schedule  ON runs(schedule_id, id)         WHERE schedule_id IS NOT NULL;
CREATE INDEX runs_schedule_active ON runs(schedule_id, status)
  WHERE schedule_id IS NOT NULL AND status IN ('pending', 'running', 'suspended');
CREATE INDEX runs_finished  ON runs(completed_at)            WHERE completed_at IS NOT NULL;

-- The input is written once and read only with the full run. Keeping it out
-- of `runs` keeps the rows that every claim / suspend / lease extension
-- rewrites small: SQLite rewrites a whole record, overflow pages included,
-- whenever its size changes.
CREATE TABLE run_inputs (
  run_id TEXT PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE,
  input  TEXT NOT NULL
);

-- The output of a terminal run (a row only if it has one), for the same
-- reason and one more: reading any column stored after a large value walks
-- that value's overflow pages, so with `output` inside `runs` every summary
-- (`list_runs`, `get_run_summary`) of a run with a 4 MiB output read about
-- 1000 pages it does not return. No payload column other than the summary's
-- own `error` and `metadata` may live in `runs`.
CREATE TABLE run_outputs (
  run_id TEXT PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE,
  output TEXT NOT NULL
);

-- Runs per workflow and status, maintained by triggers on `runs` (insert,
-- status update, delete) in the same transaction, so statistics and gauges
-- never scan the runs table.
CREATE TABLE run_counts (
  workflow TEXT NOT NULL, status TEXT NOT NULL, n INTEGER NOT NULL,
  PRIMARY KEY (workflow, status)
) WITHOUT ROWID;

CREATE TABLE steps (
  id            INTEGER PRIMARY KEY,       -- creation order
  run_id        TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  key           TEXT NOT NULL,
  kind          TEXT NOT NULL,             -- run|sleep|signal|invoke
  status        TEXT NOT NULL,             -- completed|failed|retrying|waiting|timed_out
  attempts      INTEGER NOT NULL DEFAULT 0,
  output        TEXT,
  error         TEXT,
  wake_at       INTEGER,
  signal        TEXT,
  child_run_id  TEXT,
  created_at    INTEGER NOT NULL,
  updated_at    INTEGER NOT NULL,
  completed_at  INTEGER,
  seq           INTEGER,                   -- resolution order within the run; NULL while open
  UNIQUE (run_id, key)
);
CREATE INDEX steps_seq ON steps(run_id, seq) WHERE seq IS NOT NULL;  -- list_steps after_seq
-- runs.history_bytes = SUM(256 + len(key) + len(output) + len(error)) over the
-- run's steps: added by whoever inserts a step (in the update of the run that
-- also extends the lease and advances step_seq), maintained by a trigger on
-- updates of output / error; retry_run recomputes it after deleting steps.

CREATE TABLE signals (
  id               INTEGER PRIMARY KEY,
  run_id           TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  name             TEXT NOT NULL,
  payload          TEXT,
  idempotency_key  TEXT,
  consumed_by_step TEXT,                   -- NULL while buffered
  created_at       INTEGER NOT NULL,
  consumed_at      INTEGER
);
CREATE INDEX signals_buffered ON signals(run_id, name, id) WHERE consumed_by_step IS NULL;
CREATE UNIQUE INDEX signals_idempotency ON signals(run_id, idempotency_key) WHERE idempotency_key IS NOT NULL;

CREATE TABLE events (
  id        INTEGER PRIMARY KEY,
  run_id    TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  type      TEXT NOT NULL,
  step_key  TEXT,
  data      TEXT,
  at        INTEGER NOT NULL
);
CREATE INDEX events_run ON events(run_id, id);

CREATE TABLE schedules (
  id                 TEXT PRIMARY KEY,
  cron               TEXT NOT NULL,
  timezone           TEXT NOT NULL,
  workflow           TEXT NOT NULL,
  queue              TEXT NOT NULL,
  input              TEXT,
  timeout_ms         INTEGER,
  metadata           TEXT,
  overlap_policy     TEXT NOT NULL,        -- skip|allow
  catchup_window_ms  INTEGER NOT NULL,
  paused             INTEGER NOT NULL DEFAULT 0,
  next_fire_at       INTEGER,              -- NULL while paused
  last_fire_at       INTEGER,
  last_run_id        TEXT,
  created_at         INTEGER NOT NULL,
  updated_at         INTEGER NOT NULL,
  paused_reason      TEXT                  -- reason given to pause_schedule; NULL while active
);
CREATE INDEX schedules_due ON schedules(next_fire_at) WHERE next_fire_at IS NOT NULL;

-- Finished runs whose non-terminal descendants the timer loop still has to
-- cancel (a tree too large for one write job, see cancel_run and 4.3).
CREATE TABLE cascade_pending (
  root_id    TEXT PRIMARY KEY,
  reason     TEXT NOT NULL,                -- the descendants' cancellation reason
  created_at INTEGER NOT NULL
);
```

The schema may be refined by the implementer (extra columns / indexes) as
long as the invariants below hold.

### Run invariants

| status      | wake_at                         | lease_* / worker_id | completed_at | deadline_at        |
|-------------|---------------------------------|---------------------|--------------|--------------------|
| pending     | NOT NULL (may be in the future) | lease NULL          | NULL         | as configured      |
| running     | NULL                            | NOT NULL            | NULL         | as configured      |
| suspended   | NULL (wait forever) or NOT NULL | lease NULL          | NULL         | as configured      |
| completed / failed / cancelled | NULL         | lease NULL          | NOT NULL     | NULL               |

`worker_id` is kept after the lease ends (shows the last worker).
`wake_at IS NOT NULL` is *exactly* the set of claimable runs, which makes the
`runs_ready` partial index tiny and the claim query a single index range scan.

### Step semantics by kind

| kind     | statuses                               | meaning of `wake_at`          | `output`             |
|----------|----------------------------------------|-------------------------------|----------------------|
| `run`    | `retrying` → `completed` / `failed`    | next retry time (retrying)    | step return value    |
| `sleep`  | `waiting` → `completed`                | wake-up time                  | `null`               |
| `signal` | `waiting` → `completed` / `timed_out`  | timeout (NULL = none)         | signal payload       |
| `invoke` | `waiting` → `completed` / `failed`     | NULL                          | child output         |

A `run` step that succeeds on the first attempt is inserted directly as
`completed` (steps are only persisted when something durable happens; there
is no "started" record — this halves writes per step).

### Step resolution order (`seq`)

Every transition of a step to a final status (`completed`, `failed`,
`timed_out`) — by whichever operation: `complete_step`, `fail_step` without a
retry, an already due `sleep_step`, `wait_signal_step` consuming a buffered
signal, `send_signal` delivering to a waiting step, parent propagation of a
child run's outcome, or due timers resolved at claim — sets
`steps.seq = ++runs.step_seq` in the same transaction. `waiting` and
`retrying` steps have `seq = NULL`. So the resolved steps of a run are
numbered exactly `1..runs.step_seq`, without gaps or duplicates, in the order
in which they were resolved (the order of the commits). Unlike `completed_at`
this does not depend on the server clock (an NTP step or a manual change can
move it backwards) and has no ties. `retry_run` renumbers the steps it keeps
`1..n` in their existing order and sets `step_seq = n`. The API exposes it as
`Step.seq`; the SDK hands results to workflow code in this order (§3).

---------------------------------------------------------------------------

## 3. Execution model (what the SDK does)

A workflow is an async function `(ctx, input) => output`. On every lease the
worker **re-executes the function from the top**; `ctx.step(key, fn)` returns
the memoized result for keys already `completed` in `Task.steps`, so only new
work actually runs. Therefore:

* Workflow code outside steps must be deterministic with respect to the step
  keys it produces (same keys, same kinds, in any order). Side effects belong
  in steps.
* Steps execute **at least once** (a worker can crash after doing the work but
  before `completeStep` commits). Results are recorded **exactly once** (the
  first `completeStep` wins; later ones return the stored step).
* Reusing a key with a different kind is detected and rejected with
  `409 step_conflict`.

Step outcomes seen by the SDK when replaying `Task.steps`:

* `completed` → return `output` (for `signal`, the payload; for `invoke`, the child output).
* `failed` → throw `StepFailedError` (for `invoke`: `ChildRunFailedError`) — the
  workflow may catch it and compensate.
* `timed_out` (`signal`) → throw `SignalTimeoutError`.
* `retrying` with `wake_at <= Task.server_time` → execute the step again (attempt `attempts + 1`).
* `retrying` with a future `wake_at`, or `waiting` → the branch is **blocked**.

When the workflow function cannot make progress — no step function is
executing, no API call is in flight and at least one branch is blocked — the
SDK calls `suspendRun` and discards the execution. When the function returns
or throws, the SDK first waits until every operation still in flight has
finished (a step whose promise was never awaited still runs to its end and
its result — or its failed attempt — is recorded), then calls `completeRun` /
`failRun`. A signal wait or child run still blocked at that point is simply
abandoned (the run's children are cancelled by `complete_run` / `fail_run`).

When an execution is discarded (the run was cancelled, its lease was lost,
the worker shuts down, an unexpected server response), step functions still
running get an aborted `AbortSignal` but may take a while to return (a shell
command gets its kill grace period). The execution counts as finished — its
slot in the worker and in its workflow's `concurrency` is given to another
run, and a run leased to the worker again starts executing — only once they
have returned, or after the worker's `stepStopTimeoutMs` (default 15 s;
shell workflows raise it for their runs to `killGracePeriod` + 3 s). On
shutdown the run is released only then, and its lease is heartbeated
meanwhile: so that the same step is not started again, by this or another
worker, while the attempt it replaces is still running. (A step function
that outlives the bound, or a `ctx.step` `timeout` whose function ignores
its signal, can still overlap a retry; step functions must honour their
signal. When the worker stops with such step functions still running, it
logs them as an error, and, if a signal it handles asked for the stop,
exits the process 1 s after `run()` resolved: they would keep running
next to the next attempt otherwise, measured 42 s after a SIGTERM.)

Once a worker shuts down, its executions start no new steps: a step that
would start (a new one, or the due retry of one) is not started and its
branch waits. Steps already running finish and are recorded. When nothing
else is going on (the idle condition above) and such a branch exists, the
run is released (`releaseRun`) instead of suspended, so the next worker
starts that step at once. Sleeps, signal waits and child runs still suspend
the run as usual.

A step is not started on a lease that may have expired. Each execution
keeps the lease expiry the server last confirmed (the task's
`lease_expires_at`, then every heartbeat answer); once that has passed, or
is less than `min(1 s, lease / 10)` away (room for the clock of a worker on
another machine), the execution confirms the lease with a `heartbeat` for
its run before the step starts. If the server no longer accepts it (the
process was frozen, or its event loop blocked, past the lease, and the run
may be executing elsewhere by now), the execution is aborted instead. The
same holds for a task that arrives with such a lease (see §6, `Worker`).

Workflow code that awaits something other than a `ctx` operation (no
operation in flight, no branch blocked, no result waiting to be handed
over) neither progresses nor suspends: the run keeps its lease and its slot
until its timeout. The SDK warns once per execution when that has lasted
60 s ("awaiting outside ctx"); it does not abort the run.

A step whose output the server rejects with `413 payload_too_large` (the
request exceeds `--max-body-bytes`, or the output would grow the run's history
beyond `--max-history-bytes`, see `complete_step`) is failed at once, without
further attempts, since a retry would produce the same output: the SDK
records the attempt with `fail_step` (no retry delay) and throws
`StepFailedError` into the workflow with `info.name =
"StepOutputTooLargeError"`. Other outputs rejected as invalid (400) fail the
step the same way with the `ApiError`.

### Result order

Workflow code may start several operations at once and react to whichever
finishes first (`Promise.race`, or `Promise.all` over items whose follow-up
steps get automatic `#n` keys, which are assigned in call order). For such
code to take the same path on every execution, the SDK hands results to
workflow code one at a time in `seq` order (§2), not in call or response
order — on the first execution and on replays alike:

* Recorded results (from `Task.steps`) are released in `seq` order, one per
  macrotask, so workflow code can react to each (and issue the calls that
  follow from it) before the next one is released.
* A result of a call made in this execution carries the `seq` the server
  returned. As a run's `seq` numbers have no gaps, the SDK knows whether it has
  seen every step resolved before it. If so, the result is released at once.
  If not, a step resolved earlier is still unknown: its call's response has
  not arrived yet, or the server resolved it on its own (a signal was
  delivered, a child run finished) while the run was leased. Then the result
  is held back until every API call that was in flight when it arrived has
  finished, after which the SDK reads the steps resolved since the known
  prefix of `seq`s with one read-only `list_steps` (`after_seq` = the
  highest `seq` up to which every step is known). Blocked `signal` /
  `invoke` waits among them (a signal delivered, a child run finished — an
  `invoke` step resolves in the transaction that makes its child terminal)
  get their results, and waits that resolved earlier are released first,
  exactly as a replay will order them. Calls started after a result arrived
  always resolve later than it. The read is needed only when a wait is
  blocked or a recorded wait has not been reached yet (see below), and an
  unknown `seq` that a read at the time did not explain is not a reason to
  read again for later results until another wait is registered. Steps
  that a call of this execution resolved but whose response has not
  arrived are left alone: only that response releases their results.
* A recorded `signal` / `invoke` wait that workflow code has not reached
  yet but that the server resolved during this lease shows up in the same
  read: its result is kept for when the code reaches it (which no longer
  blocks), and its `seq` is known from then on, so later results are not
  held back behind it.

Guarantee: results reach workflow code in the same relative order on every
execution, independent of network timing and of the server clock. Limit: it
holds only if workflow code between two operations does not wait for timers
or I/O outside steps (the SDK releases the next result one macrotask after
the previous one).

---------------------------------------------------------------------------

## 4. Operations (Engine methods ⇄ HTTP endpoints)

Validation common to all operations (→ `400 invalid_request`):

* names (`workflow`, `queue`, signal `name`): 1–256 chars, no ASCII control chars.
* step `key`: 1–512 chars, no ASCII control chars.
* `idempotency_key`: 1–512 chars.
* schedule id: 1–128 chars of `[A-Za-z0-9._:-]`.
* `worker_id`: 1–256 chars.
* numeric ranges as documented in `openapi.json` (`limit`, `wait_ms`, `lease_ms`, …);
  negative `delay_ms` / `timeout_ms` are invalid.
* JSON payloads must be valid JSON (checked, then kept as the text it was); size is limited
  by the HTTP body limit (`--max-body-bytes`, default 4 MiB).
* A run's step history (`history_bytes`) is limited by `--max-history-bytes`
  (default 32 MiB): every claim loads the whole history and sends it to the
  worker, so without a limit one run could exhaust the server's memory — and
  do so again after every restart, since its lease expires and it is claimed
  again. See `complete_step` and `poll`. How many such histories are in
  memory at once is bounded server-wide by the task budget (`poll`, which
  also covers `list_steps` and `wait_runs`).

Every successful mutation writes the listed history events (table `events`)
in the same transaction and bumps the relevant `Metrics` counters. Every step
that becomes `completed`, `failed` or `timed_out` below also takes the run's
next `seq` in that transaction (§2).

`now` below is the server clock in ms at the start of the write job.

### 4.1 Client operations

**start_run** (`POST /v1/runs`)
1. Validate. `start_at` and `delay_ms` are mutually exclusive. `queue` defaults to `default`.
   Then, while the free disk space is below the watermark (§4.6) →
   `507 insufficient_storage`.
2. If `idempotency_key` is set and a run with that key exists → return it with
   `created: false` (no writes). Must be race-free: do the lookup inside the
   write job (the unique index is the final guard). Keys are global: if the
   existing run belongs to another workflow → `409 idempotency_conflict` with
   the existing run's id in the problem's `run_id` member (returning
   it would hand the caller a run of a different type while the requested
   run silently never starts).
3. Insert run: `status=pending`, `wake_at = start_at | now + delay_ms | now`
   (a past `start_at` means now), `deadline_at = wake_at + timeout_ms` if
   `timeout_ms`, `attempt=0`. Event `run.created` `{workflow, queue, wake_at}`.
4. After commit: notify the queue; notify the timer loop if a deadline was set.
   Metric `runs_created`.

**get_run / get_run_summary / list_runs / list_steps / list_events** —
reader pool. `get_run_summary` (`GET /v1/runs/{id}/summary`) returns the
`RunSummary` (the run without `input` / `output`, which can be large) for
cheap polling; 404 if missing. `list_runs`
is newest first (`ORDER BY id DESC`), `limit` default 50 (1–500), cursor = the
last returned id (opaque to clients; reject malformed cursors with 400),
`next_cursor` only when more rows exist (fetch `limit + 1`). Its filters
(`status`, `workflow`, `queue`, `schedule_id`, `parent_run_id`) combine with
AND; `status` takes one status or several separated by commas
(`status=pending,running,suspended`: the unfinished runs; OpenAPI `style:
form, explode: false`), every value must be a status (else 400), duplicates
are ignored and all six mean no filter. Several statuses are queried as one
`UNION ALL` arm per status merged in id order (each arm walks an index in id
order), not as `status IN (…)`, which would read and sort every matching run
for each page. `list_steps`
returns all steps ordered by `steps.id` (creation order; `seq` gives the
resolution order); with `after_seq` (≥ 0, else 400) only the steps with
`seq > after_seq`, ordered by `seq` (a range scan of `steps_seq`; open steps
have no `seq` and are left out), so a client that has seen the steps up to
some `seq` reads only what resolved since. `status` (comma-separated like
the runs' filter, every value a step status, else 400; duplicates ignored,
all five mean no filter) keeps only the steps in those statuses:
`status=waiting,retrying` gives the open steps, what a suspended run waits
for, without the outputs of the rest of its history (the CLI's `run
describe` and signal note use it). It applies together with `after_seq`
(then only `completed`, `failed`, `timed_out` can match, open steps having
no `seq`); the statuses are written into the statement as literals of the
enum. 404 if the run does not exist.
A step history can be as large as `--max-history-bytes`, so `list_steps`
reserves its size in the task budget (see `poll`) before loading anything:
the size is `history_bytes` (all steps) or the same sum over the steps the
filters select, computed from record headers without reading payloads. If the
budget has no room, the call waits for a release and tries again (503 once
shutdown begins); an empty list reserves nothing and never waits. The
reservation is held until the response has been serialized.

The dashboard's run page polls this way: it follows the run's events and,
when they show a change, reads the summary and the steps `after_seq`
(merged by key). It reads the whole run only when the page opens and when
the status or `completed_at` changes, and all steps only when the page
opens, on a forced refresh (the refresh button, an action, a return to
the tab) and after events of steps that start to wait or to retry (`waiting` /
`retrying` steps have no `seq`) or `run.retried` (which renumbers them).
`list_events` ascending by id, `after` exclusive, `limit` default 100 (1–1000),
`next_after` = last id when more rows exist; 404 if the run does not exist.

**cancel_run** (`POST /v1/runs/{id}/cancel`)
* not found → 404. Already `cancelled` → return it unchanged (idempotent).
  `completed` / `failed` → `409 invalid_state`.
* Otherwise: `status=cancelled`, `error = {name:"RunCancelled", message: reason ?? "cancelled"}`,
  `completed_at=now`, clear `wake_at`, lease fields, `deadline_at`. Event `run.cancelled` `{reason}`.
* Cascade: every non-terminal descendant (children of children …) is cancelled
  the same way (reason `"parent run cancelled"`), parents before children.
  A write job cancels at most 256 descendants itself, over all the runs it
  finishes (one cancel, or a timer batch of timeouts whose runs each have
  children). A larger tree is cancelled up to there, and its root is
  recorded in `cascade_pending` in the same transaction; the timer loop
  cancels the rest in bounded jobs (4.3). One job cancelling tens of thousands of runs held the single writer
  for tens of seconds (measured: 16,000 children, 23–45 s; the cost grows
  faster than the number of runs), stopping every client and worker; split
  this way the request returns in tens of milliseconds, the last of the
  16,000 is cancelled within 2 s and no other write waits more than about
  0.2 s (50,000 children: 9 s). So the
  cancellation of a large tree is not atomic: until the timer loop has
  finished (usually within seconds), some descendants are still active, can
  record steps and start children, which are then cancelled with them (a
  descendant that finishes on its own meanwhile cancels its own
  descendants as usual). The same applies to every cascade below (a run
  finishing, failing, timing out).
* Parent propagation (see 4.4) for every cancelled run that has a parent.
* A worker holding the lease learns about it via `heartbeat` (`ok: false`) or a
  `409 lease_lost` on its next call.

**retry_run** (`POST /v1/runs/{id}/retry`)
* Only `failed` or `cancelled` → else `409 invalid_state`.
* A child run (`parent_run_id` set) whose parent still exists → `409
  invalid_state` ("retry the parent run instead"): the parent's `invoke` step
  was resolved when the child finished, so the retried child's result would
  reach nobody and a later retry of the parent would start the work again.
  Child runs are retried through their parent (which re-invokes them); a
  child whose parent was deleted is an ordinary run.
* A run whose descendants are still being cancelled (`cascade_pending` has
  it) → `409 invalid_state`: the cancellation would reach the children the
  retried run starts. It clears within seconds.
* Delete steps with `status='failed'` (any kind) so they run again. Keep everything else;
  renumber the kept resolved steps' `seq` to `1..n` in their existing order and
  set `step_seq = n` (and recompute `history_bytes`).
* `status=pending`, `wake_at=now`, `lease_expiries = 0`, clear `output` (its `run_outputs` row), `error`, `completed_at`;
  `deadline_at = now + timeout_ms` if `timeout_ms`. Event `run.retried`. Notify queue.

**delete_run** — only terminal runs (`409 invalid_state` otherwise). Deletes
steps, signals and events (FK cascade).

**send_signal** (`POST /v1/runs/{id}/signals`)
* `507 insufficient_storage` while the free disk space is below the
  watermark (§4.6), before anything else is looked at.
* 404 if the run does not exist.
* If `idempotency_key` matches an existing signal of this run → return
  `{signal_id, delivered_to_step, duplicate: true}` (HTTP 200) without
  changes. This check comes before the state check below: a retry whose
  first attempt delivered the signal and let the run finish (the response
  was lost) must see that delivery, not a conflict. The key identifies that
  signal: if the stored one has another `name`, the request is not a retry
  but a different signal under a reused key → `409 idempotency_conflict`
  (the problem's detail names the key and both names; nothing is stored),
  as a run's key reused for another workflow is. With the same name and
  another payload it is a duplicate: the first payload wins.
* `409 invalid_state` if the run is terminal.
* Otherwise the signal is new (HTTP 202). Find the oldest step with
  `kind='signal' AND status='waiting' AND signal=name`.
  - found: insert the signal as consumed by that step, mark the step
    `completed` with `output = payload`, `completed_at=now`, and **wake the run** (4.4).
    Events `signal.received` `{name, delivered_to_step}` and `step.completed`.
  - not found: insert the signal as buffered. Event `signal.received` `{name}`.
* Metric `signals_received`.

**wait_run** (`GET /v1/runs/{id}/wait`) — subscribe to run changes *before*
reading the run; return immediately if terminal; otherwise wait until notified
that it became terminal or the timeout / shutdown elapses (or the HTTP
server asks the long-poll to yield, see "HTTP server"), then return the
current run (re-read). 404 if missing.

**wait_runs** (`POST /v1/runs/wait`) — one long-poll for many runs, so that a
client awaiting N runs holds one connection instead of N (each connection
costs server memory and counts against `--max-connections`).
* Validate: `run_ids` 1–1000 ids of 1–128 chars without control characters
  (duplicates are ignored); `timeout_ms` 0–60000, default 30000.
* Response `{runs, missing}`: every listed run that is terminal (full `Run`,
  with `output` / `error`) and every listed id that does not exist. Returns
  immediately when either list is non-empty; otherwise waits until at least
  one listed run becomes terminal or is deleted, the timeout elapses,
  shutdown begins or the HTTP server asks it to yield, and returns the lists
  as they are then (possibly both empty). After the first listed run
  finished (unless that was the only one), it keeps collecting further
  finished runs for 25 ms (at most until the timeout; shutdown and a yield
  request end it at once), so runs finishing in quick succession share one
  answer and the client's next request instead of costing a round trip
  each.
* Wake-ups: after every commit, the ids in the job's `finished_runs` effect
  (runs that became terminal or were deleted — the same effect that wakes
  `wait_run`) wake the waiters subscribed to them (`src/engine/hub.blood`). A
  waiter subscribes to all of its ids *before* its first read, so nothing is
  lost, and once woken reads all of them again. Runs that a waiter did not
  ask for never wake it.
* Reads go through the reader pool in jobs of at most 128 ids: one
  statement finds the missing and the terminal ones among them (`json_each`
  over the ids joined to `runs` by primary key) together with each terminal
  run's size (`octet_length` of its payloads, read from the record headers
  without reading the payloads), then the full run is loaded for each
  terminal one only after its size has been reserved (below): a run that
  does not fit is never loaded. A response carries at most ~16 MiB of run payloads
  (input, output, error, metadata; at least one run); terminal runs beyond
  that are left for the next call, which returns at once.
* **Budget**: the payloads (plus a fixed allowance per run) are reserved in
  the server-wide task budget (see `poll`) until the response has been
  serialized. A run that does not fit is left out, and so is every later
  terminal run of the call; the remaining chunks are still read for missing
  ids, which are reported at once. A response that could take no run
  because of that (and has no missing ids) is not sent: the call waits for
  the budget to release memory and reads those runs again (or answers
  empty at its timeout). So polls, `wait_runs` and `list_steps` together
  hold about `task_budget_bytes` of payloads at once.
* Poll, `wait_runs` and `list_steps` responses are serialized into a buffer sized from
  their reservation (+1/16) instead of one that starts small and doubles,
  which briefly holds both the old and the new buffer and can end up with
  twice the needed capacity until the response is sent.

### 4.2 Worker operations

**poll** (`POST /v1/worker/poll`)
1. Validate (`workflows` non-empty, unique names; `max_tasks` 1–100 default 1;
   `wait_ms` 0–60000 default 30000; `lease_ms` 1000–3600000 default config).
   Record the worker in the in-memory registry (`queue`, workflow names, last seen).
2. Loop until `deadline = now + wait_ms`:
   a. Register interest in the queue's notifier (`Notify::notified()` +
      `enable()`) **before** querying, so no wake-up is lost.
   b. Probe (reader): one `runs_ready` lookup per polled workflow. If nothing
      is claimable now, skip the claim and use the earliest future `wake_at`
      found. Every commit on a queue wakes all of its pollers, including
      those polling other workflows; the probe makes that a cheap read
      instead of a write transaction on the single writer each.
   c. Claim job (writer): select up to `max_tasks` runs
      `WHERE queue=? AND wake_at IS NOT NULL AND wake_at <= now AND workflow IN (...)`,
      honouring per-workflow `max_tasks` (one `runs_ready` range scan per
      workflow gives its oldest ready runs, `ORDER BY wake_at, id`). Across
      workflows the order is `--dispatch-order`:
      * `fair` (default): repeatedly take the oldest ready run of the
        workflow with the smallest *load*, ties broken by `(wake_at, id)`.
        A workflow's load is its number of `running` runs (all queues, from
        `run_counts`, a primary key lookup) plus the runs this poll already
        took of it. So within a workflow the order stays `(wake_at, id)`;
        a backlog of one workflow no longer holds up another one on the
        same queue (measured before: a run queued behind 5,000 runs of
        another workflow waited 24 s on a worker with 10 slots), since a
        worker whose slots are full polls one task at a time and each poll
        goes to the least busy workflow; and a workflow that is ready alone
        gets every slot. A workflow with many running runs may see its
        older runs wait behind newer runs of quieter workflows.
      * `fifo`: `ORDER BY wake_at, id` across all workflows (a global FIFO).

      **Suspects**: a run with `lease_expiries >= 2` (the worker processes
      holding it died twice in a row before it recorded anything; `>= 1`
      when `--max-lease-expiries` is 2) may be a poison run (4.3). A claim
      leases at most one suspect (the first in the order above; the others
      stay claimable), and none for a worker that holds a `running` one
      already (`runs_lease` scan by `worker_id`): for such a worker the
      `runs_ready` scans leave suspects out (`AND lease_expiries < n`, a
      table lookup per row, only then). Other runs go out as usual. Before,
      the next worker process claimed every run that the crashed one held
      at once, the poison run among them, and died again: a run that merely
      shared the process expired in lockstep with the poison run and failed
      with `LeaseExpiredRepeatedly` in the same round (3 out of 3 trials).
      Kept apart from the poison run once both are suspects, such a run
      makes progress, which resets its count, while the poison run keeps
      expiring on its own: with a single poison run, the other runs' counts
      stay at or below the suspect threshold, below the limit. The first
      expiry does not make a suspect, so an ordinary crash or a power loss
      is recovered from in parallel as before; in a crash loop, a worker
      runs one suspect at a time until it records progress. Progress that
      resets a count notifies the queue, so the worker's waiting poll can
      take the next suspect. A poll may therefore return fewer tasks than
      `max_tasks` while runs are ready.

      For each selected run:
      * `status=running`, `wake_at=NULL`, `wake_pending=0`, `attempt=attempt+1`,
        `lease_id = new UUID`, `lease_ms`, `lease_expires_at = now + lease_ms`,
        `worker_id`, `started_at = COALESCE(started_at, now)`.
      * **Default timeout**: if the poll's `PollWorkflow.default_timeout_ms`
        is set for the run's workflow (the SDK sends the workflow
        definition's `timeout`) and the run has no `timeout_ms` (it was
        started from the CLI, the web UI or the raw API; the runs the SDK
        starts itself, through `client.start`, `ctx.invoke` or its
        schedules, carry the definition's timeout already),
        `timeout_ms = default_timeout_ms` and `deadline_at = wake_at +
        default_timeout_ms` (capped at the largest timestamp), `wake_at`
        being the time the run became claimable: its start time
        (`created_at`, or the delayed start) on the first claim; after a
        retry or an earlier claim by a worker that did not send the field,
        the time it became claimable again. The timer loop then enforces it
        like any timeout (4.3), and the heartbeat and SDK stop the
        execution. A run's own `timeout_ms` is never replaced. Before
        leasing anything, a selected run for which `wake_at +
        default_timeout_ms <= now` (it waited in the queue longer than its
        timeout) is failed instead, exactly as the timer loop fails a run
        whose deadline passed (`timeout_ms` set, `RunTimedOut`, event
        `run.timed_out`, children cancelled), as a run started with that
        timeout would have been. `default_timeout_ms` must be a positive
        number of milliseconds (400 otherwise); servers before it reject
        the field (the request types have `deny_unknown_fields`), so
        clients send it only when set and drop it after a `400` naming it.
      * Resolve due timers of this run: `sleep` steps `waiting` with
        `wake_at <= now` → `completed`; `signal` steps `waiting` with
        `wake_at <= now` → `timed_out` (events `step.completed` / `step.timed_out`).
        They take their `seq` (and write their events) in `(wake_at, id)`
        order, the order in which they fell due.
      * Event `run.started` `{attempt, worker_id}`. Metric `runs_leased`.
      * Load the full run and all its steps → `Task` with `server_time = now`.
      * Before leasing anything, every selected run whose `history_bytes`
        exceeds `--max-history-bytes` is failed instead (`error.name =
        "HistoryLimitExceeded"`, event `run.failed`, children cancelled) and
        the queue is notified. Only then are the rest leased, skipping any
        that this just cancelled (a descendant of a failed run may be in the
        same selection, before or after it).
      * Stop leasing further runs once the tasks gathered so far carry 16 MiB
        of input and history (at least one task is always returned); the
        rest stays claimable for the next poll.
      * **Task budget**: before leasing a run, reserve its input and history
        bytes in a server-wide budget (`EngineConfig::task_budget_bytes`,
        32 MiB, shared with `wait_runs` and `list_steps` responses), released when the poll
        response has been serialized (or the claim is dropped). A run that does not fit is not leased and
        ends the claim; a run larger than the whole budget is leased only
        while nothing else is reserved. So after a restart, when every
        lease expires at once and every worker slot polls together, the
        server holds about 32 MiB of tasks (about three times that in memory
        while loading and serializing) instead of one full history per poll
        (measured: 6 concurrent polls of 27 MiB histories peaked at 142 MB
        instead of 283 MB).
      If nothing was claimable, the job instead returns the earliest future
      `wake_at` for this queue + workflows (or none), and whether the
      budget stopped it.
   d. Tasks found → return them. Otherwise wait for: the queue notification,
      the earliest `wake_at`, a release of the task budget (only when it
      stopped the claim), the deadline, or shutdown — whichever is first — and loop.
      A request from the HTTP server to yield (see "HTTP server") also ends
      the wait with an empty task list (never a claim in progress).
3. **Lost responses**: if the HTTP request is dropped (client disconnected)
   after runs were claimed but before the response is produced, those runs
   must be released again (status `pending`, `wake_at=now`, event
   `run.released` `{reason:"poll aborted"}`), which the thread that serves
   the poll does when it finds the client gone or cannot write the
   response.
4. During shutdown: return an empty task list immediately.
5. A poll that was in flight when its worker deregistered (see
   `deregister_worker`) returns an empty task list and leases nothing: the
   check runs before every probe and again inside the claim job, which the
   writer orders against the deregistration's release job (a claim
   committed first is released by it, one committed later sees the
   deregistration). Polls started after the deregistration are unaffected.
Metric `polls`.

**deregister_worker** (`POST /v1/worker/deregister`, `{worker_id}` →
`{released}`) — a worker that shuts down gracefully first releases the runs
it knows about, then aborts its polls and calls this. A poll it aborted may
already have leased runs whose response it never read; without this they
would stay `running` until their leases expire.
* Validate `worker_id`. Remember the deregistration (in memory, 2 minutes,
  at most 1024 workers) for step 5 of `poll`.
* Every run with `status = 'running' AND worker_id = ?` (scan of the
  `runs_lease` partial index, write jobs of 500 runs): `status=pending`,
  `wake_at=now`, `wake_pending=0`, lease fields cleared, `worker_id` kept.
  Event `run.released` `{reason:"worker deregistered"}`, notify the queue.
* Drop the worker from the registry. Return the released run ids.
* Worker ids must be unique per Worker instance (never shared by two Worker objects, even in one process): a second process using the
  same id would lose its leases. The SDK's default id
  (`<hostname>:<pid>:<random>`) is.

**Lease check** (all following operations take a `lease_id`): the run must exist
(else 404 `not_found`), be `running` and have the same `lease_id`
(else `409 lease_lost`). Note: an expired lease that has not been reaped yet is
still valid. A successful lease-authenticated call extends the lease to
`max(lease_expires_at, now + lease_ms)`. Every successful one except
`heartbeat` is progress: it sets `lease_expiries = 0` (4.3), in the same
job, so a call that fails leaves the count alone. Resetting a count above 0
notifies the run's queue (its worker may take a suspect now, 4.2 poll).

Leases fence writes, not execution: a run has at most one valid lease, so
only one attempt's results are recorded, but the server cannot stop code
that is already running. When a worker's lease expires while it cannot react
(it was frozen, or its event loop blocked — past `maxEventLoopBlockMs`
with the SDK's heartbeat thread, for about 2/3 of the lease without it —
or it was cut off from the server), or when it is killed while
processes that a step started keep running (outside a service manager that
kills them with it: processes that left the process group of a
`runShellCommand` command, whose guard stops the group, a command that
ignores SIGTERM until its `killGracePeriod`, or a child process a step
started directly), that step body can still be running while the run's
next lease runs the same step. A live worker learns of the loss from its
next heartbeat or lease-authenticated call and aborts the step (§3). Step
bodies are therefore at-least-once and may briefly overlap; the user
documentation says so and shows how to serialize a step (`flock`).

**heartbeat** — for each `LeaseRef`: if valid, extend and report
`ok: true, lease_expires_at`; otherwise `ok: false` with the run's status
(`null` if gone). Updates the worker registry (`active_leases` = number of
leases in the request). Batched in a single write job.

**complete_step** — lease check. Look up `(run_id, key)`:
* unless the step is already `completed`: if `history_bytes + 256 + len(key) +
  len(output)` exceeds `--max-history-bytes` → `413 payload_too_large` (the
  SDK then fails the step permanently, as `StepOutputTooLargeError`, §3).
* none → insert `kind=run, status=completed, attempts=1, output`.
* exists, kind ≠ `run` → `409 step_conflict`.
* `completed` → return it unchanged (idempotent; caller must use the stored output).
* `retrying` → `completed`, `attempts+1`, `output`, clear `error`/`wake_at`.
* `failed` → `409 invalid_state`.
Event `step.completed`. Metric `steps_completed`.

**fail_step** — lease check. `attempt` is the 1-based attempt being reported.
* existing step with kind ≠ `run` → `409 step_conflict`; `completed`/`failed` → `409 invalid_state`.
* if the existing `attempts >= attempt` → duplicate report, return the step unchanged.
* else `attempts = attempt`, `error`;
  with `retry_delay_ms`: `status=retrying`, `wake_at = now + max(retry_delay_ms,
  --min-retry-delay)`, event `step.retry_scheduled` `{attempt, error: {name,
  message}, wake_at}`, metric `steps_retried`;
  without: `status=failed`, `completed_at=now`, event `step.failed` `{attempt, error}`,
  metric `steps_failed`.
* The floor (`--min-retry-delay`, default 1 s, `0` disables it) keeps a step
  that fails at once with a zero delay and unlimited attempts from
  spinning: measured, 50 such runs made about 890 retries and 1,100
  fsyncs per second, 70 % of the server's CPU and 5 GB of history per hour,
  and they never finish, so retention never removes them. For the same
  reason the retry event keeps only the error's `name` and `message`, each
  cut to 1 KiB (on a UTF-8 character boundary); the step row keeps the last
  error whole (stack and data included), and `step.failed` carries it too.

**sleep_step** — lease check. Exactly one of `duration_ms` / `until`.
Existing step: kind ≠ `sleep` → `409 step_conflict`, else return it unchanged.
New: `wake = until | now + duration_ms`; if `wake <= now` insert `completed`
(immediately), else `waiting` with `wake_at = wake`. Event `step.sleeping` `{wake_at}`
(or `step.completed`).

**wait_signal_step** — lease check. Existing step: kind ≠ `signal` → 409, else
return it unchanged. New: if a buffered signal named `signal` exists (oldest
first), consume it (`consumed_by_step = key`) and insert the step `completed`
with `output = payload` (event `step.completed`); else insert `waiting` with
`signal`, `wake_at = now + timeout_ms` (NULL if no timeout) — event
`step.waiting_signal` `{signal, timeout_at}`.

**invoke_step** — lease check. Existing step: kind ≠ `invoke` → 409, else
return it. New: create the child run exactly like `start_run` (queue default
`default`, `parent_run_id`, `parent_step_key = key`, no idempotency key) and
insert the step `waiting` with `child_run_id`. Events `step.child_started`
`{child_run_id, workflow}` on the parent and `run.created` on the child.
Notify the child's queue.

**suspend_run** — lease check. Compute the wake-up time:
* `wake_pending = 1` → `now`.
* else the minimum `wake_at` over this run's steps with status `waiting` or
  `retrying` (NULL ones ignored).
* if there is no such timer and no `waiting` step without `wake_at`
  (signal / invoke waits) → `409 invalid_state` ("nothing to wait for").
Set `status=suspended`, `wake_at = computed` (possibly NULL = wait for an
external event), clear lease fields, `wake_pending=0`. Event `run.suspended`
`{wake_at}`. Notify the queue if `wake_at` is set.

**complete_run** / **fail_run** — lease check. Set terminal status, `output` /
`error`, `completed_at=now`, clear `wake_at`, lease fields and `deadline_at`.
Events `run.completed` / `run.failed`. Cancel non-terminal children
(reason `"parent run finished"`). Parent propagation (4.4). Notify run waiters.
Metrics.

**release_run** — lease check. `status=pending`, `wake_at = now + delay_ms`,
clear lease fields (keep `worker_id`). Event `run.released`. Notify the queue.

### 4.3 Timer loop (background task)

One thread sleeps until the earliest of: next lease expiry
(`MIN(lease_expires_at) WHERE status='running'`), next run deadline, next
schedule fire, a pending descendant cascade (due at once), next retention
sweep; capped at 30 s; also woken by an
in-memory wake-up whenever something may have moved one of these earlier
(new run with a timeout, schedule upserts / resumes, claims, a cascade
recorded in `cascade_pending`). It sleeps in slices of at most 1 s, looking
at the clock after each (no database access), so that a stall is noticed
however it falls between two passes (step 0). On wake-up it
processes, each in bounded batches (≤ 500 rows per write job):

0. **Lease grace after a stall**: if the loop wakes up more than 1 s later
   than it planned when it went to sleep (the server process or the
   whole machine was stopped or frozen: SIGSTOP, a VM pause, a cgroup
   freeze, swapping; or the wall clock jumped forward), the workers'
   heartbeats could not get through either, and the pass runs at once.
   An ordinary wake-up is late by milliseconds; a false alarm only delays
   reclaiming a dead worker's run by one lease. With the 1 s slices, a
   freeze longer than about 2 s is noticed wherever it starts. (Measured
   before, when only a pass was checked, against a 5 s threshold: a freeze
   that outlasted a lease by up to about 5 s went unnoticed, e.g. a 7 s
   SIGSTOP with 2.7 s of a 3 s lease left, or 30 s with 27 s of the
   default lease left, and the running step was thrown away.) Before
   anything is expired, every `running` run's lease is extended to `max(lease_expires_at, now +
   lease_ms)`, as a heartbeat would (jobs of 500 runs over `runs_lease`),
   and a warning is logged. The same extension runs once when the engine
   opens, before the first pass: leases that ran out while the server was
   down belong to workers that may well be alive, retrying their
   heartbeats. A live worker keeps its run (measured before: a 35 s outage
   or an 8 s freeze discarded all the work of the running steps, which
   started over), while the run of a worker that is really gone is
   reclaimed one lease period later than it would have been.
   `--no-lease-grace` turns both off (strict expiry, the earlier
   behaviour).
1. **Lease expiry**: `running` runs with `lease_expires_at <= now` → `pending`,
   lease cleared, `lease_expiries = n` (the previous value + 1), `wake_at =
   now` for `n = 1` (an ordinary crash recovery) and `now + min(5 s ·
   2^(n-2), 5 min)` after that (5 s, 10 s, 20 s, 40 s, …), event
   `run.lease_expired` `{worker_id, consecutive: n, wake_at}`, metric
   `leases_expired`, notify queue. `lease_expiries` counts the expiries
   since the last progress (every lease-authenticated call but a
   heartbeat resets it, 4.2; so do `retry_run` and finishing through the
   worker): a run that kills the worker executing it (memory, a native
   crash, `process.exit`) would otherwise be claimed and kill its worker
   forever, taking the other runs of that process down every time
   (measured: 21 crashes in 45 s, the step's own retry limit never
   applying, since the attempt never gets to report a failure). When `n`
   reaches `--max-lease-expiries` (default 5; `0`: never) the run fails
   instead of being re-queued: `error = {name:"LeaseExpiredRepeatedly",
   message:…}`, event `run.failed` `{error}` after the `run.lease_expired`
   (whose `wake_at` is then `null`), children cancelled, parent
   propagation, as any failure. The count is per run: a run sharing the
   crashing worker's process that records nothing between the crashes is
   counted as well (the server cannot tell who killed the process). From
   the second expiry in a row a run is a *suspect*, and polls keep
   suspects apart (4.2): the poison run goes on expiring on its own, while
   a run that only shared its process gets one of its own, makes progress
   and starts over, so it does not reach the limit along with the poison
   run. Together with the grace above, a restart or a freeze of the server does
   not count as an expiry of runs whose workers are alive.
2. **Run timeouts**: non-terminal runs with `deadline_at <= now` → `failed`
   with `error = {name:"RunTimedOut", message:"run exceeded its timeout of <timeout_ms> ms"}`,
   event `run.timed_out`, children cancelled, parent propagation, waiters
   notified, metric `runs_timed_out` (+ `runs_failed`).
3. **Descendant cascades** (`cascade_pending`, oldest first): one job takes
   a root, cancels up to 500 of its non-terminal descendants (parents
   first, reason as recorded, same events as an inline cascade) and deletes
   the row once none is left. At most 10 jobs per pass; with work left the
   next pass starts right away, so steps 0–2 and 4 still run between
   slices, and every job is small enough that other writes queue behind it
   for milliseconds, not seconds. The row is durable: after a crash the
   next process continues. Waiters and queues are notified after each job
   commits, as for any finish.
4. **Schedules**: see 4.5. While the free disk space is below the
   watermark (§4.6), due schedules are not fired: the pass looks at them
   again after the next sample (10 s) instead of every second.
5. **Housekeeping** (hourly):
   * Retention (if configured): delete terminal runs with
     `completed_at < now - retention` in batches of 100 (cascade), metric
     `runs_purged`.
   * Vacuum: while the free list holds more than `max(1024, page_count / 16)`
     pages, run `PRAGMA incremental_vacuum(1000)` jobs (stops when a job makes
     no progress, e.g. on a database created without incremental auto-vacuum).

   Housekeeping is bounded per pass (10 purge jobs, 10 vacuum jobs). When work
   is left (a backlog after retention was enabled or lowered, or after
   downtime), the next pass starts right away instead of in an hour, so the
   backlog is worked off quickly while steps 0–4 still run between every
   slice of it.

### 4.4 Waking runs and parent propagation

*Wake a run* (used by signals and child completion), depending on its status:
* `suspended` → `wake_at = now` (claimable), notify its queue.
* `running` → `wake_pending = 1` (its next `suspend_run` returns immediately).
* `pending` → nothing. Terminal → nothing.

*Parent propagation* when a run with `parent_run_id` becomes terminal:
update the parent's step `(parent_run_id, parent_step_key)` if it is still
`waiting` — `completed` with `output = child output`, or `failed` with
`error = {name:"ChildRunFailed" | "ChildRunCancelled", message:…, data:{child_run_id, error: <child error>}}`
(events `step.completed` / `step.failed` on the parent). The step is updated
even when the parent is already terminal (so a later `retry_run` of the parent
sees the failure and re-invokes); the parent is only *woken* if non-terminal.

### 4.5 Schedules

* **upsert_schedule**: validate id, cron (5 or 6 fields or `@macro`, parsed
  by `src/cron.blood`, seconds optional), timezone (an IANA name of the
  embedded tz database, default `UTC`),
  names, and that the first occurrence plus `timeout_ms` (the first run's
  deadline) is still a valid timestamp. Defaults: queue `default`, `overlap_policy=skip`,
  `catchup_window_ms=86400000`, `paused=false` for new schedules. On update,
  `paused: null` keeps the stored value. `next_fire_at` is recomputed from
  `now` if the schedule is new, `cron`/`timezone` changed, or it was
  unpaused; otherwise the stored value is kept (re-declaring an unchanged
  schedule on every worker start must not skip or duplicate fires). Paused
  schedules have `next_fire_at = NULL`. Returns `(schedule, created)`. Notify
  the timer loop. Accepted while the free disk space is below the
  watermark (§4.6): the schedule does not fire meanwhile, and workers
  declare their schedules before they poll, so refusing would keep a
  restarted worker from draining its runs.
* **pause / resume**: pause sets `paused=1, next_fire_at=NULL`; resume sets
  `paused=0`, `paused_reason=NULL` and `next_fire_at` = next occurrence after
  now (missed fires while paused are not caught up). Both idempotent. Pause
  takes an optional body `{reason}` (1–1024 chars, no control chars; 400
  otherwise), stored in `paused_reason`: a reason replaces the stored one,
  none keeps it (an active schedule has none). An upsert that leaves the
  schedule unpaused (`paused: false`) clears it as well.
* **Firing** (timer loop) for each schedule with `next_fire_at <= now`:
  1. `latest` = the most recent occurrence `<= now` (≥ `next_fire_at`).
  2. If `now - latest > max(catchup_window_ms, 60 s)` → skip (metric
     `schedule_skips`). The one-minute floor keeps ordinary timer latency
     (timer granularity, a busy writer) from being mistaken for downtime:
     `catchup_window_ms = 0` means "do not catch up after an outage", not
     "never fire".
  3. Else if `overlap_policy = skip` and the schedule has any non-terminal
     run (`schedule_id = id`, fired or triggered by hand; partial index
     `runs_schedule_active`) → skip (metric `schedule_skips`).
  4. Else start a run exactly like `start_run` with
     `idempotency_key = "schedule:<id>:<latest_ms>"`, `schedule_id = id`, the
     schedule's queue / input / timeout / metadata. Set `last_fire_at = latest`,
     `last_run_id`. Metric `schedule_fires`.
  5. `next_fire_at` = next occurrence strictly after `now`.
  All of it in one write job per schedule (so a crash cannot double-fire; the
  idempotency key guards the rest). If the occurrence's key is already used
  by a run of another workflow, or the run cannot be built from the stored
  definition (its deadline is out of range), the occurrence is skipped
  (logged, metric `schedule_skips`) rather than retried forever.
  While the free disk space is below the watermark (§4.6) nothing is fired:
  due schedules keep their `next_fire_at` and wait, as during an outage.
  Once there is room again, each fires the latest occurrence within its
  catch-up window (step 2), once; nothing is counted meanwhile.
* **Time zones / DST**: occurrences are computed in the schedule's zone. A
  local time skipped by a spring-forward transition fires once, at the end of
  the gap (`30 2 * * *` fires at 03:00 that day); a local time repeated by a
  fall-back transition fires once, at its first occurrence. Schedules that
  match every hour fire on every real hour, including both repeated ones.
* **trigger_schedule**: start a run now from the definition (no idempotency
  key, ignores paused / overlap); updates `last_run_id` only. Returns
  `StartRunResponse` (`created: true`). `507 insufficient_storage` while the
  free disk space is below the watermark (§4.6).
* **delete_schedule**: 404 if missing; runs already started keep their `schedule_id`.

### 4.6 System

* **Worker registry** (in memory): updated by `poll` and `heartbeat`; entries
  not seen for 5 minutes are dropped, and `deregister_worker` drops its
  worker at once. `list_workers` sorted by `worker_id`.
  Bounded to 4096 entries and ~4 MiB of ids, queues and workflow names; the
  least recently seen workers are forgotten first.
* **stats**: counts per status overall and per workflow (from `run_counts`,
  never a scan of `runs`), schedule count, worker count, version
  (`CARGO_PKG_VERSION`), uptime.
* **gauges**: run counts per status, workers, current number of waiting
  long-polls, DB and WAL file sizes, free space on the database's file
  system (`chibitempo_disk_free_bytes`, from the last sample; left out until
  there is one).
* **ready**: `SELECT 1` on a reader. `/readyz` answers `200 ok`, or `200
  degraded: <reason>` while the free disk space is below the watermark: the
  server must keep receiving heartbeats and the calls that free space, so a
  health check or proxy must not take it out of service for that.
* **Free disk space watermark** (`--min-free-disk`, default 256 MiB, `0`
  disables; `src/disk.blood`). SQLite needs free space for every write,
  including those that finish or remove work (heartbeats, completed steps,
  cancellations, the retention purge); on a full file system all of them
  fail. The timer loop samples `statvfs` of the database's directory (blocks
  available to unprivileged users) at startup and every 10 s on the
  blocking pool. While the last sample is below the watermark, operations
  that add work are refused with `507 insufficient_storage` and
  `Retry-After: 10`: `start_run`, `send_signal`, `trigger_schedule`, and
  the timer loop fires no schedules (§4.5). Child runs of `invoke_step` are
  part of running work and are not refused. Everything else goes on: polls,
  heartbeats, step and run completion, release, cancel, retry, delete,
  deregistration, schedule upsert (§4.5) / pause / resume / delete,
  retention. A failed sample is logged once and counts as unknown,
  which refuses nothing. Changes of state are logged (warning / info).

### 4.7 Shutdown

`initiate_shutdown()` flips a flag and wakes every poll / `wait_run` waiter;
they return immediately (empty tasks / current run). New polls return empty
immediately. `shutdown()` then stops the timer loop, lets the writer drain its
queue, runs `PRAGMA optimize`, and closes connections. Operations after
`shutdown()` fail with `EngineError::Unavailable`.

### 4.8 Database ownership, backup and restore

* While an engine is open it holds an advisory `flock` on the database file
  (independent of SQLite's own POSIX locks, released by `shutdown()` or when
  the process dies). A second server on the same file refuses to start.
* `chibitempo backup --db <db> <dest>` writes a consistent snapshot with
  `VACUUM INTO`; safe while the server runs. The destination is created
  first with mode `0600` and `O_EXCL` (the copy holds every payload; an
  existing file or symbolic link is refused, whatever the umask).
* `chibitempo restore --db <db> <backup>` (server stopped): checks the backup
  (`integrity_check`, known schema version), refuses a `<db>` that is a
  symbolic link, takes the database lock (refuses while a server holds it).
  If there is a database to replace: refuses when `<db>.pre-restore` (or its
  `-wal` / `-shm`) already exists (the copy kept by an earlier restore may
  be the only copy of the original data), and checkpoints it with
  `wal_checkpoint(TRUNCATE)`, refusing when another connection blocks that
  (a `sqlite3` shell, a running backup). Then it copies the backup into a
  new file next to the database (`O_EXCL`, never through a link; owner and
  mode of the file it replaces set on the open file, since restore runs as
  root in a directory the service user can write), keeps the old database as
  `<db>.pre-restore` (a WAL that could not be checkpointed, e.g. of a
  damaged database, is kept as `<db>.pre-restore-wal`), deletes `<db>-wal` /
  `<db>-shm`, and renames the copy into place. Copying a backup over the file
  by hand is unsafe: a `-wal` left by a crash is replayed onto the restored
  file and corrupts it, and a root-owned copy is not writable by the
  service's user.

---------------------------------------------------------------------------

## 5. Error mapping

| EngineError      | HTTP | `code`            |
|------------------|------|-------------------|
| InvalidRequest   | 400  | `invalid_request` |
| (auth)           | 401  | `unauthorized`    |
| (browser guard)  | 403  | `forbidden`       |
| NotFound         | 404  | `not_found`       |
| (wrong method)   | 405  | `method_not_allowed` |
| LeaseLost        | 409  | `lease_lost`      |
| InvalidState     | 409  | `invalid_state`   |
| StepConflict     | 409  | `step_conflict`   |
| IdempotencyConflict, SignalIdempotencyConflict | 409 | `idempotency_conflict` |
| (request body stalled 30 s, or incomplete after `--body-deadline`) | 408 | `request_timeout` |
| PayloadTooLarge / (body too large) | 413 | `payload_too_large` |
| Internal         | 500  | `internal`        |
| Unavailable / (request body budget full, 10 s) | 503 | `unavailable` |
| InsufficientStorage (free disk space below `--min-free-disk`) | 507 | `insufficient_storage` |

Bodies are RFC 9457 problems: `{type, title, status, detail, code}`. A 401
carries `WWW-Authenticate: Bearer realm="chibitempo"` (the `Bearer` scheme is
matched case-insensitively); a 405 carries `Allow`; a 408 carries
`Connection: close` (the request was not processed; clients retry it, unlike
a 400). A 503 from the request body budget carries `Retry-After: 1` and
`Connection: close` (its body is read and discarded first, see below); a
507 carries `Retry-After: 10`. Neither request was processed. The server's
request log reports 5xx responses at ERROR,
except 503 and 507, which are expected answers to conditions logged once
when they begin (a WARN when the disk runs low, for example): at DEBUG,
so that a client retrying them does not write an ERROR line per attempt
(measured before: about 90 in 21 s on a nearly full disk, into the
journal on that disk too). The OpenAPI document lists 401, 403,
500 and 503 on every operation, plus 400 wherever parameters or a body are
parsed and 408 and 413 wherever a body is. 507 is listed on the three
operations that can answer it.

### HTTP server

* One thread, the reactor (`src/http/reactor.blood`, epoll), accepts and
  owns the connections. Whatever has arrived when it looks is one round: it
  answers the short requests (writes with bodies below 64 KiB, and polls that
  find something at once) within one transaction, then sends the responses. If
  there are several, another thread (`src/http/post.blood`) syncs the
  transaction and sends them while the reactor is at the next round. So a
  request costs no switch between threads, and the busier the server is, the
  fewer commits each request takes. Requests that may take a while (long-polls
  that have to wait, reads, larger bodies, responses that the client does not
  read at once) are handed, with their connection, to a pool of threads
  (`src/http/crew.blood`), which grows as needed and whose threads end after
  10 s without work.
* Limits (`src/http/serve.blood`): a request head must arrive within 15 s of the connection becoming ready for one (this also
  closes idle keep-alive connections; handler time, e.g. long-polls, does not
  count), a request body may not stall for more than 30 s between chunks
  and must be complete within `--body-deadline` (default 60 s, `0`: no
  limit) of the request head, however steadily it trickles in (`408
  request_timeout`, whose detail names the limit that applied: "the request
  body did not arrive completely within --body-deadline (60 s)" or "the
  request body stopped arriving before it was complete"; otherwise a body sent a byte every few seconds holds
  its connection slot, and its body budget reservation, forever), a
  response may not make progress for 30 s
  because the client does not read it (the connection is closed: a client
  that pipelines requests, even unauthenticated ones, and never reads would
  otherwise hold its slot forever), a request head may take at most 32 KiB
  of buffer (`431`: unauthenticated clients could otherwise pin more on
  every connection), and at most `--max-connections`
  (default 256) connections are served at once.
  One connection accepted beyond that waits for a slot (the rest wait in the
  listen backlog); while one waits, every response is sent with
  `Connection: close`, so slots pass to waiting clients as requests finish
  instead of staying with keep-alive connections until they idle out. Idle
  keep-alive connections are deliberately not closed to make room: that
  races with the client reusing them and fails requests that are not safe
  to retry. Long-polls (`poll`, `wait_run`, `wait_runs`) would finish only at
  their timeout (up to 60 s), so for each connection that has to wait, one
  long-poll that is waiting is asked to yield: it answers at once as if it
  had timed out (no tasks / the current state) and its connection is closed.
  Otherwise heartbeats and step calls would queue behind long-polls holding
  every slot until leases expire. Clients treat such early answers like
  those of a shutting-down server and back off briefly before polling again.
  Shutdown stops accepting, closes idle connections, drains in-flight
  requests for up to 10 s, then closes the engine.
* **Request body budget** (`--max-inflight-body-bytes`, default 32 MiB,
  `0` disables; `src/http/serve.blood`). Bodies are buffered whole (up to
  `--max-body-bytes`) and a request keeps its body, the parsed copy, the
  write job and the response until the handler returns: measured, a 4 MiB
  `start_run` costs four to six times its size in RSS, and without the budget
  32 concurrent ones got the server OOM-killed under a 256 MiB memory limit
  (with it, the peak is about 160 MB). After authentication (so a request
  without a valid token reserves nothing) and before it reads the body, the
  server reserves the body's size from one semaphore in KiB permits: the
  `Content-Length` when it is at least 64 KiB, `--max-body-bytes` for a
  body of unknown length (`Transfer-Encoding: chunked`), capped
  at the whole budget so that a body larger than it proceeds alone.
  Requests with smaller bodies (heartbeats, polls, most step results) never
  wait. The reservation is held until the handler returns, which covers the
  parsed copy and the wait for the writer. A request that finds no room
  within 10 s is answered `503 unavailable` with `Retry-After: 1` and
  `Connection: close`; clients retry it like any 503. Its body is read and
  discarded first, a frame at a time (never buffered), until it ends,
  `--max-body-bytes` were read or 5 s have passed: closing a connection
  with unread data resets it, and a client that writes its whole body
  before it reads the response (as simple HTTP clients do) then saw a reset
  instead of the 503 (measured before: 60 of 74 such requests). A reset is
  still possible for a body beyond those bounds; the request was not
  processed either way. With the default 4 MiB bodies, about eight are handled at once.
* **Connections and file descriptors** (operator notes). An open connection
  costs a file descriptor and kernel socket buffers, and hardly any memory of
  the server while it is idle; one that long-polls also costs a thread, measured
  about 90 KiB of server RSS. A limit on the number of threads (`TasksMax=`,
  `pids_limit`) must leave room for `--max-connections`; a connection whose
  request needs a thread that cannot be started is closed with a warning in
  the log. Clients should therefore not hold one long-poll per
  awaited run: the SDK multiplexes all awaited runs of a `Client` onto a
  few `wait_runs` requests, and a worker needs roughly one connection per
  concurrently executing run plus its polls and heartbeats. The default of
  256 serves several busy workers and clients on a small host. At the limit
  nothing fails, but clients reconnect for almost every request, so size it
  for the sum of all workers' concurrency plus a margin. At startup the
  server raises its soft `RLIMIT_NOFILE` to the hard
  limit (Linux; the effective limit is logged at debug level) and lowers
  `--max-connections` to the soft limit minus 64 (descriptors for SQLite,
  the listener and the runtime), with a warning if it had to. Under
  systemd, raise the hard limit with `LimitNOFILE=` if needed.
* Without an auth token the server refuses to listen on a non-loopback
  address unless `--insecure-no-auth` is given, and a guard middleware
  rejects (403 `forbidden`) requests whose `Host` is a DNS name other than
  `localhost` / `*.localhost` / `--allowed-hosts` (DNS rebinding; IP literals
  are accepted) and state-changing requests a browser marks as cross-site
  (`Sec-Fetch-Site: cross-site|same-site`, or an `Origin` differing from
  `Host`). With a token neither is needed: browsers do not attach it to
  cross-site requests and a rebinding page does not know it.
* `/docs` loads the Scalar bundle pinned to an exact version with a
  Subresource Integrity hash and a restrictive CSP (`connect-src 'self'`),
  because it shares its origin with the dashboard, which keeps the token in
  `localStorage`.

---------------------------------------------------------------------------

## 6. TypeScript SDK (package `chibitempo`, directory `sdk/typescript`)

* `src/gen/` — generated with `@hey-api/openapi-ts` (fetch client, zero runtime
  dependencies) from `../../openapi.json`; never edited by hand;
  `npm run generate` regenerates it; CI checks it is up to date. It is also
  published as the entry point `chibitempo/api` (`ChibitempoApi`,
  `createClient`, `createConfig` and the request / response types, snake_case
  like the server's JSON); its methods resolve to `{ data, error, response }`
  instead of throwing on HTTP errors.
* Hand-written layer on top (entry point `chibitempo`):
  * Transport: on Node.js, unless a `fetch` is passed, requests go through a
    small `fetch` adapter over `node:http` / `node:https` (keep-alive agents,
    at most 128 connections per client, idle connections closed after 5 s,
    i.e. before the server's 15 s idle timeout, and unref'd so they never
    keep the process alive; bodies are read completely before the response
    is handed on). A connection whose response arrived before the request
    body was completely sent, or that answered 413 / 408, is not reused:
    the server closes it without reading the rest of the body, and a write
    failing after the response (EPIPE) is ignored rather than thrown as an
    uncaught exception. When writing the request fails because the server
    closed the connection (EPIPE / ECONNRESET, e.g. right after an early
    413), the socket is not destroyed but reads on: the request gets the
    response that arrived before the close, or fails with the write error
    when there is none (or the connection is still open 1 s later).
    The built-in `fetch` (undici) costs several times the CPU
    and short-lived memory per request, which dominated a worker's cost.
    Other runtimes use `globalThis.fetch`.
  * `new Client({ baseUrl?, token?, fetch?, headers?, requestTimeout?, retryUnavailableFor? })` —
    `client.start(workflowOrName, input, opts)` → `RunHandle<Out>`,
    `client.getHandle(runId)`, `client.runs.{get,summary,list,iterate,cancel,retry,signal,wait,steps,events,delete}`
    (`summary`: the run without payloads; `steps(runId, { afterSeq?,
    status? })`; `list` / `iterate` / `steps` take `status` as one status or
    an array of them; `signal` with an `idempotencyKey` already used for a
    signal of another name throws `ApiError` 409 `idempotency_conflict`),
    `client.schedules.{upsert,get,list,delete,pause,resume,trigger}`
    (`pause(id, { reason? })`),
    `client.workers()`, `client.stats()`, and `client.api` (the raw generated SDK).
    `start` with an `idempotencyKey` that belongs to a run of another workflow
    (server `409 idempotency_conflict`, whose problem carries the owner's
    `run_id`) throws `IdempotencyConflictError` (`idempotencyKey`, `workflow`,
    `existingRunId`, `existingWorkflow`, looked up best-effort).
  * `new Client()` without `token` uses `CHIBITEMPO_AUTH_TOKEN`, then the
    contents of the file named by `CHIBITEMPO_AUTH_TOKEN_FILE` (trimmed; an
    unreadable or empty file is an error), e.g. a systemd credential.
  * `RunHandle<Out>`: `id`, `created`, `result({timeout?, signal?})` (throws
    `RunFailedError` / `RunCancelledError`, `WaitTimeoutError`, the signal's
    reason, `ApiError` 404 for a run that does not exist), `describe()`,
    `cancel(reason?)`, `retry()`, `signal(name, payload?, { idempotencyKey? })`.
  * All pending `result()` calls of a `Client` share its run waiter, which
    multiplexes them onto `waitRuns` long-polls (60 s, at most 1000 ids
    each): the ids awaited in one tick go out in one request; ids awaited
    while requests are in flight go into an additional request (in-flight
    requests are not aborted for them) as long as fewer than
    `ceil(awaited runs / 1000) + 2` are in flight; beyond that the smallest
    request is aborted after 100 ms and re-sent together with them. When a
    request returns, its terminal runs settle their waiters, missing ids
    reject theirs with the same `ApiError` 404 `waitRun` produced, and the
    rest is re-sent with whatever was awaited meanwhile — 50 ms later if the
    request returned finished runs, so that runs finishing one after another
    do not each cost a request re-listing (and a server lookup of) every
    other awaited run; runs that finish in between are returned at once by
    the next request. A waiter that times
    out or is aborted is removed at once; a request left without waiters is
    aborted, and no timer outlives the last waiter. Transient failures and
    early answers (a server shutting down, or one short of connections)
    back off exponentially; a 413
    halves the ids per request; a 400 for several ids re-sends them in two
    halves (so an id the server refuses fails only its own waiters); any
    other error status rejects the waiters of that request. Ids the server
    would refuse (not 1-128 characters, control characters, not well-formed
    UTF-16) are never sent: they reject with the 404 at once. A 404 / 405
    (a server without `waitRuns`) switches the client to per-run `waitRun`
    loops.
  * `defineWorkflow<In, Out>({ name, queue?, concurrency?, retry?, timeout?, schedules?, run })`
    returns a typed workflow definition usable by `client.start` and `ctx.invoke`.
    It validates the options when it is called, so mistakes fail at start-up
    rather than in every run: name and queue like the server, `concurrency` a
    positive integer, `run` a function, the retry policy and durations, and
    each schedule's id (`[A-Za-z0-9._:-]{1,128}`, unique within the
    workflow), non-empty cron, `timeout` and `catchupWindow`
    (`RangeError` / `TypeError`). A retry policy with `maxAttempts:
    Infinity` and an `initialInterval` under 1 s (a step that keeps failing
    then retries several times a second for as long as the run exists,
    loading the server's single writer and the disk for everyone) emits a
    process warning (`ChibitempoWarning`, code `CHIBITEMPO_RETRY_STORM`); a
    step's own `retry` option doing so is logged once per workflow and step
    key.
  * Results are typed as their JSON form: `ctx.step` returns
    `Promise<Jsonify<T>>` for a function returning `T`, and `ctx.invoke` /
    `RunHandle.result()` return `Jsonify<Out>` of the workflow's output
    (`Date` → `string`, `undefined` → `null`, possibly-`undefined` properties
    become optional, methods disappear, `Map` / `Set` / `bigint` → `never`).
    The executor passes the JSON-normalised value on the first execution
    too, so first execution and replays see the same value.
  * Inputs are not converted for the workflow, so their declared type must
    already be JSON: `defineWorkflow` fails to compile (`ValidInput<In>`)
    when `In` contains a type JSON changes (`toJSON()` objects such as
    `Date`, functions / methods, `Map`, `Set`, typed arrays, `bigint`,
    symbols; checked 10 levels deep) or allows `null` without `undefined`.
    A run without input stores `null` (as does an explicit `null` input);
    the executor hands `undefined` to `run` and `ctx.input` for it, matching
    an optional input (`input?: T`).
  * `new Worker({ client, workflows, queue?, concurrency?, leaseMs?, pollWaitMs?, shutdownGraceMs?, stepStopTimeoutMs?, workerId?, logger?, handleSignals?, pruneSchedules?, heartbeatThread?, maxEventLoopBlockMs? })`
    with `run()` / `shutdown()`: one poll loop requesting `min(free slots)` tasks
    and per-workflow `max_tasks` for workflow-level concurrency. A poll in
    flight is never aborted to change its request (the server may already
    have leased runs to it; see 4.2 "Lost responses"): when a workflow excluded
    from it becomes eligible, an additional poll is sent for the capacity not
    reserved by polls in flight. Polls are aborted only on shutdown. One heartbeat
    loop every `leaseMs / 3` for all active leases (`leaseMs`, default 30 s,
    is always sent as `lease_ms`, so the server's `--lease-timeout` default
    does not apply to SDK workers); graceful shutdown on
    SIGINT/SIGTERM/SIGHUP (closing the terminal or tmux session sends
    SIGHUP; stop polling and starting new steps (§3), wait up to
    `shutdownGraceMs` for runs, then abort their `AbortSignal`s and
    `releaseRun` whatever is left once its step functions have returned
    (bounded by `stepStopTimeoutMs`, §3; the leases are heartbeated
    meanwhile; step functions still running past it are logged as an error
    once the worker stopped, and a signal-initiated stop then exits the
    process 1 s after `run()` resolved); a second signal skips the rest of
    the grace period; finally,
    with the polls aborted, `deregisterWorker` with a 2 s timeout, best
    effort, logging released runs at info); upserts declared schedules on
    start (while the server answers `507 insufficient_storage`, its disk
    being nearly full, the worker warns, polls meanwhile and keeps upserting
    them in the background; a schedule the server then rejects stops the
    worker, and `run()` rejects with the error). A worker polling a queue
    other than `default` warns at start
    about each of its workflows that declares no queue (`client.start` /
    `ctx.invoke` would put their runs on `default`), and a worker with two or
    more workflows none of which sets `concurrency` warns once: with fair
    dispatch (4.2) a backlog of one no longer holds up the others, but
    long-running runs of one can still take every slot of the worker, and
    the others wait until a slot frees up (with `--dispatch-order fifo` or
    an older server, also until a backlog of one is worked off). `workerId` must be
    unique per `Worker` instance, also between
    two Workers of one process (the default `<hostname>:<pid>:<random>` is):
    deregistration releases every run leased to the id. `run()` rejects
    with a `RangeError` while another running Worker of the process uses the
    same id against the same server URL. With `pruneSchedules: true` it then deletes
    every schedule on the server that starts one of its workflows on its
    queue but is not declared in code (so removed or renamed schedules stop
    firing; off by default, since it also deletes schedules created with
    `client.schedules.upsert()` for those workflows).
    * Heartbeats: a heartbeat request gets at most the time left until the
      leases expire (at least 1 s or one interval), and a failed one is
      retried after a back-off (100 ms doubling to 10 s, at least the
      server's `Retry-After`, capped at 60 s), at most one interval later.
      By default (`heartbeatThread: true`) they are sent from a
      `node:worker_threads` thread (`src/internal/heartbeat-thread.ts`;
      `dist/internal/heartbeat-thread.js` when built, the `.ts` file through
      Node's type stripping when the SDK runs from its sources) with a
      `node:http(s)` connection of its own (the client's URL, token and
      headers), so that a step blocking the event loop (synchronous CPU
      work, a huge `JSON.parse`) does not cost the leases of every run of the
      worker. The main thread posts `add` / `remove` (run id, lease id) as
      executions start and stop holding their leases; the thread posts
      `extended` (the new expiry per lease), `lost` (the run status; the main
      thread aborts the execution once its event loop runs) and `log`. The
      main thread writes `process.hrtime.bigint()` into a `SharedArrayBuffer`
      every second; while that value is older than `maxEventLoopBlockMs`
      (default 5 min), the thread sends no heartbeats and logs an error, so
      that the runs of a stuck process go to other workers after all (it
      logs a warning and resumes once the event loop runs again; leases that
      expired meanwhile are lost). Those two messages reach the worker's
      logger only through the stuck event loop, so the thread also writes
      them to stderr at once (`fs.writeSync(2)`, in the format and from the
      level of a `createConsoleLogger` logger, which then does not log them
      again; text from `warn` for any other logger). In the same buffer the
      thread records when it last sent a heartbeat that extended a lease,
      and when it last woke up more than 250 ms later than it planned: it
      could not run either, so the whole process was stopped (SIGSTOP, a VM
      pause, swapping, CPU starvation). Such a stall does not count as a
      block of the event loop for `maxEventLoopBlockMs`, and no heartbeat
      right after it counts as keeping leases alive through a block. Up to that bound, a step blocking the
      event loop keeps its lease, and so does every other run of the worker.
      The thread is terminated when the worker stops; it costs about 15 MB
      of RSS per `Worker` (a Node.js isolate of its own). Without it —
      `heartbeatThread: false`, a client with its own `fetch`, other
      runtimes than Node.js, or when the thread cannot be started or dies
      (logged; the event loop then takes over at once) — the heartbeat loop
      runs on the event loop, and a step must not block it for longer than
      about two thirds of the lease. The worker watches the event loop's
      delay (`perf_hooks.monitorEventLoopDelay`, checked every second) and
      warns, at most once a minute (debug in between), when it was blocked
      for longer than `leaseMs / 3`, naming the workflows whose runs were
      executing and what the block cost: the leases were kept alive by the
      thread, which extended them meanwhile; or the thread was stopped as
      well (the whole process was), so leases may have been lost; or it ran
      but got no lease extended (the server did not answer). The warning is
      logged at once when the thread's records since the block began settle
      it; otherwise 250 ms later, when the thread, if it was stopped too, has
      run again and recorded that (the event loop may block again meanwhile,
      which would delay it). Before, it said that the leases
      were kept alive whenever the thread existed, also right before the
      `lease lost` of a whole-process SIGSTOP.
    * Late tasks: a task whose `lease_expires_at` has passed, or is less
      than `min(1 s, leaseMs / 10)` away, when the poll response is
      processed (it waited in the socket while the process was frozen or
      its event loop blocked) is started only once one `heartbeat` for such
      tasks (5 s timeout) confirms that the server still leases it to this
      worker (lease ids fence off anyone else); the others are dropped with
      a warning. Executions confirm their lease the same way before a step
      (§3).
    * Workflow timeouts: each workflow with a `timeout` carries it in the
      poll as `default_timeout_ms`, so that the server gives runs started
      without a timeout (CLI, dashboard, raw API) the definition's deadline
      when it leases them. A server that predates the field rejects it (400
      naming it): the poll is sent again without it, and the field is left
      out from then on (logged at info).
  * `WorkflowContext`: `runId`, `workflow`, `attempt`, `input`, `signal`
    (AbortSignal fired on cancellation / lost lease / shutdown), `log`
    (silent while replaying), `isReplaying`,
    `step(key, fn)` / `step(key, opts, fn)` (fn receives `{attempt, runAttempt, signal, runId, stepKey, idempotencyKey}`;
    `attempt` counts only the attempts whose outcome was reported to the
    server, so an attempt cut short by a crash or a lost lease does not
    count (nor does the retry policy see it); `runAttempt` is the run's
    `attempt`, which grows with every lease: after each suspension and
    also after such an interruption, so two executions of a step with the
    same `attempt` and different `runAttempt`s reveal an interrupted one;
    `opts`: `{ retry?, timeout? }`),
    `sleep(key, duration)`, `sleepUntil(key, date)`,
    `waitForSignal<T>(name, { key?, timeout? })` (key defaults to
    `signal:<name>`; throws `SignalTimeoutError` when the timeout elapses —
    recorded as `timed_out`, so replays throw it again; a signal sent without
    payload resolves to `null`),
    `invoke(key, workflow, input, opts?)` (throws `ChildRunFailedError`).
    Duplicate keys within one execution get `#2`, `#3`, … suffixes
    (deterministic, call order based). Results reach workflow code in `seq`
    order (§3 "Result order").
  * **Shell jobs** (entry point `chibitempo/shell`, command
    `chibitempo-shell`): workflows whose steps are shell commands, so that
    scripts get durability, retries, cron, cancellation and the dashboard
    without TypeScript.
    * `defineShellWorkflow({ name, queue?, concurrency?, retry?, timeout?,
      schedules?, steps?, env?, inputEnv?, cwd?, killGracePeriod?,
      outputTailBytes?, logOutput? })` returns a workflow definition. Its
      input is `{ steps?, env? }`: with fixed `steps` the input may not
      bring steps, and its `env` may set only the variables named in
      `inputEnv` (default none; `true`: any), since variables like `PATH`,
      `LD_PRELOAD`, `BASH_ENV` or `GIT_SSH_COMMAND` make a fixed command run
      anything. `inputEnv` is a list of names or an object mapping names to
      regular expressions (JavaScript syntax, `u` flag) that the whole value
      must match (`""`: any value): values reach the commands verbatim, and
      e.g. bash evaluates a variable inside `$((...))` as an expression that
      can run commands. Without fixed steps every run brings its own
      (whoever can start runs can then run any command on the worker). A step is
      `{ name, run, cwd?, env?, timeout?, retry?, continueOnError?,
      outputTailBytes?, logOutput? }` (the last two over the definition's):
      `run` is a string for `/bin/sh -c` or an argument vector executed
      directly; `name` is the step key (1-512 characters, unique). Options,
      steps and schedule inputs are validated when the workflow is defined,
      run inputs when a run starts (the run fails with `ShellConfigError`,
      whose message names the field, e.g. `input.steps[0].run`).
    * Each step is one `ctx.step(name, { retry }, fn)`. `fn` spawns the
      command in a new session and process group (`setsid`), with stdin
      `/dev/null` and stdout / stderr piped; on Linux its `oom_score_adj`
      is raised to 500 (never lowered; `runShellCommand`'s `oomScoreAdj`,
      `null` to leave it), so that under memory pressure the kernel kills a
      command rather than the worker and the leases of all its runs.
      Output lines are logged at
      `info` with `step` and `stream` fields (lines longer than 8192
      characters are split; the console logger's text format writes control
      characters other than tab as `\xNN`, so output cannot forge log lines
      or send escape sequences to a terminal): all of them with `logOutput`
      `true` (default), those of stderr with `"stderr"`, none with `false`.
      Logging is rate limited, since a command can write lines far faster
      than a log takes them (a million lines of `tar -v` used to exhaust the
      worker's heap, and journald drops a service's messages beyond 10,000
      per 30 s, other jobs' included): each step logs at most 100 lines/s
      (token bucket, bursts of 1,000), the process 250 lines/s (bursts of
      2,000, i.e. at most 9,500 per 30 s), and nothing while more than
      1 MiB waits to be written to stdout; lines over the limits are
      dropped (the command is never paused) and counted, and every 5 s at
      most, and when the command ends, one line `<n> lines suppressed
      (<stream>)` (field `suppressed`) reports them. The last `outputTailBytes` (4096) bytes of
      each stream, cut at a UTF-8 character boundary, are kept whatever was
      logged. Exit code 0: the
      step output is `{ exitCode, durationMs, stdoutTail, stderrTail }`.
      Otherwise the attempt fails with `ShellCommandFailed` (name
      `ShellCommandFailed`, message with the exit code or signal and the
      last stderr line, `data: { exitCode, signal, timedOut, durationMs,
      stdoutTail, stderrTail, code? }`), which the retry policy retries.
      When the command exits, whatever it left running in its process group
      is killed with SIGKILL (processes that have moved to a session of
      their own by then are not in it); the output pipes are then read to
      the end (or closed after 2 s if a process outside the group holds
      them, which then dies of SIGPIPE on its next write). A process meant to
      outlive its step must therefore be detached with all standard streams
      redirected, such that the step's command returns only once it has left
      the group: `setsid -f -w sh -c 'cmd </dev/null >/dev/null 2>&1 &'
      </dev/null >/dev/null 2>&1` (`-w` waits for the new session's shell,
      which has started `cmd` in the background by then; plain `setsid -f
      cmd` returns right after forking and `setsid cmd &` at once, so the
      group can be killed before the child has called `setsid()`: 9 to 47 of 100
      detached processes were lost under CPU load). Better, such processes
      are started by the service manager.
    * Orphan guard: a worker killed by SIGKILL or the OOM killer runs no
      `exit` handler, and its commands, in sessions of their own, would keep
      running next to the new attempt of their step once another worker
      takes the run over. So the command is spawned as `/bin/sh -c GUARD
      chibitempo-guard <kill grace s> <oom_score_adj> <file> <args...>` with
      an extra pipe (a socket pair) as fd 3, whose other end only the worker
      holds. The script raises its `oom_score_adj`, forks the guard from a
      subshell that exits at once (so the guard is no child of the command,
      which may wait for all its children), closes fd 3 and `exec`s the
      command: pid, process group, exit status and signal handling are the
      command's own (argument vectors keep their `argv[0]`; a program that
      cannot be executed is reported as `spawn` would, `ENOENT` /
      `EACCES`). The guard stays in the command's process group, moves to
      `/`, redirects its standard streams to `/dev/null`, ignores SIGHUP,
      SIGINT and SIGTERM, and blocks reading fd 3. When the command has
      exited, the worker writes `ok` and closes its end; the guard exits
      (and is killed with the group anyway). When the worker dies first, the
      kernel closes its end: the guard reads end-of-file and sends SIGTERM to
      its process group, then SIGKILL after `killGracePeriod`, itself
      included (with lease-based take-over after 2/3 to 1 lease, a command
      that exits on SIGTERM never overlaps the new attempt; one that ignores
      it may, for `killGracePeriod` longer than the lease). Processes that
      left the group, and the guard itself being killed, are not covered
      (the systemd unit's cgroup is). Without `/bin/sh`, for programs whose
      name starts with `-` (bash's `exec` would parse it as an option), and
      when the worker is PID 1 of its PID namespace (the kernel kills the
      namespace with it, and it would not reap the guards), commands run
      unguarded, as before. `PR_SET_PDEATHSIG` would need a native addon or
      `setpriv` and covers only the direct child, not the processes a shell
      starts; a subreaper does not help when the worker itself dies.
    * The step `timeout` is enforced inside the step function, not by
      `ctx.step`: SIGTERM to the process group, SIGKILL after
      `killGracePeriod` (default 10 s), and the attempt fails
      (`data.timedOut`) only once the command has exited, so a retry never
      overlaps the attempt it replaces. The step's `AbortSignal`
      (cancellation, lost lease, worker shutdown) stops the command the same
      way; the step function then rejects with the signal's reason, which
      the executor does not record as a failed attempt. The executor waits
      for the step function to return (§3; a shell workflow declares
      `killGracePeriod` + 3 s as its runs' `stepStopTimeoutMs`) before it
      reuses the run's slot or releases the run, so a stopped command and a
      new attempt of its step never run at once. When the process exits,
      the process groups of commands still running are killed (`SIGKILL`,
      from an `exit` handler; `killShellCommands()` does the same); when it
      dies without running it, the orphan guard stops them.
    * Environment: the worker's own without `CHIBITEMPO_AUTH_TOKEN`
      (`CHIBITEMPO_URL` and `CHIBITEMPO_AUTH_TOKEN_FILE` stay, so a step can
      start other jobs; `chibitempo-shell` sets them from its `--url` /
      `--token-file` options too, and `CHIBITEMPO_SHELL_CONFIG` to the
      absolute path of its job file), then `env` of the definition, of the step and of
      the run input (later ones win), then `CHIBITEMPO_RUN_ID`,
      `CHIBITEMPO_WORKFLOW`, `CHIBITEMPO_STEP_KEY`, `CHIBITEMPO_ATTEMPT`
      (the step context's `attempt`: it counts only attempts whose outcome
      was recorded, not one cut short by a crash or a lost lease),
      `CHIBITEMPO_RUN_ATTEMPT` (`ctx.attempt`, how many times the run has
      been leased to a worker: it grows with every take-over) and
      `CHIBITEMPO_IDEMPOTENCY_KEY` (`<run id>:<step key>`), which cannot be
      configured. Steps are at-least-once: scripts use these to make their
      effects idempotent, and `CHIBITEMPO_RUN_ATTEMPT` to give up on a
      command that keeps killing its worker.
    * A step that failed for good ends the run with `StepFailedError`,
      unless it has `continueOnError`, then the next step runs. The run
      output is `{ steps: [{ name, ok, exitCode, durationMs, error? }] }`.
      `runShellCommand(options)` (the step body) and
      `waitForShellCommands(ms)` are exported for use in own workflows;
      without an explicit `env`, `runShellCommand` also withholds
      `CHIBITEMPO_AUTH_TOKEN` from the command.
    * `chibitempo-shell [run] --config <file>` runs a worker for the jobs of
      a JSON file `{ env?, jobs: [...] }`; a job is `{ name, description?,
      queue?, concurrency?, timeout?, retry?, env?, inputEnv?, cwd?,
      killGracePeriod?, outputTailBytes?, logOutput?, schedules?: [{ id?,
      cron, timezone?, overlapPolicy?, catchupWindow?, timeout?, paused?,
      env? }], steps }` (steps as above, including `outputTailBytes` and
      `logOutput`)
      (fixed steps; the file's `env` is under each job's; a schedule's
      `env` becomes the input of its runs and must be allowed by
      `inputEnv`; a schedule's id defaults to the job name, or
      `<name>:<n>` for several; relative `cwd`s are resolved against the
      file's directory). Unknown fields are errors (keys starting with
      `//` are comments), as are duplicate job names, step names within a
      job and schedule ids; every error names its field
      (`jobs.json: jobs[1].steps[0].run: ...`). One `Worker` per queue
      (`--concurrency`, default 4, applies to each). So that a backlog of
      one job cannot take all slots of its queue's worker and hold up the
      other jobs' runs (for backlog × duration ÷ slots), where a queue has
      two or more jobs, those without a `concurrency` of their own get
      `max(1, --concurrency − 1)`, which leaves a slot for the others
      (logged at startup). Jobs with no
      `timeout`, neither their own nor on every step, are named in a
      warning at startup: a command that hangs holds its run and a slot
      until the run is cancelled. `--prune-schedules`,
      `--shutdown-grace`, `--lease`, `--worker-id`, `--log-level`,
      `--log-format` map onto the worker options; `--url`, `--token`,
      `--token-file` default to `CHIBITEMPO_URL`, `CHIBITEMPO_AUTH_TOKEN`,
      `CHIBITEMPO_AUTH_TOKEN_FILE`. SIGINT / SIGTERM / SIGHUP shut down
      as in the Worker, which handles them (no new steps; runs are handed
      back once their commands have exited); a third signal, or any signal after the
      workers have stopped, kills the commands still running (`SIGKILL`),
      so that none is left behind without a process to record its result.
      After the workers have stopped, the command waits for any command
      still running (up to the longest `killGracePeriod` + 1 s). Schedules of jobs removed
      from the file are not pruned (they start runs of a workflow nobody
      polls): delete them with `client.schedules.delete()`.
    * `chibitempo-shell start <job> [--config file] [--queue q] [--input
      json] [-e KEY=VALUE]... [--idempotency-key k] [--wait [--timeout t]]`
      starts a run (queue and timeout from the job file, which also checks
      the input; the file defaults to `CHIBITEMPO_SHELL_CONFIG`, so a step
      starting another job of its worker's file needs no options, and a job
      missing from that file is started as without one; without a job file
      and `--queue` the run goes to `default`, with a warning on stderr); it prints the run id, or with `--wait` the
      run output as JSON. Exit codes: 0 success, 1 run failed or cancelled
      (or the worker failed), 2 invalid usage or job file, 3 server error
      or unreachable, 124 `--wait` timed out, 130 `--wait` interrupted (the
      run keeps going in both cases). `chibitempo-shell validate --config
      <file>` only checks the file.
  * Step retry policy: `{ maxAttempts = 3, initialInterval = "1s", backoffCoefficient = 2,
    maxInterval = "5m", nonRetryableErrors?: string[] }`, jittered ±10 %; throwing
    `NonRetryableError` fails immediately. Retries are durable (the step becomes
    `retrying`, the run is suspended and resumed at `wake_at`).
  * Durations accept milliseconds or strings like `"500ms"`, `"30s"`, `"5m"`, `"2h"`, `"1d"`, `"1h30m"`.
  * Errors (all extend `ChibitempoError`, `name` = class name): `ApiError`
    (status, code, problem, `retryAfterMs` from `Retry-After`; error
    statuses only; codes newer than the SDK, e.g. `insufficient_storage`
    for 507, arrive as they are), `ConnectionError` (no
    complete response, including a success response whose body was cut off),
    `StepFailedError`, `ChildRunFailedError`, `StepTimeoutError` (an attempt
    exceeded the step's `timeout`; retried), `StepOutputTooLargeError` (§3;
    seen by the workflow as the `info` of a `StepFailedError`),
    `SignalTimeoutError`, `NonRetryableError`, `NonDeterminismError`
    (409 `step_conflict`), `RunFailedError`, `RunCancelledError`,
    `WaitTimeoutError`, `IdempotencyConflictError`, `SerializationError`
    (a value is not JSON-serializable), `LeaseLostError` /
    `WorkerShutdownError` (abort reasons).
  * Transient failures — no complete response (`ConnectionError`, including
    request timeouts and a body cut off mid-read), 408, 429 and 5xx — are
    retried with exponential back-off and jitter by the worker (polls, heartbeats, schedule upserts and pruning)
    and by the executor (every lease-authenticated call of a run: recording
    steps, sleeps, signal waits, child starts, suspend, complete / fail run;
    and its `list_steps` reads of steps resolved during the lease),
    and by `RunHandle.result()`; each wait lasts at least as long as the
    server's `Retry-After` (capped at 60 s). All other `Client` methods (`start`,
    `runs.*`, `schedules.*`, `workers`, `stats`) make one request and throw
    `ConnectionError` / `ApiError`, except that those safe to repeat —
    reads, `runs.cancel` / `delete`, the schedule operations other than
    `trigger`, and `start` / `runs.signal` with an `idempotencyKey` — are
    sent again while the server answers that it did not process them (503
    `unavailable`, 507 `insufficient_storage`), after the back-off or its
    `Retry-After`, whichever is longer, for up to `retryUnavailableFor`
    (default 30 s, `0` disables it); callers retry `start` only with an
    `idempotencyKey`. Non-transient answers to the executor's calls: `409
    lease_lost` / 404 abort the execution silently; `409 step_conflict` fails
    the run with `NonDeterminismError`; `409 invalid_state` abandons the
    execution and releases the run with a delay so a fresh execution replays
    it; 400 / 413 on `completeStep` fail the step (§3); 400 / 413 on
    `failStep` / `failRun` are retried once with the error cut down to its
    name and a shortened message. `releaseRun` on shutdown is best-effort.

---------------------------------------------------------------------------

## 7. Command line client and MCP server (`src/cli/`, `src/mcp/`)

The server binary is also a client of a running server, so that a person, a
script or an AI agent on the machine operates chibitempo with one tool. The
commands follow the Temporal CLI (`temporal workflow ...` / `temporal
schedule ...`), adapted to chibitempo's API: there are no namespaces, a
Temporal workflow id becomes a server-assigned run id plus an idempotency
key, and filter flags replace the query language.

* **Command tree.** `run start | execute | describe (get) | list (ls) |
  count | show (events) | result | wait | cancel (terminate) | retry | delete
  | signal | steps | trace`; `schedule create | update | upsert | describe
  (get) | list | delete | toggle | pause | unpause (resume) | trigger`;
  `worker list | deregister`; `server status | start-dev`; `api <METHOD> <PATH>`; `env
  list | get | set | delete`; `mcp`; `guide`; `commands`. The nouns also
  answer to their plurals (`runs`, `schedules`, `workers`). Connection and
  output options are global within each noun (`run list -o json` and `run -o
  json list`); written before a client noun (`chibitempo -o json run list`,
  also `--output=json`, `-ojson`, `--address URL`), `main` moves them to just
  after it (after `server status`) before the arguments are parsed. They are never
  accepted by `serve`, `server start-dev` or the maintenance commands, and
  are not moved there, so `chibitempo --token x serve` stays an error and
  cannot silently start a server without authentication.
* **Layers.** `cli::ops` has one function per API operation that returns the
  server's JSON,
  or a documented wrapper where the API answers 204 or several calls are
  combined. It is shared by the commands (`cli::commands`, which add waiting,
  following, batches and rendering) and by the MCP tools. Request bodies
  carry user JSON (`input`, `metadata`, payloads) as text, validated
  locally and sent as the user wrote them. Printed JSON keeps the API's key
  order and the digits of every number; `schedule update` sends `input` /
  `metadata` back byte for byte. JSON arguments must be readable by common
  parsers: numbers must fit an f64 and nesting is limited to 120 levels;
  others are refused with exit 2.
* **HTTP client.** Blood's `http` package, with one connection per request.
  HTTPS (TLS 1.3 only, by Blood's `tls` package, which has not been audited)
  is in every build and checks certificates against the certificate store of
  the operating system; the container image has none. Proxy variables are
  ignored, like the SDK. `localhost` and `*.localhost` resolve to 127.0.0.1 and (if the host
  has IPv6) ::1 without a lookup (RFC 6761); other names are looked up
  normally (the static build reads `/etc/hosts` and asks DNS, without NSS
  plugins). Connect timeout 5 s; a
  request may take 30 s, an attempt of a long-poll (`src/cli/client.blood`) the
  time the server may hold it plus 5 s (so a server that stops answering
  delays a wait at most 5 s past its end, not 30 s); `--command-timeout`
  bounds the whole command (exit 124). Retries (5 attempts, 250 ms doubling
  to 2 s, ±20 % jitter):
  requests that are safe to repeat (GET, PUT, `POST /v1/runs/wait`, cancel,
  pause / resume, start and signal with an idempotency key) on connection
  errors, timeouts, 408, 429, 502, 503 and 504; other writes only when the
  connection was refused (the request cannot have arrived). A long-poll
  (`src/cli/client.blood`) rebuilds its body for every attempt with the time
  left then, and never backs off past its own deadline or
  `--command-timeout`: it then answers "nothing in time" and the wait ends
  as a timeout (exit 124), not as a transport error. Only 2xx answers are
  successes; redirects are not followed (the token would go along) but
  reported as `redirect` (exit 6) with the `Location` and the base URL to
  use as `--address`. Answers are read up to 64 MiB (`response_too_large`
  beyond): the server's largest, a run's steps, are bounded by the 32 MiB
  step history, and parsing costs a multiple of the size in memory. A
  write whose 2xx answer cannot be parsed happened anyway: it is reported
  as `response_unreadable` with the created id if one can be found, and a
  message not to repeat it. Copies of a client share the agent: the MCP
  server derives one per tool call with its own deadline
  (`Client::with_deadline`) and cancel flag (`Client::with_cancel`: checked
  before every attempt, during back-offs and between the slices of a wait,
  failing with `cancelled`; long-polls are cut into slices of at most 5 s. A
  request already sent is not interrupted: it ends by its answer or its own
  timeout). `Client::once` makes a copy that never retries.
* **Advisory lookups.** The reads behind notes and hints (`ops::advisory`):
  whether a worker serves a pending run (`ops::no_worker_hint`,
  `ops::idle_hints`), what a suspended run waits for, the step a signal was
  meant for, the INFO column of `run list`, whether `run steps` shows
  abandoned steps, whether `run cancel` found the run cancelled already. They
  go through a copy of the client that sends each request once and gives all
  of them 1.5 s in all, never past the command's deadline or a limit the
  caller names; on failure or when time runs out the note is left out. A
  server whose `/v1/workers` hangs or fails so costs a command at most
  1.5 s, not five attempts of 30 s each.
* **Connection.** `--address` (`--url`), `--token`, `--token-file` given on
  the command line win; else the named environment of `--env` /
  `CHIBITEMPO_ENV`, which replaces the variables as a unit; else
  `CHIBITEMPO_URL`, `CHIBITEMPO_AUTH_TOKEN`, `CHIBITEMPO_AUTH_TOKEN_FILE`
  (the SDK's variables); else `http://127.0.0.1:7777` without a token. A
  token not given on the command line belongs to a server: a named
  environment's to its URL, the variables' to `CHIBITEMPO_URL` (the default
  URL when that is unset). When `--address` names another server (compared
  after normalization, scheme and host case-insensitively), that token is
  not sent (not even read from its file); a 401 then carries a `hint` that
  says whose token was withheld and to pass `--token-file` / `--token`, or
  to set `CHIBITEMPO_URL` instead. So a token is never sent to a server it
  was not configured for, while `CHIBITEMPO_URL=... CHIBITEMPO_AUTH_TOKEN=...
  chibitempo run list` and explicit flags work as before. Named
  environments live in `CHIBITEMPO_CONFIG_FILE`, else
  `$XDG_CONFIG_HOME/chibitempo/cli.json`, else `~/.config/chibitempo/cli.json`
  (`{"environments": {name: {url, token_file, token}}}`), written
  atomically with mode 0600 in a 0700 directory; a token is stored only when
  given explicitly to `env set --token`. The token is sent only to the base
  URL (no redirects are followed) and appears in no output, error or
  `Debug`; URLs with credentials are refused. Sending a token over `http://`
  to a host that is not a loopback address or `localhost` prints one
  `warning:` line on stderr.
* **Output.** `-o auto | text | json | jsonl | none` (`auto`: text on a
  terminal, JSON otherwise). JSON is the API's body or a wrapper:
  `{run, created, dashboard_url}` (start, trigger), `{runs, missing,
  pending}` (wait), `{deleted, run_id | schedule_id}`, the batch report
  `{action, dry_run, matched, succeeded, failed, truncated, results}`,
  `{total, counts, workflow?, workflows?}` (count), the status probe (with
  `degraded`: null, or the reason `/readyz` gives while the server refuses
  new work for lack of disk space); `worker deregister` prints the API's
  `{released}`; `run
  result` prints the run's output value itself. Lists are `{items,
  next_cursor}`; `--limit` pages through 500-run pages, `--all` goes up to
  10000 runs. `jsonl` prints list items and stream events one per line, and
  where to continue as one JSON line on stderr (`{"next_cursor"}`,
  `{"next_after"}`). Text uses aligned tables and key/value cards with
  `--time-format relative | iso | raw` (`iso` keeps milliseconds) and
  `--color auto | always | never` (`NO_COLOR`), and links runs to the
  dashboard (`<base>/#/runs/<id>`). Strings from the server are rendered
  with control characters (C0, DEL, C1) escaped as `\u{1b}`: worker ids and
  error messages are chosen by workers and their users, and an escape
  sequence could retitle, clear or rewrite the operator's terminal (JSON
  output is always escaped; the text renderings of JSON escape DEL
  and C1 too). Text output also explains: what a suspended run waits for
  (from its steps), that a pending run has no worker, steps left open
  by a finished run as `abandoned`, and (`run describe`, when the server
  reports the optional `lease_expiries` and it is above 0) how many leases
  of the run expired in a row without progress. Results go to stdout, notes (`note:`,
  `warning:`) and errors to stderr: no worker serves a started, described or
  awaited pending run (`ops::no_worker_hint`, from `GET /v1/workers`); an
  existing run was returned for the idempotency key, with other input than
  given; a signal was buffered while the run waits for another name. What a
  suspended run waits for and the name a run waits for come from `GET
  /v1/runs/{id}/steps?status=waiting,retrying` (`status=waiting`), not from
  the whole step history with its outputs. Output
  is written without panicking: a closed stdout (EPIPE) ends the command
  quietly with exit 0, another write error with `io` and exit 6.
* **Errors and exit codes.** In the JSON formats an error is one line
  `{"error": {"code", "status", "message", ...}}` on stderr: server errors
  pass the RFC 9457 problem through (`type`, `title`, `detail`, `run_id`),
  client errors have `status: null` and a client code (`usage`, `config`,
  `connection_failed`, `timeout`, `transport_error`, `invalid_response`,
  `response_unreadable`, `response_too_large`, `redirect`, `http_error`,
  `io`, `run_failed`, `run_cancelled`, `wait_timeout`, `command_timeout`,
  `already_exists`; `cancelled` in the MCP server), and a `hint` member only
  when there is one. Command line parse errors are reported the same way
  whenever the output would be JSON (`-o json|jsonl`, or `auto` or an
  invalid format with stdout not a terminal), for every command but the
  server ones: the message, and a hint with tips for
  misspelt names, advice for common slips (`chibitempo stats` → `server
  status`, `api /v1/stats` → `api GET /v1/stats`) and the command's own
  usage line. In text mode they are printed as `error:`, tips and that usage
  line. Exit codes:
  0 ok; 1 an awaited run failed or was cancelled; 2 usage, 400, 405, 413;
  3 404; 4 409, or `schedule create` of an existing id; 5 401 / 403; 6 5xx,
  408, 429, redirects, transport errors; 124 a wait or `--command-timeout`
  ended first. `run wait` reports missing runs (3) before unfinished ones
  (124) before failed ones (1).
* **Waiting and following.** `run result` and `run wait` loop over
  `POST /v1/runs/wait` long-polls of at most 60 s until every run is
  terminal or missing, or the wait's `--timeout` elapses (`wait_timeout`);
  when `--command-timeout` ends the wait first, the error is
  `command_timeout` with the unfinished `run_ids`. An early empty answer (a
  yielding or shutting-down server) is followed by a short growing pause.
  The no-worker note after such a wait never makes the command run past the
  wait's end (`--timeout`, or `--command-timeout` when that comes first): the
  wait stops a quarter of its time, at most 1.5 s, before that end, looks the
  pending runs up (advisory, bounded by the end), then waits on for what is
  left (unless nothing is), and notes only the runs still unfinished.
  `run execute` and `run show --follow` print the events
  after the last one seen, then wait for the run with a short `waitRuns`
  timeout (250 ms, doubling to 2 s while nothing happens), which returns at
  once when the run finishes; the remaining events are printed before the
  result. A `command_timeout` of `run execute`, `run show --follow` and
  `run trace --follow` carries the `run_id`. `run trace --follow` re-reads
  the tree of child runs
  (`parent_run_id` filter, one request per run, at most 1000 runs) after
  waiting for the root the same way for 1 s plus 10 ms per run (at most
  10 s), until every run in it is finished, redrawing it in place on a
  terminal.
* **Run filters.** `run list` and the batches take `--status`, `--workflow`,
  `--queue`, `--schedule`, `--parent`, combined with AND. `--status` takes
  several statuses, repeated or comma-separated (`-s pending,suspended`);
  `--unfinished` and `--finished` stand for the two groups and exclude
  `--status`. They go to `GET /v1/runs` as one comma-separated `status`
  (duplicates dropped).
* **Batches.** `run cancel | retry | delete` take run ids, or filters that
  select the runs the action applies to (unfinished for cancel, failed /
  cancelled for retry, finished for delete; at most 10000, listing on until
  one more is found so that exactly 10000 is not reported as `truncated`).
  The statuses asked for (all by default) are narrowed to those before
  listing, so the server skips the other runs; a `--status` the action does
  not apply to at all (`run cancel -s completed`) is exit 2. Filter
  mode never prompts: without `--yes` it fails with exit 2 and the number
  of matching runs; `--dry-run` lists them (`ok` says whether the action
  applies to each). Runs are processed one request each; one failure does
  not stop the others, and the command exits with the first failure's
  code. One run id prints the API's answer; several print the batch report.
* **`schedule create / update`.** `create` reads the schedule first and
  fails with exit 4 if it exists; `update` reads it (exit 3 if missing),
  overlays the given options and writes the whole definition back, its
  `input` and `metadata` byte for byte, keeping its paused state unless
  `--paused` / `--unpaused` is given; both are a read followed by
  `upsertSchedule`, not atomic. `upsert` replaces the definition: options
  not given get their defaults, but `paused` is sent only with `--paused`,
  so an existing schedule keeps its paused state and `paused_reason`
  otherwise (the API's contract for an omitted `paused`; `unpause` resumes
  it). `pause` /
  `unpause` (`resume`) are `toggle --pause` / `--unpause`. `--reason` goes
  with a pause as `{reason}` and is stored in `paused_reason`, which
  `describe` shows as a card row and `list` as a last column (only when a
  schedule has one); with `--unpause`, which clears it, it is exit 2 before
  anything is sent.
* **Durations** (`--delay`, `--timeout`, `--command-timeout`, the MCP tools'
  duration strings) are whole numbers with the units `ms`, `s`, `m`, `h`,
  `d`, lower case and compound with each unit at most once, largest first
  (`1h30m`, `1s500ms`); `0` where none is allowed. A bare number, another
  unit (`5M`, `1y`, `1w`), a fraction, a repeated or out-of-order unit
  (`1h1h`, `30m1h`) is refused, as is a duration beyond 2^64 ms or a
  `--command-timeout` the clock cannot add (usage errors, never a panic).
  Messages write durations compactly in the same syntax
  (`input::format_duration`: `1h30m`, `3500ms` below a minute, else every
  unit down to `ms`). The server's own flags keep their parser.
* **Other details.** `run steps -s/--status` lists only steps in the given
  statuses (the API's filter). Text `run cancel` of a run that was already
  cancelled says so ("nothing changed") instead of "now cancelled".
  `chibitempo mcp --help` describes `--command-timeout` as the limit of a
  tool call. A usage error of `help` with options points to `chibitempo help
  <command>` / `chibitempo <command> --help` instead of the usage line of
  `help`.
* **`server start-dev`.** `serve` with a loopback address, the dashboard,
  `--log warn`, and a database in a new 0700 temporary directory that is
  removed on exit (unless `--db`); other settings, e.g. an auth token, come
  from the `CHIBITEMPO_*` variables. It prints the URLs once it listens
  (`--port 0` picks a free port).
* **`guide` and `commands`.** `guide` prints `src/cli/guide.md`, written for
  agents; `guide --skill` prints `skills/chibitempo/SKILL.md` (a Claude Code
  skill), both embedded at build time. `commands --json` walks the
  command definitions (`src/cli/grammar.blood`): every command with its aliases, arguments and options (type,
  value name, default, environment variable, possible values, help), the
  shared options, output formats and exit codes. Types come from value names
  (`DURATION`, `JSON`, `TIMESTAMP`, `N`, `PATH`, `URL`, `IP`); a test fails
  for an unknown value name, and another for a command the guide does not
  mention.

### MCP server

`chibitempo mcp [--read-only]` serves the Model Context Protocol over stdio:
newline-delimited JSON-RPC 2.0, diagnostics on stderr (write errors are
ignored, so a host that closes stderr does not stop the server). The connection (URL, token, `--env`) is resolved once at start.

* **Messages.** Stdin is read as bytes, one message per line; a line that is
  not UTF-8 or not JSON is answered with `-32700` (id null) and the server
  carries on. A message must be an object with `"jsonrpc": "2.0"`; a
  request's id must be a string or an integer (not null, not fractional)
  and is echoed exactly as sent, integers beyond 64 bits included (the id
  is kept as raw JSON text). Invalid requests get `-32600`, with id null
  when the id itself is unusable; `params` that are not an object get
  `-32602`. A request whose id is that of a `tools/call` still queued or
  running is refused with `-32600` and id null (logged on stderr): an answer
  carrying the id could not be told apart from the call's own. Objects with
  `result` or `error` and no `method` are responses: never answered (the
  server sends no requests), only logged. Unknown methods are `-32601`.
* **Lifecycle.** `initialize` requires `params.protocolVersion` (`-32602`
  otherwise) and answers with it if it is one of 2025-11-25, 2025-06-18,
  2025-03-26, 2024-11-05, else the newest; capabilities `{tools:
  {listChanged: false}}`, `serverInfo`, and `instructions` (the concepts in
  one paragraph, naming only the tools offered). `ping` answers `{}`.
  `notifications/initialized` is accepted. Batches (JSON arrays) exist up to
  2025-03-26: with such a negotiated version, or before `initialize`, their
  items are handled like single messages (`tools/call` on its own thread,
  never on the reader; `initialize` in a batch is `-32600`) and answered
  with one array once all are done, cancelled calls left out. With
  2025-06-18 or later, which removed batching, a batch gets one `-32600`.
  When stdin closes, waits end at their next slice and the calls in
  progress get up to 2 s to write their responses (a `start_run` still
  reports the run it created; queued calls start as slots free, those not
  started by then never do); then output stops and the server exits 0.
* `tools/list` returns the tools with a JSON Schema per input
  (`additionalProperties: false`; plain types only: durations are strings
  like `"30s"`; a number is refused like a string without a unit, `60` as
  much as `60.0` and `"60"` (the unit would be a guess), except `0`;
  `integer` also accepts `3.0`, as JSON Schema does; `input`, `metadata`
  and `payload` have no type and are described as JSON values not to be
  JSON-encoded into strings) and the annotations `readOnlyHint`,
  `destructiveHint`, `idempotentHint` and `openWorldHint: false`:
  `list_runs`, `get_run`, `wait_runs`, `list_steps`, `list_events`,
  `list_schedules`, `get_schedule`, `list_workers`, `get_stats` (read-only);
  `start_run` (with `wait` / `wait_timeout`), `retry_run`, `send_signal`,
  `trigger_schedule` (not idempotent); `pause_schedule`, `resume_schedule`
  (idempotent); `cancel_run`, `delete_run`, `delete_schedule`,
  `upsert_schedule` (destructive; their descriptions say what cannot be
  undone). `list_runs` `status` is an array of statuses (one string, also
  comma-separated, is accepted too but not advertised); `list_steps` takes `status` the same way (step statuses,
  e.g. the open ones `["waiting", "retrying"]`); `pause_schedule` takes an
  optional `reason` (`paused_reason`). `--read-only` lists and accepts only
  the read-only ones.
  Descriptions point to a recent run's input to learn the input a workflow
  expects.
* `tools/call` with a missing or non-string `name`, non-object `arguments`
  or an unknown tool is a JSON-RPC error (`-32602`; the message lists the
  available tools, and with `--read-only` a hidden tool is "not available:
  the server was started with --read-only"). Otherwise the tool runs on its
  own thread (so a long wait does not hold up `ping` or other calls), at
  most 16 at once; further calls wait in a queue (first in, first out, up
  to 256; beyond that a call gets the tool error `busy` with `retryable:
  true` at once). The reader only enqueues, so `ping` and cancellations are
  answered while calls wait; a call starts when a running one ends or is
  cancelled. It uses the same `cli::ops` functions through a copy of the
  client with its own `--command-timeout` deadline (the option bounds each
  call, not the server's lifetime) and a cancel flag.
  `notifications/cancelled` for a queued call removes it: it never runs.
  For a running call it sets the flag and gives the call's slot back at
  once. The flag stops the call's HTTP work at its next check (before each
  request, between retries, between the 1 s slices of a wait); a request
  already sent is not interrupted but runs to its answer or timeout (30 s,
  or a slice plus 5 s for a long-poll) on the call's thread, which then ends
  in the background with its answer dropped. At most 64 threads finish that
  way; beyond, a cancelled call keeps its slot until its thread ends, which
  bounds the threads. Either way its response is not sent (a batch stops
  waiting for it); cancellations of any other id are ignored (nothing is
  stored).
  The result carries the API's JSON as `structuredContent` and the same
  JSON as text content; failures, including invalid or unknown arguments,
  are results with `isError: true` and the CLI's `{"error": {...}}`.
* **Results for a context window.** `list_runs` items, `get_run` with
  `summary`, the runs of `wait_runs` and the run of `start_run` /
  `trigger_schedule` leave out `input` and the stack traces in `error`
  (`error.stack` and those of wrapped errors, such as the SDK's
  `error.data.error.stack`; `get_run` has them). A pending run (`get_run`,
  `start_run`, `retry_run`, `trigger_schedule`, unfinished runs of
  `wait_runs`) gets a `hint` from `ops::no_worker_hint` when no recently
  seen worker serves its workflow on its queue. The hint's lookups are
  advisory (`ops::advisory`: sent once, 1.5 s in all, never past the call's
  deadline, left out when they fail).
* **Waits** (`wait_runs`, `start_run` with `wait`) take `0s` to `1h`
  (default 30 s; more is a usage error, not clamped) and long-poll in 1 s
  slices (`ops::poll_runs_held`), checking between them for cancellation,
  stdin closing and the call's deadline (they stop 0.5 s before it, or a
  quarter of a `--command-timeout` shorter than 2 s, returning the runs
  still unfinished rather than an error, with a `note` that the wait was cut
  short, in `wait_runs` as in `start_run`). Only the hold
  is sliced: transient failures are retried up to the end of the wait, so a
  server that stays unreachable fails the wait after the client's five
  attempts (about 4 s) instead of looking like a run that has not finished. With `_meta.progressToken` they send
  `notifications/progress` (progress: seconds waited; total: the timeout)
  when a run finishes, otherwise at most every 5 s. `start_run` checks every
  argument before it starts the run; when its wait ends first, a `note`
  says why, and when waiting fails the result still has `run` and
  `created` plus `wait_error` and a `note` (the run exists: do not start
  it again).
