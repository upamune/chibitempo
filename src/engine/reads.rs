//! Read-only queries. Used on the reader pool and, where noted, inside write
//! jobs.

use rusqlite::types::ToSql;
use rusqlite::{Connection, OptionalExtension as _, params, params_from_iter};

use super::budget::Reservation;
use super::rows::{
    self, event_cols, run_cols, run_from, schedule_cols, step_cols, step_size_sql, summary_cols,
};
use crate::error::{EngineError, Result};
use crate::model::*;

/// Loads a full run (with payloads).
pub(crate) fn load_run(conn: &Connection, run_id: &str) -> Result<Option<Run>> {
    Ok(conn
        .prepare_cached(concat!(
            "SELECT ",
            run_cols!(),
            " FROM ",
            run_from!(),
            " WHERE id = ?1"
        ))?
        .query_row([run_id], rows::run)
        .optional()?)
}

/// The input of a run (kept in `run_inputs`), `None` if it has none.
pub(crate) fn load_input(conn: &Connection, run_id: &str) -> Result<Option<JsonValue>> {
    Ok(conn
        .prepare_cached("SELECT input FROM run_inputs WHERE run_id = ?1")?
        .query_row([run_id], |row| rows::json_text(row.get(0)?))
        .optional()?)
}

/// Current status of a run, `None` if it does not exist.
pub(crate) fn run_status(conn: &Connection, run_id: &str) -> Result<Option<RunStatus>> {
    let status: Option<String> = conn
        .prepare_cached("SELECT status FROM runs WHERE id = ?1")?
        .query_row([run_id], |row| row.get(0))
        .optional()?;
    status
        .map(|s| {
            RunStatus::parse(&s)
                .ok_or_else(|| EngineError::Internal(anyhow::anyhow!("unknown run status {s:?}")))
        })
        .transpose()
}

/// The summary of a run (no payloads), `None` if it does not exist.
pub(crate) fn load_summary(conn: &Connection, run_id: &str) -> Result<Option<RunSummary>> {
    Ok(conn
        .prepare_cached(concat!(
            "SELECT ",
            summary_cols!(),
            " FROM runs WHERE id = ?1"
        ))?
        .query_row([run_id], rows::run_summary)
        .optional()?)
}

/// The missing and the terminal runs among the ids in the JSON array `?1`
/// (one index lookup each): their id, status (`NULL` if missing) and size
/// in a response, in array order. Other runs are left out.
///
/// The size is the run's payloads (input, output, error, metadata) plus a
/// fixed allowance for its other fields. `octet_length` of a column is read
/// from the record header, so the payloads themselves are not read: a run
/// is loaded only once its size has been reserved.
pub(crate) const FINISHED_STATUS_SQL: &str = "SELECT j.value, r.status, \
       512 + COALESCE(octet_length(r.error), 0) + COALESCE(octet_length(r.metadata), 0) \
       + COALESCE((SELECT octet_length(output) FROM run_outputs WHERE run_id = r.id), 0) \
       + COALESCE((SELECT octet_length(input) FROM run_inputs WHERE run_id = r.id), 0) \
     FROM json_each(?1) AS j \
     LEFT JOIN runs AS r ON r.id = j.value \
     WHERE r.id IS NULL OR r.status IN ('completed', 'failed', 'cancelled')";

/// What [`finished_runs`] found.
#[derive(Debug, Default)]
pub(crate) struct Finished {
    /// Terminal runs, with payloads.
    pub(crate) runs: Vec<Run>,
    /// Ids of runs that do not exist.
    pub(crate) missing: Vec<String>,
    /// A terminal run was left out because the server-wide budget had no
    /// room. Once set, terminal runs are skipped without trying the budget
    /// again (missing ids are still collected).
    pub(crate) budget_exhausted: bool,
}

