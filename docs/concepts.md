# How workflows resume

**English** · [日本語](concepts.ja.md) · [Documentation](README.md)

If a worker crashes while uploading a backup, the next worker can reuse the archive it already built.
The workflow function starts at the top. Each completed step returns its saved result without calling the step function again.

## How a run moves through the system

1. A client starts a **run**, one execution of a named workflow.
2. A **worker** long-polls the queue. It claims a time-limited **lease** and runs the workflow function.
3. Each `ctx.step()` records a result on the server. On replay the SDK looks up that result by step key.
4. A sleep, a signal wait, retry backoff, or a pending child run suspends the run and frees the worker.
   The server queues the run again when the timer fires or the event arrives.
5. If heartbeats stop and the server reclaims the lease, a restarted worker or another worker can pick up the run.

The server runs as one Blood process. A single SQLite write connection groups up to 256 waiting operations in a transaction.
They share a single `fsync`. Separate threads handle the sync and send replies while the writer prepares the next transaction.
With the default full durability, replies wait for the sync. Read-only connections use WAL snapshots so reads can proceed during writes.
See the [architecture diagram](DESIGN.md#1-architecture).

## Terms

| Term | Meaning |
|---|---|
| Workflow | A named job type. A worker registers its implementation. |
| Run | One execution with input, output or error, state, steps, and history. |
| Step | A durable checkpoint. Its kind is `run` for user code, `sleep`, `signal`, or `invoke` for a child. |
| Queue | The source of work a worker polls. The default name is `default`. |
| Lease | The right to work on one run. Heartbeats renew it. The server uses `lease_id` to reject writes by former holders. |
| Signal | An event sent to a run. The server buffers it until a matching wait. |
| Schedule | A cron expression and a definition of the run to start. |

| Run status | Meaning |
|---|---|
| `pending` | A worker can claim it at or after `wake_at`. |
| `running` | A worker holds the lease. |
| `suspended` | The run awaits a timer, signal, retry, or child. |
| `completed` | The workflow returned a result. |
| `failed` | The run ended with an error. You can retry it. |
| `cancelled` | A cancellation stopped the run. You can retry it. |

Inspect events such as `run.created`, `run.started`, `step.completed`, `step.retry_scheduled`, and `signal.received`
in the [dashboard](web-ui.md) or through [`GET /v1/runs/{id}/events`](http-api.md).

## Guarantees

### Step execution and external effects

Step execution is at least once. The first successful result recorded for a step wins.
If a worker calls an external service and crashes before recording the response, another attempt can repeat the call.
Pass `StepContext.idempotencyKey` (`<runId>:<stepKey>`) to the service to deduplicate those writes.

At most one lease is current for a run. Its deadline makes it eligible for collection.
Until the server reclaims it, a heartbeat or step request can still renew it.
After the worker loses the lease, writes with the old ID return `409 lease_lost`.

A lease cannot stop code already in progress. A long pause, network partition, or surviving subprocess can leave two attempts running briefly.
The old worker aborts when its next heartbeat or request reports lease loss.
The SDK's heartbeat thread can keep a lease for up to five minutes while the main event loop stalls.
Use a [lock](shell-jobs.md#prevent-overlapping-attempts) when commands must never overlap.
See [Crashes and leases](operations.md#crashes-and-leases).

### Replay and durability

For the same history, code outside steps must choose the same step keys and kinds.
Reusing a key for a different kind returns `409 step_conflict` and raises `NonDeterminismError` in the SDK.
See [Replay rules](../sdk/typescript/README.md#replay-and-determinism) and the
[execution specification](DESIGN.md#3-execution-model-what-the-sdk-does).

The default `--synchronous full` syncs acknowledged writes to disk. With `normal` a power failure can roll back recent commits.
A process crash alone does not cause this rollback. SQLite remains consistent, and any steps whose results were lost can run again.

### Cancellation, deadlines, and retries

Cancellation ends the run immediately and propagates to its descendants. A write cancels up to 256 descendants,
nearest first, across all runs that ended in that write. The timer loop handles the rest in batches to keep other writes moving.
Some descendants can still appear active for a few seconds. Retrying the parent during this interval returns HTTP 409.

When `timeout_ms` elapses, the run fails with `RunTimedOut` and its children are cancelled.
If a run has no explicit timeout, a worker can supply `default_timeout_ms` when it polls.
The deadline counts from the original start. A run that spent its entire allowance in the queue can fail before the workflow runs.

The default queue policy favors workflows with fewer running jobs and takes the oldest ready run within each workflow.
Use `--dispatch-order fifo` to choose the oldest across workflows.
A step retry waits at least one second by default (`--min-retry-delay`).
The `step.retry_scheduled` event keeps the error name and up to 1 KiB of the message. The step holds the full error.

Repeated lease losses without progress delay the next attempt. By default, after two losses a worker receives at most one such suspect run at a time.
The fifth loss fails the run with `LeaseExpiredRepeatedly`. See [Runs that crash workers](operations.md#runs-that-crash-workers).

### Idempotency keys

- Start keys are server-wide. Starting another workflow with an existing key returns `409 idempotency_conflict`.
- Signal keys are scoped to a run. A repeat with the same signal name returns the original result with `duplicate: true`,
  even after the run ends. The original payload wins. Using the key for a different name returns `409 idempotency_conflict`.
- Schedule firings use `schedule:<id>:<fire-time>` so a restart cannot create the same firing twice.

## Limits

- One SQLite database runs on one host. There is no built-in replica or failover. [Back up the database](operations.md#backup-and-restore).
- There is no workflow versioning or continue-as-new. Keep code compatible with active histories. Use a schedule to start fresh runs.
- JSON requests default to a 4 MiB limit. A run's step history defaults to 32 MiB (`--max-history-bytes`).
  Oversize results receive HTTP 413 and the step fails. Put large objects in storage and return a path or URL.
- The official worker SDK uses TypeScript. You can run [shell jobs](shell-jobs.md) or implement the [HTTP protocol](http-api.md#implement-a-worker).
- After `SIGKILL` or an out-of-memory kill, the Linux shell guard stops commands in its process group within `killGracePeriod`.
  A process that called `setsid` can escape. [Run under systemd](shell-jobs.md#run-under-systemd) to cover the whole cgroup.

See the [operation definitions](DESIGN.md#4-operations-engine-methods--http-endpoints) and [benchmarks](performance.md).
