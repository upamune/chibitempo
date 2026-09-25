//! The command line client: operate a running chibitempo server from a
//! shell, a script or an AI agent (`chibitempo run ...`, `chibitempo
//! schedule ...`, `chibitempo mcp`, ...). Modeled on the Temporal CLI.
//!
//! * `ops` — one function per API operation, shared with the MCP server.
//! * `client` — the blocking HTTP client (timeouts, retries, auth).
//! * `output` / `error` — output formats, errors and exit codes.
//! * `commands` — what each command prints.
//! * `catalog` — `chibitempo commands --json`, generated from these
//!   definitions.
//! * `guide.md` — `chibitempo guide`, a guide for agents.

pub mod catalog;
pub mod client;
mod commands;
pub mod envconfig;
pub mod error;
pub mod input;
pub mod ops;
pub mod output;

use std::net::IpAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use chrono::{DateTime, Utc};
use clap::parser::ValueSource;
use clap::{ArgGroup, ArgMatches, Args, Subcommand, ValueEnum};

pub use input::{parse_duration, parse_timestamp};
use output::{ColorArg, Out, OutputArg, TimeFormat};

use crate::config::Command;
use client::{Client, DEFAULT_URL};
use error::{CliError, CliResult};

/// The guide for agents (`chibitempo guide`).
pub const GUIDE: &str = include_str!("guide.md");

/// The Claude Code skill (`chibitempo guide --skill`).
pub const SKILL: &str = include_str!("../../skills/chibitempo/SKILL.md");

// ---------------------------------------------------------------------------
// Shared options
// ---------------------------------------------------------------------------

const CONNECTION: &str = "Connection options";
const OUTPUT: &str = "Output options";

/// How to reach the server. Flags win over `--env`, which wins over the
/// `CHIBITEMPO_*` environment variables.
#[derive(Debug, Clone, Args)]
pub struct ConnOpts {
    /// Server URL [default: http://127.0.0.1:7777].
    #[arg(long = "address", visible_alias = "url", value_name = "URL", env = "CHIBITEMPO_URL",
          global = true, help_heading = CONNECTION)]
    pub address: Option<String>,

    /// Bearer token. Other local users can see it in the process list;
    /// prefer --token-file.
    #[arg(long, value_name = "TOKEN", env = "CHIBITEMPO_AUTH_TOKEN", hide_env_values = true,
          global = true, help_heading = CONNECTION)]
    pub token: Option<String>,

    /// File holding the bearer token (e.g. a systemd credential).
    #[arg(long, value_name = "PATH", env = "CHIBITEMPO_AUTH_TOKEN_FILE", global = true,
          help_heading = CONNECTION)]
    pub token_file: Option<PathBuf>,

    /// Use a named environment from the CLI config file (see `chibitempo
    /// env`) instead of the CHIBITEMPO_URL / CHIBITEMPO_AUTH_TOKEN*
    /// variables.
    #[arg(long = "env", value_name = "NAME", env = "CHIBITEMPO_ENV", global = true,
          help_heading = CONNECTION)]
    pub env: Option<String>,

    /// Give up after this long overall and exit 124 (e.g. 30s, 10m).
    #[arg(long, value_name = "DURATION", env = "CHIBITEMPO_COMMAND_TIMEOUT",
          value_parser = parse_duration, global = true, help_heading = CONNECTION)]
    pub command_timeout: Option<Duration>,
}

/// How to print.
#[derive(Debug, Clone, Args)]
pub struct OutputOpts {
    /// Output format.
    #[arg(short = 'o', long, value_enum, value_name = "FORMAT", default_value = "auto",
          env = "CHIBITEMPO_OUTPUT", global = true, help_heading = OUTPUT)]
    pub output: OutputArg,

    /// How text output shows times.
    #[arg(long, value_enum, value_name = "FORMAT", default_value = "relative",
          env = "CHIBITEMPO_TIME_FORMAT", global = true, help_heading = OUTPUT)]
    pub time_format: TimeFormat,

    /// When to color text output (NO_COLOR is honoured with auto).
    #[arg(long, value_enum, value_name = "WHEN", default_value = "auto",
          env = "CHIBITEMPO_COLOR", global = true, help_heading = OUTPUT)]
    pub color: ColorArg,
}

impl OutputOpts {
    fn out(&self) -> Out {
        Out::new(self.output, self.time_format, self.color)
    }
}

/// A run status (`--status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RunStatusArg {
    Pending,
    Running,
    Suspended,
    Completed,
    Failed,
    Cancelled,
}

