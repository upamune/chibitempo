//! The timer loop (`docs/DESIGN.md` §4.3): lease expiry, run timeouts,
//! schedule firing, retention and periodic `PRAGMA optimize`.
//!
//! The loop sleeps until the earliest due item (capped at [`MAX_SLEEP_MS`]) and
//! is woken early through `Inner::timer_wake` whenever a commit may have moved
//! one of them earlier. All work happens in bounded batches, one write job per
//! batch, so the writer is never blocked for long. Every decision uses the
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
use super::runs::{Finish, error_json, finish_run};
use super::schedules::{self, FireOutcome};
use super::tx::{Stat, Tx};
use crate::db;
use crate::error::{EngineError, Result};
use crate::model::*;

/// Longest sleep between two passes.
const MAX_SLEEP_MS: i64 = 30_000;
/// Pause after a failed pass or when due work could not be processed.
const RETRY_DELAY_MS: i64 = 1_000;
/// Rows per write job.
const LEASE_BATCH: usize = 500;
const DEADLINE_BATCH: usize = 100;
const SCHEDULE_BATCH: usize = 100;
const PURGE_BATCH: usize = 100;
/// How often retention runs.
const RETENTION_INTERVAL_MS: i64 = 3_600_000;
/// How often `PRAGMA optimize` runs.
const OPTIMIZE_INTERVAL_MS: i64 = 6 * 3_600_000;
/// Pages released per retention sweep.
const INCREMENTAL_VACUUM: &str = "PRAGMA incremental_vacuum(1000)";

/// A batch of due schedules (uses `schedules_due`).
pub(crate) const DUE_SCHEDULES_SQL: &str =
    "SELECT id FROM schedules WHERE next_fire_at <= ?1 ORDER BY next_fire_at LIMIT ?2";

/// Periodic-work bookkeeping of the timer loop.
pub(crate) struct TimerState {
    next_retention_at: i64,
    next_optimize_at: i64,
}

impl TimerState {
    /// Retention runs on the first pass; `optimize` after the first interval.
    pub(crate) fn new(now: i64) -> Self {
        TimerState {
            next_retention_at: now,
            next_optimize_at: now + OPTIMIZE_INTERVAL_MS,
        }
    }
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
            (next - inner.clock.now_ms()).clamp(0, MAX_SLEEP_MS)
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
        let due = self.read(reads::next_due).await?;
        if due.lease_expiry.is_some_and(|t| t <= now) {
            self.batches(LEASE_BATCH, |tx| expire_leases(tx, LEASE_BATCH))
                .await?;
        }
        if due.deadline.is_some_and(|t| t <= now) {
            self.batches(DEADLINE_BATCH, |tx| expire_deadlines(tx, DEADLINE_BATCH))
                .await?;
        }
        if due.schedule.is_some_and(|t| t <= now) {
            self.fire_schedules().await?;
        }
        if let Some(retention) = self.retention_ms {
            if now >= state.next_retention_at {
                self.purge(now.saturating_sub(retention)).await?;
                state.next_retention_at = now + RETENTION_INTERVAL_MS;
            }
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
        if self.retention_ms.is_some() {
            next = next.min(state.next_retention_at);
        }
        Ok(next.min(state.next_optimize_at))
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

    /// Deletes terminal runs that finished before `cutoff`, then returns
    /// free pages to the file system.
    async fn purge(self: &Arc<Self>, cutoff: i64) -> Result<()> {
        let purged = self
            .batches(PURGE_BATCH, move |tx| purge_runs(tx, cutoff, PURGE_BATCH))
            .await?;
        if purged > 0 {
            tracing::info!(runs = purged, "retention purged finished runs");
            self.write(|tx| Ok(db::run_to_completion(tx.conn, INCREMENTAL_VACUUM)?))
                .await?;
        }
        Ok(())
    }
}

/// Re-queues a batch of runs whose lease expired (uses `runs_lease`).
pub(crate) const EXPIRE_LEASES_SQL: &str = "UPDATE runs SET status = 'pending', wake_at = ?1, \
     wake_pending = 0, lease_id = NULL, lease_ms = NULL, lease_expires_at = NULL, \
     updated_at = ?1 \
     WHERE id IN (SELECT id FROM runs INDEXED BY runs_lease \
                  WHERE status = 'running' AND lease_expires_at <= ?1 \
                  ORDER BY lease_expires_at LIMIT ?2) \
     RETURNING id, queue, worker_id";

/// A batch of runs past their deadline (uses `runs_deadline`).
pub(crate) const DUE_DEADLINES_SQL: &str =
    "SELECT id, timeout_ms FROM runs WHERE deadline_at <= ?1 ORDER BY deadline_at LIMIT ?2";

/// Deletes a batch of runs finished before a cutoff (uses `runs_finished`).
pub(crate) const PURGE_SQL: &str = "DELETE FROM runs WHERE id IN \
     (SELECT id FROM runs WHERE completed_at < ?1 ORDER BY completed_at LIMIT ?2)";

/// Re-queues running runs whose lease expired. Returns the number of runs.
pub(crate) fn expire_leases(tx: &mut Tx<'_>, limit: usize) -> Result<usize> {
    let expired = tx
        .conn
        .prepare_cached(EXPIRE_LEASES_SQL)?
        .query_map(params![tx.now, limit as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (run_id, queue, worker_id) in &expired {
        let data = JsonObject::new()
            .opt_str("worker_id", worker_id.as_deref())
            .finish();
        tx.event(run_id, RunEventType::RunLeaseExpired, None, Some(&data))?;
        tx.notify_queue(queue);
    }
    tx.add(Stat::LeasesExpired, expired.len());
    Ok(expired.len())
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
