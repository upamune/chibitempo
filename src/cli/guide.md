# chibitempo CLI guide (for AI agents and scripts)

chibitempo is a single-node durable execution engine. The `chibitempo` binary is
both the server and a client for it. This guide covers the client: operating a
running server from a shell, a script or an AI agent. `chibitempo commands --json`
lists every command and option in machine-readable form.

## Concepts

| Term | Meaning |
|---|---|
| workflow | A job type, identified by name. Workers register the code for it. |
| run | One execution of a workflow: input, status, steps, history, output or error. |
| step | A durable checkpoint inside a run (`run` = user code, `sleep`, `signal` wait, `invoke` = child run). Completed steps are never executed again. |
| queue | Runs are dispatched on a queue (default `default`); workers poll one queue. |
| worker | A process (usually the TypeScript SDK or `chibitempo-shell`) that executes runs. **The CLI does not execute workflow code.** |
| signal | A named event with an optional JSON payload sent to a run; buffered until the run waits for it. |
| schedule | A cron definition that starts runs. |

Run lifecycle:

```
pending ──> running <──> suspended ──> completed
   ^           │              │
   │           └──────────────┴──────> failed | cancelled ──(run retry)──> pending
```

* `pending`: waiting for a worker (not before its `wake_at`). A run stays pending
  forever if no worker polls its workflow on its queue: check `chibitempo worker list`
  (the CLI also says so, see Pitfalls).
* `running`: leased by a worker. `suspended`: sleeping, backing off before a step
  retry, or waiting for a signal or a child run (`run describe` says which).
* `completed`, `failed`, `cancelled` are final. `run retry` resumes a failed or
  cancelled run from its last completed step.
* `attempt` (Run) counts executions: how often a worker leased the run, including
  every resume after a sleep, signal, child run or retry, so it grows without any
  failure. A step's `attempts` counts executions of that step and starts again
  from 1 when `run retry` re-runs it; `run show` keeps the earlier failures.

## Connecting

```sh
chibitempo server status                     # reachable? ready? token accepted? version, counts
chibitempo server start-dev                  # a throwaway server on 127.0.0.1:7777 (Ctrl+C stops it)
```

| Setting | Flag | Environment | Default |
|---|---|---|---|
| Server URL | `--address` (alias `--url`) | `CHIBITEMPO_URL` | `http://127.0.0.1:7777` |
| Token | `--token` | `CHIBITEMPO_AUTH_TOKEN` | none |
| Token file | `--token-file` | `CHIBITEMPO_AUTH_TOKEN_FILE` | none |
| Named environment | `--env` | `CHIBITEMPO_ENV` | none |
| Overall time limit | `--command-timeout` | `CHIBITEMPO_COMMAND_TIMEOUT` | none |

These are the variables the SDK and `chibitempo-shell` use. Precedence: flags, then
`--env` (which replaces the `CHIBITEMPO_URL` / `CHIBITEMPO_AUTH_TOKEN*` variables),
then the variables. The token is never printed. Named environments:
`chibitempo env set prod --url http://10.0.0.5:7777 --token-file /etc/chibitempo/token`,
then `chibitempo run list --env prod`; also `chibitempo env list`,
`chibitempo env get prod`, `chibitempo env delete prod [--key url|token-file|token]`.

A token belongs to its server. The token of a named environment is sent only to
that environment's URL, and `CHIBITEMPO_AUTH_TOKEN(_FILE)` only to `CHIBITEMPO_URL`
(to `http://127.0.0.1:7777` when that is unset). With `--address` pointing at
another server no token is sent unless `--token` or `--token-file` is on the command
line; a 401 then says why (`hint`). To use another server with the exported
variables, set `CHIBITEMPO_URL` instead of passing `--address`.

`https://` URLs need a build with `--features tls` (the release binaries have it;
`cargo build` and the Docker image do not). Over plain `http://` to a host that is
not loopback, a token travels unencrypted: the CLI prints one `warning:` line on
stderr; prefer an SSH tunnel to the loopback address.

