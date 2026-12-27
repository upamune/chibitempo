# chibitempo TypeScript SDK

**English** · [日本語](https://github.com/upamune/chibitempo/blob/main/sdk/typescript/README.ja.md)

Write an async function and give each unit of work a key. [chibitempo](https://github.com/upamune/chibitempo)
stores completed steps in SQLite. When a worker restarts after a crash or deployment, it can pick up
the run at the first unfinished step.

The SDK ships as ESM with TypeScript declarations. It uses Node.js 22 or later, built-in `fetch`,
and no runtime dependencies. `defineWorkflow` carries your input and result types through
`client.start()` and `ctx.invoke()`. For scripts, skip ahead to [Shell jobs](#shell-jobs).

- [Install](#install) · [Quickstart](#quickstart) · [Replay and determinism](#replay-and-determinism)
- [WorkflowContext API](#workflowcontext-api) · [Retries](#retries) · [Signals](#signals) · [Cron schedules](#cron-schedules)
- [Child workflows](#child-workflows) · [Cancellation](#cancellation) · [Workers and shutdown](#workers-and-shutdown)
- [Job file](#job-file) · [Command execution](#command-execution) · [Shell CLI](#shell-cli) · [Shell security](#shell-security)
- [Client API](#client-api) · [Errors](#errors) · [Logging](#logging) · [Durations](#durations) · [Development](#development)

## Install

```sh
npm install chibitempo
```

Start the server on the same machine, using a writable database directory.

```sh
chibitempo serve --db /var/lib/chibitempo/chibitempo.db
```

The SDK reads the following environment variables by default.

| Variable | Purpose | Default |
|---|---|---|
| `CHIBITEMPO_URL` | Server URL | `http://127.0.0.1:7777` |
| `CHIBITEMPO_AUTH_TOKEN` | Bearer token for a server with authentication enabled | Unset |
| `CHIBITEMPO_AUTH_TOKEN_FILE` | Token file, such as a systemd credential. Used if neither `token` nor `CHIBITEMPO_AUTH_TOKEN` is set. The SDK trims whitespace and rejects empty or unreadable files. | Unset |
| `CHIBITEMPO_LOG_LEVEL` | Console log level, one of `debug`, `info`, `warn`, or `error` | `info` |

## Quickstart

Define the workflow in `workflows.ts`. The worker and the calling application share this definition. Supply your own `loadReport` and `sendMail` functions.

```ts
// workflows.ts
import { defineWorkflow } from 'chibitempo';

export const sendReport = defineWorkflow({
  name: 'send-report',
  retry: { maxAttempts: 5 },
  timeout: '1h',
  async run(ctx, input: { userId: string }) {
    const data = await ctx.step('load', () => loadReport(input.userId));
    await ctx.sleep('cool-down', '5m');
    await ctx.step('send', ({ idempotencyKey }) => sendMail(data, { idempotencyKey }));
    return { sent: true, rows: data.rows.length };
  },
});
```

Start a worker in `worker.ts` and leave it running.

```ts
import { Client, Worker } from 'chibitempo';
import { sendReport } from './workflows.js';

const worker = new Worker({ client: new Client(), workflows: [sendReport], concurrency: 4 });
await worker.run();
```

Start a run from `client.ts` in a second terminal.

```ts
import { Client } from 'chibitempo';
import { sendReport } from './workflows.js';

const client = new Client();
const handle = await client.start(sendReport, { userId: 'u-123' }, { idempotencyKey: 'report:u-123:2026-09' });
const result = await handle.result();
console.log(result);
```

The imports above assume compiled JavaScript. To run TypeScript directly on Node.js 22.18
or later, change `./workflows.js` to `./workflows.ts` in both files. `defineWorkflow` validates
names, queue, concurrency, retry options, durations, and schedules when the module loads.
Invalid options throw `RangeError` or `TypeError` before the worker starts.

For a runnable version, follow the [quickstart](https://github.com/upamune/chibitempo/blob/main/docs/quickstart.md).
In a checkout, run `npm run build` from `sdk/typescript`, then `node examples/basic.ts` on
Node.js 22.18 or later. See [basic.ts](https://github.com/upamune/chibitempo/blob/main/sdk/typescript/examples/basic.ts)
for durable sleep, [backup.ts](https://github.com/upamune/chibitempo/blob/main/sdk/typescript/examples/backup.ts)
for scheduled backups with timeouts, and [approval.ts](https://github.com/upamune/chibitempo/blob/main/sdk/typescript/examples/approval.ts)
for signal-based approval.

## Replay and determinism

**Each time a worker leases a run, it calls the workflow function from the beginning.**
For a completed `ctx.step(key, fn)`, the SDK returns the stored result without calling `fn` again.

A branch can block on a sleep, a signal, a child run, or a retry. When at least one branch is blocked
and no steps or SDK requests are in flight, the worker suspends the run and frees its memory.
A timer, signal, or child completion puts the run back on the queue. When the workflow returns or
throws, the worker waits for active steps before reporting success or failure.

1. **Put side effects inside steps.** Code outside steps runs on every replay.
2. **Make the same decisions given the same recorded results.** Capture clocks, random numbers, and
   external responses in steps, for example `const now = await ctx.step('now', () => Date.now());`.
3. **Keep keys stable.** Reusing a recorded `ctx.step('a')` as `ctx.sleep('a')` fails the run with
   `NonDeterminismError`. Repeated calls with the same key get suffixes in call order
   (`key`, `key#2`, `key#3`). Keep loop order deterministic.
4. **Make each step safe to repeat.** The server records the outcome once, but a crash after an
   external write and before the checkpoint can repeat that write. Pass `StepContext.idempotencyKey`
   (`<runId>:<stepKey>`) to services that accept it.
5. **Use JSON for inputs and results.** Steps return the stored form even on the first execution.
   `Jsonify<T>` reflects this conversion. A `Date` becomes an ISO string, `undefined` becomes `null`,
   and values such as `bigint`, functions, `Map`, `Set`, and cyclic references cause `SerializationError`.
   `defineWorkflow` checks input types at compile time. Declare `at: string` and parse it with
   `new Date(input.at)`. Both missing and null inputs arrive as `undefined`. Use `input?: T` for
   optional input. A required `T | null` alone fails the type check.
6. **Use SDK operations for long waits.** A timer or `fetch` outside a step can be abandoned on
   suspension and start over during replay. With no blocked branch, an unresolved promise can hold a
   lease and worker slot until the run times out. After 60 seconds the worker logs one warning per
   execution and keeps waiting. Use `ctx.sleep` or put I/O inside `ctx.step`.

### Parallel branches

The server assigns a gapless `Step.seq` to each committed outcome within a run. The SDK delivers results
one at a time in that order, including on replay. Wall-clock changes have no effect. The same branch
wins the race below, and each generated `save` key stays associated with the same row.

```ts
const decision = await Promise.race([
  ctx.waitForSignal('cancel').then(() => 'cancelled'),
  ctx.step('work', () => doWork()),
]);

await Promise.all(ids.map(async (id) => {
  const row = await ctx.step(`fetch:${id}`, () => fetchRow(id));
  await ctx.step('save', () => save(row));
}));
```

This ordering assumes that code between steps follows rule 6. If the SDK knows every preceding result,
it delivers the next one immediately. If it detects a gap, it waits for earlier requests and calls
`listRunSteps` with `after_seq` to collect the missing results. A signal or child result that arrives
while the worker is active can be consumed in the same execution.

## WorkflowContext API

| Member | Purpose |
|---|---|
| `ctx.runId`, `ctx.workflow` | Run ID and workflow name |
| `ctx.attempt` | Lease count starting at 1, including resumptions and interrupted executions |
| `ctx.input` | The second argument to `run`, or `undefined` when omitted |
| `ctx.signal` | Aborted on cancellation, lease loss, or worker shutdown |
| `ctx.log` | Run logger that suppresses duplicate messages during replay |
| `ctx.isReplaying` | Whether the SDK is replaying recorded steps |
| `ctx.step(key, fn)`, `ctx.step(key, { retry?, timeout? }, fn)` | Execute a step and record its result |
| `ctx.sleep(key, duration)` | Suspend for a duration |
| `ctx.sleepUntil(key, date)` | Sleep until a `Date`, ISO timestamp, or epoch time in milliseconds |
| `ctx.waitForSignal<T>(name, { key?, timeout? })` | Wait for a payload or throw `SignalTimeoutError` |
| `ctx.invoke(key, workflow, input, { queue?, timeout?, metadata? })` | Start a child workflow and wait for its result |

A step receives a `StepContext`. Pass its `signal` to long-running operations.

```ts
await ctx.step('upload', { timeout: '2m' }, async ({ attempt, runAttempt, signal, runId, stepKey, idempotencyKey }) => {
  await fetch(url, { method: 'PUT', body, signal, headers: { 'Idempotency-Key': idempotencyKey } });
});
```

A step timeout aborts that signal and fails the attempt with a retryable `StepTimeoutError`.
Functions that ignore cancellation can continue in the background.

`attempt` starts at 1 and advances only after a recorded failure. Crashes and lost leases leave it
unchanged, so they do not count against `maxAttempts` or increase the backoff. `runAttempt` is
`ctx.attempt` and advances on every lease, including normal resumptions. If you see a new `runAttempt`
with the same step key and `attempt`, the previous execution was interrupted. You can record starts
by idempotency key and use that information to clean up incomplete work or limit interruptions.

```ts
await ctx.step('import', async ({ attempt, runAttempt, idempotencyKey }) => {
  const earlier = await startedExecutions(idempotencyKey);
  if (earlier.some((e) => e.attempt === attempt && e.runAttempt < runAttempt)) {
    await cleanUpPartialImport(idempotencyKey);
  }
  await recordStart(idempotencyKey, { attempt, runAttempt });
  // ...
});
```

## Retries

The SDK starts with these defaults, merges in `defineWorkflow({ retry })`, then applies
`ctx.step(key, { retry }, fn)` field by field.

```ts
const defaults = { maxAttempts: 3, initialInterval: '1s', backoffCoefficient: 2, maxInterval: '5m' };
```

After failure `n` the delay is `min(initialInterval * backoffCoefficient^(n-1), maxInterval)`
with ±10% jitter. The server enforces `--min-retry-delay` (1 second by default).
It stores the step as `retrying` and wakes the suspended run when the delay expires.
Even a long delay frees the worker slot.

```ts
import { NonRetryableError } from 'chibitempo';

await ctx.step('charge', { retry: { maxAttempts: 10, nonRetryableErrors: ['ValidationError'] } }, async () => {
  if (!validCard) throw new NonRetryableError('card rejected', { data: { reason: 'expired' } });
  return chargeCard();
});
```

- Avoid `maxAttempts: Infinity` with an `initialInterval` under one second. A persistent failure
  can consume server write capacity. A workflow definition triggers a `ChibitempoWarning` with code
  `CHIBITEMPO_RETRY_STORM`. A step override logs a warning once per workflow and key.
- Throw `NonRetryableError` or list an `error.name` in `nonRetryableErrors` to stop retries immediately.
  Invalid JSON results also fail immediately.
- A result beyond `--max-body-bytes` or `--max-history-bytes` causes HTTP 413
  (`payload_too_large`). The workflow receives `StepFailedError` with
  `info.name === 'StepOutputTooLargeError'`. Store large data elsewhere and return its key.
- When retries run out, catch `StepFailedError` to compensate, or let the run fail. After deploying a fix,
  call `handle.retry()` or `client.runs.retry(runId)` to resume at the failed step with earlier results intact.

Worker requests and `handle.result()` retry timeouts, connection failures, HTTP 408, 429, and 5xx
with exponential backoff. This includes polls, heartbeats, schedule registration and pruning, and
requests that record or complete work. The SDK honors `Retry-After` up to 60 seconds.
See [Client API](#client-api) for retry behavior outside a worker.

## Signals

```ts
import { SignalTimeoutError } from 'chibitempo';

const approval = defineWorkflow({
  name: 'approval',
  async run(ctx, input: { amount: number }) {
    try {
      const decision = await ctx.waitForSignal<{ approved: boolean }>('decision', { timeout: '1d' });
      return decision.approved ? 'approved' : 'rejected';
    } catch (err) {
      if (err instanceof SignalTimeoutError) return 'expired';
      throw err;
    }
  },
});

// Send a decision from the client, using either form below.
await client.runs.signal(runId, 'decision', { approved: true });
// With a key, you can safely repeat a send if the response is lost.
await client.getHandle(runId).signal('decision', { approved: true }, { idempotencyKey: 'mail-click-123' });
```

Early signals are buffered. A waiting run suspends until a signal arrives or the timeout expires.
A signal without a payload returns `null`. A timeout records a `SignalTimeoutError` and throws it
again on replay. Default keys are `signal:<name>`, `signal:<name>#2`, and so on.

Pass an `idempotencyKey` to retry a send after losing the response. Reusing that key with the same
signal name returns the first result with `duplicate: true`, even after the run finishes. The first
payload wins. Reusing the key for a different name returns HTTP 409 (`idempotency_conflict`).

## Cron schedules

Workers upsert declared schedules at startup. If the definition is unchanged, the next firing time
stays the same across restarts. `defineWorkflow` checks IDs and durations, and TypeScript requires
schedule input when the workflow requires input.

```ts
const nightly = defineWorkflow({
  name: 'nightly-backup',
  schedules: [
    {
      id: 'nightly-backup',
      cron: '0 3 * * *',
      timezone: 'Asia/Tokyo',
      input: { full: true },
      overlapPolicy: 'skip',
      catchupWindow: '6h',
    },
  ],
  async run(ctx, input: { full: boolean }) { /* ... */ },
});
```

Use `client.schedules.upsert(id, { workflow, cron, ... })`, `get`, `list`, `pause`, `resume`, `trigger`
(run once now), or `delete` to manage schedules.

**Removing or renaming a schedule in code leaves the old schedule active.** Delete the old ID with
`client.schedules.delete(id)`. If code owns every schedule, set `pruneSchedules: true` to delete undeclared
schedules for this worker's workflows and queue at startup. This also removes schedules created through
the client for those workflows.

## Child workflows

```ts
import { ChildRunFailedError } from 'chibitempo';

const parent = defineWorkflow({
  name: 'parent',
  async run(ctx, input: { ids: string[] }) {
    const results = await Promise.all(input.ids.map((id) => ctx.invoke(`resize:${id}`, resizeImage, { id })));
    try {
      await ctx.invoke('notify', notify, { count: results.length }, { timeout: '10m' });
    } catch (err) {
      if (err instanceof ChildRunFailedError) ctx.log.warn('notify failed', { child: err.childRunId });
      else throw err;
    }
    return results;
  },
});
```

`ctx.invoke` infers its return type from the child workflow. You can also call
`ctx.invoke<Out>('key', 'workflow-name', input)`. A failed or cancelled child throws
`ChildRunFailedError` with `childRunId`, `childError`, and `cancelled`. When the parent finishes
or is cancelled, the server cancels its active children.

## Cancellation

```ts
await client.runs.cancel(runId, 'no longer needed');
```

The server marks the run `cancelled` immediately and propagates cancellation to its descendants in batches. On the next heartbeat or API
call the worker aborts both the workflow and step signals and discards the execution.
`handle.result()` throws `RunCancelledError`. Use `retry()` to resume a cancelled run.

## Workers and shutdown

```ts
const worker = new Worker({
  client,
  workflows: [a, b],
  queue: 'default',
  concurrency: 10,
  leaseMs: 30_000,
  pollWaitMs: 30_000,
  shutdownGraceMs: 30_000,
  stepStopTimeoutMs: 15_000,
  workerId: 'host-a:1',
  logger,
  handleSignals: true,
  pruneSchedules: false,
  heartbeatThread: true,
  maxEventLoopBlockMs: 300_000,
});
await worker.run();
```

### Queues and capacity

Declare `queue` on `defineWorkflow`. Each worker serves one queue and can infer it from its workflows.
If you set `queue: 'emails'` only on the worker, schedules use that queue, but `client.start(wf)` and
`ctx.invoke` send work to `default`. The worker warns on startup and those runs may stay pending.

A poll asks only for free slots. `concurrency` limits the worker total, and a workflow's own
`concurrency` caps its share on each worker. When capacity opens during a long poll, the worker
can issue another poll without losing the first response. Cap long or busy workflows, or put them in
separate queues, particularly with FIFO dispatch. A worker warns at startup if several workflows
share a queue without individual limits. Fair dispatch favors workflows with fewer active runs,
but it cannot free slots already occupied by long jobs.

The worker advertises the workflow's `timeout` as `default_timeout_ms` when polling. This covers runs
started without a timeout from the CLI, dashboard, or raw API when the worker leases them.
If an older server rejects the field with HTTP 400, the worker retries without it and omits it
from later polls. On that server, only SDK starts, child invocations, and declared schedules inherit it.
A 507 during schedule registration lets polling begin while the worker retries registration in the background.

### Leases and heartbeats

The worker uses `leaseMs` in place of the server default. It renews all active leases in a batch every
`leaseMs / 3`, limits request time to the remaining lease, retries transient errors with backoff, and
aborts runs whose leases it loses. Shorter leases speed up recovery but leave less room for network
or process stalls. Before starting a step with less than a second left on its lease, or accepting a
stale poll response, the worker checks ownership with a single-run heartbeat and drops work it no longer owns.

By default a dedicated `node:worker_threads` thread uses the client's URL, token, and headers to renew
leases even when the main event loop stalls. It costs about 15 MB of RSS per worker. Move heavy CPU
work to another thread or process so other runs can progress. Stalls over `leaseMs / 3` produce a
warning at most once per minute with active workflow names and whether renewals continued. Pausing
the entire process also pauses the heartbeat thread.

After `maxEventLoopBlockMs` (five minutes by default), the thread stops renewing leases and writes
an error directly to stderr. It resumes when the event loop recovers, but expired leases can already
belong to another worker. Console loggers keep their format. With a custom logger, the thread writes
plain text and forwards the message to the logger after recovery.

With `heartbeatThread: false`, a custom `fetch`, a non-Node runtime, or a thread that fails to start
or exits, the main loop sends heartbeats. Blocking it for roughly two thirds of `leaseMs` (20 seconds
by default) can cost every active lease. Avoid synchronous calls such as `execSync`. Use
`runShellCommand` from `chibitempo/shell` for external commands.

### Graceful shutdown

`SIGINT`, `SIGTERM`, `SIGHUP`, or `worker.shutdown()` stops polling and prevents new steps.
Active steps have up to `shutdownGraceMs` to finish and record their results. The worker returns
unfinished runs for another worker to resume. A second signal skips the grace period.
At expiry the worker aborts outstanding work with `WorkerShutdownError`.

An interrupted step keeps its worker and workflow slots until it returns. During shutdown the worker
renews the lease while waiting, up to `stepStopTimeoutMs` (15 seconds by default, at least
`killGracePeriod` plus three seconds for shell workflows). Code that ignores the signal beyond that
point can overlap its replacement. The worker logs an error if such steps remain at shutdown.
With signal handling enabled, a signal-driven shutdown then exits the process one second after `run()`
returns, using `process.exitCode` or 1. For programmatic shutdown, the caller manages process exit.

The worker cancels outstanding polls and calls `deregisterWorker` to release even leases whose poll
responses never arrived. A failed deregistration does not block shutdown. **Use a unique `workerId`
per instance**, even across queues. Deregistration releases every lease under that ID. The default
includes hostname, PID, and a random suffix. Duplicate active IDs for the same server in one process
cause `run()` to throw `RangeError`. A failed workflow affects only its own run.

## Shell jobs

The bundled `chibitempo-shell` worker reads a JSON file and runs each command as a durable step.
You can schedule jobs, inspect individual command results, and cancel or retry runs from the dashboard.

Save the following definition as `jobs.json`.

```json
{
  "jobs": [
    {
      "name": "nightly-backup",
      "timeout": "4h",
      "retry": { "maxAttempts": 4, "initialInterval": "1m" },
      "env": { "SOURCE": "/srv/app/data", "BACKUP_DIR": "/var/backups/app" },
      "schedules": [{ "cron": "30 3 * * *", "timezone": "Asia/Tokyo" }],
      "steps": [
        { "name": "archive", "timeout": "1h",
          "run": "tar -czf \"$BACKUP_DIR/data-$CHIBITEMPO_RUN_ID.tar.gz\" -C \"$SOURCE\" ." },
        { "name": "upload", "retry": { "maxAttempts": 8 },
          "run": "rclone copy \"$BACKUP_DIR/data-$CHIBITEMPO_RUN_ID.tar.gz\" offsite:backups" },
        { "name": "prune", "continueOnError": true,
          "run": ["find", "/var/backups/app", "-name", "data-*.tar.gz", "-mtime", "+14", "-delete"] }
      ]
    }
  ]
}
```

Validate the file and start the worker. Run the last command in another terminal to start a job
immediately and wait for its exit status.

```sh
chibitempo-shell validate --config jobs.json
chibitempo-shell --config jobs.json

# In another terminal
chibitempo-shell start nightly-backup --config jobs.json --wait
```

See [examples/jobs.json](https://github.com/upamune/chibitempo/blob/main/sdk/typescript/examples/jobs.json)
for backups, cleanup, and health checks. To keep the worker running, see the
[systemd instructions](https://github.com/upamune/chibitempo/blob/main/docs/shell-jobs.md#run-under-systemd).

### Job file

The top-level object contains `jobs` and an optional `env` shared by all jobs.
Job-specific values override the shared environment.

| Job field | Meaning |
|---|---|
| `name` | Required workflow name, unique across the server |
| `description` | Optional description |
| `queue` | Defaults to `default`. The CLI starts one worker per queue. |
| `concurrency` | Maximum simultaneous runs of this job per worker. When multiple jobs share a queue, the default is one less than `--concurrency`, with a minimum of 1. |
| `timeout` | Whole-run timeout such as `"4h"`. The worker warns if a stalled command could hold a slot indefinitely. |
| `retry` | Default step policy with `maxAttempts`, `initialInterval`, `backoffCoefficient`, `maxInterval`, and `nonRetryableErrors` |
| `env` | Environment variables shared by the job's steps |
| `inputEnv` | Names that run input may override. Accepts a list or an object mapping names to full-value regular expressions, such as `{"KEEP":"[0-9]{1,3}"}`. An empty pattern allows any value. Defaults to no names. |
| `cwd` | Working directory. Relative paths start at the job file's directory. Defaults to the worker's current directory. |
| `killGracePeriod` | Time between SIGTERM and SIGKILL, default `"10s"` |
| `outputTailBytes` | Bytes to keep from the end of each stream, from 0 to 1048576. Defaults to 4096. |
| `logOutput` | Stream both outputs (`true`, the default), only stderr (`"stderr"`), or neither (`false`). Recorded tails are independent. |
| `schedules` | Array of `{ id?, cron, timezone?, overlapPolicy?, catchupWindow?, timeout?, paused?, env? }`. IDs default to the job name or `<name>:1`, `<name>:2` for multiple entries. Schedule `env` becomes run input. |
| `steps` | Required array with at least one step |

| Step field | Meaning |
|---|---|
| `name` | Durable key, unique within this job |
| `run` | A string runs via `/bin/sh -c`. An array such as `["prog", "arg1"]` executes directly. |
| `cwd`, `env` | Step-specific directory and environment |
| `timeout` | Limit per attempt. On expiry the worker stops the process group and records a retryable failure. |
| `retry` | Override the job's retry policy field by field |
| `continueOnError` | Continue after exhausting retries if `true` |
| `outputTailBytes`, `logOutput` | Override the job's output settings for this step |

Validation errors include the field path, for example `jobs[1].steps[0].run`. Unknown fields are
errors except for comment keys beginning with `//`. Resumed runs use the new definition. Changing
only the command of a completed step leaves its recorded result in place.

### Command execution

Commands start in a separate session and process group with stdin connected to `/dev/null`.
On Linux the worker raises the command's `oom_score_adj` to 500 so the kernel is more likely to
terminate the command first under memory pressure.

The worker logs lines with `step` and `stream` fields. It allows 100 lines per second per step
(burst 1,000) and 250 per worker (burst 2,000). It suppresses lines while more than 1 MiB is
queued on worker stdout and reports suppressed counts every five seconds and on exit.
The dashboard and `client.runs.steps(runId)` show `{ exitCode, durationMs, stdoutTail, stderrTail }`
regardless of log limits. Tails end on UTF-8 character boundaries. A nonzero exit, signal, or timeout
raises `ShellCommandFailed`. Its `data` includes `exitCode`, `signal`, `timedOut`, and both tails.

When a command exits, the worker sends SIGKILL to leftover group members and closes output pipes
after two seconds. Use a service manager for processes that need to outlive a step. If you must detach
one on Linux, start a new session, wait for its shell to launch the process, and redirect all three
standard streams.

```sh
setsid -f -w sh -c 'cmd </dev/null >/dev/null 2>&1 &' </dev/null >/dev/null 2>&1
```

Without `-w` the step can finish before the child leaves the group. The bundled systemd service still
stops processes in its cgroup when the unit stops or restarts.

Cancellation, lease loss, and shutdown send SIGTERM to the group, followed by SIGKILL after
`killGracePeriod`. These interruptions do not count as failed attempts. During graceful shutdown
the worker lets the current step finish before returning the run and starts no new steps.

A guard process (`chibitempo-guard`) watches a pipe to the worker. If the worker dies abruptly, the
guard stops the group using the same signals. Keep `killGracePeriod` shorter than `--lease` to reduce
overlap with a retry. The guard cannot stop detached processes, remote SSH commands, or containers
started through Docker. It is disabled if `/bin/sh` is absent or the worker runs as PID 1 in a container.

Environment values apply in this order, with later values taking precedence. The worker environment
comes first, then the job's `env`, the step's `env`, and finally permitted run input.

| Variable | Value |
|---|---|
| `CHIBITEMPO_RUN_ID` | Run ID |
| `CHIBITEMPO_WORKFLOW` | Job name |
| `CHIBITEMPO_STEP_KEY` | Step name |
| `CHIBITEMPO_ATTEMPT` | Step attempt starting at 1. Only recorded failures advance it. |
| `CHIBITEMPO_RUN_ATTEMPT` | Lease count starting at 1, including recovery after a crash |
| `CHIBITEMPO_IDEMPOTENCY_KEY` | `<runId>:<stepKey>`, stable across retries and resumptions |
| `CHIBITEMPO_SHELL_CONFIG` | Absolute job file path, also the default for `start --config` in this worker |

Commands may run more than once. Use the run ID or idempotency key to name finished artifacts,
and [use a lock to prevent overlapping attempts](https://github.com/upamune/chibitempo/blob/main/docs/shell-jobs.md#prevent-overlapping-attempts).
Use `CHIBITEMPO_RUN_ATTEMPT` to limit repeated takeovers after crashes.

The worker passes `CHIBITEMPO_URL` and `CHIBITEMPO_AUTH_TOKEN_FILE` to commands, including values
from `--url` and `--token-file`. It strips its own `CHIBITEMPO_AUTH_TOKEN`. A worker configured
only with `--token` cannot pass that credential to nested commands. A step can call
`chibitempo-shell start other-job` to reuse the same server and job file. The bundled service
installs the CLI at `/opt/chibitempo-shell/node_modules/.bin/chibitempo-shell`.

### Shell CLI

```text
chibitempo-shell [run] --config <file> [options]   Run the worker
chibitempo-shell start <job> [options]             Start a run
chibitempo-shell validate --config <file>          Validate the job file
```

| Option | Meaning |
|---|---|
| `--url`, `--token`, `--token-file` | Override connection settings. Prefer a token file to keep secrets out of process listings. |
| `--concurrency <n>` | Concurrent runs per queue, default 4 |
| `--prune-schedules` | Delete undeclared schedules for the file's jobs at startup |
| `--shutdown-grace <time>` | Wait for active steps on SIGTERM, SIGINT, or SIGHUP, default 30s. A second signal stops the wait. |
| `--lease <time>`, `--worker-id <id>` | Lease duration (default 30s) and unique worker ID |
| `--log-level`, `--log-format` | `debug`, `info`, `warn`, or `error` and `text` or `json` |
| `start --config <file>` | Validate input and read queue and timeout from the file. Defaults to `CHIBITEMPO_SHELL_CONFIG`. |
| `start --queue <queue>` | Override the file's queue. Without a file or flag, runs go to `default`, where a worker on another queue cannot pick them up. |
| `start --input <json>`, `-e KEY=VALUE` | Send `{"env":{...}}` or repeat `-e` |
| `start --idempotency-key <key>` | Return an existing run on repeated starts |
| `start --wait [--timeout <time>]` | Wait for completion and write JSON output to stdout |

Exit codes are 0 for success, 1 for a failed or cancelled run or worker error, 2 for invalid arguments
or configuration, and 3 for connection or server errors. A wait that times out exits with 124.
An interrupted wait exits with 130. In both cases the run continues.

### Shell security

- Anyone who can start a run controls its input. Keep `inputEnv` narrow. Setting it to `true` allows
  arbitrary variables, including `PATH`, `LD_PRELOAD`, `BASH_ENV`, and `GIT_SSH_COMMAND`, which can
  change what a fixed command runs. Unlisted variables fail the run.
- Validate values with patterns such as `{"KEEP":"[1-9][0-9]{0,2}","SOURCE":"/srv/app/[A-Za-z0-9_-]+"}`.
  Quote expansions such as `"$KEEP"`. Avoid `eval`, unquoted expansions, and shell arithmetic on
  untrusted values. Some shells evaluate arithmetic inputs as expressions.
- Enable server authentication and supply worker credentials through `--token-file` or
  `CHIBITEMPO_AUTH_TOKEN_FILE`. Use the systemd unit with `KillMode=mixed` to stop the entire cgroup.

### Run shell commands from TypeScript

```ts
import { Client, Worker } from 'chibitempo';
import { defineShellWorkflow } from 'chibitempo/shell';

const backup = defineShellWorkflow({
  name: 'backup',
  retry: { maxAttempts: 5 },
  schedules: [{ id: 'backup-nightly', cron: '0 3 * * *', timezone: 'Asia/Tokyo' }],
  steps: [
    { name: 'dump', run: 'pg_dump mydb > "/srv/backup/mydb-$CHIBITEMPO_RUN_ID.sql"', timeout: '30m' },
    { name: 'upload', run: ['rclone', 'copy', '/srv/backup', 'remote:backup'] },
  ],
});

await new Worker({ client: new Client(), workflows: [backup] }).run();
```

Omitting `steps` allows callers to pass `client.start(wf, { steps: [...] })`. Use this only with
trusted callers because it lets them run arbitrary commands on the worker.

Inside a custom `ctx.step`, use `runShellCommand({ run, cwd, env, timeoutMs, signal, onOutput })`
for process-group cleanup, the guard, output tails, and `ShellCommandFailed`. Set `oomScoreAdj` to
`null` to inherit the current score. The helper strips the worker's token unless explicitly supplied
in `env`. Aborting a plain `child_process.spawn` only signals the direct child.

## Client API

On Node.js the default transport uses `node:http` with keep-alive and up to 128 connections per
client. You can supply a custom `fetch`. Generated types such as `Run`, `Step`, `Schedule`, and
`ErrorInfo` use the server's snake_case field names.

```ts
const client = new Client({ baseUrl, token, fetch, headers, requestTimeout, retryUnavailableFor });

const handle = await client.start(workflowOrName, input, {
  queue, idempotencyKey, startAt, delay, timeout, metadata,
});
handle.id; handle.created;
await handle.result({ timeout, signal });
await handle.describe();
await handle.cancel(reason);
await handle.retry();
await handle.signal(name, payload, { idempotencyKey });
client.getHandle<Out>(runId);

await client.runs.get(runId);
await client.runs.summary(runId);
await client.runs.list({ status, workflow, queue, scheduleId, parentRunId, limit, cursor });
for await (const run of client.runs.iterate({ status: 'failed' })) { /* Read pages on demand */ }
await client.runs.list({ status: ['pending', 'running', 'suspended'] });
await client.runs.cancel(runId, reason);
await client.runs.retry(runId);
await client.runs.signal(runId, name, payload);
await client.runs.wait(runId, { timeout: '30s' });
await client.runs.steps(runId);
await client.runs.steps(runId, { afterSeq: 5 });
await client.runs.steps(runId, { status: ['waiting', 'retrying'] });
await client.runs.events(runId, { after, limit });
await client.runs.delete(runId);

await client.schedules.upsert(id, options);  // get / list / delete / pause / resume / trigger
await client.schedules.pause(id, { reason: 'Disk migration' });
await client.workers();
await client.stats();
client.api;
```

Concurrent `handle.result()` calls on one client share long polls to `POST /v1/runs/wait` with up
to 1,000 runs each. Cancelling or timing out one wait leaves the others running. Use
`runs.summary` for a lightweight status check, `runs.iterate` for lazy pagination, and
`runs.steps(runId, { afterSeq })` for newly committed results in sequence order.

Most calls other than `handle.result()` send one request and throw `ConnectionError` or `ApiError`
on failure. A lost response can mean the server already acted. **Use an idempotency key before
retrying a start.** Start keys are global to the server. Include the workflow name, for example
`send-report:u-123`. Repeating the same workflow and key returns the existing run with
`created === false` and ignores later input and options. Another workflow raises `IdempotencyConflictError`.

When the server explicitly rejects work with HTTP 503 or 507, the SDK retries reads, cancellation,
deletion, schedule operations except `trigger`, and starts or signals with an idempotency key.
It waits for the longer of backoff and `Retry-After`, up to the `retryUnavailableFor` budget
(default `"30s"`, zero disables retries). Starts and signals without keys fail immediately.

The generated client in `chibitempo/api` returns `{ data, error, response }` for HTTP responses.

```ts
import { ChibitempoApi, createClient, createConfig } from 'chibitempo/api';

const api = new ChibitempoApi({
  client: createClient(createConfig({ baseUrl: 'http://127.0.0.1:7777', auth: process.env.CHIBITEMPO_AUTH_TOKEN })),
});
const { data, error } = await api.getStats();
```

## Errors

All SDK errors extend `ChibitempoError`. Their `name` matches the class name.

| Class | When it occurs | Fields |
|---|---|---|
| `ApiError` | HTTP error, including 507 `insufficient_storage` | `status`, `code`, `problem`, `retryAfterMs` |
| `ConnectionError` | No complete response, including a dropped connection while reading the body | `cause` |
| `StepFailedError` | Final step failure inside a workflow | `stepKey`, `attempts`, `info` |
| `StepOutputTooLargeError` | HTTP 413 for a step result. Appears as `StepFailedError.info.name`. | `stepKey`, `data.detail` |
| `ChildRunFailedError` | Failed or cancelled child. Extends `StepFailedError`. | `childRunId`, `childError`, `cancelled` |
| `RunFailedError` | `result()` sees a failed run, including `RunTimedOut` or `LeaseExpiredRepeatedly` | `runId`, `info` |
| `RunCancelledError` | `result()` sees cancellation | `runId`, `info` |
| `WaitTimeoutError` | The caller's wait expired | `runId`, `timeoutMs` |
| `NonRetryableError` | Explicit instruction to stop retrying a step | `data` |
| `StepTimeoutError` | A step attempt exceeded its timeout | `stepKey`, `timeoutMs` |
| `SignalTimeoutError` | A signal wait expired | `signalName`, `stepKey`, `timeoutMs` |
| `IdempotencyConflictError` | Start key belongs to another workflow | `idempotencyKey` |
| `NonDeterminismError` | A key was reused for another kind of step | `stepKey` |
| `LeaseLostError` | Lease lost through expiry, cancellation, or timeout. Used as the abort reason. | `runId`, `runStatus` |
| `WorkerShutdownError` | Worker shutdown aborted the operation | — |
| `SerializationError` | Value cannot be represented as JSON | — |

Workflow errors are stored as `ErrorInfo` with `{ name, message, stack?, data? }`. The SDK uses
a JSON-compatible `data` property or a Node.js error code such as `ENOENT`.

## Logging

A `Logger` implements `debug`, `info`, `warn`, and `error` with arguments `(message, fields?)`.
Here is an adapter for pino.

```ts
import pino from 'pino';
import type { Logger } from 'chibitempo';

const p = pino();
const logger: Logger = {
  debug: (msg, f) => p.debug(f ?? {}, msg),
  info: (msg, f) => p.info(f ?? {}, msg),
  warn: (msg, f) => p.warn(f ?? {}, msg),
  error: (msg, f) => p.error(f ?? {}, msg),
};
new Worker({ client, workflows, logger });
```

Use `createConsoleLogger` with `level` and `format` (`text` or `json`) for console output,
or `silentLogger` to disable logging.

## Durations

Pass milliseconds as a number or a duration string. Examples include `500`, `"500ms"`, `"30s"`,
`"5m"`, `"2h"`, `"1d"`, `"1h30m"`, and `"1.5s"`. Durations such as `"30d"` can exceed the
single-timer limit of about 24.8 days.

## Development

### Regenerate the client

After editing `openapi.json` at the repository root, embed the specification and regenerate
`src/gen/` with [@hey-api/openapi-ts](https://heyapi.dev/).

```sh
make embed
cd sdk/typescript
npm run generate
```

Edit `openapi-ts.config.ts` to change generation settings. Generated files are overwritten.
Run `npm run generate:check` to check for drift.

### Build and test

From `sdk/typescript`, run the following commands. For end-to-end tests, first run `make build`
at the repository root.

```sh
npm install
npm run check
npm run build
npm run test:e2e
npm run format
```

Unit tests use `test/support/fake-server.ts`. End-to-end tests launch `CHIBITEMPO_BIN`
(default `../../build/chibitempo`) on a free port with a temporary database and skip if the binary
is missing. They cover crashes, restarts, replay, parallel steps, signals, retries, cancellation,
children, schedules, concurrency, shutdown, authentication, size limits, and the shell CLI.
On failure, inspect `CHIBITEMPO_E2E_LOG_DIR` (default `build/e2e-logs/` at the repository root).
Set `CHIBITEMPO_E2E_SERVER_LOG` to adjust server logging.

## License

[MIT](LICENSE), like chibitempo. The generated HTTP runtime in `src/gen/client/` and `src/gen/core/`
(distributed under `dist/gen/`) is © Hey API, also under MIT. The npm package includes the full
license in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
