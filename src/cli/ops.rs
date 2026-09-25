//! Operations on a chibitempo server, shared by the CLI commands and the MCP
//! server. Each returns the server's JSON unchanged, or a documented wrapper
//! (noted on the function) where the API has no body or several calls are
//! combined.

use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Map, Value, json};

use super::client::{Client, Request, Retry, encode, with_query};
use super::error::{CliError, CliResult, Exit};
use super::input::RawJson;

/// Most items `--all` and batch operations collect.
pub const LIST_CAP: usize = 10_000;
/// Largest page the API returns for runs.
const RUN_PAGE: usize = 500;
/// Largest page the API returns for events.
const EVENT_PAGE: usize = 1000;
/// Longest long-poll the server accepts.
pub const MAX_POLL: Duration = Duration::from_secs(60);
/// Most runs `trace` collects.
pub const TRACE_CAP: usize = 1000;

/// Run statuses after which nothing changes (unless the run is retried).
pub fn is_terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled")
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Runs
// ---------------------------------------------------------------------------

/// Filters of `GET /v1/runs` (combined with AND).
#[derive(Debug, Clone, Default)]
pub struct RunFilter {
    pub status: Option<String>,
    pub workflow: Option<String>,
    pub queue: Option<String>,
    pub schedule_id: Option<String>,
    pub parent_run_id: Option<String>,
}

impl RunFilter {
    pub fn is_empty(&self) -> bool {
        self.status.is_none()
            && self.workflow.is_none()
            && self.queue.is_none()
            && self.schedule_id.is_none()
            && self.parent_run_id.is_none()
    }

    fn path(&self, limit: usize, cursor: Option<&str>) -> String {
        with_query(
            "/v1/runs",
            &[
                ("status", self.status.clone()),
                ("workflow", self.workflow.clone()),
                ("queue", self.queue.clone()),
                ("schedule_id", self.schedule_id.clone()),
                ("parent_run_id", self.parent_run_id.clone()),
                ("limit", Some(limit.to_string())),
                ("cursor", cursor.map(str::to_owned)),
            ],
        )
    }
}

/// One page of runs, newest first: `{items, next_cursor}` as the API
/// returns it (`limit` 1-500).
pub fn list_runs(
    c: &Client,
    filter: &RunFilter,
    limit: usize,
    cursor: Option<&str>,
) -> CliResult<Value> {
    c.get(filter.path(limit.clamp(1, RUN_PAGE), cursor))
}

/// Up to `max` runs, following cursors: the runs and the cursor to continue
/// with (`None` when there are no more).
pub fn list_runs_upto(
    c: &Client,
    filter: &RunFilter,
    max: usize,
    cursor: Option<&str>,
) -> CliResult<(Vec<Value>, Option<String>)> {
    let mut items = Vec::new();
    let mut cursor = cursor.map(str::to_owned);
    loop {
        let want = (max - items.len()).min(RUN_PAGE);
        let page = list_runs(c, filter, want, cursor.as_deref())?;
        if let Some(a) = page.get("items").and_then(Value::as_array) {
            items.extend(a.iter().cloned());
        }
        cursor = page
            .get("next_cursor")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if cursor.is_none() || items.len() >= max {
            return Ok((items, cursor));
        }
    }
}

/// `GET /v1/runs/{id}` (the run with input and output).
pub fn get_run(c: &Client, run_id: &str) -> CliResult<Value> {
    c.get(format!("/v1/runs/{}", encode(run_id)))
}

/// `GET /v1/runs/{id}/summary` (the run without input and output).
pub fn get_run_summary(c: &Client, run_id: &str) -> CliResult<Value> {
    c.get(format!("/v1/runs/{}/summary", encode(run_id)))
}

/// Body of `POST /v1/runs`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct StartRun {
    pub workflow: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<RawJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<RawJson>,
}

/// Starts a run: the API's `{run, created}` plus `dashboard_url`. Retried
/// on transient failures only with an idempotency key.
pub fn start_run(c: &Client, req: &StartRun) -> CliResult<Value> {
    let body = serde_json::to_string(req).expect("serialize a start request");
    let retry = if req.idempotency_key.is_some() {
        Retry::Safe
    } else {
        Retry::Unsafe
    };
    let mut v = c.call(&Request::post("/v1/runs", Some(body)).retry(retry))?;
    add_dashboard_url(c, &mut v);
    Ok(v)
}

