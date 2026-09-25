//! In-memory registry of recently active workers (`docs/DESIGN.md` §4.6).
//!
//! Memory is bounded twice: by the number of entries and by the bytes they
//! hold. Workers are identified by client-chosen ids and each poll may list up
//! to 1000 workflow names of up to 256 characters, so an entry count alone
//! would still let a client pin gigabytes (4096 entries of ~1 MiB each) and
//! make every `GET /v1/workers` copy all of it.

use std::collections::HashMap;
use std::mem::size_of;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::engine::rows::timestamp;
use crate::model::{DEFAULT_QUEUE, WorkerInfo};

/// Workers not seen for this long are forgotten.
pub(crate) const WORKER_TTL_MS: i64 = 5 * 60 * 1000;

/// Entry count above which stale entries are pruned on insert, so the map
/// cannot grow without bound between timer-loop prunes.
const PRUNE_THRESHOLD: usize = 1024;

/// Hard cap on tracked workers; beyond it the least recently seen worker is
/// forgotten.
const MAX_WORKERS: usize = 4 * PRUNE_THRESHOLD;

/// Hard cap on the estimated heap usage of all entries (ids, queues and
/// workflow names). A real deployment uses a few KiB; beyond the cap the
/// least recently seen workers are forgotten.
pub(crate) const MAX_REGISTRY_BYTES: usize = 4 * 1024 * 1024;

struct Entry {
    queue: String,
    workflows: Vec<String>,
    active_leases: u32,
    first_seen: i64,
    last_seen: i64,
    /// Estimated memory held by this entry, see [`Entry::estimate`].
    bytes: usize,
}

impl Entry {
    fn new(queue: &str, now: i64) -> Self {
        Entry {
            queue: queue.to_owned(),
            workflows: Vec::new(),
            active_leases: 0,
            first_seen: now,
            last_seen: now,
            bytes: 0,
        }
    }

    /// Estimated memory of the entry including its map key.
    fn estimate(&self, worker_id: &str) -> usize {
        size_of::<(String, Entry)>()
            + worker_id.len()
            + self.queue.len()
            + self
                .workflows
                .iter()
                .map(|w| size_of::<String>() + w.len())
                .sum::<usize>()
    }
}

#[derive(Default)]
struct Workers {
    map: HashMap<String, Entry>,
    /// Sum of all `Entry::bytes`.
    bytes: usize,
}

impl Workers {
    fn retain_live(&mut self, now: i64) {
        let mut freed = 0;
        self.map.retain(|_, e| {
            let live = now - e.last_seen <= WORKER_TTL_MS;
            if !live {
                freed += e.bytes;
            }
            live
        });
        self.bytes -= freed;
    }

    /// Forgets the least recently seen worker other than `keep`.
    fn evict_oldest(&mut self, keep: &str) -> bool {
        let oldest = self
            .map
            .iter()
            .filter(|(id, _)| id.as_str() != keep)
            .min_by_key(|(_, e)| e.last_seen)
            .map(|(id, _)| id.clone());
        match oldest.and_then(|id| self.map.remove(&id)) {
            Some(entry) => {
                self.bytes -= entry.bytes;
                true
            }
            None => false,
        }
    }
}

/// Workers seen through `poll` / `heartbeat`.
#[derive(Default)]
pub(crate) struct Registry {
    workers: Mutex<Workers>,
}

