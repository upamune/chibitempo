//! `chibitempo mcp`: a Model Context Protocol server over stdio, so that AI
//! agents can operate a chibitempo server through tools.
//!
//! * Transport: newline-delimited JSON-RPC 2.0 on stdin / stdout (one
//!   message per line); diagnostics go to stderr (write errors ignored, so a
//!   host that closes stderr does not stop the server).
//! * Messages are checked as JSON-RPC 2.0 and MCP require: a line that is not
//!   UTF-8 JSON gets -32700; an invalid request (`jsonrpc` not `"2.0"`, a
//!   method that is not a string, an id that is not a string or an integer)
//!   gets -32600, with id null when the id itself is unusable. Ids are echoed
//!   exactly as sent (also integers beyond 64 bits). A request reusing the
//!   id of a call in progress is refused with id null (an answer with that
//!   id could not be told apart from the call's). Responses sent to the
//!   server are never answered: it sends no requests.
//! * Methods: `initialize`, `ping`, `tools/list`, `tools/call`; the
//!   notifications `notifications/initialized` and `notifications/cancelled`.
//! * `tools/call` runs on its own thread, so a long wait does not block
//!   `ping` or other calls: at most 16 at once, further calls wait in a queue
//!   (up to 256; beyond, a retryable `busy` tool error), in order. The
//!   reader never blocks on them. Each call has its own client: a fresh
//!   `--command-timeout` deadline and a cancel flag, which
//!   `notifications/cancelled` sets. A cancelled call's response is not
//!   sent; a queued one never runs; a running one gives its slot back at
//!   once while its thread ends in the background (at most 64 such threads):
//!   the flag is checked before each request, between retries and between
//!   the 1 s slices of a wait, but a request already sent runs to its end or
//!   timeout (30 s; a long-poll slice plus 5 s). Waits long-poll in slices of
//!   1 s, so cancellation, stdin closing and progress notifications
//!   (`_meta.progressToken`) take effect between them.
//! * Batches (JSON arrays) belong to protocol 2025-03-26 and older: then
//!   their items are handled like single messages and answered with one
//!   array once all are done; with 2025-06-18 or later (which removed them) a
//!   batch gets a single -32600 error.
//! * When stdin closes, waits end early and the calls in progress get up to
//!   2 s to write their responses; then the server exits.
//! * Tools reuse the CLI's operations ([`crate::cli::ops`]) and return the
//!   API's JSON as `structuredContent` (plus the same JSON as text); lists
//!   and summaries leave out run inputs and error stack traces. Failures are
//!   tool results with `isError: true` and `{"error": {...}}` as in the CLI;
//!   an unknown tool or a malformed `tools/call` is a JSON-RPC error
//!   (-32602).

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead as _, Write};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use serde::de::IgnoredAny;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

use crate::cli::client::Client;
use crate::cli::error::{CliError, CliResult, Exit};
use crate::cli::input::{self, RawJson};
use crate::cli::ops::{self, RunFilter, ScheduleSpec, StartRun, WaitOutcome};

/// Protocol revisions this server speaks, newest first.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// The first revision without JSON-RPC batches.
const NO_BATCHES_SINCE: &str = "2025-06-18";

/// Default and largest waits of `start_run` / `wait_runs`.
const DEFAULT_WAIT: Duration = Duration::from_secs(30);
const MAX_WAIT: Duration = Duration::from_secs(3600);

/// Most `tools/call` requests running at once.
const MAX_CALLS: usize = 16;

/// Most `tools/call` requests waiting for a slot; a call beyond them is
/// answered `busy`.
const MAX_QUEUED: usize = 256;

/// Most threads of cancelled calls that gave their slot back and are still
/// finishing an HTTP request; beyond them, a cancelled call keeps its slot
/// until its thread ends, so threads stay bounded.
const MAX_DETACHED: usize = 64;

/// Longest long-poll of a wait: cancellation and stdin closing are noticed
/// between two.
const WAIT_SLICE: Duration = Duration::from_secs(1);

/// The pause after a long-poll the server answered at once with nothing.
const IDLE_PAUSE: Duration = Duration::from_millis(200);

/// A wait stops this long before the call's `--command-timeout` deadline, so
/// that its last long-poll is answered instead of cut off (a quarter of a
/// shorter `--command-timeout`, see [`deadline_margin`]).
const DEADLINE_MARGIN: Duration = Duration::from_millis(500);

/// Progress notifications of a wait come at least this far apart, unless a
/// run has finished since the last one.
const PROGRESS_EVERY: Duration = Duration::from_secs(5);

/// How long the calls in progress may still take once stdin has closed.
const EOF_GRACE: Duration = Duration::from_secs(2);

/// Most unfinished runs a wait looks up for a no-worker hint.
const HINT_LOOKUPS: usize = 10;

// JSON-RPC error codes.
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// The `instructions` of `initialize`: the concepts in one paragraph,
/// mentioning only the tools this server offers.
fn instructions(read_only: bool) -> String {
    let mut s = String::from(
        "chibitempo is a durable execution engine: a run is one execution of a named workflow \
         (job type) that workers execute step by step, resuming from the last completed step \
         after crashes. Run statuses: pending, running, suspended (sleeping / waiting for a \
         signal or child run) are unfinished; completed, failed, cancelled are final",
    );
    if read_only {
        s.push_str(
            ". This server is read-only: its tools list and inspect runs, schedules and workers \
             and wait for runs, but cannot start or change anything. Use wait_runs instead of \
             polling get_run.",
        );
    } else {
        s.push_str(
            " (failed and cancelled runs can be resumed with retry_run). Start runs with an \
             idempotency_key whenever a retry must not start a second run. To learn the input \
             a workflow expects, look at the input of a recent run of it (list_runs with \
             workflow, then get_run). Use wait_runs (or start_run with wait=true) instead of \
             polling get_run.",
        );
    }
    s.push_str(
        " A run stays pending until a worker serving its workflow polls its queue (see \
         list_workers); results for pending runs carry a hint when there is none. list_runs \
         takes several statuses (status [\"pending\", \"running\", \"suspended\"]: everything \
         in flight). Durations are strings with the units ms, s, m, h, d, like \"30s\", \"5m\", \
         \"1h30m\" (not bare numbers); timestamps are RFC 3339. Results are the \
         chibitempo HTTP API's JSON; lists and summaries leave out run inputs and the stack \
         traces in errors (get_run has them).",
    );
    s
}

type Handler = fn(&Ctx<'_>, &ToolArgs<'_>) -> CliResult<Value>;

/// A tool: its description, input schema, hints and handler.
struct Tool {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    properties: Value,
    required: &'static [&'static str],
    read_only: bool,
    destructive: bool,
    idempotent: bool,
    handler: Handler,
}

impl Tool {
    fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "title": self.title,
            "description": self.description,
            "inputSchema": {
                "type": "object",
                "properties": self.properties,
                "required": self.required,
                "additionalProperties": false,
            },
            "annotations": {
                "title": self.title,
                "readOnlyHint": self.read_only,
                "destructiveHint": self.destructive,
                "idempotentHint": self.idempotent,
                "openWorldHint": false,
            },
        })
    }
}

// ----- schema snippets -------------------------------------------------------

fn run_id() -> Value {
    json!({ "type": "string", "minLength": 1, "maxLength": 128, "description": "Run id (a UUID)." })
}

fn schedule_id() -> Value {
    json!({
        "type": "string", "pattern": "^[A-Za-z0-9._:-]{1,128}$",
        "description": "Schedule id (1-128 characters of A-Z a-z 0-9 . _ : -)."
    })
}

fn name(what: &str) -> Value {
    json!({ "type": "string", "minLength": 1, "maxLength": 256, "description": what })
}

/// A duration: a string. A number is refused like a string without a unit
/// (its unit would be a guess), except `0`.
fn duration(what: &str) -> Value {
    json!({
        "type": "string",
        "examples": ["30s", "5m"],
        "description": format!(
            "{what} A duration such as \"30s\", \"5m\" or \"1h30m\" (units ms, s, m, h, d)."
        ),
    })
}

fn any_json(what: &str) -> Value {
    json!({
        "description": format!(
            "{what} Any JSON value (usually an object); do not JSON-encode it into a string."
        ),
    })
}

/// Run statuses: an array for the schema (a single string, also
/// comma-separated, is accepted too, but not advertised: a union type trips
/// some clients).
fn statuses() -> Value {
    json!({
        "type": "array",
        "items": {
            "type": "string",
            "enum": ["pending", "running", "suspended", "completed", "failed", "cancelled"],
        },
        "minItems": 1,
        "examples": [["failed"], ["pending", "running", "suspended"]],
        "description": "Only runs in one of these statuses, e.g. [\"failed\"], or \
            [\"pending\", \"running\", \"suspended\"] for all unfinished runs. A single status \
            string such as \"failed\" is accepted too.",
    })
}

// ----- tools -------------------------------------------------------------------