fn add_dashboard_url(c: &Client, v: &mut Value) {
    let id = v
        .get("run")
        .map(|r| str_field(r, "id").to_owned())
        .unwrap_or_default();
    if let Value::Object(map) = v {
        map.insert("dashboard_url".to_owned(), Value::from(c.run_url(&id)));
    }
}

/// Result of waiting for runs.
#[derive(Debug, Clone, Default)]
pub struct WaitOutcome {
    /// Terminal runs (full `Run` objects), in the order of the requested ids.
    pub runs: Vec<Value>,
    /// Ids of runs that do not exist.
    pub missing: Vec<String>,
    /// Ids of runs that were still not terminal when the wait ended.
    pub pending: Vec<String>,
}

impl WaitOutcome {
    /// `{runs, missing, pending}`.
    pub fn to_json(&self) -> Value {
        json!({ "runs": self.runs, "missing": self.missing, "pending": self.pending })
    }

    /// The error that describes an incomplete or unsuccessful wait, if any:
    /// missing runs (exit 3), then unfinished ones (exit 124), then failed
    /// or cancelled ones (exit 1).
    pub fn error(&self) -> Option<CliError> {
        if !self.missing.is_empty() {
            return Some(
                CliError::new(
                    Exit::NotFound,
                    "not_found",
                    format!("no such run: {}", self.missing.join(", ")),
                )
                .with("run_ids", self.missing.clone()),
            );
        }
        if !self.pending.is_empty() {
            return Some(
                CliError::new(
                    Exit::Timeout,
                    "wait_timeout",
                    format!(
                        "{} run(s) not finished yet (they keep running): {}",
                        self.pending.len(),
                        self.pending.join(", ")
                    ),
                )
                .with("run_ids", self.pending.clone()),
            );
        }
        let bad: Vec<&Value> = self
            .runs
            .iter()
            .filter(|r| str_field(r, "status") != "completed")
            .collect();
        match bad.as_slice() {
            [] => None,
            [one] => Some(run_failure(one)),
            many => Some(
                CliError::new(
                    Exit::RunFailed,
                    "run_failed",
                    format!("{} run(s) failed or were cancelled", many.len()),
                )
                .with(
                    "run_ids",
                    many.iter()
                        .map(|r| Value::from(str_field(r, "id")))
                        .collect::<Vec<_>>(),
                ),
            ),
        }
    }
}

/// The error for a run that ended `failed` or `cancelled` (exit 1).
pub fn run_failure(run: &Value) -> CliError {
    let status = str_field(run, "status");
    let id = str_field(run, "id");
    let err = run.get("error").cloned().unwrap_or(Value::Null);
    let reason = match (
        err.get("name").and_then(Value::as_str),
        err.get("message").and_then(Value::as_str),
    ) {
        (Some(n), Some(m)) => format!(": {n}: {m}"),
        (None, Some(m)) => format!(": {m}"),
        _ => String::new(),
    };
    let code = if status == "cancelled" {
        "run_cancelled"
    } else {
        "run_failed"
    };
    CliError::new(Exit::RunFailed, code, format!("run {id} {status}{reason}"))
        .with("run_id", id)
        .with("run_status", status)
        .with("run_error", err)
}

