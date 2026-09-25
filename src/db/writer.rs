//! The single writer thread with group commit.
//!
//! All mutations go through one OS thread that owns the only read-write
//! connection. The thread takes a job from its queue, drains up to
//! [`MAX_BATCH`]` - 1` further jobs that are already waiting, and executes them
//! all inside one `BEGIN IMMEDIATE … COMMIT`, each job wrapped in its own
//! `SAVEPOINT` so that a failing job is rolled back without affecting the
//! others. Callers receive their result only after `COMMIT` succeeded; if the
//! commit fails, every job of the batch receives the error. Under load this
//! amortises the cost of `fsync` over many operations.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::anyhow;
use rusqlite::Connection;
use tokio::sync::{mpsc, oneshot};

use crate::error::{EngineError, Result};
use crate::metrics::Metrics;

/// Maximum number of jobs committed in one transaction.
pub const MAX_BATCH: usize = 256;

/// Capacity of the job queue. Senders wait (asynchronously) when it is full,
/// which applies back-pressure instead of buffering without bound.
const QUEUE_CAPACITY: usize = 1024;

/// Handle to the writer thread. Cheap to share by reference.
pub struct Writer {
    tx: mpsc::Sender<Message>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

enum Message {
    Job(Box<dyn Job>),
    /// Stop accepting jobs, finish the queued ones, optimize and close.
    Shutdown(oneshot::Sender<()>),
}

/// A type-erased unit of work executed on the writer thread.
trait Job: Send {
    /// Executes the job inside the open transaction. Returns `false` if it
    /// failed, in which case its savepoint is rolled back.
    fn execute(&mut self, conn: &Connection) -> bool;

    /// Marks the job as failed without executing it.
    fn fail(&mut self, error: EngineError);

    /// Delivers the outcome to the caller. `commit_error` is set when the
    /// batch transaction could not be committed.
    fn finish(self: Box<Self>, commit_error: Option<&str>);
}

struct TypedJob<T, F, C> {
    work: Option<F>,
    /// Runs on the writer thread once the batch has been committed.
    on_commit: Option<C>,
    result: Option<Result<T>>,
    reply: oneshot::Sender<Result<T>>,
}

impl<T, F, C> Job for TypedJob<T, F, C>
where
    T: Send,
    F: FnOnce(&Connection) -> Result<T> + Send,
    C: FnOnce(&mut T) + Send,
{
    fn execute(&mut self, conn: &Connection) -> bool {
        let Some(work) = self.work.take() else {
            return false;
        };
        // A bug in a job must not take the writer thread (and with it the
        // whole engine) down.
        let result = catch_unwind(AssertUnwindSafe(|| work(conn)))
            .unwrap_or_else(|_| Err(EngineError::Internal(anyhow!("write job panicked"))));
        let ok = result.is_ok();
        self.result = Some(result);
        ok
    }

    fn fail(&mut self, error: EngineError) {
        self.work = None;
        self.result = Some(Err(error));
    }

    fn finish(self: Box<Self>, commit_error: Option<&str>) {
        let TypedJob {
            on_commit,
            result,
            reply,
            ..
        } = *self;
        let result = match commit_error {
            Some(msg) => Err(EngineError::Internal(anyhow!(
                "committing write transaction: {msg}"
            ))),
            None => {
                let mut result = result.unwrap_or_else(|| {
                    Err(EngineError::Internal(anyhow!("write job was not run")))
                });
                if let (Ok(value), Some(on_commit)) = (&mut result, on_commit) {
                    // The data is committed whatever the hook does; a bug in
                    // it must not take the writer thread down.
                    if catch_unwind(AssertUnwindSafe(|| on_commit(value))).is_err() {
                        tracing::error!("post-commit hook of a write job panicked");
                    }
                }
                result
            }
        };
        // The caller may have gone away; nothing to do then.
        let _ = reply.send(result);
    }
}

impl Writer {
    /// Starts the writer thread, which takes ownership of `conn`.
    pub fn spawn(conn: Connection, metrics: Arc<Metrics>) -> std::io::Result<Writer> {
        let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
        let thread = std::thread::Builder::new()
            .name("chibitempo-writer".into())
            .spawn(move || writer_main(conn, rx, &metrics))?;
        Ok(Writer {
            tx,
            thread: Mutex::new(Some(thread)),
        })
    }

    /// Runs `work` inside a write transaction and returns its result once the
    /// transaction has been committed. Fails with [`EngineError::Unavailable`]
    /// after [`Writer::shutdown`].
    pub async fn run<T, F>(&self, work: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        self.run_then(work, |_: &mut T| {}).await
    }

