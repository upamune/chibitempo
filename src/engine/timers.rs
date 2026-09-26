//! The timer loop (`docs/DESIGN.md` §4.3): lease expiry (with a grace period
//! after a stall), run timeouts, large descendant cascades, schedule firing,
//! retention, returning free pages to the file system and periodic
//! `PRAGMA optimize`.
//!
//! The loop sleeps until the earliest due item (capped at [`MAX_SLEEP_MS`]) and
//! is woken early through `Inner::timer_wake` whenever a commit may have moved
//! one of them earlier. All work happens in bounded batches, one write job per
//! batch, so the writer is never blocked for long. Housekeeping (retention,
//! vacuum) is additionally bounded per pass: a large backlog is worked off
//! over consecutive passes, so lease expiry, deadlines and schedules are
//! never delayed by more than one pass's worth of it. Every decision uses the
//! engine clock, so tests drive [`Inner::run_timers`] with a manual clock.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::Duration;

use rusqlite::params;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use super::Inner;
use super::json::JsonObject;
use super::reads;
use super::runs::{self, CASCADE_BATCH, Finish, error_json, finish_run};
use super::schedules::{self, FireOutcome};
use super::tx::{Stat, Tx};
use crate::db;
use crate::error::{EngineError, Result};
use crate::model::*;

/// Longest sleep between two passes.
const MAX_SLEEP_MS: i64 = 30_000;
/// Pause after a failed pass or when due work could not be processed.
const RETRY_DELAY_MS: i64 = 1_000;
/// A pass that starts this much later than the loop planned means the
/// server (or the whole machine) was stopped or frozen meanwhile: the
/// workers' heartbeats could not get through either, so leases are
/// extended before any is expired ([`Inner::extend_leases`]).
const STALL_MS: i64 = 5_000;
/// Rows per write job.
const LEASE_BATCH: usize = 500;
const DEADLINE_BATCH: usize = 100;
const SCHEDULE_BATCH: usize = 100;
pub(crate) const PURGE_BATCH: usize = 100;
/// Jobs of pending descendant cascades per pass ([`CASCADE_BATCH`] runs
/// each); a larger backlog continues in the next pass, right away.
const CASCADE_JOBS_PER_PASS: usize = 10;
/// Purge jobs per pass. Retention first enabled (or lowered) on a large
/// database, or a long downtime, leaves a backlog that is purged over several
/// passes instead of holding up lease expiry, deadlines and schedules.
pub(crate) const PURGE_BATCHES_PER_PASS: usize = 10;
/// How often housekeeping (retention, vacuum) runs when there is no backlog.
const HOUSEKEEPING_INTERVAL_MS: i64 = 3_600_000;
/// How often `PRAGMA optimize` runs.
const OPTIMIZE_INTERVAL_MS: i64 = 6 * 3_600_000;
/// Pages returned to the file system per write job (4 MiB with the default
/// page size), and jobs per pass.
const INCREMENTAL_VACUUM: &str = "PRAGMA incremental_vacuum(1000)";
const VACUUM_JOBS_PER_PASS: usize = 10;
/// Free pages are kept for reuse up to `max(VACUUM_KEEP_FREE_PAGES,
/// page_count / VACUUM_KEEP_FREE_DIVISOR)`; only the excess is returned to the
/// file system, so ordinary churn does not shrink and regrow the file.
const VACUUM_KEEP_FREE_PAGES: i64 = 1_024;
const VACUUM_KEEP_FREE_DIVISOR: i64 = 16;

/// A batch of due schedules (uses `schedules_due`).
pub(crate) const DUE_SCHEDULES_SQL: &str =
    "SELECT id FROM schedules WHERE next_fire_at <= ?1 ORDER BY next_fire_at LIMIT ?2";

/// Periodic-work bookkeeping of the timer loop.
pub(crate) struct TimerState {
    /// When housekeeping runs next; `<= now` while a backlog is worked off.
    next_housekeeping_at: i64,
    next_optimize_at: i64,
    /// Runs purged by the current retention sweep (logged when it ends).
    purged_in_sweep: usize,
    /// When the loop planned to run this pass (set before it sleeps).
    planned_at: Option<i64>,
}

impl TimerState {
    /// Housekeeping runs on the first pass; `optimize` after the first interval.
    pub(crate) fn new(now: i64) -> Self {
        TimerState {
            next_housekeeping_at: now,
            next_optimize_at: now + OPTIMIZE_INTERVAL_MS,
            purged_in_sweep: 0,
            planned_at: None,
        }
    }

