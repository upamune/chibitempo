//! The durable execution engine: persistence, leasing, timers and schedules.
//!
//! The HTTP layer only talks to [`Engine`] through the async methods below. All
//! state lives in SQLite; the engine keeps only notifiers and the worker
//! registry in memory.
//!
//! IMPLEMENTATION CONTRACT: the public signatures in this file are fixed (the
//! HTTP layer and OpenAPI document are built against them). See
//! `docs/DESIGN.md` for the required semantics of every operation.
//!
//! Layout:
//! * `runs`, `worker`, `schedules`, `timers` — the bodies of write jobs. Each
//!   is a plain function of a `tx::Tx` (connection, `now`, effects), which
//!   makes every transition testable with an explicit clock.
//! * `reads` — queries served by the read pool.
//! * `notify`, `registry` — in-memory long-poll wake-ups and worker registry.

mod budget;
mod clock;
mod json;
mod notify;
mod reads;
mod registry;
mod rows;
mod runs;
mod schedules;
mod timers;
mod tx;
mod validate;
mod worker;

#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rusqlite::Connection;
use serde_json::value::RawValue;
use tokio::sync::{Notify, broadcast, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::db::{self, ReadPool, Writer};
use crate::disk::DiskWatermark;
use crate::error::{EngineError, Result};
use crate::metrics::{Gauges, Metrics};
use crate::model::*;

use budget::ByteBudget;
pub(crate) use budget::Reservation;
use clock::Clock;
use notify::KeyedNotify;
use registry::{Departures, Registry};
use runs::{Finish, NewRun, StartAt};
use tx::{Effects, Tx};
use worker::{Claim, PollSpec, Probe};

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
    /// Limit on a run's step history (outputs, errors and keys of its steps
    /// plus a fixed overhead per step), which every claim loads and sends to
    /// the worker. Step results beyond it are rejected with 413; a run that
    /// exceeds it otherwise (signals, child results) fails when next claimed.
    pub max_history_bytes: u64,
    /// Server-wide limit on the input and step history of the tasks being
    /// handed out at once (claimed, response not yet serialized). A poll
    /// that finds no room waits; a single task larger than the limit goes
    /// out alone.
    pub task_budget_bytes: u64,
    /// A run whose lease expires this many times in a row without progress
    /// in between (its workers crash while executing it) fails with
    /// `LeaseExpiredRepeatedly`. `0`: never.
    pub max_lease_expiries: u32,
    /// Extend the leases of running runs to at least `now + lease_ms` when
    /// the engine opens and when the timer loop wakes up much later than it
    /// planned (the server or the machine was stopped or frozen), before
    /// expiring any: live workers get a lease period to reconnect.
    pub lease_grace: bool,
    /// Order in which a poll hands out the ready runs of several workflows.
    pub dispatch_order: DispatchOrder,
    /// Retries of a failed step are scheduled at least this long after the
    /// failure (`fail_step` raises a smaller `retry_delay_ms`). Zero
    /// disables the floor.
    pub min_retry_delay: Duration,
    /// Free space on the database's file system below which new work is
    /// refused (`insufficient_storage`, see [`crate::disk`]); `0` disables
    /// the check (the free space is still sampled for `/metrics`).
    pub min_free_disk_bytes: u64,
}

/// Default of [`EngineConfig::max_history_bytes`] (32 MiB).
pub const DEFAULT_MAX_HISTORY_BYTES: u64 = 32 * 1024 * 1024;

/// Default of [`EngineConfig::task_budget_bytes`] (32 MiB: two full polls).
pub const DEFAULT_TASK_BUDGET_BYTES: u64 = 32 * 1024 * 1024;

/// Default of [`EngineConfig::max_lease_expiries`].
pub const DEFAULT_MAX_LEASE_EXPIRIES: u32 = 5;

/// Default of [`EngineConfig::min_retry_delay`] (1 s).
pub const DEFAULT_MIN_RETRY_DELAY: Duration = Duration::from_secs(1);

/// How a poll orders the ready runs of the workflows it lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum DispatchOrder {
    /// The workflow with the fewest running runs (counting those this poll
    /// already picked) goes first; oldest first within a workflow. A
    /// backlog of one workflow does not hold up the others on the same
    /// queue (default).
    #[default]
    Fair,
    /// Oldest first (`wake_at`, then id) across all workflows.
    Fifo,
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
            max_history_bytes: DEFAULT_MAX_HISTORY_BYTES,
            task_budget_bytes: DEFAULT_TASK_BUDGET_BYTES,
            max_lease_expiries: DEFAULT_MAX_LEASE_EXPIRIES,
            lease_grace: true,
            dispatch_order: DispatchOrder::Fair,
            min_retry_delay: DEFAULT_MIN_RETRY_DELAY,
            min_free_disk_bytes: 0,
        }
    }
}

/// Default and maximum long-poll duration of `poll`.
const DEFAULT_POLL_WAIT_MS: u64 = 30_000;
const MAX_POLL_WAIT_MS: u64 = 60_000;
/// Default / maximum number of tasks handed out per poll.
const DEFAULT_MAX_TASKS: u32 = 1;
const MAX_TASKS: u32 = 100;
/// Allowed lease durations.
const MIN_LEASE_MS: u64 = 1_000;
const MAX_LEASE_MS: u64 = 3_600_000;
/// Upper bound on the number of workflows in one poll / leases in one heartbeat.
const MAX_POLL_WORKFLOWS: usize = 1_000;
const MAX_HEARTBEAT_LEASES: usize = 10_000;
/// Default catch-up window of schedules (24 h).
const DEFAULT_CATCHUP_WINDOW_MS: i64 = 86_400_000;
/// Default and maximum long-poll duration of `wait_runs`.
const DEFAULT_WAIT_MS: u64 = 30_000;
const MAX_WAIT_MS: u64 = 60_000;
/// Upper bound on the number of runs in one `wait_runs` request.
const MAX_WAIT_RUN_IDS: usize = 1_000;
/// `wait_runs` reads its runs in read jobs of at most this many ids, so one
/// request never holds a read connection for long.
const WAIT_READ_CHUNK: usize = 128;
/// A `wait_runs` response stops taking terminal runs once their payloads
/// reach this many bytes (it always takes at least one); the rest is
/// returned by the next call, which answers at once.
const MAX_WAIT_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Batches of finished run ids that `wait_runs` callers may fall behind by
/// before they re-read all of their runs instead (see [`Inner::finished`]).
const FINISHED_CHANNEL_CAPACITY: usize = 1_024;
/// After the first of its runs finished, a waiting `wait_runs` call keeps
/// collecting finished runs this long (at most until its deadline) before
/// it answers, so that runs finishing in quick succession share a response
/// (and the client's next request) instead of costing one each.
const WAIT_LINGER: Duration = Duration::from_millis(25);
/// `deregister_worker` releases the worker's runs in write jobs of this size.
const RELEASE_BATCH: usize = 500;

