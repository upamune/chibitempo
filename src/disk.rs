//! Free disk space watermark (`--min-free-disk`, `docs/DESIGN.md` §4.6).
//!
//! SQLite needs free space for every write, including the ones that finish
//! or remove work: heartbeats, completed steps, the cancellation of a runaway
//! run, the retention purge. When the file system of the database fills up,
//! all of them fail at once. So while the free space is below a watermark,
//! well before the disk is full, the engine refuses *new* work: starting
//! runs, sending signals, triggering schedules (`507 insufficient_storage`)
//! and firing them (they wait). Everything that finishes, releases or
//! deletes work goes on, so the backlog drains and space can be freed.
//! Schedule upserts are accepted: a schedule adds no work while firing
//! waits, and workers declare theirs before they poll.
//!
//! The free space of the database's file system (`statvfs`: the blocks
//! available to unprivileged users) is sampled every [`SAMPLE_INTERVAL`] by a
//! background task; requests only read the last sample. A failed sample is
//! logged and counts as unknown, which never refuses anything.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::error::EngineError;

/// How often the free space is sampled.
pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(10);

/// Default of `--min-free-disk` (256 MiB).
pub const DEFAULT_MIN_FREE_DISK_BYTES: u64 = 256 * 1024 * 1024;

/// `free` before the first sample and after a failed one.
const UNKNOWN: u64 = u64::MAX;

/// The last sample of the free space and whether it is below the watermark.
#[derive(Debug)]
pub struct DiskWatermark {
    /// A path on the database's file system (its directory).
    dir: PathBuf,
    /// The watermark; `0` disables it (the free space is still sampled).
    min_free: u64,
    free: AtomicU64,
    low: AtomicBool,
    /// Whether the last sample failed (a failure is logged once).
    failing: AtomicBool,
}

impl DiskWatermark {
    /// A watermark for the file system that holds `db_path`. Nothing is
    /// refused until the first sample.
    pub fn new(db_path: &Path, min_free_bytes: u64) -> Self {
        let dir = match db_path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir.to_owned(),
            _ => PathBuf::from("."),
        };
        DiskWatermark {
            dir,
            min_free: min_free_bytes,
            free: AtomicU64::new(UNKNOWN),
            low: AtomicBool::new(false),
            failing: AtomicBool::new(false),
        }
    }

    /// The configured watermark in bytes (`0`: disabled).
    pub fn min_free_bytes(&self) -> u64 {
        self.min_free
    }

    /// Free bytes at the last sample; `None` before the first one or when
    /// sampling failed.
    pub fn free_bytes(&self) -> Option<u64> {
        match self.free.load(Ordering::Acquire) {
            UNKNOWN => None,
            free => Some(free),
        }
    }

    /// Whether the last sample was below the watermark.
    pub fn is_low(&self) -> bool {
        self.low.load(Ordering::Acquire)
    }

    /// `Err(InsufficientStorage)` while the free space is below the
    /// watermark: operations that add work call this before they write.
    pub fn check(&self) -> Result<(), EngineError> {
        if !self.is_low() {
            return Ok(());
        }
        Err(EngineError::InsufficientStorage {
            free_bytes: self.free_bytes().unwrap_or(0),
            min_free_bytes: self.min_free,
        })
    }

    /// Why new work is refused, for `/readyz`; `None` while it is not.
    pub fn degraded_reason(&self) -> Option<String> {
        self.check().err().map(|e| e.to_string())
    }

    /// Samples the free space now (a `statvfs` call).
    pub fn sample(&self) {
        match available_bytes(&self.dir) {
            Ok(free) => {
                if self.failing.swap(false, Ordering::AcqRel) {
                    tracing::info!(dir = %self.dir.display(), "reading the free disk space works again");
                }
                self.record(Some(free));
            }
            Err(e) => {
                if !self.failing.swap(true, Ordering::AcqRel) {
                    tracing::warn!(dir = %self.dir.display(), error = %e,
                        "reading the free disk space failed; --min-free-disk is not enforced until it works");
                }
                self.record(None);
            }
        }
    }

    /// Records a sample (`None`: unknown) and logs when the state changes.
    pub fn record(&self, free: Option<u64>) {
        self.free.store(free.unwrap_or(UNKNOWN), Ordering::Release);
        let low = self.min_free > 0 && free.is_some_and(|free| free < self.min_free);
        let was_low = self.low.swap(low, Ordering::AcqRel);
        match (was_low, low) {
            (false, true) => tracing::warn!(
                free = %human_bytes(free.unwrap_or(0)),
                min_free = %human_bytes(self.min_free),
                dir = %self.dir.display(),
                "free disk space is below --min-free-disk: starting runs, sending signals and \
                 triggering or firing schedules is refused until space is freed (finishing, \
                 cancelling and deleting runs goes on)"
            ),
            (true, false) => tracing::info!(
                free = free.map(human_bytes).unwrap_or_else(|| "unknown".to_owned()),
                min_free = %human_bytes(self.min_free),
                "free disk space is above --min-free-disk again: accepting new work"
            ),
            _ => {}
        }
    }

    /// Samples now, then every [`SAMPLE_INTERVAL`] until `stop` becomes
    /// `true` (the `statvfs` calls run on the blocking pool).
    pub fn spawn_monitor(self: &Arc<Self>, mut stop: watch::Receiver<bool>) -> JoinHandle<()> {
        let watermark = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(SAMPLE_INTERVAL);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = ticks.tick() => {}
                    _ = stop.wait_for(|stopped| *stopped) => return,
                }
                let w = Arc::clone(&watermark);
                if tokio::task::spawn_blocking(move || w.sample())
                    .await
                    .is_err()
                {
                    return;
                }
            }
        })
    }
}