    /// Records that the loop sleeps until `at` (epoch ms) unless woken
    /// earlier: a pass that starts much later detects a stall.
    pub(crate) fn sleeping_until(&mut self, at: i64) {
        self.planned_at = Some(at);
    }

    /// Whether the next pass starts with housekeeping.
    #[cfg(test)]
    pub(crate) fn housekeeping_due(&self, now: i64) -> bool {
        now >= self.next_housekeeping_at
    }
}

/// Whether a bounded piece of housekeeping finished or left work behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    Done,
    More,
}

/// Spawns the timer loop. It holds only a weak reference to the engine and
/// stops when `stop` becomes `true` or the engine is dropped.
pub(super) fn spawn(inner: &Arc<Inner>, stop: watch::Receiver<bool>) -> JoinHandle<()> {
    tokio::spawn(timer_loop(
        Arc::downgrade(inner),
        inner.timer_wake.clone(),
        stop,
    ))
}

async fn timer_loop(inner: Weak<Inner>, wake: Arc<Notify>, mut stop: watch::Receiver<bool>) {
    let mut state = None;
    loop {
        let delay_ms = {
            let Some(inner) = inner.upgrade() else {
                return;
            };
            let state = state.get_or_insert_with(|| TimerState::new(inner.clock.now_ms()));
            // While a pass runs every hint wakes the loop again afterwards.
            inner.timer_next.store(i64::MAX, Ordering::Release);
            let next = match inner.run_timers(state).await {
                Ok(next) => next,
                Err(EngineError::Unavailable) => return,
                Err(e) => {
                    tracing::warn!(error = %e, "timer pass failed");
                    inner.clock.now_ms() + RETRY_DELAY_MS
                }
            };
            inner.timer_next.store(next, Ordering::Release);
            let now = inner.clock.now_ms();
            let delay_ms = (next - now).clamp(0, MAX_SLEEP_MS);
            state.sleeping_until(now + delay_ms);
            delay_ms
        };
        tokio::select! {
            _ = wake.notified() => {}
            _ = tokio::time::sleep(Duration::from_millis(delay_ms as u64)) => {}
            _ = stop.wait_for(|stopped| *stopped) => return,
        }
    }
}

impl Inner {
    /// One pass of the timer loop at the current clock time. Returns when the
    /// next pass is due (epoch ms).
    pub(crate) async fn run_timers(self: &Arc<Self>, state: &mut TimerState) -> Result<i64> {
        let now = self.clock.now_ms();
        if let Some(planned) = state.planned_at.take()
            && now - planned > STALL_MS
            && self.lease_grace
        {
            let extended = self.extend_leases().await?;
            tracing::warn!(
                late_ms = now - planned,
                extended,
                "the timer loop woke up late (the server or the machine was stopped or frozen?); \
                 extended the leases of running runs so that their workers can reconnect"
            );
        }
        let due = self.read(reads::next_due).await?;
        if due.lease_expiry.is_some_and(|t| t <= now) {
            let max = self.max_lease_expiries;
            self.batches(LEASE_BATCH, move |tx| expire_leases(tx, LEASE_BATCH, max))
                .await?;
        }
        if due.deadline.is_some_and(|t| t <= now) {
            self.batches(DEADLINE_BATCH, |tx| expire_deadlines(tx, DEADLINE_BATCH))
                .await?;
        }
        // After the deadlines, whose runs may have started one.
        let cascades = if due.cascade.is_some() {
            self.drain_cascades().await?
        } else {
            Progress::Done
        };
        if due.schedule.is_some_and(|t| t <= now) {
            self.fire_schedules().await?;
        }
        if now >= state.next_housekeeping_at {
            state.next_housekeeping_at = match self.housekeeping(now, state).await? {
                // Continue right after this pass, which already handled
                // everything else that was due.
                Progress::More => now,
                Progress::Done => now + HOUSEKEEPING_INTERVAL_MS,
            };
        }
        if now >= state.next_optimize_at {
            self.write(|tx| Ok(db::run_to_completion(tx.conn, "PRAGMA optimize")?))
                .await?;
            state.next_optimize_at = now + OPTIMIZE_INTERVAL_MS;
        }
        self.registry.prune(now);

        let due = self.read(reads::next_due).await?;
        let mut next = now + MAX_SLEEP_MS;
        if let Some(t) = due.earliest() {
            // Work that was already due when the pass started should be gone;
            // if it is not (a failing schedule, say), back off instead of
            // spinning.
            next = next.min(if t <= now { now + RETRY_DELAY_MS } else { t });
        }
        if cascades == Progress::More {
            // Continue right after this pass, as housekeeping does.
            next = now;
        }
        next = next.min(state.next_housekeeping_at);
        Ok(next.min(state.next_optimize_at))
    }

