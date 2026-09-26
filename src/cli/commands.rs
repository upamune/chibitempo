//! What each client command does and prints. The operations themselves live
//! in [`super::ops`]; this module picks them, handles waiting and following,
//! and renders the results for each output format.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

use super::client::{Client, Method, Request, Retry};
use super::envconfig;
use super::error::{CliError, CliResult, Exit, truncate};
use super::input::{self, Stdin, format_timestamp, json_arg, json_arg_or_file, millis};
use super::ops::{self, BatchAction, ScheduleSpec, StartRun};
use super::output::{
    self, Format, Out, compact, error_text, human_duration, json_text, payload, pretty, reindent,
    sanitize, span_ms, text,
};
use super::{
    ApiArgs, BatchArgs, CountArgs, DescribeArgs, EnvKey, EnvSub, ListArgs, ResultArgs, RunSub,
    ScheduleOpts, ScheduleSub, ShowArgs, SignalArgs, StartArgs, StepsArgs, TraceArgs, WaitArgs,
};

/// The `id` of an API object, as sent back in requests (for display, use
/// `text(v, "id")`).
fn id_of(v: &Value) -> &str {
    v.get("id").and_then(Value::as_str).unwrap_or_default()
}

fn parse_time(v: &Value) -> Option<DateTime<Utc>> {
    v.as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc))
}

/// `{items, <cursor key>: cursor}` without copying the items.
fn list_doc(items: Vec<Value>, cursor_key: &str, cursor: Value) -> Value {
    let mut doc = Map::new();
    doc.insert("items".to_owned(), Value::Array(items));
    doc.insert(cursor_key.to_owned(), cursor);
    Value::Object(doc)
}