fn tools() -> Vec<Tool> {
    vec![
        Tool {
            name: "list_runs",
            title: "List runs",
            description: "List runs, newest first, optionally filtered (filters combine with AND; \
                status takes several statuses, e.g. [\"pending\", \"running\", \"suspended\"] for \
                everything still in flight). Returns {items, next_cursor}: items are run \
                summaries (without input, output and the stack traces in error; get_run has \
                them); pass next_cursor as cursor to get the next page (null when there are no \
                more).",
            properties: json!({
                "status": statuses(),
                "workflow": name("Only runs of this workflow."),
                "queue": name("Only runs on this queue."),
                "schedule_id": { "type": "string", "description": "Only runs started by this schedule." },
                "parent_run_id": { "type": "string", "description": "Only child runs of this run." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 50, "description": "Page size." },
                "cursor": { "type": "string", "description": "next_cursor of the previous page." },
            }),
            required: &[],
            read_only: true,
            destructive: false,
            idempotent: true,
            handler: |x, a| {
                let filter = RunFilter {
                    statuses: a.statuses("status")?,
                    workflow: a.string("workflow")?,
                    queue: a.string("queue")?,
                    schedule_id: a.string("schedule_id")?,
                    parent_run_id: a.string("parent_run_id")?,
                };
                let limit = a.integer("limit")?.unwrap_or(50);
                if !(1..=500).contains(&limit) {
                    return Err(CliError::usage("limit: must be between 1 and 500"));
                }
                let mut page = ops::list_runs(
                    &x.c,
                    &filter,
                    limit as usize,
                    a.string("cursor")?.as_deref(),
                )?;
                if let Some(items) = page.get_mut("items").and_then(Value::as_array_mut) {
                    items.iter_mut().for_each(strip_run);
                }
                Ok(page)
            },
        },
        Tool {
            name: "get_run",
            title: "Get a run",
            description: "Get one run: status, attempt, timestamps, error (with stack traces), \
                input and output. With summary=true, input, output and the stack traces are left \
                out (use it for large payloads). A pending run carries a hint when no worker \
                serves its workflow on its queue.",
            properties: json!({
                "run_id": run_id(),
                "summary": { "type": "boolean", "default": false, "description": "Leave out input, output and the stack traces in error." },
            }),
            required: &["run_id"],
            read_only: true,
            destructive: false,
            idempotent: true,
            handler: |x, a| {
                let id = a.required("run_id")?;
                let mut run = if a.boolean("summary")?.unwrap_or(false) {
                    let mut run = ops::get_run_summary(&x.c, &id)?;
                    strip_run(&mut run);
                    run
                } else {
                    ops::get_run(&x.c, &id)?
                };
                if let Some(hint) = run_hint(x, &run) {
                    run["hint"] = Value::from(hint);
                }
                Ok(run)
            },
        },
        Tool {
            name: "start_run",
            title: "Start a run",
            description: "Start a run of a workflow. Returns {run, created, dashboard_url}; run \
                leaves out the input. With idempotency_key, starting again with the same key \
                returns the existing run (created=false) instead of a second one, so retrying is \
                safe; always pass one when a duplicate would do harm. With wait=true, waits up \
                to wait_timeout (default 30s) and returns the run in its final state with its \
                output or error (check run.status: completed, failed or cancelled); if it is \
                still pending, running or suspended, the wait ended first, the run keeps going \
                and a note says so. If waiting fails, the result still has run.id and created, \
                plus wait_error: the run exists, so do not start it again (use wait_runs or \
                get_run). A pending run comes with a hint when no worker serves its workflow on \
                its queue. To learn the input a workflow expects, look at the input of a recent \
                run of it (list_runs with workflow and limit 1, then get_run).",
            properties: json!({
                "workflow": name("Workflow (job type) to run."),
                "input": any_json("Input of the run, as the workflow expects it."),
                "queue": name("Queue to dispatch the run on (default: default)."),
                "idempotency_key": { "type": "string", "minLength": 1, "maxLength": 512, "description": "De-duplication key, unique across all runs." },
                "delay": duration("Do not start before this delay has passed."),
                "start_at": { "type": "string", "format": "date-time", "description": "Do not start before this time (RFC 3339). Not together with delay." },
                "timeout": duration("Fail the run (RunTimedOut) unless it finishes within this long of its start."),
                "metadata": any_json("Metadata stored with the run."),
                "wait": { "type": "boolean", "default": false, "description": "Wait for the run to finish." },
                "wait_timeout": duration("With wait: how long to wait at most (default 30s, 0s to 1h)."),
            }),
            required: &["workflow"],
            read_only: false,
            destructive: false,
            idempotent: false,
            handler: |x, a| {
                let start_at = match a.string("start_at")? {
                    Some(s) => Some(input::format_timestamp(
                        input::parse_timestamp(&s)
                            .map_err(|e| CliError::usage(format!("start_at: {e}")))?,
                    )),
                    None => None,
                };
                let req = StartRun {
                    workflow: a.required("workflow")?,
                    queue: a.string("queue")?,
                    input: a.raw("input")?,
                    idempotency_key: a.string("idempotency_key")?,
                    start_at,
                    delay_ms: a.millis("delay")?,
                    timeout_ms: a.millis("timeout")?.filter(|ms| *ms > 0),
                    metadata: a.raw("metadata")?,
                };
                // Checked before the run is started: an invalid argument must
                // not leave a run behind.
                let wait = a.boolean("wait")?.unwrap_or(false);
                let wait_timeout = a.wait_timeout("wait_timeout")?;
                let mut v = ops::start_run(&x.c, &req)?;
                if let Some(run) = v.get_mut("run") {
                    strip_run(run);
                }
                if wait {
                    wait_for_started(x, &mut v, wait_timeout);
                }
                if v.get("wait_error").is_none()
                    && let Some(hint) = run_hint(x, &v["run"])
                {
                    v["hint"] = Value::from(hint);
                }
                Ok(v)
            },
        },
        Tool {
            name: "wait_runs",
            title: "Wait for runs",
            description: "Wait until the given runs finish (completed, failed or cancelled), at \
                most timeout (default 30s, 0s to 1h). Returns {runs, missing, pending}: finished \
                runs with their output or error (without input and stack traces; get_run has \
                them), ids that do not exist, and ids still unfinished when the wait ended (call \
                again to keep waiting); a note says when the wait was cut short before its \
                timeout (the server's per-call time limit, or the client closing stdin), and a \
                hint is added when unfinished runs are pending with no worker to execute them. \
                Prefer this to polling get_run.",
            properties: json!({
                "run_ids": {
                    "type": "array", "items": { "type": "string", "minLength": 1, "maxLength": 128 },
                    "minItems": 1, "maxItems": 1000, "description": "Runs to wait for.",
                },
                "timeout": duration("How long to wait at most (default 30s, 0s to 1h)."),
            }),
            required: &["run_ids"],
            read_only: true,
            destructive: false,
            idempotent: true,
            handler: |x, a| {
                let ids = a.strings("run_ids")?;
                let timeout = a.wait_timeout("timeout")?;
                let (w, end) = wait(x, &ids, timeout)?;
                let hint = pending_hint(x, &w.pending);
                let note = cut_short(end).filter(|_| !w.pending.is_empty()).map(|why| {
                    format!(
                        "{why}: {} run(s) had not finished (they keep going; call wait_runs \
                         again with their ids to wait longer)",
                        w.pending.len()
                    )
                });
                let mut runs = w.runs;
                runs.iter_mut().for_each(strip_run);
                let mut v = json!({ "runs": runs, "missing": w.missing, "pending": w.pending });
                if let Some(note) = note {
                    v["note"] = Value::from(note);
                }
                if let Some(hint) = hint {
                    v["hint"] = Value::from(hint);
                }
                Ok(v)
            },
        },
        Tool {
            name: "cancel_run",
            title: "Cancel a run",
            description: "DESTRUCTIVE: cancel a run immediately, together with its unfinished child \
                runs. The worker executing it is told to stop; work in progress is abandoned. \
                Cancelling an already cancelled run changes nothing; a completed or failed run \
                cannot be cancelled (error invalid_state). A cancelled run can be resumed with \
                retry_run. Returns the run.",
            properties: json!({
                "run_id": run_id(),
                "reason": { "type": "string", "description": "Why; stored in the run's error message." },
            }),
            required: &["run_id"],
            read_only: false,
            destructive: true,
            idempotent: true,
            handler: |x, a| {
                ops::cancel_run(&x.c, &a.required("run_id")?, a.string("reason")?.as_deref())
            },
        },
        Tool {
            name: "retry_run",
            title: "Retry a run",
            description: "Resume a failed or cancelled run from its last completed step: steps \
                that failed run again, completed steps are kept (not re-executed). Only failed or \
                cancelled runs (error invalid_state otherwise); child runs are retried through \
                their parent. Returns the re-queued run, with a hint when no worker serves its \
                workflow on its queue.",
            properties: json!({ "run_id": run_id() }),
            required: &["run_id"],
            read_only: false,
            destructive: false,
            idempotent: false,
            handler: |x, a| {
                let mut run = ops::retry_run(&x.c, &a.required("run_id")?)?;
                if let Some(hint) = run_hint(x, &run) {
                    run["hint"] = Value::from(hint);
                }
                Ok(run)
            },
        },
        Tool {
            name: "delete_run",
            title: "Delete a run",
            description: "DESTRUCTIVE, cannot be undone: permanently delete a finished run with \
                its steps, signals and history. Unfinished runs must be cancelled first (error \
                invalid_state). Returns {deleted: true, run_id}.",
            properties: json!({ "run_id": run_id() }),
            required: &["run_id"],
            read_only: false,
            destructive: true,
            idempotent: true,
            handler: |x, a| ops::delete_run(&x.c, &a.required("run_id")?),
        },
        Tool {
            name: "send_signal",
            title: "Send a signal",
            description: "Send a signal (a named event with an optional JSON payload) to an \
                unfinished run. It is delivered at once if the run waits for this signal name, \
                otherwise buffered until it does. With idempotency_key, sending again is ignored \
                (duplicate=true; the first payload wins); the key names that one signal, so using \
                it for a signal of another name is error idempotency_conflict. Returns \
                {signal_id, delivered_to_step, duplicate}.",
            properties: json!({
                "run_id": run_id(),
                "name": name("Signal name the workflow waits for."),
                "payload": any_json("Payload of the signal."),
                "idempotency_key": { "type": "string", "minLength": 1, "maxLength": 512, "description": "De-duplication key, unique per run." },
            }),
            required: &["run_id", "name"],
            read_only: false,
            destructive: false,
            idempotent: false,
            handler: |x, a| {
                ops::send_signal(
                    &x.c,
                    &a.required("run_id")?,
                    &a.required("name")?,
                    a.raw("payload")?,
                    a.string("idempotency_key")?,
                )
            },
        },
        Tool {
            name: "list_steps",
            title: "List the steps of a run",
            description: "List a run's steps (durable checkpoints): key, kind (run, sleep, signal, \
                invoke), status (completed, failed, retrying, waiting, timed_out), attempts, \
                output, error. All steps in creation order, or with after_seq only those resolved \
                later, in resolution order; with status only those in the statuses given \
                ([\"waiting\", \"retrying\"]: the open steps, what a suspended run waits for, \
                without the outputs of the others). Returns {items}.",
            properties: json!({
                "run_id": run_id(),
                "after_seq": { "type": "integer", "minimum": 0, "description": "Only steps with a greater seq (resolved later; open steps have none)." },
                "status": {
                    "type": "array",
                    "items": { "type": "string", "enum": ops::STEP_STATUSES },
                    "minItems": 1,
                    "examples": [["waiting", "retrying"]],
                    "description": "Only steps in one of these statuses, e.g. [\"waiting\", \"retrying\"] for the open ones. A single status string is accepted too.",
                },
            }),
            required: &["run_id"],
            read_only: true,
            destructive: false,
            idempotent: true,
            handler: |x, a| {
                let statuses = a.one_of("status", &ops::STEP_STATUSES, "step statuses")?;
                let statuses: Vec<&str> = statuses.iter().map(String::as_str).collect();
                ops::list_steps(
                    &x.c,
                    &a.required("run_id")?,
                    a.integer("after_seq")?,
                    &statuses,
                )
            },
        },
        Tool {
            name: "list_events",
            title: "List the history of a run",
            description: "List a run's history events, oldest first (run.created, run.started, \
                step.completed, step.retry_scheduled, signal.received, run.failed, ...). Returns \
                {items, next_after}; pass next_after as after to continue.",
            properties: json!({
                "run_id": run_id(),
                "after": { "type": "integer", "minimum": 0, "description": "Only events with a greater id." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 100, "description": "Page size." },
            }),
            required: &["run_id"],
            read_only: true,
            destructive: false,
            idempotent: true,
            handler: |x, a| {
                let limit = a.integer("limit")?;
                if limit.is_some_and(|l| !(1..=1000).contains(&l)) {
                    return Err(CliError::usage("limit: must be between 1 and 1000"));
                }
                ops::list_events(
                    &x.c,
                    &a.required("run_id")?,
                    a.integer("after")?,
                    limit.map(|l| l as usize),
                )
            },
        },
        Tool {
            name: "list_schedules",
            title: "List schedules",
            description: "List all cron schedules, ordered by id. Returns {items}.",
            properties: json!({}),
            required: &[],
            read_only: true,
            destructive: false,
            idempotent: true,
            handler: |x, _| ops::list_schedules(&x.c),
        },
        Tool {
            name: "get_schedule",
            title: "Get a schedule",
            description: "Get one cron schedule with its next and last fire times.",
            properties: json!({ "schedule_id": schedule_id() }),
            required: &["schedule_id"],
            read_only: true,
            destructive: false,
            idempotent: true,
            handler: |x, a| ops::get_schedule(&x.c, &a.required("schedule_id")?),
        },
        Tool {
            name: "upsert_schedule",
            title: "Create or replace a schedule",
            description: "Create a cron schedule that starts runs of a workflow, or REPLACE the \
                definition of the existing schedule with this id (settings not given fall back to \
                their defaults; paused, when omitted, keeps the current state). Returns {schedule, \
                created}.",
            properties: json!({
                "schedule_id": schedule_id(),
                "cron": { "type": "string", "description": "Cron expression: 5 fields (minute hour day month weekday), 6 with leading seconds, or @hourly, @daily, @weekly, @monthly, @yearly." },
                "workflow": name("Workflow to start."),
                "timezone": { "type": "string", "description": "IANA time zone of the cron expression, e.g. Asia/Tokyo (default UTC)." },
                "queue": name("Queue of started runs (default: default)."),
                "input": any_json("Input of started runs."),
                "timeout": duration("Timeout of started runs."),
                "metadata": any_json("Metadata of started runs."),
                "overlap_policy": { "type": "string", "enum": ["skip", "allow"], "default": "skip", "description": "When the schedule fires while an earlier run of it is unfinished: skip that occurrence, or start another run anyway." },
                "catchup_window": duration("After downtime, still fire a missed occurrence at most this old (default 1 day)."),
                "paused": { "type": "boolean", "description": "true: create or keep the schedule paused (keeping its paused_reason); false: active (clears paused_reason)." },
            }),
            required: &["schedule_id", "cron", "workflow"],
            read_only: false,
            destructive: true,
            idempotent: true,
            handler: |x, a| {
                let spec = ScheduleSpec {
                    cron: a.required("cron")?,
                    timezone: a.string("timezone")?,
                    workflow: a.required("workflow")?,
                    queue: a.string("queue")?,
                    input: a.raw("input")?,
                    timeout_ms: a.millis("timeout")?.filter(|ms| *ms > 0),
                    metadata: a.raw("metadata")?,
                    overlap_policy: a.string("overlap_policy")?,
                    catchup_window_ms: a.millis("catchup_window")?,
                    paused: a.boolean("paused")?,
                };
                let (schedule, created) =
                    ops::upsert_schedule(&x.c, &a.required("schedule_id")?, &spec)?;
                Ok(json!({ "schedule": schedule, "created": created }))
            },
        },
        Tool {
            name: "pause_schedule",
            title: "Pause a schedule",
            description: "Pause a schedule: it stops firing until resumed. The reason, if given, \
                is stored as the schedule's paused_reason (shown by get_schedule, list_schedules \
                and the dashboard) until it is resumed; pausing again without one keeps it. \
                Returns the schedule.",
            properties: json!({
                "schedule_id": schedule_id(),
                "reason": {
                    "type": "string", "minLength": 1, "maxLength": 1024,
                    "description": "Why it is paused (no control characters), e.g. \"disk migration\".",
                },
            }),
            required: &["schedule_id"],
            read_only: false,
            destructive: false,
            idempotent: true,
            handler: |x, a| {
                ops::pause_schedule(
                    &x.c,
                    &a.required("schedule_id")?,
                    a.string("reason")?.as_deref(),
                )
            },
        },
        Tool {
            name: "resume_schedule",
            title: "Resume a schedule",
            description: "Resume a paused schedule and clear its paused_reason. Occurrences missed \
                while paused are not caught up. Returns the schedule.",
            properties: json!({ "schedule_id": schedule_id() }),
            required: &["schedule_id"],
            read_only: false,
            destructive: false,
            idempotent: true,
            handler: |x, a| ops::resume_schedule(&x.c, &a.required("schedule_id")?),
        },
        Tool {
            name: "trigger_schedule",
            title: "Trigger a schedule now",
            description: "Start a run from a schedule's definition right now, whatever its cron \
                expression, paused state or overlap policy. Returns {run, created, \
                dashboard_url}; run leaves out the input. A pending run comes with a hint when no \
                worker serves its workflow on its queue.",
            properties: json!({ "schedule_id": schedule_id() }),
            required: &["schedule_id"],
            read_only: false,
            destructive: false,
            idempotent: false,
            handler: |x, a| {
                let mut v = ops::trigger_schedule(&x.c, &a.required("schedule_id")?)?;
                if let Some(run) = v.get_mut("run") {
                    strip_run(run);
                }
                if let Some(hint) = run_hint(x, &v["run"]) {
                    v["hint"] = Value::from(hint);
                }
                Ok(v)
            },
        },
        Tool {
            name: "delete_schedule",
            title: "Delete a schedule",
            description: "DESTRUCTIVE: delete a schedule so it never fires again (runs it already \
                started are kept). Returns {deleted: true, schedule_id}.",
            properties: json!({ "schedule_id": schedule_id() }),
            required: &["schedule_id"],
            read_only: false,
            destructive: true,
            idempotent: true,
            handler: |x, a| ops::delete_schedule(&x.c, &a.required("schedule_id")?),
        },
        Tool {
            name: "list_workers",
            title: "List workers",
            description: "List the workers seen in the last few minutes: id, queue, workflows they \
                execute (names only; to learn the input a workflow expects, get_run a recent run \
                of it), active leases. No worker for a workflow on a queue means its runs there \
                stay pending. Returns {items}.",
            properties: json!({}),
            required: &[],
            read_only: true,
            destructive: false,
            idempotent: true,
            handler: |x, _| ops::list_workers(&x.c),
        },
        Tool {
            name: "get_stats",
            title: "Server statistics",
            description: "Server version, uptime, run counts per status overall and per workflow, \
                and the numbers of schedules and workers.",
            properties: json!({}),
            required: &[],
            read_only: true,
            destructive: false,
            idempotent: true,
            handler: |x, _| ops::get_stats(&x.c),
        },
    ]
}

