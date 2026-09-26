//! Write-job context and the side effects applied after commit.

use rusqlite::Connection;

use crate::error::Result;
use crate::metrics::Metrics;
use crate::model::RunEventType;

/// Metric counters bumped by write jobs. They are applied only after the
/// transaction committed, so failed or rolled back jobs are never counted.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Stat {
    RunsCreated,
    RunsCompleted,
    RunsFailed,
    RunsCancelled,
    RunsTimedOut,
    RunsLeased,
    LeasesExpired,
    StepsCompleted,
    StepsFailed,
    StepsRetried,
    SignalsReceived,
    ScheduleFires,
    ScheduleSkips,
    RunsPurged,
}

impl Stat {
    const COUNT: usize = Stat::RunsPurged as usize + 1;

    const ALL: [Stat; Stat::COUNT] = [
        Stat::RunsCreated,
        Stat::RunsCompleted,
        Stat::RunsFailed,
        Stat::RunsCancelled,
        Stat::RunsTimedOut,
        Stat::RunsLeased,
        Stat::LeasesExpired,
        Stat::StepsCompleted,
        Stat::StepsFailed,
        Stat::StepsRetried,
        Stat::SignalsReceived,
        Stat::ScheduleFires,
        Stat::ScheduleSkips,
        Stat::RunsPurged,
    ];

    fn counter(self, m: &Metrics) -> &crate::metrics::Counter {
        match self {
            Stat::RunsCreated => &m.runs_created,
            Stat::RunsCompleted => &m.runs_completed,
            Stat::RunsFailed => &m.runs_failed,
            Stat::RunsCancelled => &m.runs_cancelled,
            Stat::RunsTimedOut => &m.runs_timed_out,
            Stat::RunsLeased => &m.runs_leased,
            Stat::LeasesExpired => &m.leases_expired,
            Stat::StepsCompleted => &m.steps_completed,
            Stat::StepsFailed => &m.steps_failed,
            Stat::StepsRetried => &m.steps_retried,
            Stat::SignalsReceived => &m.signals_received,
            Stat::ScheduleFires => &m.schedule_fires,
            Stat::ScheduleSkips => &m.schedule_skips,
            Stat::RunsPurged => &m.runs_purged,
        }
    }
}

/// In-memory consequences of a write job, applied once it has committed.
#[derive(Debug, Default)]
pub(crate) struct Effects {
    /// Queues whose long-polls must re-check for claimable runs.
    pub(crate) queues: Vec<String>,
    /// Runs that reached a terminal state (or were deleted): wake `wait_run`.
    pub(crate) finished_runs: Vec<String>,
    /// Earliest new timer-loop deadline (lease expiry, run deadline, schedule).
    pub(crate) timer_at: Option<i64>,
    counts: [u32; Stat::COUNT],
}

impl Effects {
    /// Adds the collected counts to `metrics`.
    pub(crate) fn apply_metrics(&self, metrics: &Metrics) {
        for (stat, &n) in Stat::ALL.iter().zip(&self.counts) {
            if n > 0 {
                stat.counter(metrics).add(u64::from(n));
            }
        }
    }
}

/// Context handed to every write job: the connection (inside the batch
/// transaction), the time the job started and the effects it accumulates.
pub(crate) struct Tx<'c> {
    pub(crate) conn: &'c Connection,
    /// Server clock (epoch ms) at the start of the job.
    pub(crate) now: i64,
    pub(crate) fx: Effects,
    /// Descendants this job may still cancel itself when runs it finishes
    /// cascade; the rest of a cascade is left to the timer loop
    /// (`runs::CASCADE_INLINE`).
    pub(crate) cascade_budget: usize,
}

impl<'c> Tx<'c> {
    pub(crate) fn new(conn: &'c Connection, now: i64) -> Self {
        Tx {
            conn,
            now,
            fx: Effects::default(),
            cascade_budget: super::runs::CASCADE_INLINE,
        }
    }

    /// Appends a history event.
    pub(crate) fn event(
        &self,
        run_id: &str,
        event_type: RunEventType,
        step_key: Option<&str>,
        data: Option<&str>,
    ) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO events (run_id, type, step_key, data, at) VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute((run_id, event_type.as_str(), step_key, data, self.now))?;
        Ok(())
    }

    /// Wakes long-polls on `queue` after commit.
    pub(crate) fn notify_queue(&mut self, queue: &str) {
        if !self.fx.queues.iter().any(|q| q == queue) {
            self.fx.queues.push(queue.to_owned());
        }
    }

    /// Wakes `wait_run` callers of `run_id` after commit.
    pub(crate) fn run_finished(&mut self, run_id: &str) {
        self.fx.finished_runs.push(run_id.to_owned());
    }

    /// Tells the timer loop that something is due at `at` (epoch ms).
    pub(crate) fn timer_at(&mut self, at: i64) {
        self.fx.timer_at = Some(self.fx.timer_at.map_or(at, |t| t.min(at)));
    }

    /// Bumps a metric counter after commit.
    pub(crate) fn count(&mut self, stat: Stat) {
        self.add(stat, 1);
    }

    /// Adds `n` to a metric counter after commit.
    pub(crate) fn add(&mut self, stat: Stat, n: usize) {
        let slot = &mut self.fx.counts[stat as usize];
        *slot = slot.saturating_add(u32::try_from(n).unwrap_or(u32::MAX));
    }
}
