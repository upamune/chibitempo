//! Wire types shared by the HTTP API and the engine.
//!
//! Every type here is part of the public API contract: it is serialized as JSON
//! (snake_case field names) and described in the generated OpenAPI document,
//! which in turn drives the generated TypeScript SDK. Change with care.
//!
//! Conventions:
//! * Timestamps are RFC 3339 strings in UTC (`2026-01-02T03:04:05.678Z`).
//! * Durations are integer milliseconds and always carry a `_ms` suffix.
//! * User payloads (`input`, `output`, signal `payload`, `metadata`, ...) are
//!   arbitrary JSON values. The server never inspects them; they are passed
//!   through verbatim as [`RawValue`]s.
//! * Response fields are always present; "absent" is encoded as `null`.

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::value::RawValue;
use utoipa::{IntoParams, ToSchema};

/// A point in time (UTC).
pub type Timestamp = DateTime<Utc>;

/// An arbitrary, opaque JSON value passed through without parsing.
pub type JsonValue = Box<RawValue>;

/// The queue used when a request does not name one.
pub const DEFAULT_QUEUE: &str = "default";

/// Serializes timestamps with millisecond precision and a `Z` suffix.
pub(crate) mod ts {
    use super::*;

    pub fn serialize<S: Serializer>(t: &Timestamp, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&t.to_rfc3339_opts(SecondsFormat::Millis, true))
    }

    pub mod option {
        use super::*;

        pub fn serialize<S: Serializer>(t: &Option<Timestamp>, s: S) -> Result<S::Ok, S::Error> {
            match t {
                Some(t) => s.serialize_str(&t.to_rfc3339_opts(SecondsFormat::Millis, true)),
                None => s.serialize_none(),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Runs
// ---------------------------------------------------------------------------

/// Lifecycle state of a run.
///
/// * `pending` — waiting to be picked up by a worker (possibly not before `wake_at`).
/// * `running` — leased by a worker that is currently executing it.
/// * `suspended` — parked: sleeping, backing off before a step retry, or waiting
///   for a signal / child run. Becomes claimable again at `wake_at` (if set) or
///   when the awaited signal / child arrives.
/// * `completed`, `failed`, `cancelled` — terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Pending,
    Running,
    Suspended,
    Completed,
    Failed,
    Cancelled,
}

impl RunStatus {
    pub const ALL: [RunStatus; 6] = [
        RunStatus::Pending,
        RunStatus::Running,
        RunStatus::Suspended,
        RunStatus::Completed,
        RunStatus::Failed,
        RunStatus::Cancelled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Pending => "pending",
            RunStatus::Running => "running",
            RunStatus::Suspended => "suspended",
            RunStatus::Completed => "completed",
            RunStatus::Failed => "failed",
            RunStatus::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => RunStatus::Pending,
            "running" => RunStatus::Running,
            "suspended" => RunStatus::Suspended,
            "completed" => RunStatus::Completed,
            "failed" => RunStatus::Failed,
            "cancelled" => RunStatus::Cancelled,
            _ => return None,
        })
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            RunStatus::Completed | RunStatus::Failed | RunStatus::Cancelled
        )
    }
}

/// A serialized error, modelled after JavaScript `Error` objects.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ErrorInfo {
    /// Error class / kind, e.g. `TypeError`, `StepFailedError`, `RunTimedOut`.
    #[schema(example = "Error")]
    pub name: String,
    /// Human readable message.
    #[schema(example = "connection refused")]
    pub message: String,
    /// Optional stack trace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub stack: Option<String>,
    /// Optional structured details (any JSON value).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<serde_json::Value>, nullable = false)]
    pub data: Option<JsonValue>,
}

impl ErrorInfo {
    pub fn new(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            message: message.into(),
            stack: None,
            data: None,
        }
    }
}

/// A run without its (potentially large) input/output payloads. Returned by list endpoints.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RunSummary {
    /// Run id (UUIDv7, time ordered).
    #[schema(example = "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b")]
    pub id: String,
    /// Workflow (job type) name.
    #[schema(example = "send-report")]
    pub workflow: String,
    /// Task queue the run is dispatched on.
    #[schema(example = "default")]
    pub queue: String,
    pub status: RunStatus,
    /// Number of times the run has been leased to a worker so far.
    pub attempt: i64,
    /// Client supplied de-duplication key, if any.
    #[schema(required = true)]
    pub idempotency_key: Option<String>,
    /// Parent run when this run was started by `invoke` from another run.
    #[schema(required = true)]
    pub parent_run_id: Option<String>,
    /// Step key in the parent run that awaits this run.
    #[schema(required = true)]
    pub parent_step_key: Option<String>,
    /// Schedule that started this run, if any.
    #[schema(required = true)]
    pub schedule_id: Option<String>,
    /// Arbitrary user metadata attached at start.
    #[schema(value_type = Option<serde_json::Value>, required = true)]
    pub metadata: Option<JsonValue>,
    /// Failure / cancellation details for `failed` and `cancelled` runs.
    #[schema(required = true)]
    pub error: Option<ErrorInfo>,
    /// When a `pending` / `suspended` run becomes claimable. `null` for a suspended
    /// run means it waits indefinitely for a signal or child run.
    #[serde(serialize_with = "ts::option::serialize")]
    #[schema(required = true)]
    pub wake_at: Option<DateTime<Utc>>,
    /// Overall execution timeout, if configured.
    #[schema(required = true)]
    pub timeout_ms: Option<i64>,
    /// Absolute deadline derived from `timeout_ms` (cleared once terminal).
    #[serde(serialize_with = "ts::option::serialize")]
    #[schema(required = true)]
    pub deadline_at: Option<DateTime<Utc>>,
    /// Worker currently (or most recently) executing the run.
    #[schema(required = true)]
    pub worker_id: Option<String>,
    /// Lease expiry while `running`.
    #[serde(serialize_with = "ts::option::serialize")]
    #[schema(required = true)]
    pub lease_expires_at: Option<DateTime<Utc>>,
    /// Consecutive lease expiries without progress in between: the workers
    /// holding the run stopped (crashed) without recording a step, suspending
    /// or finishing it. Every expiry after the first delays the next claim;
    /// at the server's `--max-lease-expiries` the run fails with
    /// `LeaseExpiredRepeatedly`. Reset by progress. Not sent by servers
    /// older than this field.
    #[schema(required = false, minimum = 0, example = 0)]
    pub lease_expiries: i64,
    #[serde(serialize_with = "ts::serialize")]
    pub created_at: DateTime<Utc>,
    #[serde(serialize_with = "ts::serialize")]
    pub updated_at: DateTime<Utc>,
    /// First time the run was leased.
    #[serde(serialize_with = "ts::option::serialize")]
    #[schema(required = true)]
    pub started_at: Option<DateTime<Utc>>,
    /// When the run reached a terminal state.
    #[serde(serialize_with = "ts::option::serialize")]
    #[schema(required = true)]
    pub completed_at: Option<DateTime<Utc>>,
}

