//! `chibitempo mcp`: a Model Context Protocol server over stdio, so that AI
//! agents can operate a chibitempo server through tools.
//!
//! * Transport: newline-delimited JSON-RPC 2.0 on stdin / stdout (one
//!   message per line); diagnostics go to stderr.
//! * Methods: `initialize`, `ping`, `tools/list`, `tools/call`; the
//!   notifications `notifications/initialized` and `notifications/cancelled`
//!   (a cancelled call's response is not sent). Batches (JSON arrays) of the
//!   2025-03-26 revision are accepted.
//! * Tools reuse the CLI's operations ([`crate::cli::ops`]) and return the
//!   API's JSON as `structuredContent` (plus the same JSON as text). Failures
//!   are tool results with `isError: true` and `{"error": {...}}` as in the
//!   CLI; an unknown tool is a JSON-RPC error (-32602).
//! * `tools/call` runs on its own thread, so a long wait does not block
//!   `ping` or other calls.

use std::collections::HashSet;
use std::io::{BufRead as _, Write as _};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::cli::client::Client;
use crate::cli::error::{CliError, CliResult};
use crate::cli::input::{self, RawJson};
use crate::cli::ops::{self, RunFilter, ScheduleSpec, StartRun};

/// Protocol revisions this server speaks, newest first.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "\
chibitempo is a durable execution engine: a run is one execution of a named workflow \
(job type) that workers execute step by step, resuming from the last completed step after \
crashes. Run statuses: pending, running, suspended (sleeping / waiting for a signal or child \
run) are unfinished; completed, failed, cancelled are final (failed and cancelled runs can be \
resumed with retry_run). Start runs with an idempotency_key whenever a retry must not start \
a second run. Use wait_runs (or start_run with wait=true) instead of polling get_run. \
Durations are strings like \"30s\", \"5m\", \"1h30m\" or integer milliseconds; timestamps are \
RFC 3339. Every result is the chibitempo HTTP API's JSON.";

/// Default and largest waits of `start_run` / `wait_runs`.
const DEFAULT_WAIT: Duration = Duration::from_secs(30);
const MAX_WAIT: Duration = Duration::from_secs(3600);

type Handler = fn(&Client, &ToolArgs) -> CliResult<Value>;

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

fn duration(what: &str) -> Value {
    json!({
        "type": ["string", "integer"], "minimum": 0,
        "description": format!("{what} A duration string such as \"30s\", \"5m\" or \"1h30m\", or integer milliseconds."),
    })
}

fn any_json(what: &str) -> Value {
    json!({ "description": format!("{what} Any JSON value.") })
}

fn status_enum() -> Value {
    json!({
        "type": "string",
        "enum": ["pending", "running", "suspended", "completed", "failed", "cancelled"],
        "description": "Only runs in this status.",
    })
}

// ----- tools -------------------------------------------------------------------