    /// Like [`Writer::run`], and additionally calls `on_commit` with the job's
    /// successful result on the writer thread right after the transaction
    /// has been committed, before the caller is answered. The hook runs even
    /// if the caller has stopped waiting (its future was dropped), which makes
    /// it the place for in-memory consequences of the committed data.
    pub async fn run_then<T, F, C>(&self, work: F, on_commit: C) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
        C: FnOnce(&mut T) + Send + 'static,
    {
        let (reply, rx) = oneshot::channel();
        let job = Box::new(TypedJob {
            work: Some(work),
            on_commit: Some(on_commit),
            result: None,
            reply,
        });
        self.tx
            .send(Message::Job(job))
            .await
            .map_err(|_| EngineError::Unavailable)?;
        rx.await.map_err(|_| EngineError::Unavailable)?
    }

    /// Stops accepting jobs, lets the thread finish everything already
    /// queued, runs `PRAGMA optimize`, closes the connection and joins the
    /// thread. Idempotent.
    pub async fn shutdown(&self) {
        let (reply, done) = oneshot::channel();
        if self.tx.send(Message::Shutdown(reply)).await.is_ok() {
            let _ = done.await;
        }
        let thread = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(thread) = thread {
            let _ = tokio::task::spawn_blocking(move || thread.join()).await;
        }
    }
}

fn writer_main(conn: Connection, mut rx: mpsc::Receiver<Message>, metrics: &Metrics) {
    let mut batch: Vec<Box<dyn Job>> = Vec::with_capacity(MAX_BATCH);
    let mut shutdown_replies = Vec::new();
    // `rx.close()` makes further sends fail while still yielding the
    // messages that are already queued, so the loop drains them and ends.
    while let Some(message) = rx.blocking_recv() {
        match message {
            Message::Job(job) => batch.push(job),
            Message::Shutdown(reply) => {
                rx.close();
                shutdown_replies.push(reply);
                continue;
            }
        }
        while batch.len() < MAX_BATCH {
            match rx.try_recv() {
                Ok(Message::Job(job)) => batch.push(job),
                Ok(Message::Shutdown(reply)) => {
                    rx.close();
                    shutdown_replies.push(reply);
                }
                Err(_) => break,
            }
        }
        run_batch(&conn, &mut batch, metrics);
    }

    if let Err(e) = super::run_to_completion(&conn, "PRAGMA optimize") {
        tracing::warn!(error = %e, "PRAGMA optimize failed");
    }
    if let Err((_, e)) = conn.close() {
        tracing::warn!(error = %e, "closing the database failed");
    }
    for reply in shutdown_replies {
        let _ = reply.send(());
    }
}

/// Executes `batch` in one transaction and delivers the results.
fn run_batch(conn: &Connection, batch: &mut Vec<Box<dyn Job>>, metrics: &Metrics) {
    let started = Instant::now();
    let (succeeded, commit_error) = match execute_batch(conn, batch) {
        Ok(succeeded) => (succeeded, exec(conn, "COMMIT").err().map(|e| e.to_string())),
        Err(e) => (0, Some(e.to_string())),
    };
    if commit_error.is_some() && !conn.is_autocommit() {
        if let Err(e) = exec(conn, "ROLLBACK") {
            tracing::error!(error = %e, "rolling back a failed write transaction failed");
        }
    }
    metrics.db_write_batches.inc();
    metrics
        .db_write_micros
        .add(u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX));
    match &commit_error {
        None => metrics.db_write_jobs.add(succeeded as u64),
        Some(msg) => tracing::error!(error = %msg, jobs = batch.len(), "write transaction failed"),
    }
    for job in batch.drain(..) {
        job.finish(commit_error.as_deref());
    }
}

/// Runs every job inside its own savepoint and returns how many succeeded.
/// An error means the transaction itself is broken and must be rolled back
/// as a whole.
fn execute_batch(conn: &Connection, batch: &mut [Box<dyn Job>]) -> rusqlite::Result<usize> {
    exec(conn, "BEGIN IMMEDIATE")?;
    let mut succeeded = 0;
    for job in batch.iter_mut() {
        if let Err(e) = exec(conn, "SAVEPOINT job") {
            job.fail(EngineError::from(e));
            continue;
        }
        if job.execute(conn) {
            exec(conn, "RELEASE job")?;
            succeeded += 1;
        } else {
            exec(conn, "ROLLBACK TO job")?;
            exec(conn, "RELEASE job")?;
        }
    }
    Ok(succeeded)
}

