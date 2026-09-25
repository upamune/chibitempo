//! Pool of read-only connections used through `spawn_blocking`.
//!
//! WAL mode gives every reader a consistent snapshot and readers never block
//! the writer, so GET endpoints scale with the number of connections.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::anyhow;
use rusqlite::Connection;
use tokio::sync::Semaphore;

use crate::error::{EngineError, Result};

/// A fixed-size pool of read-only connections. Cheap to clone.
#[derive(Clone)]
pub struct ReadPool {
    inner: Arc<PoolInner>,
}

struct PoolInner {
    idle: Mutex<Vec<Connection>>,
    /// One permit per connection; closed by [`ReadPool::close`].
    permits: Arc<Semaphore>,
}

impl PoolInner {
    fn checkout(&self) -> Result<Connection> {
        let conn = self
            .idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop();
        conn.ok_or_else(|| {
            if self.permits.is_closed() {
                // `close` ran between acquiring the permit and the checkout.
                EngineError::Unavailable
            } else {
                EngineError::Internal(anyhow!("read pool has no idle connection"))
            }
        })
    }

    fn checkin(&self, conn: Connection) {
        // After `close` connections are dropped instead of returned.
        if !self.permits.is_closed() {
            self.idle
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(conn);
        }
    }
}

impl ReadPool {
    /// Creates a pool owning `conns`.
    pub fn new(conns: Vec<Connection>) -> Self {
        let permits = Arc::new(Semaphore::new(conns.len()));
        ReadPool {
            inner: Arc::new(PoolInner {
                idle: Mutex::new(conns),
                permits,
            }),
        }
    }

    /// Runs `query` on a pooled connection on the blocking thread pool.
    /// Waits (asynchronously) while all connections are busy. Fails with
    /// [`EngineError::Unavailable`] after [`ReadPool::close`].
    pub async fn run<T, F>(&self, query: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        let permit = self
            .inner
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| EngineError::Unavailable)?;
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let conn = inner.checkout()?;
            let result = catch_unwind(AssertUnwindSafe(|| query(&conn)))
                .unwrap_or_else(|_| Err(EngineError::Internal(anyhow!("read job panicked"))));
            inner.checkin(conn);
            result
        })
        .await
        .map_err(|e| EngineError::Internal(e.into()))?
    }

    /// Refuses new queries and closes idle connections. Connections still in
    /// use are closed when their query finishes. Idempotent.
    pub fn close(&self) {
        self.inner.permits.close();
        self.inner
            .idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}