fn tools() -> Vec<Tool> {
    vec![
        Tool {
            name: "list_runs",
            title: "List runs",
            description: "List runs, newest first, optionally filtered (filters combine with AND). \
                Returns {items, next_cursor}: items are run summaries without input/output; pass \
                next_cursor as cursor to get the next page (null when there are no more).",
            properties: json!({
                "status": status_enum(),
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
            handler: |c, a| {
                let filter = RunFilter {
                    status: a.string("status")?,
                    workflow: a.string("workflow")?,
                    queue: a.string("queue")?,
                    schedule_id: a.string("schedule_id")?,
                    parent_run_id: a.string("parent_run_id")?,
                };
                let limit = a.integer("limit")?.unwrap_or(50);
                if !(1..=500).contains(&limit) {
                    return Err(CliError::usage("limit: must be between 1 and 500"));
                }
                ops::list_runs(c, &filter, limit as usize, a.string("cursor")?.as_deref())
            },
        },
        Tool {
            name: "get_run",
            title: "Get a run",
            description: "Get one run: status, attempt, timestamps, error, input and output. \
                With summary=true, input and output are left out (use it for large payloads).",
            properties: json!({
                "run_id": run_id(),
                "summary": { "type": "boolean", "default": false, "description": "Leave out input and output." },
            }),
            required: &["run_id"],
            read_only: true,
            destructive: false,
            idempotent: true,
            handler: |c, a| {
                let id = a.required("run_id")?;
                if a.boolean("summary")?.unwrap_or(false) {
                    ops::get_run_summary(c, &id)
                } else {
                    ops::get_run(c, &id)
                }
            },
        },
        Tool {
            name: "start_run",
            title: "Start a run",
            description: "Start a run of a workflow. Returns {run, created, dashboard_url}. With \
                idempotency_key, starting again with the same key returns the existing run \
                (created=false) instead of a second one, so retrying is safe; always pass one when \
                a duplicate would do harm. With wait=true, waits up to wait_timeout (default 30s) \
                and returns the run in its final state (check run.status: completed, failed or \
                cancelled); if it is still pending, running or suspended, the wait ended first and \
                the run keeps going.",
            properties: json!({
                "workflow": name("Workflow (job type) to run."),
                "input": any_json("Input of the run."),
                "queue": name("Queue to dispatch the run on (default: default)."),
                "idempotency_key": { "type": "string", "minLength": 1, "maxLength": 512, "description": "De-duplication key, unique across all runs." },
                "delay": duration("Do not start before this delay has passed."),
                "start_at": { "type": "string", "format": "date-time", "description": "Do not start before this time (RFC 3339). Not together with delay." },
                "timeout": duration("Fail the run (RunTimedOut) unless it finishes within this long of its start."),
                "metadata": any_json("Metadata stored with the run."),
                "wait": { "type": "boolean", "default": false, "description": "Wait for the run to finish." },
                "wait_timeout": duration("With wait: how long to wait at most (default 30s, at most 1h)."),
            }),
            required: &["workflow"],
            read_only: false,
            destructive: false,
            idempotent: false,
            handler: |c, a| {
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
                let mut v = ops::start_run(c, &req)?;
                if a.boolean("wait")?.unwrap_or(false) {
                    let timeout = a
                        .duration("wait_timeout")?
                        .unwrap_or(DEFAULT_WAIT)
                        .min(MAX_WAIT);
                    let id = v["run"]["id"].as_str().unwrap_or_default().to_owned();
                    let w = ops::wait_runs(c, &[id], Some(timeout))?;
                    if let Some(run) = w.runs.into_iter().next() {
                        v["run"] = run;
                    }
                }
                Ok(v)
            },
        },
        Tool {
            name: "wait_runs",
            title: "Wait for runs",
            description: "Wait until the given runs finish (completed, failed or cancelled), at \
                most timeout (default 30s, at most 1h). Returns {runs, missing, pending}: finished \
                runs with their output or error, ids that do not exist, and ids still unfinished \
                when the wait ended (call again to keep waiting). Prefer this to polling get_run.",
            properties: json!({
                "run_ids": {
                    "type": "array", "items": { "type": "string", "minLength": 1, "maxLength": 128 },
                    "minItems": 1, "maxItems": 1000, "description": "Runs to wait for.",
                },
                "timeout": duration("How long to wait at most (default 30s, at most 1h)."),
            }),
            required: &["run_ids"],
            read_only: true,
            destructive: false,
            idempotent: true,
            handler: |c, a| {
                let ids = a.strings("run_ids")?;
                let timeout = a.duration("timeout")?.unwrap_or(DEFAULT_WAIT).min(MAX_WAIT);
                Ok(ops::wait_runs(c, &ids, Some(timeout))?.to_json())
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
            handler: |c, a| {
                ops::cancel_run(c, &a.required("run_id")?, a.string("reason")?.as_deref())
            },
        },
        Tool {
            name: "retry_run",
            title: "Retry a run",
            description: "Resume a failed or cancelled run from its last completed step: steps \
                that failed run again, completed steps are kept (not re-executed). Only failed or \
                cancelled runs (error invalid_state otherwise); child runs are retried through \
                their parent. Returns the re-queued run.",
            properties: json!({ "run_id": run_id() }),
            required: &["run_id"],
            read_only: false,
            destructive: false,
            idempotent: false,
            handler: |c, a| ops::retry_run(c, &a.required("run_id")?),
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
            handler: |c, a| ops::delete_run(c, &a.required("run_id")?),
        },
        Tool {
            name: "send_signal",
            title: "Send a signal",
            description: "Send a signal (a named event with an optional JSON payload) to an \
                unfinished run. It is delivered at once if the run waits for this signal name, \
                otherwise buffered until it does. With idempotency_key, sending again is ignored \
                (duplicate=true). Returns {signal_id, delivered_to_step, duplicate}.",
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
            handler: |c, a| {
                ops::send_signal(
                    c,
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
                later, in resolution order. Returns {items}.",
            properties: json!({
                "run_id": run_id(),
                "after_seq": { "type": "integer", "minimum": 0, "description": "Only steps with a greater seq." },
            }),
            required: &["run_id"],
            read_only: true,
            destructive: false,
            idempotent: true,
            handler: |c, a| ops::list_steps(c, &a.required("run_id")?, a.integer("after_seq")?),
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
            handler: |c, a| {
                let limit = a.integer("limit")?;
                if limit.is_some_and(|l| !(1..=1000).contains(&l)) {
                    return Err(CliError::usage("limit: must be between 1 and 1000"));
                }
                ops::list_events(
                    c,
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
            handler: |c, _| ops::list_schedules(c),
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
            handler: |c, a| ops::get_schedule(c, &a.required("schedule_id")?),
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
                "paused": { "type": "boolean", "description": "Create or keep the schedule paused." },
            }),
            required: &["schedule_id", "cron", "workflow"],
            read_only: false,
            destructive: true,
            idempotent: true,
            handler: |c, a| {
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
                    ops::upsert_schedule(c, &a.required("schedule_id")?, &spec)?;
                Ok(json!({ "schedule": schedule, "created": created }))
            },
        },
        Tool {
            name: "pause_schedule",
            title: "Pause a schedule",
            description: "Pause a schedule: it stops firing until resumed. Returns the schedule.",
            properties: json!({ "schedule_id": schedule_id() }),
            required: &["schedule_id"],
            read_only: false,
            destructive: false,
            idempotent: true,
            handler: |c, a| ops::pause_schedule(c, &a.required("schedule_id")?),
        },
        Tool {
            name: "resume_schedule",
            title: "Resume a schedule",
            description: "Resume a paused schedule. Occurrences missed while paused are not caught \
                up. Returns the schedule.",
            properties: json!({ "schedule_id": schedule_id() }),
            required: &["schedule_id"],
            read_only: false,
            destructive: false,
            idempotent: true,
            handler: |c, a| ops::resume_schedule(c, &a.required("schedule_id")?),
        },
        Tool {
            name: "trigger_schedule",
            title: "Trigger a schedule now",
            description: "Start a run from a schedule's definition right now, whatever its cron \
                expression, paused state or overlap policy. Returns {run, created, dashboard_url}.",
            properties: json!({ "schedule_id": schedule_id() }),
            required: &["schedule_id"],
            read_only: false,
            destructive: false,
            idempotent: false,
            handler: |c, a| ops::trigger_schedule(c, &a.required("schedule_id")?),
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
            handler: |c, a| ops::delete_schedule(c, &a.required("schedule_id")?),
        },
        Tool {
            name: "list_workers",
            title: "List workers",
            description: "List the workers seen in the last few minutes: id, queue, workflows they \
                execute, active leases. No workers for a workflow means its runs stay pending. \
                Returns {items}.",
            properties: json!({}),
            required: &[],
            read_only: true,
            destructive: false,
            idempotent: true,
            handler: |c, _| ops::list_workers(c),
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
            handler: |c, _| ops::get_stats(c),
        },
    ]
}

/// The arguments of a tool call.
struct ToolArgs<'a> {
    map: &'a Map<String, Value>,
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
            Some(v) => v
                .as_i64()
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

    /// Any JSON value; an explicit `null` is sent as `null`.
    fn raw(&self, key: &str) -> CliResult<Option<RawJson>> {
        match self.map.get(key) {
            None => Ok(None),
            Some(v) => serde_json::value::to_raw_value(v)
                .map(Some)
                .map_err(|e| CliError::usage(format!("{key}: {e}"))),
        }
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

/// The server state shared by the request threads.
struct Server {
    client: Client,
    tools: Vec<Tool>,
    stdout: Mutex<std::io::Stdout>,
    /// Ids of `tools/call` requests in flight that the client cancelled.
    cancelled: Mutex<HashSet<String>>,
}

impl Server {
    fn send(&self, msg: &Value) {
        let mut line = serde_json::to_string(msg).expect("serialize JSON-RPC message");
        line.push('\n');
        let mut out = self.stdout.lock().expect("stdout lock");
        if out
            .write_all(line.as_bytes())
            .and_then(|()| out.flush())
            .is_err()
        {
            // The client is gone.
            std::process::exit(0);
        }
    }

    fn tool(&self, name: &str) -> Option<&Tool> {
        self.tools.iter().find(|t| t.name == name)
    }

    /// Handles one message; returns the response for requests handled on
    /// this thread (`None` for notifications and calls run elsewhere).
    fn handle(self: &Arc<Self>, msg: Value, inline: bool) -> Option<Value> {
        let Some(obj) = msg.as_object() else {
            return Some(error_response(
                Value::Null,
                -32600,
                "invalid request: not an object",
            ));
        };
        let id = obj.get("id").cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            // A response to a request of ours (we send none) or garbage.
            return id.map(|id| error_response(id, -32600, "invalid request: no method"));
        };
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = id else {
            if method == "notifications/cancelled"
                && let Some(req) = params.get("requestId")
            {
                self.cancelled.lock().expect("lock").insert(req.to_string());
            }
            return None; // notifications/initialized and others need no answer
        };
        let result = match method {
            "initialize" => Ok(self.initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({
                "tools": self.tools.iter().map(Tool::to_json).collect::<Vec<_>>(),
            })),
            "tools/call" => {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if self.tool(name).is_none() {
                    return Some(error_response(
                        id,
                        -32602,
                        &format!("unknown tool: {name:?}"),
                    ));
                }
                if inline {
                    Ok(self.call(&params))
                } else {
                    let server = Arc::clone(self);
                    std::thread::spawn(move || {
                        let result = server.call(&params);
                        let cancelled = server
                            .cancelled
                            .lock()
                            .expect("lock")
                            .remove(&id.to_string());
                        if !cancelled {
                            server.send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
                        }
                    });
                    return None;
                }
            }
            other => Err((-32601, format!("method not found: {other}"))),
        };
        Some(match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, message)) => error_response(id, code, &message),
        })
    }

    fn initialize(&self, params: &Value) -> Value {
        let requested = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let version = if PROTOCOL_VERSIONS.contains(&requested) {
            requested
        } else {
            PROTOCOL_VERSIONS[0]
        };
        json!({
            "protocolVersion": version,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": {
                "name": "chibitempo",
                "title": "chibitempo",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "instructions": INSTRUCTIONS,
        })
    }

    /// Runs a tool: the result, with `isError` for failures.
    fn call(&self, params: &Value) -> Value {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let empty = Map::new();
        let args = match params.get("arguments") {
            None | Some(Value::Null) => Ok(&empty),
            Some(Value::Object(m)) => Ok(m),
            Some(_) => Err(CliError::usage("arguments must be an object")),
        };
        let tool = self.tool(name).expect("checked by the caller");
        let outcome = args.and_then(|map| {
            if let Some(unknown) = map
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
            (tool.handler)(&self.client, &ToolArgs { map })
        });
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
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// Serves MCP on stdin / stdout until stdin closes.
pub fn serve(client: Client, read_only: bool) -> CliResult<()> {
    let mut tools = tools();
    if read_only {
        tools.retain(|t| t.read_only);
    }
    let server = Arc::new(Server {
        client,
        tools,
        stdout: Mutex::new(std::io::stdout()),
        cancelled: Mutex::new(HashSet::new()),
    });
    eprintln!(
        "chibitempo mcp: serving {} tools for {} on stdio",
        server.tools.len(),
        server.client.base_url()
    );
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let line = line.map_err(|e| CliError::transport("io", format!("reading stdin: {e}")))?;
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                server.send(&error_response(
                    Value::Null,
                    -32700,
                    &format!("parse error: {e}"),
                ));
                continue;
            }
        };
        match msg {
            Value::Array(batch) => {
                if batch.is_empty() {
                    server.send(&error_response(
                        Value::Null,
                        -32600,
                        "invalid request: empty batch",
                    ));
                    continue;
                }
                let responses: Vec<Value> = batch
                    .into_iter()
                    .filter_map(|m| server.handle(m, true))
                    .collect();
                if !responses.is_empty() {
                    server.send(&Value::Array(responses));
                }
            }
            msg => {
                if let Some(resp) = server.handle(msg, false) {
                    server.send(&resp);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_have_schemas_and_hints() {
        let tools = tools();
        let mut names = HashSet::new();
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

    fn server() -> Arc<Server> {
        Arc::new(Server {
            client: Client::new("http://127.0.0.1:1", None, None).expect("client"),
            tools: tools(),
            stdout: Mutex::new(std::io::stdout()),
            cancelled: Mutex::new(HashSet::new()),
        })
    }

    #[test]
    fn protocol_basics() {
        let s = server();
        let r = s
            .handle(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}), true)
            .expect("response");
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(r["result"]["serverInfo"]["name"], "chibitempo");
        let r = s
            .handle(json!({"jsonrpc": "2.0", "id": 2, "method": "initialize", "params": {"protocolVersion": "1999-01-01"}}), true)
            .expect("response");
        assert_eq!(r["result"]["protocolVersion"], PROTOCOL_VERSIONS[0]);
        assert!(
            s.handle(
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                true
            )
            .is_none()
        );
        let r = s
            .handle(json!({"jsonrpc": "2.0", "id": "p", "method": "ping"}), true)
            .expect("pong");
        assert_eq!(r, json!({"jsonrpc": "2.0", "id": "p", "result": {}}));
        let r = s
            .handle(
                json!({"jsonrpc": "2.0", "id": 3, "method": "resources/list"}),
                true,
            )
            .expect("err");
        assert_eq!(r["error"]["code"], -32601);
        let r = s
            .handle(json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "nope"}}), true)
            .expect("err");
        assert_eq!(r["error"]["code"], -32602);
    }

    #[test]
    fn bad_arguments_are_tool_errors() {
        let s = server();
        let r = s
            .handle(
                json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call",
                       "params": {"name": "get_run", "arguments": {"run_id": 7}}}),
                true,
            )
            .expect("response");
        assert_eq!(r["result"]["isError"], true);
        assert_eq!(r["result"]["structuredContent"]["error"]["code"], "usage");
        let r = s
            .handle(
                json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call",
                       "params": {"name": "get_stats", "arguments": {"bogus": 1}}}),
                true,
            )
            .expect("response");
        assert_eq!(r["result"]["isError"], true);
        assert!(
            r["result"]["structuredContent"]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("bogus")
        );
    }
}