/// State shared by the engine, its background tasks and detached claim tasks.
struct Inner {
    metrics: Arc<Metrics>,
    clock: Clock,
    writer: Writer,
    readers: ReadPool,
    db_path: PathBuf,
    default_lease_ms: i64,
    retention_ms: Option<i64>,
    max_history_bytes: i64,
    /// [`EngineConfig::max_lease_expiries`]; `0` means no limit.
    max_lease_expiries: i64,
    /// [`EngineConfig::lease_grace`].
    lease_grace: bool,
    dispatch_order: DispatchOrder,
    /// [`EngineConfig::min_retry_delay`] in ms.
    min_retry_delay_ms: i64,
    /// Memory for tasks being handed out (claimed, not yet serialized).
    task_budget: Arc<ByteBudget>,
    /// Long-polls per queue.
    queues: KeyedNotify,
    /// `wait_run` callers per run id.
    run_waiters: KeyedNotify,
    /// The ids of the runs each committed write job finished or deleted, for
    /// `wait_runs` callers (one message per job, sent only while somebody
    /// listens). A caller subscribes before it reads its runs, and one that
    /// falls behind (`Lagged`) re-reads all of them: no wake-up is lost.
    finished: broadcast::Sender<Arc<Vec<String>>>,
    registry: Registry,
    /// Recently deregistered workers; their polls still in flight lease nothing.
    departures: Departures,
    /// Number of polls currently waiting (gauge).
    poll_waiters: AtomicU64,
    /// Set by `initiate_shutdown`: long-polls return immediately.
    shutting_down: watch::Sender<bool>,
    /// Set by `shutdown`: every operation fails with `Unavailable`.
    closed: AtomicBool,
    /// Wakes the timer loop early (permit semantics, nothing is lost).
    timer_wake: Arc<Notify>,
    /// When the timer loop plans to wake up next (epoch ms).
    timer_next: AtomicI64,
    /// Free disk space watermark: new work is refused while it is low.
    disk: Arc<DiskWatermark>,
    started: Instant,
}

impl Inner {
    fn ensure_open(&self) -> Result<()> {
        if self.closed.load(Ordering::Acquire) {
            Err(EngineError::Unavailable)
        } else {
            Ok(())
        }
    }

    fn is_shutting_down(&self) -> bool {
        *self.shutting_down.borrow()
    }

    /// Runs `job` in a write transaction (group committed) and applies its
    /// effects (notifications, metrics) once it has been committed.
    ///
    /// The effects are applied on the writer thread right after the commit,
    /// not by the caller: a caller that stops waiting (an HTTP request whose
    /// client disconnected) must not swallow the wake-ups of committed work.
    async fn write<T, F>(self: &Arc<Self>, job: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Tx<'_>) -> Result<T> + Send + 'static,
    {
        self.ensure_open()?;
        let clock = self.clock.clone();
        let inner = Arc::clone(self);
        let (out, _) = self
            .writer
            .run_then(
                move |conn| {
                    let mut tx = Tx::new(conn, clock.now_ms());
                    let out = job(&mut tx)?;
                    Ok((out, tx.fx))
                },
                move |(_, effects): &mut (T, Effects)| inner.apply(std::mem::take(effects)),
            )
            .await?;
        Ok(out)
    }

    /// Runs `query` on the read pool.
    async fn read<T, F>(&self, query: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        self.ensure_open()?;
        self.readers.run(query).await
    }

    fn apply(&self, mut effects: Effects) {
        for queue in &effects.queues {
            self.queues.notify(queue);
        }
        for run_id in &effects.finished_runs {
            self.run_waiters.notify(run_id);
        }
        if !effects.finished_runs.is_empty() && self.finished.receiver_count() > 0 {
            // Fails only if the last receiver went away in the meantime.
            let _ = self
                .finished
                .send(Arc::new(std::mem::take(&mut effects.finished_runs)));
        }
        if let Some(at) = effects.timer_at
            && at < self.timer_next.load(Ordering::Acquire)
        {
            self.timer_wake.notify_one();
        }
        effects.apply_metrics(&self.metrics);
    }

    fn validate_poll(&self, req: PollRequest) -> Result<(PollSpec, Duration)> {
        validate::worker_id(&req.worker_id)?;
        let queue = validate::queue(req.queue)?;
        let max_tasks = match req.max_tasks {
            None => DEFAULT_MAX_TASKS,
            Some(n) if (1..=MAX_TASKS).contains(&n) => n,
            Some(_) => {
                return Err(EngineError::invalid(format!(
                    "max_tasks must be between 1 and {MAX_TASKS}"
                )));
            }
        };
        let wait_ms = req.wait_ms.unwrap_or(DEFAULT_POLL_WAIT_MS);
        if wait_ms > MAX_POLL_WAIT_MS {
            return Err(EngineError::invalid(format!(
                "wait_ms must be between 0 and {MAX_POLL_WAIT_MS}"
            )));
        }
        let lease_ms = match req.lease_ms {
            None => self.default_lease_ms,
            Some(ms) if (MIN_LEASE_MS..=MAX_LEASE_MS).contains(&ms) => ms as i64,
            Some(_) => {
                return Err(EngineError::invalid(format!(
                    "lease_ms must be between {MIN_LEASE_MS} and {MAX_LEASE_MS}"
                )));
            }
        };
        if req.workflows.is_empty() || req.workflows.len() > MAX_POLL_WORKFLOWS {
            return Err(EngineError::invalid(format!(
                "workflows must list 1-{MAX_POLL_WORKFLOWS} workflows"
            )));
        }
        let mut seen = HashSet::with_capacity(req.workflows.len());
        for wf in &req.workflows {
            validate::name("workflow", &wf.name)?;
            if !seen.insert(wf.name.as_str()) {
                return Err(EngineError::invalid(format!(
                    "workflow {:?} is listed more than once",
                    wf.name
                )));
            }
        }
        drop(seen);
        let mut workflows = Vec::with_capacity(req.workflows.len());
        for wf in req.workflows {
            let limit = match wf.max_tasks {
                None => max_tasks,
                Some(0) => {
                    return Err(EngineError::invalid(
                        "workflow max_tasks must be at least 1",
                    ));
                }
                Some(n) => n.min(max_tasks),
            };
            let default_timeout_ms = wf
                .default_timeout_ms
                .map(|t| {
                    validate::timeout_ms(Some(t)).map_err(|_| {
                        EngineError::invalid(
                            "default_timeout_ms must be a positive number of milliseconds",
                        )
                    })
                })
                .transpose()?
                .flatten();
            workflows.push(worker::PolledWorkflow {
                name: wf.name,
                limit,
                default_timeout_ms,
            });
        }
        let spec = PollSpec {
            worker_id: req.worker_id,
            queue,
            workflows,
            max_tasks,
            lease_ms,
            max_history_bytes: self.max_history_bytes,
            budget: Arc::clone(&self.task_budget),
            dispatch_order: self.dispatch_order,
            suspect_after: worker::suspect_after(self.max_lease_expiries),
        };
        Ok((spec, Duration::from_millis(wait_ms)))
    }

    /// Long-poll for tasks (§4.2). Answers without tasks as soon as
    /// `interrupt` completes while waiting.
    async fn poll(
        self: &Arc<Self>,
        req: PollRequest,
        interrupt: impl Future<Output = ()>,
    ) -> Result<PollResponse> {
        self.ensure_open()?;
        self.metrics.polls.inc();
        let (spec, wait) = self.validate_poll(req)?;
        self.registry.record_poll(
            &spec.worker_id,
            &spec.queue,
            spec.workflows.iter().map(|wf| wf.name.as_str()),
            self.clock.now_ms(),
        );
        let spec = Arc::new(spec);
        // A deregistration of this worker from now on ends the poll.
        let since = self.departures.current();
        let deadline = Instant::now() + wait;
        let mut shutdown = self.shutting_down.subscribe();
        let subscription = self.queues.subscribe(&spec.queue);
        tokio::pin!(interrupt);
        loop {
            // Register interest before querying so that a commit landing
            // between the claim and the wait still wakes us.
            let notified = subscription.notify().notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let released = self.task_budget.released();
            tokio::pin!(released);
            if *shutdown.borrow() || self.departures.departed_since(&spec.worker_id, since) {
                return Ok(PollResponse::empty());
            }
            let probe_spec = spec.clone();
            let now_ms = self.clock.now_ms();
            let probe = self
                .read(move |conn| worker::probe(conn, &probe_spec, now_ms))
                .await?;
            let (next_wake_at, budget_exhausted) = match probe {
                Probe::Idle { next_wake_at } => (next_wake_at, false),
                Probe::Ready => match self.claim_detached(spec.clone(), since).await? {
                    // No await point follows: once taken out of the guard,
                    // the tasks are part of the response.
                    Claimed::Tasks(claimed) => return Ok(claimed.into_response()),
                    Claimed::Idle {
                        next_wake_at,
                        budget_exhausted,
                    } => (next_wake_at, budget_exhausted),
                },
            };
            let now = Instant::now();
            if now >= deadline {
                return Ok(PollResponse::empty());
            }
            let wake = match next_wake_at {
                Some(at) => {
                    let in_ms = u64::try_from(at - self.clock.now_ms()).unwrap_or(0);
                    deadline.min(now + Duration::from_millis(in_ms))
                }
                None => deadline,
            };
            let _waiting = WaiterGuard::new(&self.poll_waiters);
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep_until(wake) => {}
                // Runs are ready, but other responses hold the memory.
                _ = &mut released, if budget_exhausted => {}
                _ = shutdown.wait_for(|stopping| *stopping) => {
                    return Ok(PollResponse::empty());
                }
                () = &mut interrupt => return Ok(PollResponse::empty()),
            }
        }
    }