/// A run including its input and output payloads.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Run {
    #[serde(flatten)]
    pub summary: RunSummary,
    /// Input passed at start (any JSON value).
    #[schema(value_type = Option<serde_json::Value>, required = true)]
    pub input: Option<JsonValue>,
    /// Return value of a `completed` run (any JSON value).
    #[schema(value_type = Option<serde_json::Value>, required = true)]
    pub output: Option<JsonValue>,
}

/// Request body of `startRun`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StartRunRequest {
    /// Workflow (job type) name. Workers register handlers by this name.
    #[schema(example = "send-report")]
    #[schema(
        min_length = 1,
        max_length = 256,
        pattern = r"^[^\u0000-\u001F\u007F]+$"
    )]
    pub workflow: String,
    /// Task queue. Defaults to `default`.
    #[serde(default)]
    #[schema(
        min_length = 1,
        max_length = 256,
        pattern = r"^[^\u0000-\u001F\u007F]+$"
    )]
    pub queue: Option<String>,
    /// Workflow input (any JSON value).
    #[serde(default)]
    #[schema(value_type = Option<serde_json::Value>)]
    pub input: Option<JsonValue>,
    /// De-duplication key. If a run of the same workflow with this key already
    /// exists, that run is returned (with `created: false`) instead of starting a
    /// new one. Keys are unique across all workflows: a key already used by a run
    /// of another workflow is rejected with `409 idempotency_conflict`.
    #[serde(default)]
    #[schema(min_length = 1, max_length = 512)]
    pub idempotency_key: Option<String>,
    /// Do not start before this time. Mutually exclusive with `delay_ms`.
    #[serde(default)]
    pub start_at: Option<DateTime<Utc>>,
    /// Do not start before `now + delay_ms`. Mutually exclusive with `start_at`.
    #[serde(default)]
    #[schema(minimum = 0)]
    pub delay_ms: Option<i64>,
    /// Fail the run with `RunTimedOut` if it has not finished within this many
    /// milliseconds of its (scheduled) start.
    #[serde(default)]
    #[schema(minimum = 1)]
    pub timeout_ms: Option<i64>,
    /// Arbitrary metadata stored with the run (any JSON value).
    #[serde(default)]
    #[schema(value_type = Option<serde_json::Value>)]
    pub metadata: Option<JsonValue>,
}

/// Response of `startRun`.
#[derive(Debug, Serialize, ToSchema)]
pub struct StartRunResponse {
    pub run: Run,
    /// `false` when an existing run was returned because of `idempotency_key`.
    pub created: bool,
}

/// Query parameters of `listRuns`.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListRunsParams {
    /// Only runs in one of these statuses: one status, or several separated
    /// by commas (`pending,running,suspended` lists the unfinished runs).
    #[serde(default, deserialize_with = "run_statuses")]
    #[param(value_type = Option<Vec<RunStatus>>, style = Form, explode = false)]
    pub status: Option<Vec<RunStatus>>,
    /// Only runs of this workflow.
    pub workflow: Option<String>,
    /// Only runs on this queue.
    pub queue: Option<String>,
    /// Only runs started by this schedule.
    pub schedule_id: Option<String>,
    /// Only child runs of this parent run.
    pub parent_run_id: Option<String>,
    /// Page size (1-500, default 50).
    #[param(minimum = 1, maximum = 500)]
    pub limit: Option<u32>,
    /// Opaque cursor from a previous page's `next_cursor`.
    pub cursor: Option<String>,
}

/// A comma-separated list of run statuses (`pending,running`); every value
/// must be a status.
fn run_statuses<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Vec<RunStatus>>, D::Error> {
    let list = String::deserialize(d)?;
    list.split(',')
        .map(|value| {
            RunStatus::parse(value.trim()).ok_or_else(|| {
                serde::de::Error::custom(format!(
                    "unknown status {value:?}: expected pending, running, suspended, \
                     completed, failed or cancelled (several separated by commas)"
                ))
            })
        })
        .collect::<Result<_, _>>()
        .map(Some)
}

