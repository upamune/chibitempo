//! Time source of the engine.
//!
//! Every time-dependent decision (claimability, lease expiry, deadlines,
//! schedule firing, retention) reads the clock through [`Clock`], so tests can
//! substitute a manually driven clock and exercise timers without sleeping.

#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicI64, Ordering};

/// Wall clock in milliseconds since the Unix epoch.
#[derive(Clone)]
pub(crate) enum Clock {
    /// The system clock.
    System,
    /// A clock that only moves when a test moves it.
    #[cfg(test)]
    Manual(Arc<AtomicI64>),
}

impl Clock {
    /// Current time in milliseconds since the Unix epoch.
    pub(crate) fn now_ms(&self) -> i64 {
        match self {
            Clock::System => chrono::Utc::now().timestamp_millis(),
            #[cfg(test)]
            Clock::Manual(ms) => ms.load(Ordering::SeqCst),
        }
    }

    /// A manual clock starting at `start_ms`.
    #[cfg(test)]
    pub(crate) fn manual(start_ms: i64) -> Self {
        Clock::Manual(Arc::new(AtomicI64::new(start_ms)))
    }

    /// Moves a manual clock forward by `ms`.
    #[cfg(test)]
    pub(crate) fn advance(&self, ms: i64) {
        if let Clock::Manual(now) = self {
            now.fetch_add(ms, Ordering::SeqCst);
        }
    }
}