// ----- results -----------------------------------------------------------------

/// A run as lists and summaries show it: without its input (the caller sent
/// it, or get_run shows it) and without the stack traces in its error
/// (`error.stack`, and those of wrapped errors such as the SDK's
/// `error.data.error.stack`). Keeps the key order.
fn strip_run(run: &mut Value) {
    fn strip_stacks(v: &mut Value) {
        match v {
            Value::Object(map) => {
                if map.get("stack").is_some_and(Value::is_string) {
                    map.shift_remove("stack");
                }
                map.values_mut().for_each(strip_stacks);
            }
            Value::Array(items) => items.iter_mut().for_each(strip_stacks),
            _ => {}
        }
    }
    if let Value::Object(map) = run {
        map.shift_remove("input");
        if let Some(error) = map.get_mut("error") {
            strip_stacks(error);
        }
    }
}

/// The no-worker hint for a run that is pending, if any (an advisory lookup:
/// at most 1.5 s, within the call's deadline, skipped when it fails).
fn run_hint(x: &Ctx<'_>, run: &Value) -> Option<String> {
    let field = |key: &str| run.get(key).and_then(Value::as_str);
    if field("status") != Some("pending") || x.server.closing() {
        return None;
    }
    ops::no_worker_hint(&x.c, field("workflow")?, field("queue")?)
}

/// The no-worker hints for unfinished runs that are pending (looking at the
/// first [`HINT_LOOKUPS`] of them), joined. The lookups are advisory: at
/// most 1.5 s in all, within the call's deadline, skipped when they fail.
fn pending_hint(x: &Ctx<'_>, ids: &[String]) -> Option<String> {
    if x.server.closing() || ids.is_empty() {
        return None;
    }
    let advisory = ops::advisory(&x.c, None)?;
    let hints: Vec<String> = ops::idle_hints(&advisory, ids, HINT_LOOKUPS)
        .into_iter()
        .map(|(_, hint)| hint)
        .collect();
    (!hints.is_empty()).then(|| hints.join(" "))
}

/// Why a wait that ended this way was cut short, if it was.
fn cut_short(end: WaitEnd) -> Option<&'static str> {
    match end {
        WaitEnd::Closing => Some("the wait was cut short because the client closed stdin"),
        WaitEnd::CommandTimeout => {
            Some("the wait was cut short by --command-timeout, the server's time limit for a call")
        }
        WaitEnd::Finished | WaitEnd::Timeout => None,
    }
}

/// How long before the call's deadline a wait stops: [`DEADLINE_MARGIN`],
/// or a quarter of a shorter `--command-timeout`, so that a short limit
/// still leaves most of its time to the wait.
fn deadline_margin(call_timeout: Option<Duration>) -> Duration {
    call_timeout.map_or(DEADLINE_MARGIN, |t| DEADLINE_MARGIN.min(t / 4))
}

/// Why a wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitEnd {
    /// Every run finished or does not exist.
    Finished,
    /// Its timeout elapsed.
    Timeout,
    /// The call's `--command-timeout` is (nearly) up.
    CommandTimeout,
    /// Stdin closed: the server is shutting down.
    Closing,
}

/// The error of a call the client cancelled.
fn cancelled() -> CliError {
    CliError::new(Exit::Timeout, "cancelled", "the client cancelled the call")
}

/// Waits for runs like [`ops::wait_runs`], in long-polls held at most
/// [`WAIT_SLICE`]: between them it notices cancellation (an error),
/// stdin closing and the call's deadline, and sends progress notifications.
/// A server that does not answer is retried as usual (until the wait ends);
/// when it stays unreachable, the wait fails with the reason.
fn wait(x: &Ctx<'_>, ids: &[String], timeout: Duration) -> CliResult<(WaitOutcome, WaitEnd)> {
    if ids.is_empty() || ids.len() > 1000 {
        return Err(CliError::usage("wait for 1 to 1000 runs at a time"));
    }
    let start = Instant::now();
    let wait_end = start.checked_add(timeout);
    let mut pending: Vec<String> = Vec::new();
    for id in ids {
        if !pending.contains(id) {
            pending.push(id.clone());
        }
    }
    let total = pending.len();
    let mut done: HashMap<String, Value> = HashMap::new();
    let mut missing: Vec<String> = Vec::new();
    let mut progress = Progress::new();
    let mut first = true;
    let margin = deadline_margin(x.server.call_timeout);
    let end = loop {
        if x.cancelled() {
            return Err(cancelled());
        }
        let now = Instant::now();
        let mut until = wait_end;
        if let Some(left) = x.c.remaining() {
            if left <= margin && !first {
                break WaitEnd::CommandTimeout;
            }
            let cut = now + left.saturating_sub(margin);
            until = Some(until.map_or(cut, |u| u.min(cut)));
        }
        first = false;
        let hold = x.c.poll_hold(until, WAIT_SLICE);
        // `None`: `until` passed while retrying; the checks below end the wait.
        if let Some(mut answer) = ops::poll_runs_held(&x.c, &pending, until, WAIT_SLICE)? {
            let (runs, gone) = ops::wait_answer(&mut answer);
            let progressed = !runs.is_empty() || !gone.is_empty();
            for run in runs {
                let id = run.get("id").and_then(Value::as_str).unwrap_or_default();
                pending.retain(|p| p != id);
                done.insert(id.to_owned(), run);
            }
            for id in gone {
                pending.retain(|p| *p != id);
                if !missing.contains(&id) {
                    missing.push(id);
                }
            }
            // An empty answer long before the hold was up: the server is
            // shutting down; do not hammer it.
            if !progressed && !pending.is_empty() && now.elapsed() < hold / 4 {
                x.c.sleep(IDLE_PAUSE)?;
            }
        }
        if pending.is_empty() {
            break WaitEnd::Finished;
        }
        if x.cancelled() {
            return Err(cancelled());
        }
        if x.server.closing() {
            break WaitEnd::Closing;
        }
        if start.elapsed() >= timeout {
            break WaitEnd::Timeout;
        }
        progress.report(x, total - pending.len(), total, start.elapsed(), timeout);
    };
    let runs = ids.iter().filter_map(|id| done.remove(id)).collect();
    Ok((
        WaitOutcome {
            runs,
            missing,
            pending,
        },
        end,
    ))
}

/// `start_run` with `wait`: `v` gets the run as the wait left it, a note when
/// it has not finished, or `wait_error` when waiting failed (the run exists
/// all the same, and the result says so).
fn wait_for_started(x: &Ctx<'_>, v: &mut Value, timeout: Duration) {
    let id = v["run"]["id"].as_str().unwrap_or_default().to_owned();
    match wait(x, std::slice::from_ref(&id), timeout) {
        Ok((w, end)) => {
            if let Some(mut run) = w.runs.into_iter().next() {
                strip_run(&mut run);
                v["run"] = run;
                return;
            }
            if !w.missing.is_empty() {
                v["note"] = Value::from(format!("run {id} was deleted while waiting for it"));
                return;
            }
            // Unfinished: show its current state (it may be running by now).
            if let Ok(mut run) = ops::get_run_summary(&x.c, &id) {
                strip_run(&mut run);
                v["run"] = run;
            }
            let why = cut_short(end).unwrap_or("wait_timeout elapsed");
            v["note"] = Value::from(format!(
                "run {id} has not finished ({why}); it keeps going: call wait_runs with its id \
                 to wait longer"
            ));
        }
        Err(e) => {
            let created = v["created"].as_bool().unwrap_or(false);
            v["note"] = Value::from(format!(
                "run {id} was started (created: {created}), but waiting for it failed: {}. The \
                 run exists: do not start it again; call wait_runs or get_run with its id.",
                e.message
            ));
            v["wait_error"] = e.to_json()["error"].take();
        }
    }
}