impl RunStatusArg {
    pub fn as_str(self) -> &'static str {
        match self {
            RunStatusArg::Pending => "pending",
            RunStatusArg::Running => "running",
            RunStatusArg::Suspended => "suspended",
            RunStatusArg::Completed => "completed",
            RunStatusArg::Failed => "failed",
            RunStatusArg::Cancelled => "cancelled",
        }
    }
}

/// Run filters (combined with AND).
#[derive(Debug, Clone, Default, Args)]
pub struct RunFilterArgs {
    /// Only runs in this status.
    #[arg(short = 's', long, value_enum, value_name = "STATUS")]
    pub status: Option<RunStatusArg>,
    /// Only runs of this workflow.
    #[arg(short = 'w', long, value_name = "NAME")]
    pub workflow: Option<String>,
    /// Only runs on this queue.
    #[arg(short = 'q', long, value_name = "NAME")]
    pub queue: Option<String>,
    /// Only runs started by this schedule.
    #[arg(long, value_name = "SCHEDULE_ID")]
    pub schedule: Option<String>,
    /// Only child runs of this run.
    #[arg(long, value_name = "RUN_ID")]
    pub parent: Option<String>,
}

impl RunFilterArgs {
    pub fn filter(&self) -> ops::RunFilter {
        ops::RunFilter {
            status: self.status.map(|s| s.as_str().to_owned()),
            workflow: self.workflow.clone(),
            queue: self.queue.clone(),
            schedule_id: self.schedule.clone(),
            parent_run_id: self.parent.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// chibitempo run
// ---------------------------------------------------------------------------

const RUN_EXAMPLES: &str = "\
Examples:
  chibitempo run start -w send-report -i '{\"userId\":\"u-1\"}' --idempotency-key report:u-1
  chibitempo run execute -w nightly-backup --command-timeout 30m
  chibitempo run list --status failed -o json
  chibitempo run describe <run-id>
  chibitempo run result <run-id> --timeout 5m
  chibitempo run cancel --workflow send-report --status pending --yes";

/// Start, inspect and control runs.
#[derive(Debug, Args)]
#[command(after_help = RUN_EXAMPLES)]
pub struct RunCommand {
    #[command(subcommand)]
    pub command: RunSub,
    #[command(flatten)]
    pub conn: ConnOpts,
    #[command(flatten)]
    pub out: OutputOpts,
}

#[derive(Debug, Subcommand)]
pub enum RunSub {
    /// Start a run and print its id and dashboard link (does not wait).
    Start(StartArgs),
    /// Start a run and follow it to the end: its history as it happens, then
    /// the result. Exits 1 if the run fails or is cancelled.
    Execute(StartArgs),
    /// Show a run.
    #[command(alias = "get")]
    Describe(DescribeArgs),
    /// List runs, newest first.
    #[command(visible_alias = "ls")]
    List(ListArgs),
    /// Count runs per status.
    Count(CountArgs),
    /// Show the history (events) of a run; --follow keeps printing until it
    /// finishes.
    #[command(alias = "events")]
    Show(ShowArgs),
    /// Wait for a run and print its output. Exits 1 if it failed or was
    /// cancelled, 124 on --timeout.
    Result(ResultArgs),
    /// Wait for one or more runs to finish (one connection for all).
    Wait(WaitArgs),
    /// Cancel runs (and their child runs), by id or by filters with --yes.
    Cancel(CancelArgs),
    /// Resume failed or cancelled runs from their last completed step, by id
    /// or by filters with --yes.
    Retry(BatchArgs),
    /// Delete finished runs with their history, by id or by filters with
    /// --yes.
    Delete(BatchArgs),
    /// Send a signal to a run.
    Signal(SignalArgs),
    /// List the steps (checkpoints) of a run.
    Steps(StepsArgs),
    /// Show a run and its child runs as a tree; --follow redraws it until
    /// all have finished.
    Trace(TraceArgs),
}

/// Options of `run start` / `run execute`.
#[derive(Debug, Args)]
pub struct StartArgs {
    /// Workflow (job type) to run; workers register their code under this
    /// name.
    #[arg(short = 'w', long, value_name = "NAME")]
    pub workflow: String,
    /// Queue to dispatch the run on [default: default].
    #[arg(short = 'q', long, value_name = "NAME")]
    pub queue: Option<String>,
    /// Input: inline JSON, @file or - (stdin).
    #[arg(short = 'i', long, value_name = "JSON")]
    pub input: Option<String>,
    /// Read the input from this JSON file.
    #[arg(long, value_name = "PATH", conflicts_with = "input")]
    pub input_file: Option<PathBuf>,
    /// Start at most one run per key: the same command again returns the
    /// existing run instead of starting another (safe to retry).
    #[arg(long, visible_alias = "id", value_name = "KEY")]
    pub idempotency_key: Option<String>,
    /// Do not start before this delay has passed (e.g. 5m).
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub delay: Option<Duration>,
    /// Do not start before this time (RFC 3339, e.g. 2026-09-25T09:00:00Z).
    #[arg(long, value_name = "TIMESTAMP", value_parser = parse_timestamp, conflicts_with = "delay")]
    pub start_at: Option<DateTime<Utc>>,
    /// Fail the run (RunTimedOut) unless it finishes within this long of its
    /// start; 0 for none.
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub timeout: Option<Duration>,
    /// Metadata stored with the run: inline JSON, @file or -.
    #[arg(long, value_name = "JSON")]
    pub metadata: Option<String>,
}

#[derive(Debug, Args)]
pub struct DescribeArgs {
    /// Run id.
    pub run_id: String,
    /// Print the API's JSON even in text mode.
    #[arg(long)]
    pub raw: bool,
    /// Leave out input and output (cheap for large payloads).
    #[arg(long)]
    pub summary: bool,
}

#[derive(Debug, Args)]
pub struct ListArgs {
    #[command(flatten)]
    pub filter: RunFilterArgs,
    /// Print at most this many runs (fetched in pages of up to 500).
    #[arg(long, value_name = "N", default_value_t = 50,
          value_parser = clap::value_parser!(u32).range(1..=10_000))]
    pub limit: u32,
    /// Continue a listing where it stopped (its next_cursor).
    #[arg(long, value_name = "CURSOR")]
    pub cursor: Option<String>,
    /// Every matching run (at most 10000; next_cursor says where to go on).
    #[arg(long, conflicts_with = "limit")]
    pub all: bool,
}

#[derive(Debug, Args)]
pub struct CountArgs {
    /// Count only the runs of this workflow.
    #[arg(short = 'w', long, value_name = "NAME")]
    pub workflow: Option<String>,
    /// Break the counts down by workflow.
    #[arg(long, conflicts_with = "workflow")]
    pub by_workflow: bool,
}

#[derive(Debug, Args)]
pub struct ShowArgs {
    /// Run id.
    pub run_id: String,
    /// Keep printing new events until the run finishes.
    #[arg(short = 'f', long)]
    pub follow: bool,
    /// Only events after this event id.
    #[arg(long, value_name = "N")]
    pub after: Option<i64>,
    /// Print at most this many events.
    #[arg(long, value_name = "N", conflicts_with = "follow")]
    pub limit: Option<usize>,
}

#[derive(Debug, Args)]
pub struct ResultArgs {
    /// Run id.
    pub run_id: String,
    /// Stop waiting after this long (exit 124; the run keeps going).
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub timeout: Option<Duration>,
}

#[derive(Debug, Args)]
pub struct WaitArgs {
    /// Runs to wait for (1-1000).
    #[arg(value_name = "RUN_ID", required = true, num_args = 1..=1000)]
    pub run_ids: Vec<String>,
    /// Stop waiting after this long (exit 124; the runs keep going).
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub timeout: Option<Duration>,
}

/// Runs to act on: ids, or filters confirmed with --yes.
#[derive(Debug, Args)]
pub struct BatchArgs {
    /// Runs to act on. Without ids, the filters select the runs (batch mode;
    /// needs --yes).
    #[arg(value_name = "RUN_ID")]
    pub run_ids: Vec<String>,
    #[command(flatten, next_help_heading = "Batch selection")]
    pub filter: RunFilterArgs,
    /// Confirm a batch operation selected by filters (there is no prompt).
    #[arg(short = 'y', long, help_heading = "Batch selection")]
    pub yes: bool,
    /// Only list the runs a batch operation would affect.
    #[arg(long, help_heading = "Batch selection")]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct CancelArgs {
    #[command(flatten)]
    pub batch: BatchArgs,
    /// Reason, stored in the run's error message.
    #[arg(long, value_name = "TEXT")]
    pub reason: Option<String>,
}

#[derive(Debug, Args)]
pub struct SignalArgs {
    /// Run id.
    pub run_id: String,
    /// Signal name the workflow waits for.
    #[arg(short = 'n', long, value_name = "NAME")]
    pub name: String,
    /// Payload: inline JSON, @file or - (stdin).
    #[arg(short = 'i', long, value_name = "JSON")]
    pub input: Option<String>,
    /// Read the payload from this JSON file.
    #[arg(long, value_name = "PATH", conflicts_with = "input")]
    pub input_file: Option<PathBuf>,
    /// Deliver at most one signal per key to this run (safe to retry).
    #[arg(long, value_name = "KEY")]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Args)]
pub struct StepsArgs {
    /// Run id.
    pub run_id: String,
    /// Only steps resolved after this seq, in seq order.
    #[arg(long, value_name = "N")]
    pub after_seq: Option<i64>,
}

#[derive(Debug, Args)]
pub struct TraceArgs {
    /// Run id.
    pub run_id: String,
    /// Redraw the tree as it changes until every run in it has finished.
    #[arg(short = 'f', long)]
    pub follow: bool,
    /// Levels of child runs to show.
    #[arg(long, value_name = "N", default_value_t = 20)]
    pub depth: usize,
}

// ---------------------------------------------------------------------------
// chibitempo schedule
// ---------------------------------------------------------------------------

const SCHEDULE_EXAMPLES: &str = "\
Examples:
  chibitempo schedule create nightly-backup --cron '30 3 * * *' --tz Asia/Tokyo -w nightly-backup
  chibitempo schedule update nightly-backup --cron '0 4 * * *'
  chibitempo schedule toggle nightly-backup --pause --reason 'disk migration'
  chibitempo schedule trigger nightly-backup";

/// Manage cron schedules that start runs.
#[derive(Debug, Args)]
#[command(after_help = SCHEDULE_EXAMPLES)]
pub struct ScheduleCommand {
    #[command(subcommand)]
    pub command: ScheduleSub,
    #[command(flatten)]
    pub conn: ConnOpts,
    #[command(flatten)]
    pub out: OutputOpts,
}

#[derive(Debug, Subcommand)]
pub enum ScheduleSub {
    /// Create a schedule; fails (exit 4) if one with this id exists.
    Create(ScheduleCreateArgs),
    /// Change settings of an existing schedule (others are kept); fails
    /// (exit 3) if it does not exist.
    Update(ScheduleUpdateArgs),
    /// Create or replace a schedule (idempotent).
    Upsert(ScheduleCreateArgs),
    /// Show a schedule.
    #[command(alias = "get")]
    Describe(ScheduleIdArgs),
    /// List schedules.
    #[command(visible_alias = "ls")]
    List,
    /// Delete a schedule (runs it started are kept).
    Delete(ScheduleIdArgs),
    /// Pause or unpause a schedule.
    Toggle(ToggleArgs),
    /// Start a run from the schedule now (ignores paused and overlap).
    Trigger(ScheduleIdArgs),
}

#[derive(Debug, Args)]
pub struct ScheduleIdArgs {
    /// Schedule id.
    pub schedule_id: String,
}

#[derive(Debug, Args)]
pub struct ScheduleCreateArgs {
    /// Schedule id (1-128 characters of A-Z a-z 0-9 . _ : -).
    pub schedule_id: String,
    /// Cron expression: 5 fields, 6 with seconds, or @hourly / @daily / ...
    #[arg(long, value_name = "CRON")]
    pub cron: String,
    /// Workflow to start.
    #[arg(short = 'w', long, value_name = "NAME")]
    pub workflow: String,
    #[command(flatten)]
    pub opts: ScheduleOpts,
}

#[derive(Debug, Args)]
pub struct ScheduleUpdateArgs {
    /// Schedule id.
    pub schedule_id: String,
    /// New cron expression.
    #[arg(long, value_name = "CRON")]
    pub cron: Option<String>,
    /// New workflow to start.
    #[arg(short = 'w', long, value_name = "NAME")]
    pub workflow: Option<String>,
    #[command(flatten)]
    pub opts: ScheduleOpts,
}

/// Settings of a schedule besides cron and workflow.
#[derive(Debug, Args)]
pub struct ScheduleOpts {
    /// IANA time zone of the cron expression [default: UTC].
    #[arg(long, visible_alias = "tz", value_name = "ZONE")]
    pub timezone: Option<String>,
    /// Queue of started runs [default: default].
    #[arg(short = 'q', long, value_name = "NAME")]
    pub queue: Option<String>,
    /// Input of started runs: inline JSON, @file or -.
    #[arg(short = 'i', long, value_name = "JSON")]
    pub input: Option<String>,
    /// Read the input of started runs from this JSON file.
    #[arg(long, value_name = "PATH", conflicts_with = "input")]
    pub input_file: Option<PathBuf>,
    /// Timeout of started runs; 0 for none.
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub timeout: Option<Duration>,
    /// Metadata of started runs: inline JSON, @file or -.
    #[arg(long, value_name = "JSON")]
    pub metadata: Option<String>,
    /// When it fires while an earlier run of it is unfinished: skip or allow
    /// [default: skip].
    #[arg(long, value_enum, value_name = "POLICY")]
    pub overlap: Option<OverlapArg>,
    /// After downtime, still fire a missed occurrence at most this old
    /// [default: 1d].
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub catchup_window: Option<Duration>,
    /// Create the schedule paused (update: pause it).
    #[arg(long)]
    pub paused: bool,
}

/// `--overlap`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OverlapArg {
    /// skip the occurrence while a run of the schedule is unfinished
    Skip,
    /// start another run anyway
    Allow,
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("state").required(true).args(["pause", "unpause"])))]
pub struct ToggleArgs {
    /// Schedule id.
    pub schedule_id: String,
    /// Pause the schedule.
    #[arg(long)]
    pub pause: bool,
    /// Resume the schedule (missed occurrences are not caught up).
    #[arg(long)]
    pub unpause: bool,
    /// Why (shown in the output; the server does not store it).
    #[arg(long, value_name = "TEXT")]
    pub reason: Option<String>,
}