    /// Runs one claim in a detached task, so the claim itself cannot be
    /// interrupted half-way by the poll request being dropped. If the request
    /// is gone before it takes the tasks out of [`ClaimedTasks`], the guard
    /// puts the runs back instead of leaving them leased until expiry.
    ///
    /// Leases nothing if the worker deregistered after `since`. That is
    /// checked inside the write job, which the writer orders against the job
    /// releasing the worker's runs: a claim committed before that job is
    /// released by it, one committed after it sees the deregistration.
    async fn claim_detached(self: &Arc<Self>, spec: Arc<PollSpec>, since: u64) -> Result<Claimed> {
        let (reply, result) = oneshot::channel();
        let inner = Arc::clone(self);
        tokio::spawn(async move {
            let job_inner = Arc::clone(&inner);
            let claimed = inner
                .write(move |tx| {
                    if job_inner.departures.departed_since(&spec.worker_id, since) {
                        return Ok(Claim::Idle {
                            next_wake_at: None,
                            budget_exhausted: false,
                        });
                    }
                    worker::claim(tx, &spec)
                })
                .await
                .map(|claim| match claim {
                    Claim::Tasks(tasks, reservation) => Claimed::Tasks(ClaimedTasks {
                        inner: Arc::clone(&inner),
                        tasks,
                        reservation: Some(reservation),
                    }),
                    Claim::Idle {
                        next_wake_at,
                        budget_exhausted,
                    } => Claimed::Idle {
                        next_wake_at,
                        budget_exhausted,
                    },
                });
            // When the poll request is gone the value is dropped here (or
            // inside the channel), which releases the leases.
            let _ = reply.send(claimed);
        });
        result
            .await
            .map_err(|_| EngineError::Internal(anyhow::anyhow!("claim task ended unexpectedly")))?
    }

    async fn get_run(&self, run_id: String) -> Result<Run> {
        self.read(move |conn| {
            reads::load_run(conn, &run_id)?.ok_or_else(|| EngineError::not_found("run", run_id))
        })
        .await
    }

    /// The terminal and the missing runs among `ids` (`wait_runs`), read in
    /// chunks of [`WAIT_READ_CHUNK`] ids. The runs' payloads are reserved in
    /// the task budget until the response is dropped; the flag is set when
    /// a terminal run was left out because the budget had no room.
    async fn read_finished(&self, ids: &Arc<[String]>) -> Result<(WaitRunsResponse, bool)> {
        let mut out = WaitRunsResponse::empty();
        let mut reservation = Reservation::new(&self.task_budget);
        let mut limit = MAX_WAIT_RESPONSE_BYTES;
        let mut exhausted = false;
        let mut start = 0;
        // A response with runs goes out once it is full or the budget ran
        // out; one without runs reads on, as missing ids (which it reports
        // at once) may follow in later chunks.
        while start < ids.len() && (out.runs.is_empty() || (limit > 0 && !exhausted)) {
            let end = ids.len().min(start + WAIT_READ_CHUNK);
            let chunk = Arc::clone(ids);
            let take_one = out.runs.is_empty();
            let (found, left, returned) = self
                .read(move |conn| {
                    let mut found = reads::Finished {
                        budget_exhausted: exhausted,
                        ..reads::Finished::default()
                    };
                    reads::finished_runs(
                        conn,
                        &chunk[start..end],
                        &mut limit,
                        take_one,
                        &mut reservation,
                        &mut found,
                    )?;
                    Ok((found, limit, reservation))
                })
                .await?;
            out.runs.extend(found.runs);
            out.missing.extend(found.missing);
            exhausted = found.budget_exhausted;
            limit = left;
            reservation = returned;
            start = end;
        }
        if !out.runs.is_empty() {
            out.reservation = Some(reservation);
        }
        Ok((out, exhausted))
    }
}

/// What woke a waiting `wait_runs` call.
enum Woken {
    /// Some of its runs finished or were deleted.
    Runs,
    /// It fell behind the finished-runs channel: any of its runs may have finished.
    Lagged,
    /// The task budget, which had no room for its finished runs, released memory.
    Released,
    /// The deadline passed, shutdown began or the HTTP server wants the connection.
    Stop,
}

/// Collects the indices of `ids` (sorted) listed in `batch` into `hits`
/// (possibly more than once).
fn finished_among(ids: &[String], batch: &[String], hits: &mut Vec<usize>) {
    hits.extend(batch.iter().filter_map(|id| ids.binary_search(id).ok()));
}