Options may come before or after the command noun: `chibitempo run list -o json`,
`chibitempo run -o json list` and `chibitempo -o json run list` are the same.

## Conventions

* Never interactive: no prompts, no pagers. Batch operations need `--yes`.
* `-o, --output auto|text|json|jsonl|none` (`CHIBITEMPO_OUTPUT`). `auto` (default) is
  `text` on a terminal and `json` otherwise, so agents get JSON without asking.
  * `json`: the HTTP API's JSON (snake_case, keys in API order), or a wrapper
    documented below. Pretty-printed.
  * `jsonl`: list items and stream events one compact JSON value per line; any
    other result as one compact line. Where a list stops early, the cursor to
    continue with is one JSON line on stderr: `{"next_cursor": "..."}` (`run list`)
    or `{"next_after": 42}` (`run show`).
  * `text`: tables and cards with relative times and dashboard links.
    `--time-format relative|iso|raw` (`iso` with milliseconds), `--color
    auto|always|never` (`NO_COLOR` honoured). Control characters in strings from
    the server (worker ids, error messages) are shown escaped (`\u{1b}`).
  * `none`: nothing on stdout; read the exit code.
* Numbers: `chibitempo api` prints the server's JSON text as it is (only
  re-indented), and `schedule update` sends the stored `input` and `metadata`
  back byte for byte. Every other command reads the JSON into 64-bit numbers, so
  integers beyond the 64-bit range and decimals with more than about 17
  significant digits come out rounded: use `chibitempo api GET /v1/runs/<id>` when
  such values matter.
* stdout carries results only; notes and errors go to stderr. A note is a line
  starting with `note:` (for example: no worker serves the run's workflow, an
  existing run was returned for the idempotency key, the run waits for another
  signal name) or `warning:`. The lookups behind notes (and behind the INFO
  column of `run list`, what `run describe` says a suspended run waits for) are
  advisory: sent once, at most 1.5 s in all, never past `--command-timeout` or,
  after a wait, past the wait's `--timeout`; when the server does not answer
  them in time the note is left out. In `json`/`jsonl` mode (and `auto` when stdout is not
  a terminal) an error is one line of JSON, usage errors included:
  `{"error":{"code":"not_found","status":404,"message":"run x not found","type":...,"title":...,"detail":...}}`.
  Server errors pass the RFC 9457 problem through (`code`, `run_id`, ...); client
  errors have `"status": null` and codes such as `usage`, `config`,
  `connection_failed`, `timeout`, `redirect`, `run_failed`, `run_cancelled`,
  `wait_timeout`, `command_timeout`, `already_exists`, `response_unreadable`,
  `response_too_large`. `hint`, when present, says what to do instead.
* JSON arguments (`--input`, `--metadata`, `--data`) take inline JSON, `@path` (a
  file) or `-` (stdin; one argument per command). They are validated locally and
  sent verbatim. A JSON string needs its quotes: `-i '"hello"'`. What the client
  could not read back is refused with exit 2: numbers beyond a 64-bit float
  (`1e400`; send such values as strings) and nesting deeper than 120 levels.
* Durations: whole numbers with the units `ms`, `s`, `m`, `h`, `d` (lower case),
  compound with each unit at most once, largest first: `500ms`, `30s`, `5m`,
  `1h30m`, `2m30s`, `2d`; `0` means none where allowed. Anything else is an
  error (a bare number, `5M`, `1.5h`, `1y`, `1h1h`, `30m1h`). Messages give
  durations the same way (`--command-timeout 3500ms elapsed`).
  Timestamps: RFC 3339 (`2026-09-25T09:00:00Z`).
* Reads, waits and idempotent writes are retried on transient failures
  (connection refused, timeouts, 408, 429, 502-504) with back-off; a retried wait
  asks only for the time that is left. Starting runs and sending signals without an
  idempotency key are retried only when the connection was refused (the request
  cannot have arrived). A request may take 30 s; a long-poll (the waits) the
  time the server may hold it plus 5 s, so a server that stops answering delays
  a wait at most 5 s past its end.