/// Waits until every run in `run_ids` is terminal or missing, or `timeout`
/// (`None`: no limit but `--command-timeout`) elapses. Loops over
/// `POST /v1/runs/wait` long-polls of at most 60 s, which the server may
/// answer early.
pub fn wait_runs(
    c: &Client,
    run_ids: &[String],
    timeout: Option<Duration>,
) -> CliResult<WaitOutcome> {
    if run_ids.is_empty() || run_ids.len() > 1000 {
        return Err(CliError::usage("wait for 1 to 1000 runs at a time"));
    }
    let start = Instant::now();
    let mut pending: Vec<String> = Vec::new();
    for id in run_ids {
        if !pending.contains(id) {
            pending.push(id.clone());
        }
    }
    let mut done: Map<String, Value> = Map::new();
    let mut missing: Vec<String> = Vec::new();
    let mut idle = Duration::from_millis(100);
    let mut first = true;
    while !pending.is_empty() {
        let mut left = MAX_POLL;
        if let Some(t) = timeout {
            left = left.min(t.saturating_sub(start.elapsed()));
        }
        if let Some(r) = c.remaining() {
            left = left.min(r);
        }
        if left.is_zero() && !first {
            break;
        }
        first = false;
        let body = json!({ "run_ids": pending, "timeout_ms": left.as_millis() as u64 });
        let asked = Instant::now();
        let resp = c.call(
            &Request::post("/v1/runs/wait", Some(body.to_string()))
                .retry(Retry::Safe)
                .hold(left),
        )?;
        let runs = resp
            .get("runs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let gone: Vec<String> = resp
            .get("missing")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let progressed = !runs.is_empty() || !gone.is_empty();
        for run in runs {
            let id = str_field(&run, "id").to_owned();
            pending.retain(|p| *p != id);
            done.insert(id, run);
        }
        for id in gone {
            pending.retain(|p| *p != id);
            if !missing.contains(&id) {
                missing.push(id);
            }
        }
        // An empty answer well before the timeout: the server is shutting
        // down or needs the connection; do not hammer it.
        if !progressed && asked.elapsed() < left / 2 && !pending.is_empty() {
            std::thread::sleep(idle.min(left));
            idle = (idle * 2).min(Duration::from_secs(2));
        } else if progressed {
            idle = Duration::from_millis(100);
        }
    }
    let mut runs = Vec::new();
    let mut seen = Vec::new();
    for id in run_ids {
        if seen.contains(id) {
            continue;
        }
        seen.push(id.clone());
        if let Some(r) = done.remove(id) {
            runs.push(r);
        }
    }
    Ok(WaitOutcome {
        runs,
        missing,
        pending,
    })
}

/// `POST /v1/runs/{id}/cancel` (idempotent; returns the run).
pub fn cancel_run(c: &Client, run_id: &str, reason: Option<&str>) -> CliResult<Value> {
    let body = reason.map(|r| json!({ "reason": r }).to_string());
    c.call(&Request::post(format!("/v1/runs/{}/cancel", encode(run_id)), body).retry(Retry::Safe))
}

/// `POST /v1/runs/{id}/retry` (returns the re-queued run).
pub fn retry_run(c: &Client, run_id: &str) -> CliResult<Value> {
    c.call(&Request::post(
        format!("/v1/runs/{}/retry", encode(run_id)),
        None,
    ))
}

/// `DELETE /v1/runs/{id}`; the API answers 204, so this returns
/// `{deleted: true, run_id}`.
pub fn delete_run(c: &Client, run_id: &str) -> CliResult<Value> {
    c.call(&Request::delete(format!("/v1/runs/{}", encode(run_id))))?;
    Ok(json!({ "deleted": true, "run_id": run_id }))
}

/// `POST /v1/runs/{id}/signals` (`{signal_id, delivered_to_step, duplicate}`).
pub fn send_signal(
    c: &Client,
    run_id: &str,
    name: &str,
    payload: Option<RawJson>,
    idempotency_key: Option<String>,
) -> CliResult<Value> {
    #[derive(Serialize)]
    struct Body<'a> {
        name: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        payload: Option<RawJson>,
        #[serde(skip_serializing_if = "Option::is_none")]
        idempotency_key: Option<String>,
    }
    let retry = if idempotency_key.is_some() {
        Retry::Safe
    } else {
        Retry::Unsafe
    };
    let body = serde_json::to_string(&Body {
        name,
        payload,
        idempotency_key,
    })
    .expect("serialize a signal");
    c.call(&Request::post(format!("/v1/runs/{}/signals", encode(run_id)), Some(body)).retry(retry))
}

/// `GET /v1/runs/{id}/steps` (`{items}`).
pub fn list_steps(c: &Client, run_id: &str, after_seq: Option<i64>) -> CliResult<Value> {
    c.get(with_query(
        &format!("/v1/runs/{}/steps", encode(run_id)),
        &[("after_seq", after_seq.map(|n| n.to_string()))],
    ))
}

