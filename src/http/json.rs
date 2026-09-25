//! JSON responses serialized into a buffer sized up front.

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use super::error::ApiError;
use crate::model::{ErrorCode, PollResponse, StepList, WaitRunsResponse};

/// A response body whose encoded size can be estimated before encoding it.
pub trait SizeHint {
    /// Expected length of the JSON encoding in bytes (rather too large than too small).
    fn size_hint(&self) -> usize;
}

/// Like [`axum::Json`], but encoded into a buffer of
/// [`SizeHint::size_hint`] bytes. `axum::Json` starts at 128 bytes and
/// doubles: a 16 MiB response passes through buffers of 8 and 16 MiB (both
/// alive while the larger one is filled) and can end up holding up to twice
/// its size until it has been sent.
pub struct SizedJson<T>(pub T);

impl<T: Serialize + SizeHint> IntoResponse for SizedJson<T> {
    fn into_response(self) -> Response {
        let SizedJson(value) = self;
        let mut buf = Vec::with_capacity(value.size_hint());
        let result = serde_json::to_writer(&mut buf, &value);
        // Encoded: memory reserved for the payloads is released here.
        drop(value);
        match result {
            Ok(()) => (
                [(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                )],
                buf,
            )
                .into_response(),
            Err(e) => ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                ErrorCode::Internal,
                format!("encoding the response failed: {e}"),
            )
            .into_response(),
        }
    }
}

/// Allowance per task for what its reservation does not count: the run's
/// other fields, the lease and the timestamps.
const TASK_OVERHEAD_BYTES: usize = 1024;

/// `bytes` plus 1/16 (JSON field names and timestamps that the estimates
/// count only approximately) and a little for the envelope.
fn with_margin(bytes: usize) -> usize {
    bytes.saturating_add(bytes / 16).saturating_add(64)
}

impl SizeHint for PollResponse {
    fn size_hint(&self) -> usize {
        // The reservation counts each task's input and step history, with a
        // fixed allowance per step for the step's other fields.
        let reserved = self.reservation.as_ref().map_or(0, |r| r.bytes());
        with_margin(reserved.saturating_add(self.tasks.len().saturating_mul(TASK_OVERHEAD_BYTES)))
    }
}

impl SizeHint for StepList {
    fn size_hint(&self) -> usize {
        // The reservation counts each step's key, output and error plus a
        // fixed allowance for its other fields.
        with_margin(self.reservation.as_ref().map_or(0, |r| r.bytes()))
    }
}

impl SizeHint for WaitRunsResponse {
    fn size_hint(&self) -> usize {
        // The reservation counts each run's payloads plus an allowance for
        // its other fields.
        let reserved = self.reservation.as_ref().map_or(0, |r| r.bytes());
        let missing: usize = self.missing.iter().map(|id| id.len() + 3).sum();
        with_margin(reserved.saturating_add(missing))
    }
}