/// A page of runs, newest first.
#[derive(Debug, Serialize, ToSchema)]
pub struct RunList {
    pub items: Vec<RunSummary>,
    /// Pass as `cursor` to fetch the next page; `null` when there are no more results.
    #[schema(required = true)]
    pub next_cursor: Option<String>,
}

/// Request body of `cancelRun`.
#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CancelRunRequest {
    /// Optional human readable reason, stored in the run's `error.message`.
    #[serde(default)]
    pub reason: Option<String>,
}

/// Query parameters of `waitRun`.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct WaitRunParams {
    /// Maximum time to wait for the run to reach a terminal state (0-60000, default 30000).
    #[param(minimum = 0, maximum = 60000)]
    pub timeout_ms: Option<u64>,
}

/// Request body of `waitRuns`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitRunsRequest {
    /// Runs to wait for (1-1000 ids of 1-128 characters without control
    /// characters; duplicates are ignored).
    #[schema(min_items = 1, max_items = 1000)]
    pub run_ids: Vec<String>,
    /// Maximum time to wait for one of the runs to reach a terminal state
    /// (0-60000, default 30000).
    #[serde(default)]
    #[schema(minimum = 0, maximum = 60000)]
    pub timeout_ms: Option<u64>,
}

/// Response of `waitRuns`.
#[derive(Debug, Serialize, ToSchema)]
pub struct WaitRunsResponse {
    /// Listed runs that are terminal, with their output / error. Empty when
    /// the wait timed out (or the server is shutting down).
    pub runs: Vec<Run>,
    /// Listed ids of runs that do not exist (never did, or were deleted).
    pub missing: Vec<String>,
    /// Server memory reserved for `runs` until the response is dropped
    /// (once serialized); not part of the wire format.
    #[serde(skip)]
    #[allow(dead_code)] // Held for its `Drop`.
    pub(crate) reservation: Option<crate::engine::Reservation>,
}

impl WaitRunsResponse {
    /// No runs.
    pub(crate) fn empty() -> Self {
        WaitRunsResponse {
            runs: Vec::new(),
            missing: Vec::new(),
            reservation: None,
        }
    }

    /// `true` if neither list has an entry.
    pub fn is_empty(&self) -> bool {
        self.runs.is_empty() && self.missing.is_empty()
    }
}

/// Query parameters of `listRunSteps`.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListStepsParams {
    /// Only steps resolved after the one with this `seq` (`seq` greater than
    /// this value), ordered by `seq` instead of creation order. Open steps
    /// (`waiting`, `retrying`) have no `seq` and are left out. Pass the
    /// highest `seq` seen so far to fetch only what resolved since.
    #[param(minimum = 0)]
    pub after_seq: Option<i64>,
    /// Only steps in one of these statuses: one status, or several separated
    /// by commas (`waiting,retrying` lists the open steps, which say what a
    /// suspended run waits for, without the outputs of all the others).
    /// Combined with `after_seq`, both apply: open steps have no `seq`, so
    /// only `completed`, `failed` and `timed_out` can match then.
    #[serde(default, deserialize_with = "step_statuses")]
    #[param(value_type = Option<Vec<StepStatus>>, style = Form, explode = false)]
    pub status: Option<Vec<StepStatus>>,
}

/// A comma-separated list of step statuses (`waiting,retrying`); every value
/// must be a step status.
fn step_statuses<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Vec<StepStatus>>, D::Error> {
    let list = String::deserialize(d)?;
    list.split(',')
        .map(|value| {
            StepStatus::parse(value.trim()).ok_or_else(|| {
                serde::de::Error::custom(format!(
                    "unknown step status {value:?}: expected completed, failed, retrying, \
                     waiting or timed_out (several separated by commas)"
                ))
            })
        })
        .collect::<Result<_, _>>()
        .map(Some)
}

// ---------------------------------------------------------------------------
// Steps
// ---------------------------------------------------------------------------

/// What a step represents.
///
/// * `run` — user code executed by the worker (memoized result).
/// * `sleep` — durable timer.
/// * `signal` — wait for an external signal.
/// * `invoke` — start a child run and wait for its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    Run,
    Sleep,
    Signal,
    Invoke,
}

impl StepKind {
    pub fn as_str(self) -> &'static str {
        match self {
            StepKind::Run => "run",
            StepKind::Sleep => "sleep",
            StepKind::Signal => "signal",
            StepKind::Invoke => "invoke",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "run" => StepKind::Run,
            "sleep" => StepKind::Sleep,
            "signal" => StepKind::Signal,
            "invoke" => StepKind::Invoke,
            _ => return None,
        })
    }
}

/// State of a step.
///
/// * `completed` — finished; `output` holds the result.
/// * `failed` — permanently failed; `error` holds the last error.
/// * `retrying` — a `run` step failed and will be retried at `wake_at`.
/// * `waiting` — a `sleep` until `wake_at`, a `signal` wait (timeout at `wake_at`, if any),
///   or an `invoke` waiting for `child_run_id`.
/// * `timed_out` — a `signal` wait whose timeout elapsed before a signal arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Completed,
    Failed,
    Retrying,
    Waiting,
    TimedOut,
}