/// The items of a list answer, borrowed.
fn items_of(v: &Value) -> &[Value] {
    v["items"].as_array().map(Vec::as_slice).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// run
// ---------------------------------------------------------------------------

pub(super) fn run(c: &Client, out: &Out, cmd: RunSub) -> CliResult<()> {
    let stdin = Stdin::default();
    match cmd {
        RunSub::Start(a) => {
            let req = start_request(&a, &stdin)?;
            let v = ops::start_run(c, &req)?;
            print_started(out, &v);
            start_notes(c, out, &v, &req);
            Ok(())
        }
        RunSub::Execute(a) => run_execute(c, out, &a, &stdin),
        RunSub::Describe(a) => run_describe(c, out, &a),
        RunSub::List(a) => run_list(c, out, &a),
        RunSub::Count(a) => run_count(c, out, &a),
        RunSub::Show(a) => run_show(c, out, &a),
        RunSub::Result(a) => run_result(c, out, &a),
        RunSub::Wait(a) => run_wait(c, out, &a),
        RunSub::Cancel(a) => run_batch(
            c,
            out,
            &a.batch,
            BatchAction::Cancel {
                reason: a.reason.clone(),
            },
        ),
        RunSub::Retry(a) => run_batch(c, out, &a, BatchAction::Retry),
        RunSub::Delete(a) => run_batch(c, out, &a, BatchAction::Delete),
        RunSub::Signal(a) => run_signal(c, out, &a, &stdin),
        RunSub::Steps(a) => run_steps(c, out, &a),
        RunSub::Trace(a) => run_trace(c, out, &a),
    }
}

fn start_request(a: &StartArgs, stdin: &Stdin) -> CliResult<StartRun> {
    Ok(StartRun {
        workflow: a.workflow.clone(),
        queue: a.queue.clone(),
        input: json_arg_or_file(
            "--input",
            a.input.as_deref(),
            a.input_file.as_deref(),
            stdin,
        )?,
        idempotency_key: a.idempotency_key.clone(),
        start_at: a.start_at.map(format_timestamp),
        delay_ms: a.delay.map(|d| millis("--delay", d)).transpose()?,
        timeout_ms: a
            .timeout
            .filter(|d| !d.is_zero())
            .map(|d| millis("--timeout", d))
            .transpose()?,
        metadata: a
            .metadata
            .as_deref()
            .map(|m| json_arg("--metadata", m, stdin))
            .transpose()?,
    })
}

/// Prints a `{run, created, dashboard_url}` result.
fn print_started(out: &Out, v: &Value) {
    if !out.is_text() {
        out.doc(v);
        return;
    }
    let run = &v["run"];
    let created = v["created"].as_bool().unwrap_or(true);
    out.line(out.bold(if created {
        "Started run"
    } else {
        "Existing run"
    }));
    let mut rows = vec![
        ("Run ID", text(run, "id").into_owned()),
        ("Workflow", text(run, "workflow").into_owned()),
        ("Queue", text(run, "queue").into_owned()),
        ("Status", out.status(&text(run, "status"))),
    ];
    if let Some(wake) = run.get("wake_at").filter(|w| !w.is_null())
        && text(run, "status") == "pending"
        && parse_time(wake).is_some_and(|t| t > out.now + chrono::Duration::seconds(1))
    {
        rows.push(("Starts", out.time(wake)));
    }
    rows.push(("Dashboard", text(v, "dashboard_url").into_owned()));
    out.card(&rows);
}

/// Notes on stderr after `run start` / `run execute`: an existing run was
/// returned for the idempotency key (saying so if it was started with other
/// settings than these), or no worker serves the run's workflow and queue.
fn start_notes(c: &Client, out: &Out, started: &Value, req: &StartRun) {
    if out.format == Format::None {
        return;
    }
    let run = &started["run"];
    if started["created"] == false {
        out.note(
            "note: an existing run was returned for this idempotency key; nothing new was started",
        );
        let parsed = |raw: &Option<input::RawJson>| {
            raw.as_ref()
                .and_then(|r| serde_json::from_str::<Value>(r.get()).ok())
                .unwrap_or(Value::Null)
        };
        let mut differs = Vec::new();
        if run
            .get("input")
            .is_some_and(|stored| *stored != parsed(&req.input))
        {
            differs.push("input");
        }
        if req.queue.as_deref().is_some_and(|q| run["queue"] != q) {
            differs.push("queue");
        }
        if req.metadata.is_some() && run.get("metadata") != Some(&parsed(&req.metadata)) {
            differs.push("metadata");
        }
        if !differs.is_empty() {
            out.note(format!(
                "note: run {} was started with another {} than given here and keeps its own; \
                 use a new --idempotency-key to start a run with these",
                text(run, "id"),
                differs.join(" and ")
            ));
        }
    }
    if str_of(run, "status") == "pending"
        && let Some(hint) = ops::no_worker_hint(c, str_of(run, "workflow"), str_of(run, "queue"))
    {
        out.note(format!("note: {hint}"));
    }
}

/// A string field as the API sent it (for requests, not display).
fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Most unfinished runs a wait looks at for its no-worker notes.
const NOTE_LOOKUPS: usize = 20;

/// Waits like [`ops::wait_runs`] and prints a `note:` for the runs left
/// pending because no worker serves their workflow on their queue, without
/// running past the end of the wait (`--timeout`, or `--command-timeout`
/// when that comes first): the wait pauses a little before its end (a
/// quarter of its time, at most [`ops::ADVISORY_TIMEOUT`]) for the advisory
/// lookups, which may take only that long, then goes on to its end. The
/// notes are for the runs still unfinished then.
fn wait_with_notes(
    c: &Client,
    out: &Out,
    run_ids: &[String],
    timeout: Option<Duration>,
) -> CliResult<ops::WaitOutcome> {
    let start = Instant::now();
    let until = timeout.and_then(|t| start.checked_add(t));
    let end = [until, c.deadline()].into_iter().flatten().min();
    let Some(end) = end.filter(|_| out.format != Format::None) else {
        // Nothing to note: no end (the wait lasts until every run has
        // finished) or no output.
        return ops::wait_runs(c, run_ids, timeout);
    };
    let total = end.saturating_duration_since(start);
    let lead = ops::ADVISORY_TIMEOUT.min(total / 4);
    let first = ops::wait_runs(c, run_ids, Some(total - lead))?;
    if first.pending.is_empty() {
        return Ok(first);
    }
    let hints = ops::advisory(c, Some(end))
        .map(|a| ops::idle_hints(&a, &first.pending, NOTE_LOOKUPS))
        .unwrap_or_default();
    let rest = until.map(|u| u.saturating_duration_since(Instant::now()));
    let second = if rest.is_some_and(|r| r.is_zero()) {
        // No time left (the lookups used it up, or a first long-poll that
        // was not answered did): the first wait's outcome stands.
        Ok(ops::WaitOutcome {
            pending: first.pending.clone(),
            ..ops::WaitOutcome::default()
        })
    } else {
        ops::wait_runs(c, &first.pending, rest)
    };
    let unfinished: Vec<String> = match &second {
        Ok(w) => w.pending.clone(),
        Err(e) if e.code == "command_timeout" => first.pending.clone(),
        Err(_) => Vec::new(),
    };
    for (ids, hint) in &hints {
        if ids.iter().any(|id| unfinished.contains(id)) {
            out.note(format!("note: {hint}"));
        }
    }
    let second = second?;
    // Both waits' finished runs, in the order of the ids asked for.
    let mut done: Vec<Value> = first.runs;
    done.extend(second.runs);
    let mut runs = Vec::with_capacity(done.len());
    for id in run_ids {
        if let Some(i) = done.iter().position(|r| id_of(r) == id) {
            runs.push(done.swap_remove(i));
        }
    }
    let mut missing = first.missing;
    missing.extend(second.missing);
    Ok(ops::WaitOutcome {
        runs,
        missing,
        pending: second.pending,
    })
}

/// What a suspended run is waiting for, one line per waiting step (from
/// `GET /v1/runs/{id}/steps?status=waiting,retrying`).
fn waits(out: &Out, steps: &Value) -> Vec<String> {
    items_of(steps)
        .iter()
        .filter_map(|s| {
            let key = text(s, "key");
            let until = |what: &str| {
                if s["wake_at"].is_null() {
                    String::new()
                } else {
                    format!(" ({what} {})", out.time(&s["wake_at"]))
                }
            };
            Some(match (str_of(s, "kind"), str_of(s, "status")) {
                ("signal", "waiting") => {
                    format!("signal \"{}\"{}", text(s, "signal"), until("times out"))
                }
                ("sleep", "waiting") => format!("sleep {key}{}", until("until")),
                ("invoke", "waiting") => {
                    format!("child run {} (step {key})", text(s, "child_run_id"))
                }
                (_, "retrying") => format!("retry of step {key}{}", until("at")),
                _ => return None,
            })
        })
        .collect()
}

fn run_describe(c: &Client, out: &Out, a: &DescribeArgs) -> CliResult<()> {
    let run = if a.summary {
        ops::get_run_summary(c, &a.run_id)?
    } else {
        ops::get_run(c, &a.run_id)?
    };
    let status = str_of(&run, "status");
    let idle_hint = || {
        (status == "pending")
            .then(|| ops::no_worker_hint(c, str_of(&run, "workflow"), str_of(&run, "queue")))
            .flatten()
    };
    if a.raw && out.is_text() {
        out.println(pretty(&run));
        return Ok(());
    }
    if !out.is_text() {
        out.doc(&run);
        if out.format != Format::None
            && let Some(hint) = idle_hint()
        {
            out.note(format!("note: {hint}"));
        }
        return Ok(());
    }
    let mut rows = vec![
        ("Run ID", text(&run, "id").into_owned()),
        ("Workflow", text(&run, "workflow").into_owned()),
        ("Queue", text(&run, "queue").into_owned()),
        ("Status", out.status(&text(&run, "status"))),
        ("Attempt", compact(&run["attempt"], 20)),
        ("Created", out.time(&run["created_at"])),
        ("Started", out.time(&run["started_at"])),
    ];
    if !run["completed_at"].is_null() {
        let took = span_ms(&run["created_at"], &run["completed_at"])
            .map(|ms| format!(" (took {})", human_duration(ms)))
            .unwrap_or_default();
        rows.push((
            "Finished",
            format!("{}{took}", out.time(&run["completed_at"])),
        ));
    }
    let wake_later = parse_time(&run["wake_at"]).is_some_and(|t| t > out.now);
    match status {
        "pending" if wake_later => rows.push(("Starts", out.time(&run["wake_at"]))),
        "pending" => {
            let ready = if run["wake_at"].is_null() {
                &run["created_at"]
            } else {
                &run["wake_at"]
            };
            rows.push((
                "Waiting",
                format!("for a worker (ready {})", out.time(ready)),
            ));
            if let Some(hint) = idle_hint() {
                rows.push(("Note", out.yellow(&hint)));
            }
        }
        "suspended" => {
            // Only the open steps, not the whole history with its outputs.
            let waiting = ops::advisory(c, None)
                .and_then(|a| ops::list_steps(&a, id_of(&run), None, &ops::OPEN_STEPS).ok())
                .map(|steps| waits(out, &steps))
                .unwrap_or_default();
            if !waiting.is_empty() {
                rows.push(("Waiting for", waiting.join("\n")));
            } else if !run["wake_at"].is_null() {
                rows.push(("Wakes", out.time(&run["wake_at"])));
            } else {
                rows.push(("Wakes", "on a signal or child run".to_owned()));
            }
        }
        _ if !run["wake_at"].is_null() && !ops::is_terminal(status) => {
            rows.push(("Wakes", out.time(&run["wake_at"])));
        }
        _ => {}
    }
    if let Some(ms) = run["timeout_ms"].as_i64() {
        rows.push(("Timeout", human_duration(ms)));
    }
    if !run["deadline_at"].is_null() {
        rows.push(("Deadline", out.time(&run["deadline_at"])));
    }
    if !run["worker_id"].is_null() {
        rows.push(("Worker", text(&run, "worker_id").into_owned()));
    }
    if !run["lease_expires_at"].is_null() {
        rows.push(("Lease until", out.time(&run["lease_expires_at"])));
    }
    // Servers that count them (optional field): leases that expired one
    // after another without progress, i.e. its workers died or stalled.
    if let Some(n) = run["lease_expiries"].as_u64().filter(|n| *n > 0) {
        rows.push((
            "Lease expiries",
            out.yellow(&format!("{n} in a row without progress")),
        ));
    }
    if !run["idempotency_key"].is_null() {
        rows.push(("Idem. key", text(&run, "idempotency_key").into_owned()));
    }
    if !run["parent_run_id"].is_null() {
        rows.push((
            "Parent",
            format!(
                "{} (step {})",
                text(&run, "parent_run_id"),
                text(&run, "parent_step_key")
            ),
        ));
    }
    if !run["schedule_id"].is_null() {
        rows.push(("Schedule", text(&run, "schedule_id").into_owned()));
    }
    if !run["metadata"].is_null() {
        rows.push(("Metadata", payload(&run["metadata"])));
    }
    if !a.summary {
        rows.push(("Input", payload(&run["input"])));
        if status == "completed" {
            rows.push(("Output", payload(&run["output"])));
        }
    }
    if !run["error"].is_null() {
        rows.push(("Error", out.red(&error_text(&run["error"]))));
    }
    rows.push(("Dashboard", c.run_url(id_of(&run))));
    out.card(&rows);
    Ok(())
}

fn run_list(c: &Client, out: &Out, a: &ListArgs) -> CliResult<()> {
    let max = if a.all {
        ops::LIST_CAP
    } else {
        a.limit as usize
    };
    let (items, next) = ops::list_runs_upto(c, &a.filter.filter(), max, a.cursor.as_deref())?;
    let doc = list_doc(items, "next_cursor", json!(next));
    let items = items_of(&doc);
    out.list(&doc, items);
    if out.is_text() {
        // Pending runs nobody works on are flagged: one look at the workers.
        let idle = |r: &Value| {
            str_of(r, "status") == "pending"
                && parse_time(&r["wake_at"]).is_none_or(|t| t <= out.now)
        };
        let workers = if items.iter().any(idle) {
            ops::advisory(c, None).and_then(|a| ops::list_workers(&a).ok())
        } else {
            None
        };
        let rows: Vec<Vec<String>> = items
            .iter()
            .map(|r| {
                vec![
                    text(r, "id").into_owned(),
                    text(r, "workflow").into_owned(),
                    text(r, "queue").into_owned(),
                    out.status(&text(r, "status")),
                    compact(&r["attempt"], 20),
                    out.time(&r["created_at"]),
                    run_info(out, r, workers.as_ref()),
                ]
            })
            .collect();
        if rows.is_empty() {
            out.line("No runs.");
        } else {
            out.table(
                &[
                    "RUN ID", "WORKFLOW", "QUEUE", "STATUS", "ATTEMPT", "CREATED", "INFO",
                ],
                &rows,
            );
        }
    }
    if let Some(cursor) = &next {
        if out.format == Format::Jsonl {
            out.note_json(&json!({ "next_cursor": cursor }));
        } else if a.all {
            out.note(format!(
                "stopped after {} runs (the --all limit); continue with --cursor {cursor}",
                items.len()
            ));
        } else if out.is_text() {
            out.note(format!("more runs: --cursor {cursor} (or --all)"));
        }
    }
    Ok(())
}

/// A short note about a run for tables: its error, when it wakes, how long
/// it took, or that no worker serves it (`workers`: `GET /v1/workers`).
fn run_info(out: &Out, r: &Value, workers: Option<&Value>) -> String {
    match str_of(r, "status") {
        "failed" | "cancelled" => truncate(&error_text(&r["error"]), 60),
        "completed" => span_ms(&r["created_at"], &r["completed_at"])
            .map(|ms| format!("took {}", human_duration(ms)))
            .unwrap_or_default(),
        "pending" | "suspended" if parse_time(&r["wake_at"]).is_some_and(|t| t > out.now) => {
            format!("wakes {}", out.time(&r["wake_at"]))
        }
        "pending" => match workers
            .and_then(|w| ops::no_worker_hint_in(w, str_of(r, "workflow"), str_of(r, "queue")))
        {
            Some(_) => out.yellow("no worker for its workflow and queue"),
            None => String::new(),
        },
        "suspended" => "waiting for a signal or child run".to_owned(),
        _ => String::new(),
    }
}

fn run_count(c: &Client, out: &Out, a: &CountArgs) -> CliResult<()> {
    let stats = ops::get_stats(c)?;
    let v = ops::count_runs(&stats, a.workflow.as_deref(), a.by_workflow);
    if !out.is_text() {
        out.doc(&v);
        return Ok(());
    }
    const STATUSES: [&str; 6] = [
        "pending",
        "running",
        "suspended",
        "completed",
        "failed",
        "cancelled",
    ];
    if let Some(w) = &a.workflow {
        out.line(format!("{} {}", out.bold("Workflow"), sanitize(w, false)));
    }
    out.line(format!(
        "{} {}",
        out.bold("Total"),
        compact(&v["total"], 20)
    ));
    let rows: Vec<Vec<String>> = STATUSES
        .iter()
        .map(|s| {
            vec![
                format!("  {}", out.status(s)),
                compact(&v["counts"][*s], 20),
            ]
        })
        .collect();
    for row in &rows {
        out.line(format!(
            "{}{}{}",
            row[0],
            " ".repeat(14usize.saturating_sub(output::visible_len(&row[0]))),
            row[1]
        ));
    }
    if let Some(ws) = v["workflows"].as_array() {
        out.line("");
        let rows: Vec<Vec<String>> = ws
            .iter()
            .map(|w| {
                let mut row = vec![text(w, "workflow").into_owned(), compact(&w["total"], 20)];
                row.extend(STATUSES.iter().map(|s| compact(&w["counts"][*s], 20)));
                row
            })
            .collect();
        out.table(
            &[
                "WORKFLOW",
                "TOTAL",
                "PENDING",
                "RUNNING",
                "SUSPENDED",
                "COMPLETED",
                "FAILED",
                "CANCELLED",
            ],
            &rows,
        );
    }
    Ok(())
}

// ----- history -------------------------------------------------------------

/// One line of a run history.
fn event_line(out: &Out, e: &Value, origin: Option<DateTime<Utc>>) -> String {
    let ty = text(e, "type");
    let colored = if ty.ends_with("failed") || ty.ends_with("timed_out") {
        out.red(&ty)
    } else if ty.ends_with("completed") {
        out.green(&ty)
    } else if ty == "run.cancelled" || ty == "step.retry_scheduled" {
        out.yellow(&ty)
    } else {
        ty.clone().into_owned()
    };
    let pad = " ".repeat(21usize.saturating_sub(ty.chars().count()));
    let step = sanitize(e["step_key"].as_str().unwrap_or_default(), false);
    let details = event_details(&e["data"]);
    let line = format!(
        "{:>10}  {colored}{pad} {}{}{}",
        out.event_time(&e["at"], origin),
        step,
        if step.is_empty() || details.is_empty() {
            ""
        } else {
            "  "
        },
        details
    );
    line.trim_end().to_owned()
}

/// `key=value` pairs of an event's data.
fn event_details(data: &Value) -> String {
    let Some(map) = data.as_object() else {
        return if data.is_null() {
            String::new()
        } else {
            compact(data, 100)
        };
    };
    let parts: Vec<String> = map
        .iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| {
            let value = match v {
                Value::String(s) if !s.contains(char::is_whitespace) && !s.is_empty() => {
                    sanitize(s, false).into_owned()
                }
                // Debug quoting escapes control characters too.
                Value::String(s) => format!("{s:?}"),
                Value::Object(o) if o.contains_key("name") && o.contains_key("message") => {
                    format!("{:?}", error_text(v))
                }
                other => compact(other, 60),
            };
            format!("{}={value}", sanitize(k, false))
        })
        .collect();
    truncate(&parts.join(" "), 160)
}