fn exec(conn: &Connection, sql: &str) -> rusqlite::Result<()> {
    conn.prepare_cached(sql)?.execute([]).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(dir: &tempfile::TempDir) -> (Connection, Arc<Metrics>) {
        let cfg = crate::engine::EngineConfig::with_db_path(dir.path().join("w.db"));
        let conn = crate::db::open_write_connection(&cfg).expect("open");
        conn.execute_batch("CREATE TABLE t (v INTEGER NOT NULL UNIQUE)")
            .expect("create table");
        (conn, Arc::new(Metrics::default()))
    }

    fn count(dir: &tempfile::TempDir) -> i64 {
        let cfg = crate::engine::EngineConfig::with_db_path(dir.path().join("w.db"));
        let conn = crate::db::open_read_connection(&cfg).expect("open reader");
        conn.query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .expect("count")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn group_commit_many_concurrent_writers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (conn, metrics) = open(&dir);
        let writer = Arc::new(Writer::spawn(conn, metrics.clone()).expect("spawn"));
        let mut tasks = Vec::new();
        for i in 0..2000i64 {
            let writer = writer.clone();
            tasks.push(tokio::spawn(async move {
                writer
                    .run(move |c| {
                        c.execute("INSERT INTO t (v) VALUES (?1)", [i])?;
                        Ok(i)
                    })
                    .await
            }));
        }
        for (i, task) in tasks.into_iter().enumerate() {
            assert_eq!(task.await.expect("join").expect("write"), i as i64);
        }
        assert_eq!(count(&dir), 2000);
        assert_eq!(metrics.db_write_jobs.get(), 2000);
        // Concurrent submissions must have been grouped.
        assert!(metrics.db_write_batches.get() < 2000);
        writer.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn failing_job_does_not_poison_its_batch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (conn, metrics) = open(&dir);
        let writer = Arc::new(Writer::spawn(conn, metrics.clone()).expect("spawn"));
        let mut tasks = Vec::new();
        for i in 0..300i64 {
            let writer = writer.clone();
            tasks.push(tokio::spawn(async move {
                writer
                    .run(move |c| {
                        // Every third job inserts a row and then fails: its
                        // savepoint must be rolled back.
                        c.execute("INSERT INTO t (v) VALUES (?1)", [i])?;
                        if i % 3 == 0 {
                            return Err(EngineError::invalid("boom"));
                        }
                        if i == 7 {
                            panic!("panicking job");
                        }
                        Ok(())
                    })
                    .await
            }));
        }
        let mut failed = 0;
        for task in tasks {
            if task.await.expect("join").is_err() {
                failed += 1;
            }
        }
        assert_eq!(failed, 101);
        assert_eq!(count(&dir), 199);
        assert_eq!(metrics.db_write_jobs.get(), 199);
        writer.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commit_hook_runs_only_for_committed_jobs_even_without_a_caller() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let dir = tempfile::tempdir().expect("tempdir");
        let (conn, metrics) = open(&dir);
        let writer = Arc::new(Writer::spawn(conn, metrics).expect("spawn"));
        let hooks = Arc::new(AtomicUsize::new(0));

        // Occupy the writer so that the next job is still queued when its
        // caller gives up.
        let busy = {
            let writer = writer.clone();
            tokio::spawn(async move {
                writer
                    .run(|_| {
                        std::thread::sleep(Duration::from_millis(200));
                        Ok(())
                    })
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        let counter = hooks.clone();
        let abandoned = writer.run_then(
            |c| Ok(c.execute("INSERT INTO t (v) VALUES (1)", [])?),
            move |rows: &mut usize| {
                assert_eq!(*rows, 1);
                counter.fetch_add(1, Ordering::SeqCst);
            },
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), abandoned)
                .await
                .is_err()
        );
        busy.await.expect("join").expect("busy job");

        // A failing job does not run its hook.
        let counter = hooks.clone();
        let failed = writer
            .run_then(
                |_| Err::<(), _>(EngineError::invalid("no")),
                move |_: &mut ()| {
                    counter.fetch_add(100, Ordering::SeqCst);
                },
            )
            .await;
        assert!(failed.is_err());
        // Jobs are executed in order, so the abandoned one has committed.
        assert_eq!(hooks.load(Ordering::SeqCst), 1);
        assert_eq!(count(&dir), 1);

        // A panicking hook neither loses the committed result nor the thread.
        let value = writer
            .run_then(|_| Ok(7), |_: &mut i32| panic!("hook bug"))
            .await
            .expect("committed");
        assert_eq!(value, 7);
        writer.run(|_| Ok(())).await.expect("writer still alive");
        writer.shutdown().await;
    }

    #[tokio::test]
    async fn run_after_shutdown_is_unavailable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (conn, metrics) = open(&dir);
        let writer = Writer::spawn(conn, metrics).expect("spawn");
        writer.run(|_| Ok(())).await.expect("before shutdown");
        writer.shutdown().await;
        writer.shutdown().await;
        let err = writer.run(|_| Ok(())).await.expect_err("after shutdown");
        assert!(matches!(err, EngineError::Unavailable));
    }
}