/// One page of a run's history (`{items, next_after}`, oldest first).
pub fn list_events(
    c: &Client,
    run_id: &str,
    after: Option<i64>,
    limit: Option<usize>,
) -> CliResult<Value> {
    c.get(with_query(
        &format!("/v1/runs/{}/events", encode(run_id)),
        &[
            ("after", after.map(|n| n.to_string())),
            ("limit", limit.map(|n| n.clamp(1, EVENT_PAGE).to_string())),
        ],
    ))
}

/// Up to `max` events after `after`, following `next_after`: the events and
/// where to continue (`None` when there are no more).
pub fn list_events_upto(
    c: &Client,
    run_id: &str,
    after: Option<i64>,
    max: usize,
) -> CliResult<(Vec<Value>, Option<i64>)> {
    let mut items = Vec::new();
    let mut after = after;
    loop {
        let want = (max - items.len()).min(EVENT_PAGE);
        let page = list_events(c, run_id, after, Some(want))?;
        let got = page
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(last) = got.last().and_then(|e| e.get("id")).and_then(Value::as_i64) {
            after = Some(last);
        }
        items.extend(got);
        let next = page.get("next_after").and_then(Value::as_i64);
        if next.is_none() || items.len() >= max {
            return Ok((items, next));
        }
    }
}

/// Event types that end a run (unless it is retried later).
pub fn is_final_event(event_type: &str) -> bool {
    matches!(
        event_type,
        "run.completed" | "run.failed" | "run.cancelled" | "run.timed_out"
    )
}

// ---------------------------------------------------------------------------
// Batch operations
// ---------------------------------------------------------------------------

/// What a batch operation does to each run.
#[derive(Debug, Clone)]
pub enum BatchAction {
    Cancel { reason: Option<String> },
    Retry,
    Delete,
}

impl BatchAction {
    pub fn name(&self) -> &'static str {
        match self {
            BatchAction::Cancel { .. } => "cancel",
            BatchAction::Retry => "retry",
            BatchAction::Delete => "delete",
        }
    }

    /// Statuses the action applies to.
    pub fn applies_to(&self, status: &str) -> bool {
        match self {
            BatchAction::Cancel { .. } => !is_terminal(status),
            BatchAction::Retry => matches!(status, "failed" | "cancelled"),
            BatchAction::Delete => is_terminal(status),
        }
    }

    pub fn apply(&self, c: &Client, run_id: &str) -> CliResult<Value> {
        match self {
            BatchAction::Cancel { reason } => cancel_run(c, run_id, reason.as_deref()),
            BatchAction::Retry => retry_run(c, run_id),
            BatchAction::Delete => delete_run(c, run_id),
        }
    }
}

/// Runs matching `filter` that `action` applies to (up to [`LIST_CAP`]), and
/// whether more matched than that.
pub fn batch_targets(
    c: &Client,
    filter: &RunFilter,
    action: &BatchAction,
) -> CliResult<(Vec<Value>, bool)> {
    let mut targets = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let (page, next) = list_runs_upto(c, filter, RUN_PAGE, cursor.as_deref())?;
        targets.extend(
            page.into_iter()
                .filter(|r| action.applies_to(str_field(r, "status"))),
        );
        if targets.len() >= LIST_CAP {
            targets.truncate(LIST_CAP);
            return Ok((targets, true));
        }
        match next {
            Some(n) => cursor = Some(n),
            None => return Ok((targets, false)),
        }
    }
}

