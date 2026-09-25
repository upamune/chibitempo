//! Read-only queries. Used on the reader pool and, where noted, inside write
//! jobs.

use rusqlite::types::ToSql;
use rusqlite::{Connection, OptionalExtension as _, params, params_from_iter};

use super::rows::{self, event_cols, run_cols, schedule_cols, step_cols, summary_cols};
use crate::error::{EngineError, Result};
use crate::model::*;

/// Loads a full run (with payloads).
pub(crate) fn load_run(conn: &Connection, run_id: &str) -> Result<Option<Run>> {
    Ok(conn
        .prepare_cached(concat!("SELECT ", run_cols!(), " FROM runs WHERE id = ?1"))?
        .query_row([run_id], rows::run)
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
    pub(crate) status: Option<RunStatus>,
    pub(crate) workflow: Option<String>,
    pub(crate) queue: Option<String>,
    pub(crate) schedule_id: Option<String>,
    pub(crate) parent_run_id: Option<String>,
    /// Exclusive upper bound on the run id (the previous page's last id).
    pub(crate) before_id: Option<String>,
    pub(crate) limit: u32,
}

/// Runs newest first, filtered and paginated by id.
pub(crate) fn list_runs(conn: &Connection, filter: &RunFilter) -> Result<RunList> {
    let mut sql = String::from(concat!("SELECT ", summary_cols!(), " FROM runs"));
    let mut args: Vec<&dyn ToSql> = Vec::with_capacity(7);
    let status = filter.status.map(RunStatus::as_str);
    let conditions: [(&str, Option<&dyn ToSql>); 6] = [
        ("status = ?", status.as_ref().map(|s| s as &dyn ToSql)),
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
    for (condition, value) in conditions {
        if let Some(value) = value {
            sql.push_str(if args.is_empty() { " WHERE " } else { " AND " });
            sql.push_str(condition);
            args.push(value);
        }
    }
    sql.push_str(" ORDER BY id DESC LIMIT ?");
    let fetch = i64::from(filter.limit) + 1;
    args.push(&fetch);
    // At most 2^6 distinct statements, all served by the statement cache.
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

/// All steps of a run; 404 if the run does not exist.
pub(crate) fn list_steps(conn: &Connection, run_id: &str) -> Result<StepList> {
    let items = run_steps(conn, run_id)?;
    if items.is_empty() {
        ensure_run_exists(conn, run_id)?;
    }
    Ok(StepList { items })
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

/// Runs per status; an index-only scan of `runs_status`.
pub(crate) const RUN_COUNTS_SQL: &str = "SELECT status, COUNT(*) FROM runs GROUP BY status";

/// Runs per workflow and status; an index-only scan of `runs_workflow`.
pub(crate) const WORKFLOW_COUNTS_SQL: &str =
    "SELECT workflow, status, COUNT(*) FROM runs GROUP BY workflow, status ORDER BY workflow";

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
    {
        let mut stmt = conn.prepare_cached(WORKFLOW_COUNTS_SQL)?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let workflow: String = row.get(0)?;
            let status: String = row.get(1)?;
            let n: i64 = row.get(2)?;
            add_count(&mut total, &status, n);
            if workflows.last().is_none_or(|w| w.workflow != workflow) {
                workflows.push(WorkflowStats {
                    workflow,
                    counts: RunCounts::default(),
                });
            }
            if let Some(last) = workflows.last_mut() {
                add_count(&mut last.counts, &status, n);
            }
        }
    }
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
}

impl Due {
    /// The earliest of all three.
    pub(crate) fn earliest(&self) -> Option<i64> {
        [self.lease_expiry, self.deadline, self.schedule]
            .into_iter()
            .flatten()
            .min()
    }
}

/// The next due times; each subquery is a single partial-index lookup.
pub(crate) const NEXT_DUE_SQL: &str = "SELECT \
     (SELECT MIN(lease_expires_at) FROM runs INDEXED BY runs_lease WHERE status = 'running'), \
     (SELECT MIN(deadline_at) FROM runs WHERE deadline_at IS NOT NULL), \
     (SELECT MIN(next_fire_at) FROM schedules WHERE next_fire_at IS NOT NULL)";

/// Reads the next due times.
pub(crate) fn next_due(conn: &Connection) -> Result<Due> {
    Ok(conn.prepare_cached(NEXT_DUE_SQL)?.query_row([], |row| {
        Ok(Due {
            lease_expiry: row.get(0)?,
            deadline: row.get(1)?,
            schedule: row.get(2)?,
        })
    })?)
}