* Only 2xx answers count as success. A redirect is not followed (it would carry the
  token elsewhere): exit 6, code `redirect`, and the message names the URL to use
  as `--address`.
* Answers larger than 64 MiB are refused (`response_too_large`); ask for less
  (`--summary`, a smaller `--limit`).
* A closed stdout (`chibitempo run list | head -1`) ends the command quietly with
  exit 0.

### Exit codes

| Code | Meaning |
|---|---|
| 0 | success |
| 1 | an awaited run failed or was cancelled (`run execute`, `run result`, `run wait`) |
| 2 | invalid arguments or input, or the server rejected the request (400, 405, 413) |
| 3 | not found (404) |
| 4 | conflict (409 `invalid_state`, `lease_lost`, `step_conflict`, `idempotency_conflict` (a key reused for another workflow or signal name); `schedule create` of an existing id) |
| 5 | unauthorized or forbidden (401, 403): check the token |
| 6 | server or transport error (5xx, 408, 429, a redirect, connection refused, timeout); with code `response_unreadable` the write DID happen, do not repeat it |
| 124 | a wait (`wait_timeout`) or `--command-timeout` (`command_timeout`) ended first; the runs keep going |

After exit 6 from a write without an idempotency key (`run start`, `run signal`),
the write may have happened before the connection broke: look before repeating it.

## Runs

```sh
# Start (prints the run and its dashboard URL; does not wait)
chibitempo run start -w send-report -i '{"userId":"u-1"}' --idempotency-key report:u-1
chibitempo run start -w nightly-backup --input-file params.json --queue backups
chibitempo run start -w reminder --delay 10m            # or --start-at 2026-09-26T09:00:00Z
chibitempo run start -w import --timeout 1h             # the RUN's timeout (fails it with RunTimedOut)

# Start and follow to the end: exit 0 / 1. -o jsonl streams each event as it
# happens, then the final Run; -o json (the default when piped) prints only the
# final Run; -o text shows history lines and a result card.
chibitempo run execute -w send-report -i @input.json --command-timeout 30m -o jsonl

# Inspect
chibitempo run describe <run-id>                        # card; -o json for the Run object
chibitempo run describe <run-id> --summary              # without input/output
chibitempo run list --status failed --workflow send-report --limit 20
chibitempo run list --unfinished                        # pending, running or suspended: what is in flight
chibitempo run list -s pending,suspended                # several statuses: comma-separated or -s repeated
chibitempo run list --all -o jsonl                      # every run (up to 10000), one per line
chibitempo run list --cursor <next_cursor>              # continue a listing
chibitempo run count --by-workflow
chibitempo run show <run-id>                            # history events; --follow tails until done
chibitempo run steps <run-id>                           # checkpoints with output / error
chibitempo run steps <run-id> -s waiting,retrying       # only the open steps: what it waits for
chibitempo run trace <run-id> --follow                  # the run and its child runs as a tree

# Wait
chibitempo run result <run-id> --timeout 5m             # prints the output; exit 1 if failed/cancelled
chibitempo run wait <id1> <id2> <id3> --timeout 10m     # one connection for all

# Control
chibitempo run signal <run-id> --name approve -i '{"by":"alice"}' --idempotency-key approve:1
chibitempo run cancel <run-id> --reason "wrong input"   # immediate; cascades to child runs; again: nothing changes
chibitempo run retry <run-id>                           # failed/cancelled -> resume
chibitempo run delete <run-id>                          # finished runs only; permanent

# Batch (filters instead of ids; --yes is required, --dry-run lists)
chibitempo run cancel --workflow send-report --status pending --dry-run
chibitempo run cancel --workflow send-report --status pending --yes
chibitempo run retry --status failed --workflow import --yes
chibitempo run cancel --unfinished --queue gpu --yes
chibitempo run delete --status completed --schedule nightly-backup --yes
```