/// Applies `action` to each run and reports:
/// `{action, dry_run, matched, succeeded, failed, truncated, results: [...]}`
/// where each result is `{run_id, workflow, ok, status}` or
/// `{run_id, workflow, ok: false, error}`. Also returns the first error.
pub fn batch_apply(
    c: &Client,
    action: &BatchAction,
    targets: &[Value],
    dry_run: bool,
    truncated: bool,
) -> (Value, Option<CliError>) {
    let mut results = Vec::new();
    let mut first_error = None;
    let (mut ok, mut failed) = (0, 0);
    for t in targets {
        let id = str_field(t, "id");
        let workflow = t.get("workflow").cloned().unwrap_or(Value::Null);
        if dry_run {
            results.push(json!({
                "run_id": id, "workflow": workflow, "status": t.get("status").cloned().unwrap_or(Value::Null),
            }));
            continue;
        }
        match action.apply(c, id) {
            Ok(v) => {
                ok += 1;
                let status = match action {
                    BatchAction::Delete => Value::from("deleted"),
                    _ => v.get("status").cloned().unwrap_or(Value::Null),
                };
                results.push(
                    json!({ "run_id": id, "workflow": workflow, "ok": true, "status": status }),
                );
            }
            Err(e) => {
                failed += 1;
                results.push(json!({
                    "run_id": id, "workflow": workflow, "ok": false, "error": e.to_json()["error"],
                }));
                if first_error.is_none() {
                    first_error = Some(e);
                }
            }
        }
    }
    let report = json!({
        "action": action.name(),
        "dry_run": dry_run,
        "matched": targets.len(),
        "succeeded": ok,
        "failed": failed,
        "truncated": truncated,
        "results": results,
    });
    let error = first_error.map(|e| {
        let mut batch = CliError::new(
            e.exit,
            e.code.clone(),
            format!(
                "{failed} of {} {} operation(s) failed; first: {}",
                targets.len(),
                action.name(),
                e.message
            ),
        );
        batch.status = e.status;
        batch
    });
    (report, error)
}

// ---------------------------------------------------------------------------
// Trace (a run and its child runs)
// ---------------------------------------------------------------------------

/// The run tree below `run_id`: `{run, children: [...]}` where `run` is a
/// run summary and children are ordered by creation. Stops descending at
/// `max_depth` and after [`TRACE_CAP`] runs (then `truncated: true` is set
/// on the root).
pub fn trace(c: &Client, run_id: &str, max_depth: usize) -> CliResult<Value> {
    let root = get_run_summary(c, run_id)?;
    let mut count = 1;
    let mut truncated = false;
    let mut tree = trace_node(c, root, 0, max_depth, &mut count, &mut truncated)?;
    if truncated && let Value::Object(map) = &mut tree {
        map.insert("truncated".to_owned(), Value::Bool(true));
    }
    Ok(tree)
}

fn trace_node(
    c: &Client,
    run: Value,
    depth: usize,
    max_depth: usize,
    count: &mut usize,
    truncated: &mut bool,
) -> CliResult<Value> {
    let mut children = Vec::new();
    if depth < max_depth && *count < TRACE_CAP {
        let filter = RunFilter {
            parent_run_id: Some(str_field(&run, "id").to_owned()),
            ..RunFilter::default()
        };
        let (mut kids, more) = list_runs_upto(c, &filter, TRACE_CAP - *count, None)?;
        if more.is_some() {
            *truncated = true;
        }
        kids.reverse(); // oldest first
        *count += kids.len();
        for kid in kids {
            children.push(trace_node(c, kid, depth + 1, max_depth, count, truncated)?);
        }
    } else if depth >= max_depth {
        // Children below the depth limit are not listed.
    } else {
        *truncated = true;
    }
    Ok(json!({ "run": run, "children": children }))
}

/// Whether every run in a trace tree is terminal.
pub fn trace_finished(tree: &Value) -> bool {
    let status = tree
        .get("run")
        .map(|r| str_field(r, "status"))
        .unwrap_or_default();
    is_terminal(status)
        && tree
            .get("children")
            .and_then(Value::as_array)
            .is_none_or(|kids| kids.iter().all(trace_finished))
}

// ---------------------------------------------------------------------------
// Schedules
// ---------------------------------------------------------------------------

/// Body of `PUT /v1/schedules/{id}`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ScheduleSpec {
    pub cron: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    pub workflow: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<RawJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<RawJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlap_policy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catchup_window_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
}

impl ScheduleSpec {
    /// The definition of an existing schedule (its paused state is kept by
    /// omitting `paused`).
    pub fn from_schedule(s: &Value) -> ScheduleSpec {
        let raw = |key: &str| -> Option<RawJson> {
            match s.get(key) {
                None | Some(Value::Null) => None,
                Some(v) => serde_json::value::to_raw_value(v).ok(),
            }
        };
        let text = |key: &str| s.get(key).and_then(Value::as_str).map(str::to_owned);
        ScheduleSpec {
            cron: text("cron").unwrap_or_default(),
            timezone: text("timezone"),
            workflow: text("workflow").unwrap_or_default(),
            queue: text("queue"),
            input: raw("input"),
            timeout_ms: s.get("timeout_ms").and_then(Value::as_i64),
            metadata: raw("metadata"),
            overlap_policy: text("overlap_policy"),
            catchup_window_ms: s.get("catchup_window_ms").and_then(Value::as_i64),
            paused: None,
        }
    }
}

