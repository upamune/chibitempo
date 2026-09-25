//! In-memory wake-ups for long-polls.
//!
//! State lives in SQLite; notifications only tell waiters to re-query. A
//! waiter registers interest (`Notified::enable`) *before* it queries the
//! database, so a commit that lands between the query and the wait is never
//! missed. Entries exist only while somebody waits, so memory stays bounded by
//! the number of concurrent waiters.
//!
//! Invariant: every change of a registered [`Notify`]'s strong count happens
//! while the map lock is held (subscribing, notifying and dropping a
//! subscription all clone or drop their `Arc` under the lock). Whoever drops
//! the last strong reference therefore sees it and removes the entry, so no
//! dead `Weak` (and its key) can stay behind.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use tokio::sync::Notify;

type Map = HashMap<String, Weak<Notify>>;

/// A set of [`Notify`]s keyed by queue name or run id.
#[derive(Default)]
pub(crate) struct KeyedNotify {
    map: Mutex<Map>,
}

impl KeyedNotify {
    fn lock(&self) -> MutexGuard<'_, Map> {
        self.map.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers interest in `key`. Keep the subscription alive while waiting.
    pub(crate) fn subscribe(&self, key: &str) -> Subscription<'_> {
        let mut map = self.lock();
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
            notify: Some(notify),
        }
    }

    /// Wakes every current subscriber of `key` (no-op without subscribers).
    pub(crate) fn notify(&self, key: &str) {
        let map = self.lock();
        if let Some(notify) = map.get(key).and_then(Weak::upgrade) {
            // Waking only schedules the waiting tasks, so this is cheap to do
            // under the lock. The temporary `Arc` must be dropped before the
            // lock is released (module invariant): a subscription dropped
            // concurrently would otherwise see a second strong reference,
            // keep the entry, and leave it dead once this one goes away.
            notify.notify_waiters();
            drop(notify);
        }
        drop(map);
    }

    /// Number of keys with live subscribers.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().len()
    }
}

/// Interest in one key; removes the map entry when the last subscriber goes.
pub(crate) struct Subscription<'a> {
    owner: &'a KeyedNotify,
    key: String,
    /// `Some` until the subscription is dropped.
    notify: Option<Arc<Notify>>,
}

impl Subscription<'_> {
    /// The shared [`Notify`]: call `notified()` and `enable()` it before
    /// checking the condition that is being waited for.
    pub(crate) fn notify(&self) -> &Notify {
        self.notify
            .as_deref()
            .expect("a live subscription holds its Notify")
    }
}

impl Drop for Subscription<'_> {
    fn drop(&mut self) {
        let mut map = self.owner.lock();
        let Some(notify) = self.notify.take() else {
            return;
        };
        let ptr = Arc::as_ptr(&notify);
        // Released under the lock (module invariant), so the count read
        // below is exact: zero means ours was the last reference.
        drop(notify);
        if map
            .get(&self.key)
            .is_some_and(|weak| weak.as_ptr() == ptr && weak.strong_count() == 0)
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

    /// Subscriptions of one key dropped concurrently with each other and
    /// with notifications must not leave a dead entry behind.
    #[test]
    fn concurrent_drops_and_notifications_leave_no_stale_entries() {
        let keyed = Arc::new(KeyedNotify::default());
        for round in 0..2_000 {
            let key = format!("run-{round}");
            let barrier = Arc::new(std::sync::Barrier::new(3));
            let threads: Vec<_> = (0..3)
                .map(|i| {
                    let keyed = Arc::clone(&keyed);
                    let barrier = Arc::clone(&barrier);
                    let key = key.clone();
                    std::thread::spawn(move || {
                        if i == 2 {
                            barrier.wait();
                            keyed.notify(&key);
                        } else {
                            let subscription = keyed.subscribe(&key);
                            barrier.wait();
                            drop(subscription);
                        }
                    })
                })
                .collect();
            for t in threads {
                t.join().expect("thread");
            }
            assert_eq!(keyed.len(), 0, "stale entry after round {round}");
        }
    }
}