// ---------------------------------------------------------------------------
// chibitempo worker / server / api / env / mcp / guide / commands
// ---------------------------------------------------------------------------

/// Inspect workers.
#[derive(Debug, Args)]
pub struct WorkerCommand {
    #[command(subcommand)]
    pub command: WorkerSub,
    #[command(flatten)]
    pub conn: ConnOpts,
    #[command(flatten)]
    pub out: OutputOpts,
}

#[derive(Debug, Subcommand)]
pub enum WorkerSub {
    /// List workers seen in the last few minutes.
    #[command(visible_alias = "ls")]
    List,
}

/// Check a server, or run one for development.
#[derive(Debug, Subcommand)]
pub enum ServerSub {
    /// Is the server reachable and ready, is the token accepted; version and
    /// run counts.
    Status(StatusArgs),
    /// Run a server for development: loopback, dashboard on, a temporary
    /// database unless --db is given.
    StartDev(StartDevArgs),
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    #[command(flatten)]
    pub conn: ConnOpts,
    #[command(flatten)]
    pub out: OutputOpts,
}

#[derive(Debug, Args)]
pub struct StartDevArgs {
    /// Keep the data in this database file [default: a temporary one,
    /// deleted on exit].
    #[arg(long, value_name = "PATH")]
    pub db: Option<PathBuf>,
    /// Port to listen on; 0 picks a free one.
    #[arg(long, value_name = "N", default_value_t = 7777)]
    pub port: u16,
    /// Address to listen on.
    #[arg(long, value_name = "IP", default_value = "127.0.0.1")]
    pub ip: IpAddr,
    /// Do not serve the dashboard.
    #[arg(long)]
    pub headless: bool,
    /// Log filter (tracing EnvFilter syntax).
    #[arg(long, value_name = "FILTER", default_value = "warn")]
    pub log: String,
}