/// Sorts the runs among `ids` into terminal ones (full) and missing ones;
/// others are skipped. A terminal run is taken only while its payloads fit
/// into `limit` bytes (which it reduces) and into `reservation` (the
/// server-wide budget), except that `limit` always admits the first one
/// when `take_one` is set; the rest is left for the caller's next request.
/// Runs are sized in SQL and loaded only once reserved: one that does not
/// fit costs no allocation.
pub(crate) fn finished_runs(
    conn: &Connection,
    ids: &[String],
    limit: &mut usize,
    mut take_one: bool,
    reservation: &mut Reservation,
    out: &mut Finished,
) -> Result<()> {
    let list = serde_json::to_string(ids)?;
    let found = conn
        .prepare_cached(FINISHED_STATUS_SQL)?
        .query_map([list], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, status, size) in found {
        if status.is_none() {
            out.missing.push(id);
            continue;
        }
        if out.budget_exhausted || (*limit == 0 && !take_one) {
            continue;
        }
        let bytes = usize::try_from(size).unwrap_or(usize::MAX);
        if bytes > *limit && !take_one {
            *limit = 0;
            continue;
        }
        if !reservation.try_add(size) {
            out.budget_exhausted = true;
            continue;
        }
        // Gone between the two statements: the next request reports it.
        let Some(run) = load_run(conn, &id)? else {
            reservation.give_back(size);
            continue;
        };
        *limit = limit.saturating_sub(bytes);
        take_one = false;
        out.runs.push(run);
    }
    Ok(())
}

fn ensure_run_exists(conn: &Connection, run_id: &str) -> Result<()> {
    let exists = conn
        .prepare_cached("SELECT 1 FROM runs WHERE id = ?1")?
        .exists([run_id])?;
    if exists {
        Ok(())
    } else {
        Err(EngineError::not_found("run", run_id))
    }
}

/// Validated `list_runs` parameters.
pub(crate) struct RunFilter {
    /// Runs in any of these statuses (see [`status_set`]); empty: any status.
    pub(crate) statuses: Vec<RunStatus>,
    pub(crate) workflow: Option<String>,
    pub(crate) queue: Option<String>,
    pub(crate) schedule_id: Option<String>,
    pub(crate) parent_run_id: Option<String>,
    /// Exclusive upper bound on the run id (the previous page's last id).
    pub(crate) before_id: Option<String>,
    pub(crate) limit: u32,
}

/// A status filter without duplicates, in [`RunStatus::ALL`] order; empty
/// (no filter) when it names every status.
pub(crate) fn status_set(mut statuses: Vec<RunStatus>) -> Vec<RunStatus> {
    statuses.sort_by_key(|s| RunStatus::ALL.iter().position(|a| a == s));
    statuses.dedup();
    if statuses.len() == RunStatus::ALL.len() {
        statuses.clear();
    }
    statuses
}

/// The `list_runs` query for the given `column = ?` / `id < ?` conditions
/// (combined with AND), newest first, with the page size as last parameter.
///
/// With `arms > 1` the query is repeated `arms` times, taking the
/// parameters of each arm in turn (one arm per status), and the arms are
/// merged in id order. Each arm walks an index in id order, so a page reads
/// about `limit` rows however many runs match, where `status IN (…)` would
/// read and sort all of them.
pub(crate) fn list_runs_sql(conditions: &[&str], arms: usize) -> String {
    let mut arm = String::from(concat!("SELECT ", summary_cols!(), " FROM runs"));
    for (i, condition) in conditions.iter().enumerate() {
        arm.push_str(if i == 0 { " WHERE " } else { " AND " });
        arm.push_str(condition);
    }
    let mut sql = vec![arm; arms.max(1)].join(" UNION ALL ");
    sql.push_str(" ORDER BY id DESC LIMIT ?");
    sql
}

