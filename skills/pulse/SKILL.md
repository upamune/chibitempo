---
name: pulse
description: Operate a Pulse durable-execution server with the `pulse` CLI - start runs of workflows (jobs) and wait for their results, inspect failed runs (steps, history, errors), retry, cancel or signal them, manage cron schedules, check workers and server health. Use when the user mentions Pulse, durable jobs/workflows/runs, pulse-shell jobs, or asks to trigger, debug or clean up background jobs on a machine running Pulse.
---

# Pulse

`pulse` is one binary: the server (`pulse serve`) and a client for it.
Workers (TypeScript SDK, `pulse-shell`) execute workflow code; the CLI starts,
inspects and controls **runs** (executions of a workflow) and **schedules**.

## Before you start

```sh
pulse server status        # exit 0: reachable, ready, token accepted
pulse worker list          # which workflows have workers (none: runs stay pending)
```

Connection comes from `PULSE_URL` (default `http://127.0.0.1:7777`) and
`PULSE_AUTH_TOKEN` / `PULSE_AUTH_TOKEN_FILE`, or `--address`,
`--token-file`, `--env <name>`. A token is sent only to its own server: with
`--address` to another one, pass `--token-file` too (a 401 `hint` says so). Never
print or echo the token. With no server running, `pulse server start-dev`
starts a throwaway one (it blocks; run it in the background). For a persistent server
on Linux, follow `docs/agent-setup.md` or `docs/agent-setup.ja.md`
to verify the release binary and run it under systemd with a private token. Keep
existing databases intact and use a new path for incompatible versions. Do not
set `PULSE_INSECURE_NO_AUTH` or publish the port beyond loopback unless
the user asked.

## Rules

* Output is JSON whenever stdout is not a terminal; errors are one JSON line on
  stderr: `{"error":{"code","status","message","hint"?,...}}`; other stderr lines
  starting with `note:` matter (no worker for the run, the run waits for another
  signal name, an existing run returned for the idempotency key). Branch on the
  exit code: 0 ok, 1 run failed/cancelled, 2 bad arguments, 3 not found,
  4 conflict, 5 auth, 6 server/connection (code `response_unreadable`: it
  happened, do not repeat; code `insufficient_storage`: the server's disk is
  nearly full and it refuses new runs and signals until space is freed, tell
  the user), 124 wait timed out (the run keeps going).
* Starting something that must not happen twice: always `--idempotency-key`.
* Waiting: `run result --timeout`, `run wait ... --timeout` or `run execute`
  (with `--command-timeout`; `-o jsonl` to see events live), never a loop of
  `run describe`. Keep waits shorter than your tool-call timeout and wait again
  on exit 124.
* Destructive: `run cancel`, `run delete`, `schedule delete`, `worker deregister`
  (for a worker that died: its runs resume elsewhere at once; a live worker loses
  them), and every batch operation (filters + `--yes`). Run batches with `--dry-run` first and confirm with
  the user before `--yes` unless they asked for exactly that. Signals cannot be
  taken back: check the name the run waits for (`run describe`) before sending.
* JSON arguments: inline, `@file` or `-` (stdin). Durations: numbers with `ms`,
  `s`, `m`, `h`, `d` only, each unit once, largest first (`30s`, `5m`, `1h30m`;
  `5M` and `1h1h` are errors).
* Input shape of a workflow: look at a recent run (`run list -w <name> --limit 1`,
  then `run describe <id>`).
* Exact big numbers: only `pulse api GET /v1/...` prints the server's JSON
  unchanged; other commands round numbers beyond 64 bits.

## Common tasks

```sh
# Start and get the result
pulse run start -w send-report -i '{"userId":"u-1"}' --idempotency-key report:u-1 | jq -r .run.id
pulse run result <run-id> --timeout 2m            # prints the output JSON
pulse run execute -w send-report -i @input.json --command-timeout 2m   # start + follow

# What is in flight? (--status takes several: -s pending,suspended)
pulse run list --unfinished

# Why did it fail?
pulse run list --status failed --limit 10
pulse run describe <run-id>                       # .error
pulse run steps <run-id>                          # failed step, attempts, error
pulse run steps <run-id> -s waiting,retrying      # only what a suspended run waits for
pulse run show <run-id>                           # history events
pulse run trace <run-id>                          # child runs

# Fix and resume from the last completed step
pulse run retry <run-id>

# Control
pulse run signal <run-id> --name approve -i '{"ok":true}' --idempotency-key approve:<run-id>   # a retry returns duplicate:true; the key names this signal (another name: exit 4)
pulse run cancel <run-id> --reason "..."
pulse run cancel --workflow import --status pending --dry-run   # then --yes

# Schedules
pulse schedule list
pulse schedule create nightly --cron '0 3 * * *' --tz Asia/Tokyo -w nightly-backup
pulse schedule pause nightly --reason "disk migration"   # kept as paused_reason; schedule unpause nightly
pulse schedule trigger nightly
```

Anything else: `pulse guide` (full guide: every command, JSON shapes,
pitfalls), `pulse commands --json` (all options), `pulse api GET /v1/...`
(raw HTTP API).

## Install this skill

```sh
mkdir -p ~/.claude/skills/pulse                  # all projects
pulse guide --skill > ~/.claude/skills/pulse/SKILL.md
# or for one project: .claude/skills/pulse/SKILL.md in the repository
```

For MCP clients instead of the CLI: `claude mcp add pulse -- pulse mcp`.