/// Adds everything already queued on `rx` to `hits`; `false` if `rx` lagged.
fn drain_finished(
    rx: &mut broadcast::Receiver<Arc<Vec<String>>>,
    ids: &[String],
    hits: &mut Vec<usize>,
) -> bool {
    loop {
        match rx.try_recv() {
            Ok(batch) => finished_among(ids, &batch, hits),
            Err(broadcast::error::TryRecvError::Lagged(_)) => return false,
            Err(_) => return true,
        }
    }
}

/// Outcome of [`Inner::claim_detached`].
enum Claimed {
    Tasks(ClaimedTasks),
    Idle {
        next_wake_at: Option<i64>,
        budget_exhausted: bool,
    },
}

/// Freshly leased tasks on their way to a poll response. Dropping it without
/// calling [`ClaimedTasks::into_response`] (the poll request was dropped) puts the
/// runs back: status `pending`, event `run.released` `{reason: "poll aborted"}`.
struct ClaimedTasks {
    inner: Arc<Inner>,
    tasks: Vec<Task>,
    reservation: Option<budget::Reservation>,
}

impl ClaimedTasks {
    /// The poll response, which keeps the tasks' memory reserved until it
    /// is dropped (after serialization).
    fn into_response(mut self) -> PollResponse {
        PollResponse {
            tasks: std::mem::take(&mut self.tasks),
            reservation: self.reservation.take(),
        }
    }
}

impl Drop for ClaimedTasks {
    fn drop(&mut self) {
        if self.tasks.is_empty() {
            return;
        }
        let leases: Vec<(String, String)> = self
            .tasks
            .drain(..)
            .map(|t| (t.run.summary.id, t.lease_id))
            .collect();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                runs = leases.len(),
                "poll aborted outside the runtime; runs stay leased until their lease expires"
            );
            return;
        };
        tracing::debug!(runs = leases.len(), "poll aborted; releasing claimed runs");
        let inner = Arc::clone(&self.inner);
        runtime.spawn(async move {
            if let Err(e) = inner
                .write(move |tx| worker::release_abandoned(tx, &leases))
                .await
            {
                tracing::warn!(error = %e, "releasing runs of an aborted poll failed");
            }
        });
    }
}

/// Counts a waiting long-poll for the `poll_waiters` gauge.
struct WaiterGuard<'a>(&'a AtomicU64);

impl<'a> WaiterGuard<'a> {
    fn new(counter: &'a AtomicU64) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        WaiterGuard(counter)
    }
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Borrows an optional opaque JSON payload as text.
fn raw(value: &Option<JsonValue>) -> Option<&str> {
    value.as_deref().map(RawValue::get)
}

/// The engine. Cheap to share via `Arc`.
pub struct Engine {
    inner: Arc<Inner>,
    timer: Mutex<Option<JoinHandle<()>>>,
    /// Advisory lock on the database file ([`db::lock_database`]), released
    /// by [`Engine::shutdown`] (or when the engine is dropped).
    db_lock: Mutex<Option<std::fs::File>>,
    timer_stop: watch::Sender<bool>,
    /// Held for the duration of [`Engine::shutdown`]; `true` once it completed.
    shutdown_done: tokio::sync::Mutex<bool>,
}

impl Engine {
    /// Opens (creating / migrating) the database and starts background tasks
    /// (timer loop: lease expiry, run timeouts, schedules, retention).
    pub async fn open(config: EngineConfig, metrics: Arc<Metrics>) -> Result<Arc<Engine>> {
        Self::start(config, metrics, Clock::System, true).await
    }

    /// Opens the engine with an explicit clock; `timers` controls whether the
    /// background timer loop runs (tests drive it by hand).
    async fn start(
        config: EngineConfig,
        metrics: Arc<Metrics>,
        clock: Clock,
        timers: bool,
    ) -> Result<Arc<Engine>> {
        let cfg = config.clone();
        let disk = Arc::new(DiskWatermark::new(
            &config.db_path,
            config.min_free_disk_bytes,
        ));
        let sampled = Arc::clone(&disk);
        let (db_lock, write_conn, read_conns) = tokio::task::spawn_blocking(move || {
            // Before anything touches the database (migrations included).
            let db_lock = db::lock_database(&cfg.db_path)?;
            let write_conn = db::open_write_connection(&cfg)?;
            let read_conns = (0..cfg.read_connections.max(1))
                .map(|_| db::open_read_connection(&cfg))
                .collect::<anyhow::Result<Vec<_>>>()?;
            // Before the first request, so that a server started on a full
            // disk refuses new work from the start.
            if timers {
                sampled.sample();
            }
            anyhow::Ok((db_lock, write_conn, read_conns))
        })
        .await
        .map_err(|e| EngineError::Internal(e.into()))??;
        let writer = Writer::spawn(write_conn, metrics.clone())
            .map_err(|e| EngineError::Internal(e.into()))?;
        let default_lease_ms = i64::try_from(config.default_lease.as_millis())
            .unwrap_or(i64::MAX)
            .clamp(MIN_LEASE_MS as i64, MAX_LEASE_MS as i64);
        let retention_ms = config
            .retention
            .map(|r| i64::try_from(r.as_millis()).unwrap_or(i64::MAX));
        let inner = Arc::new(Inner {
            metrics,
            clock,
            writer,
            readers: ReadPool::new(read_conns),
            db_path: config.db_path,
            default_lease_ms,
            retention_ms,
            max_history_bytes: i64::try_from(config.max_history_bytes).unwrap_or(i64::MAX),
            max_lease_expiries: i64::from(config.max_lease_expiries),
            lease_grace: config.lease_grace,
            dispatch_order: config.dispatch_order,
            min_retry_delay_ms: i64::try_from(config.min_retry_delay.as_millis())
                .unwrap_or(i64::MAX)
                .min(validate::MAX_TIMESTAMP_MS),
            task_budget: ByteBudget::new(
                i64::try_from(config.task_budget_bytes).unwrap_or(i64::MAX),
            ),
            queues: KeyedNotify::default(),
            run_waiters: KeyedNotify::default(),
            finished: broadcast::Sender::new(FINISHED_CHANNEL_CAPACITY),
            registry: Registry::default(),
            departures: Departures::default(),
            poll_waiters: AtomicU64::new(0),
            shutting_down: watch::Sender::new(false),
            closed: AtomicBool::new(false),
            timer_wake: Arc::new(Notify::new()),
            timer_next: AtomicI64::new(i64::MAX),
            disk,
            started: Instant::now(),
        });
        // Before the first timer pass: leases that ran out while the server
        // was down belong to workers that may well be alive (they retry
        // their heartbeats); give them a lease period to reconnect instead
        // of discarding their work at once.
        if inner.lease_grace {
            let extended = inner.extend_leases().await?;
            if extended > 0 {
                tracing::info!(
                    runs = extended,
                    "extended the leases of running runs at startup, so that their workers can reconnect"
                );
            }
        }
        let (timer_stop, stop_rx) = watch::channel(false);
        if timers {
            // Stops with the timer loop; holds only the watermark.
            inner.disk.spawn_monitor(stop_rx.clone());
        }
        let timer = timers.then(|| timers::spawn(&inner, stop_rx));
        Ok(Arc::new(Engine {
            inner,
            timer: Mutex::new(timer),
            db_lock: Mutex::new(Some(db_lock)),
            timer_stop,
            shutdown_done: tokio::sync::Mutex::new(false),
        }))
    }

