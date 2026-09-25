//! Schema migrations, tracked with `PRAGMA user_version`.
//!
//! Every entry of [`MIGRATIONS`] is applied exactly once, in order, inside a
//! transaction together with the `user_version` bump. Never edit a released
//! migration; append a new one instead.

use anyhow::Context as _;
use rusqlite::Connection;

/// Ordered migration scripts. `MIGRATIONS[i]` upgrades version `i` to `i + 1`.
const MIGRATIONS: &[&str] = &[
    // 1: initial schema (docs/DESIGN.md §2).
    r#"
CREATE TABLE runs (
  id               TEXT PRIMARY KEY,
  workflow         TEXT NOT NULL,
  queue            TEXT NOT NULL,
  status           TEXT NOT NULL,
  input            TEXT,
  output           TEXT,
  error            TEXT,
  metadata         TEXT,
  idempotency_key  TEXT,
  parent_run_id    TEXT,
  parent_step_key  TEXT,
  schedule_id      TEXT,
  attempt          INTEGER NOT NULL DEFAULT 0,
  wake_at          INTEGER,
  wake_pending     INTEGER NOT NULL DEFAULT 0,
  timeout_ms       INTEGER,
  deadline_at      INTEGER,
  lease_id         TEXT,
  lease_ms         INTEGER,
  lease_expires_at INTEGER,
  worker_id        TEXT,
  created_at       INTEGER NOT NULL,
  updated_at       INTEGER NOT NULL,
  started_at       INTEGER,
  completed_at     INTEGER
) STRICT;
CREATE UNIQUE INDEX runs_idempotency ON runs(idempotency_key) WHERE idempotency_key IS NOT NULL;
-- Exactly the claimable runs. (queue, workflow) prefix: one range scan per
-- polled workflow, covering (no table access) and already in claim order.
CREATE INDEX runs_ready    ON runs(queue, workflow, wake_at, id) WHERE wake_at IS NOT NULL;
CREATE INDEX runs_lease    ON runs(lease_expires_at)       WHERE status = 'running';
CREATE INDEX runs_deadline ON runs(deadline_at)            WHERE deadline_at IS NOT NULL;
CREATE INDEX runs_status   ON runs(status, id);
-- Trailing status makes per-workflow statistics an index-only scan.
CREATE INDEX runs_workflow ON runs(workflow, id, status);
CREATE INDEX runs_parent   ON runs(parent_run_id, id)      WHERE parent_run_id IS NOT NULL;
CREATE INDEX runs_schedule ON runs(schedule_id, id)        WHERE schedule_id IS NOT NULL;
CREATE INDEX runs_finished ON runs(completed_at)           WHERE completed_at IS NOT NULL;

CREATE TABLE steps (
  id            INTEGER PRIMARY KEY,
  run_id        TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  key           TEXT NOT NULL,
  kind          TEXT NOT NULL,
  status        TEXT NOT NULL,
  attempts      INTEGER NOT NULL DEFAULT 0,
  output        TEXT,
  error         TEXT,
  wake_at       INTEGER,
  signal        TEXT,
  child_run_id  TEXT,
  created_at    INTEGER NOT NULL,
  updated_at    INTEGER NOT NULL,
  completed_at  INTEGER,
  UNIQUE (run_id, key)
) STRICT;

CREATE TABLE signals (
  id               INTEGER PRIMARY KEY,
  run_id           TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  name             TEXT NOT NULL,
  payload          TEXT,
  idempotency_key  TEXT,
  consumed_by_step TEXT,
  created_at       INTEGER NOT NULL,
  consumed_at      INTEGER
) STRICT;
CREATE INDEX signals_buffered ON signals(run_id, name, id) WHERE consumed_by_step IS NULL;
CREATE UNIQUE INDEX signals_idempotency ON signals(run_id, idempotency_key) WHERE idempotency_key IS NOT NULL;
-- Needed by ON DELETE CASCADE (the indexes above are partial).
CREATE INDEX signals_run ON signals(run_id);

CREATE TABLE events (
  id        INTEGER PRIMARY KEY,
  run_id    TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  type      TEXT NOT NULL,
  step_key  TEXT,
  data      TEXT,
  at        INTEGER NOT NULL
) STRICT;
CREATE INDEX events_run ON events(run_id, id);

CREATE TABLE schedules (
  id                 TEXT PRIMARY KEY,
  cron               TEXT NOT NULL,
  timezone           TEXT NOT NULL,
  workflow           TEXT NOT NULL,
  queue              TEXT NOT NULL,
  input              TEXT,
  timeout_ms         INTEGER,
  metadata           TEXT,
  overlap_policy     TEXT NOT NULL,
  catchup_window_ms  INTEGER NOT NULL,
  paused             INTEGER NOT NULL DEFAULT 0,
  next_fire_at       INTEGER,
  last_fire_at       INTEGER,
  last_run_id        TEXT,
  created_at         INTEGER NOT NULL,
  updated_at         INTEGER NOT NULL
) STRICT;
CREATE INDEX schedules_due ON schedules(next_fire_at) WHERE next_fire_at IS NOT NULL;
"#,
    // 2: listing runs by queue walks that queue only instead of every run.
    r#"
CREATE INDEX runs_queue ON runs(queue, id);
"#,
    // 3: the unfinished runs of each schedule, for `overlap_policy = skip`
    // (tiny: finished runs leave the index).
    r#"
CREATE INDEX runs_schedule_active ON runs(schedule_id, status)
  WHERE schedule_id IS NOT NULL AND status IN ('pending', 'running', 'suspended');
"#,
];

/// Schema version of a fully migrated database.
pub const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

/// Applies all pending migrations. Idempotent; fails if the database was
/// created by a newer version of chibitempo.
pub fn migrate(conn: &Connection) -> anyhow::Result<()> {
    let current: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    anyhow::ensure!(
        current <= SCHEMA_VERSION,
        "database schema version {current} is newer than this binary supports ({SCHEMA_VERSION})"
    );
    for (index, sql) in MIGRATIONS.iter().enumerate().skip(current.max(0) as usize) {
        let version = index as i64 + 1;
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(sql)
            .with_context(|| format!("applying migration {version}"))?;
        tx.pragma_update(None, "user_version", version)?;
        tx.commit()?;
        tracing::info!(version, "applied database migration");
    }
    Ok(())
}
