# Run shell jobs with chibitempo-shell

**English** · [日本語](shell-jobs.ja.md) · [Documentation](README.md)

Turn an existing script into a workflow by naming each command. The worker saves completed commands,
retries failed ones with exponential backoff, and resumes at the interrupted step after a crash.
Use cron schedules, cancellation, and the [dashboard](web-ui.md) without writing TypeScript.

## Install

Install Node.js 22 or later and run `npm install chibitempo`. The package includes `chibitempo-shell`.
Use `npx chibitempo-shell` in the project directory or [install a service](#run-under-systemd).

## Define a job

Save this example as `jobs.json`. It expects a source directory at `/srv/app/data`, a writable
`/var/backups/app` directory, and an rclone remote named `offsite`. It runs at 03:30 in Tokyo.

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

## Validate and run

Validate the file before you start a worker. The worker registers the schedules when it starts.

```sh
npx chibitempo-shell validate --config jobs.json
npx chibitempo-shell --config jobs.json
```

In another terminal, start the job once and wait for the result. The exit code indicates the outcome.

```sh
npx chibitempo-shell start nightly-backup --config jobs.json --wait
```

## What happens to commands

A string runs under `/bin/sh -c`. An array starts a program directly.
Each command gets a process group. Cancellation, timeout, and worker shutdown send SIGTERM to that group,
then SIGKILL after the grace period. During a normal shutdown the worker finishes stopping the command before
returning the run. It starts no new steps. An interruption for shutdown does not count as a failure.

On Linux, `chibitempo-guard` watches a pipe to the worker. If the worker dies, the guard signals the group,
then force-stops survivors after `killGracePeriod`. Keep that period shorter than `--lease`.
Commands run with `oom_score_adj` set to 500 so the kernel tends to kill them before the worker.

A command that ends also stops remaining group members. If a process must outlive the step,
detach it with `setsid -f -w sh -c 'cmd </dev/null >/dev/null 2>&1 &' </dev/null >/dev/null 2>&1`.
The `-w` prevents cleanup before detachment. Read about [command execution](../sdk/typescript/README.md#command-execution) before doing this.

### Output and attempts

The result records the exit code, duration, and tails of stdout and stderr. Each tail defaults to 4 KiB (`outputTailBytes`).
Failures raise `ShellCommandFailed` with the exit information, signal, and tails. Find them in the run details.

The worker streams up to 100 lines per second per step, with bursts of 1,000, and up to 250 lines per second overall.
It discards excess lines and reports counts every five seconds, such as `1234 lines suppressed (stdout)`.
Set `logOutput` to `"stderr"` or `false` to limit streaming. This leaves the stored tails unchanged.

Use `CHIBITEMPO_RUN_ID`, `CHIBITEMPO_STEP_KEY`, and `CHIBITEMPO_IDEMPOTENCY_KEY` to identify the work.
`CHIBITEMPO_ATTEMPT` counts step attempts with recorded outcomes. A crash can leave this number unchanged.
`CHIBITEMPO_RUN_ATTEMPT` counts claims of the run, including a new claim after a crash.

When several jobs share a queue, a job without its own `concurrency` gets at most `--concurrency` minus one slots, with a minimum of one.
The worker warns about jobs with no job or step timeout because a stuck command can occupy a slot indefinitely.

### Inputs and other jobs

Only variables in `inputEnv` can be set by run input such as `start -e KEY=VALUE`.
Keep variables that control program loading, such as `PATH` and `LD_PRELOAD`, out of that list.
To restrict values, use a pattern such as `{ "KEEP": "[1-9][0-9]{0,2}" }`.
Quote expansions. Keep untrusted input out of `eval` and arithmetic expressions.

A step can call `chibitempo-shell start other-job`. The worker supplies `CHIBITEMPO_URL`,
`CHIBITEMPO_AUTH_TOKEN_FILE`, and `CHIBITEMPO_SHELL_CONFIG`. The new run uses the other job's queue and timeout.
In TypeScript, import `defineShellWorkflow` from `chibitempo/shell`.

## Prevent overlapping attempts

A paused worker can outlive its lease. A command can also survive its worker, particularly if it ignores SIGTERM or
leaves its process group. Concurrent attempts that write the same file can corrupt a backup even if both exit successfully.

Use `/usr/local/bin/archive.sh` as the archive step's `run` command. Acquire the lock before testing for an existing output.
Publish a complete archive with `mv`.

```sh
#!/bin/sh
set -eu
exec 9>"${LOCK_DIR:-/tmp}/chibitempo-$(printf %s "$CHIBITEMPO_IDEMPOTENCY_KEY" | tr / _).lock"
flock 9
out="$BACKUP_DIR/data-$CHIBITEMPO_RUN_ID.tar.gz"
[ -s "$out" ] && exit 0
tar -czf "$out.tmp" -C "$SOURCE" .
mv "$out.tmp" "$out"
```

Every process that inherits descriptor 9 keeps the lock, including an orphaned `tar`.
All workers that can run the step must see the same lock file. With `PrivateTmp=yes`, `/tmp` works within one systemd unit.
For separate units or manually started workers, allow a shared directory with `ReadWritePaths=` and set `LOCK_DIR`.
For external API calls, pass `CHIBITEMPO_IDEMPOTENCY_KEY` to the service.

## Run under systemd

The [shell service](../deploy/systemd/chibitempo-shell.service) loads `/etc/chibitempo/jobs.json`.
Create the [server token](operations.md#systemd) first. The unit requires `/etc/chibitempo/auth-token`.

```sh
sudo npm install --prefix /opt/chibitempo-shell chibitempo
sudo install -D -m 0644 jobs.json /etc/chibitempo/jobs.json
/opt/chibitempo-shell/node_modules/.bin/chibitempo-shell validate --config /etc/chibitempo/jobs.json
sudo install -m 0644 deploy/systemd/chibitempo-shell.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now chibitempo-shell
```

The unit passes the token through `LoadCredential` and `CHIBITEMPO_AUTH_TOKEN_FILE`.
It uses `KillMode=mixed` to let commands stop before returning the run.
By default a temporary user has a private `/tmp` and `/var/tmp` and a state directory at `/var/lib/chibitempo-shell`.

For writes elsewhere, use `sudo systemctl edit chibitempo-shell`. Choose an account that already has the needed permissions.
`ReadWritePaths` changes the sandbox view. File permissions still apply.
Use `BindPaths` for host paths under `/var/tmp` and `BindReadOnlyPaths` for read-only sources.

```ini
# sudo systemctl edit chibitempo-shell
[Service]
DynamicUser=no
User=backup
ReadWritePaths=/var/backups/app
BindPaths=/var/tmp/app-scratch
BindReadOnlyPaths=/srv/app/data
```

The sandbox allows group changes by tools such as `cp -a`. Blocked system calls return EPERM.
Restart with `sudo systemctl restart chibitempo-shell` after editing the job file. The new worker resumes interrupted work.

Systemd cleans up the whole cgroup before restart, even after a worker crash. Outside systemd, use Ctrl+C or SIGTERM.
A second signal skips the grace period and a third force-stops commands. After SIGKILL the run must wait for lease expiry.
The service uses `OOMPolicy=continue`, `CPUWeight=20`, and `IOWeight=20` to [limit resource contention](operations.md#resource-contention).

## Reference

- [Job and step fields](../sdk/typescript/README.md#job-file)
- [Process groups, output, and environment](../sdk/typescript/README.md#command-execution)
- [CLI flags and exit codes](../sdk/typescript/README.md#shell-cli)
- [Input restrictions and tokens](../sdk/typescript/README.md#shell-security)
- [Backup, cleanup, and health check examples](../sdk/typescript/examples/jobs.json)
