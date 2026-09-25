//! Cron schedules (`docs/DESIGN.md` §4.5): definition upserts, pause / resume,
//! manual triggers and firing from the timer loop.

use chrono::{TimeZone as _, Utc};
use chrono_tz::Tz;
use croner::Cron;
use croner::parser::{CronParser, Seconds, Year};
use rusqlite::{OptionalExtension as _, params};

use super::reads::run_status;
use super::rows::{self, schedule_cols};
use super::runs::{NewRun, StartAt, insert_run, start_run};
use super::tx::{Stat, Tx};
use super::validate::MAX_TIMESTAMP_MS;
use crate::error::{EngineError, Result};
use crate::model::*;

/// A parsed cron expression evaluated in a time zone.
#[derive(Debug, Clone)]
pub(crate) struct CronSpec {
    cron: Cron,
    tz: Tz,
}

impl CronSpec {
    /// Parses a 5-field (minutes), 6-field (leading seconds) or `@macro` cron
    /// expression and an IANA time zone name.
    pub(crate) fn parse(expr: &str, timezone: &str) -> Result<Self> {
        let cron = CronParser::builder()
            .seconds(Seconds::Optional)
            .year(Year::Disallowed)
            .build()
            .parse(expr)
            .map_err(|e| EngineError::invalid(format!("invalid cron expression {expr:?}: {e}")))?;
        let tz: Tz = timezone
            .parse()
            .map_err(|_| EngineError::invalid(format!("unknown time zone {timezone:?}")))?;
        Ok(CronSpec { cron, tz })
    }

    /// Canonical name of the time zone.
    pub(crate) fn timezone(&self) -> &'static str {
        self.tz.name()
    }

    fn zoned(&self, ms: i64) -> Option<chrono::DateTime<Tz>> {
        Utc.timestamp_millis_opt(ms)
            .single()
            .map(|t| t.with_timezone(&self.tz))
    }

    /// First occurrence strictly after `ms`.
    pub(crate) fn next_after(&self, ms: i64) -> Option<i64> {
        let next = self
            .cron
            .find_next_occurrence(&self.zoned(ms)?, false)
            .ok()?;
        Some(next.timestamp_millis()).filter(|t| *t <= MAX_TIMESTAMP_MS)
    }

    /// Most recent occurrence at or before `ms`.
    pub(crate) fn latest_at_or_before(&self, ms: i64) -> Option<i64> {
        let prev = self
            .cron
            .find_previous_occurrence(&self.zoned(ms)?, true)
            .ok()?;
        Some(prev.timestamp_millis())
    }
}

/// A validated `upsert_schedule` request.
pub(crate) struct ScheduleDef {
    pub(crate) spec: CronSpec,
    pub(crate) cron: String,
    pub(crate) workflow: String,
    pub(crate) queue: String,
    pub(crate) input: Option<JsonValue>,
    pub(crate) timeout_ms: Option<i64>,
    pub(crate) metadata: Option<JsonValue>,
    pub(crate) overlap_policy: OverlapPolicy,
    pub(crate) catchup_window_ms: i64,
    pub(crate) paused: Option<bool>,
}