Filters (`run list` and batch mode): `--status/-s`, `--workflow/-w`, `--queue/-q`,
`--schedule <schedule-id>`, `--parent <run-id>`; combined with AND. `--status` takes
several statuses (a run in any of them matches): `-s pending,suspended` or
`-s pending -s suspended`; `--unfinished` is `pending,running,suspended` and
`--finished` is `completed,failed,cancelled` (neither goes with `--status`). Batch
mode selects only runs the action applies to (cancel: unfinished; retry: failed,
cancelled; delete: finished); a `--status` it does not apply to at all, such as
`run cancel -s completed`, is exit 2. Aliases:
`runs` for `run`, `run get` for `run describe`, `run events` for `run show`,
`run terminate` for `run cancel`, `ls` for `list`, `--id` for `--idempotency-key`.

`--idempotency-key` plays the part of Temporal's workflow id: the run id is assigned
by the server, the key is yours. Keys are global across workflows.

What input does a workflow expect? The CLI cannot see the worker's code; look at a
recent run of it:
`chibitempo run list -w greet --limit 1 -o json | jq -r '.items[0].id'`, then
`chibitempo run describe <id> -o json | jq .input`.

## Schedules

```sh
chibitempo schedule create nightly-backup --cron '30 3 * * *' --tz Asia/Tokyo -w nightly-backup
chibitempo schedule update nightly-backup --cron '0 4 * * *'   # changes only what is given
chibitempo schedule upsert nightly-backup --cron '0 4 * * *' -w nightly-backup  # full replace (not the paused state), idempotent
chibitempo schedule describe nightly-backup
chibitempo schedule list
chibitempo schedule pause nightly-backup               # = toggle --pause
chibitempo schedule unpause nightly-backup             # = toggle --unpause (alias: resume); missed occurrences are not caught up
chibitempo schedule pause nightly-backup --reason "disk migration"   # stored as paused_reason until unpaused
chibitempo schedule toggle nightly-backup --pause --reason "disk migration"  # the same
chibitempo schedule trigger nightly-backup             # start a run now
chibitempo schedule delete nightly-backup              # runs it started are kept
```

Options of create / upsert: `--cron` (5 fields, 6 with seconds, `@daily`, ...),
`-w/--workflow`, `--timezone/--tz` (IANA, default UTC), `-q/--queue`, `-i/--input`,
`--input-file`, `--timeout` (of started runs; `0` = none), `--metadata`,
`--overlap skip|allow` (default skip: no new run while one of the schedule's runs is
unfinished), `--catchup-window` (default 1d), `--paused`. `upsert` replaces the
whole definition, so options not given get these defaults again, except the
paused state: without `--paused` an existing schedule stays as it is, paused
(with its `paused_reason`) or active; `--paused` pauses it, `schedule unpause`
resumes it. `update` takes the same options, each keeping its current value when
not given (no defaults apply), plus `--paused` / `--unpaused`. `create` fails
with exit 4 if the id exists; `update` fails with exit 3 if it does not.

A pause reason (1-1024 characters, no control characters) is kept in the
schedule's `paused_reason`, shown by `describe` and `list`. Pausing again without
`--reason` keeps it; unpausing (also `update --unpaused`) clears it, so `--reason`
with `--unpause` is exit 2.

`last_run_id` names the last run the schedule started, including by `schedule
trigger`; it stays after that run is deleted (then `run describe` on it is exit 3).
`last_fire_at` is set only by the cron schedule, not by `schedule trigger`.

## Other commands

```sh
chibitempo worker list                        # workers seen in the last few minutes
chibitempo worker deregister <worker-id>      # release the runs of a worker that died, at once
chibitempo server status
chibitempo server start-dev --port 0 --db ./dev.db
chibitempo api GET '/v1/runs?status=failed&limit=5'     # any endpoint; body as returned
chibitempo api POST /v1/runs -d '{"workflow":"send-report"}' --include   # {status, content_type, body}
chibitempo env list
chibitempo mcp                                # Model Context Protocol server on stdio
chibitempo guide                              # this guide; --skill prints the Claude Code skill
chibitempo commands --json                    # the command catalog
```