impl StepStatus {
    pub const ALL: [StepStatus; 5] = [
        StepStatus::Completed,
        StepStatus::Failed,
        StepStatus::Retrying,
        StepStatus::Waiting,
        StepStatus::TimedOut,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            StepStatus::Completed => "completed",
            StepStatus::Failed => "failed",
            StepStatus::Retrying => "retrying",
            StepStatus::Waiting => "waiting",
            StepStatus::TimedOut => "timed_out",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "completed" => StepStatus::Completed,
            "failed" => StepStatus::Failed,
            "retrying" => StepStatus::Retrying,
            "waiting" => StepStatus::Waiting,
            "timed_out" => StepStatus::TimedOut,
            _ => return None,
        })
    }
}

/// A durable checkpoint inside a run.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Step {
    /// Step key, unique within the run. Chosen by workflow code.
    #[schema(example = "fetch-data")]
    pub key: String,
    pub kind: StepKind,
    pub status: StepStatus,
    /// Number of finished executions (successful or failed) of a `run` step.
    pub attempts: i64,
    /// Result of a `completed` step (any JSON value). Signal payload for `signal`
    /// steps, child output for `invoke` steps.
    #[schema(value_type = Option<serde_json::Value>, required = true)]
    pub output: Option<JsonValue>,
    /// Last error of a `failed` / `retrying` step.
    #[schema(required = true)]
    pub error: Option<ErrorInfo>,
    /// Wake-up time: sleep end, next retry time, or signal-wait timeout.
    #[serde(serialize_with = "ts::option::serialize")]
    #[schema(required = true)]
    pub wake_at: Option<DateTime<Utc>>,
    /// Signal name awaited by a `signal` step.
    #[schema(required = true)]
    pub signal: Option<String>,
    /// Child run of an `invoke` step.
    #[schema(required = true)]
    pub child_run_id: Option<String>,
    #[serde(serialize_with = "ts::serialize")]
    pub created_at: DateTime<Utc>,
    #[serde(serialize_with = "ts::serialize")]
    pub updated_at: DateTime<Utc>,
    #[serde(serialize_with = "ts::option::serialize")]
    #[schema(required = true)]
    pub completed_at: Option<DateTime<Utc>>,
    /// Resolution order within the run: 1, 2, 3, … in the order in which the
    /// run's steps became `completed`, `failed` or `timed_out`; `null` while
    /// the step is `waiting` or `retrying`. Assigned in the transaction that
    /// resolves the step, so unlike `completed_at` it does not depend on the
    /// server clock. `retry_run` renumbers the remaining steps 1…n, keeping
    /// their order.
    #[schema(required = true, minimum = 1, example = 3)]
    pub seq: Option<i64>,
}

/// Steps of a run: all of them in creation order, or (with `after_seq`)
/// those resolved later, in resolution order.
#[derive(Debug, Serialize, ToSchema)]
pub struct StepList {
    pub items: Vec<Step>,
    /// Server memory reserved for `items` until the response is dropped
    /// (once serialized); not part of the wire format.
    #[serde(skip)]
    #[allow(dead_code)] // Held for its `Drop`.
    pub(crate) reservation: Option<crate::engine::Reservation>,
}

// ---------------------------------------------------------------------------
// Events (run history)
// ---------------------------------------------------------------------------

/// Kind of a history event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
pub enum RunEventType {
    #[serde(rename = "run.created")]
    RunCreated,
    #[serde(rename = "run.started")]
    RunStarted,
    #[serde(rename = "run.suspended")]
    RunSuspended,
    #[serde(rename = "run.released")]
    RunReleased,
    #[serde(rename = "run.lease_expired")]
    RunLeaseExpired,
    #[serde(rename = "run.completed")]
    RunCompleted,
    #[serde(rename = "run.failed")]
    RunFailed,
    #[serde(rename = "run.cancelled")]
    RunCancelled,
    #[serde(rename = "run.timed_out")]
    RunTimedOut,
    #[serde(rename = "run.retried")]
    RunRetried,
    #[serde(rename = "step.completed")]
    StepCompleted,
    #[serde(rename = "step.failed")]
    StepFailed,
    #[serde(rename = "step.retry_scheduled")]
    StepRetryScheduled,
    #[serde(rename = "step.sleeping")]
    StepSleeping,
    #[serde(rename = "step.waiting_signal")]
    StepWaitingSignal,
    #[serde(rename = "step.timed_out")]
    StepTimedOut,
    #[serde(rename = "step.child_started")]
    StepChildStarted,
    #[serde(rename = "signal.received")]
    SignalReceived,
}

