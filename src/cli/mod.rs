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

use std::ffi::OsString;
use std::io::IsTerminal as _;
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
use client::{Client, DEFAULT_URL, same_server};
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
    /// Server URL [default: http://127.0.0.1:7777]. A token from --env or the
    /// variables is sent to it only if it is that token's own URL.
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

/// A step status (`run steps --status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum StepStatusArg {
    Completed,
    Failed,
    Retrying,
    Waiting,
    #[value(name = "timed_out")]
    TimedOut,
}

impl StepStatusArg {
    pub fn as_str(self) -> &'static str {
        match self {
            StepStatusArg::Completed => "completed",
            StepStatusArg::Failed => "failed",
            StepStatusArg::Retrying => "retrying",
            StepStatusArg::Waiting => "waiting",
            StepStatusArg::TimedOut => "timed_out",
        }
    }
}

/// Run filters (combined with AND).
#[derive(Debug, Clone, Default, Args)]
pub struct RunFilterArgs {
    /// Only runs in one of these statuses: repeat the option or separate
    /// them with commas (-s pending,suspended).
    #[arg(
        short = 's',
        long,
        value_enum,
        value_name = "STATUS",
        value_delimiter = ','
    )]
    pub status: Vec<RunStatusArg>,
    /// Only unfinished runs: pending, running or suspended.
    #[arg(long, conflicts_with_all = ["status", "finished"])]
    pub unfinished: bool,
    /// Only finished runs: completed, failed or cancelled.
    #[arg(long, conflicts_with = "status")]
    pub finished: bool,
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
        let mut statuses: Vec<String> = if self.unfinished {
            ops::UNFINISHED.iter().map(|s| (*s).to_owned()).collect()
        } else if self.finished {
            ops::FINISHED.iter().map(|s| (*s).to_owned()).collect()
        } else {
            self.status.iter().map(|s| s.as_str().to_owned()).collect()
        };
        let mut seen = Vec::new();
        statuses.retain(|s| {
            let new = !seen.contains(s);
            seen.push(s.clone());
            new
        });
        ops::RunFilter {
            statuses,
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
    /// Stops them at once, like Temporal's terminate.
    #[command(alias = "terminate")]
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
    /// existing run instead of starting another (safe to retry). Plays the
    /// part of Temporal's workflow id; the run id is assigned by the server.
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
    /// Print at most this many events (1-10000; default: all, up to 10000).
    #[arg(long, value_name = "N", conflicts_with = "follow",
          value_parser = clap::value_parser!(u32).range(1..=10_000))]
    pub limit: Option<u32>,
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
    /// Reason, stored in the run's error message (cancelling a cancelled
    /// run changes nothing, its reason included).
    #[arg(long, value_name = "TEXT")]
    pub reason: Option<String>,
    // After `reason`: the flattened filters set the help heading of the
    // options that follow them.
    #[command(flatten)]
    pub batch: BatchArgs,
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
    /// Only steps in one of these statuses: repeat the option or separate
    /// them with commas (-s waiting,retrying: the open steps, what a
    /// suspended run waits for).
    #[arg(
        short = 's',
        long,
        value_enum,
        value_name = "STATUS",
        value_delimiter = ','
    )]
    pub status: Vec<StepStatusArg>,
}

impl StepsArgs {
    /// The statuses asked for, without duplicates (empty: all).
    pub fn statuses(&self) -> Vec<&'static str> {
        let mut statuses: Vec<&'static str> = Vec::new();
        for s in &self.status {
            if !statuses.contains(&s.as_str()) {
                statuses.push(s.as_str());
            }
        }
        statuses
    }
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
  chibitempo schedule pause nightly-backup
  chibitempo schedule unpause nightly-backup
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
    /// Create a schedule or replace its whole definition (idempotent):
    /// options not given get their defaults, but the paused state is kept
    /// unless --paused is given.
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
    /// Pause a schedule (the same as toggle --pause).
    Pause(PauseArgs),
    /// Unpause a schedule; occurrences missed while paused are not caught up
    /// (the same as toggle --unpause).
    #[command(alias = "resume")]
    Unpause(ScheduleIdArgs),
    /// Start a run from the schedule now (ignores paused and overlap).
    Trigger(ScheduleIdArgs),
}

#[derive(Debug, Args)]
pub struct ScheduleIdArgs {
    /// Schedule id.
    pub schedule_id: String,
}

