//! In-memory wake-ups for long-polls.
//!
//! State lives in SQLite; notifications only tell waiters to re-query. A
//! waiter registers interest (`Notified::enable`) *before* it queries the
//! database, so a commit that lands between the query and the wait is never
//! missed. Entries exist only while somebody waits, so memory stays bounded by
//! the number of concurrent waiters.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use tokio::sync::Notify;

/// A set of [`Notify`]s keyed by queue name or run id.
#[derive(Default)]
pub(crate) struct KeyedNotify {
    map: Mutex<HashMap<String, Weak<Notify>>>,
}

impl KeyedNotify {
    /// Registers interest in `key`. Keep the subscription alive while waiting.
    pub(crate) fn subscribe(&self, key: &str) -> Subscription<'_> {
        let mut map = self.map.lock().unwrap_or_else(PoisonError::into_inner);
        let notify = match map.get(key).and_then(Weak::upgrade) {
            Some(existing) => existing,
            None => {
                let fresh = Arc::new(Notify::new());
                map.insert(key.to_owned(), Arc::downgrade(&fresh));
                fresh
            }
        };
        Subscription {
            owner: self,
            key: key.to_owned(),
            notify,
        }
    }

    /// Wakes every current subscriber of `key` (no-op without subscribers).
    pub(crate) fn notify(&self, key: &str) {
        let notify = self
            .map
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .and_then(Weak::upgrade);
        if let Some(notify) = notify {
            notify.notify_waiters();
        }
    }

    /// Number of keys with live subscribers.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.map
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

/// Interest in one key; removes the map entry when the last subscriber goes.
pub(crate) struct Subscription<'a> {
    owner: &'a KeyedNotify,
    key: String,
    notify: Arc<Notify>,
}

impl Subscription<'_> {
    /// The shared [`Notify`]: call `notified()` and `enable()` it before
    /// checking the condition that is being waited for.
    pub(crate) fn notify(&self) -> &Notify {
        &self.notify
    }
}

impl Drop for Subscription<'_> {
    fn drop(&mut self) {
        let mut map = self
            .owner
            .map
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Subscribing also takes the lock, so the count cannot grow under us.
        if Arc::strong_count(&self.notify) == 1
            && map
                .get(&self.key)
                .is_some_and(|weak| weak.as_ptr() == Arc::as_ptr(&self.notify))
        {
            map.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn notifies_enabled_waiters_and_cleans_up() {
        let keyed = KeyedNotify::default();
        {
            let a = keyed.subscribe("q");
            let b = keyed.subscribe("q");
            assert_eq!(keyed.len(), 1);
            let notified = a.notify().notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            // Notification between "enable" and "await" is not lost.
            keyed.notify("q");
            tokio::time::timeout(Duration::from_secs(1), notified)
                .await
                .expect("woken");
            drop(b);
            assert_eq!(keyed.len(), 1);
        }
        assert_eq!(keyed.len(), 0);
        keyed.notify("q");
    }
}
