//! Operations on a chibitempo server, shared by the CLI commands and the MCP
//! server. Each returns the server's JSON unchanged, or a documented wrapper
//! (noted on the function) where the API has no body or several calls are
//! combined.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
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
/// How long the advisory lookups of one note or hint may take in all (see
/// [`advisory`]).
pub const ADVISORY_TIMEOUT: Duration = Duration::from_millis(1500);

/// Run statuses after which nothing changes (unless the run is retried).
pub fn is_terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled")
}

/// The statuses of unfinished runs (`--unfinished`).
pub const UNFINISHED: [&str; 3] = ["pending", "running", "suspended"];

/// The final statuses (`--finished`).
pub const FINISHED: [&str; 3] = ["completed", "failed", "cancelled"];

/// Whether `s` is a run status.
pub fn is_run_status(s: &str) -> bool {
    UNFINISHED.contains(&s) || FINISHED.contains(&s)
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// A copy of `c` for advisory lookups, the reads behind a `note:` or `hint`
/// (no worker for a pending run, what a suspended run waits for, a signal
/// sent under another name): every request is sent once (no retries), and
/// all of them must be done within [`ADVISORY_TIMEOUT`] from now, never
/// after `until` or `c`'s own deadline. `None` when no time is left. A
/// lookup that fails or runs out of time is skipped, so a server that hangs
/// or refuses them costs the command at most that long, not the retries of
/// every request.
pub fn advisory(c: &Client, until: Option<Instant>) -> Option<Client> {
    let now = Instant::now();
    let end = [until, c.deadline()]
        .into_iter()
        .flatten()
        .fold(now + ADVISORY_TIMEOUT, Instant::min);
    let left = end.saturating_duration_since(now);
    (!left.is_zero()).then(|| c.once().with_deadline(Some(left)))
}

// ---------------------------------------------------------------------------
// Runs
// ---------------------------------------------------------------------------

/// Filters of `GET /v1/runs` (combined with AND).
#[derive(Debug, Clone, Default)]
pub struct RunFilter {
    /// Only runs in one of these statuses (empty: any), sent as the API's
    /// comma-separated `status`.
    pub statuses: Vec<String>,
    pub workflow: Option<String>,
    pub queue: Option<String>,
    pub schedule_id: Option<String>,
    pub parent_run_id: Option<String>,
}

impl RunFilter {
    pub fn is_empty(&self) -> bool {
        self.statuses.is_empty()
            && self.workflow.is_none()
            && self.queue.is_none()
            && self.schedule_id.is_none()
            && self.parent_run_id.is_none()
    }

    fn path(&self, limit: usize, cursor: Option<&str>) -> String {
        let status = (!self.statuses.is_empty()).then(|| self.statuses.join(","));
        with_query(
            "/v1/runs",
            &[
                ("status", status),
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

/// The `items` array of a list answer, moved out of it.
fn take_items(page: &mut Value) -> Vec<Value> {
    match page.get_mut("items").map(Value::take) {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    }
}

/// Up to `max` runs, following cursors: the runs and the cursor to continue
/// with (`None` when there are no more; `max` 0 fetches nothing and keeps
/// `cursor`).
pub fn list_runs_upto(
    c: &Client,
    filter: &RunFilter,
    max: usize,
    cursor: Option<&str>,
) -> CliResult<(Vec<Value>, Option<String>)> {
    let mut items = Vec::new();
    let mut cursor = cursor.map(str::to_owned);
    if max == 0 {
        return Ok((items, cursor));
    }
    loop {
        let want = (max - items.len()).min(RUN_PAGE);
        let mut page = list_runs(c, filter, want, cursor.as_deref())?;
        items.extend(take_items(&mut page));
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
    /// missing runs (exit 3), then unfinished ones (exit 124, `wait_timeout`),
    /// then failed or cancelled ones (exit 1).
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
                        "{} run(s) still unfinished when the wait ended (they are not \
                         affected; wait again to keep waiting): {}",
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

/// One `POST /v1/runs/wait` long-poll for `run_ids` (the API's `{runs,
/// missing}`), held at most until `until` and 60 s. Every attempt, retries
/// included, asks the server for the time left then; `None` when `until` (or
/// `--command-timeout`) passed while retrying a transient failure.
pub fn poll_runs(
    c: &Client,
    run_ids: &[String],
    until: Option<Instant>,
) -> CliResult<Option<Value>> {
    poll_runs_held(c, run_ids, until, MAX_POLL)
}

/// [`poll_runs`] with each attempt held at most `max_hold`: the answer
/// comes within about `max_hold`, while transient failures are still
/// retried until `until`.
pub fn poll_runs_held(
    c: &Client,
    run_ids: &[String],
    until: Option<Instant>,
    max_hold: Duration,
) -> CliResult<Option<Value>> {
    c.long_poll("/v1/runs/wait", until, max_hold.min(MAX_POLL), &|hold| {
        json!({ "run_ids": run_ids, "timeout_ms": hold.as_millis() as u64 }).to_string()
    })
}

/// The finished runs and the missing ids of a `POST /v1/runs/wait` answer,
/// moved out of it.
pub fn wait_answer(answer: &mut Value) -> (Vec<Value>, Vec<String>) {
    let runs = match answer.get_mut("runs").map(Value::take) {
        Some(Value::Array(runs)) => runs,
        _ => Vec::new(),
    };
    let missing = answer
        .get("missing")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    (runs, missing)
}

/// Waits until every run in `run_ids` is terminal or missing, or `timeout`
/// (`None`: no limit but `--command-timeout`) elapses. Loops over
/// `POST /v1/runs/wait` long-polls of at most 60 s, which the server may
/// answer early. When `--command-timeout` ends the wait first, the error is
/// `command_timeout` with the unfinished `run_ids`.
pub fn wait_runs(
    c: &Client,
    run_ids: &[String],
    timeout: Option<Duration>,
) -> CliResult<WaitOutcome> {
    if run_ids.is_empty() || run_ids.len() > 1000 {
        return Err(CliError::usage("wait for 1 to 1000 runs at a time"));
    }
    let until = timeout.and_then(|t| Instant::now().checked_add(t));
    let wait_over = || until.is_some_and(|u| Instant::now() >= u);
    let command_over = || c.remaining().is_some_and(|l| l.is_zero());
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
        if !first {
            if wait_over() {
                break;
            }
            if command_over() {
                return Err(c.deadline_error().with("run_ids", pending));
            }
        }
        first = false;
        let asked = Instant::now();
        let left = c.poll_hold(until, MAX_POLL);
        let mut resp = match poll_runs(c, &pending, until) {
            Ok(Some(resp)) => resp,
            // Out of time while retrying: the checks above end the loop.
            Ok(None) => continue,
            Err(e) if e.code == "command_timeout" => {
                if wait_over() {
                    break;
                }
                return Err(e.with("run_ids", pending));
            }
            Err(e) => return Err(e),
        };
        let (runs, gone) = wait_answer(&mut resp);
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
            c.sleep(idle.min(c.poll_hold(until, MAX_POLL)))?;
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

/// The step statuses (`--status` of `run steps`).
pub const STEP_STATUSES: [&str; 5] = ["completed", "failed", "retrying", "waiting", "timed_out"];

/// The statuses of open steps: what a suspended run waits for.
pub const OPEN_STEPS: [&str; 2] = ["waiting", "retrying"];

/// Whether `s` is a step status.
pub fn is_step_status(s: &str) -> bool {
    STEP_STATUSES.contains(&s)
}

/// `GET /v1/runs/{id}/steps` (`{items}`): all steps, or with `after_seq`
/// those resolved later, only those in `statuses` unless it is empty (sent
/// as the API's comma-separated `status`).
pub fn list_steps(
    c: &Client,
    run_id: &str,
    after_seq: Option<i64>,
    statuses: &[&str],
) -> CliResult<Value> {
    c.get(with_query(
        &format!("/v1/runs/{}/steps", encode(run_id)),
        &[
            ("after_seq", after_seq.map(|n| n.to_string())),
            ("status", (!statuses.is_empty()).then(|| statuses.join(","))),
        ],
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
/// where to continue (`None` when there are no more; `max` 0 fetches
/// nothing and keeps `after`).
pub fn list_events_upto(
    c: &Client,
    run_id: &str,
    after: Option<i64>,
    max: usize,
) -> CliResult<(Vec<Value>, Option<i64>)> {
    let mut items = Vec::new();
    let mut after = after;
    if max == 0 {
        return Ok((items, after));
    }
    loop {
        let want = (max - items.len()).min(EVENT_PAGE);
        let mut page = list_events(c, run_id, after, Some(want))?;
        let got = take_items(&mut page);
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

    /// The statuses of the runs the action applies to.
    pub fn statuses(&self) -> &'static [&'static str] {
        match self {
            BatchAction::Cancel { .. } => &UNFINISHED,
            BatchAction::Retry => &["failed", "cancelled"],
            BatchAction::Delete => &FINISHED,
        }
    }

    /// Whether the action applies to a run in `status`.
    pub fn applies_to(&self, status: &str) -> bool {
        self.statuses().contains(&status)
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
    batch_targets_upto(c, filter, action, LIST_CAP)
}

/// [`batch_targets`] with a cap: listing goes on until one run more than
/// `cap` is found or the runs run out, so exactly `cap` is not "truncated".
fn batch_targets_upto(
    c: &Client,
    filter: &RunFilter,
    action: &BatchAction,
    cap: usize,
) -> CliResult<(Vec<Value>, bool)> {
    // Only the statuses the action applies to are listed, so the server
    // skips the other runs instead of this loop paging through them.
    let applicable = action.statuses();
    let mut filter = filter.clone();
    filter.statuses = if filter.statuses.is_empty() {
        applicable.iter().map(|s| (*s).to_owned()).collect()
    } else {
        filter
            .statuses
            .into_iter()
            .filter(|s| applicable.contains(&s.as_str()))
            .collect()
    };
    if filter.statuses.is_empty() {
        return Ok((Vec::new(), false)); // none of the statuses asked for
    }
    let mut targets = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        c.check_cancel()?;
        let (page, next) = list_runs_upto(c, &filter, RUN_PAGE, cursor.as_deref())?;
        targets.extend(
            page.into_iter()
                .filter(|r| action.applies_to(str_field(r, "status"))),
        );
        if targets.len() > cap {
            targets.truncate(cap);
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
/// `{run_id, workflow, ok: false, error}`; in a dry run `status` is the
/// current one and `ok` whether the action applies to it. Also returns the
/// first error.
pub fn batch_apply(
    c: &Client,
    action: &BatchAction,
    targets: &[Value],
    dry_run: bool,
    truncated: bool,
) -> (Value, Option<CliError>) {
    let mut results = Vec::new();
    let mut first_error = None;
    let mut cancelled = None;
    let (mut ok, mut failed) = (0, 0);
    for t in targets {
        let id = str_field(t, "id");
        let workflow = t.get("workflow").cloned().unwrap_or(Value::Null);
        if dry_run {
            let status = t.get("status").cloned().unwrap_or(Value::Null);
            let applies = action.applies_to(status.as_str().unwrap_or_default());
            results.push(json!({
                "run_id": id, "workflow": workflow, "ok": applies, "status": status,
            }));
            continue;
        }
        if let Err(e) = c.check_cancel() {
            cancelled = Some(e);
            break;
        }
        match action.apply(c, id) {
            Ok(v) => {
                ok += 1;
                let status = match action {
                    BatchAction::Delete => Value::from("deleted"),
                    _ => v.get("status").cloned().unwrap_or(Value::Null),
                };
                // Runs given by id: the workflow comes with the answer.
                let workflow = match workflow {
                    Value::Null => v.get("workflow").cloned().unwrap_or(Value::Null),
                    w => w,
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
    if cancelled.is_some() {
        return (report, cancelled);
    }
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

/// The definition part of a schedule as the API returns it, with `input`
/// and `metadata` kept as the server's exact text (read as a `Value`, big
/// integers and precise decimals would be rounded).
#[derive(Deserialize)]
struct StoredSchedule {
    cron: String,
    #[serde(default)]
    timezone: Option<String>,
    workflow: String,
    #[serde(default)]
    queue: Option<String>,
    #[serde(default)]
    input: Option<RawJson>,
    #[serde(default)]
    timeout_ms: Option<i64>,
    #[serde(default)]
    metadata: Option<RawJson>,
    #[serde(default)]
    overlap_policy: Option<String>,
    #[serde(default)]
    catchup_window_ms: Option<i64>,
}

impl ScheduleSpec {
    /// The definition of an existing schedule from the body of
    /// `GET /v1/schedules/{id}`, with `input` and `metadata` byte for byte as
    /// stored (its paused state is kept by omitting `paused`).
    pub fn from_body(body: &[u8]) -> CliResult<ScheduleSpec> {
        let s: StoredSchedule = serde_json::from_slice(body).map_err(|e| {
            CliError::transport(
                "invalid_response",
                format!("the server answered with a schedule this client cannot read: {e}"),
            )
        })?;
        Ok(ScheduleSpec {
            cron: s.cron,
            timezone: s.timezone,
            workflow: s.workflow,
            queue: s.queue,
            input: s.input,
            timeout_ms: s.timeout_ms,
            metadata: s.metadata,
            overlap_policy: s.overlap_policy,
            catchup_window_ms: s.catchup_window_ms,
            paused: None,
        })
    }
}

fn schedule_path(id: &str) -> String {
    format!("/v1/schedules/{}", encode(id))
}

/// `GET /v1/schedules/{id}` as a definition to change and send back
/// ([`ScheduleSpec::from_body`]).
pub fn get_schedule_spec(c: &Client, id: &str) -> CliResult<ScheduleSpec> {
    let req = Request::get(schedule_path(id));
    let resp = c.send(&req)?;
    if let Some(e) = c.status_error(&req, &resp) {
        return Err(e);
    }
    ScheduleSpec::from_body(&resp.body)
}

/// `PUT /v1/schedules/{id}`: the schedule and whether it was created.
pub fn upsert_schedule(c: &Client, id: &str, spec: &ScheduleSpec) -> CliResult<(Value, bool)> {
    let body = serde_json::to_string(spec).expect("serialize a schedule");
    let req = Request::put(schedule_path(id), body);
    let resp = c.send(&req)?;
    Ok((c.body(&req, &resp)?, resp.status == 201))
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

/// `POST /v1/schedules/{id}/pause` (idempotent; returns the schedule). A
/// `reason` is stored as its `paused_reason` until it is resumed; without
/// one, a paused schedule keeps the reason it has.
pub fn pause_schedule(c: &Client, id: &str, reason: Option<&str>) -> CliResult<Value> {
    let body = reason.map(|r| json!({ "reason": r }).to_string());
    c.call(&Request::post(format!("{}/pause", schedule_path(id)), body).retry(Retry::Safe))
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

/// `POST /v1/worker/deregister`: `{released: [run ids]}`. Repeating it is
/// harmless (the second call releases nothing), so it is retried.
pub fn deregister_worker(c: &Client, worker_id: &str) -> CliResult<Value> {
    let body = json!({ "worker_id": worker_id }).to_string();
    c.call(&Request::post("/v1/worker/deregister", Some(body)).retry(Retry::Safe))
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
/// uptime_ms, runs, schedules, workers, dashboard_url, degraded}` and the
/// error that describes a problem, if any (unreachable: exit 6, token
/// refused: exit 5). `degraded` is null, or why a ready server refuses new
/// work (its free disk space is low).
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
        "degraded": Value::Null,
    });
    let readyz = Request::get("/readyz").retry(Retry::Never);
    match c.send(&readyz) {
        Ok(resp) => {
            status["reachable"] = Value::Bool(true);
            status["ready"] = Value::Bool(resp.status == 200);
            // Ready, but refusing new work (low disk space): `degraded: why`.
            if resp.status == 200
                && let Some(reason) = String::from_utf8_lossy(&resp.body)
                    .trim()
                    .strip_prefix("degraded: ")
            {
                status["degraded"] = Value::from(reason);
            }
            if (300..400).contains(&resp.status) {
                return (status, c.status_error(&readyz, &resp));
            }
        }
        Err(e) => return (status, Some(e)),
    }
    let stats = Request::get("/v1/stats").retry(Retry::Never);
    match c.send(&stats) {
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
            let e = c.status_error(&stats, &resp).unwrap_or_else(|| {
                CliError::transport(
                    "http_error",
                    format!("the server answered HTTP {} to GET /v1/stats", resp.status),
                )
            });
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

/// None when a worker seen recently serves `workflow` on `queue` (or when
/// the worker list cannot be fetched: an [`advisory`] lookup); otherwise a
/// one-sentence hint, e.g. "no worker has polled queue \"gpu\" for workflow
/// \"transcode\" recently; the run stays pending until one does".
pub fn no_worker_hint(c: &Client, workflow: &str, queue: &str) -> Option<String> {
    let workers = list_workers(&advisory(c, None)?).ok()?;
    no_worker_hint_in(&workers, workflow, queue)
}

/// The no-worker hints for the pending runs among the first `max` of
/// `run_ids`: one per workflow and queue that no recent worker serves, with
/// the ids of its pending runs. Every request goes through `c` as it is
/// (callers pass an [`advisory`] client); when one fails, the gathering
/// stops with what it has (no hints without the worker list).
pub fn idle_hints(c: &Client, run_ids: &[String], max: usize) -> Vec<(Vec<String>, String)> {
    let mut pending: Vec<((String, String), Vec<String>)> = Vec::new();
    for id in run_ids.iter().take(max) {
        let Ok(run) = get_run_summary(c, id) else {
            break;
        };
        if str_field(&run, "status") != "pending" {
            continue;
        }
        let pair = (
            str_field(&run, "workflow").to_owned(),
            str_field(&run, "queue").to_owned(),
        );
        match pending.iter_mut().find(|(p, _)| *p == pair) {
            Some((_, ids)) => ids.push(id.clone()),
            None => pending.push((pair, vec![id.clone()])),
        }
    }
    if pending.is_empty() {
        return Vec::new();
    }
    let Ok(workers) = list_workers(c) else {
        return Vec::new();
    };
    pending
        .into_iter()
        .filter_map(|((workflow, queue), ids)| {
            no_worker_hint_in(&workers, &workflow, &queue).map(|hint| (ids, hint))
        })
        .collect()
}

/// [`no_worker_hint`] for a `GET /v1/workers` answer already at hand.
pub fn no_worker_hint_in(workers: &Value, workflow: &str, queue: &str) -> Option<String> {
    let serves = |w: &Value| {
        str_field(w, "queue") == queue
            && w.get("workflows")
                .and_then(Value::as_array)
                .is_some_and(|names| names.iter().any(|n| n.as_str() == Some(workflow)))
    };
    let served = workers
        .get("items")
        .and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(serves));
    (!served).then(|| {
        format!(
            "no worker has polled queue {queue:?} for workflow {workflow:?} recently; the run \
             stays pending until one does"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_become_query_strings() {
        let f = RunFilter {
            statuses: vec!["failed".into()],
            workflow: Some("send report".into()),
            ..RunFilter::default()
        };
        assert_eq!(
            f.path(50, Some("c1")),
            "/v1/runs?status=failed&workflow=send%20report&limit=50&cursor=c1"
        );
        assert!(!f.is_empty());
        assert!(RunFilter::default().is_empty());
        // Several statuses: the API's comma-separated list.
        let f = RunFilter {
            statuses: vec!["pending".into(), "suspended".into()],
            ..RunFilter::default()
        };
        assert_eq!(
            f.path(1, None),
            "/v1/runs?status=pending%2Csuspended&limit=1"
        );
        assert!(!f.is_empty());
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
        let spec = ScheduleSpec::from_body(s.to_string().as_bytes()).expect("spec");
        assert_eq!(
            serde_json::to_value(&spec).expect("json"),
            json!({
                "cron": "0 3 * * *", "timezone": "Asia/Tokyo", "workflow": "w", "queue": "q",
                "input": {"x": 1}, "overlap_policy": "skip", "catchup_window_ms": 86400000
            })
        );
    }

    /// Numbers a `Value` would round (and ones it could not read at all)
    /// go back to the server exactly as stored.
    #[test]
    fn schedule_payloads_round_trip_byte_for_byte() {
        let body = r#"{"id":"n","cron":"0 3 * * *","timezone":"UTC","workflow":"w","queue":"default","input":{"account":12345678901234567890123,"ratio":0.1000000000000000055511151231257827,"n":18446744073709551616},"timeout_ms":null,"metadata":{"trace":99999999999999999999,"big":1e400,"deep":[[[[]]]]},"overlap_policy":"skip","catchup_window_ms":86400000,"paused":false}"#;
        let spec = ScheduleSpec::from_body(body.as_bytes()).expect("spec");
        let sent = serde_json::to_string(&spec).expect("json");
        assert!(
            sent.contains(r#""input":{"account":12345678901234567890123,"ratio":0.1000000000000000055511151231257827,"n":18446744073709551616}"#),
            "{sent}"
        );
        assert!(
            sent.contains(
                r#""metadata":{"trace":99999999999999999999,"big":1e400,"deep":[[[[]]]]}"#
            ),
            "{sent}"
        );
        assert!(!sent.contains("paused"), "{sent}");
        assert_eq!(
            ScheduleSpec::from_body(b"<html>")
                .expect_err("not json")
                .code,
            "invalid_response"
        );
    }

    #[test]
    fn workers_that_serve_a_workflow_on_a_queue() {
        let workers = json!({"items": [
            {"worker_id": "w1", "queue": "default", "workflows": ["greet", "import"]},
            {"worker_id": "w2", "queue": "gpu", "workflows": ["resize"]},
        ]});
        assert_eq!(no_worker_hint_in(&workers, "greet", "default"), None);
        assert_eq!(no_worker_hint_in(&workers, "resize", "gpu"), None);
        assert_eq!(
            no_worker_hint_in(&workers, "transcode", "gpu").as_deref(),
            Some(
                "no worker has polled queue \"gpu\" for workflow \"transcode\" recently; the run \
                 stays pending until one does"
            )
        );
        // A worker for the workflow on another queue does not count.
        assert!(no_worker_hint_in(&workers, "greet", "gpu").is_some());
        assert!(no_worker_hint_in(&json!({"items": []}), "greet", "default").is_some());
        // Unreachable server: no hint rather than a wrong one.
        let c = Client::new("http://127.0.0.1:1", None, None).expect("client");
        assert_eq!(no_worker_hint(&c, "greet", "default"), None);
    }

    /// Advisory lookups are sent once and end within their own short
    /// deadline, never after the command's: a server that hangs or fails
    /// costs a note at most that long.
    #[test]
    fn advisory_lookups_are_quick_and_quiet() {
        use crate::cli::client::testing::{answer, fake_server};
        use std::net::TcpListener;
        let (url, seen) = fake_server(vec![answer("503 Service Unavailable", "", "")]);
        let c = Client::new(&url, None, None).expect("client");
        assert_eq!(no_worker_hint(&c, "greet", "default"), None);
        assert_eq!(seen.lock().unwrap().len(), 1, "not retried");
        // A server that never answers: the hint gives up after the
        // advisory deadline.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for conn in listener.incoming() {
                held.push(conn);
            }
        });
        let c = Client::new(&url, None, None).expect("client");
        let started = Instant::now();
        assert_eq!(no_worker_hint(&c, "greet", "default"), None);
        let took = started.elapsed();
        assert!(
            took >= ADVISORY_TIMEOUT - Duration::from_millis(100)
                && took < ADVISORY_TIMEOUT + Duration::from_secs(1),
            "{took:?}"
        );
        let ids = vec!["r1".to_owned(), "r2".to_owned()];
        let started = Instant::now();
        let adv = advisory(&c, None).expect("time left");
        assert!(idle_hints(&adv, &ids, 10).is_empty());
        assert!(started.elapsed() < ADVISORY_TIMEOUT + Duration::from_secs(1));
        // Never past the caller's limit or the command's deadline.
        assert!(advisory(&c, Some(Instant::now())).is_none());
        let soon = Instant::now() + Duration::from_millis(200);
        let left = advisory(&c, Some(soon)).expect("some").remaining().unwrap();
        assert!(left <= Duration::from_millis(200), "{left:?}");
        let short = Client::new(&url, None, Some(Duration::from_millis(100))).expect("client");
        let left = advisory(&short, None).expect("some").remaining().unwrap();
        assert!(left <= Duration::from_millis(100), "{left:?}");
    }

    #[test]
    fn step_filters_become_query_strings() {
        use crate::cli::client::testing::{answer, fake_server};
        let (url, seen) = fake_server(vec![answer("200 OK", "", r#"{"items":[]}"#)]);
        let c = Client::new(&url, None, None).expect("client");
        list_steps(&c, "r1", None, &OPEN_STEPS).expect("steps");
        list_steps(&c, "r1", Some(3), &[]).expect("steps");
        let lines: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.line.clone())
            .collect();
        assert_eq!(
            lines,
            [
                "GET /v1/runs/r1/steps?status=waiting%2Cretrying HTTP/1.1",
                "GET /v1/runs/r1/steps?after_seq=3 HTTP/1.1",
            ]
        );
        assert!(is_step_status("timed_out") && !is_step_status("pending"));
    }

    /// Exactly `cap` matching runs are all of them; one more is truncation.
    #[test]
    fn batch_selection_detects_truncation_exactly() {
        use crate::cli::client::testing::{answer, fake_server};
        let run = |id: &str, status: &str| json!({"id": id, "workflow": "w", "status": status});
        let page = |items: Vec<Value>, next: Option<&str>| {
            answer(
                "200 OK",
                "",
                &json!({"items": items, "next_cursor": next}).to_string(),
            )
        };
        let filter = RunFilter {
            workflow: Some("w".into()),
            ..RunFilter::default()
        };
        let cancel = BatchAction::Cancel { reason: None };
        // Three pending runs, then an empty last page: not truncated.
        let (url, seen) = fake_server(vec![
            page(
                vec![
                    run("a", "pending"),
                    run("b", "pending"),
                    run("c", "pending"),
                ],
                Some("k1"),
            ),
            page(vec![], None),
        ]);
        let c = Client::new(&url, None, None).expect("client");
        let (targets, truncated) = batch_targets_upto(&c, &filter, &cancel, 3).expect("targets");
        assert_eq!((targets.len(), truncated), (3, false));
        assert_eq!(seen.lock().unwrap().len(), 2, "looked for one more");
        // Only the statuses cancel applies to are listed.
        assert!(
            seen.lock().unwrap()[0]
                .line
                .starts_with("GET /v1/runs?status=pending%2Crunning%2Csuspended&workflow=w&"),
            "{:?}",
            seen.lock().unwrap()[0]
        );
        // One more (after a run the action does not apply to): truncated.
        let (url, _) = fake_server(vec![
            page(
                vec![
                    run("a", "pending"),
                    run("b", "pending"),
                    run("c", "pending"),
                ],
                Some("k1"),
            ),
            page(vec![run("x", "completed"), run("d", "running")], None),
        ]);
        let c = Client::new(&url, None, None).expect("client");
        let (targets, truncated) = batch_targets_upto(&c, &filter, &cancel, 3).expect("targets");
        assert_eq!((targets.len(), truncated), (3, true));
    }

    /// The statuses asked for are narrowed to those the action applies to;
    /// when none is left, nothing is listed.
    #[test]
    fn batch_selection_lists_only_applicable_statuses() {
        use crate::cli::client::testing::{answer, fake_server};
        let (url, seen) = fake_server(vec![answer(
            "200 OK",
            "",
            r#"{"items":[{"id":"a","workflow":"w","status":"failed"}],"next_cursor":null}"#,
        )]);
        let c = Client::new(&url, None, None).expect("client");
        let finished = RunFilter {
            statuses: FINISHED.iter().map(|s| (*s).to_owned()).collect(),
            ..RunFilter::default()
        };
        let (targets, _) = batch_targets_upto(&c, &finished, &BatchAction::Retry, 10).expect("ok");
        assert_eq!(targets.len(), 1);
        let line = seen.lock().unwrap()[0].line.clone();
        assert!(
            line.starts_with("GET /v1/runs?status=failed%2Ccancelled&limit="),
            "{line}"
        );
        let completed = RunFilter {
            statuses: vec!["completed".into()],
            ..RunFilter::default()
        };
        let cancel = BatchAction::Cancel { reason: None };
        let (targets, truncated) = batch_targets_upto(&c, &completed, &cancel, 10).expect("ok");
        assert_eq!((targets.len(), truncated), (0, false));
        assert_eq!(seen.lock().unwrap().len(), 1, "no request for no status");
    }

    /// With only `--command-timeout`, a wait that runs out reports
    /// `command_timeout` (and the unfinished runs), not `wait_timeout`.
    #[test]
    fn waits_cut_by_the_command_timeout_say_so() {
        use crate::cli::client::testing::{answer, fake_server_with};
        let (url, _) = fake_server_with(|_, req| {
            let v: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            let ms = v["timeout_ms"].as_u64().unwrap_or(0);
            std::thread::sleep(Duration::from_millis(ms));
            answer("200 OK", "", r#"{"runs":[],"missing":[]}"#)
        });
        let ids = vec!["r1".to_owned()];
        let c = Client::new(&url, None, Some(Duration::from_millis(400))).expect("client");
        let err = wait_runs(&c, &ids, None).expect_err("cut");
        assert_eq!(
            (err.exit, err.code.as_str()),
            (Exit::Timeout, "command_timeout")
        );
        assert_eq!(err.details["run_ids"], json!(["r1"]));
        // The wait's own timeout, shorter: the unfinished runs.
        let c = Client::new(&url, None, Some(Duration::from_secs(30))).expect("client");
        let started = Instant::now();
        let w = wait_runs(&c, &ids, Some(Duration::from_millis(300))).expect("outcome");
        assert_eq!(w.pending, ids);
        assert_eq!(w.error().expect("pending").code, "wait_timeout");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    /// A long-poll cut by a proxy (503 after a while) is asked again for the
    /// time that is left, so the wait ends on time with the runs pending.
    #[test]
    fn retried_waits_keep_their_deadline() {
        use crate::cli::client::testing::{answer, fake_server_with};
        let (url, seen) = fake_server_with(|i, req| {
            if i == 0 {
                std::thread::sleep(Duration::from_millis(600));
                return answer("503 Service Unavailable", "", "");
            }
            let v: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            std::thread::sleep(Duration::from_millis(v["timeout_ms"].as_u64().unwrap_or(0)));
            answer("200 OK", "", r#"{"runs":[],"missing":[]}"#)
        });
        let c = Client::new(&url, None, None).expect("client");
        let started = Instant::now();
        let w = wait_runs(&c, &["r1".to_owned()], Some(Duration::from_millis(1500))).expect("w");
        let took = started.elapsed();
        assert_eq!(w.pending, ["r1"]);
        assert!(took < Duration::from_millis(2300), "{took:?}");
        let asked: Vec<u64> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| {
                serde_json::from_str::<Value>(&s.body).unwrap()["timeout_ms"]
                    .as_u64()
                    .unwrap()
            })
            .collect();
        assert!(asked.len() >= 2, "{asked:?}");
        assert!(asked[0] <= 1500 && asked[1] <= 1500 - 600, "{asked:?}");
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
