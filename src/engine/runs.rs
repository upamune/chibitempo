//! Run lifecycle inside write jobs: creation, terminal transitions (with child
//! cancellation and parent propagation), waking, and the client operations
//! `cancel`, `retry`, `delete` and `send_signal` (`docs/DESIGN.md` §4.1, §4.4).

use rusqlite::{OptionalExtension as _, params};
use uuid::Uuid;

use super::json::JsonObject;
use super::reads::{load_input, load_run, run_status};
use super::rows::{self, run_cols, run_from, step_size_sql, summary_cols};
use super::tx::{Stat, Tx};
use super::validate::add_ms;
use crate::error::{EngineError, Result};
use crate::model::*;

/// When a new run becomes claimable.
#[derive(Debug, Clone, Copy)]
pub(crate) enum StartAt {
    Now,
    /// Absolute time (epoch ms); a past time means now.
    At(i64),
    /// Delay from now in ms.
    Delay(i64),
}

/// Everything needed to insert a run (from `start_run`, `invoke_step` or a
/// schedule).
pub(crate) struct NewRun<'a> {
    pub(crate) workflow: &'a str,
    pub(crate) queue: &'a str,
    pub(crate) input: Option<&'a str>,
    pub(crate) metadata: Option<&'a str>,
    pub(crate) idempotency_key: Option<&'a str>,
    /// `(parent_run_id, parent_step_key)` of a child run.
    pub(crate) parent: Option<(&'a str, &'a str)>,
    pub(crate) schedule_id: Option<&'a str>,
    pub(crate) start: StartAt,
    pub(crate) timeout_ms: Option<i64>,
}

/// Starts a run, or returns the existing run with the same idempotency key.
pub(crate) fn start_run(tx: &mut Tx<'_>, new: &NewRun<'_>) -> Result<StartRunResponse> {
    if let Some(key) = new.idempotency_key {
        let existing = tx
            .conn
            .prepare_cached(concat!(
                "SELECT ",
                run_cols!(),
                " FROM ",
                run_from!(),
                " WHERE idempotency_key = ?1"
            ))?
            .query_row([key], rows::run)
            .optional()?;
        if let Some(run) = existing {
            // Keys are global. Returning a run of another workflow would hand
            // the caller a handle whose output has a different type, and the
            // run it asked for would silently never start.
            if run.summary.workflow != new.workflow {
                return Err(EngineError::IdempotencyConflict {
                    key: key.to_owned(),
                    run_id: run.summary.id,
                    workflow: run.summary.workflow,
                });
            }
            return Ok(StartRunResponse {
                run,
                created: false,
            });
        }
    }
    Ok(StartRunResponse {
        run: insert_run(tx, new)?,
        created: true,
    })
}

/// Inserts a new `pending` run. Event `run.created`.
pub(crate) fn insert_run(tx: &mut Tx<'_>, new: &NewRun<'_>) -> Result<Run> {
    let now = tx.now;
    let wake_at = match new.start {
        StartAt::Now => now,
        StartAt::At(at) => at.max(now),
        StartAt::Delay(delay) => add_ms(now, delay, "the start time")?,
    };
    let deadline_at = new
        .timeout_ms
        .map(|t| add_ms(wake_at, t, "the run deadline"))
        .transpose()?;
    let id = Uuid::now_v7().to_string();
    let (parent_run_id, parent_step_key) = new.parent.unzip();
    let mut run = tx
        .conn
        .prepare_cached(concat!(
            "INSERT INTO runs (id, workflow, queue, status, metadata, idempotency_key, \
             parent_run_id, parent_step_key, schedule_id, wake_at, timeout_ms, deadline_at, \
             created_at, updated_at) \
             VALUES (?1, ?2, ?3, 'pending', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12) \
             RETURNING ",
            summary_cols!()
        ))?
        .query_row(
            params![
                id,
                new.workflow,
                new.queue,
                new.metadata,
                new.idempotency_key,
                parent_run_id,
                parent_step_key,
                new.schedule_id,
                wake_at,
                new.timeout_ms,
                deadline_at,
                now,
            ],
            rows::run_without_payloads,
        )?;
    if let Some(input) = new.input {
        tx.conn
            .prepare_cached("INSERT INTO run_inputs (run_id, input) VALUES (?1, ?2)")?
            .execute((&id, input))?;
        run.input = Some(rows::json_text(input.to_owned())?);
    }
    let data = JsonObject::new()
        .str("workflow", new.workflow)
        .str("queue", new.queue)
        .time("wake_at", Some(wake_at))
        .finish();
    tx.event(&id, RunEventType::RunCreated, None, Some(&data))?;
    tx.notify_queue(new.queue);
    if let Some(deadline) = deadline_at {
        tx.timer_at(deadline);
    }
    tx.count(Stat::RunsCreated);
    Ok(run)
}

