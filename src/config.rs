//! Command line interface and configuration. Every flag can also be set through
//! a `CHIBITEMPO_*` environment variable.
//!
//! The server commands (`serve`, `backup`, ...) are defined here; the client
//! commands (`run`, `schedule`, `mcp`, ...) in [`crate::cli`].

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::cli;
use crate::engine::{
    DEFAULT_MAX_HISTORY_BYTES, DEFAULT_MAX_LEASE_EXPIRIES, DispatchOrder, EngineConfig, SyncMode,
};
use crate::http::HttpConfig;

/// The command line definition as `main` parses it: `--help` shows `[env:
/// NAME=value]` only for variables that are set, `[env: NAME]` otherwise
/// (clap would print `NAME=` for an unset variable, as if it were set to
/// an empty value).
pub fn command() -> clap::Command {
    fn hide_unset(cmd: clap::Command) -> clap::Command {
        cmd.mut_args(|a| match a.get_env() {
            Some(var) if std::env::var_os(var).is_none() => a.hide_env_values(true),
            _ => a,
        })
        .mut_subcommands(hide_unset)
    }
    hide_unset(<Cli as clap::CommandFactory>::command())
}

#[derive(Debug, Parser)]
#[command(
    name = "chibitempo",
    version,
    about = "A tiny, single-node durable execution engine backed by SQLite",
    after_help = "Run `chibitempo guide` for a guide to the client commands (written for AI agents \
                  and scripts), `chibitempo commands --json` for a machine-readable list.",
    propagate_version = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the server.
    Serve(Box<ServeArgs>),
    /// Start, inspect and control runs.
    #[command(visible_alias = "runs")]
    Run(cli::RunCommand),
    /// Manage cron schedules that start runs.
    #[command(visible_alias = "schedules")]
    Schedule(cli::ScheduleCommand),
    /// Inspect workers, or release the runs of a worker that died.
    #[command(visible_alias = "workers")]
    Worker(cli::WorkerCommand),
    /// Check a server (`status`), or run one for development (`start-dev`).
    #[command(subcommand)]
    Server(cli::ServerSub),
    /// Send any request to the API (an escape hatch).
    Api(cli::ApiArgs),
    /// Manage named environments (server URL and token file per name).
    Env(cli::EnvCommand),
    /// Serve the Model Context Protocol over stdio, for AI agents.
    Mcp(cli::McpArgs),
    /// Print a guide to the client commands for AI agents and scripts.
    Guide(cli::GuideArgs),
    /// List every command with its arguments (--json: machine readable).
    Commands(cli::CommandsArgs),
    /// Print the OpenAPI document (JSON) to stdout or a file.
    Openapi {
        /// Write to this file instead of stdout.
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Probe a running server's `/readyz` endpoint; exits non-zero when it is not
    /// ready. Useful as a container health check (the image has no curl).
    Healthcheck {
        /// Server address. `0.0.0.0` / `[::]` are probed via loopback.
        #[arg(long, env = "CHIBITEMPO_LISTEN", default_value = "127.0.0.1:7777")]
        addr: SocketAddr,
        /// Give up after this long.
        #[arg(long, default_value = "3s", value_parser = parse_duration)]
        timeout: Duration,
    },
    /// Write a consistent snapshot of the database (safe while the server runs).
    Backup {
        /// Database file to back up.
        #[arg(long, env = "CHIBITEMPO_DB", default_value = "chibitempo.db")]
        db: PathBuf,
        /// Destination file (must not exist; created readable by its owner only).
        dest: PathBuf,
    },
    /// Replace the database with a backup. The server must be stopped. Checks
    /// the backup, removes stale `-wal` / `-shm` files (which SQLite would
    /// otherwise replay onto the restored file, corrupting it), keeps the
    /// previous database as `<db>.pre-restore` (refusing to replace one kept
    /// by an earlier restore) and gives the restored file the owner and mode
    /// of the one it replaces.
    Restore {
        /// Database file to replace.
        #[arg(long, env = "CHIBITEMPO_DB", default_value = "chibitempo.db")]
        db: PathBuf,
        /// Backup written by `chibitempo backup`.
        backup: PathBuf,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LogFormat {
    Text,
    Json,
}

#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Address to listen on.
    #[arg(long, env = "CHIBITEMPO_LISTEN", default_value = "127.0.0.1:7777")]
    pub listen: SocketAddr,

    /// SQLite database file (created if missing).
    #[arg(long, env = "CHIBITEMPO_DB", default_value = "chibitempo.db")]
    pub db: PathBuf,

    /// Require `Authorization: Bearer <token>` on the API.
    #[arg(long, env = "CHIBITEMPO_AUTH_TOKEN", hide_env_values = true)]
    pub auth_token: Option<String>,

    /// Read the auth token from a file (e.g. a systemd credential).
    #[arg(
        long,
        env = "CHIBITEMPO_AUTH_TOKEN_FILE",
        conflicts_with = "auth_token"
    )]
    pub auth_token_file: Option<PathBuf>,

    /// Allow listening on a non-loopback address without an auth token.
    /// Anyone who can reach the port then controls the server (reads every
    /// payload, starts, cancels and deletes runs, creates schedules).
    #[arg(long, env = "CHIBITEMPO_INSECURE_NO_AUTH")]
    pub insecure_no_auth: bool,

    /// Without an auth token, requests must name the server by IP address or
    /// `localhost` in their `Host` header (protection against DNS rebinding).
    /// Additional host names to accept, comma separated.
    #[arg(long, env = "CHIBITEMPO_ALLOWED_HOSTS", value_delimiter = ',')]
    pub allowed_hosts: Vec<String>,

    /// Maximum number of simultaneously open HTTP connections; further
    /// connections wait for a slot (meanwhile responses close their
    /// connections to hand slots over, and long-polls answer early). Each
    /// costs a task, buffers and a file descriptor: about 11 KiB of server
    /// memory (at most about 64 KiB while receiving a large request head)
    /// plus kernel socket buffers.
    /// Clients wait for any number of runs over a few `POST /v1/runs/wait`
    /// long-polls and a worker needs about one connection per concurrently
    /// executing run plus its polls, so 256 serves several busy workers and
    /// clients while bounding memory on a small host. Lowered automatically
    /// to the open file limit minus 64 (the server raises its soft limit to
    /// the hard limit at startup).
    #[arg(long, env = "CHIBITEMPO_MAX_CONNECTIONS", default_value_t = 256,
          value_parser = clap::value_parser!(u32).range(1..=65_536))]
    pub max_connections: u32,

    /// SQLite `synchronous` mode: `full` survives power loss, `normal` is faster.
    #[arg(long, env = "CHIBITEMPO_SYNCHRONOUS", value_enum, default_value_t = SyncMode::Full)]
    pub synchronous: SyncMode,

    /// SQLite page cache per connection, in KiB.
    #[arg(long, env = "CHIBITEMPO_CACHE_SIZE_KIB", default_value_t = 4096)]
    pub cache_size_kib: u32,

    /// SQLite memory-mapped I/O size in MiB (0 disables).
    #[arg(long, env = "CHIBITEMPO_MMAP_SIZE_MIB", default_value_t = 0)]
    pub mmap_size_mib: u64,

    /// Number of read-only SQLite connections.
    #[arg(long, env = "CHIBITEMPO_READ_CONNECTIONS", default_value_t = 2, value_parser = clap::value_parser!(u16).range(1..=64))]
    pub read_connections: u16,

    /// Async runtime worker threads.
    #[arg(long, env = "CHIBITEMPO_THREADS", default_value_t = 2, value_parser = clap::value_parser!(u16).range(1..=256))]
    pub threads: u16,

    /// Default lease duration handed to workers (e.g. `30s`).
    #[arg(long, env = "CHIBITEMPO_LEASE_TIMEOUT", default_value = "30s", value_parser = parse_duration)]
    pub lease_timeout: Duration,

    /// Delete terminal runs older than this (e.g. `30d`, `12h`); `0` keeps them forever.
    #[arg(long, env = "CHIBITEMPO_RETENTION", default_value = "30d", value_parser = parse_duration)]
    pub retention: Duration,

    /// Maximum HTTP request body size in bytes.
    #[arg(long, env = "CHIBITEMPO_MAX_BODY_BYTES", default_value_t = 4 * 1024 * 1024)]
    pub max_body_bytes: usize,

    /// Server-wide budget in bytes for request bodies being received and
    /// processed. A request with a body of 64 KiB or more (or of unknown
    /// length, counted as --max-body-bytes) waits for room, up to 10 s, and
    /// is then answered 503 with Retry-After; smaller ones (heartbeats,
    /// polls) never wait. A body takes about four times its size in memory
    /// while it is handled, so the default keeps a burst of large payloads
    /// well within a 256 MiB memory limit. 0 disables the budget.
    #[arg(long, env = "CHIBITEMPO_MAX_INFLIGHT_BODY_BYTES",
          default_value_t = crate::http::DEFAULT_MAX_INFLIGHT_BODY_BYTES)]
    pub max_inflight_body_bytes: usize,

    /// A request body must have arrived completely this long after its
    /// request head (408 otherwise), however steadily it trickles in; a
    /// pause of 30 s between two chunks ends it anyway. 0 disables it.
    #[arg(long, env = "CHIBITEMPO_BODY_DEADLINE", default_value = "60s", value_parser = parse_duration)]
    pub body_deadline: Duration,

    /// Free space on the database's file system below which new work is
    /// refused with 507 insufficient_storage: starting runs, sending signals
    /// and triggering schedules; schedules do not fire. Finishing,
    /// cancelling and deleting runs (and the retention purge) go on, so that
    /// space can be freed. Sampled every 10 s. Bytes, or with K, M, G, T
    /// (powers of 1024, e.g. 256M); 0 disables the check.
    #[arg(long, env = "CHIBITEMPO_MIN_FREE_DISK", default_value = "256MiB",
          value_parser = crate::disk::parse_size, value_name = "SIZE")]
    pub min_free_disk: u64,

    /// Maximum size in bytes of a run's step history (step outputs, errors and
    /// keys plus 256 bytes per step). Every claim loads and ships the whole
    /// history, so this bounds the memory one run can take (tasks handed out
    /// at once share a 32 MiB budget; a run above that goes out alone). Step
    /// results beyond it are rejected (413); a run exceeding it by other
    /// means fails.
    #[arg(long, env = "CHIBITEMPO_MAX_HISTORY_BYTES", default_value_t = DEFAULT_MAX_HISTORY_BYTES,
          value_parser = clap::value_parser!(u64).range(65_536..))]
    pub max_history_bytes: u64,

    /// Fail a run (`LeaseExpiredRepeatedly`) whose lease expired this many
    /// times in a row without progress in between: the workers executing
    /// it keep dying (a run that crashes its worker). Every expiry after
    /// the first delays the next claim (5 s, 10 s, 20 s, ... up to 5
    /// minutes), and from the second a worker gets such runs one at a
    /// time, so that the runs that only shared its process make progress
    /// apart from the one that crashes it. `0`: never fail, only delay.
    #[arg(long, env = "CHIBITEMPO_MAX_LEASE_EXPIRIES", default_value_t = DEFAULT_MAX_LEASE_EXPIRIES)]
    pub max_lease_expiries: u32,

    /// Expire leases strictly, even right after a start or a stall. By
    /// default the leases of running runs are extended by their lease
    /// duration when the server starts and when it notices that it (or the
    /// machine) was stopped or frozen for a while, so that live workers can
    /// reconnect instead of having their work discarded.
    #[arg(long, env = "CHIBITEMPO_NO_LEASE_GRACE")]
    pub no_lease_grace: bool,

    /// How a poll picks among the ready runs of several workflows: `fair`
    /// hands out the workflow with the fewest running runs first (oldest
    /// first within a workflow), so a backlog of one workflow does not hold
    /// up the others; `fifo` takes the oldest runs across all workflows.
    #[arg(long, env = "CHIBITEMPO_DISPATCH_ORDER", value_enum, default_value_t = DispatchOrder::Fair)]
    pub dispatch_order: DispatchOrder,

    /// Schedule a failed step's retry at least this long after the failure
    /// (e.g. `1s`, `500ms`), whatever delay the worker asks for; `0`
    /// disables the floor.
    #[arg(long, env = "CHIBITEMPO_MIN_RETRY_DELAY", default_value = "1s", value_parser = parse_duration)]
    pub min_retry_delay: Duration,

    /// Disable the embedded web UI.
    #[arg(long, env = "CHIBITEMPO_NO_UI")]
    pub no_ui: bool,

    /// Log format.
    #[arg(long, env = "CHIBITEMPO_LOG_FORMAT", value_enum, default_value_t = LogFormat::Text)]
    pub log_format: LogFormat,

    /// Log filter (tracing `EnvFilter` syntax, e.g. `info` or `chibitempo=debug`).
    /// Takes precedence over `RUST_LOG`; defaults to `RUST_LOG`, then `info`.
    #[arg(long, env = "CHIBITEMPO_LOG")]
    pub log: Option<String>,
}

