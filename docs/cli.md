# CLI and MCP server

**English** · [日本語](cli.ja.md) · [Documentation](README.md)

Use the same `chibitempo` binary to run a server and to control it from a terminal, script, or
coding agent. Run `chibitempo guide` for [examples and JSON responses](../src/cli/guide.md),
or `chibitempo commands --json` for a machine-readable command and option list.
See the [CLI specification](DESIGN.md#7-command-line-client-and-mcp-server-srccli-srcmcp) for details.

## Common commands

```sh
chibitempo server status
chibitempo run start -w send-report -i '{"userId":"u-1"}' --idempotency-key report:u-1
chibitempo run execute -w nightly-backup --command-timeout 30m
chibitempo run list --status failed -o json                # {"items": [...], "next_cursor": ...}
chibitempo run list --unfinished
chibitempo run list -s pending,suspended
chibitempo run describe <run-id>
chibitempo run steps <run-id>
chibitempo run steps <run-id> -s waiting,retrying
chibitempo run show <run-id> --follow
chibitempo run trace <run-id>
chibitempo run result <run-id> --timeout 5m
chibitempo run wait <id1> <id2> --timeout 10m
chibitempo run signal <run-id> --name approve -i '{"ok":true}'
chibitempo run cancel <run-id> --reason 'wrong input'
chibitempo run retry <run-id>
chibitempo run cancel --workflow import --status pending --dry-run
chibitempo schedule create nightly --cron '30 3 * * *' --tz Asia/Tokyo -w nightly-backup
chibitempo schedule upsert nightly --cron '0 4 * * *' -w nightly-backup
chibitempo schedule pause nightly --reason 'Disk migration'
chibitempo worker list
chibitempo worker deregister <worker-id>
chibitempo api GET '/v1/runs?status=failed&limit=5'
```

`run execute` starts a run, streams its history, and prints the result. Use `run describe --summary`
to omit large inputs and outputs, `run show --follow` to watch events, or `run trace` to include child runs.
Use `worker deregister` only after a worker has stopped. It immediately releases that worker's leases.

`run list` and batch `cancel`, `retry`, and `delete` combine `--status`, `--workflow`, `--queue`,
`--schedule`, and `--parent` with AND. Multiple statuses match any listed value.
`--unfinished` means `pending,running,suspended`. `--finished` means `completed,failed,cancelled`.

Preview batches with `--dry-run`, then use `--yes` to apply. Cancel accepts unfinished runs, retry
accepts failed or cancelled runs, and delete accepts finished runs. An incompatible filter or missing
confirmation exits with 2. `schedule upsert` replaces the definition and preserves pause state unless
you specify `--paused`. Use `schedule unpause` or `schedule resume` to clear a pause and its reason.

Plural forms such as `runs`, `schedules`, and `workers` work too. Client options can appear before or
after a client command. Use server options after `serve`.

## Scripts and agents

- Commands have no prompts or pager. `-o` or `--output` accepts `auto`, `text`, `json`, `jsonl`, and
  `none`. The default prints a table in a terminal and JSON in a pipe. JSON preserves API field
  names and ordering or wraps the response in a [command-specific object](../src/cli/guide.md#json-shapes).
  Use `jsonl` for one value per line in a list or stream.
- Errors go to stderr. In JSON mode a single line contains `{"error":{"code":"not_found","status":404,"message":"..."}}`
  and any problem details such as `type`, `title`, `detail`, and `run_id`. A `note:` line can explain
  missing workers, reused keys with different inputs, or a mismatch between sent and awaited signals.
- Pass JSON for `--input`, `--metadata`, and `--data` inline, as `@filename`, or via `-` for stdin.
  The CLI validates JSON before sending it.
- Durations use integers with lowercase units `d`, `h`, `m`, `s`, and `ms`, once each in descending
  order. Examples include `30s`, `5m`, and `1h30m`. Timestamps use RFC 3339.
- Reads, waits, and idempotent writes retry transient connection failures, timeouts, and HTTP 408,
  429, or 502–504 with backoff. Without an idempotency key, starts and signals retry only if the
  request could not have arrived, such as a refused connection.
- Only 2xx responses succeed. The CLI refuses redirects to protect tokens and suggests a new
  `--address`. Set `--command-timeout` to limit the entire command.

See [Conventions](../src/cli/guide.md#conventions) for deadlines, large integers, escaping, and closed pipes.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | A run awaited by `run execute`, `run result`, or `run wait` failed or was cancelled |
| 2 | Invalid arguments or input, or HTTP 400, 405, or 413 |
| 3 | Resource missing (404) |
| 4 | Conflict (409), including invalid state, lost lease, key conflict, or an existing schedule on create |
| 5 | Authentication or authorization failure (401 or 403) |
| 6 | Network or server error, including 5xx, 408, 429, redirects, refused connections, or request timeouts |
| 124 | Wait or command deadline expired. The run continues. |

For code 6, check the error name. A `response_unreadable` write succeeded, so avoid repeating it.
`insufficient_storage` (507) means the server lacks disk space for new runs, signals, or manual triggers.

## Connections and tokens

| Flag | Environment | Default |
|---|---|---|
| `--address` or `--url` | `CHIBITEMPO_URL` | `http://127.0.0.1:7777` |
| `--token` | `CHIBITEMPO_AUTH_TOKEN` | Unset |
| `--token-file` | `CHIBITEMPO_AUTH_TOKEN_FILE` | Unset |
| `--env` | `CHIBITEMPO_ENV` | Unset |
| `--command-timeout` | `CHIBITEMPO_COMMAND_TIMEOUT` | Unset |
| `-o` or `--output` | `CHIBITEMPO_OUTPUT` | `auto` |
| `--time-format` | `CHIBITEMPO_TIME_FORMAT` | `relative`, also accepts `iso` or `raw` |
| `--color` | `CHIBITEMPO_COLOR` | `auto`, respects `NO_COLOR` |

The SDK and shell worker share the connection variables. Tokens stay out of output and errors.
Prefer `--token-file` because command-line values may appear in process listings.

Save a target with `chibitempo env set prod --url https://jobs.example.com --token-file /etc/chibitempo/token`.
Select it with `--env prod` or `CHIBITEMPO_ENV=prod`. Flags take precedence over the selected
environment, then environment variables. Settings live in `~/.config/chibitempo/cli.json` with
mode 0600. Set `XDG_CONFIG_HOME` to change the base directory or `CHIBITEMPO_CONFIG_FILE` to
override the path. Only an explicit `--token` stores the token itself.

Tokens are scoped to the configured URL. Changing `--address` to another server requires an explicit
`--token` or `--token-file`. Check the `hint` on a 401. The CLI warns before sending a token over
plain HTTP to a non-loopback host.

### HTTPS and name resolution

All builds can connect to a TLS reverse proxy using the OS trust store. Environments without a CA
store, including the minimal container image, cannot verify HTTPS connections. Blood's TLS implementation
has not undergone a third-party audit. An SSH tunnel to loopback is another option.
`localhost` goes directly to loopback. Other names use OS resolution. Static builds use
`/etc/hosts` and DNS and do not load NSS plugins such as mDNS.

## Temporal CLI equivalents

chibitempo uses server-generated run IDs and separate idempotency keys. It has no namespaces.
Filter runs with flags.

| Temporal CLI | chibitempo |
|---|---|
| `temporal server start-dev` | `chibitempo server start-dev` |
| `temporal workflow start --type T --task-queue Q --workflow-id ID --input '{...}'` | `chibitempo run start -w T -q Q --idempotency-key ID -i '{...}'` |
| `temporal workflow execute ...` | `chibitempo run execute ...` |
| `temporal workflow describe -w ID` | `chibitempo run describe <run-id>` |
| `temporal workflow list --query '...'` | `chibitempo run list --status ... --workflow ... --queue ...` |
| `temporal workflow count` | `chibitempo run count [--by-workflow]` |
| `temporal workflow show -w ID --follow` | `chibitempo run show <run-id> --follow` |
| `temporal workflow result -w ID` | `chibitempo run result <run-id>` |
| `temporal workflow trace -w ID` | `chibitempo run trace <run-id>` |
| `temporal workflow signal -w ID --name N --input '{...}'` | `chibitempo run signal <run-id> --name N -i '{...}'` |
| `temporal workflow cancel` / `terminate` | `chibitempo run cancel` |
| `temporal workflow reset` | `chibitempo run retry` |
| `temporal workflow delete` | `chibitempo run delete` |
| `temporal workflow cancel --query '...' --yes` | `chibitempo run cancel --status ... --workflow ... --yes` |
| `temporal schedule create / update / describe / list / delete / toggle / trigger` | `chibitempo schedule ...` |
| `temporal task-queue describe` | `chibitempo worker list` |
| `temporal operator cluster health` | `chibitempo server status` |
| `temporal env set / get / list / delete` | `chibitempo env set / get / list / delete` |

`--id` is an alias for `--idempotency-key`. `run cancel` terminates immediately and accepts
the alias `run terminate`. `run retry` resumes at the failed step. For schedules, you can also
use `upsert`, `pause`, and `unpause`.

## MCP server

`chibitempo mcp` runs a Model Context Protocol server over stdio using JSON-RPC 2.0.
It shares CLI operations and returns API JSON in `structuredContent`. Each tool declares a
JSON Schema and `readOnlyHint`, `destructiveHint`, and `idempotentHint`. Pass `--read-only`
to expose only read operations.

| Area | Tools |
|---|---|
| Runs | `list_runs`, `get_run`, `start_run`, `wait_runs`, `cancel_run`, `retry_run`, `delete_run`, `send_signal`, `list_steps`, `list_events` |
| Schedules | `list_schedules`, `get_schedule`, `upsert_schedule`, `pause_schedule`, `resume_schedule`, `trigger_schedule`, `delete_schedule` |
| Server | `list_workers`, `get_stats` |

For Claude Code, choose one of these registrations.

```sh
claude mcp add chibitempo -- chibitempo mcp                     # Claude Code
claude mcp add chibitempo -e CHIBITEMPO_URL=http://127.0.0.1:7777 \
  -e CHIBITEMPO_AUTH_TOKEN_FILE="$HOME/.config/chibitempo/token" -- chibitempo mcp --read-only
```

If the binary is outside `PATH`, use its absolute path after `--`. The user running Claude Code
must be able to read the token file. For a root-owned system token, follow the
[systemd instructions](operations.md#systemd) to create a user copy.

Other clients can use this stdio server configuration.

```json
{"command":"chibitempo","args":["mcp"],"env":{"CHIBITEMPO_URL":"http://127.0.0.1:7777"}}
```

- The server runs up to 16 tools concurrently and queues another 256. Additional requests get a
  retryable `busy` error. Ping and cancellation remain responsive. `--command-timeout` applies per call.
- `notifications/cancelled` removes queued work or frees an active slot immediately. An HTTP
  request already sent can finish in the background. The server discards its result and sends no reply.
- Lists, summaries, `wait_runs`, and `start_run` omit inputs and error stacks. Use `get_run` for details.
  Pending runs without a worker include a `hint`. If waiting after `start_run` fails, use `run.id`,
  `created`, and `wait_error` to inspect the existing run before starting another.
- `list_runs` and `list_steps` accept a status string or array. `pause_schedule` accepts an optional
  `reason` saved as `paused_reason` until resumption.
- Use CLI duration strings. Only zero can be a bare number. `wait_runs` and `start_run` with `wait`
  accept zero to one hour. Supply `_meta.progressToken` for `notifications/progress`.

See the [MCP guide](../src/cli/guide.md#mcp) and [MCP specification](DESIGN.md#mcp-server)
for validation, batches, request IDs, and shutdown.

## Claude Code skill

The [skill](../skills/chibitempo/SKILL.md) describes safe CLI use, common workflows, and exit codes.
The first two commands install the embedded skill for all projects. The last installs a project
copy from the repository instead.

```sh
mkdir -p ~/.claude/skills/chibitempo
chibitempo guide --skill > ~/.claude/skills/chibitempo/SKILL.md
mkdir -p .claude/skills/chibitempo && cp skills/chibitempo/SKILL.md .claude/skills/chibitempo/
```
