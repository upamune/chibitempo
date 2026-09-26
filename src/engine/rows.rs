//! Column lists and row → wire type conversions.
//!
//! Payload columns hold JSON text exactly as received; they are turned into
//! [`RawValue`]s without building a `serde_json::Value` tree.

use chrono::{DateTime, Utc};
use rusqlite::Row;
use rusqlite::types::Type;
use serde_json::value::RawValue;

use crate::model::*;

/// Columns of [`RunSummary`], in the order read by [`run_summary`].
macro_rules! summary_cols {
    () => {
        "id, workflow, queue, status, attempt, idempotency_key, parent_run_id, \
         parent_step_key, schedule_id, metadata, error, wake_at, timeout_ms, deadline_at, \
         worker_id, lease_expires_at, created_at, updated_at, started_at, completed_at, \
         lease_expiries"
    };
}

/// Columns of [`Run`], in the order read by [`run`]. Select them
/// [`FROM run_from!()`](run_from). `RETURNING` clauses, which cannot join,
/// return [`summary_cols!`] and map them with [`run_without_payloads`].
macro_rules! run_cols {
    () => {
        concat!(summary_cols!(), ", output, input")
    };
}

/// `runs` with their outputs and inputs, which live in `run_outputs` and
/// `run_inputs`: the hot `runs` rows stay small, and no summary column is
/// stored behind a large value (reading it would walk that value's overflow
/// pages).
macro_rules! run_from {
    () => {
        "runs LEFT JOIN run_outputs ON run_outputs.run_id = runs.id \
         LEFT JOIN run_inputs ON run_inputs.run_id = runs.id"
    };
}

/// Columns of [`Step`], in the order read by [`step`].
macro_rules! step_cols {
    () => {
        "key, kind, status, attempts, output, error, wake_at, signal, child_run_id, \
         created_at, updated_at, completed_at, seq"
    };
}

/// Columns of [`RunEvent`], in the order read by [`event`].
macro_rules! event_cols {
    () => {
        "id, run_id, type, step_key, data, at"
    };
}

/// Columns of [`Schedule`], in the order read by [`schedule`].
macro_rules! schedule_cols {
    () => {
        "id, cron, timezone, workflow, queue, input, timeout_ms, metadata, overlap_policy, \
         catchup_window_ms, paused, next_fire_at, last_fire_at, last_run_id, created_at, updated_at, \
         paused_reason"
    };
}

/// Bytes a step adds to its run's `history_bytes`: a fixed overhead (the
/// step's other fields and their JSON encoding) plus its key, output and
/// error. Must match the triggers of migration 6.
macro_rules! step_size_sql {
    () => {
        "256 + octet_length(key) + COALESCE(octet_length(output), 0) \
         + COALESCE(octet_length(error), 0)"
    };
}

/// The fixed part of [`step_size_sql!`].
pub(crate) const STEP_OVERHEAD_BYTES: i64 = 256;

pub(crate) use {
    event_cols, run_cols, run_from, schedule_cols, step_cols, step_size_sql, summary_cols,
};

fn conversion_error(
    idx: usize,
    err: impl Into<Box<dyn std::error::Error + Send + Sync>>,
) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(idx, Type::Text, err.into())
}

/// Converts epoch milliseconds to a timestamp.
pub(crate) fn timestamp(ms: i64) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp_millis(ms)
}

fn ts(row: &Row<'_>, idx: usize) -> rusqlite::Result<DateTime<Utc>> {
    let ms: i64 = row.get(idx)?;
    timestamp(ms).ok_or_else(|| conversion_error(idx, format!("timestamp {ms} out of range")))
}

fn ts_opt(row: &Row<'_>, idx: usize) -> rusqlite::Result<Option<DateTime<Utc>>> {
    row.get::<_, Option<i64>>(idx)?
        .map(|ms| {
            timestamp(ms)
                .ok_or_else(|| conversion_error(idx, format!("timestamp {ms} out of range")))
        })
        .transpose()
}

/// Reads a JSON text column as an opaque [`RawValue`].
fn json(row: &Row<'_>, idx: usize) -> rusqlite::Result<Option<JsonValue>> {
    row.get::<_, Option<String>>(idx)?
        .map(|s| RawValue::from_string(s).map_err(|e| conversion_error(idx, e)))
        .transpose()
}

fn error_info(row: &Row<'_>, idx: usize) -> rusqlite::Result<Option<ErrorInfo>> {
    let text: Option<String> = row.get(idx)?;
    text.map(|s| serde_json::from_str(&s).map_err(|e| conversion_error(idx, e)))
        .transpose()
}