/// Progress notifications of a wait, if the client asked for them.
struct Progress {
    last_at: Instant,
    last_finished: usize,
    last_progress: f64,
}

impl Progress {
    fn new() -> Self {
        Progress {
            last_at: Instant::now(),
            last_finished: 0,
            last_progress: 0.0,
        }
    }

    /// Sends `notifications/progress` (progress: seconds waited of the
    /// timeout) when a run has finished since the last one or
    /// [`PROGRESS_EVERY`] has passed.
    fn report(
        &mut self,
        x: &Ctx<'_>,
        finished: usize,
        total: usize,
        waited: Duration,
        timeout: Duration,
    ) {
        let Some(token) = &x.call.progress_token else {
            return;
        };
        let progress = waited.as_millis() as f64 / 1000.0;
        let due = finished != self.last_finished || self.last_at.elapsed() >= PROGRESS_EVERY;
        if !due || progress <= self.last_progress {
            return;
        }
        #[derive(Serialize)]
        struct Params<'a> {
            #[serde(rename = "progressToken")]
            token: &'a RawValue,
            progress: f64,
            total: f64,
            message: String,
        }
        let params = Params {
            token,
            progress,
            total: timeout.as_millis() as f64 / 1000.0,
            message: format!(
                "{finished} of {total} run(s) finished after {}s (waiting at most {})",
                waited.as_secs(),
                input::format_duration(timeout)
            ),
        };
        let line = format!(
            r#"{{"jsonrpc":"2.0","method":"notifications/progress","params":{}}}"#,
            serde_json::to_string(&params).expect("serialize progress")
        );
        x.server.send(&line);
        self.last_at = Instant::now();
        self.last_finished = finished;
        self.last_progress = progress;
    }
}

/// A tool result: the value as structured content and as text, or the error
/// with `isError`.
fn tool_result(outcome: CliResult<Value>) -> Value {
    match outcome {
        Ok(v) => {
            let structured = match v {
                Value::Object(_) => v,
                other => json!({ "result": other }),
            };
            json!({
                "content": [{ "type": "text", "text": serde_json::to_string(&structured).expect("serialize JSON") }],
                "structuredContent": structured,
                "isError": false,
            })
        }
        Err(e) => {
            let structured = e.to_json();
            json!({
                "content": [{ "type": "text", "text": format!("{} {}", e.to_text(), serde_json::to_string(&structured).expect("serialize JSON")) }],
                "structuredContent": structured,
                "isError": true,
            })
        }
    }
}

/// The result of a call refused because [`MAX_CALLS`] calls are running and
/// [`MAX_QUEUED`] more are waiting.
fn busy() -> Value {
    tool_result(Err(CliError::new(
        Exit::Server,
        "busy",
        format!(
            "{MAX_CALLS} tool calls are running and {MAX_QUEUED} more are waiting (the most \
             this server holds); retry when some have finished (wait_runs waits for many runs \
             in one call)"
        ),
    )
    .with("retryable", true)))
}

// ----- arguments ---------------------------------------------------------------

/// The arguments of a tool call.
struct ToolArgs<'a> {
    map: &'a Map<String, Value>,
}

/// An integer, also written with a zero fraction (`3.0`) as JSON Schema's
/// "integer" allows.
fn integral(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| {
        v.as_f64()
            .filter(|f| f.fract() == 0.0 && f.abs() < 9.0e15)
            .map(|f| f as i64)
    })
}

impl ToolArgs<'_> {
    fn get(&self, key: &str) -> Option<&Value> {
        self.map.get(key).filter(|v| !v.is_null())
    }

    fn string(&self, key: &str) -> CliResult<Option<String>> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(CliError::usage(format!("{key}: expected a string"))),
        }
    }

    fn required(&self, key: &str) -> CliResult<String> {
        self.string(key)?
            .filter(|s| !s.is_empty())
            .ok_or_else(|| CliError::usage(format!("{key}: required")))
    }

    fn integer(&self, key: &str) -> CliResult<Option<i64>> {
        match self.get(key) {
            None => Ok(None),
            Some(v) => integral(v)
                .map(Some)
                .ok_or_else(|| CliError::usage(format!("{key}: expected an integer"))),
        }
    }

    fn boolean(&self, key: &str) -> CliResult<Option<bool>> {
        match self.get(key) {
            None => Ok(None),
            Some(v) => v
                .as_bool()
                .map(Some)
                .ok_or_else(|| CliError::usage(format!("{key}: expected true or false"))),
        }
    }

    /// A duration string such as `"30s"`; a number is refused like a string
    /// without a unit (`60` is not silently 60 ms), except `0`.
    fn duration(&self, key: &str) -> CliResult<Option<Duration>> {
        self.get(key)
            .map(|v| input::duration_value(key, v))
            .transpose()
    }

    fn millis(&self, key: &str) -> CliResult<Option<i64>> {
        self.duration(key)?
            .map(|d| input::millis(key, d))
            .transpose()
    }

    /// How long a wait may take: default 30 s, 0 s to 1 h.
    fn wait_timeout(&self, key: &str) -> CliResult<Duration> {
        let d = self.duration(key)?.unwrap_or(DEFAULT_WAIT);
        if d > MAX_WAIT {
            return Err(CliError::usage(format!(
                "{key}: {} is too long; the allowed range is 0s to 1h (call wait_runs again to \
                 wait longer)",
                input::format_duration(d)
            )));
        }
        Ok(d)
    }

    /// Any JSON value; an explicit `null` is sent as `null`.
    fn raw(&self, key: &str) -> CliResult<Option<RawJson>> {
        match self.map.get(key) {
            None => Ok(None),
            Some(v) => serde_json::value::to_raw_value(v)
                .map(Some)
                .map_err(|e| CliError::usage(format!("{key}: {e}"))),
        }
    }

    /// Run statuses: an array of strings, or one string (several may be
    /// separated by commas, as in the CLI and the API); each must be a
    /// status. Duplicates are dropped.
    fn statuses(&self, key: &str) -> CliResult<Vec<String>> {
        let expected = || {
            CliError::usage(format!(
                "{key}: expected an array of statuses (pending, running, suspended, completed, \
                 failed, cancelled), e.g. [\"pending\", \"running\"]"
            ))
        };
        let names: Vec<&str> = match self.get(key) {
            None => return Ok(Vec::new()),
            Some(Value::String(s)) => s.split(',').map(str::trim).collect(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| v.as_str().map(str::trim).ok_or_else(expected))
                .collect::<CliResult<_>>()?,
            Some(_) => return Err(expected()),
        };
        let mut statuses: Vec<String> = Vec::new();
        for name in names {
            if !ops::is_run_status(name) {
                return Err(CliError::usage(format!(
                    "{key}: unknown status {name:?}; the statuses are pending, running, \
                     suspended (unfinished), completed, failed and cancelled"
                )));
            }
            if !statuses.iter().any(|s| s == name) {
                statuses.push(name.to_owned());
            }
        }
        if statuses.is_empty() {
            return Err(expected());
        }
        Ok(statuses)
    }

    /// Values out of `allowed`: an array of strings, or one string (several
    /// may be separated by commas). Duplicates are dropped; absent is empty.
    fn one_of(&self, key: &str, allowed: &[&str], what: &str) -> CliResult<Vec<String>> {
        let expected = || {
            CliError::usage(format!(
                "{key}: expected an array of {what} ({}), e.g. [\"{}\"]",
                allowed.join(", "),
                allowed[0]
            ))
        };
        let names: Vec<&str> = match self.get(key) {
            None => return Ok(Vec::new()),
            Some(Value::String(s)) => s.split(',').map(str::trim).collect(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| v.as_str().map(str::trim).ok_or_else(expected))
                .collect::<CliResult<_>>()?,
            Some(_) => return Err(expected()),
        };
        let mut values: Vec<String> = Vec::new();
        for name in names {
            if !allowed.contains(&name) {
                return Err(CliError::usage(format!(
                    "{key}: unknown value {name:?}; the {what} are {}",
                    allowed.join(", ")
                )));
            }
            if !values.iter().any(|s| s == name) {
                values.push(name.to_owned());
            }
        }
        if values.is_empty() {
            return Err(expected());
        }
        Ok(values)
    }

    fn strings(&self, key: &str) -> CliResult<Vec<String>> {
        let items = self
            .get(key)
            .and_then(Value::as_array)
            .ok_or_else(|| CliError::usage(format!("{key}: expected an array of strings")))?;
        items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| CliError::usage(format!("{key}: expected an array of strings")))
            })
            .collect()
    }
}

// ----- JSON-RPC ------------------------------------------------------------------

/// The members of a JSON-RPC message the server looks at. `id` and `params`
/// are kept as sent (ids are echoed verbatim); `id: null` is `Some("null")`.
#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(default)]
    jsonrpc: Option<Value>,
    #[serde(default, borrow, deserialize_with = "raw_present")]
    id: Option<&'a RawValue>,
    #[serde(default)]
    method: Option<Value>,
    #[serde(default, borrow)]
    params: Option<&'a RawValue>,
    #[serde(default, deserialize_with = "present")]
    result: bool,
    #[serde(default, deserialize_with = "present")]
    error: bool,
}

/// A member that is present, even if it is `null`.
fn raw_present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(d).map(Some)
}

/// Whether a member is present (whatever its value).
fn present<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    IgnoredAny::deserialize(d).map(|_| true)
}

/// `params` of `tools/call`.
#[derive(Default, Deserialize)]
struct CallParams<'a> {
    #[serde(default)]
    name: Option<Value>,
    #[serde(default)]
    arguments: Option<Value>,
    #[serde(default, borrow, rename = "_meta")]
    meta: Option<&'a RawValue>,
}

/// `params._meta` of a request.
#[derive(Deserialize)]
struct Meta<'a> {
    #[serde(default, borrow, rename = "progressToken")]
    progress_token: Option<&'a RawValue>,
}

/// Whether a request id is usable: a string or an integer (MCP: never null;
/// JSON-RPC: no fractional part).
fn valid_id(id: &RawValue) -> bool {
    let text = id.get();
    match text.as_bytes().first() {
        Some(b'"') => true,
        Some(b'-' | b'0'..=b'9') => {
            !text.contains(['.', 'e', 'E'])
                || text
                    .parse::<f64>()
                    .is_ok_and(|f| f.is_finite() && f.fract() == 0.0)
        }
        _ => false,
    }
}

fn result_response(id: &RawValue, result: &Value) -> String {
    #[derive(Serialize)]
    struct Response<'a> {
        jsonrpc: &'static str,
        id: &'a RawValue,
        result: &'a Value,
    }
    serde_json::to_string(&Response {
        jsonrpc: "2.0",
        id,
        result,
    })
    .expect("serialize a response")
}

fn error_response(id: &RawValue, code: i64, message: &str) -> String {
    #[derive(Serialize)]
    struct Error<'a> {
        code: i64,
        message: &'a str,
    }
    #[derive(Serialize)]
    struct Response<'a> {
        jsonrpc: &'static str,
        id: &'a RawValue,
        error: Error<'a>,
    }
    serde_json::to_string(&Response {
        jsonrpc: "2.0",
        id,
        error: Error { code, message },
    })
    .expect("serialize a response")
}