## JSON shapes

* Run: `{id, workflow, queue, status, attempt, idempotency_key, parent_run_id,
  parent_step_key, schedule_id, metadata, error, wake_at, timeout_ms, deadline_at,
  worker_id, lease_expires_at, lease_expiries, created_at, updated_at, started_at,
  completed_at, input, output}`; `error` is `{name, message, stack?, data?}` or null.
  Summaries (lists, `--summary`) have no `input` / `output`. `attempt`: see Concepts.
  `lease_expiries`: leases that expired in a row without progress (0 normally;
  absent from older servers).
* Step: `{key, kind, status, attempts, output, error, wake_at, signal, child_run_id,
  created_at, updated_at, completed_at, seq}`. Event: `{id, run_id, type, step_key, data, at}`.
  `run.retried` and `run.completed` events carry no data (`data: null`): the output
  is in the Run, the retried steps in the events that follow.
* Schedule: `{id, cron, timezone, workflow, queue, input, timeout_ms, metadata,
  overlap_policy, catchup_window_ms, paused, paused_reason, next_fire_at, last_fire_at,
  last_run_id, created_at, updated_at}` (`paused_reason`: null unless paused with a
  reason). Worker: `{worker_id, queue, workflows, active_leases, first_seen_at, last_seen_at}`.

What each command prints with `-o json`:

| Command | Output |
|---|---|
| `run start`, `schedule trigger` | `{run, created, dashboard_url}` (`created: false`: an existing run was returned for the idempotency key) |
| `run execute` | the final Run (`jsonl`: each event, then the final Run) |
| `run describe` | Run (or summary) |
| `run list` | `{items, next_cursor}` (`jsonl`: the items; `{"next_cursor"}` on stderr) |
| `run count` | `{total, counts: {pending, ...}, workflow?, workflows?: [{workflow, total, counts}]}` |
| `run show` | `{items, next_after}` (events; `jsonl`: the events, `{"next_after"}` on stderr) |
| `run steps` | `{items}` (`-s waiting,retrying`: only those statuses) |
| `run result` | the run's output value itself |
| `run wait` | `{runs, missing, pending}` (finished runs, unknown ids, unfinished ids) |
| `run cancel` / `retry` with one id | the Run; `run delete` with one id: `{deleted: true, run_id}` |
| several ids or batch mode | `{action, dry_run, matched, succeeded, failed, truncated, results: [{run_id, workflow, ok, status or error}]}` (dry run: `status` is the current one, `ok` whether the action applies) |
| `run signal` | `{signal_id, delivered_to_step, duplicate}` |
| `run trace` | `{run, children: [{run, children}]}` (plus `truncated: true` only if cut) |
| `schedule create/update/upsert/describe/pause/unpause/toggle` | Schedule; `schedule list`: `{items}`; `schedule delete`: `{deleted: true, schedule_id}` |
| `worker list` | `{items}` |
| `worker deregister` | `{released}` (ids of the runs that are pending again; `[]` if the worker held none) |
| `server status` | `{url, reachable, ready, auth, token_sent, version, uptime_ms, runs, schedules, workers, dashboard_url, degraded}` (`degraded`: null, or why the server refuses new work) |
| `api` | the response body as sent (numbers untouched); with `--include` `{status, content_type, body}` |

Errors of waits: `wait_timeout` and `command_timeout` carry `run_ids` (the
unfinished runs) or, for `run execute`, `run show --follow` and `run trace
--follow`, `run_id`.

## Recipes

