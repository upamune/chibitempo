//! What each client command does and prints. The operations themselves live
//! in [`super::ops`]; this module picks them, handles waiting and following,
//! and renders the results for each output format.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::client::{Client, Method, Request, Retry};
use super::envconfig;
use super::error::{CliError, CliResult, Exit, truncate};
use super::input::{self, Stdin, format_timestamp, json_arg, json_arg_or_file, millis};
use super::ops::{self, BatchAction, ScheduleSpec, StartRun};
use super::output::{
    self, Format, Out, compact, error_text, human_duration, payload, span_ms, text,
};
use super::{
    ApiArgs, BatchArgs, CountArgs, DescribeArgs, EnvKey, EnvSub, ListArgs, ResultArgs, RunSub,
    ScheduleOpts, ScheduleSub, ShowArgs, SignalArgs, StartArgs, StepsArgs, TraceArgs, WaitArgs,
};

fn id_of(v: &Value) -> &str {
    v.get("id").and_then(Value::as_str).unwrap_or_default()
}

fn parse_time(v: &Value) -> Option<DateTime<Utc>> {
    v.as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc))
}

// ---------------------------------------------------------------------------
// run
// ---------------------------------------------------------------------------

pub(super) fn run(c: &Client, out: &Out, cmd: RunSub) -> CliResult<()> {
    let stdin = Stdin::default();
    match cmd {
        RunSub::Start(a) => {
            let v = ops::start_run(c, &start_request(&a, &stdin)?)?;
            print_started(out, &v);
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
        "Returned the existing run for this idempotency key"
    }));
    let mut rows = vec![
        ("Run ID", id_of(run).to_owned()),
        ("Workflow", text(run, "workflow").to_owned()),
        ("Queue", text(run, "queue").to_owned()),
        ("Status", out.status(text(run, "status"))),
    ];
    if let Some(wake) = run.get("wake_at").filter(|w| !w.is_null())
        && text(run, "status") == "pending"
        && parse_time(wake).is_some_and(|t| t > out.now + chrono::Duration::seconds(1))
    {
        rows.push(("Starts", out.time(wake)));
    }
    rows.push(("Dashboard", text(v, "dashboard_url").to_owned()));
    out.card(&rows);
}