impl RunEventType {
    pub fn as_str(self) -> &'static str {
        match self {
            RunEventType::RunCreated => "run.created",
            RunEventType::RunStarted => "run.started",
            RunEventType::RunSuspended => "run.suspended",
            RunEventType::RunReleased => "run.released",
            RunEventType::RunLeaseExpired => "run.lease_expired",
            RunEventType::RunCompleted => "run.completed",
            RunEventType::RunFailed => "run.failed",
            RunEventType::RunCancelled => "run.cancelled",
            RunEventType::RunTimedOut => "run.timed_out",
            RunEventType::RunRetried => "run.retried",
            RunEventType::StepCompleted => "step.completed",
            RunEventType::StepFailed => "step.failed",
            RunEventType::StepRetryScheduled => "step.retry_scheduled",
            RunEventType::StepSleeping => "step.sleeping",
            RunEventType::StepWaitingSignal => "step.waiting_signal",
            RunEventType::StepTimedOut => "step.timed_out",
            RunEventType::StepChildStarted => "step.child_started",
            RunEventType::SignalReceived => "signal.received",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "run.created" => RunEventType::RunCreated,
            "run.started" => RunEventType::RunStarted,
            "run.suspended" => RunEventType::RunSuspended,
            "run.released" => RunEventType::RunReleased,
            "run.lease_expired" => RunEventType::RunLeaseExpired,
            "run.completed" => RunEventType::RunCompleted,
            "run.failed" => RunEventType::RunFailed,
            "run.cancelled" => RunEventType::RunCancelled,
            "run.timed_out" => RunEventType::RunTimedOut,
            "run.retried" => RunEventType::RunRetried,
            "step.completed" => RunEventType::StepCompleted,
            "step.failed" => RunEventType::StepFailed,
            "step.retry_scheduled" => RunEventType::StepRetryScheduled,
            "step.sleeping" => RunEventType::StepSleeping,
            "step.waiting_signal" => RunEventType::StepWaitingSignal,
            "step.timed_out" => RunEventType::StepTimedOut,
            "step.child_started" => RunEventType::StepChildStarted,
            "signal.received" => RunEventType::SignalReceived,
            _ => return None,
        })
    }
}

/// One entry of a run's history.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RunEvent {
    /// Monotonically increasing event id (global across runs).
    pub id: i64,
    pub run_id: String,
    #[serde(rename = "type")]
    pub event_type: RunEventType,
    /// Step the event refers to, if any.
    #[schema(required = true)]
    pub step_key: Option<String>,
    /// Event specific details (any JSON value).
    #[schema(value_type = Option<serde_json::Value>, required = true)]
    pub data: Option<JsonValue>,
    #[serde(serialize_with = "ts::serialize")]
    pub at: DateTime<Utc>,
}

/// Query parameters of `listRunEvents`.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListEventsParams {
    /// Only events with `id` greater than this value.
    pub after: Option<i64>,
    /// Page size (1-1000, default 100).
    #[param(minimum = 1, maximum = 1000)]
    pub limit: Option<u32>,
}

/// A page of history events, oldest first.
#[derive(Debug, Serialize, ToSchema)]
pub struct EventList {
    pub items: Vec<RunEvent>,
    /// Pass as `after` to fetch the next page; `null` when there are no more results.
    #[schema(required = true)]
    pub next_after: Option<i64>,
}

// ---------------------------------------------------------------------------
// Signals
// ---------------------------------------------------------------------------

/// Request body of `sendSignal`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SendSignalRequest {
    /// Signal name, matched against `waitForSignal` calls in the workflow.
    #[schema(example = "approval")]
    #[schema(
        min_length = 1,
        max_length = 256,
        pattern = r"^[^\u0000-\u001F\u007F]+$"
    )]
    pub name: String,
    /// Signal payload (any JSON value).
    #[serde(default)]
    #[schema(value_type = Option<serde_json::Value>)]
    pub payload: Option<JsonValue>,
    /// De-duplication key, unique per run: sending it again returns the
    /// original signal (`duplicate: true`), also once the run has finished.
    /// The key identifies that signal: sent again with the same `name`, the
    /// first delivery stands whatever the payload (the first payload wins);
    /// with another `name` it is a `409 idempotency_conflict`.
    #[serde(default)]
    #[schema(min_length = 1, max_length = 512)]
    pub idempotency_key: Option<String>,
}

/// Response of `sendSignal`.
#[derive(Debug, Serialize, ToSchema)]
pub struct SendSignalResponse {
    pub signal_id: i64,
    /// Step that consumed the signal immediately, or `null` if it was buffered
    /// until the workflow waits for it.
    #[schema(required = true)]
    pub delivered_to_step: Option<String>,
    /// `true` when a signal with the same `idempotency_key` had already been sent.
    pub duplicate: bool,
}

// ---------------------------------------------------------------------------
// Worker protocol
// ---------------------------------------------------------------------------

/// A workflow a polling worker can execute.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PollWorkflow {
    /// Workflow name.
    #[schema(
        min_length = 1,
        max_length = 256,
        pattern = r"^[^\u0000-\u001F\u007F]+$"
    )]
    pub name: String,
    /// Maximum number of runs of this workflow to hand out in this poll.
    /// Used by workers to enforce per-workflow concurrency limits.
    #[serde(default)]
    #[schema(minimum = 1)]
    pub max_tasks: Option<u32>,
    /// The workflow definition's timeout: a run of this workflow claimed by
    /// this poll that has no `timeout_ms` (started from the CLI, the web UI
    /// or the raw API) gets this one, its deadline counted from when it
    /// became claimable (its start time on the first claim). Servers before
    /// this field reject it (`400`): omit it when it is not set.
    #[serde(default)]
    #[schema(minimum = 1)]
    pub default_timeout_ms: Option<i64>,
}

/// Request body of `pollTasks`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PollRequest {
    /// Stable identifier of the polling worker process.
    #[schema(example = "host-a:4242:7f3a", min_length = 1, max_length = 256)]
    pub worker_id: String,
    /// Queue to poll. Defaults to `default`.
    #[serde(default)]
    #[schema(
        min_length = 1,
        max_length = 256,
        pattern = r"^[^\u0000-\u001F\u007F]+$"
    )]
    pub queue: Option<String>,
    /// Workflows this worker can execute (1-1000, unique names).
    #[schema(min_items = 1, max_items = 1000)]
    pub workflows: Vec<PollWorkflow>,
    /// Maximum number of tasks to return (1-100, default 1).
    #[serde(default)]
    #[schema(minimum = 1, maximum = 100)]
    pub max_tasks: Option<u32>,
    /// Long-poll duration: how long to wait for work if none is available (0-60000, default 30000).
    #[serde(default)]
    #[schema(minimum = 0, maximum = 60000)]
    pub wait_ms: Option<u64>,
    /// Lease duration for returned tasks (1000-3600000). Defaults to the server setting.
    #[serde(default)]
    #[schema(minimum = 1000, maximum = 3600000)]
    pub lease_ms: Option<u64>,
}