    /// Extends the lease of every running run to at least `now + lease_ms`
    /// (its own lease duration), in jobs of [`LEASE_BATCH`] runs, as a
    /// successful heartbeat would. Returns the number of runs extended.
    pub(crate) async fn extend_leases(self: &Arc<Self>) -> Result<usize> {
        // One instant for every job: each run is extended once.
        let at = self.clock.now_ms();
        self.batches(LEASE_BATCH, move |tx| extend_leases(tx, at, LEASE_BATCH))
            .await
    }

    /// Works off pending descendant cascades, at most
    /// [`CASCADE_JOBS_PER_PASS`] jobs per pass.
    async fn drain_cascades(self: &Arc<Self>) -> Result<Progress> {
        for _ in 0..CASCADE_JOBS_PER_PASS {
            if !self
                .write(|tx| runs::continue_cascade(tx, CASCADE_BATCH))
                .await?
                || self.is_shutting_down()
            {
                return Ok(Progress::Done);
            }
        }
        Ok(Progress::More)
    }

    /// Runs `job` repeatedly while it processes full batches.
    async fn batches<F>(self: &Arc<Self>, batch: usize, job: F) -> Result<usize>
    where
        F: Fn(&mut Tx<'_>) -> Result<usize> + Clone + Send + 'static,
    {
        let mut total = 0;
        loop {
            let n = self.write(job.clone()).await?;
            total += n;
            if n < batch || self.is_shutting_down() {
                return Ok(total);
            }
        }
    }

    /// Fires every due schedule, one write job per schedule.
    async fn fire_schedules(self: &Arc<Self>) -> Result<()> {
        loop {
            let now = self.clock.now_ms();
            let ids = self
                .read(move |conn| {
                    Ok(conn
                        .prepare_cached(DUE_SCHEDULES_SQL)?
                        .query_map(params![now, SCHEDULE_BATCH as i64], |row| {
                            row.get::<_, String>(0)
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?)
                })
                .await?;
            let mut failed = false;
            for id in &ids {
                let schedule_id = id.clone();
                match self
                    .write(move |tx| schedules::fire(tx, &schedule_id))
                    .await
                {
                    Ok(FireOutcome::Fired | FireOutcome::Skipped | FireOutcome::NotDue) => {}
                    Err(EngineError::Unavailable) => return Err(EngineError::Unavailable),
                    Err(e) => {
                        failed = true;
                        tracing::warn!(schedule = %id, error = %e, "firing schedule failed");
                    }
                }
            }
            if failed || ids.len() < SCHEDULE_BATCH || self.is_shutting_down() {
                return Ok(());
            }
        }
    }

    /// One bounded slice of housekeeping: purge expired runs (retention),
    /// then return excess free pages to the file system.
    async fn housekeeping(self: &Arc<Self>, now: i64, state: &mut TimerState) -> Result<Progress> {
        if let Some(retention) = self.retention_ms {
            let cutoff = now.saturating_sub(retention);
            let (purged, progress) = self.purge(cutoff).await?;
            state.purged_in_sweep += purged;
            if progress == Progress::More {
                return Ok(Progress::More);
            }
            if state.purged_in_sweep > 0 {
                tracing::info!(
                    runs = state.purged_in_sweep,
                    "retention purged finished runs"
                );
                state.purged_in_sweep = 0;
            }
        }
        self.release_free_pages().await
    }

    /// Deletes up to [`PURGE_BATCHES_PER_PASS`] batches of terminal runs that
    /// finished before `cutoff`. Returns the number deleted and whether more
    /// are left.
    async fn purge(self: &Arc<Self>, cutoff: i64) -> Result<(usize, Progress)> {
        let mut total = 0;
        for _ in 0..PURGE_BATCHES_PER_PASS {
            let n = self
                .write(move |tx| purge_runs(tx, cutoff, PURGE_BATCH))
                .await?;
            total += n;
            if n < PURGE_BATCH || self.is_shutting_down() {
                return Ok((total, Progress::Done));
            }
        }
        Ok((total, Progress::More))
    }

    /// Returns free pages beyond the reuse reserve to the file system, at
    /// most [`VACUUM_JOBS_PER_PASS`] jobs per pass.
    async fn release_free_pages(self: &Arc<Self>) -> Result<Progress> {
        for _ in 0..VACUUM_JOBS_PER_PASS {
            if self.write(|tx| vacuum_step(tx.conn)).await? == Progress::Done
                || self.is_shutting_down()
            {
                return Ok(Progress::Done);
            }
        }
        Ok(Progress::More)
    }
}

fn pragma_i64(conn: &rusqlite::Connection, name: &str) -> Result<i64> {
    Ok(conn.pragma_query_value(None, name, |row| row.get(0))?)
}

/// Runs one `incremental_vacuum` job if the free list holds more pages than
/// the reuse reserve. Reports `Done` when nothing (more) needs to be released,
/// including when the job made no progress (a database created without
/// `auto_vacuum = INCREMENTAL` cannot shrink this way).
fn vacuum_step(conn: &rusqlite::Connection) -> Result<Progress> {
    let excess =
        |free: i64, pages: i64| free > VACUUM_KEEP_FREE_PAGES.max(pages / VACUUM_KEEP_FREE_DIVISOR);
    let free = pragma_i64(conn, "freelist_count")?;
    if !excess(free, pragma_i64(conn, "page_count")?) {
        return Ok(Progress::Done);
    }
    db::run_to_completion(conn, INCREMENTAL_VACUUM)?;
    let left = pragma_i64(conn, "freelist_count")?;
    Ok(
        if left < free && excess(left, pragma_i64(conn, "page_count")?) {
            Progress::More
        } else {
            Progress::Done
        },
    )
}

/// Re-queues a batch of runs whose lease expired (uses `runs_lease`),
/// counting the expiry in `lease_expiries`. The `n`-th expiry in a row makes
/// the run claimable at once for `n = 1`, after `min(5 s · 2^(n-2), 5 min)`
/// otherwise (the expressions read the count before the update:
/// `lease_expiries` is `n - 1` there). Returns the new count.
pub(crate) const EXPIRE_LEASES_SQL: &str = "UPDATE runs SET status = 'pending', \
     wake_at = ?1 + CASE WHEN lease_expiries = 0 THEN 0 \
       ELSE MIN(300000, 5000 << MIN(lease_expiries - 1, 6)) END, \
     lease_expiries = lease_expiries + 1, \
     wake_pending = 0, lease_id = NULL, lease_ms = NULL, lease_expires_at = NULL, \
     updated_at = ?1 \
     WHERE id IN (SELECT id FROM runs INDEXED BY runs_lease \
                  WHERE status = 'running' AND lease_expires_at <= ?1 \
                  ORDER BY lease_expires_at LIMIT ?2) \
     RETURNING id, queue, worker_id, lease_expiries, wake_at";

/// How long after its `n`-th lease expiry in a row (`n >= 1`) a run
/// becomes claimable again: at once after the first (an ordinary crash
/// recovery), then 5 s, 10 s, 20 s, … up to 5 minutes. What
/// [`EXPIRE_LEASES_SQL`] computes (the tests hold it to that).
#[cfg(test)]
pub(crate) fn lease_expiry_delay_ms(n: i64) -> i64 {
    if n <= 1 {
        0
    } else {
        (5_000_i64 << (n - 2).min(6)).min(300_000)
    }
}

/// Extends the leases of up to `?2` running runs to `?1 + lease_ms` (uses
/// `runs_lease`); runs whose lease already lasts that long are left alone,
/// so repeating it with the same `?1` terminates.
pub(crate) const EXTEND_LEASES_SQL: &str = "UPDATE runs SET lease_expires_at = ?1 + lease_ms \
     WHERE id IN (SELECT id FROM runs INDEXED BY runs_lease \
                  WHERE status = 'running' AND lease_expires_at < ?1 + lease_ms LIMIT ?2)";

/// A batch of runs past their deadline (uses `runs_deadline`).
pub(crate) const DUE_DEADLINES_SQL: &str =
    "SELECT id, timeout_ms FROM runs WHERE deadline_at <= ?1 ORDER BY deadline_at LIMIT ?2";

/// Deletes a batch of runs finished before a cutoff (uses `runs_finished`).
pub(crate) const PURGE_SQL: &str = "DELETE FROM runs WHERE id IN \
     (SELECT id FROM runs WHERE completed_at < ?1 ORDER BY completed_at LIMIT ?2)";

/// Re-queues running runs whose lease expired. A run whose lease expired
/// `max_expiries` times in a row (`0`: no limit) fails instead, with
/// `LeaseExpiredRepeatedly`: its workers keep dying while they execute it
/// (a poison run), which would otherwise go on forever and take the other
/// runs of those workers down with it. Returns the number of runs.
pub(crate) fn expire_leases(tx: &mut Tx<'_>, limit: usize, max_expiries: i64) -> Result<usize> {
    struct Expired {
        run_id: String,
        queue: String,
        worker_id: Option<String>,
        consecutive: i64,
        wake_at: i64,
    }
    let expired = tx
        .conn
        .prepare_cached(EXPIRE_LEASES_SQL)?
        .query_map(params![tx.now, limit as i64], |row| {
            Ok(Expired {
                run_id: row.get(0)?,
                queue: row.get(1)?,
                worker_id: row.get(2)?,
                consecutive: row.get(3)?,
                wake_at: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for run in &expired {
        let poisoned = max_expiries > 0 && run.consecutive >= max_expiries;
        let data = JsonObject::new()
            .opt_str("worker_id", run.worker_id.as_deref())
            .int("consecutive", run.consecutive)
            .time("wake_at", (!poisoned).then_some(run.wake_at))
            .finish();
        tx.event(
            &run.run_id,
            RunEventType::RunLeaseExpired,
            None,
            Some(&data),
        )?;
        if poisoned {
            fail_poisoned(tx, &run.run_id, run.consecutive)?;
        } else if run.wake_at > tx.now {
            tracing::warn!(
                run_id = %run.run_id,
                consecutive = run.consecutive,
                retry_in_ms = run.wake_at - tx.now,
                "run lease expired again without progress; delaying its next claim"
            );
        }
        tx.notify_queue(&run.queue);
    }
    tx.add(Stat::LeasesExpired, expired.len());
    Ok(expired.len())
}

/// Fails a run (just re-queued by [`expire_leases`]) whose lease expired
/// `consecutive` times in a row, cancelling its descendants and resolving
/// its parent's step like any other failure.
fn fail_poisoned(tx: &mut Tx<'_>, run_id: &str, consecutive: i64) -> Result<()> {
    let error = error_json(
        "LeaseExpiredRepeatedly",
        &format!(
            "the run's lease expired {consecutive} times in a row without progress: the \
             workers executing it stopped (crashed?) each time (--max-lease-expiries)"
        ),
    );
    let data = JsonObject::new().raw("error", &error).finish();
    let finish = Finish {
        status: RunStatus::Failed,
        output: None,
        error: Some(&error),
        event: RunEventType::RunFailed,
        event_data: Some(&data),
    };
    if finish_run(tx, run_id, &finish, Some("parent run finished"))?.is_some() {
        tracing::warn!(
            run_id,
            consecutive,
            "run failed: its lease expired too many times in a row"
        );
    }
    Ok(())
}

/// Extends the leases of up to `limit` running runs to at least
/// `at + lease_ms`. Returns the number of runs extended.
pub(crate) fn extend_leases(tx: &mut Tx<'_>, at: i64, limit: usize) -> Result<usize> {
    // Expiries only move later: the timer loop needs no wake-up.
    Ok(tx
        .conn
        .prepare_cached(EXTEND_LEASES_SQL)?
        .execute(params![at, limit as i64])?)
}

/// Fails non-terminal runs whose deadline passed (`RunTimedOut`), cancelling
/// their children. Returns the number of runs examined.
pub(crate) fn expire_deadlines(tx: &mut Tx<'_>, limit: usize) -> Result<usize> {
    let due = tx
        .conn
        .prepare_cached(DUE_DEADLINES_SQL)?
        .query_map(params![tx.now, limit as i64], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (run_id, timeout_ms) in &due {
        let timeout_ms = timeout_ms.unwrap_or_default();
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
        if finish_run(tx, run_id, &finish, Some("parent run finished"))?.is_some() {
            tx.count(Stat::RunsTimedOut);
        }
    }
    Ok(due.len())
}

/// Deletes up to `limit` runs that finished before `cutoff` (steps, signals
/// and events cascade). Returns the number of runs deleted.
pub(crate) fn purge_runs(tx: &mut Tx<'_>, cutoff: i64, limit: usize) -> Result<usize> {
    let deleted = tx
        .conn
        .prepare_cached(PURGE_SQL)?
        .execute(params![cutoff, limit as i64])?;
    tx.add(Stat::RunsPurged, deleted);
    Ok(deleted)
}