fn schedule_path(id: &str) -> String {
    format!("/v1/schedules/{}", encode(id))
}

/// `PUT /v1/schedules/{id}`: the schedule and whether it was created.
pub fn upsert_schedule(c: &Client, id: &str, spec: &ScheduleSpec) -> CliResult<(Value, bool)> {
    let body = serde_json::to_string(spec).expect("serialize a schedule");
    let resp = c.send(&Request::put(schedule_path(id), body))?;
    if resp.status >= 400 {
        return Err(CliError::from_response(resp.status, &resp.body));
    }
    Ok((resp.json()?, resp.status == 201))
}

/// `GET /v1/schedules` (`{items}`, ordered by id).
pub fn list_schedules(c: &Client) -> CliResult<Value> {
    c.get("/v1/schedules")
}

/// `GET /v1/schedules/{id}`.
pub fn get_schedule(c: &Client, id: &str) -> CliResult<Value> {
    c.get(schedule_path(id))
}

/// `DELETE /v1/schedules/{id}`; returns `{deleted: true, schedule_id}`.
pub fn delete_schedule(c: &Client, id: &str) -> CliResult<Value> {
    c.call(&Request::delete(schedule_path(id)))?;
    Ok(json!({ "deleted": true, "schedule_id": id }))
}

/// `POST /v1/schedules/{id}/pause` (idempotent; returns the schedule).
pub fn pause_schedule(c: &Client, id: &str) -> CliResult<Value> {
    c.call(&Request::post(format!("{}/pause", schedule_path(id)), None).retry(Retry::Safe))
}

/// `POST /v1/schedules/{id}/resume` (idempotent; returns the schedule).
pub fn resume_schedule(c: &Client, id: &str) -> CliResult<Value> {
    c.call(&Request::post(format!("{}/resume", schedule_path(id)), None).retry(Retry::Safe))
}

/// `POST /v1/schedules/{id}/trigger`: `{run, created, dashboard_url}`.
pub fn trigger_schedule(c: &Client, id: &str) -> CliResult<Value> {
    let mut v = c.call(&Request::post(
        format!("{}/trigger", schedule_path(id)),
        None,
    ))?;
    add_dashboard_url(c, &mut v);
    Ok(v)
}

// ---------------------------------------------------------------------------
// System
// ---------------------------------------------------------------------------

/// `GET /v1/workers` (`{items}`).
pub fn list_workers(c: &Client) -> CliResult<Value> {
    c.get("/v1/workers")
}

/// `GET /v1/stats`.
pub fn get_stats(c: &Client) -> CliResult<Value> {
    c.get("/v1/stats")
}

/// Run counts from `stats`: `{total, counts}` for all runs or one
/// `workflow`, plus `workflows: [{workflow, total, counts}]` with
/// `by_workflow`.
pub fn count_runs(stats: &Value, workflow: Option<&str>, by_workflow: bool) -> Value {
    fn total(counts: &Value) -> i64 {
        counts
            .as_object()
            .map(|m| m.values().filter_map(Value::as_i64).sum())
            .unwrap_or(0)
    }
    let workflows = stats
        .get("workflows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let empty = json!({
        "pending": 0, "running": 0, "suspended": 0, "completed": 0, "failed": 0, "cancelled": 0
    });
    let counts = match workflow {
        Some(w) => workflows
            .iter()
            .find(|s| str_field(s, "workflow") == w)
            .and_then(|s| s.get("counts").cloned())
            .unwrap_or(empty),
        None => stats.get("runs").cloned().unwrap_or(empty),
    };
    let mut out = json!({ "total": total(&counts), "counts": counts });
    if let Some(w) = workflow {
        out["workflow"] = Value::from(w);
    }
    if by_workflow {
        out["workflows"] = Value::Array(
            workflows
                .iter()
                .map(|s| {
                    let counts = s.get("counts").cloned().unwrap_or(Value::Null);
                    json!({ "workflow": s.get("workflow"), "total": total(&counts), "counts": counts })
                })
                .collect(),
        );
    }
    out
}