/// Send any request to the API (an escape hatch).
#[derive(Debug, Args)]
#[command(after_help = "\
Examples:
  chibitempo api GET /v1/stats
  chibitempo api GET '/v1/runs?status=failed&limit=5'
  chibitempo api POST /v1/runs -d '{\"workflow\":\"send-report\"}'
  chibitempo api PUT /v1/schedules/nightly -d @schedule.json")]
pub struct ApiArgs {
    /// HTTP method: GET, POST, PUT, PATCH, DELETE or HEAD.
    #[arg(value_name = "METHOD")]
    pub method: String,
    /// Path and query string, e.g. /v1/runs?status=failed.
    #[arg(value_name = "PATH")]
    pub path: String,
    /// Request body: inline JSON, @file or - (stdin).
    #[arg(short = 'd', long, value_name = "JSON")]
    pub data: Option<String>,
    /// Print {status, body} instead of the body alone.
    #[arg(long)]
    pub include: bool,
    #[command(flatten)]
    pub conn: ConnOpts,
    #[command(flatten)]
    pub out: OutputOpts,
}

/// Manage named environments (server URL and token file per name).
#[derive(Debug, Args)]
#[command(after_help = "\
Examples:
  chibitempo env set prod --url https://jobs.example.com --token-file /etc/chibitempo/token
  chibitempo run list --env prod
  CHIBITEMPO_ENV=prod chibitempo run list