/// The answer to a request whose id is that of a call in progress: an
/// error with id null (JSON-RPC: the id cannot be determined), since a
/// response with that id could not be told apart from the call's own.
fn duplicate_id(id: &str) -> String {
    log(&format!(
        "refused a request with id {id}: a call with that id is in progress"
    ));
    error_response(
        RawValue::NULL,
        INVALID_REQUEST,
        &format!("invalid request: id {id} is already used by a call in progress"),
    )
}

/// A diagnostic on stderr; failing to write it is ignored.
fn log(message: &str) {
    let _ = writeln!(std::io::stderr(), "chibitempo mcp: {message}");
}

/// Locks a mutex, also one a panicking thread held.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ----- the server ------------------------------------------------------------------

/// A `tools/call` the server accepted, until it is answered or cancelled.
struct Call {
    /// Set by `notifications/cancelled` (and at shutdown): the call's HTTP
    /// work stops at its next check (a request already sent runs to its end
    /// or timeout) and its response is not sent.
    cancel: Arc<AtomicBool>,
    /// `_meta.progressToken`, when the client asked for progress.
    progress_token: Option<Box<RawValue>>,
    /// The request's id and where its response goes, taken by whoever
    /// settles the call first: its thread with the result, or a
    /// cancellation with none.
    reply: Mutex<Option<(Box<RawValue>, Reply)>>,
    /// Cancelled while running, it gave its slot back; its thread ends in
    /// the background. Changed under the lock of [`Calls`].
    detached: AtomicBool,
}

/// A call waiting for a slot.
struct Queued {
    /// The request's id as sent.
    key: String,
    /// Index of the tool in [`Server::tools`].
    tool: usize,
    args: Map<String, Value>,
    call: Arc<Call>,
}

/// The `tools/call` requests the server has accepted.
#[derive(Default)]
struct Calls {
    /// Every call queued or running, by its id as sent (cancellation looks
    /// them up; a request reusing one of these ids is refused).
    by_id: HashMap<String, Arc<Call>>,
    /// Calls waiting for a slot, oldest first.
    queue: VecDeque<Queued>,
    /// Slots in use: running calls (cancelled ones that kept their slot
    /// included); at most [`MAX_CALLS`].
    running: usize,
    /// Threads of cancelled calls that gave their slot back and have not
    /// ended; at most [`MAX_DETACHED`].
    detached: usize,
}

impl Calls {
    /// Takes queued calls for the free slots.
    fn dispatch(&mut self) -> Vec<Queued> {
        let mut started = Vec::new();
        while self.running < MAX_CALLS
            && let Some(job) = self.queue.pop_front()
        {
            self.running += 1;
            started.push(job);
        }
        started
    }
}

/// What a tool handler works with.
struct Ctx<'a> {
    /// A client for this call alone: its own `--command-timeout` deadline and
    /// cancel flag.
    c: Client,
    server: &'a Server,
    call: &'a Call,
}

impl Ctx<'_> {
    fn cancelled(&self) -> bool {
        self.call.cancel.load(Ordering::SeqCst)
    }
}

/// Where the response of a request goes.
#[derive(Clone)]
enum Reply {
    /// A line of its own.
    Line,
    /// Into the array answering a batch.
    Batch(Arc<Batch>),
}

/// The responses of a batch, sent as one array once all its requests are
/// done.
struct Batch {
    state: Mutex<BatchState>,
}

struct BatchState {
    /// Requests still running, plus one while the reader handles the items.
    running: usize,
    responses: Vec<String>,
}

/// The server state shared by the reader and the call threads.
struct Server {
    /// The connection. Each call uses a copy with its own deadline and
    /// cancel flag.
    client: Client,
    /// `--command-timeout`: the deadline of each call.
    call_timeout: Option<Duration>,
    tools: Vec<Tool>,
    /// The tools left out by `--read-only`.
    hidden: Vec<&'static str>,
    read_only: bool,
    /// Where messages go; `None` once the server has shut down.
    out: Mutex<Option<Box<dyn Write + Send>>>,
    /// The `tools/call` requests queued and running.
    calls: Mutex<Calls>,
    /// Signalled when a call ends or is cancelled.
    call_ended: Condvar,
    /// The protocol version agreed on by `initialize`.
    protocol: Mutex<Option<&'static str>>,
    /// Stdin has closed: waits end early.
    closing: AtomicBool,
}

impl Server {
    fn new(
        client: Client,
        read_only: bool,
        call_timeout: Option<Duration>,
        out: Box<dyn Write + Send>,
    ) -> Arc<Server> {
        let (tools, hidden): (Vec<Tool>, Vec<Tool>) =
            tools().into_iter().partition(|t| t.read_only || !read_only);
        Arc::new(Server {
            client,
            call_timeout,
            tools,
            hidden: hidden.iter().map(|t| t.name).collect(),
            read_only,
            out: Mutex::new(Some(out)),
            calls: Mutex::new(Calls::default()),
            call_ended: Condvar::new(),
            protocol: Mutex::new(None),
            closing: AtomicBool::new(false),
        })
    }

    fn closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

    /// Writes one message line; exits when the client is gone.
    fn send(&self, line: &str) {
        let mut out = lock(&self.out);
        let Some(w) = out.as_mut() else {
            return; // shut down
        };
        if w.write_all(line.as_bytes())
            .and_then(|()| w.write_all(b"\n"))
            .and_then(|()| w.flush())
            .is_err()
        {
            // The client is gone.
            std::process::exit(0);
        }
    }

    /// Settles a call once: sends its response (`result`, unless it was
    /// cancelled), or with `None` nothing (a batch stops waiting for it).
    /// Later calls do nothing.
    fn settle(&self, call: &Call, result: Option<&Value>) {
        let Some((id, reply)) = lock(&call.reply).take() else {
            return;
        };
        let response = result
            .filter(|_| !call.cancel.load(Ordering::SeqCst))
            .map(|r| result_response(&id, r));
        self.deliver(&reply, response);
    }

    /// Delivers the response of a call that ran on its own thread (`None`:
    /// no response, the call was cancelled).
    fn deliver(&self, reply: &Reply, response: Option<String>) {
        match reply {
            Reply::Line => {
                if let Some(r) = response {
                    self.send(&r);
                }
            }
            Reply::Batch(batch) => {
                let mut state = lock(&batch.state);
                state.responses.extend(response);
                state.running -= 1;
                if state.running == 0 && !state.responses.is_empty() {
                    let line = format!("[{}]", state.responses.join(","));
                    drop(state);
                    self.send(&line);
                }
            }
        }
    }

