# Operations guide

**English** · [日本語](operations.ja.md) · [Documentation](README.md)

> This page covers the released server. This branch requires a fresh database and disables `backup` and `restore`. See [the bsqlite comparison](bsqlite.md).

- [Configuration](#configuration) and [security](#security)
- [systemd](#systemd) and [Docker](#docker)
- [Crashes and leases](#crashes-and-leases) and [resource contention](#resource-contention)
- [Backup and restore](#backup-and-restore)
- [Metrics and health checks](#metrics-and-health-checks) and [free disk space](#free-disk-space)
- [Retention and upgrades](#retention-and-upgrades)

## Configuration

Every `chibitempo serve` flag has an environment variable. For client options, see [Connections and tokens](cli.md#connections-and-tokens).

| Flag | Environment variable | Default | Effect |
|---|---|---|---|
| `--listen` | `CHIBITEMPO_LISTEN` | `127.0.0.1:7777` | Bind address and port. |
| `--db` | `CHIBITEMPO_DB` | `chibitempo.db` | SQLite database path. The server creates the file on first use. |
| `--auth-token` | `CHIBITEMPO_AUTH_TOKEN` | unset | Bearer token for authenticated requests. |
| `--auth-token-file` | `CHIBITEMPO_AUTH_TOKEN_FILE` | unset | Read the token from a file, for example a systemd credential. |
| `--insecure-no-auth` | `CHIBITEMPO_INSECURE_NO_AUTH` | off | Explicitly allow unauthenticated access on a non-loopback address. |
| `--allowed-hosts` | `CHIBITEMPO_ALLOWED_HOSTS` | unset | Comma-separated Host allowlist for requests without a token. |
| `--max-connections` | `CHIBITEMPO_MAX_CONNECTIONS` | `256` | Concurrent connections. The server raises the open-file limit if possible and caps connections accordingly. Each long poll holds a thread. |
| `--synchronous` | `CHIBITEMPO_SYNCHRONOUS` | `full` | SQLite sync mode. Use `full` for durability across power loss. With `normal`, recent commits can be lost. |
| `--cache-size-kib` | `CHIBITEMPO_CACHE_SIZE_KIB` | `4096` | SQLite page cache per connection in KiB. |
| `--mmap-size-mib` | `CHIBITEMPO_MMAP_SIZE_MIB` | `0` | Memory-mapped SQLite I/O in MiB. Zero disables it. |
| `--read-connections` | `CHIBITEMPO_READ_CONNECTIONS` | `2` | Connections for reads. |
| `--threads` | `CHIBITEMPO_THREADS` | `2` | Accepted for compatibility. The server sizes the thread pool automatically. |
| `--lease-timeout` | `CHIBITEMPO_LEASE_TIMEOUT` | `30s` | Default lease duration. Workers can override it with `leaseMs`. |
| `--retention` | `CHIBITEMPO_RETENTION` | `30d` | How long to keep finished runs. Set to `0` to keep them indefinitely. |
| `--max-body-bytes` | `CHIBITEMPO_MAX_BODY_BYTES` | `4194304` | Maximum request body size in bytes. |
| `--max-inflight-body-bytes` | `CHIBITEMPO_MAX_INFLIGHT_BODY_BYTES` | `33554432` | Total budget for concurrent bodies of at least 64 KiB. Wait up to 10 seconds for space. Zero disables the limit. |
| `--body-deadline` | `CHIBITEMPO_BODY_DEADLINE` | `60s` | Deadline for receiving a body. Expired requests get HTTP 408. Zero disables the deadline. |
| `--min-free-disk` | `CHIBITEMPO_MIN_FREE_DISK` | `256MiB` | Minimum free disk space. Below this limit the server rejects new work with HTTP 507. Zero disables the check. |
| `--max-history-bytes` | `CHIBITEMPO_MAX_HISTORY_BYTES` | `33554432` | Per-run byte limit for recorded step results and errors. |
| `--max-lease-expiries` | `CHIBITEMPO_MAX_LEASE_EXPIRIES` | `5` | Consecutive lease expiries before failing a run. Zero disables this check. |
| `--no-lease-grace` | `CHIBITEMPO_NO_LEASE_GRACE` | off | Skip the grace period for active leases on restart. |
| `--dispatch-order` | `CHIBITEMPO_DISPATCH_ORDER` | `fair` | Choose `fair` or `fifo` for dispatch. |
| `--min-retry-delay` | `CHIBITEMPO_MIN_RETRY_DELAY` | `1s` | Lower bound on the retry delay. Use `0` to remove the floor. |
| `--no-ui` | `CHIBITEMPO_NO_UI` | off | Disable the embedded dashboard. |
| `--log-format` | `CHIBITEMPO_LOG_FORMAT` | `text` | Choose `text` or `json`. |
| `--log` | `CHIBITEMPO_LOG` | `info` | Log filter. Takes precedence over `RUST_LOG`. Invalid filters prevent startup. |

For connection sizing and file descriptor limits, see [HTTP server](DESIGN.md#http-server).
A large request can use four to six times its body size during processing. The default 32 MiB budget
admits about eight 4 MiB requests concurrently. Smaller polls and heartbeats bypass this wait.
If the budget stays full for ten seconds, the server returns `503 unavailable` with `Retry-After: 1` before processing the request.
Workers retry automatically. If you raise `--max-body-bytes`, review both the aggregate budget and the host's memory limit.

## Security

For a non-loopback listener, provide `--auth-token` or `--auth-token-file`.
Only an explicit `--insecure-no-auth` permits unauthenticated access off loopback.
Without a token, any local process can submit jobs, including configured shell jobs.

In token-free mode the server checks `Sec-Fetch-Site` and `Origin` on state changes.
It returns HTTP 403 for cross-origin writes or a `Host` outside localhost, IP literals, and `--allowed-hosts`.
Connection limits and header, idle, and body timeouts bound HTTP resource use.
The API reference at `/docs` uses a dedicated content security policy and pins its CDN script by version and integrity hash.
Read about [dashboard token storage](web-ui.md#api-token) and [shell input restrictions](../sdk/typescript/README.md#shell-security).

## systemd

The [server unit](../deploy/systemd/chibitempo.service) uses `DynamicUser`, `StateDirectory`, a sandbox, and a memory limit.
Run the following from a checkout with `make static` complete. For an existing installation, keep the current token.
Generate a token only for a new installation.

```sh
sudo install -m 0755 build/static/chibitempo /usr/local/bin/chibitempo
sudo install -d -m 0755 /etc/chibitempo
if ! sudo test -f /etc/chibitempo/auth-token; then
  openssl rand -hex 32 | sudo install -m 0600 /dev/stdin /etc/chibitempo/auth-token
fi
sudo install -m 0644 deploy/systemd/chibitempo.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now chibitempo
printf 'Authorization: Bearer %s\n' "$(sudo cat /etc/chibitempo/auth-token)" | curl -H @- http://127.0.0.1:7777/v1/stats
```

`LoadCredential` reads `/etc/chibitempo/auth-token`. A missing file prevents startup with `243/CREDENTIALS`.
The TypeScript and shell units read the same file. On a deliberately unauthenticated single-user installation,
remove the `LoadCredential=` and `Environment=CHIBITEMPO_AUTH_TOKEN_FILE=` settings together.

For a local CLI or MCP client, make a private copy of the root-owned token and specify its path.

```sh
mkdir -p ~/.config/chibitempo
sudo install -o "$USER" -m 0600 /etc/chibitempo/auth-token ~/.config/chibitempo/token
CHIBITEMPO_AUTH_TOKEN_FILE=~/.config/chibitempo/token chibitempo server status
```

### TypeScript workers

The [template unit](../deploy/systemd/chibitempo-worker@.service) runs `worker.js` in `/opt/<instance>`.
For the [TypeScript example](quickstart.md#write-the-workflow-and-worker), copy the project including `node_modules`.
With Node.js 22.18 or later, supply the drop-in below when `systemctl edit` opens.

```sh
sudo cp -r ../my-jobs /opt/jobs
sudo install -m 0644 deploy/systemd/chibitempo-worker@.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl edit chibitempo-worker@jobs
sudo systemctl enable --now chibitempo-worker@jobs
```

```ini
# sudo systemctl edit chibitempo-worker@jobs
[Service]
ExecStart=
ExecStart=/usr/bin/env node worker.ts
```

If you compile with TypeScript 5.7 or later, use `rewriteRelativeImportExtensions` to change relative imports ending in `.ts` to `.js`.
Grant file access with `ReadWritePaths=` and `BindReadOnlyPaths=`. The unit includes examples.

### Shell workers

See [Run under systemd](shell-jobs.md#run-under-systemd) to install the [shell unit](../deploy/systemd/chibitempo-shell.service)
and expose the paths your commands need.

## Docker

For Compose, use the [agent setup instructions](agent-setup.md) and [compose.yaml](../deploy/docker/compose.yaml).
Set `CHIBITEMPO_IMAGE` to a published tag. The configuration mounts a secret file, drops all capabilities,
uses a read-only root filesystem, sets `no-new-privileges`, and limits memory and processes.

Each publish gets a Tokyo timestamp and a seven-character commit ID in the form `YYYYMMDDHHmm-abcdef0`.
Stable releases also get the full version, a `major.minor` tag, and `latest`. There is no `edge` or full-SHA tag.

```sh
docker pull "$CHIBITEMPO_IMAGE"
```

To build locally, export a private `CHIBITEMPO_AUTH_TOKEN` and run the following commands.

```sh
make docker

docker run -d --name chibitempo --restart unless-stopped \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  -p 127.0.0.1:7777:7777 -v chibitempo:/data \
  -e CHIBITEMPO_AUTH_TOKEN chibitempo:dev
```

The image uses `scratch`. It contains one static glibc binary and the license files in `/usr/share/doc/chibitempo/`.
There is no shell or package manager. The generic build runs without AVX2.
The original measurements were about 3.4 MB compressed, 7 MB unpacked, and 2 MiB idle memory.

- Container UID and GID are 65532. Keep `/data` writable by that user and on local storage.
  SQLite WAL relies on shared memory and locks. Avoid NFS and SMB.
- Inside the container the server binds to `0.0.0.0`. Supply `CHIBITEMPO_AUTH_TOKEN` or `CHIBITEMPO_AUTH_TOKEN_FILE`.
  Publish the host port on loopback. The container health check calls `chibitempo healthcheck`.
- Each long poll can take one thread. Set `--pids-limit` above `--max-connections`. When threads run out, requests queue and the server logs a warning.
- To back up the named container above, use `docker exec chibitempo chibitempo backup --db /data/chibitempo.db /data/backup.db`.
  Stop the server before restoring. Make the snapshot readable by UID 65532 and use the original data volume and image.
  For this local build, run `docker run --rm -v chibitempo:/data chibitempo:dev restore --db /data/chibitempo.db /data/backup.db`.

### Build and verify images

The [Docker workflow](../.github/workflows/docker.yml) tests the API, graceful shutdown, and refusal to start without credentials.
It scans configuration and secrets with Trivy and uploads `trivy-sarif`. Fixable high and critical findings fail the job.
This scan does not cover dependencies inside the static Blood binary.

Main pushes, release tags, and manual runs publish to GHCR with an SBOM, SLSA provenance,
a keyless cosign signature, and a GitHub attestation. Pull requests only build and test.
Set `IMAGE` to the exact published image you intend to run.

```sh
cosign verify "$IMAGE" \
  --certificate-identity-regexp 'https://github.com/upamune/chibitempo/' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
gh attestation verify "oci://$IMAGE" --owner upamune
```

The [Dependabot configuration](../.github/dependabot.yml) covers build image digests, action SHAs, and npm packages.
Routine updates have a seven-day cooldown. Security updates have none. Update Blood and vendored SQLite manually.

## Crashes and leases

Use the supplied `KillMode=mixed` units. Systemd stops the remaining cgroup before restarting a dead worker.
Outside systemd the Linux guard can stop a shell command's process group, but detached processes and children started directly with
`child_process` can survive. Prefer Ctrl+C, SIGTERM, or SIGHUP. A second signal to the shell worker skips the grace period.
A third force-stops commands.

With a 30-second lease, another worker typically takes over 20 to 30 seconds after a crash.
Tune `leaseMs` or `--lease` cautiously. Values under 20 seconds make false expiry more likely during host stalls.
If a worker will not return, check `worker_id` with `chibitempo run describe <run-id>`.
Then use `chibitempo worker deregister <worker-id>` to release its work in about a second.

Use a run timeout for jobs that might kill a worker. Crashes before a step result is saved do not consume `maxAttempts`.
Track claims through `StepContext.runAttempt` or `CHIBITEMPO_RUN_ATTEMPT`. Use `StepContext.idempotencyKey` or
`CHIBITEMPO_IDEMPOTENCY_KEY` for external effects. Write files to temporary paths before renaming and
[serialize overlapping attempts](shell-jobs.md#prevent-overlapping-attempts).

Keep `--synchronous full` for durability. Keep the clock synchronized. On machines without a reliable hardware clock,
enable `systemd-time-wait-sync` so `time-sync.target` precedes server startup.

## Resource contention

- Fair dispatch shares a queue among workflows, but long jobs can still occupy every worker slot.
  Set per-workflow `concurrency` or split backfills and long jobs into separate workers and queues.
  The SDK warns if multiple workflows share a worker without any limit. The shell worker reserves a slot when possible.
- Set both run and step timeouts. Heartbeats can keep a stuck run alive indefinitely.
  The worker advertises workflow timeouts to cover runs started through the CLI and UI without explicit timeouts.
  The SDK warns after 60 seconds outside a step or a context operation by default.
- Move CPU-heavy work to `worker_threads` or a subprocess. A blocked event loop pauses every run on that worker.
  The heartbeat thread renews leases for up to `maxEventLoopBlockMs`, five minutes by default.
  A stall longer than one third of `leaseMs` produces a warning.
- Avoid short intervals with `maxAttempts: Infinity`. The SDK warns with `CHIBITEMPO_RETRY_STORM`.
  Retention cannot clean up a run that never ends.
- Limit shell output with `logOutput: false` or `"stderr"`. The worker limits streaming to 100 lines per second per step
  and 250 overall. Linux commands use `oom_score_adj` 500. Keep the database separate from busy backup volumes.

| Supplied unit | Resource settings |
|---|---|
| `chibitempo.service` | `CPUWeight=200`, `IOWeight=200`, `MemoryLow=64M` |
| `chibitempo-shell.service` | `CPUWeight=20`, `IOWeight=20`, `OOMPolicy=continue`, `MemoryMax=1G`, `TasksMax=512` |
| `chibitempo-worker@.service` | `OOMPolicy=continue`, `MemoryMax=512M`, `TasksMax=256` |

Weights govern contention between units. `Nice=` and `IOSchedulingPriority=` affect priority within a unit.
For I/O weights, check for BFQ or io.cost. With `none` or `mq-deadline`, consider a device-specific latency target.
Adjust this example to the device and its measured latency.

```ini
# sudo systemctl edit chibitempo
[Service]
IODeviceLatencyTargetSec=/dev/mmcblk0 50ms
```

## Backup and restore

Use `backup` on the live database. It uses `VACUUM INTO` to take a consistent snapshot with mode 0600.
The systemd state directory requires root.

```sh
sudo install -d -m 0700 /backup
sudo chibitempo backup --db /var/lib/chibitempo/chibitempo.db /backup/chibitempo-$(date +%F).db
```

To restore, choose the snapshot first and stop the server. Never copy over the live file.
SQLite could apply an old WAL to the replacement.

```sh
sudo systemctl stop chibitempo
sudo chibitempo restore --db /var/lib/chibitempo/chibitempo.db /backup/chibitempo-2026-09-25.db
sudo systemctl start chibitempo
```

`restore` checks integrity and schema compatibility, cleans up `-wal` and `-shm`, and keeps the old file as `<db>.pre-restore`.
It atomically replaces the database with its original ownership and permissions. It refuses a live or locked database,
a symlink, an existing safety copy, or a blocked checkpoint. See [Database ownership and restore](DESIGN.md#48-database-ownership-backup-and-restore).

## Metrics and health checks

| Probe | What it checks |
|---|---|
| `GET /healthz` | Process liveness |
| `GET /readyz` | Database access. Check the response body for degraded operation. |
| `chibitempo healthcheck` | Container readiness |
| `chibitempo server status` | Readiness, token acceptance, version, run counts, and degraded status |

`GET /metrics` exposes Prometheus metrics, including these series.

```text
chibitempo_runs{status}
chibitempo_runs_created_total
chibitempo_runs_finished_total{status}
chibitempo_steps_completed_total
chibitempo_steps_retried_total
chibitempo_leases_expired_total
chibitempo_schedule_fires_total
chibitempo_db_write_batches_total
chibitempo_db_write_jobs_total
chibitempo_db_size_bytes
chibitempo_wal_size_bytes
chibitempo_disk_free_bytes
process_resident_memory_bytes
```

## Free disk space

Every ten seconds the server samples space available to unprivileged users on the database filesystem.
Below `--min-free-disk`, `/readyz` still returns HTTP 200 with `degraded: <reason>` so workers can drain work.

Starts, signals, and manual schedule triggers receive `507 insufficient_storage` with `Retry-After: 10`.
Automatic firings pause. On recovery, only the latest missed occurrence within the catch-up window fires.
Polls, heartbeats, step and run outcomes, release, cancellation, retry, deletion, deregistration, schedule edits,
and retention continue. This lets workers register schedules and finish existing work.

Watch `chibitempo_disk_free_bytes` and the transition logs. Free space on the volume, shorten retention,
or remove unneeded runs after checking what you will delete. A completely full disk can also block cleanup writes.

## Retention and upgrades

The server deletes expired terminal runs with their steps and events. It gradually returns unused space to the OS.
Back up before upgrading. The new binary migrates the schema on startup using `PRAGMA user_version`.

### Restart grace

Before collecting expired leases at startup, the server extends running leases by their individual lease durations.
A live worker can reconnect and continue a long step. Recovery for a dead worker can take one extra lease period.

The server checks its clock every second. If a check runs at least one second late, it logs a warning and
extends leases before collection. This covers VM pauses, swap stalls, SIGSTOP, and forward clock jumps.
Use `--no-lease-grace` to disable both startup and stall grace.

### Runs that crash workers

The server tracks consecutive expiries in `lease_expiries` and `run.lease_expired` events under `consecutive`.
Recording a step, suspending, releasing, or finishing resets the count. Heartbeats alone leave it unchanged.

1. The first expiry requeues immediately.
2. Subsequent expiries delay dispatch by 5, 10, 20, then 40 seconds, doubling up to five minutes.
3. At `--max-lease-expiries`, five by default, the run fails with `LeaseExpiredRepeatedly`.
   Children are cancelled and the parent receives the failure. A manual retry resets the count.

A crash can affect unrelated runs in the same process. After two consecutive expiries, the server
assigns at most one suspect run per worker until it makes progress or loses its lease.
With a limit of two, suspicion starts after one expiry. Other jobs can continue alongside the suspect.
Isolate risky workflows in separate worker processes. Use `--max-lease-expiries 0` to keep backoff without automatic failure.
