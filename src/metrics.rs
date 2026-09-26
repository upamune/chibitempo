//! Minimal Prometheus metrics (text exposition format 0.0.4) built on atomics.
//!
//! Counters are incremented by the engine; gauges are sampled at scrape time.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::model::RunCounts;

#[derive(Debug, Default)]
pub struct Counter(AtomicU64);

impl Counter {
    #[inline]
    pub fn inc(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn add(&self, n: u64) {
        self.0.fetch_add(n, Ordering::Relaxed);
    }

    #[inline]
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Process wide counters. One instance is shared by the engine and HTTP layer.
#[derive(Debug, Default)]
pub struct Metrics {
    pub runs_created: Counter,
    pub runs_completed: Counter,
    pub runs_failed: Counter,
    pub runs_cancelled: Counter,
    pub runs_timed_out: Counter,
    pub runs_leased: Counter,
    pub leases_expired: Counter,
    pub steps_completed: Counter,
    pub steps_failed: Counter,
    pub steps_retried: Counter,
    pub signals_received: Counter,
    pub schedule_fires: Counter,
    pub schedule_skips: Counter,
    pub polls: Counter,
    pub runs_purged: Counter,
    pub db_write_batches: Counter,
    pub db_write_jobs: Counter,
    /// Sum of write batch durations (commit included) in microseconds.
    pub db_write_micros: Counter,
    pub http_requests: Counter,
    pub http_errors_4xx: Counter,
    pub http_errors_5xx: Counter,
}

/// Point-in-time values sampled at scrape time.
#[derive(Debug, Default, Clone)]
pub struct Gauges {
    pub runs: RunCounts,
    pub workers: u64,
    pub poll_waiters: u64,
    pub db_size_bytes: u64,
    pub wal_size_bytes: u64,
    /// Free space on the database's file system at the last sample (see
    /// [`crate::disk`]); `None` until it is known.
    pub disk_free_bytes: Option<u64>,
}

impl Metrics {
    pub fn render(&self, g: &Gauges) -> String {
        let mut out = String::with_capacity(4096);
        let mut counter = |name: &str, help: &str, v: u64| {
            let _ = writeln!(out, "# HELP chibitempo_{name} {help}");
            let _ = writeln!(out, "# TYPE chibitempo_{name} counter");
            let _ = writeln!(out, "chibitempo_{name} {v}");
        };
        counter(
            "runs_created_total",
            "Runs created.",
            self.runs_created.get(),
        );
        counter(
            "runs_leased_total",
            "Runs handed to workers.",
            self.runs_leased.get(),
        );
        counter(
            "leases_expired_total",
            "Leases that expired and were re-queued.",
            self.leases_expired.get(),
        );
        counter(
            "runs_timed_out_total",
            "Runs failed because of their timeout.",
            self.runs_timed_out.get(),
        );
        counter(
            "steps_completed_total",
            "Steps completed.",
            self.steps_completed.get(),
        );
        counter(
            "steps_failed_total",
            "Steps failed permanently.",
            self.steps_failed.get(),
        );
        counter(
            "steps_retried_total",
            "Step failures scheduled for retry.",
            self.steps_retried.get(),
        );
        counter(
            "signals_received_total",
            "Signals received.",
            self.signals_received.get(),
        );
        counter(
            "schedule_fires_total",
            "Schedule firings that started a run.",
            self.schedule_fires.get(),
        );
        counter(
            "schedule_skips_total",
            "Schedule firings skipped by the overlap policy or catch-up window.",
            self.schedule_skips.get(),
        );
        counter("polls_total", "Worker poll requests.", self.polls.get());
        counter(
            "runs_purged_total",
            "Terminal runs deleted by retention.",
            self.runs_purged.get(),
        );
        counter(
            "db_write_batches_total",
            "SQLite write transactions (group commits).",
            self.db_write_batches.get(),
        );
        counter(
            "db_write_jobs_total",
            "Write operations committed.",
            self.db_write_jobs.get(),
        );
        counter(
            "http_requests_total",
            "HTTP requests served.",
            self.http_requests.get(),
        );

        let _ = writeln!(
            out,
            "# HELP chibitempo_runs_finished_total Runs that reached a terminal state."
        );
        let _ = writeln!(out, "# TYPE chibitempo_runs_finished_total counter");
        for (status, v) in [
            ("completed", self.runs_completed.get()),
            ("failed", self.runs_failed.get()),
            ("cancelled", self.runs_cancelled.get()),
        ] {
            let _ = writeln!(
                out,
                "chibitempo_runs_finished_total{{status=\"{status}\"}} {v}"
            );
        }

        let _ = writeln!(
            out,
            "# HELP chibitempo_http_errors_total HTTP responses with an error status."
        );
        let _ = writeln!(out, "# TYPE chibitempo_http_errors_total counter");
        let _ = writeln!(
            out,
            "chibitempo_http_errors_total{{class=\"4xx\"}} {}",
            self.http_errors_4xx.get()
        );
        let _ = writeln!(
            out,
            "chibitempo_http_errors_total{{class=\"5xx\"}} {}",
            self.http_errors_5xx.get()
        );

        let _ = writeln!(
            out,
            "# HELP chibitempo_db_write_seconds_total Time spent in write transactions."
        );
        let _ = writeln!(out, "# TYPE chibitempo_db_write_seconds_total counter");
        let _ = writeln!(
            out,
            "chibitempo_db_write_seconds_total {:.6}",
            self.db_write_micros.get() as f64 / 1e6
        );

        let _ = writeln!(out, "# HELP chibitempo_runs Runs by current status.");
        let _ = writeln!(out, "# TYPE chibitempo_runs gauge");
        let r = &g.runs;
        for (status, v) in [
            ("pending", r.pending),
            ("running", r.running),
            ("suspended", r.suspended),
            ("completed", r.completed),
            ("failed", r.failed),
            ("cancelled", r.cancelled),
        ] {
            let _ = writeln!(out, "chibitempo_runs{{status=\"{status}\"}} {v}");
        }

        let mut gauge = |name: &str, help: &str, v: u64| {
            let _ = writeln!(out, "# HELP chibitempo_{name} {help}");
            let _ = writeln!(out, "# TYPE chibitempo_{name} gauge");
            let _ = writeln!(out, "chibitempo_{name} {v}");
        };
        gauge("workers", "Workers seen recently.", g.workers);
        gauge(
            "poll_waiters",
            "Long-poll requests currently waiting.",
            g.poll_waiters,
        );
        gauge(
            "db_size_bytes",
            "Size of the SQLite database file.",
            g.db_size_bytes,
        );
        gauge(
            "wal_size_bytes",
            "Size of the SQLite WAL file.",
            g.wal_size_bytes,
        );
        if let Some(free) = g.disk_free_bytes {
            gauge(
                "disk_free_bytes",
                "Free space on the database's file system (sampled every 10 s).",
                free,
            );
        }
        if let Some(rss) = resident_memory_bytes() {
            let _ = writeln!(
                out,
                "# HELP process_resident_memory_bytes Resident memory size in bytes."
            );
            let _ = writeln!(out, "# TYPE process_resident_memory_bytes gauge");
            let _ = writeln!(out, "process_resident_memory_bytes {rss}");
        }
        out
    }
}

/// Reads RSS from `/proc/self/statm` (Linux only).
pub fn resident_memory_bytes() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * 4096)
}