fn run_describe(c: &Client, out: &Out, a: &DescribeArgs) -> CliResult<()> {
    let run = if a.summary {
        ops::get_run_summary(c, &a.run_id)?
    } else {
        ops::get_run(c, &a.run_id)?
    };
    if a.raw && out.is_text() {
        println!(
            "{}",
            serde_json::to_string_pretty(&run).expect("serialize JSON")
        );
        return Ok(());
    }
    if !out.is_text() {
        out.doc(&run);
        return Ok(());
    }
    let mut rows = vec![
        ("Run ID", id_of(&run).to_owned()),
        ("Workflow", text(&run, "workflow").to_owned()),
        ("Queue", text(&run, "queue").to_owned()),
        ("Status", out.status(text(&run, "status"))),
        ("Attempt", run["attempt"].to_string()),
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
    if !run["wake_at"].is_null() {
        rows.push(("Wakes", out.time(&run["wake_at"])));
    } else if text(&run, "status") == "suspended" {
        rows.push(("Wakes", "on a signal or child run".to_owned()));
    }
    if let Some(ms) = run["timeout_ms"].as_i64() {
        rows.push(("Timeout", human_duration(ms)));
    }
    if !run["deadline_at"].is_null() {
        rows.push(("Deadline", out.time(&run["deadline_at"])));
    }
    if !run["worker_id"].is_null() {
        rows.push(("Worker", text(&run, "worker_id").to_owned()));
    }
    if !run["lease_expires_at"].is_null() {
        rows.push(("Lease until", out.time(&run["lease_expires_at"])));
    }
    if !run["idempotency_key"].is_null() {
        rows.push(("Idem. key", text(&run, "idempotency_key").to_owned()));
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
        rows.push(("Schedule", text(&run, "schedule_id").to_owned()));
    }
    if !run["metadata"].is_null() {
        rows.push(("Metadata", payload(&run["metadata"])));
    }
    if !a.summary {
        rows.push(("Input", payload(&run["input"])));
        if text(&run, "status") == "completed" {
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
    let doc = json!({ "items": items, "next_cursor": next });
    out.list(&doc, &items);
    if out.is_text() {
        let rows: Vec<Vec<String>> = items
            .iter()
            .map(|r| {
                vec![
                    id_of(r).to_owned(),
                    text(r, "workflow").to_owned(),
                    text(r, "queue").to_owned(),
                    out.status(text(r, "status")),
                    r["attempt"].to_string(),
                    out.time(&r["created_at"]),
                    run_info(out, r),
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
        if a.all {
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

/// A short note about a run for tables: its error, when it wakes, or how
/// long it took.
fn run_info(out: &Out, r: &Value) -> String {
    match text(r, "status") {
        "failed" | "cancelled" => truncate(&error_text(&r["error"]), 60),
        "completed" => span_ms(&r["created_at"], &r["completed_at"])
            .map(|ms| format!("took {}", human_duration(ms)))
            .unwrap_or_default(),
        "pending" | "suspended" if !r["wake_at"].is_null() => {
            let at = parse_time(&r["wake_at"]);
            if at.is_some_and(|t| t > out.now) {
                format!("wakes {}", out.time(&r["wake_at"]))
            } else {
                String::new()
            }
        }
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
        out.line(format!("{} {}", out.bold("Workflow"), w));
    }
    out.line(format!("{} {}", out.bold("Total"), v["total"]));
    let rows: Vec<Vec<String>> = STATUSES
        .iter()
        .map(|s| vec![format!("  {}", out.status(s)), v["counts"][*s].to_string()])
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
                let mut row = vec![text(w, "workflow").to_owned(), w["total"].to_string()];
                row.extend(STATUSES.iter().map(|s| w["counts"][*s].to_string()));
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
        out.red(ty)
    } else if ty.ends_with("completed") {
        out.green(ty)
    } else if ty == "run.cancelled" || ty == "step.retry_scheduled" {
        out.yellow(ty)
    } else {
        ty.to_owned()
    };
    let pad = " ".repeat(21usize.saturating_sub(ty.chars().count()));
    let step = e["step_key"].as_str().unwrap_or_default();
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
                Value::String(s) if !s.contains(char::is_whitespace) && !s.is_empty() => s.clone(),
                Value::String(s) => format!("{s:?}"),
                Value::Object(o) if o.contains_key("name") && o.contains_key("message") => {
                    format!("{:?}", error_text(v))
                }
                other => compact(other, 60),
            };
            format!("{k}={value}")
        })
        .collect();
    truncate(&parts.join(" "), 160)
}

/// Follows a run's history until the run is terminal, printing events as
/// they arrive (text: lines, jsonl: one event per line). Returns the final
/// run and, with `collect`, all events seen.
fn follow(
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
            return Err(c.deadline_error().with("run_id", run_id));
        }
        let body = json!({ "run_ids": [run_id], "timeout_ms": wait.as_millis() as u64 });
        let w = c.call(
            &Request::post("/v1/runs/wait", Some(body.to_string()))
                .retry(Retry::Safe)
                .hold(wait),
        )?;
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
    let started = ops::start_run(c, &start_request(a, stdin)?)?;
    let run = &started["run"];
    let run_id = id_of(run).to_owned();
    if out.is_text() {
        let created = started["created"].as_bool().unwrap_or(true);
        out.line(format!(
            "{} {run_id}  ({} on {})",
            out.bold(if created {
                "Running"
            } else {
                "Following existing run"
            }),
            text(run, "workflow"),
            text(run, "queue")
        ));
        out.line(format!("{} {}", out.dim("Dashboard"), c.run_url(&run_id)));
        out.line("");
    }
    let origin = parse_time(&run["created_at"]);
    let (fin, _) = follow(c, out, &run_id, None, origin, false).map_err(|e| {
        if e.exit == Exit::Timeout {
            e.with(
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
    let mut rows = vec![("Status", out.status(text(run, "status")))];
    if let Some(ms) = span_ms(&run["created_at"], &run["completed_at"]) {
        rows.push(("Duration", human_duration(ms)));
    }
    if text(run, "status") == "completed" {
        rows.push(("Output", payload(&run["output"])));
    } else {
        rows.push(("Error", out.red(&error_text(&run["error"]))));
    }
    out.card(&rows);
}

/// `Ok` for a completed run, the run's failure otherwise.
fn finish(run: &Value) -> CliResult<()> {
    if text(run, "status") == "completed" {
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
            out.doc(&json!({ "items": events, "next_after": null }));
        }
        return Ok(());
    }
    let max = a.limit.unwrap_or(ops::LIST_CAP);
    let (events, next) = ops::list_events_upto(c, &a.run_id, a.after, max)?;
    let doc = json!({ "items": events, "next_after": next });
    out.list(&doc, &events);
    for e in &events {
        out.line(event_line(out, e, origin));
    }
    if out.is_text() && events.is_empty() {
        out.line("No events.");
    }
    if let Some(n) = next {
        out.note(format!("more events: --after {n}"));
    }
    Ok(())
}

fn run_result(c: &Client, out: &Out, a: &ResultArgs) -> CliResult<()> {
    let w = ops::wait_runs(c, std::slice::from_ref(&a.run_id), a.timeout)?;
    if let Some(e) = w.error() {
        return Err(e);
    }
    let run = &w.runs[0];
    match out.format {
        Format::Text => println!(
            "{}",
            serde_json::to_string_pretty(&run["output"]).expect("serialize JSON")
        ),
        _ => out.doc(&run["output"]),
    }
    Ok(())
}

fn run_wait(c: &Client, out: &Out, a: &WaitArgs) -> CliResult<()> {
    let w = ops::wait_runs(c, &a.run_ids, a.timeout)?;
    out.doc(&w.to_json());
    if out.is_text() {
        let mut rows: Vec<Vec<String>> = w
            .runs
            .iter()
            .map(|r| {
                let result = if text(r, "status") == "completed" {
                    compact(&r["output"], 60)
                } else {
                    truncate(&error_text(&r["error"]), 60)
                };
                vec![
                    id_of(r).to_owned(),
                    text(r, "workflow").to_owned(),
                    out.status(text(r, "status")),
                    result,
                ]
            })
            .collect();
        rows.extend(
            w.missing
                .iter()
                .map(|id| vec![id.clone(), "-".into(), out.red("not found"), String::new()]),
        );
        rows.extend(w.pending.iter().map(|id| {
            vec![
                id.clone(),
                "-".into(),
                "unfinished".into(),
                "still running when the wait ended".into(),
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
            "run {verb}: give run ids, or select runs with --status / --workflow / --queue / \
             --schedule / --parent and confirm with --yes"
        )));
    }
    if a.run_ids.len() == 1 && !a.dry_run {
        let v = action.apply(c, &a.run_ids[0])?;
        if !out.is_text() {
            out.doc(&v);
        } else if matches!(action, BatchAction::Delete) {
            out.line(format!("Deleted run {}", a.run_ids[0]));
        } else {
            out.line(format!(
                "{} run {}: now {}",
                match action {
                    BatchAction::Cancel { .. } => "Cancelled",
                    _ => "Retrying",
                },
                id_of(&v),
                out.status(text(&v, "status"))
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
        let rows: Vec<Vec<String>> = report["results"]
            .as_array()
            .map(|rs| {
                rs.iter()
                    .map(|r| {
                        let result = if a.dry_run || r["ok"] == true {
                            out.status(text(r, "status"))
                        } else {
                            out.red(&format!(
                                "{} ({})",
                                text(&r["error"], "message"),
                                text(&r["error"], "code")
                            ))
                        };
                        vec![
                            text(r, "run_id").to_owned(),
                            text(r, "workflow").to_owned(),
                            result,
                        ]
                    })
                    .collect()
            })
            .unwrap_or_default();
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
    if !out.is_text() {
        out.doc(&v);
        return Ok(());
    }
    let what = match v["delivered_to_step"].as_str() {
        Some(step) => format!("delivered to step {step}"),
        None => "buffered until the run waits for it".to_owned(),
    };
    let dup = if v["duplicate"] == true {
        " (duplicate: already sent with this key)"
    } else {
        ""
    };
    out.line(format!(
        "Signal {:?} sent to run {}: {what}{dup}",
        a.name, a.run_id
    ));
    Ok(())
}

fn run_steps(c: &Client, out: &Out, a: &StepsArgs) -> CliResult<()> {
    let v = ops::list_steps(c, &a.run_id, a.after_seq)?;
    let items = v["items"].as_array().cloned().unwrap_or_default();
    out.list(&v, &items);
    if !out.is_text() {
        return Ok(());
    }
    if items.is_empty() {
        out.line("No steps.");
        return Ok(());
    }
    let rows: Vec<Vec<String>> = items
        .iter()
        .map(|s| {
            let detail = match (text(s, "kind"), text(s, "status")) {
                (_, "completed") if s["kind"] == "invoke" => {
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
            };
            vec![
                s["seq"]
                    .as_i64()
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "-".into()),
                text(s, "key").to_owned(),
                text(s, "kind").to_owned(),
                out.status(text(s, "status")),
                s["attempts"].to_string(),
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
    let extra = match status {
        "failed" | "cancelled" => out.red(&truncate(&error_text(&run["error"]), 60)),
        "completed" => span_ms(&run["created_at"], &run["completed_at"])
            .map(|ms| format!("took {}", human_duration(ms)))
            .unwrap_or_default(),
        _ => format!("since {}", out.time(&run["created_at"])),
    };
    let step = run["parent_step_key"]
        .as_str()
        .filter(|_| !root)
        .map(|k| format!("  [{k}]"))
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
            out.bold(text(run, "workflow")),
            id_of(run),
            out.status(status)
        )
        .trim_end()
        .to_owned(),
    );
    let kids = node["children"].as_array().cloned().unwrap_or_default();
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
        text(&node["run"], "status").to_owned(),
    ));
    if let Some(kids) = node["children"].as_array() {
        for kid in kids {
            tree_signature(kid, sig);
        }
    }
}

fn run_trace(c: &Client, out: &Out, a: &TraceArgs) -> CliResult<()> {
    let mut drawn_lines = 0;
    let mut last_sig = Vec::new();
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
                        print!("\x1b[{drawn_lines}A\x1b[J");
                    } else if drawn_lines > 0 {
                        println!();
                    }
                    for l in &lines {
                        println!("{l}");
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
        let body = json!({ "run_ids": [a.run_id], "timeout_ms": wait.as_millis() as u64 });
        let w = c.call(
            &Request::post("/v1/runs/wait", Some(body.to_string()))
                .retry(Retry::Safe)
                .hold(wait),
        )?;
        // The root finished: give the tree a moment, it is re-read next.
        if w["runs"].as_array().is_some_and(|r| !r.is_empty()) {
            std::thread::sleep(Duration::from_millis(200).min(wait));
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
            let existing = ops::get_schedule(c, &a.schedule_id)?;
            let mut spec = ScheduleSpec::from_schedule(&existing);
            if let Some(cron) = &a.cron {
                spec.cron = cron.clone();
            }
            if let Some(w) = &a.workflow {
                spec.workflow = w.clone();
            }
            apply_schedule_opts(&mut spec, &a.opts, &stdin)?;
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
            let items = v["items"].as_array().cloned().unwrap_or_default();
            out.list(&v, &items);
            if out.is_text() {
                if items.is_empty() {
                    out.line("No schedules.");
                }
                let rows: Vec<Vec<String>> = items
                    .iter()
                    .map(|s| {
                        vec![
                            id_of(s).to_owned(),
                            text(s, "cron").to_owned(),
                            text(s, "timezone").to_owned(),
                            text(s, "workflow").to_owned(),
                            out.status(if s["paused"] == true {
                                "paused"
                            } else {
                                "active"
                            }),
                            out.time(&s["next_fire_at"]),
                            text(s, "last_run_id").to_owned(),
                        ]
                    })
                    .collect();
                if !rows.is_empty() {
                    out.table(
                        &[
                            "SCHEDULE",
                            "CRON",
                            "TIME ZONE",
                            "WORKFLOW",
                            "STATE",
                            "NEXT FIRE",
                            "LAST RUN",
                        ],
                        &rows,
                    );
                }
            }
        }
        ScheduleSub::Delete(a) => {
            let v = ops::delete_schedule(c, &a.schedule_id)?;
            out.doc(&v);
            out.line(format!("Deleted schedule {}", a.schedule_id));
        }
        ScheduleSub::Toggle(a) => {
            let s = if a.pause {
                ops::pause_schedule(c, &a.schedule_id)?
            } else {
                ops::resume_schedule(c, &a.schedule_id)?
            };
            let reason = a
                .reason
                .as_deref()
                .map(|r| format!(" (reason: {r})"))
                .unwrap_or_default();
            let title = format!(
                "{} schedule{reason}",
                if a.pause { "Paused" } else { "Unpaused" }
            );
            print_schedule(c, out, &s, Some(&title));
        }
        ScheduleSub::Trigger(a) => {
            let v = ops::trigger_schedule(c, &a.schedule_id)?;
            print_started(out, &v);
        }
    }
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
        ("Schedule", id_of(s).to_owned()),
        (
            "Cron",
            format!("{}  ({})", text(s, "cron"), text(s, "timezone")),
        ),
        ("Workflow", text(s, "workflow").to_owned()),
        ("Queue", text(s, "queue").to_owned()),
        (
            "State",
            out.status(if s["paused"] == true {
                "paused"
            } else {
                "active"
            }),
        ),
        ("Next fire", out.time(&s["next_fire_at"])),
        ("Last fire", out.time(&s["last_fire_at"])),
        ("Last run", text(s, "last_run_id").to_owned()),
        ("Overlap", text(s, "overlap_policy").to_owned()),
        (
            "Catch-up",
            s["catchup_window_ms"]
                .as_i64()
                .map(human_duration)
                .unwrap_or_else(|| "-".into()),
        ),
    ];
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
    let items = v["items"].as_array().cloned().unwrap_or_default();
    out.list(&v, &items);
    if out.is_text() {
        if items.is_empty() {
            out.line("No workers seen in the last few minutes.");
            return Ok(());
        }
        let rows: Vec<Vec<String>> = items
            .iter()
            .map(|w| {
                vec![
                    text(w, "worker_id").to_owned(),
                    text(w, "queue").to_owned(),
                    w["workflows"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join(",")
                        })
                        .unwrap_or_default(),
                    w["active_leases"].to_string(),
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

pub(super) fn server_status(c: &Client, out: &Out) -> CliResult<()> {
    let (v, error) = ops::server_status(c);
    if !out.is_text() {
        out.doc(&v);
    } else {
        let reach = if v["reachable"] == true {
            if v["ready"] == true {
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
        if !v["version"].is_null() {
            rows.push(("Version", text(&v, "version").to_owned()));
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
            .map(|s| format!("{} {}", out.status(s), v["runs"][*s]))
            .collect::<Vec<_>>()
            .join("  ");
            rows.push(("Runs", counts));
            rows.push(("Schedules", v["schedules"].to_string()));
            rows.push(("Workers", v["workers"].to_string()));
            rows.push(("Dashboard", c.dashboard_url()));
        }
        out.card(&rows);
    }
    match error {
        Some(e) => Err(e),
        None => Ok(()),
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
    let parsed: Option<Value> = if resp.body.is_empty() {
        None
    } else {
        serde_json::from_slice(&resp.body).ok()
    };
    let body_text = || String::from_utf8_lossy(&resp.body).into_owned();
    if a.include {
        let doc = json!({
            "status": resp.status,
            "content_type": resp.content_type,
            "body": parsed.clone().unwrap_or_else(|| if resp.body.is_empty() { Value::Null } else { Value::from(body_text()) }),
        });
        match out.format {
            Format::Text => println!(
                "{}",
                serde_json::to_string_pretty(&doc).expect("serialize JSON")
            ),
            _ => out.doc(&doc),
        }
    } else if resp.status < 400 {
        match (&parsed, out.format) {
            (_, Format::None) => {}
            (Some(v), Format::Text) => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(v).expect("serialize JSON")
                )
            }
            (Some(v), _) => out.doc(v),
            (None, _) if !resp.body.is_empty() => print!("{}", body_text()),
            (None, _) => {}
        }
    }
    if resp.status >= 400 {
        return Err(CliError::from_response(resp.status, &resp.body));
    }
    Ok(())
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
                                e.url.clone().unwrap_or_else(|| "-".into()),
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
                ("URL", e.url.clone().unwrap_or_else(|| "-".into())),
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
                eprintln!(
                    "warning: the token is stored in plain text in {file} (mode 0600); \
                     --token-file keeps it out of the config file"
                );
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
        (None, Some(p)) => format!("from {}", p.display()),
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
}