#[derive(Debug, Args)]
pub struct PauseArgs {
    /// Schedule id.
    pub schedule_id: String,
    /// Why, stored as the schedule's paused_reason until it is unpaused
    /// (without --reason, a paused schedule keeps the one it has).
    #[arg(long, value_name = "TEXT")]
    pub reason: Option<String>,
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
    pub opts: ScheduleUpdateOpts,
}

/// The settings `schedule update` can change; each one not given keeps its
/// current value.
#[derive(Debug, Args)]
pub struct ScheduleUpdateOpts {
    /// New IANA time zone of the cron expression.
    #[arg(long, visible_alias = "tz", value_name = "ZONE")]
    pub timezone: Option<String>,
    /// New queue of started runs.
    #[arg(short = 'q', long, value_name = "NAME")]
    pub queue: Option<String>,
    /// New input of started runs: inline JSON, @file or - (null for none).
    #[arg(short = 'i', long, value_name = "JSON")]
    pub input: Option<String>,
    /// Read the new input of started runs from this JSON file.
    #[arg(long, value_name = "PATH", conflicts_with = "input")]
    pub input_file: Option<PathBuf>,
    /// New timeout of started runs; 0 for none.
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub timeout: Option<Duration>,
    /// New metadata of started runs: inline JSON, @file or -.
    #[arg(long, value_name = "JSON")]
    pub metadata: Option<String>,
    /// New overlap policy: skip or allow.
    #[arg(long, value_enum, value_name = "POLICY")]
    pub overlap: Option<OverlapArg>,
    /// New catch-up window.
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub catchup_window: Option<Duration>,
    /// Pause the schedule.
    #[arg(long, conflicts_with = "unpaused")]
    pub paused: bool,
    /// Unpause the schedule (missed occurrences are not caught up).
    #[arg(long)]
    pub unpaused: bool,
}

impl ScheduleUpdateOpts {
    /// The settings as [`ScheduleOpts`], and the paused state to set (None:
    /// keep).
    pub fn split(self) -> (ScheduleOpts, Option<bool>) {
        let paused = match (self.paused, self.unpaused) {
            (true, _) => Some(true),
            (_, true) => Some(false),
            _ => None,
        };
        let opts = ScheduleOpts {
            timezone: self.timezone,
            queue: self.queue,
            input: self.input,
            input_file: self.input_file,
            timeout: self.timeout,
            metadata: self.metadata,
            overlap: self.overlap,
            catchup_window: self.catchup_window,
            paused: false,
        };
        (opts, paused)
    }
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
    /// Create the schedule paused. With upsert: pause it; without --paused
    /// an existing schedule keeps its paused state and paused_reason
    /// (`schedule unpause` resumes it).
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
    /// Resume the schedule (missed occurrences are not caught up); clears
    /// its paused_reason.
    #[arg(long)]
    pub unpause: bool,
    /// With --pause: why, stored as the schedule's paused_reason until it is
    /// unpaused.
    #[arg(long, value_name = "TEXT")]
    pub reason: Option<String>,
}

// ---------------------------------------------------------------------------
// chibitempo worker / server / api / env / mcp / guide / commands
// ---------------------------------------------------------------------------

/// `--command-timeout` of `chibitempo mcp`, which bounds each tool call.
const MCP_CALL_TIMEOUT_HELP: &str = "Bound each tool call to this long (e.g. 30s, 10m): a longer \
     call fails with command_timeout, a wait ends just before it with the runs still unfinished. \
     Not a limit on the server, which runs until stdin closes";

/// Inspect workers, or hand a dead worker's runs over.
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
    /// Release every run a worker still holds, at once: for a worker that
    /// died (killed, crashed, its machine gone) whose runs would otherwise
    /// wait for their leases to expire. The runs become pending and another
    /// worker resumes them from their last completed step. A worker that is
    /// still alive loses those runs (its next call about them fails with
    /// lease_lost), and a step it is executing may overlap with the new
    /// attempt. An unknown worker id releases nothing (exit 0).
    Deregister(DeregisterArgs),
}

