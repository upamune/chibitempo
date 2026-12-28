---
name: chibitempo
description: Operate a chibitempo durable-execution server with the `chibitempo` CLI - start runs of workflows (jobs) and wait for their results, inspect failed runs (steps, history, errors), retry, cancel or signal them, manage cron schedules, check workers and server health. Use when the user mentions chibitempo, durable jobs/workflows/runs, chibitempo-shell jobs, or asks to trigger, debug or clean up background jobs on a machine running chibitempo.
---

# chibitempo

`chibitempo` is one binary: the server (`chibitempo serve`) and a client for it.
Workers (TypeScript SDK, `chibitempo-shell`) execute workflow code; the CLI starts,
inspects and controls **runs** (executions of a workflow) and **schedules**.

## Before you start

```sh
chibitempo server status        # exit 0: reachable, ready, token accepted
chibitempo worker list          # which workflows have workers (none: runs stay pending)
```

Connection comes from `CHIBITEMPO_URL` (default `http://127.0.0.1:7777`) and
`CHIBITEMPO_AUTH_TOKEN` / `CHIBITEMPO_AUTH_TOKEN_FILE`, or `--address`,
`--token-file`, `--env <name>`. A token is sent only to its own server: with
`--address` to another one, pass `--token-file` too (a 401 `hint` says so). Never
print or echo the token. With no server running, `chibitempo server start-dev`
starts a throwaway one (it blocks; run it in the background). For a persistent server
on Linux, follow `docs/agent-setup.md` or `docs/agent-setup.ja.md`
to verify the release binary and run it under systemd with a private token. Keep
existing databases intact and use a new path for incompatible versions. Do not
set `CHIBITEMPO_INSECURE_NO_AUTH` or publish the port beyond loopback unless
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
* Exact big numbers: only `chibitempo api GET /v1/...` prints the server's JSON
  unchanged; other commands round numbers beyond 64 bits.

## Common tasks

```sh
# Start and get the result
chibitempo run start -w send-report -i '{"userId":"u-1"}' --idempotency-key report:u-1 | jq -r .run.id
chibitempo run result <run-id> --timeout 2m            # prints the output JSON
chibitempo run execute -w send-report -i @input.json --command-timeout 2m   # start + follow

# What is in flight? (--status takes several: -s pending,suspended)
chibitempo run list --unfinished

# Why did it fail?
chibitempo run list --status failed --limit 10
chibitempo run describe <run-id>                       # .error
chibitempo run steps <run-id>                          # failed step, attempts, error
chibitempo run steps <run-id> -s waiting,retrying      # only what a suspended run waits for
chibitempo run show <run-id>                           # history events
chibitempo run trace <run-id>                          # child runs

# Fix and resume from the last completed step
chibitempo run retry <run-id>

# Control
chibitempo run signal <run-id> --name approve -i '{"ok":true}' --idempotency-key approve:<run-id>   # a retry returns duplicate:true; the key names this signal (another name: exit 4)
chibitempo run cancel <run-id> --reason "..."
chibitempo run cancel --workflow import --status pending --dry-run   # then --yes

# Schedules
chibitempo schedule list
chibitempo schedule create nightly --cron '0 3 * * *' --tz Asia/Tokyo -w nightly-backup
chibitempo schedule pause nightly --reason "disk migration"   # kept as paused_reason; schedule unpause nightly
chibitempo schedule trigger nightly
```

Anything else: `chibitempo guide` (full guide: every command, JSON shapes,
pitfalls), `chibitempo commands --json` (all options), `chibitempo api GET /v1/...`
(raw HTTP API).

## Install this skill

```sh
mkdir -p ~/.claude/skills/chibitempo                  # all projects
chibitempo guide --skill > ~/.claude/skills/chibitempo/SKILL.md
# or for one project: .claude/skills/chibitempo/SKILL.md in the repository
```

For MCP clients instead of the CLI: `claude mcp add chibitempo -- chibitempo mcp`.