/// Runs newest first, filtered and paginated by id.
pub(crate) fn list_runs(conn: &Connection, filter: &RunFilter) -> Result<RunList> {
    let conditions: [(&str, Option<&dyn ToSql>); 5] = [
        (
            "workflow = ?",
            filter.workflow.as_ref().map(|s| s as &dyn ToSql),
        ),
        ("queue = ?", filter.queue.as_ref().map(|s| s as &dyn ToSql)),
        (
            "schedule_id = ?",
            filter.schedule_id.as_ref().map(|s| s as &dyn ToSql),
        ),
        (
            "parent_run_id = ?",
            filter.parent_run_id.as_ref().map(|s| s as &dyn ToSql),
        ),
        ("id < ?", filter.before_id.as_ref().map(|s| s as &dyn ToSql)),
    ];
    let mut active = Vec::with_capacity(conditions.len() + 1);
    let mut values = Vec::with_capacity(conditions.len());
    if !filter.statuses.is_empty() {
        active.push("status = ?");
    }
    for (condition, value) in conditions {
        if let Some(value) = value {
            active.push(condition);
            values.push(value);
        }
    }
    // One arm per status, or a single arm without a status condition.
    let statuses: Vec<&str> = filter.statuses.iter().map(|s| s.as_str()).collect();
    let arms = statuses.len().max(1);
    let mut args: Vec<&dyn ToSql> = Vec::with_capacity(arms * (values.len() + 1) + 1);
    for arm in 0..arms {
        if let Some(status) = statuses.get(arm) {
            args.push(status);
        }
        args.extend(values.iter().copied());
    }
    let sql = list_runs_sql(&active, arms);
    let fetch = i64::from(filter.limit) + 1;
    args.push(&fetch);
    // 2^5 combinations of the other filters times 1-5 arms: the frequent
    // ones are served by the statement cache.
    let mut items = conn
        .prepare_cached(&sql)?
        .query_map(params_from_iter(args), rows::run_summary)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next_cursor = if items.len() > filter.limit as usize {
        items.truncate(filter.limit as usize);
        items.last().map(|r| r.id.clone())
    } else {
        None
    };
    Ok(RunList { items, next_cursor })
}