* **Start exactly once**, even if the command is retried: pass `--idempotency-key`
  derived from the task (`report:u-1:2026-09`). The same key returns the same run
  (`created: false`, and a `note:` on stderr), whatever input you send: the stored
  run keeps its own input and a note says when yours differs; use a new key to
  start a run with other input. Keys are global: reusing one for another workflow
  is exit 4 (`idempotency_conflict`, the problem's `run_id` names the owner).
* **Signal exactly once**: `run signal ... --idempotency-key <key>`. Repeating it
  returns the first delivery (`duplicate: true`, exit 0), also after the run has
  finished, and with another payload too (the first payload wins); without a key
  a signal to a finished run is exit 4. The key names that one signal: using it
  for a signal of another name is exit 4 (`idempotency_conflict`).
* **Start and get the result**: `run execute ... --command-timeout 10m`, or
  `id=$(chibitempo run start -w x -o json | jq -r .run.id)` then
  `chibitempo run result "$id" --timeout 10m`.
* **Fan out**: start several runs with keys, then one `run wait <ids...> --timeout`.
  Exit 0 only if all completed; `pending` lists the unfinished ones on exit 124.
* **Investigate a failure**: `run describe <id>` (error), `run steps <id>` (which step
  failed, attempts, errors), `run show <id>` (history), `run trace <id>` (children).
  Then fix the cause and `run retry <id>`: completed steps are not repeated. In text
  mode `run describe` also shows `Lease expiries` when the run's leases expired
  several times in a row without progress (whatever runs it keeps dying), if the
  server reports it. Errors the server sets itself: `RunTimedOut` (the run's
  timeout; a run started without `--timeout` gets the workflow's own timeout when a
  worker that declares one claims it) and `LeaseExpiredRepeatedly` (the run's
  workers died that many times in a row while executing it: look for a crash or an
  out-of-memory kill in the worker's log before retrying).
* **A worker died** (killed, crashed, its machine gone): its runs stay `running`
  until their leases expire (30 s by default). `chibitempo worker deregister
  <worker-id>` (the id from `worker list` or the run's `worker_id`) makes them
  pending at once, and another worker resumes them from their last completed step.
  Only for a worker that is gone: a live one loses those runs, and a step it is
  executing may overlap with the new attempt. An unknown id releases nothing (exit 0).
* **Bulk operations**: run the batch command with `--dry-run` first, check the list,
  then repeat with `--yes`.
* **What is in flight?** `run list --unfinished` (add `-w`, `-q` to narrow it);
  `run count` gives the numbers per status.
* **Paging**: `run list` returns `next_cursor` when more runs match; pass it to
  `--cursor`, or use `--all` (stops at 10000 with a note on stderr). In `jsonl` mode
  the cursor is the `{"next_cursor": ...}` line on stderr.

## Pitfalls

* Nothing happens without a worker: a pending run with no matching worker (same
  workflow name and queue) waits forever. `run describe` shows `attempt: 0`; `run
  start`, `run execute`, `run describe` and a wait that ends while the run is pending
  print `note: no worker has polled queue "gpu" for workflow "transcode" recently`,
  and `run list -o text` shows it in INFO.
* Do not poll `run describe` in a loop; `run result`, `run wait` and `run execute`
  use long-polls.
* `run start --timeout` is the run's own deadline, not how long the CLI waits; use
  `run result --timeout` or `--command-timeout` to bound waiting.
* Exit 124 means "not finished yet", not failure: the run keeps going.
* `run cancel` stops a run immediately (Temporal's terminate) and cancels its child
  runs; cancelling a cancelled run again changes nothing, its reason included
  (exit 0; text output says it was already cancelled); `run delete` cannot be
  undone; batch mode acts on up to 10000 runs.
  In text output, steps still open when a run ended show as `abandoned`.
* Signals: `delivered_to_step: null` means the signal was buffered because the run
  is not waiting for that name (yet); if it waits for another name, a `note:` names
  it (a typo?). A delivered or buffered signal is permanent: `run retry` replays the
  same payload, it cannot be corrected or withdrawn. To recover from a wrong
  payload, cancel the run and start a new one (with a new idempotency key).
* `schedule upsert` replaces the whole definition (unset options fall back to
  defaults) but keeps the paused state unless `--paused` is given; `schedule
  update` keeps what you do not change.
* Child runs are retried through their parent (`run retry <child>` is exit 4 while
  the parent exists). Cancelling or failing a run with more than 256 descendants
  finishes the rest in the background within seconds; until then `run retry` of
  that run is exit 4 too.
* Payloads are JSON up to the server's body limit (default 4 MiB). The server
  handles only so many large bodies (64 KiB or more) at once; others wait, and after
  10 s get exit 6 with code `unavailable` (HTTP 503; the request was not processed).
* Exit 6 with code `insufficient_storage` (HTTP 507): the server's disk is nearly full
  (below its `--min-free-disk`). Until space is freed it refuses `run start`, `run
  signal` and `schedule trigger`, and fires no schedules; `run cancel`, `run
  delete`, schedule changes, workers finishing their runs and the retention purge
  go on.
  `server status` shows the reason (`degraded`).

## MCP

`chibitempo mcp` serves the same operations as Model Context Protocol tools on stdio:
`list_runs`, `get_run`, `start_run` (optionally `wait`), `wait_runs`, `cancel_run`,
`retry_run`, `delete_run`, `send_signal`, `list_steps`, `list_events`,
`list_schedules`, `get_schedule`, `upsert_schedule`, `pause_schedule`,
`resume_schedule`, `trigger_schedule`, `delete_schedule`, `list_workers`,
`get_stats`. `--read-only` offers only the tools that change nothing (calling
another says it is not available in read-only mode).

```sh
claude mcp add chibitempo -- chibitempo mcp
claude mcp add chibitempo -e CHIBITEMPO_URL=http://127.0.0.1:7777 -e CHIBITEMPO_AUTH_TOKEN_FILE="$HOME/.config/chibitempo/token" -- chibitempo mcp
```

The token file must be readable by the user the MCP client runs as; a systemd
server's `/etc/chibitempo/auth-token` is root's, so copy it (mode 0600) first.

* `--command-timeout` / `CHIBITEMPO_COMMAND_TIMEOUT` bound each tool call, not the
  server's lifetime; a wait ends a little before that deadline (0.5 s, or a
  quarter of a shorter limit) with the runs still unfinished, and a `note` says
  it was cut short (`wait_runs` and `start_run` alike).
* Results are the API's JSON, trimmed for the context window: lists, summaries,
  `wait_runs` and `start_run` leave out run inputs and the stack traces in `error`
  (`get_run` has them). A pending run comes with a `hint` when no worker serves its
  workflow on its queue.
* `start_run` with `wait`: if the run has not finished when the wait ends, `note`
  says so; if waiting fails, the result still has `run.id` and `created` plus
  `wait_error`: the run exists, do not start it again.
* Waits (`wait_runs` `timeout`, `start_run` `wait_timeout`) are `0s` to `1h`
  (default `30s`); longer values are rejected. With `_meta.progressToken` a wait
  sends `notifications/progress`; `notifications/cancelled` stops a call.
* At most 16 tool calls run at once; more wait in a queue, in order (up to 256;
  beyond that a call gets the retryable error `busy`); `ping` and cancellations
  are answered meanwhile. A cancelled queued call never runs; a cancelled running
  one frees its slot at once (a request it already sent may still finish in the
  background, up to its timeout). A request reusing the id of a call in progress
  is refused with id null.
* `list_runs` `status` is an array of statuses (`["pending","running","suspended"]`
  for everything in flight); one status string is accepted too. `list_steps`
  takes `status` the same way (`["waiting","retrying"]`: the open steps).
  `pause_schedule` takes an optional `reason`, stored as the schedule's
  `paused_reason`.
* Durations are strings with the CLI's units (`"500ms"`, `"30s"`, `"5m"`, `"1h30m"`,
  `"2d"`); a number is refused (`60` is not taken as milliseconds), except `0`.
  `input`, `metadata` and `payload` are JSON values, not JSON-encoded
  strings. To learn the input a workflow expects, `get_run` a recent run of it.