    fn tool_names(&self) -> String {
        self.tools
            .iter()
            .map(|t| t.name)
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Handles one line of input.
    fn handle_line(self: &Arc<Self>, line: &[u8]) {
        let line = line.trim_ascii();
        if line.is_empty() {
            return;
        }
        let Ok(text) = std::str::from_utf8(line) else {
            return self.send(&error_response(
                RawValue::NULL,
                PARSE_ERROR,
                "parse error: the message is not valid UTF-8",
            ));
        };
        let msg: &RawValue = match serde_json::from_str(text) {
            Ok(msg) => msg,
            Err(e) => {
                return self.send(&error_response(
                    RawValue::NULL,
                    PARSE_ERROR,
                    &format!("parse error: {e}"),
                ));
            }
        };
        if text.starts_with('[') {
            self.handle_batch(msg);
        } else if let Some(response) = self.handle_message(msg, &Reply::Line, false) {
            self.send(&response);
        }
    }

    fn handle_batch(self: &Arc<Self>, msg: &RawValue) {
        let items: Vec<&RawValue> = serde_json::from_str(msg.get()).unwrap_or_default();
        if items.is_empty() {
            return self.send(&error_response(
                RawValue::NULL,
                INVALID_REQUEST,
                "invalid request: empty batch",
            ));
        }
        let protocol = *lock(&self.protocol);
        if let Some(version) = protocol
            && version >= NO_BATCHES_SINCE
        {
            return self.send(&error_response(
                RawValue::NULL,
                INVALID_REQUEST,
                &format!(
                    "invalid request: protocol version {version} has no JSON-RPC batches \
                     (removed in {NO_BATCHES_SINCE}); send one message per line"
                ),
            ));
        }
        let batch = Arc::new(Batch {
            state: Mutex::new(BatchState {
                running: 1,
                responses: Vec::new(),
            }),
        });
        let reply = Reply::Batch(Arc::clone(&batch));
        for item in items {
            if let Some(response) = self.handle_message(item, &reply, true) {
                lock(&batch.state).responses.push(response);
            }
        }
        self.deliver(&reply, None); // the reader is done with the items
    }

    /// Handles one message; returns the response if it is ready at once
    /// (`None` for notifications, responses and calls run on their own
    /// thread, which answer through `reply`).
    fn handle_message(
        self: &Arc<Self>,
        msg: &RawValue,
        reply: &Reply,
        in_batch: bool,
    ) -> Option<String> {
        let text = msg.get();
        let envelope = match text
            .starts_with('{')
            .then(|| serde_json::from_str::<Envelope<'_>>(text))
        {
            Some(Ok(envelope)) => envelope,
            _ => {
                return Some(error_response(
                    RawValue::NULL,
                    INVALID_REQUEST,
                    "invalid request: expected a JSON-RPC 2.0 message object",
                ));
            }
        };
        // The id to answer with: null unless it is a string or an integer.
        let answer_id = envelope
            .id
            .filter(|id| valid_id(id))
            .unwrap_or(RawValue::NULL);
        let Some(method) = envelope.method else {
            if envelope.result || envelope.error {
                // A response, which is never answered; this server sends no
                // requests it could belong to.
                log(&format!(
                    "ignoring a JSON-RPC response (id {})",
                    envelope.id.map_or("none", RawValue::get)
                ));
                return None;
            }
            return Some(error_response(
                answer_id,
                INVALID_REQUEST,
                "invalid request: no method",
            ));
        };
        if envelope.jsonrpc.as_ref().and_then(Value::as_str) != Some("2.0") {
            return Some(error_response(
                answer_id,
                INVALID_REQUEST,
                "invalid request: \"jsonrpc\" must be \"2.0\"",
            ));
        }
        let Some(method) = method.as_str() else {
            return Some(error_response(
                answer_id,
                INVALID_REQUEST,
                "invalid request: method must be a string",
            ));
        };
        let Some(id) = envelope.id else {
            self.notification(method, envelope.params);
            return None;
        };
        if !valid_id(id) {
            return Some(error_response(
                RawValue::NULL,
                INVALID_REQUEST,
                "invalid request: id must be a string or an integer",
            ));
        }
        if lock(&self.calls).by_id.contains_key(id.get()) {
            return Some(duplicate_id(id.get()));
        }
        if envelope.params.is_some_and(|p| !p.get().starts_with('{')) {
            return Some(error_response(
                id,
                INVALID_PARAMS,
                "invalid params: params must be an object",
            ));
        }
        let result = match method {
            "initialize" if in_batch => Err((
                INVALID_REQUEST,
                "invalid request: initialize must not be part of a batch".to_owned(),
            )),
            "initialize" => self.initialize(envelope.params),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({
                "tools": self.tools.iter().map(Tool::to_json).collect::<Vec<_>>(),
            })),
            "tools/call" => return self.tools_call(id, envelope.params, reply),
            other => Err((METHOD_NOT_FOUND, format!("method not found: {other}"))),
        };
        Some(match result {
            Ok(result) => result_response(id, &result),
            Err((code, message)) => error_response(id, code, &message),
        })
    }

    fn notification(self: &Arc<Self>, method: &str, params: Option<&RawValue>) {
        // notifications/initialized and others need no action.
        if method != "notifications/cancelled" {
            return;
        }
        #[derive(Deserialize)]
        struct Cancelled<'a> {
            #[serde(borrow, rename = "requestId")]
            request_id: &'a RawValue,
        }
        let Some(Ok(cancelled)) = params
            .filter(|p| p.get().starts_with('{'))
            .map(|p| serde_json::from_str::<Cancelled<'_>>(p.get()))
        else {
            return;
        };
        self.cancel(cancelled.request_id.get());
    }

    /// Cancels the call with this id (as sent), if it is queued or running;
    /// any other id (unknown, finished, not a tools/call) is ignored. A
    /// queued call never runs. A running one gives its slot back at once
    /// (unless [`MAX_DETACHED`] threads are already finishing that way): its
    /// thread may still be blocked in a request for a while. Either way no
    /// response is sent.
    fn cancel(self: &Arc<Self>, key: &str) {
        let (call, started) = {
            let mut calls = lock(&self.calls);
            let Some(call) = calls.by_id.remove(key) else {
                return;
            };
            call.cancel.store(true, Ordering::SeqCst);
            let mut started = Vec::new();
            if let Some(i) = calls.queue.iter().position(|q| Arc::ptr_eq(&q.call, &call)) {
                calls.queue.remove(i);
            } else if calls.detached < MAX_DETACHED {
                call.detached.store(true, Ordering::SeqCst);
                calls.running -= 1;
                calls.detached += 1;
                started = calls.dispatch();
            }
            (call, started)
        };
        self.settle(&call, None);
        self.call_ended.notify_all();
        for job in started {
            self.start(job);
        }
    }

    fn initialize(&self, params: Option<&RawValue>) -> Result<Value, (i64, String)> {
        let params: Value = params
            .and_then(|p| serde_json::from_str(p.get()).ok())
            .unwrap_or(Value::Null);
        let Some(requested) = params.get("protocolVersion").and_then(Value::as_str) else {
            return Err((
                INVALID_PARAMS,
                format!(
                    "invalid params: protocolVersion is required (a string such as \"{}\")",
                    PROTOCOL_VERSIONS[0]
                ),
            ));
        };
        let version = PROTOCOL_VERSIONS
            .iter()
            .copied()
            .find(|v| *v == requested)
            .unwrap_or(PROTOCOL_VERSIONS[0]);
        *lock(&self.protocol) = Some(version);
        Ok(json!({
            "protocolVersion": version,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": {
                "name": "chibitempo",
                "title": "chibitempo",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "instructions": instructions(self.read_only),
        }))
    }

    /// Checks a `tools/call` and starts it on its own thread, or queues it
    /// while [`MAX_CALLS`] calls run; returns the response if it is ready at
    /// once (an error, or `busy`).
    fn tools_call(
        self: &Arc<Self>,
        id: &RawValue,
        params: Option<&RawValue>,
        reply: &Reply,
    ) -> Option<String> {
        let params = match params.map(|p| serde_json::from_str::<CallParams<'_>>(p.get())) {
            None => CallParams::default(),
            Some(Ok(params)) => params,
            Some(Err(e)) => {
                return Some(error_response(
                    id,
                    INVALID_PARAMS,
                    &format!("invalid params: {e}"),
                ));
            }
        };
        let Some(Value::String(name)) = params.name else {
            return Some(error_response(
                id,
                INVALID_PARAMS,
                "invalid params: params.name is required and must be a string (the tool name)",
            ));
        };
        let Some(index) = self.tools.iter().position(|t| t.name == name) else {
            let message = if self.hidden.contains(&name.as_str()) {
                format!(
                    "{name} is not available: the server was started with --read-only \
                     (available tools: {})",
                    self.tool_names()
                )
            } else {
                format!(
                    "unknown tool {name:?}; available tools: {}",
                    self.tool_names()
                )
            };
            return Some(error_response(id, INVALID_PARAMS, &message));
        };
        let args = match params.arguments {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) => map,
            Some(_) => {
                return Some(error_response(
                    id,
                    INVALID_PARAMS,
                    "invalid params: params.arguments must be an object",
                ));
            }
        };
        let progress_token = params
            .meta
            .filter(|m| m.get().starts_with('{'))
            .and_then(|m| serde_json::from_str::<Meta<'_>>(m.get()).ok())
            .and_then(|m| m.progress_token)
            .filter(|t| valid_id(t))
            .map(ToOwned::to_owned);
        let call = Arc::new(Call {
            cancel: Arc::new(AtomicBool::new(false)),
            progress_token,
            reply: Mutex::new(Some((id.to_owned(), reply.clone()))),
            detached: AtomicBool::new(false),
        });
        let key = id.get().to_owned();
        // Counted before the call can run and settle; the reader holds the
        // batch open meanwhile, so undoing it below cannot complete it.
        if let Reply::Batch(batch) = reply {
            lock(&batch.state).running += 1;
        }
        /// Why a call was not taken.
        enum Refusal {
            DuplicateId,
            Busy,
        }
        let job = Queued {
            key: key.clone(),
            tool: index,
            args,
            call: Arc::clone(&call),
        };
        let mut calls = lock(&self.calls);
        let refusal = if calls.by_id.contains_key(&key) {
            Refusal::DuplicateId
        } else if calls.running < MAX_CALLS && calls.queue.is_empty() {
            calls.running += 1;
            calls.by_id.insert(key, call);
            drop(calls);
            self.start(job);
            return None;
        } else if calls.queue.len() < MAX_QUEUED {
            calls.by_id.insert(key, call);
            calls.queue.push_back(job);
            return None;
        } else {
            Refusal::Busy
        };
        drop(calls);
        if let Reply::Batch(batch) = reply {
            lock(&batch.state).running -= 1;
        }
        Some(match refusal {
            Refusal::Busy => result_response(id, &busy()),
            Refusal::DuplicateId => duplicate_id(&key),
        })
    }

    /// Runs a call that has a slot on a thread of its own; it answers and
    /// ends there.
    fn start(self: &Arc<Self>, job: Queued) {
        let server = Arc::clone(self);
        let call = Arc::clone(&job.call);
        let key = job.key.clone();
        let spawned = std::thread::Builder::new()
            .name("mcp-call".to_owned())
            .spawn(move || {
                let result = server.run_tool(&server.tools[job.tool], &job.args, &job.call);
                // Answered before the call ends, so that shutting down waits
                // for the response to be written.
                server.settle(&job.call, Some(&result));
                server.end_call(&job.key, &job.call);
            });
        if spawned.is_err() {
            self.settle(&call, Some(&busy()));
            self.end_call(&key, &call);
        }
    }

    /// A call's thread has ended: its slot (or its place among the detached
    /// threads) is free, and a queued call may take it.
    fn end_call(self: &Arc<Self>, key: &str, call: &Arc<Call>) {
        let started = {
            let mut calls = lock(&self.calls);
            if calls.by_id.get(key).is_some_and(|c| Arc::ptr_eq(c, call)) {
                calls.by_id.remove(key);
            }
            if call.detached.load(Ordering::SeqCst) {
                calls.detached -= 1;
            } else {
                calls.running -= 1;
            }
            calls.dispatch()
        };
        self.call_ended.notify_all();
        for job in started {
            self.start(job);
        }
    }

    /// Runs a tool: the result, with `isError` for failures.
    fn run_tool(&self, tool: &Tool, args: &Map<String, Value>, call: &Call) -> Value {
        let ctx = Ctx {
            c: self
                .client
                .with_deadline(self.call_timeout)
                .with_cancel(Arc::clone(&call.cancel)),
            server: self,
            call,
        };
        let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
            if let Some(unknown) = args
                .keys()
                .find(|k| tool.properties.get(k.as_str()).is_none())
            {
                return Err(CliError::usage(format!(
                    "unknown argument {unknown:?}; {} takes {}",
                    tool.name,
                    tool.properties
                        .as_object()
                        .map(|p| p.keys().cloned().collect::<Vec<_>>().join(", "))
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "no arguments".to_owned())
                )));
            }
            (tool.handler)(&ctx, &ToolArgs { map: args })
        }))
        .unwrap_or_else(|_| {
            Err(CliError::new(
                Exit::Server,
                "internal_error",
                format!(
                    "{} failed unexpectedly (see the MCP server's stderr)",
                    tool.name
                ),
            ))
        });
        tool_result(outcome)
    }

    /// Stdin has closed: waits end early, the calls queued or running get up
    /// to `grace` to write their responses (queued ones start as slots
    /// free), then the rest are cancelled, queued ones never start, and
    /// nothing more is written.
    fn shut_down(&self, grace: Duration) {
        self.closing.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + grace;
        let mut calls = lock(&self.calls);
        while !calls.by_id.is_empty() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            calls = self
                .call_ended
                .wait_timeout(calls, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        calls.queue.clear();
        for call in calls.by_id.values() {
            call.cancel.store(true, Ordering::SeqCst);
        }
        drop(calls);
        // A call still running must not write (half) a line as the process
        // exits. A write blocked on a client that no longer reads is given
        // up on after a moment.
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match self.out.try_lock() {
                Ok(mut out) => {
                    out.take();
                    return;
                }
                Err(TryLockError::Poisoned(poisoned)) => {
                    poisoned.into_inner().take();
                    return;
                }
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(TryLockError::WouldBlock) => return,
            }
        }
    }
}