/// All steps of an existing run, in creation order. Also used inside write
/// jobs, where the run is known to exist.
pub(crate) fn run_steps(conn: &Connection, run_id: &str) -> Result<Vec<Step>> {
    Ok(conn
        .prepare_cached(concat!(
            "SELECT ",
            step_cols!(),
            " FROM steps WHERE run_id = ?1 ORDER BY id"
        ))?
        .query_map([run_id], rows::step)?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The steps of run `?1` with `seq > ?2`, in `seq` order: a range scan of
/// the `steps_seq` index.
pub(crate) const STEPS_AFTER_SEQ_SQL: &str = concat!(
    "SELECT ",
    step_cols!(),
    " FROM steps WHERE run_id = ?1 AND seq > ?2 ORDER BY seq"
);

/// Size of what [`STEPS_AFTER_SEQ_SQL`] returns, counted like
/// `runs.history_bytes` (from the record headers: no payload is read).
pub(crate) const STEPS_AFTER_SEQ_SIZE_SQL: &str = concat!(
    "SELECT COALESCE(SUM(",
    step_size_sql!(),
    "), 0) FROM steps WHERE run_id = ?1 AND seq > ?2"
);

/// A step status filter without duplicates, in [`StepStatus::ALL`] order;
/// empty (no filter) when it names every status.
pub(crate) fn step_status_set(mut statuses: Vec<StepStatus>) -> Vec<StepStatus> {
    statuses.sort_by_key(|s| StepStatus::ALL.iter().position(|a| a == s));
    statuses.dedup();
    if statuses.len() == StepStatus::ALL.len() {
        statuses.clear();
    }
    statuses
}

/// `SELECT <select>` of the steps of run `?1` in one of `statuses` (not
/// empty) and, with `after_seq`, with `seq > ?2`; ordered by `seq` then,
/// else by creation, when `ordered`. The statuses are the enum's own names,
/// so they are written into the statement (one cached statement per set).
pub(crate) fn steps_in_sql(
    select: &str,
    statuses: &[StepStatus],
    after_seq: bool,
    ordered: bool,
) -> String {
    let list = statuses
        .iter()
        .map(|s| format!("'{}'", s.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    let mut sql = format!("SELECT {select} FROM steps WHERE run_id = ?1 AND status IN ({list})");
    if after_seq {
        sql.push_str(" AND seq > ?2");
    }
    if ordered {
        sql.push_str(if after_seq {
            " ORDER BY seq"
        } else {
            " ORDER BY id"
        });
    }
    sql
}

/// All steps of a run in creation order or, with `after_seq`, those
/// resolved after that one in `seq` order, only those in `statuses` unless
/// it is empty; 404 if the run does not exist.
///
/// The steps are sized first and loaded only once `reservation` (in the
/// server-wide task budget) holds their size: `None`, with nothing loaded,
/// if the budget has no room. A step history can be as large as
/// `--max-history-bytes`; a status filter sizes and loads only the steps it
/// selects.
pub(crate) fn list_steps(
    conn: &Connection,
    run_id: &str,
    after_seq: Option<i64>,
    statuses: &[StepStatus],
    mut reservation: Reservation,
) -> Result<Option<StepList>> {
    if !statuses.is_empty() {
        return list_steps_in(conn, run_id, after_seq, statuses, reservation);
    }
    let size: i64 = match after_seq {
        None => conn
            .prepare_cached("SELECT history_bytes FROM runs WHERE id = ?1")?
            .query_row([run_id], |row| row.get(0))
            .optional()?
            .ok_or_else(|| EngineError::not_found("run", run_id))?,
        Some(after) => conn
            .prepare_cached(STEPS_AFTER_SEQ_SIZE_SQL)?
            .query_row(params![run_id, after], |row| row.get(0))?,
    };
    // Nothing to reserve for an empty list (which must not wait either).
    if size > 0 && !reservation.try_add(size) {
        return Ok(None);
    }
    let items = match after_seq {
        None => run_steps(conn, run_id)?,
        Some(after) => conn
            .prepare_cached(STEPS_AFTER_SEQ_SQL)?
            .query_map(params![run_id, after], rows::step)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    };
    finish_step_list(conn, run_id, items, reservation)
}

/// [`list_steps`] with a status filter.
fn list_steps_in(
    conn: &Connection,
    run_id: &str,
    after_seq: Option<i64>,
    statuses: &[StepStatus],
    mut reservation: Reservation,
) -> Result<Option<StepList>> {
    let size_sql = steps_in_sql(
        concat!("COALESCE(SUM(", step_size_sql!(), "), 0)"),
        statuses,
        after_seq.is_some(),
        false,
    );
    let steps_sql = steps_in_sql(step_cols!(), statuses, after_seq.is_some(), true);
    let size: i64 = match after_seq {
        None => conn
            .prepare_cached(&size_sql)?
            .query_row([run_id], |row| row.get(0))?,
        Some(after) => conn
            .prepare_cached(&size_sql)?
            .query_row(params![run_id, after], |row| row.get(0))?,
    };
    // Nothing to reserve for an empty list (which must not wait either).
    if size > 0 && !reservation.try_add(size) {
        return Ok(None);
    }
    let items = match after_seq {
        None => conn
            .prepare_cached(&steps_sql)?
            .query_map([run_id], rows::step)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        Some(after) => conn
            .prepare_cached(&steps_sql)?
            .query_map(params![run_id, after], rows::step)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    };
    finish_step_list(conn, run_id, items, reservation)
}

/// The listed steps with their reservation; 404 for an empty list of a run
/// that does not exist.
fn finish_step_list(
    conn: &Connection,
    run_id: &str,
    items: Vec<Step>,
    reservation: Reservation,
) -> Result<Option<StepList>> {
    if items.is_empty() {
        ensure_run_exists(conn, run_id)?;
    }
    Ok(Some(StepList {
        items,
        reservation: (reservation.bytes() > 0).then_some(reservation),
    }))
}

/// History of a run, oldest first; 404 if the run does not exist.
pub(crate) fn list_events(
    conn: &Connection,
    run_id: &str,
    after: i64,
    limit: u32,
) -> Result<EventList> {
    let mut items = conn
        .prepare_cached(concat!(
            "SELECT ",
            event_cols!(),
            " FROM events WHERE run_id = ?1 AND id > ?2 ORDER BY id LIMIT ?3"
        ))?
        .query_map(params![run_id, after, i64::from(limit) + 1], rows::event)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if items.is_empty() {
        ensure_run_exists(conn, run_id)?;
    }
    let next_after = if items.len() > limit as usize {
        items.truncate(limit as usize);
        items.last().map(|e| e.id)
    } else {
        None
    };
    Ok(EventList { items, next_after })
}

/// One schedule.
pub(crate) fn get_schedule(conn: &Connection, id: &str) -> Result<Option<Schedule>> {
    Ok(conn
        .prepare_cached(concat!(
            "SELECT ",
            schedule_cols!(),
            " FROM schedules WHERE id = ?1"
        ))?
        .query_row([id], rows::schedule)
        .optional()?)
}

/// All schedules ordered by id.
pub(crate) fn list_schedules(conn: &Connection) -> Result<ScheduleList> {
    let items = conn
        .prepare_cached(concat!(
            "SELECT ",
            schedule_cols!(),
            " FROM schedules ORDER BY id"
        ))?
        .query_map([], rows::schedule)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ScheduleList { items })
}

fn add_count(counts: &mut RunCounts, status: &str, n: i64) {
    let slot = match RunStatus::parse(status) {
        Some(RunStatus::Pending) => &mut counts.pending,
        Some(RunStatus::Running) => &mut counts.running,
        Some(RunStatus::Suspended) => &mut counts.suspended,
        Some(RunStatus::Completed) => &mut counts.completed,
        Some(RunStatus::Failed) => &mut counts.failed,
        Some(RunStatus::Cancelled) => &mut counts.cancelled,
        None => return,
    };
    *slot += n;
}

/// Runs per status, from the trigger-maintained `run_counts` table (one row
/// per workflow and status) instead of a scan of every retained run.
pub(crate) const RUN_COUNTS_SQL: &str =
    "SELECT status, SUM(n) FROM run_counts WHERE n > 0 GROUP BY status";

/// Runs per workflow and status (`run_counts`, in primary key order).
pub(crate) const WORKFLOW_COUNTS_SQL: &str =
    "SELECT workflow, status, n FROM run_counts WHERE n > 0 ORDER BY workflow, status";

/// Number of runs per status.
pub(crate) fn run_counts(conn: &Connection) -> Result<RunCounts> {
    let mut counts = RunCounts::default();
    let mut stmt = conn.prepare_cached(RUN_COUNTS_SQL)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        add_count(&mut counts, &row.get::<_, String>(0)?, row.get(1)?);
    }
    Ok(counts)
}

/// Overall and per-workflow run counts plus the number of schedules.
pub(crate) fn stats(conn: &Connection) -> Result<(RunCounts, Vec<WorkflowStats>, i64)> {
    let mut total = RunCounts::default();
    let mut workflows: Vec<WorkflowStats> = Vec::new();
    let mut stmt = conn.prepare_cached(WORKFLOW_COUNTS_SQL)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let workflow: String = row.get(0)?;
        let status: String = row.get(1)?;
        let n: i64 = row.get(2)?;
        if workflows.last().is_none_or(|w| w.workflow != workflow) {
            workflows.push(WorkflowStats {
                workflow,
                counts: RunCounts::default(),
            });
        }
        let last = workflows.last_mut().expect("pushed above");
        add_count(&mut last.counts, &status, n);
        add_count(&mut total, &status, n);
    }
    drop(rows);
    drop(stmt);
    let schedules = conn
        .prepare_cached("SELECT COUNT(*) FROM schedules")?
        .query_row([], |row| row.get(0))?;
    Ok((total, workflows, schedules))
}

/// Earliest pending timer-loop work (epoch ms), each `None` if there is none.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Due {
    pub(crate) lease_expiry: Option<i64>,
    pub(crate) deadline: Option<i64>,
    pub(crate) schedule: Option<i64>,
    /// When the oldest pending descendant cascade was started (due at once).
    pub(crate) cascade: Option<i64>,
}

impl Due {
    /// The earliest of them all.
    pub(crate) fn earliest(&self) -> Option<i64> {
        [
            self.lease_expiry,
            self.deadline,
            self.schedule,
            self.cascade,
        ]
        .into_iter()
        .flatten()
        .min()
    }
}

/// The next due times; each subquery is a single partial-index lookup (or
/// a look into the tiny `cascade_pending`).
pub(crate) const NEXT_DUE_SQL: &str = "SELECT \
     (SELECT MIN(lease_expires_at) FROM runs INDEXED BY runs_lease WHERE status = 'running'), \
     (SELECT MIN(deadline_at) FROM runs WHERE deadline_at IS NOT NULL), \
     (SELECT MIN(next_fire_at) FROM schedules WHERE next_fire_at IS NOT NULL), \
     (SELECT MIN(created_at) FROM cascade_pending)";

/// Reads the next due times.
pub(crate) fn next_due(conn: &Connection) -> Result<Due> {
    Ok(conn.prepare_cached(NEXT_DUE_SQL)?.query_row([], |row| {
        Ok(Due {
            lease_expiry: row.get(0)?,
            deadline: row.get(1)?,
            schedule: row.get(2)?,
            cascade: row.get(3)?,
        })
    })?)
}