/// A leased run to execute.
#[derive(Debug, Serialize, ToSchema)]
pub struct Task {
    pub run: Run,
    /// Fencing token. Must accompany every call that mutates the run.
    pub lease_id: String,
    #[serde(serialize_with = "ts::serialize")]
    pub lease_expires_at: DateTime<Utc>,
    /// All recorded steps of the run (the memoized state to replay against).
    pub steps: Vec<Step>,
    /// Server clock at the time the task was leased.
    #[serde(serialize_with = "ts::serialize")]
    pub server_time: DateTime<Utc>,
}

/// Response of `pollTasks`. Empty when the long-poll timed out.
#[derive(Debug, Serialize, ToSchema)]
pub struct PollResponse {
    pub tasks: Vec<Task>,
    /// Server memory reserved for `tasks` until the response is dropped
    /// (once serialized); not part of the wire format.
    #[serde(skip)]
    #[allow(dead_code)] // Held for its `Drop`.
    pub(crate) reservation: Option<crate::engine::Reservation>,
}

impl PollResponse {
    /// No tasks.
    pub(crate) fn empty() -> Self {
        PollResponse {
            tasks: Vec::new(),
            reservation: None,
        }
    }
}

/// Identifies a lease held by a worker.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LeaseRef {
    pub run_id: String,
    pub lease_id: String,
}

/// Request body of `heartbeat`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct HeartbeatRequest {
    #[schema(min_length = 1, max_length = 256)]
    pub worker_id: String,
    /// Leases to extend (at most 10000). May be empty (liveness only).
    #[serde(default)]
    #[schema(max_items = 10000)]
    pub leases: Vec<LeaseRef>,
}

/// Result of extending one lease.
#[derive(Debug, Serialize, ToSchema)]
pub struct LeaseStatus {
    pub run_id: String,
    /// `false` when the lease is no longer valid (run cancelled, timed out,
    /// re-leased after expiry, deleted, ...). The worker must stop executing it.
    pub ok: bool,
    /// New expiry when `ok`.
    #[serde(serialize_with = "ts::option::serialize")]
    #[schema(required = true)]
    pub lease_expires_at: Option<DateTime<Utc>>,
    /// Current run status, `null` if the run no longer exists.
    #[schema(required = true)]
    pub run_status: Option<RunStatus>,
}

/// Response of `heartbeat`.
#[derive(Debug, Serialize, ToSchema)]
pub struct HeartbeatResponse {
    pub leases: Vec<LeaseStatus>,
}

/// Request body of `deregisterWorker`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DeregisterWorkerRequest {
    /// The worker that is going away (as sent in its polls).
    #[schema(min_length = 1, max_length = 256)]
    pub worker_id: String,
}

/// Response of `deregisterWorker`.
#[derive(Debug, Serialize, ToSchema)]
pub struct DeregisterWorkerResponse {
    /// Ids of the runs that were still leased to the worker and are claimable
    /// again.
    pub released: Vec<String>,
}

/// Request body of `completeStep`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CompleteStepRequest {
    pub lease_id: String,
    /// Step key.
    #[schema(
        min_length = 1,
        max_length = 512,
        pattern = r"^[^\u0000-\u001F\u007F]+$"
    )]
    pub key: String,
    /// Step result (any JSON value).
    #[serde(default)]
    #[schema(value_type = Option<serde_json::Value>)]
    pub output: Option<JsonValue>,
}

/// Request body of `failStep`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FailStepRequest {
    pub lease_id: String,
    /// Step key.
    #[schema(
        min_length = 1,
        max_length = 512,
        pattern = r"^[^\u0000-\u001F\u007F]+$"
    )]
    pub key: String,
    /// 1-based attempt number being reported. Used to make the call idempotent:
    /// reports for an attempt that was already recorded are ignored.
    #[schema(minimum = 1)]
    pub attempt: u32,
    pub error: ErrorInfo,
    /// Retry after this many milliseconds. Omit / `null` to fail the step permanently.
    #[serde(default)]
    #[schema(minimum = 0)]
    pub retry_delay_ms: Option<u64>,
}

/// Request body of `sleepStep`. Exactly one of `duration_ms` / `until` is required.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SleepStepRequest {
    pub lease_id: String,
    /// Step key.
    #[schema(
        min_length = 1,
        max_length = 512,
        pattern = r"^[^\u0000-\u001F\u007F]+$"
    )]
    pub key: String,
    #[serde(default)]
    #[schema(minimum = 0)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub until: Option<DateTime<Utc>>,
}

/// Request body of `waitSignalStep`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitSignalStepRequest {
    pub lease_id: String,
    /// Step key.
    #[schema(
        min_length = 1,
        max_length = 512,
        pattern = r"^[^\u0000-\u001F\u007F]+$"
    )]
    pub key: String,
    /// Signal name to wait for.
    #[schema(
        min_length = 1,
        max_length = 256,
        pattern = r"^[^\u0000-\u001F\u007F]+$"
    )]
    pub signal: String,
    /// Give up after this many milliseconds (step becomes `timed_out`). Omit to wait forever.
    #[serde(default)]
    #[schema(minimum = 0)]
    pub timeout_ms: Option<u64>,
}

