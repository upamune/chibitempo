//! The durable execution engine: persistence, leasing, timers and schedules.
//!
//! The HTTP layer only talks to [`Engine`] through the async methods below. All
//! state lives in SQLite; the engine keeps only caches / notifiers in memory.
//!
//! IMPLEMENTATION CONTRACT: the public signatures in this file are fixed (the
//! HTTP layer and OpenAPI document are built against them). See
//! `docs/DESIGN.md` for the required semantics of every operation.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::error::Result;
use crate::metrics::{Gauges, Metrics};
use crate::model::*;

/// `PRAGMA synchronous` setting for the write connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum SyncMode {
    /// fsync on every commit (default). Committed data survives power loss.
    Full,
    /// fsync only at checkpoints. Faster; a power loss (not a process crash)
    /// may roll back the most recent commits.
    Normal,
}

/// Engine configuration (populated from CLI flags / environment in `config.rs`).
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// SQLite database file. Created (with parent directories) if missing.
    pub db_path: PathBuf,
    pub synchronous: SyncMode,
    /// Page cache per connection, in KiB.
    pub cache_size_kib: u32,
    /// `PRAGMA mmap_size` in bytes (0 disables memory mapped I/O).
    pub mmap_size_bytes: u64,
    /// Number of read-only connections.
    pub read_connections: usize,
    /// Lease duration when a poll does not specify one.
    pub default_lease: Duration,
    /// Terminal runs older than this are deleted. `None` keeps them forever.
    pub retention: Option<Duration>,
}

impl EngineConfig {
    /// Defaults suitable for tests: given db path, everything else default.
    pub fn with_db_path(db_path: impl Into<PathBuf>) -> Self {
        Self {
            db_path: db_path.into(),
            synchronous: SyncMode::Full,
            cache_size_kib: 4096,
            mmap_size_bytes: 0,
            read_connections: 2,
            default_lease: Duration::from_secs(30),
            retention: Some(Duration::from_secs(30 * 24 * 3600)),
        }
    }
}

/// The engine. Cheap to share via `Arc`.
pub struct Engine {
    _todo: (),
}

#[allow(unused_variables)]
impl Engine {
    /// Opens (creating / migrating) the database and starts background tasks
    /// (timer loop: lease expiry, run timeouts, schedules, retention).
    pub async fn open(config: EngineConfig, metrics: Arc<Metrics>) -> Result<Arc<Engine>> {
        todo!()
    }

    /// First shutdown phase (called when SIGTERM arrives, while HTTP requests are
    /// still being drained): makes every in-flight and future long-poll
    /// (`poll`, `wait_run`) return immediately. Idempotent, non-blocking.
    pub fn initiate_shutdown(&self) {
        todo!()
    }

    /// Final shutdown phase (after the HTTP server stopped): stops background
    /// tasks, drains queued writes, runs `PRAGMA optimize` and closes the
    /// database. Idempotent. Calls made afterwards fail with `Unavailable`.
    pub async fn shutdown(&self) {
        todo!()
    }

    // ----- runs (client API) -------------------------------------------------

    pub async fn start_run(&self, req: StartRunRequest) -> Result<StartRunResponse> {
        todo!()
    }

    pub async fn get_run(&self, run_id: &str) -> Result<Run> {
        todo!()
    }

    pub async fn list_runs(&self, params: ListRunsParams) -> Result<RunList> {
        todo!()
    }

    pub async fn list_steps(&self, run_id: &str) -> Result<StepList> {
        todo!()
    }

    pub async fn list_events(&self, run_id: &str, params: ListEventsParams) -> Result<EventList> {
        todo!()
    }

    pub async fn cancel_run(&self, run_id: &str, req: CancelRunRequest) -> Result<Run> {
        todo!()
    }

    pub async fn retry_run(&self, run_id: &str) -> Result<Run> {
        todo!()
    }

    pub async fn delete_run(&self, run_id: &str) -> Result<()> {
        todo!()
    }

    pub async fn send_signal(&self, run_id: &str, req: SendSignalRequest) -> Result<SendSignalResponse> {
        todo!()
    }

    /// Long-poll until the run is terminal or `timeout` elapses; returns the
    /// run's state at that moment (terminal or not).
    pub async fn wait_run(&self, run_id: &str, timeout: Duration) -> Result<Run> {
        todo!()
    }

    // ----- worker protocol ---------------------------------------------------

    pub async fn poll(&self, req: PollRequest) -> Result<PollResponse> {
        todo!()
    }

    pub async fn heartbeat(&self, req: HeartbeatRequest) -> Result<HeartbeatResponse> {
        todo!()
    }

    pub async fn complete_step(&self, run_id: &str, req: CompleteStepRequest) -> Result<Step> {
        todo!()
    }

    pub async fn fail_step(&self, run_id: &str, req: FailStepRequest) -> Result<Step> {
        todo!()
    }

    pub async fn sleep_step(&self, run_id: &str, req: SleepStepRequest) -> Result<Step> {
        todo!()
    }

    pub async fn wait_signal_step(&self, run_id: &str, req: WaitSignalStepRequest) -> Result<Step> {
        todo!()
    }

    pub async fn invoke_step(&self, run_id: &str, req: InvokeStepRequest) -> Result<Step> {
        todo!()
    }

    pub async fn suspend_run(&self, run_id: &str, req: LeaseRequest) -> Result<RunSummary> {
        todo!()
    }

    pub async fn complete_run(&self, run_id: &str, req: CompleteRunRequest) -> Result<RunSummary> {
        todo!()
    }

    pub async fn fail_run(&self, run_id: &str, req: FailRunRequest) -> Result<RunSummary> {
        todo!()
    }

    pub async fn release_run(&self, run_id: &str, req: ReleaseRunRequest) -> Result<RunSummary> {
        todo!()
    }

    // ----- schedules ---------------------------------------------------------

    /// Creates or replaces a schedule. Returns the schedule and whether it was created.
    pub async fn upsert_schedule(&self, id: &str, req: UpsertScheduleRequest) -> Result<(Schedule, bool)> {
        todo!()
    }

    pub async fn get_schedule(&self, id: &str) -> Result<Schedule> {
        todo!()
    }

    pub async fn list_schedules(&self) -> Result<ScheduleList> {
        todo!()
    }

    pub async fn delete_schedule(&self, id: &str) -> Result<()> {
        todo!()
    }

    pub async fn pause_schedule(&self, id: &str) -> Result<Schedule> {
        todo!()
    }

    pub async fn resume_schedule(&self, id: &str) -> Result<Schedule> {
        todo!()
    }

    /// Starts a run from the schedule immediately (ignores the overlap policy).
    pub async fn trigger_schedule(&self, id: &str) -> Result<StartRunResponse> {
        todo!()
    }

    // ----- system ------------------------------------------------------------

    pub async fn list_workers(&self) -> Result<WorkerList> {
        todo!()
    }

    pub async fn stats(&self) -> Result<Stats> {
        todo!()
    }

    /// Readiness probe: succeeds when the database answers a trivial query.
    pub async fn ready(&self) -> Result<()> {
        todo!()
    }

    /// Gauges sampled for `/metrics`.
    pub async fn gauges(&self) -> Result<Gauges> {
        todo!()
    }

    pub fn metrics(&self) -> &Arc<Metrics> {
        todo!()
    }
}
