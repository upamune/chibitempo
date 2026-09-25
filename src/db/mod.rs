//! SQLite access layer.
//!
//! * [`open_write_connection`] / [`open_read_connection`] apply the pragmas
//!   from `docs/DESIGN.md` §1; the write connection also runs the schema
//!   [migrations](migrations).
//! * [`Writer`] owns the only read-write connection on a dedicated OS thread
//!   and executes write jobs with group commit.
//! * [`ReadPool`] serves read-only queries from a small pool of connections on
//!   tokio's blocking thread pool.

mod migrations;
mod pool;
mod writer;

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use rusqlite::{Connection, OpenFlags};

use crate::engine::{EngineConfig, SyncMode};

pub use migrations::{SCHEMA_VERSION, migrate};
pub use pool::ReadPool;
pub use writer::Writer;

/// How long a connection waits for a lock held by another connection (for
/// example an external `backup` process) before failing with `SQLITE_BUSY`.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Prepared statement cache capacity per connection. Large enough for every
/// distinct statement the engine issues on a hot path.
const STATEMENT_CACHE_CAPACITY: usize = 64;

/// Upper bound of the WAL file size after a checkpoint (64 MiB).
const JOURNAL_SIZE_LIMIT: i64 = 64 * 1024 * 1024;

/// Pages written to the WAL before an automatic checkpoint.
const WAL_AUTOCHECKPOINT_PAGES: i64 = 1000;

/// Takes the advisory lock that marks `db_path` as in use by a serving
/// process, creating the file (and its directory) if needed. The lock is an
/// `flock` on the database file itself, independent of SQLite's own (POSIX
/// record) locks, and is held as long as the returned file stays open. A
/// second server, and `chibitempo restore`, refuse to touch a locked
/// database. File systems without `flock` support only get a warning.
pub fn lock_database(db_path: &Path) -> anyhow::Result<std::fs::File> {
    if let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating directory {}", parent.display()))?;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(db_path)
        .with_context(|| format!("opening {}", db_path.display()))?;
    lock_file(file, db_path)
}

/// Takes the lock of [`lock_database`] on an opened database file.
pub fn lock_file(file: std::fs::File, db_path: &Path) -> anyhow::Result<std::fs::File> {
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
            "database {} is in use by another chibitempo process",
            db_path.display()
        ),
        Err(std::fs::TryLockError::Error(e)) => {
            tracing::warn!(error = %e, db = %db_path.display(), "could not lock the database file");
        }
    }
    Ok(file)
}

/// Path of the write-ahead log belonging to `db_path`.
pub fn wal_path(db_path: &Path) -> PathBuf {
    let mut name = db_path.as_os_str().to_owned();
    name.push("-wal");
    PathBuf::from(name)
}

/// Opens the read-write connection: creates the file (and parent directories)
/// if needed, applies the pragmas and migrates the schema.
pub fn open_write_connection(config: &EngineConfig) -> anyhow::Result<Connection> {
    if let Some(parent) = config
        .db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating directory {}", parent.display()))?;
    }
    let conn = Connection::open_with_flags(
        &config.db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    // Must precede the creation of any table to take effect on a new database.
    conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
    let mode: String =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    anyhow::ensure!(
        mode.eq_ignore_ascii_case("wal"),
        "could not enable WAL mode (journal_mode is {mode})"
    );
    let synchronous = match config.synchronous {
        SyncMode::Full => "FULL",
        SyncMode::Normal => "NORMAL",
    };
    conn.pragma_update(None, "synchronous", synchronous)?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "journal_size_limit", JOURNAL_SIZE_LIMIT)?;
    conn.pragma_update(None, "wal_autocheckpoint", WAL_AUTOCHECKPOINT_PAGES)?;
    apply_common_pragmas(&conn, config)?;
    migrate(&conn).context("migrating the database schema")?;
    Ok(conn)
}

/// Opens a read-only (`query_only`) connection to an existing database.
pub fn open_read_connection(config: &EngineConfig) -> anyhow::Result<Connection> {
    let conn = Connection::open_with_flags(
        &config.db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "query_only", "ON")?;
    apply_common_pragmas(&conn, config)?;
    Ok(conn)
}

fn apply_common_pragmas(conn: &Connection, config: &EngineConfig) -> rusqlite::Result<()> {
    conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "cache_size", -i64::from(config.cache_size_kib))?;
    conn.pragma_update(
        None,
        "mmap_size",
        i64::try_from(config.mmap_size_bytes).unwrap_or(i64::MAX),
    )?;
    Ok(())
}

/// Runs a statement that may return rows (such as `PRAGMA optimize` or
/// `PRAGMA incremental_vacuum`) to completion. Some pragmas do their work one
/// row at a time, so stepping only once would stop them early.
pub fn run_to_completion(conn: &Connection, sql: &str) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare_cached(sql)?;
    let mut rows = stmt.query([])?;
    while rows.next()?.is_some() {}
    Ok(())
}
