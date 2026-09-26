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
    // 4: run inputs move out of the hot `runs` row. SQLite rewrites a whole
    // record (overflow pages included) whenever its size changes, which every
    // claim and suspend does; with the input inline, each wait / resume cycle
    // wrote the complete input to the WAL twice.
    r#"
CREATE TABLE run_inputs (
  run_id TEXT PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE,
  input  TEXT NOT NULL
) STRICT;
INSERT INTO run_inputs (run_id, input) SELECT id, input FROM runs WHERE input IS NOT NULL;
ALTER TABLE runs DROP COLUMN input;
"#,
    // 5: run counts per workflow and status, maintained by triggers in the
    // same transaction as every status change, so statistics and gauges do
    // not scan every retained run.
    r#"
CREATE TABLE run_counts (
  workflow TEXT NOT NULL,
  status   TEXT NOT NULL,
  n        INTEGER NOT NULL,
  PRIMARY KEY (workflow, status)
) STRICT, WITHOUT ROWID;
INSERT INTO run_counts (workflow, status, n)
  SELECT workflow, status, COUNT(*) FROM runs GROUP BY workflow, status;
CREATE TRIGGER run_counts_insert AFTER INSERT ON runs BEGIN
  INSERT INTO run_counts (workflow, status, n) VALUES (NEW.workflow, NEW.status, 1)
    ON CONFLICT (workflow, status) DO UPDATE SET n = n + 1;
END;
CREATE TRIGGER run_counts_update AFTER UPDATE OF status ON runs
  WHEN OLD.status IS NOT NEW.status BEGIN
  UPDATE run_counts SET n = n - 1 WHERE workflow = OLD.workflow AND status = OLD.status;
  INSERT INTO run_counts (workflow, status, n) VALUES (NEW.workflow, NEW.status, 1)
    ON CONFLICT (workflow, status) DO UPDATE SET n = n + 1;
END;
CREATE TRIGGER run_counts_delete AFTER DELETE ON runs BEGIN
  UPDATE run_counts SET n = n - 1 WHERE workflow = OLD.workflow AND status = OLD.status;
END;
"#,
    // 6: the size of each run's step history (what a claim loads and sends
    // to the worker), maintained by triggers: 256 bytes per step plus its
    // key, output and error. `retry_run` recomputes it after deleting steps.
    r#"
ALTER TABLE runs ADD COLUMN history_bytes INTEGER NOT NULL DEFAULT 0;
UPDATE runs SET history_bytes = (
  SELECT SUM(256 + octet_length(key) + COALESCE(octet_length(output), 0)
             + COALESCE(octet_length(error), 0))
  FROM steps WHERE run_id = runs.id)
WHERE id IN (SELECT run_id FROM steps);
CREATE TRIGGER steps_history_insert AFTER INSERT ON steps BEGIN
  UPDATE runs SET history_bytes = history_bytes + 256 + octet_length(NEW.key)
    + COALESCE(octet_length(NEW.output), 0) + COALESCE(octet_length(NEW.error), 0)
  WHERE id = NEW.run_id;
END;
CREATE TRIGGER steps_history_update AFTER UPDATE OF output, error ON steps BEGIN
  UPDATE runs SET history_bytes = history_bytes
    - COALESCE(octet_length(OLD.output), 0) - COALESCE(octet_length(OLD.error), 0)
    + COALESCE(octet_length(NEW.output), 0) + COALESCE(octet_length(NEW.error), 0)
  WHERE id = NEW.run_id;
END;
"#,
    // 7: the order in which each run's steps were resolved (`steps.seq`,
    // 1, 2, 3, … per run; NULL while a step is open) and the per-run counter
    // it is drawn from. Unlike `completed_at` it does not depend on the
    // server clock. Existing resolved steps are numbered in
    // `(completed_at, id)` order.
    r#"
ALTER TABLE runs ADD COLUMN step_seq INTEGER NOT NULL DEFAULT 0;
ALTER TABLE steps ADD COLUMN seq INTEGER;
UPDATE steps SET seq = r.n FROM (
  SELECT id, row_number() OVER (PARTITION BY run_id ORDER BY completed_at, id) AS n
  FROM steps WHERE status IN ('completed', 'failed', 'timed_out')) AS r