/// An [`ErrorInfo`] without stack or data, as JSON text.
pub(crate) fn error_json(name: &str, message: &str) -> String {
    JsonObject::new()
        .str("name", name)
        .str("message", message)
        .finish()
}

/// Reserves the run's next step resolution number (`steps.seq`, docs/DESIGN.md
/// §2). Called exactly once for every step that becomes `completed`,
/// `failed` or `timed_out`, in the transaction that resolves it.
pub(crate) fn next_step_seq(tx: &Tx<'_>, run_id: &str) -> Result<i64> {
    Ok(tx
        .conn
        .prepare_cached("UPDATE runs SET step_seq = step_seq + 1 WHERE id = ?1 RETURNING step_seq")?
        .query_row([run_id], |row| row.get(0))?)
}

/// How a run ends.
pub(crate) struct Finish<'a> {
    /// `completed`, `failed` or `cancelled`.
    pub(crate) status: RunStatus,
    pub(crate) output: Option<&'a str>,
    /// [`ErrorInfo`] as JSON text.
    pub(crate) error: Option<&'a str>,
    pub(crate) event: RunEventType,
    pub(crate) event_data: Option<&'a str>,
}

/// Moves a non-terminal run to a terminal state: clears timers and lease,
/// records the event, wakes `wait_run` callers, propagates the outcome to the
/// parent (§4.4) and, with `cascade_reason`, cancels all non-terminal
/// descendants. Returns `None` if the run is missing or already terminal.
pub(crate) fn finish_run(
    tx: &mut Tx<'_>,
    run_id: &str,
    finish: &Finish<'_>,
    cascade_reason: Option<&str>,
) -> Result<Option<RunSummary>> {
    let summary = tx
        .conn
        .prepare_cached(concat!(
            "UPDATE runs SET status = ?2, error = ?3, completed_at = ?4, \
             updated_at = ?4, wake_at = NULL, wake_pending = 0, lease_id = NULL, \
             lease_ms = NULL, lease_expires_at = NULL, deadline_at = NULL \
             WHERE id = ?1 AND status IN ('pending', 'running', 'suspended') \
             RETURNING ",
            summary_cols!()
        ))?
        .query_row(
            params![run_id, finish.status.as_str(), finish.error, tx.now],
            rows::run_summary,
        )
        .optional()?;
    let Some(summary) = summary else {
        return Ok(None);
    };
    if let Some(output) = finish.output {
        // A run that is not terminal has no output (`retry_run` removes it).
        tx.conn
            .prepare_cached("INSERT INTO run_outputs (run_id, output) VALUES (?1, ?2)")?
            .execute((run_id, output))?;
    }
    tx.event(run_id, finish.event, None, finish.event_data)?;
    tx.count(match finish.status {
        RunStatus::Completed => Stat::RunsCompleted,
        RunStatus::Cancelled => Stat::RunsCancelled,
        _ => Stat::RunsFailed,
    });
    tx.run_finished(run_id);
    propagate_to_parent(tx, &summary, finish.output, finish.error)?;
    if let Some(reason) = cascade_reason {
        cancel_descendants(tx, run_id, reason)?;
    }
    Ok(Some(summary))
}

/// Fails a non-terminal run that exceeded its timeout of `timeout_ms`
/// (`RunTimedOut`), cancelling its descendants. Returns whether the run was
/// still active.
pub(crate) fn time_out_run(tx: &mut Tx<'_>, run_id: &str, timeout_ms: i64) -> Result<bool> {
    let error = error_json(
        "RunTimedOut",
        &format!("run exceeded its timeout of {timeout_ms} ms"),
    );
    let data = JsonObject::new().int("timeout_ms", timeout_ms).finish();
    let finish = Finish {
        status: RunStatus::Failed,
        output: None,
        error: Some(&error),
        event: RunEventType::RunTimedOut,
        event_data: Some(&data),
    };
    let active = finish_run(tx, run_id, &finish, Some("parent run finished"))?.is_some();
    if active {
        tx.count(Stat::RunsTimedOut);
    }
    Ok(active)
}