/// Follows a run's history until the run is terminal, printing events as
/// they arrive (text: lines, jsonl: one event per line). Returns the final
/// run and, with `collect`, all events seen. A `command_timeout` error
/// names the run (`run_id`).
fn follow(
    c: &Client,
    out: &Out,
    run_id: &str,
    after: Option<i64>,
    origin: Option<DateTime<Utc>>,
    collect: bool,
) -> CliResult<(Value, Vec<Value>)> {
    follow_events(c, out, run_id, after, origin, collect).map_err(|e| {
        if e.code == "command_timeout" {
            e.with("run_id", run_id)
        } else {
            e
        }
    })
}

fn follow_events(
    c: &Client,
    out: &Out,
    run_id: &str,
    mut after: Option<i64>,
    origin: Option<DateTime<Utc>>,
    collect: bool,
) -> CliResult<(Value, Vec<Value>)> {
    let mut interval = Duration::from_millis(250);
    let mut collected = Vec::new();
    let mut finished: Option<Value> = None;
    let ids = [run_id.to_owned()];
    loop {
        let (events, _) = ops::list_events_upto(c, run_id, after, ops::LIST_CAP)?;
        for e in &events {
            match out.format {
                Format::Text => out.line(event_line(out, e, origin)),
                Format::Jsonl => out.doc(e),
                _ => {}
            }
            after = e["id"].as_i64().or(after);
        }
        out.flush();
        let quiet = events.is_empty();
        if collect {
            collected.extend(events);
        }
        if let Some(run) = finished {
            return Ok((run, collected));
        }
        let wait = interval.min(c.remaining().unwrap_or(interval));
        if wait.is_zero() {
            return Err(c.deadline_error());
        }
        // Nothing in time (retries of a transient failure): as if empty.
        let w = ops::poll_runs(c, &ids, Some(Instant::now() + wait))?.unwrap_or(Value::Null);
        if w["missing"].as_array().is_some_and(|m| !m.is_empty()) {
            return Err(CliError::new(
                Exit::NotFound,
                "not_found",
                format!("run {run_id} no longer exists"),
            ));
        }
        if let Some(run) = w["runs"].as_array().and_then(|r| r.first()) {
            finished = Some(run.clone());
            continue;
        }
        interval = if quiet {
            (interval * 2).min(Duration::from_secs(2))
        } else {
            Duration::from_millis(250)
        };
    }
}

fn run_execute(c: &Client, out: &Out, a: &StartArgs, stdin: &Stdin) -> CliResult<()> {
    let req = start_request(a, stdin)?;
    let started = ops::start_run(c, &req)?;
    let run = &started["run"];
    let run_id = id_of(run).to_owned();
    if out.is_text() {
        let created = started["created"].as_bool().unwrap_or(true);
        out.line(format!(
            "{} {}  ({} on {})",
            out.bold(if created {
                "Running"
            } else {
                "Following existing run"
            }),
            text(run, "id"),
            text(run, "workflow"),
            text(run, "queue")
        ));
        out.line(format!("{} {}", out.dim("Dashboard"), c.run_url(&run_id)));
        out.line("");
    }
    start_notes(c, out, &started, &req);
    let origin = parse_time(&run["created_at"]);
    let (fin, _) = follow(c, out, &run_id, None, origin, false).map_err(|e| {
        if e.exit == Exit::Timeout {
            e.with("run_id", run_id.as_str()).with(
                "hint",
                format!("the run keeps going; check it with `chibitempo run describe {run_id}`"),
            )
        } else {
            e
        }
    })?;
    print_result(out, &fin);
    finish(&fin)
}