#[derive(Debug, Args)]
pub struct DeregisterArgs {
    /// Worker id, as `worker list` shows it.
    pub worker_id: String,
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

/// Send any request to the API (an escape hatch). The response body is
/// printed as the server sent it (JSON re-indented, numbers untouched).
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
    /// Print {status, content_type, body} instead of the body alone.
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
  chibitempo env set prod --url http://10.0.0.5:7777 --token-file /etc/chibitempo/token
  chibitempo run list --env prod
  CHIBITEMPO_ENV=prod chibitempo run list

An environment's token is sent only to its own URL (not to another --address).
https:// URLs need a build with --features tls (the release binaries have it).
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
#[command(mut_arg("command_timeout", |a| a.help(MCP_CALL_TIMEOUT_HELP)))]
#[command(after_help = "\
The server runs until stdin closes; --command-timeout bounds each tool call, not the server.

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

/// Runs a client command; returns the process exit code. Output goes
/// through [`output::write_stdout`]: when the reader of stdout goes away
/// (`chibitempo run list | head`) the command stops quietly with exit 0.
pub fn run(command: Command, matches: &ArgMatches) -> ExitCode {
    let leaf = leaf_matches(matches);
    let (out, result) = match command {
        Command::Run(cmd) => {
            let out = cmd.out.out();
            let r =
                connected(&cmd.conn, leaf, &out).and_then(|c| commands::run(&c, &out, cmd.command));
            (out, r)
        }
        Command::Schedule(cmd) => {
            let out = cmd.out.out();
            let r = connected(&cmd.conn, leaf, &out)
                .and_then(|c| commands::schedule(&c, &out, cmd.command));
            (out, r)
        }
        Command::Worker(cmd) => {
            let out = cmd.out.out();
            let r = connected(&cmd.conn, leaf, &out).and_then(|c| match cmd.command {
                WorkerSub::List => commands::worker_list(&c, &out),
                WorkerSub::Deregister(a) => commands::worker_deregister(&c, &out, &a.worker_id),
            });
            (out, r)
        }
        Command::Server(ServerSub::Status(args)) => {
            let out = args.out.out();
            let r =
                connected(&args.conn, leaf, &out).and_then(|c| commands::server_status(&c, &out));
            (out, r)
        }
        Command::Api(args) => {
            let out = args.out.out();
            let r = connected(&args.conn, leaf, &out).and_then(|c| commands::api(&c, &out, &args));
            (out, r)
        }
        Command::Env(cmd) => {
            let out = cmd.out.out();
            let r = commands::env(&out, cmd.command);
            (out, r)
        }
        Command::Mcp(args) => {
            let out = Out::new(OutputArg::Text, TimeFormat::Raw, ColorArg::Never);
            let r = connected(&args.conn, leaf, &out)
                .and_then(|c| crate::mcp::serve(c, args.read_only, args.conn.command_timeout));
            (out, r)
        }
        Command::Guide(args) => {
            output::write_stdout(if args.skill { SKILL } else { GUIDE }, false);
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

/// [`connect`], then a warning on stderr if the token would travel in clear
/// text to another host.
fn connected(conn: &ConnOpts, m: &ArgMatches, out: &Out) -> CliResult<Client> {
    let c = connect(conn, m)?;
    if let Some(w) = c.plain_http_warning() {
        out.note(format!("warning: {w}"));
    }
    Ok(c)
}

/// Resolves where to connect and with which token:
/// 1. `--address` / `--token` / `--token-file` given on the command line;
/// 2. else the environment named by `--env` / `CHIBITEMPO_ENV`, if any;
/// 3. else `CHIBITEMPO_URL`, `CHIBITEMPO_AUTH_TOKEN`, `CHIBITEMPO_AUTH_TOKEN_FILE`;
/// 4. else `http://127.0.0.1:7777` without a token.
///
/// A token that was not given on the command line belongs to a URL: that of
/// its named environment, or `CHIBITEMPO_URL` (the default URL when unset)
/// for the variables. With `--address` pointing at another server it is not
/// sent, and a 401 says why ([`Client::with_token_note`]).
pub fn connect(conn: &ConnOpts, m: &ArgMatches) -> CliResult<Client> {
    let named = match &conn.env {
        Some(name) => Some((name.as_str(), envconfig::lookup(name)?.0)),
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
    } else if let Some((_, env)) = &named {
        env.url.clone()
    } else {
        conn.address.clone()
    }
    .unwrap_or_else(|| DEFAULT_URL.to_owned());
    if flag_token {
        return Client::new(&url, conn.token.clone(), conn.command_timeout);
    }
    if flag_token_file {
        let token = conn
            .token_file
            .as_deref()
            .map(envconfig::read_token_file)
            .transpose()?;
        return Client::new(&url, token, conn.command_timeout);
    }
    // The configured token (a file is read only if the token is sent), where
    // it came from and the URL it belongs to.
    let (inline, file, source, home) = match &named {
        Some((name, env)) => (
            env.token.clone(),
            env.token_file.as_deref(),
            format!("the token of environment {name:?}"),
            env.url.clone().unwrap_or_else(|| DEFAULT_URL.to_owned()),
        ),
        None => (
            conn.token.as_deref().map(|t| t.trim().to_owned()),
            conn.token_file.as_deref(),
            format!(
                "the token from {}",
                if conn.token.is_some() {
                    "CHIBITEMPO_AUTH_TOKEN"
                } else {
                    "CHIBITEMPO_AUTH_TOKEN_FILE"
                }
            ),
            std::env::var("CHIBITEMPO_URL")
                .ok()
                .filter(|u| !u.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_URL.to_owned()),
        ),
    };
    let configured = inline.is_some() || file.is_some();
    if flag_url && configured && !same_server(&url, &home) {
        let note = format!(
            "{source} is sent only to {home} (its own server), not to {url} given with \
             --address; pass --token-file or --token for that server"
        );
        return Ok(Client::new(&url, None, conn.command_timeout)?.with_token_note(note));
    }
    let token = match (inline, file) {
        (Some(t), _) => Some(t),
        (None, Some(p)) => Some(envconfig::read_token_file(p)?),
        (None, None) => None,
    };
    Client::new(&url, token, conn.command_timeout)
}

/// Client options that take a value (long names without the dashes);
/// `-o` is the one short form.
const CLIENT_VALUE_OPTIONS: &[&str] = &[
    "address",
    "url",
    "token",
    "token-file",
    "env",
    "command-timeout",
    "output",
    "time-format",
    "color",
];

/// Whether `arg` is a client option, and if so whether its value is the next
/// argument (`-o json`, `--address URL`) rather than attached (`-ojson`,
/// `--output=json`).
fn client_option(arg: &str) -> Option<bool> {
    if let Some(long) = arg.strip_prefix("--") {
        let (name, attached) = match long.split_once('=') {
            Some((name, _)) => (name, true),
            None => (long, false),
        };
        return CLIENT_VALUE_OPTIONS.contains(&name).then_some(!attached);
    }
    match arg.strip_prefix("-o") {
        Some("") => Some(true),
        Some(_) => Some(false),
        None => None,
    }
}

/// Moves client options written before the command noun (`chibitempo -o
/// json run list`, `chibitempo --address URL --token-file F run list`) to
/// just after it (after `server status`), where clap expects them. The
/// server commands (`serve`, `backup`, `server start-dev`, ...) are left
/// alone, so client options before them stay errors: `chibitempo --token x
/// serve` must not start a server without authentication.
pub fn normalize_args(args: Vec<OsString>) -> Vec<OsString> {
    let word = |i: usize| args.get(i).and_then(|a| a.to_str());
    let mut i = 1;
    while let Some(a) = word(i) {
        match client_option(a) {
            Some(true) => i += 2,
            Some(false) => i += 1,
            None => break,
        }
    }
    if i == 1 || i >= args.len() {
        return args;
    }
    let after = match word(i).unwrap_or_default() {
        "run" | "runs" | "schedule" | "schedules" | "worker" | "workers" | "api" | "env"
        | "mcp" | "commands" => i + 1,
        "server" if word(i + 1) == Some("status") => i + 2,
        _ => return args,
    };
    let mut moved = Vec::with_capacity(args.len());
    moved.push(args[0].clone());
    moved.extend_from_slice(&args[i..after]);
    moved.extend_from_slice(&args[1..i]);
    moved.extend_from_slice(&args[after..]);
    moved
}

/// Where a command line leads: the subcommands it names (`["run",
/// "start"]`), the innermost command, and the words that are neither
/// options, option values nor subcommands.
fn walk<'a>(
    root: &'a clap::Command,
    args: &[String],
) -> (Vec<String>, &'a clap::Command, Vec<String>) {
    let takes_value = |cmd: &clap::Command, token: &str| -> bool {
        if client_option(token) == Some(true) {
            return true;
        }
        if token.contains('=') {
            return false;
        }
        let arg = if let Some(long) = token.strip_prefix("--") {
            cmd.get_arguments().find(|a| {
                a.get_long() == Some(long)
                    || a.get_all_aliases()
                        .is_some_and(|aliases| aliases.contains(&long))
            })
        } else {
            let mut shorts = token.trim_start_matches('-').chars();
            match (shorts.next(), shorts.next()) {
                (Some(c), None) => cmd.get_arguments().find(|a| a.get_short() == Some(c)),
                _ => None,
            }
        };
        arg.is_some_and(|a| a.get_action().takes_values())
    };
    let mut cmd = root;
    let (mut path, mut words) = (Vec::new(), Vec::new());
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        if a == "--" {
            words.extend(it.cloned());
            break;
        }
        if a.starts_with('-') && a.len() > 1 {
            if takes_value(cmd, a) {
                it.next();
            }
            continue;
        }
        if words.is_empty()
            && let Some(sub) = cmd.find_subcommand(a)
        {
            cmd = sub;
            path.push(sub.get_name().to_owned());
            continue;
        }
        words.push(a.clone());
    }
    (path, cmd, words)
}

/// Whether errors of this command line are reported as JSON: `-o json|jsonl`
/// (or `CHIBITEMPO_OUTPUT`), or `auto` (also an invalid format) with stdout
/// not a terminal.
fn errors_as_json(args: &[String]) -> bool {
    let mut output = std::env::var("CHIBITEMPO_OUTPUT").ok();
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        if a == "--" {
            break;
        }
        if a == "-o" || a == "--output" {
            output = it.next().cloned();
        } else if let Some(v) = a.strip_prefix("--output=") {
            output = Some(v.to_owned());
        } else if !a.starts_with("--")
            && let Some(v) = a.strip_prefix("-o")
        {
            output = Some(v.trim_start_matches('=').to_owned());
        }
    }
    match output.as_deref().map(str::trim) {
        Some("json" | "jsonl") => true,
        Some("text" | "none") => false,
        _ => !std::io::stdout().is_terminal(),
    }
}

/// Where to look for a mistyped top-level command.
fn command_hint(word: &str) -> Option<String> {
    let w = word.to_ascii_lowercase();
    Some(match w.as_str() {
        "status" | "stats" | "health" | "ping" | "info" => {
            "the server's status and run counts: `chibitempo server status` (or `chibitempo api \
             GET /v1/stats`)"
                .to_owned()
        }
        "workflow" | "workflows" | "wf" | "job" | "jobs" | "execution" | "executions" => {
            "an execution of a workflow is a run: `chibitempo run list`, `chibitempo run start \
             -w <workflow>`"
                .to_owned()
        }
        "start" | "execute" | "describe" | "get" | "list" | "ls" | "show" | "result" | "wait"
        | "cancel" | "terminate" | "retry" | "delete" | "signal" | "steps" | "trace" | "count" => {
            format!("did you mean `chibitempo run {w}`?")
        }
        "task-queue" | "queue" | "queues" | "poller" | "pollers" => {
            "workers and the queues they poll: `chibitempo worker list`".to_owned()
        }
        "cron" | "crons" => "cron schedules: `chibitempo schedule list`".to_owned(),
        "version" => "`chibitempo --version`".to_owned(),
        "config" | "login" | "context" => {
            "server URLs and tokens by name: `chibitempo env set <name> --url <url>`".to_owned()
        }
        _ => return None,
    })
}

/// Reports a command line parse error. `Some(text)`: print it on stderr and
/// exit 2. That is one JSON line (`{"error": {"code": "usage", ...}}`) when
/// the output would be JSON, else clap's report with a usage line naming
/// only what the command requires (clap's own counts options set through
/// the environment, such as `--address <URL>`). `None` leaves the error to
/// clap: help and version, `chibitempo` alone, and the server commands.
pub fn usage_error(args: &[String], err: &clap::Error) -> Option<String> {
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    if matches!(
        err.kind(),
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
    ) || args.len() <= 1
    {
        return None;
    }
    let mut root = <crate::config::Cli as clap::CommandFactory>::command();
    root.build();
    let (path, cmd, words) = walk(&root, args);
    let server = match path.first().map(String::as_str) {
        Some("serve" | "openapi" | "healthcheck" | "backup" | "restore") => true,
        Some("server") => path.get(1).is_some_and(|p| p == "start-dev"),
        _ => false,
    };
    let json = errors_as_json(args);
    let missing_command = err.kind() == ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand;
    if server || (missing_command && !json) {
        return None;
    }
    let name = std::iter::once("chibitempo")
        .chain(path.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    let squash = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    // clap's report: the message, tips, its usage line, a pointer to --help.
    let (mut message, mut tips) = (String::new(), Vec::new());
    if missing_command {
        let subs: Vec<&str> = cmd
            .get_subcommands()
            .map(|s| s.get_name())
            .filter(|s| *s != "help")
            .collect();
        message = format!("`{name}` needs a command: {}", subs.join(", "));
    } else {
        let rendered = err.render().to_string();
        for (i, section) in rendered.split("\n\n").enumerate() {
            let s = section.trim();
            if i == 0 {
                message = squash(s.trim_start_matches("error:"));
            } else if !s.is_empty()
                && !s.starts_with("Usage:")
                && !s.starts_with("For more information")
            {
                tips.extend(
                    s.lines()
                        .map(|l| squash(l.trim().trim_start_matches("tip:")))
                        .filter(|l| !l.is_empty()),
                );
            }
        }
    }
    // Better advice than clap's for the common slips.
    if err.kind() == ErrorKind::InvalidSubcommand
        && path.is_empty()
        && let Some(ContextValue::String(word)) = err.get(ContextKind::InvalidSubcommand)
        && let Some(hint) = command_hint(word)
    {
        tips.insert(0, hint);
    }
    if path == ["api"]
        && err.kind() == ErrorKind::MissingRequiredArgument
        && let [only] = words.as_slice()
        && only.starts_with('/')
    {
        message = format!("METHOD missing: did you mean `chibitempo api GET {only}`?");
    }
    let usage = cmd.clone().render_usage().to_string();
    let mut usage = Some(squash(usage.trim_start_matches("Usage:")));
    // `help` takes command names only; its own usage line and `help run
    // --help` would only confuse.
    if path.first().is_some_and(|p| p == "help") {
        let target = path[1..].join(" ");
        let (help, flag) = if target.is_empty() {
            ("chibitempo help".to_owned(), "chibitempo --help".to_owned())
        } else {
            (
                format!("chibitempo help {target}"),
                format!("chibitempo {target} --help"),
            )
        };
        tips = vec![format!(
            "help takes command names only, no options: `{help}` or `{flag}`"
        )];
        usage = None;
    }
    if json {
        let mut hint = tips.clone();
        if let Some(usage) = &usage {
            hint.push(format!("usage: {usage}; see `{name} --help`"));
        }
        let e = CliError::usage(message).with("hint", hint.join("; "));
        return Some(serde_json::to_string(&e.to_json()).expect("serialize JSON"));
    }
    let color = std::io::stderr().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    let mut text = if color {
        format!("\x1b[1;31merror:\x1b[0m {message}\n")
    } else {
        format!("error: {message}\n")
    };
    for tip in &tips {
        text.push_str(&format!("\n  tip: {tip}"));
    }
    if !tips.is_empty() {
        text.push('\n');
    }
    if let Some(usage) = usage {
        text.push_str(&format!(
            "\nUsage: {usage}\n\nFor more information, try '--help'."
        ));
    }
    Some(text.trim_end().to_owned())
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

    /// The report of a command line that does not parse (after
    /// normalization, as `main` does it).
    fn report(args: &[&str]) -> Option<String> {
        let args = normalize_args(args.iter().map(OsString::from).collect());
        let err = Cli::command()
            .try_get_matches_from(&args)
            .expect_err("invalid");
        let args: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        usage_error(&args, &err)
    }

    fn json_report(args: &[&str]) -> serde_json::Value {
        let text = report(args).expect("reported");
        assert!(!text.contains('\n'), "one line: {text}");
        let v: serde_json::Value = serde_json::from_str(&text).expect("JSON");
        v["error"].clone()
    }

    #[test]
    fn usage_errors_become_json_when_asked() {
        let e = json_report(&["chibitempo", "run", "describe", "-o", "json"]);
        assert_eq!(e["code"], "usage");
        assert!(e["message"].as_str().unwrap().contains("RUN_ID"), "{e}");
        let text = report(&["chibitempo", "run", "describe", "-o", "text"]).expect("text");
        assert!(text.starts_with("error: "), "{text}");
        assert!(text.contains("Usage: chibitempo run describe"), "{text}");
        assert!(report(&["chibitempo", "serve", "--bogus", "-o", "json"]).is_none());
        assert!(report(&["chibitempo", "-o", "json", "serve"]).is_none());
        assert!(report(&["chibitempo", "--token", "x", "server", "start-dev"]).is_none());
        assert!(report(&["chibitempo", "run", "--help"]).is_none());
    }

    /// Messages carry no clap boilerplate, hints are never empty, and the
    /// usage line shows what the command requires (not options that were
    /// merely set in the environment).
    #[test]
    fn usage_errors_are_clean() {
        let e = json_report(&[
            "chibitempo",
            "run",
            "start",
            "-w",
            "x",
            "--delay",
            "15",
            "-o",
            "json",
        ]);
        let message = e["message"].as_str().unwrap();
        assert!(message.contains("has no unit"), "{e}");
        assert!(!message.contains("For more information"), "{e}");
        let hint = e["hint"].as_str().expect("a hint");
        assert!(
            hint.contains("usage: chibitempo run start [OPTIONS] --workflow <NAME>"),
            "{hint}"
        );
        assert!(!hint.contains("--address"), "{hint}");
        let e = json_report(&[
            "chibitempo",
            "run",
            "start",
            "-w",
            "x",
            "--delay",
            "1m",
            "--start-at",
            "2030-01-01T00:00:00Z",
            "--address",
            "http://h:1",
            "-o",
            "json",
        ]);
        assert!(
            e["message"]
                .as_str()
                .unwrap()
                .contains("cannot be used with"),
            "{e}"
        );
        assert!(!e["hint"].as_str().unwrap().contains("--address"), "{e}");
        let e = json_report(&["chibitempo", "run", "list", "-o", "yaml", "-o", "json"]);
        assert!(e["message"].as_str().unwrap().contains("yaml"), "{e}");
    }

    #[test]
    fn top_level_mistakes_get_json_errors_and_advice() {
        let e = json_report(&["chibitempo", "stats", "-o", "json"]);
        assert!(e["message"].as_str().unwrap().contains("stats"), "{e}");
        assert!(
            e["hint"]
                .as_str()
                .unwrap()
                .contains("chibitempo server status"),
            "{e}"
        );
        let e = json_report(&["chibitempo", "workflow", "list", "-o", "jsonl"]);
        assert!(
            e["hint"].as_str().unwrap().contains("chibitempo run list"),
            "{e}"
        );
        let e = json_report(&["chibitempo", "--bogus", "run", "list", "-o", "json"]);
        assert!(e["message"].as_str().unwrap().contains("--bogus"), "{e}");
        let e = json_report(&["chibitempo", "api", "/v1/stats", "-o", "json"]);
        assert_eq!(
            e["message"],
            "METHOD missing: did you mean `chibitempo api GET /v1/stats`?"
        );
        let e = json_report(&["chibitempo", "run", "-o", "json"]);
        assert!(
            e["message"].as_str().unwrap().contains("start, execute"),
            "{e}"
        );
        let e = json_report(&["chibitempo", "schedule", "pauze", "x", "-o", "json"]);
        assert!(e["hint"].as_str().unwrap().contains("pause"), "{e}");
        let text = report(&["chibitempo", "api", "/v1/stats", "-o", "text"]).expect("text");
        assert!(
            text.starts_with("error: METHOD missing: did you mean `chibitempo api GET /v1/stats`?"),
            "{text}"
        );
    }

    /// `help` with options: a hint that names the right commands, not the
    /// usage line of `help run`.
    #[test]
    fn help_with_options_points_to_plain_help() {
        for args in [
            &["chibitempo", "-o", "json", "help", "run"][..],
            &["chibitempo", "help", "run", "-o", "json"][..],
        ] {
            let e = json_report(args);
            let hint = e["hint"].as_str().unwrap();
            assert_eq!(
                hint,
                "help takes command names only, no options: `chibitempo help run` or \
                 `chibitempo run --help`",
                "{args:?}"
            );
        }
        let e = json_report(&["chibitempo", "-o", "json", "help"]);
        assert!(
            e["hint"]
                .as_str()
                .unwrap()
                .contains("`chibitempo help` or `chibitempo --help`"),
            "{e}"
        );
        let text = report(&["chibitempo", "help", "run", "-o", "text"]).expect("text");
        assert!(
            text.contains("tip: help takes command names only"),
            "{text}"
        );
        assert!(!text.contains("Usage:"), "{text}");
    }

    #[test]
    fn client_options_before_the_noun_are_moved_after_it() {
        let norm = |args: &[&str]| -> Vec<String> {
            normalize_args(args.iter().map(OsString::from).collect())
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(
            norm(&["chibitempo", "-o", "json", "run", "list"]),
            ["chibitempo", "run", "-o", "json", "list"]
        );
        assert_eq!(
            norm(&[
                "chibitempo",
                "--address",
                "http://h:1",
                "--token-file",
                "/t",
                "--output=json",
                "-ojsonl",
                "run",
                "list",
                "-w",
                "x",
            ]),
            [
                "chibitempo",
                "run",
                "--address",
                "http://h:1",
                "--token-file",
                "/t",
                "--output=json",
                "-ojsonl",
                "list",
                "-w",
                "x",
            ]
        );
        assert_eq!(
            norm(&["chibitempo", "--env", "prod", "server", "status"]),
            ["chibitempo", "server", "status", "--env", "prod"]
        );
        // Left alone: server commands, unknown options, nothing to move.
        for args in [
            &["chibitempo", "--token", "x", "serve"][..],
            &[
                "chibitempo",
                "--address",
                "http://h:1",
                "server",
                "start-dev",
            ][..],
            &["chibitempo", "--bogus", "run", "list"][..],
            &["chibitempo", "run", "list", "-o", "json"][..],
            &["chibitempo", "-o"][..],
            &["chibitempo", "-o", "run", "list"][..],
        ] {
            assert_eq!(norm(args), args, "{args:?}");
        }
        // The moved options parse as if written after the noun.
        for args in [
            &["chibitempo", "-o", "json", "run", "list"][..],
            &["chibitempo", "--output=json", "run", "list"][..],
            &["chibitempo", "-ojson", "--url", "http://h:1", "runs", "ls"][..],
        ] {
            let m = Cli::command()
                .try_get_matches_from(normalize_args(args.iter().map(OsString::from).collect()))
                .expect("parses");
            let cli = Cli::from_arg_matches(&m).expect("matches");
            let Command::Run(cmd) = cli.command else {
                panic!("run")
            };
            assert_eq!(cmd.out.output, OutputArg::Json, "{args:?}");
        }
        // Still an error before a server command.
        assert!(
            Cli::command()
                .try_get_matches_from(normalize_args(
                    ["chibitempo", "--token", "x", "serve"]
                        .iter()
                        .map(OsString::from)
                        .collect()
                ))
                .is_err()
        );
    }

    #[test]
    fn schedule_update_keeps_what_is_not_given() {
        let (cli, _) = parse(&["chibitempo", "schedule", "update", "s", "--unpaused"]);
        let Command::Schedule(cmd) = cli.command else {
            panic!("schedule")
        };
        let ScheduleSub::Update(a) = cmd.command else {
            panic!("update")
        };
        let (opts, paused) = a.opts.split();
        assert_eq!(paused, Some(false));
        assert!(opts.timezone.is_none() && opts.queue.is_none() && opts.overlap.is_none());
        assert!(
            Cli::command()
                .try_get_matches_from([
                    "chibitempo",
                    "schedule",
                    "update",
                    "s",
                    "--paused",
                    "--unpaused"
                ])
                .is_err()
        );
        // Its help shows no creation defaults.
        let mut root = Cli::command();
        root.build();
        let update = root
            .find_subcommand("schedule")
            .and_then(|s| s.find_subcommand("update"))
            .expect("update");
        let help = update.clone().render_help().to_string();
        for option in ["--timezone", "--queue", "--overlap", "--catchup-window"] {
            let line = help.lines().find(|l| l.contains(option)).expect(option);
            assert!(!line.contains("default"), "{line}");
        }
        assert!(help.contains("--unpaused"), "{help}");
    }

    #[test]
    fn cancel_reason_is_a_general_option() {
        let mut root = Cli::command();
        root.build();
        let cancel = root
            .find_subcommand("run")
            .and_then(|s| s.find_subcommand("cancel"))
            .expect("cancel");
        let reason = cancel
            .get_arguments()
            .find(|a| a.get_id() == "reason")
            .expect("reason");
        assert_eq!(reason.get_help_heading(), None);
        parse(&["chibitempo", "run", "terminate", "r1"]);
        parse(&["chibitempo", "schedule", "pause", "s", "--reason", "why"]);
        parse(&["chibitempo", "schedule", "resume", "s"]);
        parse(&["chibitempo", "schedule", "unpause", "s"]);
    }
}
