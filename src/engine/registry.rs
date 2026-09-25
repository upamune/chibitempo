//! In-memory registry of recently active workers (`docs/DESIGN.md` §4.6).

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use crate::engine::rows::timestamp;
use crate::model::{DEFAULT_QUEUE, WorkerInfo};

/// Workers not seen for this long are forgotten.
pub(crate) const WORKER_TTL_MS: i64 = 5 * 60 * 1000;

/// Entry count above which stale entries are pruned on insert, so the map
/// cannot grow without bound between timer-loop prunes.
const PRUNE_THRESHOLD: usize = 1024;

/// Hard cap on tracked workers. A client inventing a new worker id on every
/// request must not be able to grow the registry (each entry may hold up to
/// 1000 workflow names) until the process runs out of memory; beyond the cap
/// the least recently seen worker is forgotten.
const MAX_WORKERS: usize = 4 * PRUNE_THRESHOLD;

struct Entry {
    queue: String,
    workflows: Vec<String>,
    active_leases: u32,
    first_seen: i64,
    last_seen: i64,
}

impl Entry {
    fn new(queue: &str, now: i64) -> Self {
        Entry {
            queue: queue.to_owned(),
            workflows: Vec::new(),
            active_leases: 0,
            first_seen: now,
            last_seen: now,
        }
    }
}

/// Workers seen through `poll` / `heartbeat`.
#[derive(Default)]
pub(crate) struct Registry {
    workers: Mutex<HashMap<String, Entry>>,
}

impl Registry {
    fn with_entry(&self, worker_id: &str, queue: &str, now: i64, update: impl FnOnce(&mut Entry)) {
        let mut workers = self.workers.lock().unwrap_or_else(PoisonError::into_inner);
        // Known workers (the common case) are updated without allocating.
        if let Some(entry) = workers.get_mut(worker_id) {
            entry.last_seen = now;
            update(entry);
            return;
        }
        if workers.len() >= PRUNE_THRESHOLD {
            workers.retain(|_, e| now - e.last_seen <= WORKER_TTL_MS);
        }
        if workers.len() >= MAX_WORKERS {
            let oldest = workers
                .iter()
                .min_by_key(|(_, e)| e.last_seen)
                .map(|(id, _)| id.clone());
            if let Some(oldest) = oldest {
                workers.remove(&oldest);
            }
        }
        let mut entry = Entry::new(queue, now);
        update(&mut entry);
        workers.insert(worker_id.to_owned(), entry);
    }

    /// Records a poll: the worker's queue and workflow names.
    pub(crate) fn record_poll<'a>(
        &self,
        worker_id: &str,
        queue: &str,
        workflows: impl ExactSizeIterator<Item = &'a str> + Clone,
        now: i64,
    ) {
        self.with_entry(worker_id, queue, now, |e| {
            if e.queue != queue {
                queue.clone_into(&mut e.queue);
            }
            // Workers poll with the same list every time; avoid reallocating.
            if e.workflows.len() != workflows.len()
                || !e.workflows.iter().map(String::as_str).eq(workflows.clone())
            {
                e.workflows = workflows.map(str::to_owned).collect();
            }
        });
    }

    /// Records a heartbeat carrying `active_leases` leases.
    pub(crate) fn record_heartbeat(&self, worker_id: &str, active_leases: u32, now: i64) {
        self.with_entry(worker_id, DEFAULT_QUEUE, now, |e| {
            e.active_leases = active_leases;
        });
    }

    /// Drops workers not seen within [`WORKER_TTL_MS`].
    pub(crate) fn prune(&self, now: i64) {
        self.workers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|_, e| now - e.last_seen <= WORKER_TTL_MS);
    }

    /// Number of live workers.
    pub(crate) fn count(&self, now: i64) -> usize {
        self.workers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|e| now - e.last_seen <= WORKER_TTL_MS)
            .count()
    }

    /// Live workers sorted by id.
    pub(crate) fn list(&self, now: i64) -> Vec<WorkerInfo> {
        let workers = self.workers.lock().unwrap_or_else(PoisonError::into_inner);
        let mut items: Vec<WorkerInfo> = workers
            .iter()
            .filter(|(_, e)| now - e.last_seen <= WORKER_TTL_MS)
            .filter_map(|(id, e)| {
                Some(WorkerInfo {
                    worker_id: id.clone(),
                    queue: e.queue.clone(),
                    workflows: e.workflows.clone(),
                    active_leases: e.active_leases,
                    first_seen_at: timestamp(e.first_seen)?,
                    last_seen_at: timestamp(e.last_seen)?,
                })
            })
            .collect();
        drop(workers);
        items.sort_unstable_by(|a, b| a.worker_id.cmp(&b.worker_id));
        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_and_expires_workers() {
        let r = Registry::default();
        r.record_poll("b", "q1", ["x", "y"].into_iter(), 1_000);
        r.record_heartbeat("a", 3, 2_000);
        r.record_poll("b", "q2", ["z"].into_iter(), 3_000);
        let list = r.list(3_000);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].worker_id, "a");
        assert_eq!(list[0].active_leases, 3);
        assert_eq!(list[1].queue, "q2");
        assert_eq!(list[1].workflows, vec!["z".to_owned()]);
        assert_eq!(list[1].first_seen_at.timestamp_millis(), 1_000);
        assert_eq!(r.count(2_000 + WORKER_TTL_MS + 1), 1);
        r.prune(3_000 + WORKER_TTL_MS + 1);
        assert_eq!(r.count(0), 0);
    }

    #[test]
    fn registry_size_is_capped() {
        let r = Registry::default();
        // All live (within the TTL), so pruning stale entries cannot help.
        for i in 0..MAX_WORKERS + 10 {
            r.record_heartbeat(&format!("w{i:05}"), 0, i as i64);
        }
        let list = r.list(MAX_WORKERS as i64 + 10);
        assert_eq!(list.len(), MAX_WORKERS);
        // The least recently seen ones were dropped.
        assert_eq!(list[0].worker_id, "w00010");
        // Known workers are still updated in place at the cap.
        r.record_heartbeat("w00010", 5, MAX_WORKERS as i64 + 20);
        assert_eq!(r.list(MAX_WORKERS as i64 + 20).len(), MAX_WORKERS);
    }
}