/// Request body of `invokeStep`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct InvokeStepRequest {
    pub lease_id: String,
    /// Step key.
    #[schema(
        min_length = 1,
        max_length = 512,
        pattern = r"^[^\u0000-\u001F\u007F]+$"
    )]
    pub key: String,
    /// Child workflow name.
    #[schema(
        min_length = 1,
        max_length = 256,
        pattern = r"^[^\u0000-\u001F\u007F]+$"
    )]
    pub workflow: String,
    /// Child queue. Defaults to `default`.
    #[serde(default)]
    #[schema(
        min_length = 1,
        max_length = 256,
        pattern = r"^[^\u0000-\u001F\u007F]+$"
    )]
    pub queue: Option<String>,
    /// Child input (any JSON value).
    #[serde(default)]
    #[schema(value_type = Option<serde_json::Value>)]
    pub input: Option<JsonValue>,
    #[serde(default)]
    #[schema(minimum = 1)]
    pub timeout_ms: Option<i64>,
    #[serde(default)]
    #[schema(value_type = Option<serde_json::Value>)]
    pub metadata: Option<JsonValue>,
}

/// Request body carrying only a lease (`suspendRun`).
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LeaseRequest {
    pub lease_id: String,
}

/// Request body of `completeRun`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CompleteRunRequest {
    pub lease_id: String,
    /// Workflow return value (any JSON value).
    #[serde(default)]
    #[schema(value_type = Option<serde_json::Value>)]
    pub output: Option<JsonValue>,
}

/// Request body of `failRun`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FailRunRequest {
    pub lease_id: String,
    pub error: ErrorInfo,
}

/// Request body of `releaseRun`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseRunRequest {
    pub lease_id: String,
    /// Make the run claimable again only after this delay (default 0).
    #[serde(default)]
    #[schema(minimum = 0)]
    pub delay_ms: Option<u64>,
}

// ---------------------------------------------------------------------------
// Schedules
// ---------------------------------------------------------------------------

/// What to do when a schedule fires while a run it started earlier (fired or
/// triggered by hand) has not finished yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OverlapPolicy {
    /// Skip this firing if any run of the schedule is still pending, running or
    /// suspended.
    #[default]
    Skip,
    /// Start another run anyway.
    Allow,
}

impl OverlapPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            OverlapPolicy::Skip => "skip",
            OverlapPolicy::Allow => "allow",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "skip" => OverlapPolicy::Skip,
            "allow" => OverlapPolicy::Allow,
            _ => return None,
        })
    }
}

/// Request body of `upsertSchedule`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpsertScheduleRequest {
    /// Cron expression: 5 fields (minute precision), 6 fields (leading seconds),
    /// or a macro such as `@hourly`, `@daily`, `@weekly`, `@monthly`, `@yearly`.
    #[schema(example = "0 3 * * *")]
    pub cron: String,
    /// IANA time zone the cron expression is evaluated in. Defaults to `UTC`.
    #[serde(default)]
    #[schema(example = "Asia/Tokyo")]
    pub timezone: Option<String>,
    /// Workflow to start.
    #[schema(
        min_length = 1,
        max_length = 256,
        pattern = r"^[^\u0000-\u001F\u007F]+$"
    )]
    pub workflow: String,
    /// Queue of started runs. Defaults to `default`.
    #[serde(default)]
    #[schema(
        min_length = 1,
        max_length = 256,
        pattern = r"^[^\u0000-\u001F\u007F]+$"
    )]
    pub queue: Option<String>,
    /// Input of started runs (any JSON value).
    #[serde(default)]
    #[schema(value_type = Option<serde_json::Value>)]
    pub input: Option<JsonValue>,
    /// `timeout_ms` of started runs.
    #[serde(default)]
    #[schema(minimum = 1)]
    pub timeout_ms: Option<i64>,
    /// `metadata` of started runs (any JSON value).
    #[serde(default)]
    #[schema(value_type = Option<serde_json::Value>)]
    pub metadata: Option<JsonValue>,
    /// Defaults to `skip`.
    #[serde(default)]
    pub overlap_policy: Option<OverlapPolicy>,
    /// If the server was down when the schedule was due, still fire once on startup
    /// provided the missed time is at most this old. Defaults to 86400000 (24h).
    /// Values below 60000 behave like 60000: an occurrence is never skipped just
    /// because the server noticed it a few moments late, so `0` means "do not
    /// catch up after downtime".
    #[serde(default)]
    #[schema(minimum = 0)]
    pub catchup_window_ms: Option<i64>,
    /// Create / keep the schedule paused. Omit to keep the current state of an
    /// existing schedule (new schedules default to active). `false` also
    /// clears `paused_reason`.
    #[serde(default)]
    pub paused: Option<bool>,
}

/// Request body of `pauseSchedule`.
#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PauseScheduleRequest {
    /// Why the schedule is paused, stored in its `paused_reason` until it is
    /// resumed. Without one, pausing an already paused schedule keeps its
    /// reason.
    #[serde(default)]
    #[schema(
        min_length = 1,
        max_length = 1024,
        pattern = r"^[^\u0000-\u001F\u007F]+$",
        example = "disk migration"
    )]
    pub reason: Option<String>,
}

