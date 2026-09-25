//! Server-wide bound on the memory of large responses being built.
//!
//! A claim loads each leased run's input and whole step history (up to
//! `--max-history-bytes`), and the response is serialized into a second
//! buffer. [`worker::MAX_POLL_BYTES`](super::worker::MAX_POLL_BYTES) bounds
//! one poll, but not how many polls do that at once: after a restart every
//! lease expires together and every worker slot polls at the same moment.
//! Each claimed task therefore reserves its size here until its poll
//! response has been serialized; a claim that does not fit leases nothing
//! more and the poll waits for a release. `wait_runs` responses (the
//! payloads of finished runs) reserve theirs the same way. The limit is
//! [`EngineConfig::task_budget_bytes`](super::EngineConfig::task_budget_bytes).

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use tokio::sync::Notify;

/// Bytes reserved by tasks in flight.
#[derive(Debug)]
pub(crate) struct ByteBudget {
    used: AtomicI64,
    limit: i64,
    /// Notified (all waiters) whenever bytes are released.
    released: Notify,
}

impl ByteBudget {
    pub(crate) fn new(limit: i64) -> Arc<Self> {
        Arc::new(ByteBudget {
            used: AtomicI64::new(0),
            limit,
            released: Notify::new(),
        })
    }

    /// Bytes currently reserved.
    #[cfg(test)]
    pub(crate) fn used(&self) -> i64 {
        self.used.load(Ordering::Acquire)
    }

    /// Resolves at the next release. Create it before the attempt that may
    /// fail: it receives every release from its creation on, so one in
    /// between is not missed.
    pub(crate) fn released(&self) -> tokio::sync::futures::Notified<'_> {
        self.released.notified()
    }

    fn try_reserve(&self, bytes: i64) -> bool {
        // A run larger than the whole budget still goes out, alone.
        self.used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                (used == 0 || used.saturating_add(bytes) <= self.limit)
                    .then(|| used.saturating_add(bytes))
            })
            .is_ok()
    }

    fn release(&self, bytes: i64) {
        if bytes > 0 {
            self.used.fetch_sub(bytes, Ordering::AcqRel);
            self.released.notify_waiters();
        }
    }
}

/// Bytes reserved for the tasks of one poll (or the runs of one `wait_runs`
/// response); released when dropped.
#[derive(Debug)]
pub struct Reservation {
    budget: Arc<ByteBudget>,
    bytes: i64,
}

impl Reservation {
    pub(crate) fn new(budget: &Arc<ByteBudget>) -> Self {
        Reservation {
            budget: Arc::clone(budget),
            bytes: 0,
        }
    }

    /// Bytes currently reserved by this reservation.
    pub(crate) fn bytes(&self) -> usize {
        usize::try_from(self.bytes).unwrap_or(0)
    }

    /// Gives `bytes` of this reservation back (reserved for a task that was
    /// not handed out after all).
    pub(crate) fn give_back(&mut self, bytes: i64) {
        let bytes = bytes.clamp(0, self.bytes);
        self.bytes -= bytes;
        self.budget.release(bytes);
    }

    /// Reserves `bytes` more, if the budget has room for them.
    pub(crate) fn try_add(&mut self, bytes: i64) -> bool {
        let bytes = bytes.max(0);
        if self.budget.try_reserve(bytes) {
            self.bytes += bytes;
            true
        } else {
            false
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservations_fit_the_budget_but_one_task_always_goes_out() {
        let budget = ByteBudget::new(100);
        let mut a = Reservation::new(&budget);
        assert!(a.try_add(1_000), "alone, larger than the budget");
        let mut b = Reservation::new(&budget);
        assert!(!b.try_add(1));
        drop(a);
        assert_eq!(budget.used(), 0);
        assert!(b.try_add(60));
        let mut c = Reservation::new(&budget);
        assert!(c.try_add(40));
        assert!(!c.try_add(1));
        drop((b, c));
        assert_eq!(budget.used(), 0);
    }
}