/// Prints the outcome of a finished run (text: a result block; json/jsonl:
/// the run).
fn print_result(out: &Out, run: &Value) {
    if !out.is_text() {
        out.doc(run);
        return;
    }
    out.line("");
    out.line(out.bold("Result"));
    let mut rows = vec![("Status", out.status(&text(run, "status")))];
    if let Some(ms) = span_ms(&run["created_at"], &run["completed_at"]) {
        rows.push(("Duration", human_duration(ms)));
    }
    if str_of(run, "status") == "completed" {
        rows.push(("Output", payload(&run["output"])));
    } else {
        rows.push(("Error", out.red(&error_text(&run["error"]))));
    }
    out.card(&rows);
}

/// `Ok` for a completed run, the run's failure otherwise.
fn finish(run: &Value) -> CliResult<()> {
    if str_of(run, "status") == "completed" {
        Ok(())
    } else {
        Err(ops::run_failure(run))
    }
}

fn run_show(c: &Client, out: &Out, a: &ShowArgs) -> CliResult<()> {
    let summary = ops::get_run_summary(c, &a.run_id)?;
    let origin = parse_time(&summary["created_at"]);
    if a.follow {
        let (_, events) = follow(
            c,
            out,
            &a.run_id,
            a.after,
            origin,
            out.format == Format::Json,
        )?;
        if out.format == Format::Json {
            out.doc(&list_doc(events, "next_after", Value::Null));
        }
        return Ok(());
    }
    let max = a.limit.map_or(ops::LIST_CAP, |n| n as usize);
    let (events, next) = ops::list_events_upto(c, &a.run_id, a.after, max)?;
    let doc = list_doc(events, "next_after", json!(next));
    let events = items_of(&doc);
    out.list(&doc, events);
    for e in events {
        out.line(event_line(out, e, origin));
    }
    if out.is_text() && events.is_empty() {
        out.line("No events.");
    }
    if let Some(n) = next {
        if out.format == Format::Jsonl {
            out.note_json(&json!({ "next_after": n }));
        } else {
            out.note(format!("more events: --after {n}"));
        }
    }
    Ok(())
}

fn run_result(c: &Client, out: &Out, a: &ResultArgs) -> CliResult<()> {
    let w = wait_with_notes(c, out, std::slice::from_ref(&a.run_id), a.timeout)?;
    if let Some(e) = w.error() {
        return Err(e);
    }
    let run = &w.runs[0];
    match out.format {
        Format::Text => out.println(pretty(&run["output"])),
        _ => out.doc(&run["output"]),
    }
    Ok(())
}