The file is $CHIBITEMPO_CONFIG_FILE, else $XDG_CONFIG_HOME/chibitempo/cli.json,
else ~/.config/chibitempo/cli.json (mode 0600).")]
pub struct EnvCommand {
    #[command(subcommand)]
    pub command: EnvSub,
    #[command(flatten)]
    pub out: OutputOpts,
}

#[derive(Debug, Subcommand)]
pub enum EnvSub {
    /// List environments.
    #[command(visible_alias = "ls")]
    List,
    /// Show an environment (never its token).
    Get(EnvNameArgs),
    /// Create an environment or change its settings.
    Set(EnvSetArgs),
    /// Delete an environment, or one of its settings with --key.
    Delete(EnvDeleteArgs),
}

#[derive(Debug, Args)]
pub struct EnvNameArgs {
    /// Environment name.
    pub name: String,
}

#[derive(Debug, Args)]
pub struct EnvSetArgs {
    /// Environment name (A-Z a-z 0-9 . _ -).
    pub name: String,
    /// Server URL.
    #[arg(long, visible_alias = "address", value_name = "URL")]
    pub url: Option<String>,
    /// File holding the token (stored as an absolute path).
    #[arg(long, value_name = "PATH")]
    pub token_file: Option<PathBuf>,
    /// The token itself, stored in plain text in the config file (mode
    /// 0600); prefer --token-file.
    #[arg(long, value_name = "TOKEN", conflicts_with = "token_file")]
    pub token: Option<String>,
}