/// `upsert_schedule`. `next_fire_at` is recomputed only for a new schedule, a
/// changed cron expression / time zone, or a schedule being unpaused, so
/// re-declaring an unchanged schedule neither skips nor duplicates a firing.
pub(crate) fn upsert(tx: &mut Tx<'_>, id: &str, def: &ScheduleDef) -> Result<(Schedule, bool)> {
    let existing: Option<(String, String, bool, Option<i64>)> = tx
        .conn
        .prepare_cached("SELECT cron, timezone, paused, next_fire_at FROM schedules WHERE id = ?1")?
        .query_row([id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .optional()?;
    let created = existing.is_none();
    let timezone = def.spec.timezone();
    let (paused, next_fire_at) = match &existing {
        None => {
            let paused = def.paused.unwrap_or(false);
            (
                paused,
                (!paused).then(|| def.spec.next_after(tx.now)).flatten(),
            )
        }
        Some((cron, tz, was_paused, next)) => {
            let paused = def.paused.unwrap_or(*was_paused);
            let keep = cron == &def.cron && tz == timezone && !*was_paused && next.is_some();
            let next = if paused {
                None
            } else if keep {
                *next
            } else {
                def.spec.next_after(tx.now)
            };
            (paused, next)
        }
    };
    let schedule = tx
        .conn
        .prepare_cached(concat!(
            "INSERT INTO schedules (id, cron, timezone, workflow, queue, input, timeout_ms, \
             metadata, overlap_policy, catchup_window_ms, paused, next_fire_at, created_at, \
             updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13) \
             ON CONFLICT (id) DO UPDATE SET cron = excluded.cron, timezone = excluded.timezone, \
             workflow = excluded.workflow, queue = excluded.queue, input = excluded.input, \
             timeout_ms = excluded.timeout_ms, metadata = excluded.metadata, \
             overlap_policy = excluded.overlap_policy, \
             catchup_window_ms = excluded.catchup_window_ms, paused = excluded.paused, \
             next_fire_at = excluded.next_fire_at, updated_at = excluded.updated_at \
             RETURNING ",
            schedule_cols!()
        ))?
        .query_row(
            params![
                id,
                def.cron,
                timezone,
                def.workflow,
                def.queue,
                def.input.as_deref().map(|v| v.get()),
                def.timeout_ms,
                def.metadata.as_deref().map(|v| v.get()),
                def.overlap_policy.as_str(),
                def.catchup_window_ms,
                paused,
                next_fire_at,
                tx.now,
            ],
            rows::schedule,
        )?;
    if let Some(at) = next_fire_at {
        tx.timer_at(at);
    }
    Ok((schedule, created))
}

fn not_found(id: &str) -> EngineError {
    EngineError::not_found("schedule", id)
}

/// `pause_schedule`: idempotent.
pub(crate) fn pause(tx: &mut Tx<'_>, id: &str) -> Result<Schedule> {
    tx.conn
        .prepare_cached(concat!(
            "UPDATE schedules SET paused = 1, next_fire_at = NULL, \
             updated_at = CASE WHEN paused = 1 THEN updated_at ELSE ?2 END \
             WHERE id = ?1 RETURNING ",
            schedule_cols!()
        ))?
        .query_row(params![id, tx.now], rows::schedule)
        .optional()?
        .ok_or_else(|| not_found(id))
}

/// `resume_schedule`: idempotent; the next firing is the next occurrence after
/// now (firings missed while paused are not caught up).
pub(crate) fn resume(tx: &mut Tx<'_>, id: &str) -> Result<Schedule> {
    let (cron, timezone, paused, next): (String, String, bool, Option<i64>) = tx
        .conn
        .prepare_cached("SELECT cron, timezone, paused, next_fire_at FROM schedules WHERE id = ?1")?
        .query_row([id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .optional()?
        .ok_or_else(|| not_found(id))?;
    if paused || next.is_none() {
        let next = CronSpec::parse(&cron, &timezone)?.next_after(tx.now);
        tx.conn
            .prepare_cached(
                "UPDATE schedules SET paused = 0, next_fire_at = ?2, updated_at = ?3 WHERE id = ?1",
            )?
            .execute(params![id, next, tx.now])?;
        if let Some(at) = next {
            tx.timer_at(at);
        }
    }
    super::reads::get_schedule(tx.conn, id)?.ok_or_else(|| not_found(id))
}

/// `delete_schedule`. Runs it started keep their `schedule_id`.
pub(crate) fn delete(tx: &mut Tx<'_>, id: &str) -> Result<()> {
    let deleted = tx
        .conn
        .prepare_cached("DELETE FROM schedules WHERE id = ?1")?
        .execute([id])?;
    if deleted == 0 {
        return Err(not_found(id));
    }
    Ok(())
}

/// The parts of a stored schedule needed to start and fire runs.
struct Stored {
    cron: String,
    timezone: String,
    workflow: String,
    queue: String,
    input: Option<String>,
    timeout_ms: Option<i64>,
    metadata: Option<String>,
    overlap_policy: String,
    catchup_window_ms: i64,
    paused: bool,
    next_fire_at: Option<i64>,
    last_run_id: Option<String>,
}

impl Stored {
    fn load(tx: &Tx<'_>, id: &str) -> Result<Option<Stored>> {
        Ok(tx
            .conn
            .prepare_cached(
                "SELECT cron, timezone, workflow, queue, input, timeout_ms, metadata, \
                 overlap_policy, catchup_window_ms, paused, next_fire_at, last_run_id \
                 FROM schedules WHERE id = ?1",
            )?
            .query_row([id], |row| {
                Ok(Stored {
                    cron: row.get(0)?,
                    timezone: row.get(1)?,
                    workflow: row.get(2)?,
                    queue: row.get(3)?,
                    input: row.get(4)?,
                    timeout_ms: row.get(5)?,
                    metadata: row.get(6)?,
                    overlap_policy: row.get(7)?,
                    catchup_window_ms: row.get(8)?,
                    paused: row.get(9)?,
                    next_fire_at: row.get(10)?,
                    last_run_id: row.get(11)?,
                })
            })
            .optional()?)
    }

    fn new_run<'a>(&'a self, id: &'a str, idempotency_key: Option<&'a str>) -> NewRun<'a> {
        NewRun {
            workflow: &self.workflow,
            queue: &self.queue,
            input: self.input.as_deref(),
            metadata: self.metadata.as_deref(),
            idempotency_key,
            parent: None,
            schedule_id: Some(id),
            start: StartAt::Now,
            timeout_ms: self.timeout_ms,
        }
    }
}

/// `trigger_schedule`: starts a run now, ignoring cron, paused state and
/// overlap policy. Only `last_run_id` is updated.
pub(crate) fn trigger(tx: &mut Tx<'_>, id: &str) -> Result<StartRunResponse> {
    let stored = Stored::load(tx, id)?.ok_or_else(|| not_found(id))?;
    let run = insert_run(tx, &stored.new_run(id, None))?;
    tx.conn
        .prepare_cached("UPDATE schedules SET last_run_id = ?2, updated_at = ?3 WHERE id = ?1")?
        .execute(params![id, run.summary.id, tx.now])?;
    Ok(StartRunResponse { run, created: true })
}

/// What happened when a due schedule was processed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FireOutcome {
    /// A run was started (or already existed for this occurrence).
    Fired,
    /// Skipped by the catch-up window or the overlap policy.
    Skipped,
    /// Not due (anymore), paused or deleted.
    NotDue,
}

/// Fires one due schedule (§4.5). Everything happens in one write job so a
/// crash cannot double-fire; the idempotency key `schedule:<id>:<ms>` guards
/// against the rest.
pub(crate) fn fire(tx: &mut Tx<'_>, id: &str) -> Result<FireOutcome> {
    let now = tx.now;
    let Some(stored) = Stored::load(tx, id)? else {
        return Ok(FireOutcome::NotDue);
    };
    let due_at = match stored.next_fire_at {
        Some(at) if at <= now && !stored.paused => at,
        _ => return Ok(FireOutcome::NotDue),
    };
    let spec = match CronSpec::parse(&stored.cron, &stored.timezone) {
        Ok(spec) => spec,
        Err(e) => {
            // Stored definitions were validated on upsert; never fire again
            // rather than failing the timer loop over and over.
            tracing::error!(schedule = id, error = %e, "stored schedule is invalid; disabling it");
            tx.conn
                .prepare_cached("UPDATE schedules SET next_fire_at = NULL WHERE id = ?1")?
                .execute([id])?;
            return Ok(FireOutcome::NotDue);
        }
    };
    let latest = spec
        .latest_at_or_before(now)
        .map_or(due_at, |t| t.max(due_at));

    let overlapping = || -> Result<bool> {
        if stored.overlap_policy != OverlapPolicy::Skip.as_str() {
            return Ok(false);
        }
        Ok(match &stored.last_run_id {
            Some(run_id) => run_status(tx.conn, run_id)?.is_some_and(|s| !s.is_terminal()),
            None => false,
        })
    };
    let skip = now - latest > stored.catchup_window_ms || overlapping()?;

    let mut started = None;
    if skip {
        tx.count(Stat::ScheduleSkips);
    } else {
        let key = format!("schedule:{id}:{latest}");
        let res = start_run(tx, &stored.new_run(id, Some(&key)))?;
        if res.created {
            tx.count(Stat::ScheduleFires);
        }
        started = Some(res.run.summary.id);
    }

    let next = spec.next_after(now);
    tx.conn
        .prepare_cached(
            "UPDATE schedules SET next_fire_at = ?2, \
             last_fire_at = CASE WHEN ?3 IS NULL THEN last_fire_at ELSE ?4 END, \
             last_run_id = COALESCE(?3, last_run_id), updated_at = ?5 WHERE id = ?1",
        )?
        .execute(params![id, next, started, latest, now])?;
    if let Some(at) = next {
        tx.timer_at(at);
    }
    Ok(if skip {
        FireOutcome::Skipped
    } else {
        FireOutcome::Fired
    })
}