WHERE steps.id = r.id;
UPDATE runs SET step_seq = (SELECT COUNT(seq) FROM steps WHERE run_id = runs.id)
WHERE id IN (SELECT run_id FROM steps WHERE seq IS NOT NULL);
"#,
    // 8: the steps a run resolved after a given `seq`, in `seq` order
    // (`list_steps` with `after_seq`: incremental reads by workers and the
    // dashboard), as a range scan instead of a pass over every step of the
    // run (whose `seq`, the last column, sits behind any large output).
    r#"
CREATE INDEX steps_seq ON steps(run_id, seq) WHERE seq IS NOT NULL;
"#,
    // 9: run outputs move out of `runs`, as the inputs did in 4. Reading any
    // column stored after a large value walks that value's overflow pages,
    // and `output` came before every column but the first four: each run
    // summary (`list_runs`, `getRunSummary`) of a run with a 4 MiB output
    // read about 1000 pages it did not return.
    r#"
CREATE TABLE run_outputs (
  run_id TEXT PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE,
  output TEXT NOT NULL
) STRICT;
INSERT INTO run_outputs (run_id, output) SELECT id, output FROM runs WHERE output IS NOT NULL;
ALTER TABLE runs DROP COLUMN output;
"#,
    // 10: why a schedule was paused (`pause_schedule` with a reason); NULL
    // while it is active.
    r#"
ALTER TABLE schedules ADD COLUMN paused_reason TEXT;
"#,
    // 11: consecutive lease expiries of each run without progress in
    // between (a worker that dies while it holds the run, again and again):
    // counted by lease expiry, reset by every lease-authenticated call that
    // records progress. It delays the next claim and, at
    // `--max-lease-expiries`, fails the run (docs/DESIGN.md §4.3).
    r#"
ALTER TABLE runs ADD COLUMN lease_expiries INTEGER NOT NULL DEFAULT 0;
"#,
    // 12: descendant cascades too large for one write job: the root whose
    // remaining non-terminal descendants the timer loop still has to
    // cancel, in bounded jobs (docs/DESIGN.md §4.3). A crash leaves the row,
    // so the cancellation continues after a restart.
    r#"