/// Bytes available to unprivileged users on the file system holding `path`.
#[cfg(unix)]
#[expect(unsafe_code, reason = "statvfs has no safe std wrapper")]
pub fn available_bytes(path: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt as _;

    let path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))?;
    // SAFETY: an all-zero `statvfs` is a valid value of this plain C struct.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `path` is a NUL-terminated string and `stat` a valid
    // `statvfs` that the call only writes to.
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[allow(clippy::useless_conversion)] // The field types differ by platform.
    let (blocks, size) = (u64::from(stat.f_bavail), u64::from(stat.f_frsize));
    Ok(blocks.saturating_mul(size))
}

#[cfg(not(unix))]
pub fn available_bytes(_path: &Path) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "free disk space is only known on Unix",
    ))
}

/// `268435456` → `256.0 MiB`.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Parses a size such as `256MiB`, `1G`, `512K` or `1048576` (bytes).
/// `K`, `M`, `G` and `T`, with or without `iB`, are powers of 1024 (as in
/// systemd); `0` is zero.
pub fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (digits, unit) = s.split_at(split);
    let invalid = || {
        format!(
            "invalid size {s:?}: expected bytes or a number with K, M, G or T (KiB, MiB, GiB, \
             TiB; powers of 1024), e.g. 256M"
        )
    };
    if digits.is_empty() {
        return Err(invalid());
    }
    let n: u64 = digits.parse().map_err(|_| invalid())?;
    let shift = match unit.trim_start() {
        "" | "B" => 0,
        "K" | "KiB" => 10,
        "M" | "MiB" => 20,
        "G" | "GiB" => 30,
        "T" | "TiB" => 40,
        _ => return Err(invalid()),
    };
    n.checked_mul(1u64 << shift)
        .ok_or_else(|| format!("size {s:?} is too large"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ErrorCode;

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn below_the_watermark_new_work_is_refused() {
        let w = DiskWatermark::new(Path::new("/var/lib/chibitempo/db.sqlite"), 256 * MIB);
        // Nothing is refused before the first sample.
        assert!(!w.is_low());
        assert!(w.check().is_ok());
        assert_eq!(w.free_bytes(), None);

        w.record(Some(300 * MIB));
        assert!(w.check().is_ok());
        assert_eq!(w.free_bytes(), Some(300 * MIB));
        assert_eq!(w.degraded_reason(), None);

        w.record(Some(100 * MIB));
        assert!(w.is_low());
        let err = w.check().expect_err("low");
        assert_eq!(err.code(), ErrorCode::InsufficientStorage);
        let reason = w.degraded_reason().expect("reason");
        assert!(reason.contains("100.0 MiB"), "{reason}");
        assert!(reason.contains("256.0 MiB"), "{reason}");

        // An unknown free space never refuses anything.
        w.record(None);
        assert!(!w.is_low());
        assert_eq!(w.free_bytes(), None);

        w.record(Some(100 * MIB));
        w.record(Some(256 * MIB));
        assert!(!w.is_low(), "exactly the watermark is enough");
    }

    #[test]
    fn a_zero_watermark_disables_the_check_but_not_the_sampling() {
        let w = DiskWatermark::new(Path::new("db.sqlite"), 0);
        w.record(Some(0));
        assert!(!w.is_low());
        assert!(w.check().is_ok());
        assert_eq!(w.free_bytes(), Some(0));
    }

    #[test]
    fn samples_the_file_system_of_the_database() {
        let dir = tempfile::tempdir().expect("tempdir");
        let free = available_bytes(dir.path()).expect("statvfs");
        assert!(free > 0);
        // A watermark far above any disk is always low; one byte never is.
        let w = DiskWatermark::new(&dir.path().join("test.db"), 1 << 62);
        w.sample();
        assert!(w.is_low());
        assert!(w.free_bytes().is_some());
        let w = DiskWatermark::new(&dir.path().join("test.db"), 1);
        w.sample();
        assert!(!w.is_low());
        // A relative database path is on the file system of the working
        // directory.
        let w = DiskWatermark::new(Path::new("chibitempo.db"), 1);
        w.sample();
        assert!(w.free_bytes().is_some());
        // A failing sample is unknown (and refuses nothing).
        let w = DiskWatermark::new(&dir.path().join("missing").join("test.db"), 1 << 62);
        w.sample();
        assert_eq!(w.free_bytes(), None);
        assert!(!w.is_low());
    }

    #[tokio::test]
    async fn the_monitor_samples_until_stopped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let w = Arc::new(DiskWatermark::new(&dir.path().join("test.db"), 1 << 62));
        let (stop, stopped) = watch::channel(false);
        let task = w.spawn_monitor(stopped);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while w.free_bytes().is_none() {
            assert!(tokio::time::Instant::now() < deadline, "no sample");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(w.is_low());
        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("stopped")
            .expect("join");
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("0"), Ok(0));
        assert_eq!(parse_size("1048576"), Ok(MIB));
        assert_eq!(parse_size("256M"), Ok(256 * MIB));
        assert_eq!(parse_size("256MiB"), Ok(256 * MIB));
        assert_eq!(parse_size("1 GiB"), Ok(1024 * MIB));
        assert_eq!(parse_size("512K"), Ok(MIB / 2));
        assert_eq!(parse_size("2T"), Ok(2 << 40));
        assert_eq!(parse_size("10B"), Ok(10));
        for bad in ["", "M", "1.5G", "256MB", "-1", "1Q", "99999999999999999999"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
        assert!(parse_size("99999999T").is_err());
        assert_eq!(human_bytes(10), "10 B");
        assert_eq!(human_bytes(256 * MIB), "256.0 MiB");
        assert_eq!(human_bytes(1536 * MIB), "1.5 GiB");
    }
}
