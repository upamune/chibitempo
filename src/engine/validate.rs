//! Request validation shared by all operations (`docs/DESIGN.md` §4).
//! Every failure is an [`EngineError::InvalidRequest`] (HTTP 400).

use chrono::{DateTime, Utc};

use crate::error::{EngineError, Result};
use crate::model::DEFAULT_QUEUE;

/// Latest representable timestamp (9999-12-31T23:59:59.999Z). Keeps every
/// stored time convertible to RFC 3339 and every addition far from overflow.
pub(crate) const MAX_TIMESTAMP_MS: i64 = 253_402_300_799_999;

fn check_text(field: &str, value: &str, max_chars: usize, allow_control: bool) -> Result<()> {
    let mut count = 0usize;
    for c in value.chars() {
        count += 1;
        if !allow_control && c.is_ascii_control() {
            return Err(EngineError::invalid(format!(
                "{field} must not contain control characters"
            )));
        }
    }
    if count == 0 || count > max_chars {
        return Err(EngineError::invalid(format!(
            "{field} must be 1-{max_chars} characters long"
        )));
    }
    Ok(())
}

/// Workflow, queue and signal names: 1-256 characters, no control characters.
pub(crate) fn name(field: &str, value: &str) -> Result<()> {
    check_text(field, value, 256, false)
}

/// Returns the queue name, defaulting to `default`.
pub(crate) fn queue(value: Option<String>) -> Result<String> {
    match value {
        Some(q) => {
            name("queue", &q)?;
            Ok(q)
        }
        None => Ok(DEFAULT_QUEUE.to_owned()),
    }
}

/// Step keys: 1-512 characters, no control characters.
pub(crate) fn step_key(value: &str) -> Result<()> {
    check_text("key", value, 512, false)
}

/// Idempotency keys: 1-512 characters.
pub(crate) fn idempotency_key(value: &str) -> Result<()> {
    check_text("idempotency_key", value, 512, true)
}

/// Reasons for pausing a schedule: 1-1024 characters, no control characters.
pub(crate) fn pause_reason(value: &str) -> Result<()> {
    check_text("reason", value, 1024, false)
}

/// Worker ids: 1-256 characters.
pub(crate) fn worker_id(value: &str) -> Result<()> {
    check_text("worker_id", value, 256, true)
}

/// Run ids in requests that name many runs (`wait_runs`): 1-128
/// characters, no control characters. Real ids are UUIDs; anything else
/// passing this check simply does not exist.
pub(crate) fn run_id(value: &str) -> Result<()> {
    check_text("run id", value, 128, false)
}

/// Schedule ids: 1-128 characters of `[A-Za-z0-9._:-]`.
pub(crate) fn schedule_id(value: &str) -> Result<()> {
    let ok = !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(EngineError::invalid(
            "schedule id must be 1-128 characters of [A-Za-z0-9._:-]",
        ))
    }
}

/// A run timeout: at least 1 ms.
pub(crate) fn timeout_ms(value: Option<i64>) -> Result<Option<i64>> {
    match value {
        Some(t) if !(1..=MAX_TIMESTAMP_MS).contains(&t) => Err(EngineError::invalid(
            "timeout_ms must be a positive number of milliseconds",
        )),
        other => Ok(other),
    }
}

/// A non-negative duration in milliseconds.
pub(crate) fn duration_ms(field: &str, value: i64) -> Result<i64> {
    if (0..=MAX_TIMESTAMP_MS).contains(&value) {
        Ok(value)
    } else {
        Err(EngineError::invalid(format!(
            "{field} must be a non-negative number of milliseconds"
        )))
    }
}

/// A non-negative duration in milliseconds given as `u64`.
pub(crate) fn duration_ms_u64(field: &str, value: u64) -> Result<i64> {
    duration_ms(field, i64::try_from(value).unwrap_or(i64::MAX))
}

/// A point in time as epoch milliseconds (at most year 9999).
pub(crate) fn instant(field: &str, value: &DateTime<Utc>) -> Result<i64> {
    let ms = value.timestamp_millis();
    if ms > MAX_TIMESTAMP_MS {
        return Err(EngineError::invalid(format!(
            "{field} is too far in the future"
        )));
    }
    Ok(ms)
}

/// `base + delta_ms`, rejected when it exceeds [`MAX_TIMESTAMP_MS`].
pub(crate) fn add_ms(base: i64, delta_ms: i64, what: &str) -> Result<i64> {
    base.checked_add(delta_ms)
        .filter(|t| *t <= MAX_TIMESTAMP_MS)
        .ok_or_else(|| EngineError::invalid(format!("{what} is too far in the future")))
}

/// A page size within `1..=max`, `default` when absent.
pub(crate) fn limit(value: Option<u32>, default: u32, max: u32) -> Result<u32> {
    match value {
        None => Ok(default),
        Some(n) if (1..=max).contains(&n) => Ok(n),
        Some(_) => Err(EngineError::invalid(format!(
            "limit must be between 1 and {max}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(name("workflow", "a").is_ok());
        assert!(name("workflow", &"é".repeat(256)).is_ok());
        assert!(name("workflow", &"a".repeat(257)).is_err());
        assert!(name("workflow", "").is_err());
        assert!(name("workflow", "a\nb").is_err());
        assert!(name("workflow", "a\u{7f}").is_err());
        assert!(step_key(&"k".repeat(512)).is_ok());
        assert!(step_key(&"k".repeat(513)).is_err());
        assert!(idempotency_key("with\ttab").is_ok());
        assert!(worker_id("").is_err());
        assert!(run_id("0199a3b4-0000-7000-8000-000000000000").is_ok());
        assert!(run_id("").is_err());
        assert!(run_id(&"r".repeat(129)).is_err());
        assert!(run_id("a\u{0}").is_err());
        assert_eq!(queue(None).unwrap(), "default");
        assert!(queue(Some(String::new())).is_err());
    }

    #[test]
    fn schedule_ids() {
        assert!(schedule_id("nightly-backup:v1.2_x").is_ok());
        assert!(schedule_id("").is_err());
        assert!(schedule_id("a b").is_err());
        assert!(schedule_id("é").is_err());
        assert!(schedule_id(&"a".repeat(129)).is_err());
    }

    #[test]
    fn numbers() {
        assert!(timeout_ms(Some(0)).is_err());
        assert!(timeout_ms(Some(-1)).is_err());
        assert_eq!(timeout_ms(Some(5)).unwrap(), Some(5));
        assert!(duration_ms("delay_ms", -1).is_err());
        assert_eq!(duration_ms_u64("x", u64::MAX).ok(), None);
        assert!(add_ms(MAX_TIMESTAMP_MS, 1, "x").is_err());
        assert!(add_ms(i64::MAX, 1, "x").is_err());
        assert_eq!(limit(None, 50, 500).unwrap(), 50);
        assert!(limit(Some(0), 50, 500).is_err());
        assert!(limit(Some(501), 50, 500).is_err());
    }
}