/// Serves MCP on stdin / stdout until stdin closes. `call_timeout`
/// (`--command-timeout` / `CHIBITEMPO_COMMAND_TIMEOUT`) bounds each tool
/// call, not the life of the server.
pub fn serve(client: Client, read_only: bool, call_timeout: Option<Duration>) -> CliResult<()> {
    let server = Server::new(client, read_only, call_timeout, Box::new(std::io::stdout()));
    log(&format!(
        "serving {} tools for {} on stdio",
        server.tools.len(),
        server.client.base_url()
    ));
    let mut stdin = std::io::stdin().lock();
    let mut line = Vec::new();
    let result = loop {
        line.clear();
        match stdin.read_until(b'\n', &mut line) {
            Ok(0) => break Ok(()),
            Ok(_) => server.handle_line(&line),
            Err(e) => break Err(CliError::transport("io", format!("reading stdin: {e}"))),
        }
    };
    server.shut_down(EOF_GRACE);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_have_schemas_and_hints() {
        let tools = tools();
        let mut names = std::collections::HashSet::new();
        for t in &tools {
            assert!(names.insert(t.name), "duplicate {}", t.name);
            let j = t.to_json();
            assert_eq!(j["inputSchema"]["type"], "object");
            for r in t.required {
                assert!(t.properties.get(*r).is_some(), "{}: {r}", t.name);
            }
            assert!(t.description.len() > 40, "{}", t.name);
            if t.destructive {
                assert!(!t.read_only, "{}", t.name);
            }
            // Plain types only (no unions), and durations are strings.
            for (key, p) in t.properties.as_object().unwrap() {
                assert!(!p["type"].is_array(), "{}.{key}", t.name);
                let d = p["description"].as_str().unwrap_or_default();
                if d.contains("A duration") {
                    assert_eq!(p["type"], "string", "{}.{key}", t.name);
                }
                if p.get("type").is_none() {
                    assert!(d.contains("do not JSON-encode"), "{}.{key}", t.name);
                }
            }
        }
        for n in [
            "list_runs",
            "get_run",
            "start_run",
            "wait_runs",
            "cancel_run",
            "retry_run",
            "delete_run",
            "send_signal",
            "list_steps",
            "list_events",
            "list_schedules",
            "get_schedule",
            "upsert_schedule",
            "pause_schedule",
            "resume_schedule",
            "trigger_schedule",
            "delete_schedule",
            "list_workers",
            "get_stats",
        ] {
            assert!(names.contains(n), "missing {n}");
        }
        let hints =
            |n: &str| tools.iter().find(|t| t.name == n).unwrap().to_json()["annotations"].clone();
        assert_eq!(hints("cancel_run")["destructiveHint"], true);
        assert_eq!(hints("delete_run")["destructiveHint"], true);
        assert_eq!(hints("delete_schedule")["destructiveHint"], true);
        assert_eq!(hints("list_runs")["readOnlyHint"], true);
        assert_eq!(hints("start_run")["idempotentHint"], false);
    }

    /// Output captured in memory.
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Capture {
        /// The lines written since the last call.
        fn lines(&self) -> Vec<String> {
            let bytes = std::mem::take(&mut *lock(&self.0));
            String::from_utf8(bytes)
                .expect("UTF-8 output")
                .lines()
                .map(str::to_owned)
                .collect()
        }

        /// Waits up to 10 s for a line.
        fn next(&self) -> Value {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let mut all = lock(&self.0);
                if let Some(end) = all.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = all.drain(..=end).collect();
                    return serde_json::from_slice(&line).expect("a JSON line");
                }
                drop(all);
                assert!(Instant::now() < deadline, "no output");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    fn server_with(read_only: bool) -> (Arc<Server>, Capture) {
        let out = Capture::default();
        let client = Client::new("http://127.0.0.1:1", None, None).expect("client");
        let s = Server::new(client, read_only, None, Box::new(out.clone()));
        (s, out)
    }

    fn server() -> (Arc<Server>, Capture) {
        server_with(false)
    }

    /// Sends a line; returns the messages answered at once.
    fn exchange(s: &Arc<Server>, out: &Capture, line: &str) -> Vec<Value> {
        s.handle_line(line.as_bytes());
        out.lines()
            .iter()
            .map(|l| serde_json::from_str(l).expect("JSON"))
            .collect()
    }

    /// Sends a request answered at once; returns the response.
    fn ask(s: &Arc<Server>, out: &Capture, msg: Value) -> Value {
        let mut answers = exchange(s, out, &msg.to_string());
        assert_eq!(answers.len(), 1, "{msg} -> {answers:?}");
        answers.remove(0)
    }

    #[test]
    fn protocol_basics() {
        let (s, out) = server();
        let r = ask(
            &s,
            &out,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}),
        );
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(r["result"]["serverInfo"]["name"], "chibitempo");
        let r = ask(
            &s,
            &out,
            json!({"jsonrpc": "2.0", "id": 2, "method": "initialize", "params": {"protocolVersion": "1999-01-01"}}),
        );
        assert_eq!(r["result"]["protocolVersion"], PROTOCOL_VERSIONS[0]);
        let none = exchange(
            &s,
            &out,
            r#"{"jsonrpc": "2.0", "method": "notifications/initialized"}"#,
        );
        assert!(none.is_empty());
        let r = ask(
            &s,
            &out,
            json!({"jsonrpc": "2.0", "id": "p", "method": "ping"}),
        );
        assert_eq!(r, json!({"jsonrpc": "2.0", "id": "p", "result": {}}));
        let r = ask(
            &s,
            &out,
            json!({"jsonrpc": "2.0", "id": 3, "method": "resources/list"}),
        );
        assert_eq!(r["error"]["code"], -32601);
        let r = ask(
            &s,
            &out,
            json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "nope"}}),
        );
        assert_eq!(r["error"]["code"], -32602);
        // The unknown tool error lists the tools.
        assert!(
            r["error"]["message"]
                .as_str()
                .unwrap()
                .contains("available tools: list_runs, get_run"),
            "{r}"
        );
    }

    #[test]
    fn envelopes_are_validated() {
        let (s, out) = server();
        // (message, expected error code, expected id) of invalid messages.
        let cases: &[(&str, i64, Value)] = &[
            (
                r#"{"jsonrpc":"2.0","method":1,"params":"bar"}"#,
                -32600,
                Value::Null,
            ),
            ("{}", -32600, Value::Null),
            (r#"{"foo":"bar"}"#, -32600, Value::Null),
            ("5", -32600, Value::Null),
            (r#""not an object""#, -32600, Value::Null),
            (r#"{"id":15,"method":"ping"}"#, -32600, json!(15)),
            (
                r#"{"jsonrpc":"1.0","id":8,"method":"ping"}"#,
                -32600,
                json!(8),
            ),
            (
                r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
                -32600,
                Value::Null,
            ),
            (
                r#"{"jsonrpc":"2.0","id":{"a":1},"method":"ping"}"#,
                -32600,
                Value::Null,
            ),
            (
                r#"{"jsonrpc":"2.0","id":[1],"method":"ping"}"#,
                -32600,
                Value::Null,
            ),
            (
                r#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#,
                -32600,
                Value::Null,
            ),
            (
                r#"{"jsonrpc":"2.0","id":true,"method":"ping"}"#,
                -32600,
                Value::Null,
            ),
            (
                r#"{"jsonrpc":"2.0","id":9,"id":10,"method":"ping"}"#,
                -32600,
                Value::Null,
            ),
            (r#"{"jsonrpc":"2.0","id":9}"#, -32600, json!(9)),
            (
                r#"{"jsonrpc":"2.0","id":11,"method":"ping","params":[1]}"#,
                -32602,
                json!(11),
            ),
            (
                r#"{"jsonrpc":"2.0","id":12,"method":"initialize"}"#,
                -32602,
                json!(12),
            ),
            (
                r#"{"jsonrpc":"2.0","id":13,"method":"initialize","params":{"protocolVersion":5}}"#,
                -32602,
                json!(13),
            ),
            ("{nope", -32700, Value::Null),
        ];
        for (line, code, id) in cases {
            let answers = exchange(&s, &out, line);
            assert_eq!(answers.len(), 1, "{line}: {answers:?}");
            let r = &answers[0];
            assert_eq!(r["jsonrpc"], "2.0", "{line}: {r}");
            assert_eq!(r["error"]["code"], *code, "{line}: {r}");
            assert_eq!(r["id"], *id, "{line}: {r}");
        }
        // Responses (to requests this server never sends) are not answered.
        for line in [
            r#"{"jsonrpc":"2.0","id":999,"result":{}}"#,
            r#"{"jsonrpc":"2.0","id":"r","error":{"code":1,"message":"x"}}"#,
            r#"{"jsonrpc":"2.0","id":7,"result":null}"#,
        ] {
            assert!(exchange(&s, &out, line).is_empty(), "{line}");
        }
        // Notifications are not answered, even unknown ones.
        assert!(
            exchange(
                &s,
                &out,
                r#"{"jsonrpc":"2.0","method":"notifications/whatever"}"#
            )
            .is_empty()
        );
        // Integral ids: exactly as sent, also beyond 64 bits.
        s.handle_line(br#"{"jsonrpc":"2.0","id":18446744073709551616,"method":"ping"}"#);
        assert_eq!(
            out.lines(),
            [r#"{"jsonrpc":"2.0","id":18446744073709551616,"result":{}}"#]
        );
        s.handle_line(br#"{"jsonrpc":"2.0","id":-3,"method":"ping"}"#);
        assert_eq!(out.lines(), [r#"{"jsonrpc":"2.0","id":-3,"result":{}}"#]);
        s.handle_line(br#"{"jsonrpc":"2.0","id":2.0,"method":"ping"}"#);
        assert_eq!(out.lines(), [r#"{"jsonrpc":"2.0","id":2.0,"result":{}}"#]);
        s.handle_line(br#"{"jsonrpc":"2.0","id":"aA","method":"ping"}"#);
        assert_eq!(out.lines(), [r#"{"jsonrpc":"2.0","id":"aA","result":{}}"#]);
        // Blank lines are skipped; a line that is not UTF-8 is a parse error
        // and the server carries on.
        assert!(exchange(&s, &out, "  \r").is_empty());
        s.handle_line(b"{\"jsonrpc\":\"2.0\",\"id\":24,\"method\":\"ping\",\"params\":{\"x\":\"\xff\xfe\"}}\n");
        let r: Value = serde_json::from_str(&out.lines()[0]).unwrap();
        assert_eq!(
            (r["error"]["code"].as_i64(), r["id"].is_null()),
            (Some(-32700), true),
            "{r}"
        );
        s.handle_line(b"\xff\xfe garbage\n");
        assert_eq!(
            serde_json::from_str::<Value>(&out.lines()[0]).unwrap()["error"]["code"],
            -32700
        );
        let r = ask(
            &s,
            &out,
            json!({"jsonrpc": "2.0", "id": 25, "method": "ping"}),
        );
        assert_eq!(r["result"], json!({}));
    }

    #[test]
    fn tools_call_params_are_validated() {
        let (s, out) = server();
        let call = |params: Value| {
            ask(
                &s,
                &out,
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params}),
            )
        };
        for params in [
            json!({"arguments": {}}),
            json!({"name": 5, "arguments": {}}),
        ] {
            let r = call(params);
            assert_eq!(r["error"]["code"], -32602);
            assert!(
                r["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("params.name is required and must be a string"),
                "{r}"
            );
        }
        for arguments in [json!([]), json!(5), json!("x")] {
            let r = call(json!({"name": "get_stats", "arguments": arguments}));
            assert_eq!(r["error"]["code"], -32602, "{r}");
            assert!(
                r["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("params.arguments must be an object")
            );
        }
        let r = ask(
            &s,
            &out,
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call"}),
        );
        assert_eq!(r["error"]["code"], -32602);
        assert!(lock(&s.calls).by_id.is_empty());
    }

    #[test]
    fn bad_arguments_are_tool_errors() {
        let (s, out) = server();
        s.handle_line(
            json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call",
                   "params": {"name": "get_run", "arguments": {"run_id": 7}}})
            .to_string()
            .as_bytes(),
        );
        let r = out.next();
        assert_eq!(r["id"], 5);
        assert_eq!(r["result"]["isError"], true);
        assert_eq!(r["result"]["structuredContent"]["error"]["code"], "usage");
        s.handle_line(
            json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call",
                   "params": {"name": "get_stats", "arguments": {"bogus": 1}}})
            .to_string()
            .as_bytes(),
        );
        let r = out.next();
        assert_eq!(r["result"]["isError"], true);
        assert!(
            r["result"]["structuredContent"]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("bogus")
        );
        // Out-of-range waits are refused before anything is started.
        for (tool, args) in [
            ("wait_runs", json!({"run_ids": ["x"], "timeout": "2h"})),
            ("wait_runs", json!({"run_ids": ["x"], "timeout": "2d"})),
            (
                "start_run",
                json!({"workflow": "w", "wait": true, "wait_timeout": "61m"}),
            ),
        ] {
            s.handle_line(
                json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
                       "params": {"name": tool, "arguments": args}})
                .to_string()
                .as_bytes(),
            );
            let r = out.next();
            let message = r["result"]["structuredContent"]["error"]["message"]
                .as_str()
                .unwrap()
                .to_owned();
            assert!(message.contains("0s to 1h"), "{tool}: {message}");
        }
    }

    /// Integers may be written as `3.0`; durations are strings with a unit:
    /// a number (also `60.0`) is refused like `"60"`, except 0.
    #[test]
    fn integers_accept_integral_numbers_and_durations_need_units() {
        let map = json!({"limit": 3.0, "big": 300.0, "frac": 1.5, "t": 300.0, "n": 60,
                         "neg": -1.0, "s": "2m", "zero": 0});
        let a = ToolArgs {
            map: map.as_object().unwrap(),
        };
        assert_eq!(a.integer("limit").unwrap(), Some(3));
        assert_eq!(a.integer("big").unwrap(), Some(300));
        assert!(a.integer("frac").is_err());
        for bare in ["t", "n"] {
            let err = a.duration(bare).unwrap_err();
            assert!(err.message.contains("has no unit; write e.g."), "{err}");
        }
        assert!(
            a.duration("n")
                .unwrap_err()
                .message
                .contains("60s, 60ms or 60m")
        );
        assert_eq!(a.duration("zero").unwrap(), Some(Duration::ZERO));
        assert_eq!(a.duration("s").unwrap(), Some(Duration::from_secs(120)));
        assert!(a.duration("frac").is_err());
        assert!(a.duration("neg").is_err());
        assert_eq!(a.wait_timeout("missing").unwrap(), DEFAULT_WAIT);
        let map = json!({"t": "1h", "u": "3601s", "z": "0s", "y": "1y", "bare": "30"});
        let a = ToolArgs {
            map: map.as_object().unwrap(),
        };
        assert_eq!(a.wait_timeout("t").unwrap(), MAX_WAIT);
        assert_eq!(a.wait_timeout("z").unwrap(), Duration::ZERO);
        let err = a.wait_timeout("u").unwrap_err();
        assert!(err.message.contains("allowed range is 0s to 1h"), "{err}");
        // Duration strings are strict, as in the CLI: known units only.
        let err = a.duration("y").unwrap_err();
        assert!(err.message.contains("ms, s, m, h or d"), "{err}");
        let err = a.duration("bare").unwrap_err();
        assert!(err.message.contains("no unit"), "{err}");
    }

    #[test]
    fn batches_follow_the_negotiated_version() {
        let (s, out) = server();
        let batch = r#"[{"jsonrpc":"2.0","id":"a","method":"ping"},
                        {"jsonrpc":"2.0","method":"notifications/initialized"},
                        {"jsonrpc":"2.0","id":"b","method":"initialize","params":{"protocolVersion":"2025-03-26"}},
                        {"jsonrpc":"2.0","id":"c","result":{}},
                        {"jsonrpc":"2.0","id":"d","method":"tools/call","params":{"name":"get_run","arguments":{}}}]"#
            .replace('\n', " ");
        // Before initialize (and with 2025-03-26): one array with a response
        // per request, the tool call's included.
        s.handle_line(batch.as_bytes());
        let r = out.next();
        let items = r.as_array().expect("an array");
        let ids: Vec<&Value> = items.iter().map(|i| &i["id"]).collect();
        assert_eq!(ids, [&json!("a"), &json!("b"), &json!("d")], "{r}");
        assert_eq!(items[1]["error"]["code"], -32600, "initialize in a batch");
        assert_eq!(items[2]["result"]["isError"], true);
        assert_eq!(
            exchange(&s, &out, "[]")[0]["error"]["code"],
            -32600,
            "empty batch"
        );
        // A batch of notifications only: no answer.
        assert!(
            exchange(
                &s,
                &out,
                r#"[{"jsonrpc":"2.0","method":"notifications/initialized"}]"#
            )
            .is_empty()
        );
        ask(
            &s,
            &out,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}),
        );
        s.handle_line(batch.as_bytes());
        assert!(out.next().is_array());
        // 2025-06-18 removed batches: one error for the whole batch.
        for version in ["2025-06-18", "2025-11-25"] {
            ask(
                &s,
                &out,
                json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": version}}),
            );
            let r = exchange(&s, &out, &batch);
            assert_eq!(r.len(), 1);
            assert_eq!(r[0]["error"]["code"], -32600, "{version}");
            assert!(r[0]["id"].is_null());
            assert!(r[0]["error"]["message"].as_str().unwrap().contains(version));
        }
        assert!(lock(&s.calls).by_id.is_empty());
    }

    #[test]
    fn read_only_mode_tailors_instructions_and_errors() {
        let (s, out) = server_with(true);
        let init = ask(
            &s,
            &out,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25"}}),
        );
        let listed = ask(
            &s,
            &out,
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        );
        let listed = listed["result"]["tools"].to_string();
        let text = init["result"]["instructions"].as_str().unwrap();
        assert!(text.contains("read-only"), "{text}");
        for hidden in &s.hidden {
            assert!(!text.contains(hidden), "{hidden} in {text}");
            assert!(!listed.contains(hidden), "{hidden} in the read-only tools");
        }
        assert!(s.hidden.contains(&"start_run") && s.hidden.contains(&"cancel_run"));
        let r = ask(
            &s,
            &out,
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "start_run", "arguments": {"workflow": "w"}}}),
        );
        assert_eq!(r["error"]["code"], -32602);
        let message = r["error"]["message"].as_str().unwrap();
        assert!(
            message
                .starts_with("start_run is not available: the server was started with --read-only"),
            "{message}"
        );
        // The full server's instructions mention the write tools.
        assert!(instructions(false).contains("retry_run"));
    }

    #[test]
    fn cancelling_unknown_ids_stores_nothing() {
        let (s, out) = server();
        for i in 0..1000 {
            let line = json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                              "params": {"requestId": format!("{i:01000}"), "reason": "x"}});
            assert!(exchange(&s, &out, &line.to_string()).is_empty());
        }
        for params in [json!({}), json!({"requestId": null}), json!(5)] {
            let line =
                json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": params});
            assert!(exchange(&s, &out, &line.to_string()).is_empty());
        }
        assert!(lock(&s.calls).by_id.is_empty());
    }

    /// A call "in progress" with no thread behind it.
    fn fake_call() -> Arc<Call> {
        Arc::new(Call {
            cancel: Arc::new(AtomicBool::new(false)),
            progress_token: None,
            reply: Mutex::new(None),
            detached: AtomicBool::new(false),
        })
    }

    /// Fills the slots with calls that are "running" (no threads); returns
    /// their cancel flags.
    fn fill_slots(s: &Server) -> Vec<Arc<AtomicBool>> {
        let mut calls = lock(&s.calls);
        let mut flags = Vec::new();
        for i in 0..MAX_CALLS {
            let call = fake_call();
            flags.push(Arc::clone(&call.cancel));
            calls.by_id.insert(format!("\"slot{i}\""), call);
        }
        calls.running = MAX_CALLS;
        flags
    }

    #[test]
    fn calls_beyond_the_slots_wait_in_a_bounded_queue() {
        let (s, out) = server();
        let flags = fill_slots(&s);
        let get_stats = |id: Value| {
            json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "get_stats"}})
                .to_string()
        };
        // Queued, not answered, not refused; ping is still answered at once.
        assert!(exchange(&s, &out, &get_stats(json!(9))).is_empty());
        assert_eq!(lock(&s.calls).queue.len(), 1);
        let r = ask(
            &s,
            &out,
            json!({"jsonrpc": "2.0", "id": "p", "method": "ping"}),
        );
        assert_eq!(r["result"], json!({}));
        // A request reusing the id of a call in progress (running or queued)
        // is refused with id null, which cannot be mistaken for the call's.
        for id in [json!("slot3"), json!(9)] {
            let r = ask(&s, &out, serde_json::from_str(&get_stats(id)).unwrap());
            assert_eq!(r["error"]["code"], -32600, "{r}");
            assert!(r["id"].is_null(), "{r}");
            assert!(
                r["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("already used")
            );
        }
        // Up to MAX_QUEUED wait; the next is busy (retryable).
        {
            let mut calls = lock(&s.calls);
            for i in 1..MAX_QUEUED {
                // Invalid arguments: each fails at once when it runs.
                let call = fake_call();
                calls.by_id.insert(format!("\"fq{i}\""), Arc::clone(&call));
                calls.queue.push_back(Queued {
                    key: format!("\"fq{i}\""),
                    tool: s.tools.iter().position(|t| t.name == "get_run").unwrap(),
                    args: Map::new(),
                    call,
                });
            }
        }
        let r = ask(
            &s,
            &out,
            serde_json::from_str(&get_stats(json!(10))).unwrap(),
        );
        assert_eq!(r["id"], 10);
        let error = &r["result"]["structuredContent"]["error"];
        assert_eq!(error["code"], "busy", "{r}");
        assert_eq!(error["retryable"], true);
        // A cancelled queued call leaves the queue and never runs.
        exchange(
            &s,
            &out,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":9}}"#,
        );
        {
            let calls = lock(&s.calls);
            assert_eq!(calls.queue.len(), MAX_QUEUED - 1);
            assert!(!calls.by_id.contains_key("9"));
            assert_eq!(calls.running, MAX_CALLS);
        }
        // Cancelling a running call gives its slot back at once (its thread
        // may still be blocked in a request): the queued calls take it.
        exchange(
            &s,
            &out,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"slot3"}}"#,
        );
        assert!(flags[3].load(Ordering::SeqCst));
        assert!(!flags[2].load(Ordering::SeqCst));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let calls = lock(&s.calls);
            if calls.queue.is_empty() && calls.running == MAX_CALLS - 1 {
                assert_eq!(calls.detached, 1);
                break;
            }
            drop(calls);
            assert!(Instant::now() < deadline, "the queue was not served");
            std::thread::sleep(Duration::from_millis(10));
        }
        // Nothing was answered for the cancelled calls (the queued fakes
        // have nowhere to answer).
        assert!(out.lines().is_empty());
        // Shutting down gives up on calls that do not end, cancels them and
        // stops all output.
        let started = Instant::now();
        s.shut_down(Duration::from_millis(200));
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert!(flags.iter().all(|f| f.load(Ordering::SeqCst)));
        s.send(r#"{"late":true}"#);
        assert!(out.lines().is_empty());
    }

    /// The slots given back by cancelled calls whose threads are still
    /// finishing are bounded: beyond that, a cancelled call keeps its slot.
    #[test]
    fn detached_threads_are_bounded() {
        let (s, out) = server();
        let flags = fill_slots(&s);
        lock(&s.calls).detached = MAX_DETACHED;
        exchange(
            &s,
            &out,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"slot0"}}"#,
        );
        assert!(flags[0].load(Ordering::SeqCst));
        let calls = lock(&s.calls);
        assert_eq!((calls.running, calls.detached), (MAX_CALLS, MAX_DETACHED));
        assert!(!calls.by_id.contains_key("\"slot0\""));
    }

    #[test]
    fn short_call_timeouts_keep_most_of_their_time_for_waits() {
        assert_eq!(deadline_margin(None), DEADLINE_MARGIN);
        assert_eq!(
            deadline_margin(Some(Duration::from_secs(30))),
            DEADLINE_MARGIN
        );
        assert_eq!(
            deadline_margin(Some(Duration::from_millis(400))),
            Duration::from_millis(100)
        );
        assert_eq!(
            deadline_margin(Some(Duration::from_millis(1))),
            Duration::from_micros(250)
        );
    }

    #[test]
    fn shutting_down_does_not_hang_on_a_blocked_write() {
        /// Output to a client that stopped reading: writes block until
        /// released.
        struct Stuck(std::sync::mpsc::Receiver<()>);
        impl Write for Stuck {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let _ = self.0.recv();
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (release, stuck) = std::sync::mpsc::channel();
        let client = Client::new("http://127.0.0.1:1", None, None).expect("client");
        let s = Server::new(client, false, None, Box::new(Stuck(stuck)));
        let writer = {
            let s = Arc::clone(&s);
            std::thread::spawn(move || s.send(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#))
        };
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        s.shut_down(Duration::ZERO);
        assert!(started.elapsed() < Duration::from_secs(3));
        drop(release);
        writer.join().expect("writer");
    }

    #[test]
    fn summaries_leave_out_input_and_stack() {
        let mut run = json!({
            "id": "r", "status": "failed", "input": {"big": 1},
            "error": {"name": "Error", "message": "boom", "stack": "at x", "data": 1},
            "output": null,
        });
        strip_run(&mut run);
        assert_eq!(
            run.to_string(),
            r#"{"id":"r","status":"failed","error":{"name":"Error","message":"boom","data":1},"output":null}"#
        );
        // The SDK wraps a step's error (with its stack) in the run's error.
        let mut run = json!({
            "id": "r", "status": "failed", "metadata": {"stack": "kept"},
            "error": {"name": "StepFailedError", "message": "step failed", "data": {
                "step_key": "parse", "attempts": 2,
                "error": {"name": "Error", "message": "bad row", "stack": "Error: bad row\n    at x"},
                "causes": [{"stack": "at y", "n": 1}],
            }},
        });
        strip_run(&mut run);
        assert_eq!(
            run["error"],
            json!({"name": "StepFailedError", "message": "step failed", "data": {
                "step_key": "parse", "attempts": 2,
                "error": {"name": "Error", "message": "bad row"},
                "causes": [{"n": 1}],
            }})
        );
        assert_eq!(run["metadata"]["stack"], "kept");
    }
}