CREATE TABLE cascade_pending (
  root_id    TEXT PRIMARY KEY,
  reason     TEXT NOT NULL,
  created_at INTEGER NOT NULL
) STRICT;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Data written by schema version 3 survives the upgrade, with the
    /// derived tables (`run_inputs`, `run_counts`, `history_bytes`) filled in.
    #[test]
    fn upgrading_from_version_3_backfills_derived_state() {
        let conn = Connection::open_in_memory().expect("open");
        conn.pragma_update(None, "foreign_keys", "ON").expect("fk");
        for sql in &MIGRATIONS[..3] {
            conn.execute_batch(sql).expect("old migration");
        }
        conn.pragma_update(None, "user_version", 3)
            .expect("version");
        conn.execute_batch(
            "INSERT INTO runs (id, workflow, queue, status, input, created_at, updated_at) VALUES \
               ('r1', 'a', 'default', 'pending', '{\"n\":1}', 0, 0), \
               ('r2', 'a', 'default', 'completed', NULL, 0, 0), \
               ('r3', 'b', 'default', 'completed', '[1,2]', 0, 0); \
             INSERT INTO steps (run_id, key, kind, status, output, error, created_at, updated_at) \
               VALUES ('r1', 'k1', 'run', 'completed', '\"abc\"', NULL, 0, 0), \
                      ('r1', 'k22', 'run', 'failed', NULL, '{\"name\":\"E\"}', 0, 0);",
        )
        .expect("seed");

        migrate(&conn).expect("migrate");

        let inputs: Vec<(String, String)> = conn
            .prepare("SELECT run_id, input FROM run_inputs ORDER BY run_id")
            .and_then(|mut s| {
                s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()
            })
            .expect("inputs");
        assert_eq!(
            inputs,
            [
                ("r1".to_owned(), "{\"n\":1}".to_owned()),
                ("r3".to_owned(), "[1,2]".to_owned())
            ]
        );
        let has_input_column: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM pragma_table_info('runs') WHERE name = 'input'",
                [],
                |r| r.get(0),
            )
            .expect("table info");
        assert!(!has_input_column);
        let counts: Vec<(String, String, i64)> = conn
            .prepare("SELECT workflow, status, n FROM run_counts ORDER BY 1, 2")
            .and_then(|mut s| {
                s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<rusqlite::Result<_>>()
            })
            .expect("counts");
        assert_eq!(
            counts,
            [
                ("a".to_owned(), "completed".to_owned(), 1),
                ("a".to_owned(), "pending".to_owned(), 1),
                ("b".to_owned(), "completed".to_owned(), 1)
            ]
        );
        let history: i64 = conn
            .query_row("SELECT history_bytes FROM runs WHERE id = 'r1'", [], |r| {
                r.get(0)
            })
            .expect("history");
        assert_eq!(history, (256 + 2 + 5) + (256 + 3 + 12));
        // Deleting a run cascades to its input.
        conn.execute("DELETE FROM runs WHERE id = 'r3'", [])
            .expect("delete");
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM run_inputs", [], |r| r.get(0))
            .expect("count");
        assert_eq!(left, 1);
    }

    /// Upgrading from version 8 moves every stored output into
    /// `run_outputs`: no large value is left in `runs` ahead of the summary
    /// columns.
    #[test]
    fn upgrading_from_version_8_moves_outputs_out_of_runs() {
        let conn = Connection::open_in_memory().expect("open");
        conn.pragma_update(None, "foreign_keys", "ON").expect("fk");
        for sql in &MIGRATIONS[..8] {
            conn.execute_batch(sql).expect("old migration");
        }
        conn.pragma_update(None, "user_version", 8)
            .expect("version");
        conn.execute_batch(
            r#"INSERT INTO runs (id, workflow, queue, status, output, error, created_at,
                 updated_at, completed_at) VALUES
                 ('r1', 'a', 'default', 'completed', '{"n":1}', NULL, 0, 0, 7),
                 ('r2', 'a', 'default', 'failed', NULL, '{"name":"E","message":"m"}', 0, 0, 8),
                 ('r3', 'a', 'default', 'pending', NULL, NULL, 0, 0, NULL);"#,
        )
        .expect("seed");

        migrate(&conn).expect("migrate");

        let outputs: Vec<(String, String)> = conn
            .prepare("SELECT run_id, output FROM run_outputs ORDER BY run_id")
            .and_then(|mut s| {
                s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()
            })
            .expect("outputs");
        assert_eq!(outputs, [("r1".to_owned(), r#"{"n":1}"#.to_owned())]);
        let has_output_column: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM pragma_table_info('runs') WHERE name = 'output'",
                [],
                |r| r.get(0),
            )
            .expect("table info");
        assert!(!has_output_column);
        let completed_at: i64 = conn
            .query_row("SELECT completed_at FROM runs WHERE id = 'r1'", [], |r| {
                r.get(0)
            })
            .expect("row");
        assert_eq!(completed_at, 7);
        // Deleting a run cascades to its output.
        conn.execute("DELETE FROM runs WHERE id = 'r1'", [])
            .expect("delete");
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM run_outputs", [], |r| r.get(0))
            .expect("count");
        assert_eq!(left, 0);
    }

    /// Upgrading from version 6 numbers the resolved steps of every run in
    /// `(completed_at, id)` order and sets each run's counter to match.
    #[test]
    fn upgrading_from_version_6_numbers_resolved_steps() {
        let conn = Connection::open_in_memory().expect("open");
        conn.pragma_update(None, "foreign_keys", "ON").expect("fk");
        for sql in &MIGRATIONS[..6] {
            conn.execute_batch(sql).expect("old migration");
        }
        conn.pragma_update(None, "user_version", 6)
            .expect("version");
        conn.execute_batch(
            r#"INSERT INTO runs (id, workflow, queue, status, created_at, updated_at) VALUES
                 ('r1', 'a', 'default', 'suspended', 0, 0),
                 ('r2', 'a', 'default', 'completed', 0, 0),
                 ('r3', 'a', 'default', 'pending', 0, 0);
               INSERT INTO steps (id, run_id, key, kind, status, error, wake_at, signal,
                 created_at, updated_at, completed_at) VALUES
                 (1, 'r1', 'late', 'run', 'completed', NULL, NULL, NULL, 0, 0, 300),
                 (2, 'r1', 'open', 'run', 'retrying', '{"name":"E","message":"m"}', 900, NULL, 0, 0, NULL),
                 (3, 'r1', 'early', 'run', 'failed', '{"name":"E","message":"m"}', NULL, NULL, 0, 0, 100),
                 (4, 'r1', 'tie-b', 'signal', 'timed_out', NULL, 50, 'go', 0, 0, 200),
                 (5, 'r1', 'tie-a', 'sleep', 'completed', NULL, 50, NULL, 0, 0, 200),
                 (6, 'r2', 'only', 'run', 'completed', NULL, NULL, NULL, 0, 0, 5),
                 (7, 'r3', 'waiting', 'signal', 'waiting', NULL, NULL, 'go', 0, 0, NULL);"#,
        )
        .expect("seed");

        migrate(&conn).expect("migrate");

        let seqs: Vec<(String, String, Option<i64>)> = conn
            .prepare("SELECT run_id, key, seq FROM steps ORDER BY id")
            .and_then(|mut s| {
                s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<rusqlite::Result<_>>()
            })
            .expect("steps");
        let expected = [
            ("r1", "late", Some(4)),
            ("r1", "open", None),
            ("r1", "early", Some(1)),
            ("r1", "tie-b", Some(2)),
            ("r1", "tie-a", Some(3)),
            ("r2", "only", Some(1)),
            ("r3", "waiting", None),
        ]
        .map(|(r, k, s)| (r.to_owned(), k.to_owned(), s));
        assert_eq!(seqs, expected);
        let counters: Vec<(String, i64)> = conn
            .prepare("SELECT id, step_seq FROM runs ORDER BY id")
            .and_then(|mut s| {
                s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()
            })
            .expect("runs");
        assert_eq!(
            counters,
            [
                ("r1".to_owned(), 4),
                ("r2".to_owned(), 1),
                ("r3".to_owned(), 0)
            ]
        );
    }

    /// Schedules paused before version 10 stay paused, without a reason.
    #[test]
    fn upgrading_from_version_9_adds_pause_reasons() {
        let conn = Connection::open_in_memory().expect("open");
        for sql in &MIGRATIONS[..9] {
            conn.execute_batch(sql).expect("old migration");
        }
        conn.pragma_update(None, "user_version", 9)
            .expect("version");
        conn.execute_batch(
            "INSERT INTO schedules (id, cron, timezone, workflow, queue, overlap_policy, \
               catchup_window_ms, paused, created_at, updated_at) VALUES \
               ('s', '@daily', 'UTC', 'w', 'default', 'skip', 0, 1, 0, 0);",
        )
        .expect("seed");

        migrate(&conn).expect("migrate");

        let row: (bool, Option<String>) = conn
            .query_row(
                "SELECT paused, paused_reason FROM schedules WHERE id = 's'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("schedule");
        assert_eq!(row, (true, None));
    }

    /// Runs from before version 11 start without lease expiries, and the
    /// pending cascades of version 12 start empty.
    #[test]
    fn upgrading_from_version_10_adds_lease_expiries_and_cascades() {
        let conn = Connection::open_in_memory().expect("open");
        for sql in &MIGRATIONS[..10] {
            conn.execute_batch(sql).expect("old migration");
        }
        conn.pragma_update(None, "user_version", 10)
            .expect("version");
        conn.execute_batch(
            "INSERT INTO runs (id, workflow, queue, status, lease_id, lease_ms, \
               lease_expires_at, worker_id, created_at, updated_at) VALUES \
               ('r1', 'a', 'default', 'running', 'l', 1000, 5, 'w', 0, 0);",
        )
        .expect("seed");

        migrate(&conn).expect("migrate");

        let expiries: i64 = conn
            .query_row("SELECT lease_expiries FROM runs WHERE id = 'r1'", [], |r| {
                r.get(0)
            })
            .expect("run");
        assert_eq!(expiries, 0);
        let pending: i64 = conn
            .query_row("SELECT COUNT(*) FROM cascade_pending", [], |r| r.get(0))
            .expect("cascades");
        assert_eq!(pending, 0);
    }
}