/// Probes the server: `{url, reachable, ready, auth, token_sent, version,
/// uptime_ms, runs, schedules, workers, dashboard_url}` and the error that
/// describes a problem, if any (unreachable: exit 6, token refused: exit 5).
pub fn server_status(c: &Client) -> (Value, Option<CliError>) {
    let mut status = json!({
        "url": c.base_url(),
        "reachable": false,
        "ready": false,
        "auth": Value::Null,
        "token_sent": c.has_token(),
        "version": Value::Null,
        "uptime_ms": Value::Null,
        "runs": Value::Null,
        "schedules": Value::Null,
        "workers": Value::Null,
        "dashboard_url": c.dashboard_url(),
    });
    match c.send(&Request::get("/readyz").retry(Retry::Never)) {
        Ok(resp) => {
            status["reachable"] = Value::Bool(true);
            status["ready"] = Value::Bool(resp.status == 200);
        }
        Err(e) => return (status, Some(e)),
    }
    match c.send(&Request::get("/v1/stats").retry(Retry::Never)) {
        Ok(resp) if resp.status == 200 => {
            status["auth"] = Value::from("ok");
            if let Ok(stats) = resp.json() {
                for key in ["version", "uptime_ms", "runs", "schedules", "workers"] {
                    status[key] = stats.get(key).cloned().unwrap_or(Value::Null);
                }
            }
            let error = (status["ready"] != Value::Bool(true)).then(|| {
                CliError::transport("unavailable", "the server is up but not ready (database?)")
            });
            (status, error)
        }
        Ok(resp) => {
            let e = CliError::from_response(resp.status, &resp.body);
            status["auth"] = Value::from(match resp.status {
                401 => "unauthorized",
                403 => "forbidden",
                _ => "error",
            });
            (status, Some(e))
        }
        Err(e) => (status, Some(e)),
    }
}