    /// First shutdown phase (called when SIGTERM arrives, while HTTP requests are
    /// still being drained): makes every in-flight and future long-poll
    /// (`poll`, `wait_run`) return immediately. Idempotent, non-blocking.
    pub fn initiate_shutdown(&self) {
        self.inner.shutting_down.send_replace(true);
    }

    /// Final shutdown phase (after the HTTP server stopped): stops background
    /// tasks, drains queued writes, runs `PRAGMA optimize` and closes the
    /// database. Idempotent; concurrent callers all return once the database
    /// is closed. Calls made afterwards fail with `Unavailable`.
    pub async fn shutdown(&self) {
        let mut done = self.shutdown_done.lock().await;
        if *done {
            return;
        }
        self.initiate_shutdown();
        self.timer_stop.send_replace(true);
        let timer = self
            .timer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(timer) = timer
            && let Err(e) = timer.await
        {
            tracing::warn!(error = %e, "timer loop ended abnormally");
        }
        self.inner.closed.store(true, Ordering::Release);
        self.inner.readers.close();
        self.inner.writer.shutdown().await;
        self.db_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        *done = true;
        tracing::info!("database closed");
    }

    // ----- runs (client API) -------------------------------------------------

    pub async fn start_run(&self, req: StartRunRequest) -> Result<StartRunResponse> {
        validate::name("workflow", &req.workflow)?;
        let queue = validate::queue(req.queue)?;
        if let Some(key) = &req.idempotency_key {
            validate::idempotency_key(key)?;
        }
        let timeout_ms = validate::timeout_ms(req.timeout_ms)?;
        let start = match (req.start_at, req.delay_ms) {
            (Some(_), Some(_)) => {
                return Err(EngineError::invalid(
                    "start_at and delay_ms are mutually exclusive",
                ));
            }
            (Some(at), None) => StartAt::At(validate::instant("start_at", &at)?),
            (None, Some(delay)) => StartAt::Delay(validate::duration_ms("delay_ms", delay)?),
            (None, None) => StartAt::Now,
        };
        let (workflow, input, key, metadata) =
            (req.workflow, req.input, req.idempotency_key, req.metadata);
        self.inner.disk.check()?;
        self.inner
            .write(move |tx| {
                runs::start_run(
                    tx,
                    &NewRun {
                        workflow: &workflow,
                        queue: &queue,
                        input: raw(&input),
                        metadata: raw(&metadata),
                        idempotency_key: key.as_deref(),
                        parent: None,
                        schedule_id: None,
                        start,
                        timeout_ms,
                    },
                )
            })
            .await
    }

    pub async fn get_run(&self, run_id: &str) -> Result<Run> {
        self.inner.get_run(run_id.to_owned()).await
    }

    pub async fn list_runs(&self, params: ListRunsParams) -> Result<RunList> {
        let limit = validate::limit(params.limit, 50, 500)?;
        let before_id = params
            .cursor
            .map(|c| {
                uuid::Uuid::try_parse(&c)
                    .map(|id| id.hyphenated().to_string())
                    .map_err(|_| EngineError::invalid("malformed cursor"))
            })
            .transpose()?;
        let filter = reads::RunFilter {
            statuses: reads::status_set(params.status.unwrap_or_default()),
            workflow: params.workflow,
            queue: params.queue,
            schedule_id: params.schedule_id,
            parent_run_id: params.parent_run_id,
            before_id,
            limit,
        };
        self.inner
            .read(move |conn| reads::list_runs(conn, &filter))
            .await
    }

    /// A run without its payloads (cheap to poll).
    pub async fn get_run_summary(&self, run_id: &str) -> Result<RunSummary> {
        let run_id = run_id.to_owned();
        self.inner
            .read(move |conn| {
                reads::load_summary(conn, &run_id)?
                    .ok_or_else(|| EngineError::not_found("run", run_id))
            })
            .await
    }

    pub async fn list_steps(&self, run_id: &str) -> Result<StepList> {
        self.list_steps_with(run_id, ListStepsParams::default())
            .await
    }

    /// `list_steps` with its query parameters: with `after_seq`, only the
    /// steps resolved after that one, in `seq` order; with `status`, only
    /// the steps in one of those statuses (both filters apply together).
    ///
    /// The steps' size is reserved in the task budget (like a poll's tasks)
    /// until the list is dropped, after it has been serialized: while the
    /// budget has no room, the call waits for a release.
    pub async fn list_steps_with(&self, run_id: &str, params: ListStepsParams) -> Result<StepList> {
        let inner = &self.inner;
        inner.ensure_open()?;
        let after_seq = params.after_seq;
        if after_seq.is_some_and(|seq| seq < 0) {
            return Err(EngineError::invalid("after_seq must not be negative"));
        }
        let statuses: Arc<[StepStatus]> =
            reads::step_status_set(params.status.unwrap_or_default()).into();
        let run_id: Arc<str> = run_id.into();
        let mut shutdown = inner.shutting_down.subscribe();
        loop {
            // Before the attempt: a release while it runs is not missed.
            let released = inner.task_budget.released();
            tokio::pin!(released);
            let reservation = Reservation::new(&inner.task_budget);
            let id = Arc::clone(&run_id);
            let statuses = Arc::clone(&statuses);
            let listed = inner
                .read(move |conn| reads::list_steps(conn, &id, after_seq, &statuses, reservation))
                .await?;
            if let Some(list) = listed {
                return Ok(list);
            }
            tokio::select! {
                () = &mut released => {}
                _ = shutdown.wait_for(|stopping| *stopping) => {
                    return Err(EngineError::Unavailable);
                }
            }
        }
    }

    pub async fn list_events(&self, run_id: &str, params: ListEventsParams) -> Result<EventList> {
        let limit = validate::limit(params.limit, 100, 1000)?;
        let after = params.after.unwrap_or(0);
        let run_id = run_id.to_owned();
        self.inner
            .read(move |conn| reads::list_events(conn, &run_id, after, limit))
            .await
    }

    pub async fn cancel_run(&self, run_id: &str, req: CancelRunRequest) -> Result<Run> {
        let run_id = run_id.to_owned();
        self.inner
            .write(move |tx| runs::cancel_run(tx, &run_id, req.reason.as_deref()))
            .await
    }

    pub async fn retry_run(&self, run_id: &str) -> Result<Run> {
        let run_id = run_id.to_owned();
        self.inner
            .write(move |tx| runs::retry_run(tx, &run_id))
            .await
    }