/// A cron schedule that starts runs.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Schedule {
    #[schema(example = "nightly-backup")]
    pub id: String,
    pub cron: String,
    pub timezone: String,
    pub workflow: String,
    pub queue: String,
    #[schema(value_type = Option<serde_json::Value>, required = true)]
    pub input: Option<JsonValue>,
    #[schema(required = true)]
    pub timeout_ms: Option<i64>,
    #[schema(value_type = Option<serde_json::Value>, required = true)]
    pub metadata: Option<JsonValue>,
    pub overlap_policy: OverlapPolicy,
    pub catchup_window_ms: i64,
    pub paused: bool,
    /// The `reason` given when the schedule was paused; `null` while it is
    /// active or when no reason was given.
    #[schema(required = true)]
    pub paused_reason: Option<String>,
    /// Next time the schedule fires; `null` while paused.
    #[serde(serialize_with = "ts::option::serialize")]
    #[schema(required = true)]
    pub next_fire_at: Option<DateTime<Utc>>,
    /// Scheduled time of the most recent firing.
    #[serde(serialize_with = "ts::option::serialize")]
    #[schema(required = true)]
    pub last_fire_at: Option<DateTime<Utc>>,
    /// Run started by the most recent firing / manual trigger.
    #[schema(required = true)]
    pub last_run_id: Option<String>,
    #[serde(serialize_with = "ts::serialize")]
    pub created_at: DateTime<Utc>,
    #[serde(serialize_with = "ts::serialize")]
    pub updated_at: DateTime<Utc>,
}

/// All schedules ordered by id.
#[derive(Debug, Serialize, ToSchema)]
pub struct ScheduleList {
    pub items: Vec<Schedule>,
}

// ---------------------------------------------------------------------------
// System
// ---------------------------------------------------------------------------

/// A worker that polled or heartbeated recently (kept in memory only).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct WorkerInfo {
    pub worker_id: String,
    pub queue: String,
    pub workflows: Vec<String>,
    /// Number of leases in the worker's most recent heartbeat.
    pub active_leases: u32,
    #[serde(serialize_with = "ts::serialize")]
    pub first_seen_at: DateTime<Utc>,
    #[serde(serialize_with = "ts::serialize")]
    pub last_seen_at: DateTime<Utc>,
}

/// Workers seen within the last few minutes.
#[derive(Debug, Serialize, ToSchema)]
pub struct WorkerList {
    pub items: Vec<WorkerInfo>,
}

/// Number of runs per status.
#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct RunCounts {
    pub pending: i64,
    pub running: i64,
    pub suspended: i64,
    pub completed: i64,
    pub failed: i64,
    pub cancelled: i64,
}

/// Run counts of one workflow.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct WorkflowStats {
    pub workflow: String,
    pub counts: RunCounts,
}

/// Server overview.
#[derive(Debug, Serialize, ToSchema)]
pub struct Stats {
    pub version: String,
    #[serde(serialize_with = "ts::serialize")]
    pub server_time: DateTime<Utc>,
    pub uptime_ms: i64,
    pub runs: RunCounts,
    pub workflows: Vec<WorkflowStats>,
    pub schedules: i64,
    pub workers: i64,
}

/// Machine readable error code of a [`Problem`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Malformed JSON, unknown fields or invalid values (400).
    InvalidRequest,
    /// Missing or wrong bearer token (401).
    Unauthorized,
    /// Request refused before authentication: a cross-site browser request or
    /// an unexpected `Host` on a server without an auth token (403).
    Forbidden,
    /// Resource does not exist (404).
    NotFound,
    /// The endpoint exists but not with this HTTP method; see the `Allow`
    /// header (405).
    MethodNotAllowed,
    /// The caller's lease is no longer valid; stop executing the run (409).
    LeaseLost,
    /// Operation not allowed in the resource's current state (409).
    InvalidState,
    /// A step key was reused with a different kind — workflow code is not
    /// deterministic (409).
    StepConflict,
    /// The `idempotency_key` of `startRun` already belongs to a run of another
    /// workflow; `run_id` names that run (409).
    IdempotencyConflict,
    /// Request body too large (413).
    PayloadTooLarge,
    /// The request body stopped arriving before it was complete; the request
    /// was not processed and can be retried (408, connection closed).
    RequestTimeout,
    /// Unexpected server error (500).
    Internal,
    /// Server is shutting down, or too busy receiving other large request
    /// bodies to take this one now; retry later, after `Retry-After` when
    /// given (503).
    Unavailable,
    /// The free space of the server's disk is below its `--min-free-disk`
    /// watermark: starting runs, sending signals and triggering schedules is
    /// refused until space is freed (and schedules do not fire); everything
    /// that finishes or removes work still works. Retry later, after
    /// `Retry-After` (507).
    InsufficientStorage,
}

/// RFC 9457 problem details (`application/problem+json`).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Problem {
    /// URI reference identifying the problem type.
    #[serde(rename = "type")]
    #[schema(example = "https://chibitempo.dev/problems/not_found")]
    pub problem_type: String,
    /// Short summary of the problem type.
    #[schema(example = "Not Found")]
    pub title: String,
    /// HTTP status code.
    #[schema(example = 404)]
    pub status: u16,
    /// Explanation specific to this occurrence.
    #[schema(example = "run 0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b not found")]
    pub detail: String,
    pub code: ErrorCode,
    /// Run the problem refers to, when there is one (for `idempotency_conflict`:
    /// the existing run that owns the key).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub run_id: Option<String>,
}
