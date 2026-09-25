//! Cron schedules (`docs/DESIGN.md` §4.5): definition upserts, pause / resume,
//! manual triggers and firing from the timer loop.

use chrono::{TimeZone as _, Utc};
use chrono_tz::Tz;
use croner::Cron;
use croner::parser::{CronParser, Seconds, Year};
use rusqlite::{OptionalExtension as _, params};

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
             paused_reason = CASE WHEN excluded.paused THEN paused_reason END, \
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

/// `pause_schedule`: idempotent. A `reason` replaces the stored one; without
/// one, an already paused schedule keeps its reason (an active schedule has
/// none).
pub(crate) fn pause(tx: &mut Tx<'_>, id: &str, reason: Option<&str>) -> Result<Schedule> {
    tx.conn
        .prepare_cached(concat!(
            "UPDATE schedules SET paused = 1, next_fire_at = NULL, \
             paused_reason = COALESCE(?3, paused_reason), \
             updated_at = CASE WHEN paused = 1 AND (?3 IS NULL OR paused_reason IS ?3) \
             THEN updated_at ELSE ?2 END \
             WHERE id = ?1 RETURNING ",
            schedule_cols!()
        ))?
        .query_row(params![id, tx.now, reason], rows::schedule)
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
                "UPDATE schedules SET paused = 0, paused_reason = NULL, next_fire_at = ?2, \
                 updated_at = ?3 WHERE id = ?1",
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
}

impl Stored {
    fn load(tx: &Tx<'_>, id: &str) -> Result<Option<Stored>> {
        Ok(tx
            .conn
            .prepare_cached(
                "SELECT cron, timezone, workflow, queue, input, timeout_ms, metadata, \
                 overlap_policy, catchup_window_ms, paused, next_fire_at \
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

/// Occurrences are never skipped for being less late than this. The timer
/// loop always wakes up a little after an occurrence (timer granularity, a
/// busy writer queue, a long maintenance pass); that latency is not downtime.
/// So `catchup_window_ms: 0` means "do not catch up after an outage", not
/// "never fire".
pub(crate) const MIN_CATCHUP_WINDOW_MS: i64 = 60_000;

/// The catch-up window actually applied to a schedule.
fn effective_catchup_window(configured_ms: i64) -> i64 {
    configured_ms.max(MIN_CATCHUP_WINDOW_MS)
}

/// Whether a schedule has a run that is not finished yet (uses the partial
/// index `runs_schedule_active`, which holds exactly those runs).
pub(crate) const ACTIVE_SCHEDULE_RUN_SQL: &str = "SELECT EXISTS (SELECT 1 FROM runs \
     WHERE schedule_id = ?1 AND status IN ('pending', 'running', 'suspended'))";

/// `overlap_policy = skip`: any unfinished run of the schedule counts, whether
/// it was fired, triggered by hand or started before a policy change. Looking
/// only at `last_run_id` would miss a still running fired run once a manual
/// trigger replaced it there.
fn has_active_run(conn: &rusqlite::Connection, schedule_id: &str) -> Result<bool> {
    Ok(conn
        .prepare_cached(ACTIVE_SCHEDULE_RUN_SQL)?
        .query_row([schedule_id], |row| row.get(0))?)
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
        has_active_run(tx.conn, id)
    };
    let missed = now - latest > effective_catchup_window(stored.catchup_window_ms);
    let mut skip = missed || overlapping()?;

    let mut started = None;
    if !skip {
        let key = format!("schedule:{id}:{latest}");
        match start_run(tx, &stored.new_run(id, Some(&key))) {
            Ok(res) => {
                if res.created {
                    tx.count(Stat::ScheduleFires);
                }
                started = Some(res.run.summary.id);
            }
            // The occurrence's key is taken by a run of another workflow
            // (started by hand with that key, or the schedule's workflow was
            // changed): skip it instead of failing the timer loop forever.
            // Likewise for a run that cannot be built from the stored
            // definition (its deadline is out of range).
            Err(e @ (EngineError::IdempotencyConflict { .. } | EngineError::InvalidRequest(_))) => {
                tracing::warn!(schedule = id, reason = %e, "schedule occurrence skipped");
                skip = true;
            }
            Err(e) => return Err(e),
        }
    }
    if skip {
        tx.count(Stat::ScheduleSkips);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(s)
            .expect("timestamp")
            .timestamp_millis()
    }

    /// The next `n` occurrences after `start`, as local RFC 3339 times.
    fn occurrences(cron: &str, tz: &str, start: &str, n: usize) -> Vec<String> {
        let spec = CronSpec::parse(cron, tz).expect("valid cron");
        let zone: Tz = tz.parse().expect("zone");
        let mut t = at(start);
        (0..n)
            .map(|_| {
                let next = spec.next_after(t).expect("fires");
                assert!(next > t, "{cron}: time must advance");
                // The firing path relies on this round trip.
                assert_eq!(spec.latest_at_or_before(next), Some(next), "{cron}");
                t = next;
                Utc.timestamp_millis_opt(next)
                    .single()
                    .expect("in range")
                    .with_timezone(&zone)
                    .to_rfc3339()
            })
            .collect()
    }

    #[test]
    fn spring_forward_runs_a_skipped_local_time_once_after_the_gap() {
        // 2026-03-08: 02:00 EST jumps to 03:00 EDT, so 02:30 does not exist.
        assert_eq!(
            occurrences("30 2 * * *", "America/New_York", "2026-03-06T12:00:00Z", 4),
            [
                "2026-03-07T02:30:00-05:00",
                "2026-03-08T03:00:00-04:00",
                "2026-03-09T02:30:00-04:00",
                "2026-03-10T02:30:00-04:00",
            ]
        );
        // Sub-hourly schedules just continue after the gap.
        assert_eq!(
            occurrences(
                "*/20 * * * *",
                "America/New_York",
                "2026-03-08T06:30:00Z",
                3
            ),
            [
                "2026-03-08T01:40:00-05:00",
                "2026-03-08T03:00:00-04:00",
                "2026-03-08T03:20:00-04:00",
            ]
        );
    }

    #[test]
    fn fall_back_runs_a_repeated_local_time_once() {
        // 2026-11-01: 02:00 EDT falls back to 01:00 EST, so 01:30 happens
        // twice; a daily schedule still fires once that day.
        assert_eq!(
            occurrences("30 1 * * *", "America/New_York", "2026-10-30T12:00:00Z", 3),
            [
                "2026-10-31T01:30:00-04:00",
                "2026-11-01T01:30:00-04:00",
                "2026-11-02T01:30:00-05:00",
            ]
        );
        // An hourly schedule fires every real hour, both 01:00s included.
        assert_eq!(
            occurrences("0 * * * *", "America/New_York", "2026-11-01T03:30:00Z", 4),
            [
                "2026-11-01T00:00:00-04:00",
                "2026-11-01T01:00:00-04:00",
                "2026-11-01T01:00:00-05:00",
                "2026-11-01T02:00:00-05:00",
            ]
        );
    }
}