impl Registry {
    fn lock(&self) -> MutexGuard<'_, Workers> {
        self.workers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn with_entry(&self, worker_id: &str, queue: &str, now: i64, update: impl FnOnce(&mut Entry)) {
        let mut workers = self.lock();
        let workers = &mut *workers;
        if !workers.map.contains_key(worker_id) {
            if workers.map.len() >= PRUNE_THRESHOLD {
                workers.retain_live(now);
            }
            if workers.map.len() >= MAX_WORKERS {
                workers.evict_oldest(worker_id);
            }
            workers
                .map
                .insert(worker_id.to_owned(), Entry::new(queue, now));
        }
        let entry = workers.map.get_mut(worker_id).expect("inserted above");
        entry.last_seen = now;
        update(entry);
        let bytes = entry.estimate(worker_id);
        workers.bytes = workers.bytes - entry.bytes + bytes;
        entry.bytes = bytes;
        while workers.bytes > MAX_REGISTRY_BYTES && workers.evict_oldest(worker_id) {}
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

    /// Forgets a worker (it deregistered).
    pub(crate) fn remove(&self, worker_id: &str) {
        let mut workers = self.lock();
        if let Some(entry) = workers.map.remove(worker_id) {
            workers.bytes -= entry.bytes;
        }
    }

    /// Drops workers not seen within [`WORKER_TTL_MS`].
    pub(crate) fn prune(&self, now: i64) {
        self.lock().retain_live(now);
    }

    /// Number of live workers.
    pub(crate) fn count(&self, now: i64) -> usize {
        self.lock()
            .map
            .values()
            .filter(|e| now - e.last_seen <= WORKER_TTL_MS)
            .count()
    }

    /// Live workers sorted by id.
    pub(crate) fn list(&self, now: i64) -> Vec<WorkerInfo> {
        let workers = self.lock();
        let mut items: Vec<WorkerInfo> = workers
            .map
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

    /// Estimated bytes held by all entries.
    #[cfg(test)]
    fn bytes(&self) -> usize {
        self.lock().bytes
    }
}

/// How long a deregistration is remembered: longer than any poll that was in
/// flight at the time can still take (its long-poll plus a claim).
const DEPARTURE_TTL: Duration = Duration::from_secs(120);

/// Remembered deregistrations beyond this many forget the oldest first.
const MAX_DEPARTURES: usize = 1024;

/// Recent worker deregistrations, so that polls a worker still had in flight
/// when it deregistered lease nothing: the worker is gone and would never
/// execute or release those runs. Polls it starts afterwards (the same id
/// may come back, e.g. a restarted process) are unaffected.
#[derive(Default)]
pub(crate) struct Departures {
    /// Number of deregistrations so far; the sequence number of the latest.
    seq: AtomicU64,
    /// Worker id → sequence number and time of its latest deregistration.
    map: Mutex<HashMap<String, (u64, Instant)>>,
}

impl Departures {
    /// The current sequence number; polls take it when they start.
    pub(crate) fn current(&self) -> u64 {
        self.seq.load(Ordering::SeqCst)
    }

    /// Records that `worker_id` deregistered.
    pub(crate) fn record(&self, worker_id: &str) {
        let mut map = self.map.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        map.retain(|_, (_, at)| now.duration_since(*at) < DEPARTURE_TTL);
        if map.len() >= MAX_DEPARTURES
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, (seq, _))| *seq)
                .map(|(id, _)| id.clone())
        {
            map.remove(&oldest);
        }
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        map.insert(worker_id.to_owned(), (seq, now));
    }

    /// Whether `worker_id` deregistered after [`Departures::current`]
    /// returned `since`.
    pub(crate) fn departed_since(&self, worker_id: &str, since: u64) -> bool {
        if self.seq.load(Ordering::SeqCst) == since {
            return false;
        }
        self.map
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(worker_id)
            .is_some_and(|(seq, _)| *seq > since)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn departures_end_only_polls_started_before() {
        let d = Departures::default();
        let before = d.current();
        assert!(!d.departed_since("w", before));
        d.record("other");
        assert!(!d.departed_since("w", before));
        d.record("w");
        assert!(d.departed_since("w", before));
        // A poll started after the deregistration (the worker came back).
        let after = d.current();
        assert!(!d.departed_since("w", after));
        for i in 0..MAX_DEPARTURES + 10 {
            d.record(&format!("w{i}"));
        }
        assert!(d.map.lock().unwrap().len() <= MAX_DEPARTURES);
    }

    #[test]
    fn removes_workers() {
        let r = Registry::default();
        r.record_poll("a", "q", ["x"].into_iter(), 1);
        r.record_heartbeat("b", 0, 1);
        r.remove("a");
        r.remove("unknown");
        let list = r.list(2);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].worker_id, "b");
        r.remove("b");
        assert_eq!(r.bytes(), 0);
    }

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
        assert_eq!(r.bytes(), 0);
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

    #[test]
    fn registry_memory_is_capped() {
        let r = Registry::default();
        // The largest poll the API accepts: 1000 names of 256 characters,
        // each up to 4 bytes in UTF-8.
        let names: Vec<String> = (0..1_000)
            .map(|i| format!("{i:04}{}", "é".repeat(252)))
            .collect();
        for i in 0..200 {
            r.record_poll(
                &format!("worker-{i:04}"),
                "default",
                names.iter().map(String::as_str),
                i,
            );
            assert!(r.bytes() <= MAX_REGISTRY_BYTES, "{} bytes", r.bytes());
        }
        let list = r.list(200);
        assert!(
            !list.is_empty() && list.len() < 10,
            "{} workers",
            list.len()
        );
        // The most recent poller is always kept, with its full list.
        let last = list.last().expect("newest");
        assert_eq!(last.worker_id, "worker-0199");
        assert_eq!(last.workflows.len(), 1_000);
        let held: usize = list
            .iter()
            .map(|w| w.workflows.iter().map(String::len).sum::<usize>())
            .sum();
        assert!(held <= MAX_REGISTRY_BYTES);

        // Small workers are unaffected by the budget.
        let r = Registry::default();
        for i in 0..1_000 {
            r.record_poll(
                &format!("small-{i}"),
                "default",
                ["send-email", "nightly-backup"].into_iter(),
                i,
            );
        }
        assert_eq!(r.list(1_000).len(), 1_000);
    }
}