fn parsed<T>(row: &Row<'_>, idx: usize, parse: fn(&str) -> Option<T>) -> rusqlite::Result<T> {
    let text: String = row.get(idx)?;
    parse(&text).ok_or_else(|| conversion_error(idx, format!("unexpected value {text:?}")))
}

/// Maps a row selected with [`summary_cols!`].
pub(crate) fn run_summary(row: &Row<'_>) -> rusqlite::Result<RunSummary> {
    Ok(RunSummary {
        id: row.get(0)?,
        workflow: row.get(1)?,
        queue: row.get(2)?,
        status: parsed(row, 3, RunStatus::parse)?,
        attempt: row.get(4)?,
        idempotency_key: row.get(5)?,
        parent_run_id: row.get(6)?,
        parent_step_key: row.get(7)?,
        schedule_id: row.get(8)?,
        metadata: json(row, 9)?,
        error: error_info(row, 10)?,
        wake_at: ts_opt(row, 11)?,
        timeout_ms: row.get(12)?,
        deadline_at: ts_opt(row, 13)?,
        worker_id: row.get(14)?,
        lease_expires_at: ts_opt(row, 15)?,
        lease_expiries: row.get(20)?,
        created_at: ts(row, 16)?,
        updated_at: ts(row, 17)?,
        started_at: ts_opt(row, 18)?,
        completed_at: ts_opt(row, 19)?,
    })
}

/// Maps a row selected with [`run_cols!`].
pub(crate) fn run(row: &Row<'_>) -> rusqlite::Result<Run> {
    Ok(Run {
        summary: run_summary(row)?,
        output: json(row, 21)?,
        input: json(row, 22)?,
    })
}

/// Maps a row selected with [`summary_cols!`] to a run whose `output` and
/// `input` are left empty (for the caller to fill in where they may exist).
pub(crate) fn run_without_payloads(row: &Row<'_>) -> rusqlite::Result<Run> {
    Ok(Run {
        summary: run_summary(row)?,
        output: None,
        input: None,
    })
}

/// Parses stored JSON text as an opaque [`RawValue`].
pub(crate) fn json_text(text: String) -> rusqlite::Result<JsonValue> {
    RawValue::from_string(text).map_err(|e| conversion_error(0, e))
}

/// Maps a row selected with [`step_cols!`].
pub(crate) fn step(row: &Row<'_>) -> rusqlite::Result<Step> {
    Ok(Step {
        key: row.get(0)?,
        kind: parsed(row, 1, StepKind::parse)?,
        status: parsed(row, 2, StepStatus::parse)?,
        attempts: row.get(3)?,
        output: json(row, 4)?,
        error: error_info(row, 5)?,
        wake_at: ts_opt(row, 6)?,
        signal: row.get(7)?,
        child_run_id: row.get(8)?,
        created_at: ts(row, 9)?,
        updated_at: ts(row, 10)?,
        completed_at: ts_opt(row, 11)?,
        seq: row.get(12)?,
    })
}

/// Maps a row selected with [`event_cols!`].
pub(crate) fn event(row: &Row<'_>) -> rusqlite::Result<RunEvent> {
    Ok(RunEvent {
        id: row.get(0)?,
        run_id: row.get(1)?,
        event_type: parsed(row, 2, RunEventType::parse)?,
        step_key: row.get(3)?,
        data: json(row, 4)?,
        at: ts(row, 5)?,
    })
}

/// Maps a row selected with [`schedule_cols!`].
pub(crate) fn schedule(row: &Row<'_>) -> rusqlite::Result<Schedule> {
    Ok(Schedule {
        id: row.get(0)?,
        cron: row.get(1)?,
        timezone: row.get(2)?,
        workflow: row.get(3)?,
        queue: row.get(4)?,
        input: json(row, 5)?,
        timeout_ms: row.get(6)?,
        metadata: json(row, 7)?,
        overlap_policy: parsed(row, 8, OverlapPolicy::parse)?,
        catchup_window_ms: row.get(9)?,
        paused: row.get(10)?,
        paused_reason: row.get(16)?,
        next_fire_at: ts_opt(row, 11)?,
        last_fire_at: ts_opt(row, 12)?,
        last_run_id: row.get(13)?,
        created_at: ts(row, 14)?,
        updated_at: ts(row, 15)?,
    })
}