    pub async fn delete_run(&self, run_id: &str) -> Result<()> {
        let run_id = run_id.to_owned();
        self.inner
            .write(move |tx| runs::delete_run(tx, &run_id))
            .await
    }

    pub async fn send_signal(
        &self,
        run_id: &str,
        req: SendSignalRequest,
    ) -> Result<SendSignalResponse> {
        validate::name("name", &req.name)?;
        if let Some(key) = &req.idempotency_key {
            validate::idempotency_key(key)?;
        }
        let run_id = run_id.to_owned();
        self.inner.disk.check()?;
        self.inner
            .write(move |tx| {
                runs::send_signal(
                    tx,
                    &run_id,
                    &runs::SignalArgs {
                        name: &req.name,
                        payload: raw(&req.payload),
                        idempotency_key: req.idempotency_key.as_deref(),
                    },
                )
            })
            .await
    }

    /// Long-poll until the run is terminal or `timeout` elapses; returns the
    /// run's state at that moment (terminal or not).
    pub async fn wait_run(&self, run_id: &str, timeout: Duration) -> Result<Run> {
        self.wait_run_until(run_id, timeout, std::future::pending())
            .await
    }

    /// [`Engine::wait_run`] that also answers as soon as `interrupt`
    /// completes while waiting (the HTTP server wants the connection).
    pub async fn wait_run_until(
        &self,
        run_id: &str,
        timeout: Duration,
        interrupt: impl Future<Output = ()>,
    ) -> Result<Run> {
        let inner = &self.inner;
        inner.ensure_open()?;
        // A timeout too large to represent means "no timeout" (until shutdown).
        let deadline = Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(365 * 86_400));
        let mut shutdown = inner.shutting_down.subscribe();
        let subscription = inner.run_waiters.subscribe(run_id);
        tokio::pin!(interrupt);
        loop {
            // Subscribe before reading so that a transition committed in
            // between is not missed.
            let notified = subscription.notify().notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let run = inner.get_run(run_id.to_owned()).await?;
            if run.summary.status.is_terminal() || *shutdown.borrow() || Instant::now() >= deadline
            {
                return Ok(run);
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep_until(deadline) => {}
                _ = shutdown.wait_for(|stopping| *stopping) => {}
                () = &mut interrupt => return Ok(run),
            }
        }
    }

    /// Long-poll until at least one of several runs is terminal (or gone),
    /// `timeout_ms` elapses or shutdown begins (§4.1 `wait_runs`). Returns
    /// the listed runs that are terminal and the listed ids that do not exist
    /// at that moment (both possibly empty).
    pub async fn wait_runs(&self, req: WaitRunsRequest) -> Result<WaitRunsResponse> {
        self.wait_runs_until(req, std::future::pending()).await
    }