/// Non-terminal descendants of a run, parents first (uses `runs_parent`).
///
/// The recursive step is a `CROSS JOIN`, which SQLite never reorders: the
/// tree is always the outer loop and every row is one `runs_parent` lookup.
/// With a plain `JOIN` the order depends on `sqlite_stat1`; statistics
/// gathered before any child run existed make the planner scan every child
/// run in the database once per tree row, on the writer thread.
pub(crate) const ACTIVE_DESCENDANTS_SQL: &str = "WITH RECURSIVE tree(id, status, depth) AS ( \
       SELECT id, status, 1 FROM runs WHERE parent_run_id = ?1 \
       UNION ALL \
       SELECT r.id, r.status, t.depth + 1 FROM tree t CROSS JOIN runs r \
       ON r.parent_run_id = t.id) \
     SELECT id FROM tree WHERE status IN ('pending', 'running', 'suspended') ORDER BY depth \
     LIMIT ?2";

/// Descendants one write job cancels itself, over all the runs it finishes
/// (a cancel, or a timer batch of timeouts). Beyond that a tree is
/// cancelled by the timer loop, in jobs of [`CASCADE_BATCH`]: a single job
/// cancelling tens of thousands of runs would hold the single writer (every
/// client and worker) for many seconds, as its cost grows faster than the
/// number of runs.
pub(crate) const CASCADE_INLINE: usize = 256;

/// Descendants cancelled per timer-loop job of a pending cascade.
pub(crate) const CASCADE_BATCH: usize = 500;