fn parse_duration(s: &str) -> Result<Duration, String> {
    if s.trim() == "0" {
        return Ok(Duration::ZERO);
    }
    humantime::parse_duration(s).map_err(|e| e.to_string())
}

impl ServeArgs {
    pub fn engine_config(&self) -> EngineConfig {
        EngineConfig {
            db_path: self.db.clone(),
            synchronous: self.synchronous,
            cache_size_kib: self.cache_size_kib,
            mmap_size_bytes: self.mmap_size_mib * 1024 * 1024,
            read_connections: self.read_connections as usize,
            default_lease: self.lease_timeout.max(Duration::from_secs(1)),
            retention: (!self.retention.is_zero()).then_some(self.retention),
            max_history_bytes: self.max_history_bytes,
            task_budget_bytes: crate::engine::DEFAULT_TASK_BUDGET_BYTES,
            max_lease_expiries: self.max_lease_expiries,
            lease_grace: !self.no_lease_grace,
            dispatch_order: self.dispatch_order,
            min_retry_delay: self.min_retry_delay,
            min_free_disk_bytes: self.min_free_disk,
        }
    }

    pub fn http_config(&self) -> anyhow::Result<HttpConfig> {
        let auth_token = match (&self.auth_token, &self.auth_token_file) {
            (Some(t), _) => Some(t.trim().to_owned()),
            (None, Some(path)) => {
                let t = std::fs::read_to_string(path)
                    .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
                Some(t.trim().to_owned())
            }
            (None, None) => None,
        };
        if let Some(t) = &auth_token {
            anyhow::ensure!(!t.is_empty(), "auth token must not be empty");
        }
        Ok(HttpConfig {
            auth_token,
            max_body_bytes: self.max_body_bytes,
            enable_ui: !self.no_ui,
            allowed_hosts: self.allowed_hosts.clone(),
            max_inflight_body_bytes: self.max_inflight_body_bytes,
            body_deadline: (!self.body_deadline.is_zero()).then_some(self.body_deadline),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
        command().debug_assert();
    }

    /// Unset variables are not shown as set to "" in help.
    #[test]
    fn help_shows_unset_variables_without_a_value() {
        let mut cmd = command();
        cmd.build();
        let retry = cmd
            .find_subcommand("run")
            .and_then(|r| r.find_subcommand("retry"))
            .expect("run retry");
        let help = retry.clone().render_long_help().to_string();
        for var in ["CHIBITEMPO_ENV", "CHIBITEMPO_AUTH_TOKEN_FILE"] {
            if std::env::var_os(var).is_none() {
                assert!(help.contains(&format!("[env: {var}]")), "{var}: {help}");
                assert!(!help.contains(&format!("{var}=]")), "{var}: {help}");
            }
        }
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("0").unwrap(), Duration::ZERO);
        assert_eq!(
            parse_duration("30d").unwrap(),
            Duration::from_secs(30 * 86400)
        );
        assert_eq!(
            parse_duration("1500ms").unwrap(),
            Duration::from_millis(1500)
        );
        assert!(parse_duration("soon").is_err());
    }
}