fn run_wait(c: &Client, out: &Out, a: &WaitArgs) -> CliResult<()> {
    let w = wait_with_notes(c, out, &a.run_ids, a.timeout)?;
    out.doc(&w.to_json());
    if out.is_text() {
        let mut rows: Vec<Vec<String>> = w
            .runs
            .iter()
            .map(|r| {
                let result = if str_of(r, "status") == "completed" {
                    compact(&r["output"], 60)
                } else {
                    truncate(&error_text(&r["error"]), 60)
                };
                vec![
                    text(r, "id").into_owned(),
                    text(r, "workflow").into_owned(),
                    out.status(&text(r, "status")),
                    result,
                ]
            })
            .collect();
        rows.extend(w.missing.iter().map(|id| {
            vec![
                sanitize(id, false).into_owned(),
                "-".into(),
                out.red("not found"),
                String::new(),
            ]
        }));
        rows.extend(w.pending.iter().map(|id| {
            vec![
                sanitize(id, false).into_owned(),
                "-".into(),
                "unfinished".into(),
                "not finished when the wait ended".into(),
            ]
        }));
        out.table(&["RUN ID", "WORKFLOW", "STATUS", "RESULT"], &rows);
    }
    match w.error() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

// ----- cancel / retry / delete ----------------------------------------------

fn run_batch(c: &Client, out: &Out, a: &BatchArgs, action: BatchAction) -> CliResult<()> {
    let filter = a.filter.filter();
    let verb = action.name();
    if !a.run_ids.is_empty() && !filter.is_empty() {
        return Err(CliError::usage(format!(
            "run {verb}: give run ids or filters, not both"
        )));
    }
    if a.run_ids.is_empty() && filter.is_empty() {
        return Err(CliError::usage(format!(
            "run {verb}: give run ids, or select runs with --status (--unfinished, --finished) / \
             --workflow / --queue / --schedule / --parent and confirm with --yes"
        )));
    }
    if !filter.statuses.is_empty() && !filter.statuses.iter().any(|s| action.applies_to(s)) {
        let applicable = match action.statuses() {
            [rest @ .., last] if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
            all => all.join(""),
        };
        return Err(CliError::usage(format!(
            "run {verb} applies only to {applicable} runs; --status {} selects none of them",
            filter.statuses.join(",")
        )));
    }
    if a.run_ids.len() == 1 && !a.dry_run {
        // Cancelling a cancelled run changes nothing: text output says so
        // instead of "now cancelled" (the API answers the same either way).
        let already_cancelled = matches!(action, BatchAction::Cancel { .. })
            && out.is_text()
            && ops::advisory(c, None)
                .and_then(|x| ops::get_run_summary(&x, &a.run_ids[0]).ok())
                .is_some_and(|r| str_of(&r, "status") == "cancelled");
        let v = action.apply(c, &a.run_ids[0])?;
        if !out.is_text() {
            out.doc(&v);
        } else if matches!(action, BatchAction::Delete) {
            out.line(format!("Deleted run {}", sanitize(&a.run_ids[0], false)));
        } else if already_cancelled && str_of(&v, "status") == "cancelled" {
            let kept = match &action {
                BatchAction::Cancel { reason: Some(_) } => " (the reason it has is kept)",
                _ => "",
            };
            out.line(format!(
                "Run {} was already cancelled; nothing changed{kept}",
                text(&v, "id")
            ));
        } else {
            out.line(format!(
                "{} run {}: now {}",
                match action {
                    BatchAction::Cancel { .. } => "Cancelled",
                    _ => "Retrying",
                },
                text(&v, "id"),
                out.status(&text(&v, "status"))
            ));
        }
        return Ok(());
    }
    let (targets, truncated) = if a.run_ids.is_empty() {
        let (targets, truncated) = ops::batch_targets(c, &filter, &action)?;
        if !a.yes && !a.dry_run {
            return Err(CliError::usage(format!(
                "run {verb} selected {} run(s) by filters; add --yes to {verb} them \
                 (or --dry-run to list them)",
                targets.len()
            ))
            .with("matched", targets.len()));
        }
        (targets, truncated)
    } else if a.dry_run {
        let summaries = a
            .run_ids
            .iter()
            .map(|id| ops::get_run_summary(c, id))
            .collect::<CliResult<Vec<_>>>()?;
        (summaries, false)
    } else {
        (
            a.run_ids.iter().map(|id| json!({ "id": id })).collect(),
            false,
        )
    };
    let (report, error) = ops::batch_apply(c, &action, &targets, a.dry_run, truncated);
    if out.is_text() {
        let rows: Vec<Vec<String>> = items_of(&json!({ "items": report["results"] }))
            .iter()
            .map(|r| {
                let result = if a.dry_run || r["ok"] == true {
                    out.status(&text(r, "status"))
                } else {
                    out.red(&format!(
                        "{} ({})",
                        text(&r["error"], "message"),
                        text(&r["error"], "code")
                    ))
                };
                vec![
                    text(r, "run_id").into_owned(),
                    text(r, "workflow").into_owned(),
                    result,
                ]
            })
            .collect();
        if a.dry_run {
            out.line(format!("Would {verb} {} run(s):", targets.len()));
        }
        if !rows.is_empty() {
            out.table(
                &[
                    "RUN ID",
                    "WORKFLOW",
                    if a.dry_run { "STATUS" } else { "RESULT" },
                ],
                &rows,
            );
        }
        if !a.dry_run {
            out.line(format!(
                "{verb}: {} succeeded, {} failed",
                report["succeeded"], report["failed"]
            ));
        }
    } else {
        out.doc(&report);
    }
    if truncated {
        out.note(format!(
            "only the first {} matching runs were selected; run the command again for the rest",
            ops::LIST_CAP
        ));
    }
    match error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn run_signal(c: &Client, out: &Out, a: &SignalArgs, stdin: &Stdin) -> CliResult<()> {
    let payload = json_arg_or_file(
        "--input",
        a.input.as_deref(),
        a.input_file.as_deref(),
        stdin,
    )?;
    let v = ops::send_signal(c, &a.run_id, &a.name, payload, a.idempotency_key.clone())?;
    if out.is_text() {
        let what = match v["delivered_to_step"].as_str() {
            Some(step) => format!("delivered to step {}", sanitize(step, false)),
            None => "buffered until the run waits for it".to_owned(),
        };
        let dup = if v["duplicate"] == true {
            " (duplicate: already sent with this key)"
        } else {
            ""
        };
        out.line(format!(
            "Signal {:?} sent to run {}: {what}{dup}",
            a.name,
            sanitize(&a.run_id, false)
        ));
    } else {
        out.doc(&v);
    }
    // Buffered while the run waits for another name: most likely a typo.
    // Only the waiting steps are read, not the history with its outputs.
    if out.format != Format::None && v["delivered_to_step"].is_null() && v["duplicate"] != true {
        let awaited: Vec<String> = ops::advisory(c, None)
            .and_then(|x| ops::list_steps(&x, &a.run_id, None, &["waiting"]).ok())
            .map(|steps| {
                items_of(&steps)
                    .iter()
                    .filter(|s| str_of(s, "kind") == "signal" && str_of(s, "status") == "waiting")
                    .map(|s| format!("\"{}\"", text(s, "signal")))
                    .collect()
            })
            .unwrap_or_default();
        if !awaited.is_empty() {
            out.note(format!(
                "note: run {} is waiting for signal {}, not {:?}; {:?} was buffered until the run \
                 waits for it (a signal cannot be taken back)",
                sanitize(&a.run_id, false),
                awaited.join(" or "),
                a.name,
                a.name
            ));
        }
    }
    Ok(())
}

fn run_steps(c: &Client, out: &Out, a: &StepsArgs) -> CliResult<()> {
    let statuses = a.statuses();
    let v = ops::list_steps(c, &a.run_id, a.after_seq, &statuses)?;
    let items = items_of(&v);
    out.list(&v, items);
    if !out.is_text() {
        return Ok(());
    }
    if items.is_empty() {
        out.line("No steps.");
        return Ok(());
    }
    // Steps still open when the run ended were abandoned with it.
    let ended = ops::advisory(c, None)
        .and_then(|x| ops::get_run_summary(&x, &a.run_id).ok())
        .map(|r| str_of(&r, "status").to_owned())
        .filter(|s| ops::is_terminal(s));
    let rows: Vec<Vec<String>> = items
        .iter()
        .map(|s| {
            let open = matches!(str_of(s, "status"), "waiting" | "retrying");
            let (status, detail) = match &ended {
                Some(run_status) if open => (
                    out.dim("abandoned"),
                    format!("run {run_status} while {}", text(s, "status")),
                ),
                _ => (out.status(&text(s, "status")), step_detail(out, s)),
            };
            vec![
                s["seq"]
                    .as_i64()
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "-".into()),
                text(s, "key").into_owned(),
                text(s, "kind").into_owned(),
                status,
                compact(&s["attempts"], 20),
                out.time(&s["updated_at"]),
                detail,
            ]
        })
        .collect();
    out.table(
        &[
            "SEQ", "KEY", "KIND", "STATUS", "ATTEMPTS", "UPDATED", "DETAIL",
        ],
        &rows,
    );
    Ok(())
}

/// The DETAIL column of `run steps`.
fn step_detail(out: &Out, s: &Value) -> String {
    match (str_of(s, "kind"), str_of(s, "status")) {
        ("invoke", "completed") => {
            format!(
                "child {} → {}",
                text(s, "child_run_id"),
                compact(&s["output"], 40)
            )
        }
        (_, "completed") => compact(&s["output"], 60),
        (_, "failed" | "timed_out") if !s["error"].is_null() => {
            truncate(&error_text(&s["error"]), 60)
        }
        ("signal", "timed_out") => format!("no signal {}", text(s, "signal")),
        (_, "retrying") => format!(
            "{} — retry {}",
            truncate(&error_text(&s["error"]), 40),
            out.time(&s["wake_at"])
        ),
        ("sleep", "waiting") => format!("until {}", out.time(&s["wake_at"])),
        ("signal", "waiting") => {
            let timeout = if s["wake_at"].is_null() {
                String::new()
            } else {
                format!(" (times out {})", out.time(&s["wake_at"]))
            };
            format!("signal {}{timeout}", text(s, "signal"))
        }
        ("invoke", "waiting") => format!("child {}", text(s, "child_run_id")),
        _ => String::new(),
    }
}

// ----- trace ----------------------------------------------------------------

fn tree_lines(
    out: &Out,
    node: &Value,
    prefix: &str,
    last: bool,
    root: bool,
    lines: &mut Vec<String>,
) {
    let run = &node["run"];
    let status = text(run, "status");
    let extra = match str_of(run, "status") {
        "failed" | "cancelled" => out.red(&truncate(&error_text(&run["error"]), 60)),
        "completed" => span_ms(&run["created_at"], &run["completed_at"])
            .map(|ms| format!("took {}", human_duration(ms)))
            .unwrap_or_default(),
        _ => format!("since {}", out.time(&run["created_at"])),
    };
    let step = run["parent_step_key"]
        .as_str()
        .filter(|_| !root)
        .map(|k| format!("  [{}]", sanitize(k, false)))
        .unwrap_or_default();
    let branch = if root {
        String::new()
    } else if last {
        format!("{prefix}└── ")
    } else {
        format!("{prefix}├── ")
    };
    lines.push(
        format!(
            "{branch}{}{step}  {}  {}  {extra}",
            out.bold(&text(run, "workflow")),
            text(run, "id"),
            out.status(&status)
        )
        .trim_end()
        .to_owned(),
    );
    let kids = node["children"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let child_prefix = if root {
        String::new()
    } else if last {
        format!("{prefix}    ")
    } else {
        format!("{prefix}│   ")
    };
    for (i, kid) in kids.iter().enumerate() {
        tree_lines(out, kid, &child_prefix, i + 1 == kids.len(), false, lines);
    }
}

/// `(id, status)` of every run in a tree, to notice changes.
fn tree_signature(node: &Value, sig: &mut Vec<(String, String)>) {
    sig.push((
        id_of(&node["run"]).to_owned(),
        str_of(&node["run"], "status").to_owned(),
    ));
    if let Some(kids) = node["children"].as_array() {
        for kid in kids {
            tree_signature(kid, sig);
        }
    }
}

/// `run trace`; a `command_timeout` error names the run (`run_id`).
fn run_trace(c: &Client, out: &Out, a: &TraceArgs) -> CliResult<()> {
    draw_trace(c, out, a).map_err(|e| {
        if e.code == "command_timeout" {
            e.with("run_id", a.run_id.as_str())
        } else {
            e
        }
    })
}

fn draw_trace(c: &Client, out: &Out, a: &TraceArgs) -> CliResult<()> {
    let mut drawn_lines = 0;
    let mut last_sig = Vec::new();
    let ids = [a.run_id.clone()];
    loop {
        let tree = ops::trace(c, &a.run_id, a.depth)?;
        let done = !a.follow || ops::trace_finished(&tree);
        let mut sig = Vec::new();
        tree_signature(&tree, &mut sig);
        let changed = sig != last_sig;
        match out.format {
            Format::Text => {
                let redraw = a.follow && out.tty;
                if changed || redraw {
                    let mut lines = Vec::new();
                    tree_lines(out, &tree, "", true, true, &mut lines);
                    if tree["truncated"] == true {
                        lines.push(out.dim("… (more runs not shown)"));
                    }
                    if redraw && drawn_lines > 0 {
                        out.print(&format!("\x1b[{drawn_lines}A\x1b[J"));
                    } else if drawn_lines > 0 {
                        out.println("");
                    }
                    for l in &lines {
                        out.println(l);
                    }
                    drawn_lines = lines.len();
                    out.flush();
                }
            }
            Format::Jsonl if changed || done => out.doc(&tree),
            Format::Json if done => out.doc(&tree),
            _ => {}
        }
        // Reading the tree costs a request per run in it: pause longer for
        // big trees (1 s + 10 ms per run, at most 10 s).
        let pause =
            Duration::from_millis(1000 + 10 * sig.len() as u64).min(Duration::from_secs(10));
        last_sig = sig;
        if done {
            return Ok(());
        }
        let wait = pause.min(c.remaining().unwrap_or(pause));
        if wait.is_zero() {
            return Err(c.deadline_error());
        }
        let w = ops::poll_runs(c, &ids, Some(Instant::now() + wait))?.unwrap_or(Value::Null);
        // The root finished: give the tree a moment, it is re-read next.
        if w["runs"].as_array().is_some_and(|r| !r.is_empty()) {
            c.sleep(Duration::from_millis(200).min(wait))?;
        }
    }
}

// ---------------------------------------------------------------------------
// schedule
// ---------------------------------------------------------------------------

pub(super) fn schedule(c: &Client, out: &Out, cmd: ScheduleSub) -> CliResult<()> {
    let stdin = Stdin::default();
    match cmd {
        ScheduleSub::Create(a) => {
            match ops::get_schedule(c, &a.schedule_id) {
                Ok(_) => {
                    return Err(CliError::new(
                        Exit::Conflict,
                        "already_exists",
                        format!(
                            "schedule {} already exists; change it with `schedule update` or \
                             replace it with `schedule upsert`",
                            a.schedule_id
                        ),
                    )
                    .with("schedule_id", a.schedule_id.as_str()));
                }
                Err(e) if e.exit == Exit::NotFound => {}
                Err(e) => return Err(e),
            }
            let mut spec = ScheduleSpec {
                cron: a.cron.clone(),
                workflow: a.workflow.clone(),
                ..ScheduleSpec::default()
            };
            apply_schedule_opts(&mut spec, &a.opts, &stdin)?;
            let (s, _) = ops::upsert_schedule(c, &a.schedule_id, &spec)?;
            print_schedule(c, out, &s, Some("Created schedule"));
        }
        ScheduleSub::Update(a) => {
            // The stored input and metadata go back byte for byte.
            let mut spec = ops::get_schedule_spec(c, &a.schedule_id)?;
            if let Some(cron) = &a.cron {
                spec.cron = cron.clone();
            }
            if let Some(w) = &a.workflow {
                spec.workflow = w.clone();
            }
            let (opts, paused) = a.opts.split();
            apply_schedule_opts(&mut spec, &opts, &stdin)?;
            spec.paused = paused;
            let (s, _) = ops::upsert_schedule(c, &a.schedule_id, &spec)?;
            print_schedule(c, out, &s, Some("Updated schedule"));
        }
        ScheduleSub::Upsert(a) => {
            let mut spec = ScheduleSpec {
                cron: a.cron.clone(),
                workflow: a.workflow.clone(),
                ..ScheduleSpec::default()
            };
            apply_schedule_opts(&mut spec, &a.opts, &stdin)?;
            let (s, created) = ops::upsert_schedule(c, &a.schedule_id, &spec)?;
            print_schedule(
                c,
                out,
                &s,
                Some(if created {
                    "Created schedule"
                } else {
                    "Replaced schedule"
                }),
            );
        }
        ScheduleSub::Describe(a) => {
            let s = ops::get_schedule(c, &a.schedule_id)?;
            print_schedule(c, out, &s, None);
        }
        ScheduleSub::List => {
            let v = ops::list_schedules(c)?;
            let items = items_of(&v);
            out.list(&v, items);
            if out.is_text() {
                if items.is_empty() {
                    out.line("No schedules.");
                }
                let rows: Vec<Vec<String>> = items
                    .iter()
                    .map(|s| {
                        vec![
                            text(s, "id").into_owned(),
                            text(s, "cron").into_owned(),
                            text(s, "timezone").into_owned(),
                            text(s, "workflow").into_owned(),
                            out.status(if s["paused"] == true {
                                "paused"
                            } else {
                                "active"
                            }),
                            out.time(&s["next_fire_at"]),
                            text(s, "last_run_id").into_owned(),
                        ]
                    })
                    .collect();
                // The reasons of paused schedules, when any has one.
                let reasons = items.iter().any(|s| s["paused_reason"].is_string());
                let rows: Vec<Vec<String>> = if reasons {
                    rows.into_iter()
                        .zip(items)
                        .map(|(mut row, s)| {
                            row.push(truncate(&text(s, "paused_reason"), 60));
                            row
                        })
                        .collect()
                } else {
                    rows
                };
                let mut headers = vec![
                    "SCHEDULE",
                    "CRON",
                    "TIME ZONE",
                    "WORKFLOW",
                    "STATE",
                    "NEXT FIRE",
                    "LAST RUN",
                ];
                if reasons {
                    headers.push("PAUSED REASON");
                }
                if !rows.is_empty() {
                    out.table(&headers, &rows);
                }
            }
        }
        ScheduleSub::Delete(a) => {
            let v = ops::delete_schedule(c, &a.schedule_id)?;
            out.doc(&v);
            out.line(format!(
                "Deleted schedule {}",
                sanitize(&a.schedule_id, false)
            ));
        }
        ScheduleSub::Toggle(a) => {
            set_paused(c, out, &a.schedule_id, a.pause, a.reason.as_deref())?;
        }
        ScheduleSub::Pause(a) => set_paused(c, out, &a.schedule_id, true, a.reason.as_deref())?,
        ScheduleSub::Unpause(a) => set_paused(c, out, &a.schedule_id, false, None)?,
        ScheduleSub::Trigger(a) => {
            let v = ops::trigger_schedule(c, &a.schedule_id)?;
            print_started(out, &v);
        }
    }
    Ok(())
}

/// `schedule pause` / `unpause` / `toggle`. A reason is stored with a pause
/// (unpausing clears it, so it goes with --pause only).
fn set_paused(c: &Client, out: &Out, id: &str, pause: bool, reason: Option<&str>) -> CliResult<()> {
    let s = if pause {
        ops::pause_schedule(c, id, reason)?
    } else if reason.is_some() {
        return Err(CliError::usage(
            "--reason goes with --pause: unpausing clears the schedule's paused_reason",
        ));
    } else {
        ops::resume_schedule(c, id)?
    };
    let title = if pause {
        "Paused schedule"
    } else {
        "Unpaused schedule"
    };
    print_schedule(c, out, &s, Some(title));
    Ok(())
}

fn apply_schedule_opts(spec: &mut ScheduleSpec, o: &ScheduleOpts, stdin: &Stdin) -> CliResult<()> {
    if let Some(tz) = &o.timezone {
        spec.timezone = Some(tz.clone());
    }
    if let Some(q) = &o.queue {
        spec.queue = Some(q.clone());
    }
    if let Some(input) = json_arg_or_file(
        "--input",
        o.input.as_deref(),
        o.input_file.as_deref(),
        stdin,
    )? {
        spec.input = Some(input);
    }
    if let Some(t) = o.timeout {
        spec.timeout_ms = if t.is_zero() {
            None
        } else {
            Some(millis("--timeout", t)?)
        };
    }
    if let Some(m) = &o.metadata {
        spec.metadata = Some(json_arg("--metadata", m, stdin)?);
    }
    if let Some(p) = o.overlap {
        spec.overlap_policy = Some(
            match p {
                super::OverlapArg::Skip => "skip",
                super::OverlapArg::Allow => "allow",
            }
            .to_owned(),
        );
    }
    if let Some(w) = o.catchup_window {
        spec.catchup_window_ms = Some(millis("--catchup-window", w)?);
    }
    if o.paused {
        spec.paused = Some(true);
    }
    Ok(())
}

fn print_schedule(c: &Client, out: &Out, s: &Value, title: Option<&str>) {
    if !out.is_text() {
        out.doc(s);
        return;
    }
    if let Some(t) = title {
        out.line(out.bold(t));
    }
    let mut rows = vec![
        ("Schedule", text(s, "id").into_owned()),
        (
            "Cron",
            format!("{}  ({})", text(s, "cron"), text(s, "timezone")),
        ),
        ("Workflow", text(s, "workflow").into_owned()),
        ("Queue", text(s, "queue").into_owned()),
        (
            "State",
            out.status(if s["paused"] == true {
                "paused"
            } else {
                "active"
            }),
        ),
    ];
    if s["paused_reason"].is_string() {
        rows.push(("Paused reason", text(s, "paused_reason").into_owned()));
    }
    rows.extend([
        ("Next fire", out.time(&s["next_fire_at"])),
        ("Last fire", out.time(&s["last_fire_at"])),
        ("Last run", text(s, "last_run_id").into_owned()),
        ("Overlap", text(s, "overlap_policy").into_owned()),
        (
            "Catch-up",
            s["catchup_window_ms"]
                .as_i64()
                .map(human_duration)
                .unwrap_or_else(|| "-".into()),
        ),
    ]);
    if let Some(ms) = s["timeout_ms"].as_i64() {
        rows.push(("Run timeout", human_duration(ms)));
    }
    if !s["input"].is_null() {
        rows.push(("Input", payload(&s["input"])));
    }
    if !s["metadata"].is_null() {
        rows.push(("Metadata", payload(&s["metadata"])));
    }
    rows.push((
        "Dashboard",
        format!(
            "{}#/schedules?id={}",
            c.dashboard_url(),
            super::client::encode(id_of(s))
        ),
    ));
    out.card(&rows);
}

// ---------------------------------------------------------------------------
// worker / server / api / env
// ---------------------------------------------------------------------------

pub(super) fn worker_list(c: &Client, out: &Out) -> CliResult<()> {
    let v = ops::list_workers(c)?;
    let items = items_of(&v);
    out.list(&v, items);
    if out.is_text() {
        if items.is_empty() {
            out.line("No workers seen in the last few minutes.");
            return Ok(());
        }
        let rows: Vec<Vec<String>> = items
            .iter()
            .map(|w| {
                vec![
                    text(w, "worker_id").into_owned(),
                    text(w, "queue").into_owned(),
                    w["workflows"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(|n| sanitize(n, false))
                                .collect::<Vec<_>>()
                                .join(",")
                        })
                        .unwrap_or_default(),
                    compact(&w["active_leases"], 20),
                    out.time(&w["last_seen_at"]),
                    out.time(&w["first_seen_at"]),
                ]
            })
            .collect();
        out.table(
            &[
                "WORKER",
                "QUEUE",
                "WORKFLOWS",
                "LEASES",
                "LAST SEEN",
                "FIRST SEEN",
            ],
            &rows,
        );
    }
    Ok(())
}

/// `worker deregister`: `{released}` (the API's answer).
pub(super) fn worker_deregister(c: &Client, out: &Out, worker_id: &str) -> CliResult<()> {
    let v = ops::deregister_worker(c, worker_id)?;
    if !out.is_text() {
        out.doc(&v);
        return Ok(());
    }
    let released: Vec<String> = v["released"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|id| sanitize(id.as_str().unwrap_or_default(), false).into_owned())
        .collect();
    let worker = sanitize(worker_id, false);
    match released.len() {
        0 => out.line(format!(
            "Worker {worker} held no runs; nothing was released."
        )),
        n => {
            out.line(format!(
                "Released {n} run{} of worker {worker}; {} pending again:",
                if n == 1 { "" } else { "s" },
                if n == 1 { "it is" } else { "they are" },
            ));
            for id in &released {
                out.line(format!("  {id}"));
            }
        }
    }
    Ok(())
}

pub(super) fn server_status(c: &Client, out: &Out) -> CliResult<()> {
    let (v, error) = ops::server_status(c);
    if !out.is_text() {
        out.doc(&v);
    } else {
        let reach = if v["reachable"] == true {
            if v["ready"] == true && v["degraded"].is_string() {
                out.yellow("ok, degraded")
            } else if v["ready"] == true {
                out.status("ok")
            } else {
                out.red("reachable, not ready")
            }
        } else {
            out.red("unreachable")
        };
        let auth = match v["auth"].as_str() {
            Some("ok") => format!(
                "{} ({})",
                out.status("ok"),
                if c.has_token() {
                    "token accepted"
                } else {
                    "no token needed"
                }
            ),
            Some(other) => out.red(&format!(
                "{other} ({})",
                if c.has_token() {
                    "token refused"
                } else {
                    "a token is required"
                }
            )),
            None => "-".to_owned(),
        };
        let mut rows = vec![
            ("Server", format!("{}  {reach}", c.base_url())),
            ("Auth", auth),
        ];
        if let Some(reason) = v["degraded"].as_str() {
            rows.push(("Degraded", out.yellow(&sanitize(reason, false))));
        }
        if !v["version"].is_null() {
            rows.push(("Version", text(&v, "version").into_owned()));
            rows.push((
                "Uptime",
                v["uptime_ms"]
                    .as_i64()
                    .map(human_duration)
                    .unwrap_or_default(),
            ));
            let counts = [
                "pending",
                "running",
                "suspended",
                "completed",
                "failed",
                "cancelled",
            ]
            .iter()
            .map(|s| format!("{} {}", out.status(s), compact(&v["runs"][*s], 20)))
            .collect::<Vec<_>>()
            .join("  ");
            rows.push(("Runs", counts));
            rows.push(("Schedules", compact(&v["schedules"], 20)));
            rows.push(("Workers", compact(&v["workers"], 20)));
            rows.push(("Dashboard", c.dashboard_url()));
        }
        out.card(&rows);
    }
    match error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Prints JSON text as the server wrote it, re-indented for the format
/// (numbers untouched).
fn print_raw(out: &Out, raw: &str) {
    match out.format {
        Format::Text => out.println(json_text(reindent(raw, true))),
        Format::Json => out.println(reindent(raw, true)),
        Format::Jsonl => out.println(reindent(raw, false)),
        Format::None => {}
    }
}

pub(super) fn api(c: &Client, out: &Out, a: &ApiArgs) -> CliResult<()> {
    let method = Method::parse(&a.method).ok_or_else(|| {
        CliError::usage(format!(
            "unknown method {:?}: use GET, POST, PUT, PATCH, DELETE or HEAD",
            a.method
        ))
    })?;
    if !a.path.starts_with('/') {
        return Err(CliError::usage(format!(
            "PATH must start with / (e.g. /v1/stats), got {:?}",
            a.path
        )));
    }
    let stdin = Stdin::default();
    let body = a
        .data
        .as_deref()
        .map(|d| input::json_arg("--data", d, &stdin))
        .transpose()?
        .map(|raw| raw.get().to_owned());
    if body.is_some() && matches!(method, Method::Get | Method::Head | Method::Delete) {
        return Err(CliError::usage(format!(
            "{} requests take no --data",
            method.as_str()
        )));
    }
    let mut req = Request::new(method, a.path.clone()).hold(ops::MAX_POLL);
    req.body = body;
    if method == Method::Post && a.path.starts_with("/v1/runs/wait") {
        req.retry = Retry::Safe;
    }
    let resp = c.send(&req)?;
    // JSON is kept as the server's text (never parsed into numbers).
    let raw: Option<Box<RawValue>> = if resp.body.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        serde_json::from_slice(&resp.body).ok()
    };
    let body_text = || String::from_utf8_lossy(&resp.body).into_owned();
    let error = c.status_error(&req, &resp);
    if a.include {
        let body = match &raw {
            Some(r) => r.get().to_owned(),
            None if resp.body.is_empty() => "null".to_owned(),
            None => serde_json::to_string(&body_text()).expect("serialize JSON"),
        };
        let doc = format!(
            r#"{{"status":{},"content_type":{},"body":{body}}}"#,
            resp.status,
            serde_json::to_string(&resp.content_type).expect("serialize JSON"),
        );
        print_raw(out, &doc);
    } else if error.is_none() {
        match (&raw, out.format) {
            (_, Format::None) => {}
            (Some(r), _) => print_raw(out, r.get()),
            (None, Format::Text) if !resp.body.is_empty() => {
                out.print(&sanitize(&body_text(), true))
            }
            (None, _) if !resp.body.is_empty() => out.print(&body_text()),
            (None, _) => {}
        }
    }
    match error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

pub(super) fn env(out: &Out, cmd: EnvSub) -> CliResult<()> {
    let path = envconfig::config_path()?;
    let file = path.display().to_string();
    match cmd {
        EnvSub::List => {
            let config = envconfig::load(&path)?;
            let items: Vec<Value> = config
                .environments
                .iter()
                .map(|(name, e)| e.to_json(name))
                .collect();
            out.list(&json!({ "items": items, "config_file": file }), &items);
            if out.is_text() {
                if items.is_empty() {
                    out.line(format!("No environments in {file}."));
                } else {
                    let rows: Vec<Vec<String>> = config
                        .environments
                        .iter()
                        .map(|(name, e)| {
                            vec![
                                name.clone(),
                                e.url.as_deref().map_or_else(
                                    || "-".into(),
                                    |u| sanitize(u, false).into_owned(),
                                ),
                                token_description(e),
                            ]
                        })
                        .collect();
                    out.table(&["NAME", "URL", "TOKEN"], &rows);
                }
            }
        }
        EnvSub::Get(a) => {
            envconfig::check_name(&a.name)?;
            let config = envconfig::load(&path)?;
            let Some(e) = config.environments.get(&a.name) else {
                return Err(CliError::new(
                    Exit::NotFound,
                    "not_found",
                    format!("no environment {:?} in {file}", a.name),
                ));
            };
            out.doc(&e.to_json(&a.name));
            out.card(&[
                ("Name", a.name.clone()),
                (
                    "URL",
                    e.url
                        .as_deref()
                        .map_or_else(|| "-".into(), |u| sanitize(u, false).into_owned()),
                ),
                ("Token", token_description(e)),
                ("File", file),
            ]);
        }
        EnvSub::Set(a) => {
            envconfig::check_name(&a.name)?;
            if a.url.is_none() && a.token_file.is_none() && a.token.is_none() {
                return Err(CliError::usage(
                    "nothing to set: give --url, --token-file and/or --token",
                ));
            }
            let mut config = envconfig::load(&path)?;
            let entry = config.environments.entry(a.name.clone()).or_default();
            if let Some(url) = &a.url {
                entry.url = Some(super::client::normalize_base_url(url)?);
            }
            if let Some(p) = &a.token_file {
                let abs = std::path::absolute(p)
                    .map_err(|e| CliError::usage(format!("--token-file {}: {e}", p.display())))?;
                entry.token_file = Some(abs);
                entry.token = None;
            }
            if let Some(t) = &a.token {
                entry.token = Some(t.trim().to_owned());
                entry.token_file = None;
                output::write_stderr(&format!(
                    "warning: the token is stored in plain text in {file} (mode 0600); \
                     --token-file keeps it out of the config file"
                ));
            }
            let shown = entry.to_json(&a.name);
            envconfig::save(&path, &config)?;
            out.doc(&shown);
            out.line(format!("Saved environment {} in {file}", a.name));
        }
        EnvSub::Delete(a) => {
            envconfig::check_name(&a.name)?;
            let mut config = envconfig::load(&path)?;
            let Some(entry) = config.environments.get_mut(&a.name) else {
                return Err(CliError::new(
                    Exit::NotFound,
                    "not_found",
                    format!("no environment {:?} in {file}", a.name),
                ));
            };
            let key = match a.key {
                Some(EnvKey::Url) => {
                    entry.url = None;
                    Some("url")
                }
                Some(EnvKey::TokenFile) => {
                    entry.token_file = None;
                    Some("token_file")
                }
                Some(EnvKey::Token) => {
                    entry.token = None;
                    Some("token")
                }
                None => {
                    config.environments.remove(&a.name);
                    None
                }
            };
            envconfig::save(&path, &config)?;
            out.doc(&json!({ "deleted": true, "name": a.name, "key": key }));
            match key {
                Some(k) => out.line(format!("Removed {k} from environment {}", a.name)),
                None => out.line(format!("Deleted environment {}", a.name)),
            }
        }
    }
    Ok(())
}

fn token_description(e: &envconfig::EnvEntry) -> String {
    match (&e.token, &e.token_file) {
        (Some(_), _) => "stored in the config file".to_owned(),
        (None, Some(p)) => format!("from {}", sanitize(&p.display().to_string(), false)),
        (None, None) => "-".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_details_are_compact() {
        let data = json!({"workflow": "send-report", "queue": "default", "wake_at": null});
        assert_eq!(event_details(&data), "workflow=send-report queue=default");
        let data = json!({"attempt": 2, "error": {"name": "Error", "message": "boom"}});
        assert_eq!(event_details(&data), "attempt=2 error=\"Error: boom\"");
        assert_eq!(event_details(&Value::Null), "");
        let data = json!({"reason": "two words"});
        assert_eq!(event_details(&data), "reason=\"two words\"");
        let data = json!({"worker": "evil\x1b[2J", "why": "a \x1b]0;x\x07 b"});
        let shown = event_details(&data);
        assert!(!shown.chars().any(char::is_control), "{shown:?}");
    }

    #[test]
    fn history_lines() {
        let out = Out::plain(Format::Text);
        let e = json!({
            "id": 7, "run_id": "r", "type": "step.completed", "step_key": "build",
            "data": null, "at": "2026-09-25T12:00:01.250Z"
        });
        let origin = parse_time(&json!("2026-09-25T12:00:00.000Z"));
        let line = event_line(&out, &e, origin);
        assert_eq!(line, "   +1.250s  step.completed        build");
    }

    #[test]
    fn trees_render_with_branches() {
        let out = Out::plain(Format::Text);
        let leaf = |id: &str, step: &str, status: &str| {
            json!({"run": {"id": id, "workflow": "child", "status": status, "parent_step_key": step,
                   "created_at": "2026-09-25T12:00:00.000Z", "completed_at": "2026-09-25T12:00:01.000Z",
                   "error": {"name": "Error", "message": "boom"}}, "children": []})
        };
        let tree = json!({
            "run": {"id": "root", "workflow": "parent", "status": "completed",
                    "created_at": "2026-09-25T12:00:00.000Z", "completed_at": "2026-09-25T12:00:02.000Z"},
            "children": [leaf("a", "one", "completed"), leaf("b", "two", "failed")]
        });
        let mut lines = Vec::new();
        tree_lines(&out, &tree, "", true, true, &mut lines);
        assert_eq!(
            lines,
            vec![
                "parent  root  completed  took 2.0s",
                "├── child  [one]  a  completed  took 1.0s",
                "└── child  [two]  b  failed  Error: boom",
            ]
        );
        let mut sig = Vec::new();
        tree_signature(&tree, &mut sig);
        assert_eq!(sig.len(), 3);
    }

    #[test]
    fn what_suspended_runs_wait_for() {
        let mut out = Out::plain(Format::Text);
        out.now = parse_time(&json!("2026-09-25T12:00:00.000Z")).unwrap();
        let steps = json!({"items": [
            {"key": "fetch", "kind": "run", "status": "completed"},
            {"key": "approval", "kind": "signal", "status": "waiting", "signal": "decision",
             "wake_at": "2026-09-25T12:59:00.000Z"},
            {"key": "nap", "kind": "sleep", "status": "waiting", "wake_at": "2026-09-25T12:05:00.000Z"},
            {"key": "sub", "kind": "invoke", "status": "waiting", "child_run_id": "c1"},
            {"key": "call", "kind": "run", "status": "retrying", "wake_at": "2026-09-25T12:00:30.000Z"},
        ]});
        assert_eq!(
            waits(&out, &steps),
            [
                "signal \"decision\" (times out in 59m)",
                "sleep nap (until in 5m)",
                "child run c1 (step sub)",
                "retry of step call (at in 30s)",
            ]
        );
    }

    #[test]
    fn list_info_flags_pending_runs_without_a_worker() {
        let out = Out::plain(Format::Text);
        let workers = json!({"items": [{"queue": "default", "workflows": ["greet"]}]});
        let run =
            |workflow: &str| json!({"status": "pending", "workflow": workflow, "queue": "default"});
        assert_eq!(run_info(&out, &run("greet"), Some(&workers)), "");
        assert!(run_info(&out, &run("transcode"), Some(&workers)).contains("no worker"));
        assert_eq!(run_info(&out, &run("transcode"), None), "");
    }
}