/// Up to `limit` non-terminal descendants of `root`, parents first.
fn active_descendants(tx: &Tx<'_>, root: &str, limit: usize) -> Result<Vec<String>> {
    Ok(tx
        .conn
        .prepare_cached(ACTIVE_DESCENDANTS_SQL)?
        .query_map(params![root, limit as i64], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Cancels every non-terminal descendant of `root` (children of children …),
/// parents before children: as many as the job's `cascade_budget` allows
/// ([`CASCADE_INLINE`] over all the runs one job finishes) now, the rest
/// (if any) through `cascade_pending`, which the timer loop works off with
/// [`continue_cascade`].
fn cancel_descendants(tx: &mut Tx<'_>, root: &str, reason: &str) -> Result<()> {
    let budget = tx.cascade_budget;
    let mut ids = active_descendants(tx, root, budget + 1)?;
    if ids.len() > budget {
        ids.truncate(budget);
        tx.conn
            .prepare_cached(
                "INSERT INTO cascade_pending (root_id, reason, created_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT (root_id) DO NOTHING",
            )?
            .execute(params![root, reason, tx.now])?;
        tx.timer_at(tx.now);
        tracing::info!(
            run_id = root,
            cancelled_now = ids.len(),
            "too many unfinished descendants for one write job; cancelling the rest in the background"
        );
    }
    tx.cascade_budget -= ids.len();
    cancel_runs(tx, &ids, reason)
}

/// One job of a pending cascade (the oldest): cancels up to `limit` more
/// descendants of its root and drops it once none is left. Returns whether
/// cascades remain pending.
pub(crate) fn continue_cascade(tx: &mut Tx<'_>, limit: usize) -> Result<bool> {
    let pending: Option<(String, String)> = tx
        .conn
        .prepare_cached(
            "SELECT root_id, reason FROM cascade_pending ORDER BY created_at, root_id LIMIT 1",
        )?
        .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let Some((root, reason)) = pending else {
        return Ok(false);
    };
    let ids = active_descendants(tx, &root, limit)?;
    cancel_runs(tx, &ids, &reason)?;
    if ids.len() < limit {
        tx.conn
            .prepare_cached("DELETE FROM cascade_pending WHERE root_id = ?1")?
            .execute([&root])?;
        tracing::info!(run_id = %root, "finished cancelling the descendants of the run");
    }
    Ok(tx
        .conn
        .prepare_cached("SELECT 1 FROM cascade_pending")?
        .exists([])?)
}

/// Whether the descendants of `run_id` are still being cancelled.
fn cascade_pending(tx: &Tx<'_>, run_id: &str) -> Result<bool> {
    Ok(tx
        .conn
        .prepare_cached("SELECT 1 FROM cascade_pending WHERE root_id = ?1")?
        .exists([run_id])?)
}

/// Cancels the runs `ids` (descendants of a finished run, parents first),
/// each without a cascade of its own: its descendants are cancelled as part
/// of the same tree.
fn cancel_runs(tx: &mut Tx<'_>, ids: &[String], reason: &str) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let error = error_json("RunCancelled", reason);
    let data = JsonObject::new().str("reason", reason).finish();
    let finish = Finish {
        status: RunStatus::Cancelled,
        output: None,
        error: Some(&error),
        event: RunEventType::RunCancelled,
        event_data: Some(&data),
    };
    for id in ids {
        finish_run(tx, id, &finish, None)?;
    }
    Ok(())
}

/// Resolves the parent's `invoke` step when a child run became terminal and
/// wakes the parent if it is still active (§4.4). The step is updated even if
/// the parent is terminal, so a later `retry_run` of the parent sees it.
fn propagate_to_parent(
    tx: &mut Tx<'_>,
    child: &RunSummary,
    output: Option<&str>,
    error_json: Option<&str>,
) -> Result<()> {
    let (Some(parent_id), Some(step_key)) = (&child.parent_run_id, &child.parent_step_key) else {
        return Ok(());
    };
    let step_error = match child.status {
        RunStatus::Completed => None,
        status => {
            let (name, verb) = if status == RunStatus::Cancelled {
                ("ChildRunCancelled", "was cancelled")
            } else {
                ("ChildRunFailed", "failed")
            };
            let detail = child.error.as_ref().map_or("", |e| e.message.as_str());
            let data = JsonObject::new()
                .str("child_run_id", &child.id)
                .raw("error", error_json.unwrap_or("null"))
                .finish();
            Some(
                JsonObject::new()
                    .str("name", name)
                    .str(
                        "message",
                        &format!("child run {} {verb}: {detail}", child.id),
                    )
                    .raw("data", &data)
                    .finish(),
            )
        }
    };
    let (status, output) = match step_error {
        None => (StepStatus::Completed, output),
        Some(_) => (StepStatus::Failed, None),
    };
    let waiting = tx
        .conn
        .prepare_cached(
            "SELECT 1 FROM steps WHERE run_id = ?1 AND key = ?2 AND kind = 'invoke' \
             AND status = 'waiting' AND child_run_id = ?3",
        )?
        .exists(params![parent_id, step_key, child.id])?;
    if !waiting {
        return Ok(());
    }
    let seq = next_step_seq(tx, parent_id)?;
    tx.conn
        .prepare_cached(
            "UPDATE steps SET status = ?3, output = ?4, error = ?5, completed_at = ?6, \
             updated_at = ?6, seq = ?7 WHERE run_id = ?1 AND key = ?2",
        )?
        .execute(params![
            parent_id,
            step_key,
            status.as_str(),
            output,
            step_error,
            tx.now,
            seq
        ])?;
    let (event, data) = match &step_error {
        None => (
            RunEventType::StepCompleted,
            JsonObject::new().str("child_run_id", &child.id).finish(),
        ),
        Some(error) => (
            RunEventType::StepFailed,
            JsonObject::new().raw("error", error).finish(),
        ),
    };
    tx.event(parent_id, event, Some(step_key), Some(&data))?;
    wake_run(tx, parent_id)
}

/// Wakes a run because something it waits for resolved (§4.4): a suspended
/// run becomes claimable now, a running run gets `wake_pending` so its next
/// `suspend_run` returns immediately; pending and terminal runs are left alone.
pub(crate) fn wake_run(tx: &mut Tx<'_>, run_id: &str) -> Result<()> {
    let woken = tx
        .conn
        .prepare_cached(
            "UPDATE runs SET \
               wake_at = CASE WHEN status = 'suspended' THEN MIN(COALESCE(wake_at, ?2), ?2) \
                         ELSE wake_at END, \
               wake_pending = CASE WHEN status = 'running' THEN 1 ELSE wake_pending END, \
               updated_at = ?2 \
             WHERE id = ?1 AND status IN ('suspended', 'running') \
             RETURNING status, queue",
        )?
        .query_row(params![run_id, tx.now], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .optional()?;
    if let Some((status, queue)) = woken
        && status == RunStatus::Suspended.as_str()
    {
        tx.notify_queue(&queue);
    }
    Ok(())
}

fn not_found(run_id: &str) -> EngineError {
    EngineError::not_found("run", run_id)
}

/// `cancel_run` (§4.1).
pub(crate) fn cancel_run(tx: &mut Tx<'_>, run_id: &str, reason: Option<&str>) -> Result<Run> {
    let status = run_status(tx.conn, run_id)?.ok_or_else(|| not_found(run_id))?;
    match status {
        RunStatus::Cancelled => {}
        RunStatus::Completed | RunStatus::Failed => {
            return Err(EngineError::InvalidState(format!(
                "run {run_id} is already {}",
                status.as_str()
            )));
        }
        RunStatus::Pending | RunStatus::Running | RunStatus::Suspended => {
            let error = error_json("RunCancelled", reason.unwrap_or("cancelled"));
            let data = JsonObject::new().opt_str("reason", reason).finish();
            let finish = Finish {
                status: RunStatus::Cancelled,
                output: None,
                error: Some(&error),
                event: RunEventType::RunCancelled,
                event_data: Some(&data),
            };
            finish_run(tx, run_id, &finish, Some("parent run cancelled"))?;
        }
    }
    load_run(tx.conn, run_id)?.ok_or_else(|| not_found(run_id))
}

/// `retry_run` (§4.1): re-queues a failed or cancelled run, dropping its
/// failed steps so they execute again.
///
/// Child runs are retried through their parent: the parent's `invoke` step
/// was resolved when the child finished, so a retried child's result would
/// reach nobody, and retrying the parent afterwards starts a fresh child that
/// repeats the work. A child whose parent no longer exists can be retried.
pub(crate) fn retry_run(tx: &mut Tx<'_>, run_id: &str) -> Result<Run> {
    let (status, timeout_ms, parent_run_id) = tx
        .conn
        .prepare_cached(
            "SELECT r.status, r.timeout_ms, p.id FROM runs r \
             LEFT JOIN runs p ON p.id = r.parent_run_id WHERE r.id = ?1",
        )?
        .query_row([run_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .optional()?
        .ok_or_else(|| not_found(run_id))?;
    if status != RunStatus::Failed.as_str() && status != RunStatus::Cancelled.as_str() {
        return Err(EngineError::InvalidState(format!(
            "only failed or cancelled runs can be retried; run {run_id} is {status}"
        )));
    }
    if let Some(parent) = parent_run_id {
        return Err(EngineError::InvalidState(format!(
            "run {run_id} is a child of run {parent}; retry the parent run instead"
        )));
    }
    // The cancellation would reach the children the retried run starts.
    if cascade_pending(tx, run_id)? {
        return Err(EngineError::InvalidState(format!(
            "the descendants of run {run_id} are still being cancelled; retry it once that \
             finished (usually within seconds)"
        )));
    }
    let now = tx.now;
    let deadline_at = timeout_ms
        .map(|t| add_ms(now, t, "the run deadline"))
        .transpose()?;
    tx.conn
        .prepare_cached("DELETE FROM run_outputs WHERE run_id = ?1")?
        .execute([run_id])?;
    let deleted = tx
        .conn
        .prepare_cached("DELETE FROM steps WHERE run_id = ?1 AND status = 'failed'")?
        .execute([run_id])?;
    if deleted > 0 {
        // Close the gaps in `seq` left by the deleted steps, keeping the order.
        tx.conn
            .prepare_cached(
                "UPDATE steps SET seq = kept.n FROM (SELECT id, \
                   row_number() OVER (ORDER BY seq) AS n FROM steps \
                   WHERE run_id = ?1 AND seq IS NOT NULL) AS kept \
                 WHERE steps.id = kept.id AND steps.seq <> kept.n",
            )?
            .execute([run_id])?;
    }
    let mut run = tx
        .conn
        .prepare_cached(concat!(
            "UPDATE runs SET status = 'pending', wake_at = ?2, wake_pending = 0, \
             error = NULL, completed_at = NULL, deadline_at = ?3, updated_at = ?2, \
             lease_expiries = 0, history_bytes = (SELECT COALESCE(SUM(",
            step_size_sql!(),
            "), 0) FROM steps WHERE run_id = ?1), \
             step_seq = (SELECT COUNT(seq) FROM steps WHERE run_id = ?1) \
             WHERE id = ?1 RETURNING ",
            summary_cols!()
        ))?
        .query_row(
            params![run_id, now, deadline_at],
            rows::run_without_payloads,
        )?;
    run.input = load_input(tx.conn, run_id)?;
    tx.event(run_id, RunEventType::RunRetried, None, None)?;
    tx.notify_queue(&run.summary.queue);
    if let Some(deadline) = deadline_at {
        tx.timer_at(deadline);
    }
    Ok(run)
}

/// `delete_run` (§4.1): only terminal runs; steps, signals and events go
/// with it (foreign key cascade).
pub(crate) fn delete_run(tx: &mut Tx<'_>, run_id: &str) -> Result<()> {
    let status = run_status(tx.conn, run_id)?.ok_or_else(|| not_found(run_id))?;
    if !status.is_terminal() {
        return Err(EngineError::InvalidState(format!(
            "run {run_id} is {}; cancel it before deleting it",
            status.as_str()
        )));
    }
    tx.conn
        .prepare_cached("DELETE FROM runs WHERE id = ?1")?
        .execute([run_id])?;
    // Let pending `wait_run` calls observe the deletion.
    tx.run_finished(run_id);
    Ok(())
}

/// A validated `send_signal` request.
pub(crate) struct SignalArgs<'a> {
    pub(crate) name: &'a str,
    pub(crate) payload: Option<&'a str>,
    pub(crate) idempotency_key: Option<&'a str>,
}

/// `send_signal` (§4.1): delivers to the oldest step waiting for this signal
/// name (waking the run) or buffers it. An idempotency key identifies one
/// signal of the run: sent again with the same name, whatever the payload,
/// the first delivery is returned (`duplicate`); with another name it is a
/// conflict, as a run's key reused for another workflow is.
pub(crate) fn send_signal(
    tx: &mut Tx<'_>,
    run_id: &str,
    signal: &SignalArgs<'_>,
) -> Result<SendSignalResponse> {
    let status = run_status(tx.conn, run_id)?.ok_or_else(|| not_found(run_id))?;
    // The key is checked before the run's state: a retry of a delivery that
    // let the run finish (its response lost) must still see that delivery.
    if let Some(key) = signal.idempotency_key {
        let duplicate = tx
            .conn
            .prepare_cached(
                "SELECT id, consumed_by_step, name FROM signals \
                 WHERE run_id = ?1 AND idempotency_key = ?2",
            )?
            .query_row([run_id, key], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get::<_, String>(2)?))
            })
            .optional()?;
        if let Some((signal_id, delivered_to_step, name)) = duplicate {
            // Not a retry of that signal but a different one under a reused
            // key: answering `duplicate` would silently drop it.
            if name != signal.name {
                return Err(EngineError::SignalIdempotencyConflict {
                    key: key.to_owned(),
                    name,
                    requested: signal.name.to_owned(),
                });
            }
            return Ok(SendSignalResponse {
                signal_id,
                delivered_to_step,
                duplicate: true,
            });
        }
    }
    if status.is_terminal() {
        return Err(EngineError::InvalidState(format!(
            "run {run_id} is {} and cannot receive signals",
            status.as_str()
        )));
    }
    // A wait whose timeout has passed is timed out (resolved at the next
    // claim), so it no longer accepts the signal.
    let step_key: Option<String> = tx
        .conn
        .prepare_cached(
            "SELECT key FROM steps WHERE run_id = ?1 AND kind = 'signal' AND status = 'waiting' \
             AND signal = ?2 AND (wake_at IS NULL OR wake_at > ?3) ORDER BY id LIMIT 1",
        )?
        .query_row(params![run_id, signal.name, tx.now], |row| row.get(0))
        .optional()?;
    let signal_id: i64 = tx
        .conn
        .prepare_cached(
            "INSERT INTO signals (run_id, name, payload, idempotency_key, consumed_by_step, \
             created_at, consumed_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
        )?
        .query_row(
            params![
                run_id,
                signal.name,
                signal.payload,
                signal.idempotency_key,
                step_key,
                tx.now,
                step_key.as_ref().map(|_| tx.now)
            ],
            |row| row.get(0),
        )?;
    let data = JsonObject::new()
        .str("name", signal.name)
        .opt_str("delivered_to_step", step_key.as_deref())
        .finish();
    tx.event(
        run_id,
        RunEventType::SignalReceived,
        step_key.as_deref(),
        Some(&data),
    )?;
    if let Some(key) = &step_key {
        let seq = next_step_seq(tx, run_id)?;
        tx.conn
            .prepare_cached(
                "UPDATE steps SET status = 'completed', output = ?3, completed_at = ?4, \
                 updated_at = ?4, seq = ?5 WHERE run_id = ?1 AND key = ?2",
            )?
            .execute(params![run_id, key, signal.payload, tx.now, seq])?;
        let data = JsonObject::new().str("signal", signal.name).finish();
        tx.event(run_id, RunEventType::StepCompleted, Some(key), Some(&data))?;
        wake_run(tx, run_id)?;
    }
    tx.count(Stat::SignalsReceived);
    Ok(SendSignalResponse {
        signal_id,
        delivered_to_step: step_key,
        duplicate: false,
    })
}