#[derive(Debug, Args)]
pub struct EnvDeleteArgs {
    /// Environment name.
    pub name: String,
    /// Remove only this setting.
    #[arg(long, value_enum, value_name = "KEY")]
    pub key: Option<EnvKey>,
}

/// A setting of an environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EnvKey {
    Url,
    TokenFile,
    Token,
}

/// Serve the Model Context Protocol over stdio, for AI agents.
#[derive(Debug, Args)]
#[command(after_help = "\
Register it with Claude Code:
  claude mcp add chibitempo -- chibitempo mcp
  claude mcp add chibitempo -e CHIBITEMPO_URL=http://127.0.0.1:7777 -- chibitempo mcp --read-only")]
pub struct McpArgs {
    /// Offer only the tools that do not change anything.
    #[arg(long)]
    pub read_only: bool,
    #[command(flatten)]
    pub conn: ConnOpts,
}

/// Print a guide to using chibitempo from AI agents and scripts.
#[derive(Debug, Args)]
pub struct GuideArgs {
    /// Print the Claude Code skill (SKILL.md) instead.
    #[arg(long)]
    pub skill: bool,
}

/// List every command with its arguments (--json: machine readable).
#[derive(Debug, Args)]
pub struct CommandsArgs {
    /// Same as -o json.
    #[arg(long)]
    pub json: bool,
    #[command(flatten)]
    pub out: OutputOpts,
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

/// Runs a client command; returns the process exit code.
pub fn run(command: Command, matches: &ArgMatches) -> ExitCode {
    // Like other Unix tools, stop quietly when the reader of stdout goes
    // away (`chibitempo run list | head`), except in the MCP server which
    // reports it.
    #[cfg(unix)]
    if !matches!(command, Command::Mcp(_)) {
        // SAFETY: restoring the default disposition of SIGPIPE before any
        // other thread exists.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }
    let leaf = leaf_matches(matches);
    let (out, result) = match command {
        Command::Run(cmd) => {
            let out = cmd.out.out();
            let r = connect(&cmd.conn, leaf).and_then(|c| commands::run(&c, &out, cmd.command));
            (out, r)
        }
        Command::Schedule(cmd) => {
            let out = cmd.out.out();
            let r =
                connect(&cmd.conn, leaf).and_then(|c| commands::schedule(&c, &out, cmd.command));
            (out, r)
        }
        Command::Worker(cmd) => {
            let out = cmd.out.out();
            let r = connect(&cmd.conn, leaf).and_then(|c| match cmd.command {
                WorkerSub::List => commands::worker_list(&c, &out),
            });
            (out, r)
        }
        Command::Server(ServerSub::Status(args)) => {
            let out = args.out.out();
            let r = connect(&args.conn, leaf).and_then(|c| commands::server_status(&c, &out));
            (out, r)
        }
        Command::Api(args) => {
            let out = args.out.out();
            let r = connect(&args.conn, leaf).and_then(|c| commands::api(&c, &out, &args));
            (out, r)
        }
        Command::Env(cmd) => {
            let out = cmd.out.out();
            let r = commands::env(&out, cmd.command);
            (out, r)
        }
        Command::Mcp(args) => {
            let out = Out::new(OutputArg::Text, TimeFormat::Raw, ColorArg::Never);
            let r = connect(&args.conn, leaf).and_then(|c| crate::mcp::serve(c, args.read_only));
            (out, r)
        }
        Command::Guide(args) => {
            print!("{}", if args.skill { SKILL } else { GUIDE });
            return ExitCode::SUCCESS;
        }
        Command::Commands(args) => {
            let mut out = args.out.out();
            if args.json {
                out.format = output::Format::Json;
            }
            catalog::print(&out);
            return ExitCode::SUCCESS;
        }
        Command::Serve(_)
        | Command::Server(ServerSub::StartDev(_))
        | Command::Openapi { .. }
        | Command::Healthcheck { .. }
        | Command::Backup { .. }
        | Command::Restore { .. } => unreachable!("not a client command"),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            out.error(&e);
            ExitCode::from(e.exit.code())
        }
    }
}

/// The matches of the innermost subcommand (where global options land).
fn leaf_matches(m: &ArgMatches) -> &ArgMatches {
    let mut m = m;
    while let Some((_, sub)) = m.subcommand() {
        m = sub;
    }
    m
}

fn from_command_line(m: &ArgMatches, id: &str) -> bool {
    m.try_get_raw(id).ok().flatten().is_some()
        && m.value_source(id) == Some(ValueSource::CommandLine)
}

/// Resolves where to connect and with which token:
/// 1. `--address` / `--token` / `--token-file` given on the command line;
/// 2. else the environment named by `--env` / `CHIBITEMPO_ENV`, if any;
/// 3. else `CHIBITEMPO_URL`, `CHIBITEMPO_AUTH_TOKEN`, `CHIBITEMPO_AUTH_TOKEN_FILE`;
/// 4. else `http://127.0.0.1:7777` without a token.
pub fn connect(conn: &ConnOpts, m: &ArgMatches) -> CliResult<Client> {
    let named = match &conn.env {
        Some(name) => Some(envconfig::lookup(name)?.0),
        None => None,
    };
    let flag_url = from_command_line(m, "address");
    let flag_token = from_command_line(m, "token");
    let flag_token_file = from_command_line(m, "token_file");
    if flag_token && flag_token_file {
        return Err(CliError::usage(
            "use either --token or --token-file, not both",
        ));
    }
    let url = if flag_url {
        conn.address.clone()
    } else if let Some(env) = &named {
        env.url.clone()
    } else {
        conn.address.clone()
    }
    .unwrap_or_else(|| DEFAULT_URL.to_owned());
    let token = if flag_token {
        conn.token.clone()
    } else if flag_token_file {
        conn.token_file
            .as_deref()
            .map(envconfig::read_token_file)
            .transpose()?
    } else if let Some(env) = &named {
        match (&env.token, &env.token_file) {
            (Some(t), _) => Some(t.clone()),
            (None, Some(p)) => Some(envconfig::read_token_file(p)?),
            (None, None) => None,
        }
    } else {
        match (&conn.token, &conn.token_file) {
            (Some(t), _) => Some(t.trim().to_owned()),
            (None, Some(p)) => Some(envconfig::read_token_file(p)?),
            (None, None) => None,
        }
    };
    Client::new(&url, token, conn.command_timeout)
}

/// Names of the top-level commands that are client commands (their usage
/// errors are reported as JSON when the output is JSON).
pub const CLIENT_COMMANDS: &[&str] = &[
    "run",
    "runs",
    "schedule",
    "schedules",
    "worker",
    "workers",
    "server",
    "api",
    "env",
    "mcp",
    "guide",
    "commands",
];

/// Reports a command line parse error of a client command as JSON when the
/// output would be JSON (`-o json|jsonl`, `CHIBITEMPO_OUTPUT`, or `auto`
/// with stdout not a terminal); `None` leaves it to clap.
pub fn usage_error_json(args: &[String], err: &clap::Error) -> Option<String> {
    use clap::error::ErrorKind;
    if matches!(
        err.kind(),
        ErrorKind::DisplayHelp
            | ErrorKind::DisplayVersion
            | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
    ) {
        return None;
    }
    let first = args.iter().skip(1).find(|a| !a.starts_with('-'))?;
    if !CLIENT_COMMANDS.contains(&first.as_str())
        || first == "server" && !args.iter().any(|a| a == "status")
    {
        return None;
    }
    let mut output = std::env::var("CHIBITEMPO_OUTPUT").ok();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "-o" || a == "--output" {
            output = it.next().cloned();
        } else if let Some(v) = a.strip_prefix("--output=").or_else(|| a.strip_prefix("-o"))
            && !v.is_empty()
        {
            output = Some(v.trim_start_matches('=').to_owned());
        }
    }
    use std::io::IsTerminal as _;
    let json = match output.as_deref() {
        Some("json" | "jsonl") => true,
        Some("auto") | None => !std::io::stdout().is_terminal(),
        _ => false,
    };
    if !json {
        return None;
    }
    let rendered = err.render().to_string();
    let (message, rest) = match rendered.find("\nUsage:") {
        Some(i) => rendered.split_at(i),
        None => (rendered.as_str(), ""),
    };
    let squash = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let message = squash(message.trim_start_matches("error:"));
    let e = CliError::usage(message).with("hint", squash(rest));
    Some(serde_json::to_string(&e.to_json()).expect("serialize JSON"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Cli;
    use clap::{CommandFactory as _, FromArgMatches as _};

    fn parse(args: &[&str]) -> (Cli, ArgMatches) {
        let m = Cli::command().try_get_matches_from(args).expect("parse");
        (Cli::from_arg_matches(&m).expect("from matches"), m)
    }

    #[test]
    fn global_options_work_before_and_after_the_subcommand() {
        for args in [
            &[
                "chibitempo",
                "run",
                "-o",
                "json",
                "list",
                "--address",
                "http://h:1",
            ][..],
            &[
                "chibitempo",
                "run",
                "list",
                "-o",
                "json",
                "--url",
                "http://h:1",
            ][..],
        ] {
            let (cli, m) = parse(args);
            let Command::Run(cmd) = cli.command else {
                panic!("run")
            };
            assert_eq!(cmd.out.output, OutputArg::Json);
            assert_eq!(cmd.conn.address.as_deref(), Some("http://h:1"));
            assert!(from_command_line(leaf_matches(&m), "address"));
        }
    }

    #[test]
    fn plural_aliases() {
        for (args, name) in [
            (&["chibitempo", "runs", "list"][..], "run"),
            (&["chibitempo", "schedules", "list"][..], "schedule"),
            (&["chibitempo", "workers", "list"][..], "worker"),
        ] {
            let (cli, _) = parse(args);
            let got = match cli.command {
                Command::Run(_) => "run",
                Command::Schedule(_) => "schedule",
                Command::Worker(_) => "worker",
                _ => "other",
            };
            assert_eq!(got, name);
        }
    }

    #[test]
    fn explicit_flags_win_over_defaults() {
        let (cli, m) = parse(&["chibitempo", "run", "list"]);
        let Command::Run(cmd) = cli.command else {
            panic!("run")
        };
        assert!(!from_command_line(leaf_matches(&m), "address"));
        assert!(!from_command_line(leaf_matches(&m), "token"));
        let _ = cmd;
    }

    #[test]
    fn toggle_needs_exactly_one_state() {
        assert!(
            Cli::command()
                .try_get_matches_from(["chibitempo", "schedule", "toggle", "x"])
                .is_err()
        );
        assert!(
            Cli::command()
                .try_get_matches_from([
                    "chibitempo",
                    "schedule",
                    "toggle",
                    "x",
                    "--pause",
                    "--unpause"
                ])
                .is_err()
        );
        parse(&["chibitempo", "schedule", "toggle", "x", "--pause"]);
    }

    #[test]
    fn start_options_conflict_sensibly() {
        let bad = [
            &[
                "chibitempo",
                "run",
                "start",
                "-w",
                "x",
                "--delay",
                "5m",
                "--start-at",
                "2026-01-01T00:00:00Z",
            ][..],
            &[
                "chibitempo",
                "run",
                "start",
                "-w",
                "x",
                "-i",
                "1",
                "--input-file",
                "f",
            ][..],
            &["chibitempo", "run", "start", "-w", "x", "--delay", "5"][..],
            &["chibitempo", "run", "start"][..],
        ];
        for args in bad {
            let err = Cli::command()
                .try_get_matches_from(args)
                .expect_err("invalid");
            assert_eq!(err.exit_code(), 2, "{args:?}");
        }
    }

    #[test]
    fn usage_errors_become_json_when_asked() {
        let args: Vec<String> = ["chibitempo", "run", "describe", "-o", "json"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let err = Cli::command()
            .try_get_matches_from(&args)
            .expect_err("missing id");
        let json = usage_error_json(&args, &err).expect("json");
        let v: serde_json::Value = serde_json::from_str(&json).expect("valid");
        assert_eq!(v["error"]["code"], "usage");
        assert!(
            v["error"]["message"].as_str().unwrap().contains("RUN_ID"),
            "{v}"
        );
        let args: Vec<String> = ["chibitempo", "run", "describe", "-o", "text"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let err = Cli::command()
            .try_get_matches_from(&args)
            .expect_err("missing id");
        assert!(usage_error_json(&args, &err).is_none());
        let args: Vec<String> = ["chibitempo", "serve", "--bogus"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let err = Cli::command()
            .try_get_matches_from(&args)
            .expect_err("bogus");
        assert!(usage_error_json(&args, &err).is_none());
    }
}