    /// [`Engine::wait_runs`] that also answers as soon as `interrupt`
    /// completes while waiting (the HTTP server wants the connection).
    pub async fn wait_runs_until(
        &self,
        req: WaitRunsRequest,
        interrupt: impl Future<Output = ()>,
    ) -> Result<WaitRunsResponse> {
        let inner = &self.inner;
        inner.ensure_open()?;
        if req.run_ids.is_empty() || req.run_ids.len() > MAX_WAIT_RUN_IDS {
            return Err(EngineError::invalid(format!(
                "run_ids must list 1-{MAX_WAIT_RUN_IDS} runs"
            )));
        }
        let timeout_ms = req.timeout_ms.unwrap_or(DEFAULT_WAIT_MS);
        if timeout_ms > MAX_WAIT_MS {
            return Err(EngineError::invalid(format!(
                "timeout_ms must be between 0 and {MAX_WAIT_MS}"
            )));
        }
        for id in &req.run_ids {
            validate::run_id(id)?;
        }
        // Sorted: de-duplicates, and finished ids are looked up by binary
        // search (no extra set per waiter).
        let mut ids = req.run_ids;
        ids.sort_unstable();
        ids.dedup();
        let ids: Arc<[String]> = ids.into();
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        // Subscribe before reading so that a run finishing in between is
        // not missed.
        let mut finished = inner.finished.subscribe();
        let mut shutdown = inner.shutting_down.subscribe();
        let stop = tokio::time::sleep_until(deadline);
        tokio::pin!(stop);
        tokio::pin!(interrupt);
        // The ids to look up next: all of them at first.
        let mut read = Arc::clone(&ids);
        // The next read is the last one (the wait is over either way).
        let mut last = false;
        loop {
            // Before the read: a release while it runs is not missed.
            let released = inner.task_budget.released();
            tokio::pin!(released);
            let (found, exhausted) = inner.read_finished(&read).await?;
            if last || !found.is_empty() || inner.is_shutting_down() || Instant::now() >= deadline {
                return Ok(found);
            }
            // Finished runs the budget had no room for: read again once it
            // releases memory.
            let blocked = exhausted.then_some(read);
            let mut hits = Vec::new();
            let woken = loop {
                tokio::select! {
                    batch = finished.recv() => match batch {
                        Ok(batch) => {
                            finished_among(&ids, &batch, &mut hits);
                            if !hits.is_empty() {
                                break Woken::Runs;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => break Woken::Lagged,
                        Err(broadcast::error::RecvError::Closed) => break Woken::Stop,
                    },
                    _ = &mut released, if blocked.is_some() => break Woken::Released,
                    () = &mut stop => break Woken::Stop,
                    _ = shutdown.wait_for(|stopping| *stopping) => break Woken::Stop,
                    () = &mut interrupt => break Woken::Stop,
                }
            };
            let mut lagged = matches!(woken, Woken::Lagged);
            match woken {
                Woken::Runs => {
                    hits.sort_unstable();
                    hits.dedup();
                    // Runs finishing right after this one share the answer
                    // (unless nothing else is awaited).
                    if hits.len() < ids.len() {
                        let linger =
                            tokio::time::sleep_until(deadline.min(Instant::now() + WAIT_LINGER));
                        tokio::pin!(linger);
                        loop {
                            tokio::select! {
                                batch = finished.recv() => match batch {
                                    Ok(batch) => finished_among(&ids, &batch, &mut hits),
                                    Err(broadcast::error::RecvError::Lagged(_)) => {
                                        lagged = true;
                                        break;
                                    }
                                    Err(broadcast::error::RecvError::Closed) => break,
                                },
                                () = &mut linger => break,
                                () = &mut stop => {
                                    last = true;
                                    break;
                                }
                                _ = shutdown.wait_for(|stopping| *stopping) => {
                                    last = true;
                                    break;
                                }
                                () = &mut interrupt => {
                                    last = true;
                                    break;
                                }
                            }
                        }
                    }
                    lagged |= !drain_finished(&mut finished, &ids, &mut hits);
                }
                // On the way out, whatever finished in the last moment is
                // reported too.
                Woken::Stop => {
                    last = true;
                    lagged |= !drain_finished(&mut finished, &ids, &mut hits);
                }
                Woken::Lagged | Woken::Released => {}
            }
            read = if lagged {
                Arc::clone(&ids)
            } else {
                hits.sort_unstable();
                hits.dedup();
                let mut subset: Vec<String> = hits.iter().map(|&i| ids[i].clone()).collect();
                if let Some(blocked) = blocked {
                    subset.extend(blocked.iter().cloned());
                    subset.sort_unstable();
                    subset.dedup();
                }
                subset.into()
            };
        }
    }

    // ----- worker protocol ---------------------------------------------------

    pub async fn poll(&self, req: PollRequest) -> Result<PollResponse> {
        self.inner.poll(req, std::future::pending()).await
    }

    /// [`Engine::poll`] that also answers (without tasks) as soon as
    /// `interrupt` completes while waiting (the HTTP server wants the
    /// connection).
    pub async fn poll_until(
        &self,
        req: PollRequest,
        interrupt: impl Future<Output = ()>,
    ) -> Result<PollResponse> {
        self.inner.poll(req, interrupt).await
    }

    pub async fn heartbeat(&self, req: HeartbeatRequest) -> Result<HeartbeatResponse> {
        validate::worker_id(&req.worker_id)?;
        if req.leases.len() > MAX_HEARTBEAT_LEASES {
            return Err(EngineError::invalid(format!(
                "at most {MAX_HEARTBEAT_LEASES} leases per heartbeat"
            )));
        }
        let active = u32::try_from(req.leases.len()).unwrap_or(u32::MAX);
        self.inner
            .registry
            .record_heartbeat(&req.worker_id, active, self.inner.clock.now_ms());
        if req.leases.is_empty() {
            self.inner.ensure_open()?;
            return Ok(HeartbeatResponse { leases: Vec::new() });
        }
        let leases = req.leases;
        let leases = self
            .inner
            .write(move |tx| worker::heartbeat(tx, &leases))
            .await?;
        Ok(HeartbeatResponse { leases })
    }

    /// A worker is going away (§4.2 `deregister_worker`): its running runs
    /// become claimable again at once, polls it still has in flight lease
    /// nothing more, and it is dropped from the worker registry.
    pub async fn deregister_worker(
        &self,
        req: DeregisterWorkerRequest,
    ) -> Result<DeregisterWorkerResponse> {
        validate::worker_id(&req.worker_id)?;
        self.inner.ensure_open()?;
        // Before the release jobs are queued (see `claim_detached`).
        self.inner.departures.record(&req.worker_id);
        let mut released = Vec::new();
        loop {
            let worker_id = req.worker_id.clone();
            let batch = self
                .inner
                .write(move |tx| worker::release_worker(tx, &worker_id, RELEASE_BATCH))
                .await?;
            let done = batch.len() < RELEASE_BATCH;
            released.extend(batch);
            if done {
                break;
            }
        }
        self.inner.registry.remove(&req.worker_id);
        if !released.is_empty() {
            tracing::info!(worker_id = %req.worker_id, runs = released.len(), "released the runs of a deregistered worker");
        }
        Ok(DeregisterWorkerResponse { released })
    }

    pub async fn complete_step(&self, run_id: &str, req: CompleteStepRequest) -> Result<Step> {
        validate::step_key(&req.key)?;
        let run_id = run_id.to_owned();
        let limit = self.inner.max_history_bytes;
        self.inner
            .write(move |tx| {
                worker::complete_step(
                    tx,
                    &run_id,
                    &req.lease_id,
                    &req.key,
                    raw(&req.output),
                    limit,
                )
            })
            .await
    }

    pub async fn fail_step(&self, run_id: &str, req: FailStepRequest) -> Result<Step> {
        validate::step_key(&req.key)?;
        if req.attempt == 0 {
            return Err(EngineError::invalid("attempt must be at least 1"));
        }
        // A retry comes at least `--min-retry-delay` after the failure: a step
        // failing at once with no delay would otherwise spin (a write, an
        // fsync and an event per attempt, forever with unlimited attempts).
        let min_delay = self.inner.min_retry_delay_ms;
        let retry_delay_ms = req
            .retry_delay_ms
            .map(|d| validate::duration_ms_u64("retry_delay_ms", d).map(|d| d.max(min_delay)))
            .transpose()?;
        let run_id = run_id.to_owned();
        self.inner
            .write(move |tx| {
                worker::fail_step(
                    tx,
                    &run_id,
                    &req.lease_id,
                    &worker::FailStepArgs {
                        key: &req.key,
                        attempt: i64::from(req.attempt),
                        error: &req.error,
                        retry_delay_ms,
                    },
                )
            })
            .await
    }

    pub async fn sleep_step(&self, run_id: &str, req: SleepStepRequest) -> Result<Step> {
        validate::step_key(&req.key)?;
        let until = match (req.duration_ms, &req.until) {
            (Some(ms), None) => {
                worker::SleepUntil::Duration(validate::duration_ms_u64("duration_ms", ms)?)
            }
            (None, Some(at)) => worker::SleepUntil::At(validate::instant("until", at)?),
            _ => {
                return Err(EngineError::invalid(
                    "exactly one of duration_ms and until is required",
                ));
            }
        };
        let run_id = run_id.to_owned();
        self.inner
            .write(move |tx| worker::sleep_step(tx, &run_id, &req.lease_id, &req.key, until))
            .await
    }

    pub async fn wait_signal_step(&self, run_id: &str, req: WaitSignalStepRequest) -> Result<Step> {
        validate::step_key(&req.key)?;
        validate::name("signal", &req.signal)?;
        let timeout_ms = req
            .timeout_ms
            .map(|t| validate::duration_ms_u64("timeout_ms", t))
            .transpose()?;
        let run_id = run_id.to_owned();
        self.inner
            .write(move |tx| {
                worker::wait_signal_step(
                    tx,
                    &run_id,
                    &req.lease_id,
                    &req.key,
                    &req.signal,
                    timeout_ms,
                )
            })
            .await
    }

    pub async fn invoke_step(&self, run_id: &str, req: InvokeStepRequest) -> Result<Step> {
        validate::step_key(&req.key)?;
        validate::name("workflow", &req.workflow)?;
        let queue = validate::queue(req.queue.clone())?;
        let timeout_ms = validate::timeout_ms(req.timeout_ms)?;
        let run_id = run_id.to_owned();
        self.inner
            .write(move |tx| {
                worker::invoke_step(
                    tx,
                    &run_id,
                    &req.lease_id,
                    &worker::InvokeArgs {
                        key: &req.key,
                        workflow: &req.workflow,
                        queue: &queue,
                        input: raw(&req.input),
                        timeout_ms,
                        metadata: raw(&req.metadata),
                    },
                )
            })
            .await
    }

    pub async fn suspend_run(&self, run_id: &str, req: LeaseRequest) -> Result<RunSummary> {
        let run_id = run_id.to_owned();
        self.inner
            .write(move |tx| worker::suspend_run(tx, &run_id, &req.lease_id))
            .await
    }

    pub async fn complete_run(&self, run_id: &str, req: CompleteRunRequest) -> Result<RunSummary> {
        let run_id = run_id.to_owned();
        self.inner
            .write(move |tx| {
                let finish = Finish {
                    status: RunStatus::Completed,
                    output: raw(&req.output),
                    error: None,
                    event: RunEventType::RunCompleted,
                    event_data: None,
                };
                worker::finish_leased(tx, &run_id, &req.lease_id, &finish)
            })
            .await
    }

    pub async fn fail_run(&self, run_id: &str, req: FailRunRequest) -> Result<RunSummary> {
        let run_id = run_id.to_owned();
        self.inner
            .write(move |tx| {
                let error = serde_json::to_string(&req.error)?;
                let data = json::JsonObject::new().raw("error", &error).finish();
                let finish = Finish {
                    status: RunStatus::Failed,
                    output: None,
                    error: Some(&error),
                    event: RunEventType::RunFailed,
                    event_data: Some(&data),
                };
                worker::finish_leased(tx, &run_id, &req.lease_id, &finish)
            })
            .await
    }

    pub async fn release_run(&self, run_id: &str, req: ReleaseRunRequest) -> Result<RunSummary> {
        let delay_ms = validate::duration_ms_u64("delay_ms", req.delay_ms.unwrap_or(0))?;
        let run_id = run_id.to_owned();
        self.inner
            .write(move |tx| worker::release_run(tx, &run_id, &req.lease_id, delay_ms))
            .await
    }

    // ----- schedules ---------------------------------------------------------

    /// Creates or replaces a schedule. Returns the schedule and whether it was created.
    pub async fn upsert_schedule(
        &self,
        id: &str,
        req: UpsertScheduleRequest,
    ) -> Result<(Schedule, bool)> {
        validate::schedule_id(id)?;
        validate::name("workflow", &req.workflow)?;
        let queue = validate::queue(req.queue)?;
        let timeout_ms = validate::timeout_ms(req.timeout_ms)?;
        let catchup_window_ms = validate::duration_ms(
            "catchup_window_ms",
            req.catchup_window_ms.unwrap_or(DEFAULT_CATCHUP_WINDOW_MS),
        )?;
        let cron = req.cron.trim().to_owned();
        let spec = schedules::CronSpec::parse(&cron, req.timezone.as_deref().unwrap_or("UTC"))?;
        let Some(first) = spec.next_after(self.inner.clock.now_ms()) else {
            return Err(EngineError::invalid(format!(
                "cron expression {cron:?} never fires"
            )));
        };
        // A run's deadline must stay representable; checked against the
        // first occurrence (firing skips an occurrence where it is not).
        if let Some(t) = timeout_ms {
            validate::add_ms(first, t, "the deadline (timeout_ms) of the first run")?;
        }
        let def = schedules::ScheduleDef {
            spec,
            cron,
            workflow: req.workflow,
            queue,
            input: req.input,
            timeout_ms,
            metadata: req.metadata,
            overlap_policy: req.overlap_policy.unwrap_or_default(),
            catchup_window_ms,
            paused: req.paused,
        };
        let id = id.to_owned();
        // Accepted below the free disk space watermark: a schedule adds no
        // work while firing waits, and workers declare their schedules
        // before they poll, so refusing would keep a restarted worker from
        // draining its runs.
        self.inner
            .write(move |tx| schedules::upsert(tx, &id, &def))
            .await
    }

    pub async fn get_schedule(&self, id: &str) -> Result<Schedule> {
        let id = id.to_owned();
        self.inner
            .read(move |conn| {
                reads::get_schedule(conn, &id)?
                    .ok_or_else(|| EngineError::not_found("schedule", id))
            })
            .await
    }

    pub async fn list_schedules(&self) -> Result<ScheduleList> {
        self.inner.read(reads::list_schedules).await
    }

    pub async fn delete_schedule(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.inner.write(move |tx| schedules::delete(tx, &id)).await
    }

    pub async fn pause_schedule(&self, id: &str, req: PauseScheduleRequest) -> Result<Schedule> {
        if let Some(reason) = &req.reason {
            validate::pause_reason(reason)?;
        }
        let id = id.to_owned();
        self.inner
            .write(move |tx| schedules::pause(tx, &id, req.reason.as_deref()))
            .await
    }

    pub async fn resume_schedule(&self, id: &str) -> Result<Schedule> {
        let id = id.to_owned();
        self.inner.write(move |tx| schedules::resume(tx, &id)).await
    }

    /// Starts a run from the schedule immediately (ignores the overlap policy).
    pub async fn trigger_schedule(&self, id: &str) -> Result<StartRunResponse> {
        let id = id.to_owned();
        self.inner.disk.check()?;
        self.inner
            .write(move |tx| schedules::trigger(tx, &id))
            .await
    }

    // ----- system ------------------------------------------------------------

    pub async fn list_workers(&self) -> Result<WorkerList> {
        self.inner.ensure_open()?;
        Ok(WorkerList {
            items: self.inner.registry.list(self.inner.clock.now_ms()),
        })
    }

    pub async fn stats(&self) -> Result<Stats> {
        let (runs, workflows, schedules) = self.inner.read(reads::stats).await?;
        let now = self.inner.clock.now_ms();
        Ok(Stats {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            server_time: rows::timestamp(now)
                .ok_or_else(|| EngineError::Internal(anyhow::anyhow!("clock out of range")))?,
            uptime_ms: i64::try_from(self.inner.started.elapsed().as_millis()).unwrap_or(i64::MAX),
            runs,
            workflows,
            schedules,
            workers: self.inner.registry.count(now) as i64,
        })
    }

    /// Readiness probe: succeeds when the database answers a trivial query.
    pub async fn ready(&self) -> Result<()> {
        self.inner
            .read(|conn| {
                conn.prepare_cached("SELECT 1")?
                    .query_row([], |row| row.get::<_, i64>(0))?;
                Ok(())
            })
            .await
    }

    /// Gauges sampled for `/metrics`.
    pub async fn gauges(&self) -> Result<Gauges> {
        let db_path = self.inner.db_path.clone();
        let (runs, db_size_bytes, wal_size_bytes) = self
            .inner
            .read(move |conn| {
                let size = |p: &std::path::Path| std::fs::metadata(p).map_or(0, |m| m.len());
                Ok((
                    reads::run_counts(conn)?,
                    size(&db_path),
                    size(&db::wal_path(&db_path)),
                ))
            })
            .await?;
        Ok(Gauges {
            runs,
            workers: self.inner.registry.count(self.inner.clock.now_ms()) as u64,
            poll_waiters: self.inner.poll_waiters.load(Ordering::Relaxed),
            db_size_bytes,
            wal_size_bytes,
            disk_free_bytes: self.inner.disk.free_bytes(),
        })
    }

    pub fn metrics(&self) -> &Arc<Metrics> {
        &self.inner.metrics
    }

    /// The free disk space watermark (`--min-free-disk`): its last sample,
    /// and whether new work is refused.
    pub fn disk(&self) -> &Arc<DiskWatermark> {
        &self.inner.disk
    }
}