// ---- BEGIN MCP CONTRACT STUB (replaced at integration) ----
/// None when a worker seen recently serves `workflow` on `queue` (or when the worker list
/// cannot be fetched); otherwise a one-sentence hint, e.g. "no worker has polled queue \"gpu\"
/// for workflow \"transcode\" recently; the run stays pending until one does".
pub fn no_worker_hint(c: &Client, workflow: &str, queue: &str) -> Option<String> {
    let workers = list_workers(c).ok()?;
    let served = workers.get("items")?.as_array()?.iter().any(|w| {
        str_field(w, "queue") == queue
            && w.get("workflows")
                .and_then(Value::as_array)
                .is_some_and(|names| names.iter().any(|n| n.as_str() == Some(workflow)))
    });
    (!served).then(|| {
        format!(
            "no worker has polled queue {queue:?} for workflow {workflow:?} recently; the run \
             stays pending until one does"
        )
    })
}
// ---- END MCP CONTRACT STUB ----

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_become_query_strings() {
        let f = RunFilter {
            status: Some("failed".into()),
            workflow: Some("send report".into()),
            ..RunFilter::default()
        };
        assert_eq!(
            f.path(50, Some("c1")),
            "/v1/runs?status=failed&workflow=send%20report&limit=50&cursor=c1"
        );
        assert!(!f.is_empty());
        assert!(RunFilter::default().is_empty());
    }

    #[test]
    fn start_requests_leave_out_what_is_not_set() {
        let req = StartRun {
            workflow: "w".into(),
            input: Some(
                serde_json::value::RawValue::from_string("{\"b\":1,\"a\":2}".into()).expect("raw"),
            ),
            delay_ms: Some(5000),
            ..StartRun::default()
        };
        assert_eq!(
            serde_json::to_string(&req).expect("json"),
            r#"{"workflow":"w","input":{"b":1,"a":2},"delay_ms":5000}"#
        );
    }

    #[test]
    fn wait_outcomes_pick_the_most_important_error() {
        let ok = json!({"id": "a", "status": "completed"});
        let failed =
            json!({"id": "b", "status": "failed", "error": {"name": "Error", "message": "boom"}});
        let cancelled = json!({"id": "c", "status": "cancelled", "error": {"name": "RunCancelled", "message": "stop"}});
        let mut w = WaitOutcome {
            runs: vec![ok.clone()],
            ..WaitOutcome::default()
        };
        assert!(w.error().is_none());
        w.runs.push(failed.clone());
        let e = w.error().expect("failed");
        assert_eq!((e.exit, e.code.as_str()), (Exit::RunFailed, "run_failed"));
        assert_eq!(e.message, "run b failed: Error: boom");
        assert_eq!(e.details["run_error"]["message"], "boom");
        w.runs.push(cancelled.clone());
        assert_eq!(
            w.error().expect("two").message,
            "2 run(s) failed or were cancelled"
        );
        w.pending.push("d".into());
        assert_eq!(w.error().expect("pending").exit, Exit::Timeout);
        w.missing.push("e".into());
        assert_eq!(w.error().expect("missing").exit, Exit::NotFound);
        assert_eq!(run_failure(&cancelled).code, "run_cancelled");
        let v = w.to_json();
        assert_eq!(v["pending"], json!(["d"]));
        assert_eq!(v["missing"], json!(["e"]));
    }

    #[test]
    fn batch_actions_apply_to_the_right_statuses() {
        let cancel = BatchAction::Cancel { reason: None };
        assert!(
            cancel.applies_to("running")
                && cancel.applies_to("pending")
                && cancel.applies_to("suspended")
        );
        assert!(!cancel.applies_to("completed"));
        assert!(
            BatchAction::Retry.applies_to("failed") && BatchAction::Retry.applies_to("cancelled")
        );
        assert!(!BatchAction::Retry.applies_to("completed"));
        assert!(
            BatchAction::Delete.applies_to("completed")
                && !BatchAction::Delete.applies_to("running")
        );
    }

    #[test]
    fn counts() {
        let stats = json!({
            "runs": {"pending": 1, "running": 2, "suspended": 0, "completed": 5, "failed": 1, "cancelled": 0},
            "workflows": [
                {"workflow": "a", "counts": {"pending": 1, "running": 0, "suspended": 0, "completed": 5, "failed": 0, "cancelled": 0}},
                {"workflow": "b", "counts": {"pending": 0, "running": 2, "suspended": 0, "completed": 0, "failed": 1, "cancelled": 0}}
            ]
        });
        let all = count_runs(&stats, None, false);
        assert_eq!(all["total"], 9);
        assert!(all.get("workflows").is_none());
        let b = count_runs(&stats, Some("b"), false);
        assert_eq!(
            (b["total"].as_i64(), b["workflow"].as_str()),
            (Some(3), Some("b"))
        );
        let none = count_runs(&stats, Some("zzz"), false);
        assert_eq!(none["total"], 0);
        let by = count_runs(&stats, None, true);
        assert_eq!(by["workflows"][1]["total"], 3);
    }

    #[test]
    fn schedules_round_trip_into_specs() {
        let s = json!({
            "id": "n", "cron": "0 3 * * *", "timezone": "Asia/Tokyo", "workflow": "w", "queue": "q",
            "input": {"x": 1}, "timeout_ms": null, "metadata": null, "overlap_policy": "skip",
            "catchup_window_ms": 86400000, "paused": true
        });
        let spec = ScheduleSpec::from_schedule(&s);
        assert_eq!(
            serde_json::to_value(&spec).expect("json"),
            json!({
                "cron": "0 3 * * *", "timezone": "Asia/Tokyo", "workflow": "w", "queue": "q",
                "input": {"x": 1}, "overlap_policy": "skip", "catchup_window_ms": 86400000
            })
        );
    }

    #[test]
    fn finished_trees() {
        let leaf = |s: &str| json!({"run": {"status": s}, "children": []});
        let tree = json!({"run": {"status": "completed"}, "children": [leaf("completed"), leaf("running")]});
        assert!(!trace_finished(&tree));
        let tree = json!({"run": {"status": "failed"}, "children": [leaf("cancelled")]});
        assert!(trace_finished(&tree));
    }
}
