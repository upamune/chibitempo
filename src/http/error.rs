//! Mapping of engine errors and extractor rejections onto RFC 9457 problems.

use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use utoipa::ToResponse;

use crate::error::EngineError;
use crate::model::{ErrorCode, Problem};

pub const PROBLEM_CONTENT_TYPE: &str = "application/problem+json";

/// Error type returned by all handlers.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: ErrorCode,
    pub detail: String,
    /// Extension member `run_id` of the problem document, if any.
    pub run_id: Option<String>,
    /// `Retry-After` header (seconds), if any.
    pub retry_after: Option<u64>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: ErrorCode, detail: impl Into<String>) -> Self {
        Self {
            status,
            code,
            detail: detail.into(),
            run_id: None,
            retry_after: None,
        }
    }

    /// Asks the client to retry after `seconds` (`Retry-After`).
    pub fn retry_after(mut self, seconds: u64) -> Self {
        self.retry_after = Some(seconds);
        self
    }

    pub fn invalid(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest, detail)
    }

    pub fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            ErrorCode::Unauthorized,
            "missing or invalid bearer token",
        )
    }

    pub fn forbidden(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, ErrorCode::Forbidden, detail)
    }

    /// The request body stopped arriving (`RequestBodyTimeoutLayer`).
    pub fn request_timeout() -> Self {
        Self::new(
            StatusCode::REQUEST_TIMEOUT,
            ErrorCode::RequestTimeout,
            "the request body stopped arriving before it was complete",
        )
    }

    /// Maps a rejection of a body extractor: a stalled or late body is
    /// `408`, a body over the limit `413`, anything else `400`.
    pub fn body_rejection<R>(
        rejection: R,
        status: StatusCode,
        text: impl FnOnce(R) -> String,
    ) -> Self
    where
        R: std::error::Error + 'static,
    {
        if let Some(timeout) = body_timeout(&rejection) {
            timeout
        } else if status == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                ErrorCode::PayloadTooLarge,
                "request body too large",
            )
        } else {
            ApiError::invalid(text(rejection))
        }
    }

    pub fn problem(&self) -> Problem {
        let code = serde_json::to_value(self.code)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "internal".to_owned());
        Problem {
            problem_type: format!("https://chibitempo.dev/problems/{code}"),
            title: self.status.canonical_reason().unwrap_or("Error").to_owned(),
            status: self.status.as_u16(),
            detail: self.detail.clone(),
            code: self.code,
            run_id: self.run_id.clone(),
        }
    }
}

impl From<EngineError> for ApiError {
    fn from(e: EngineError) -> Self {
        let code = e.code();
        let status = match code {
            ErrorCode::InvalidRequest => StatusCode::BAD_REQUEST,
            ErrorCode::Unauthorized => StatusCode::UNAUTHORIZED,
            ErrorCode::Forbidden => StatusCode::FORBIDDEN,
            ErrorCode::NotFound => StatusCode::NOT_FOUND,
            ErrorCode::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
            ErrorCode::LeaseLost
            | ErrorCode::InvalidState
            | ErrorCode::StepConflict
            | ErrorCode::IdempotencyConflict => StatusCode::CONFLICT,
            ErrorCode::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            ErrorCode::RequestTimeout => StatusCode::REQUEST_TIMEOUT,
            ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::InsufficientStorage => StatusCode::INSUFFICIENT_STORAGE,
        };
        let detail = match &e {
            // Do not leak internals; they are logged instead.
            EngineError::Internal(err) => {
                tracing::error!(error = ?err, "internal error");
                "internal server error".to_owned()
            }
            other => other.to_string(),
        };
        // The free space is sampled this often: asking earlier is pointless.
        let retry_after = (code == ErrorCode::InsufficientStorage)
            .then(|| crate::disk::SAMPLE_INTERVAL.as_secs());
        let run_id = match e {
            EngineError::IdempotencyConflict { run_id, .. } => Some(run_id),
            _ => None,
        };
        ApiError {
            run_id,
            retry_after,
            ..ApiError::new(status, code, detail)
        }
    }
}

/// Whether `err` (or its cause) is the timeout of `RequestBodyTimeoutLayer`.
/// The `408` for a body that did not arrive in time: past `--body-deadline`
/// ([`BodyDeadlineExceeded`]) or stalled (`tower_http`'s `TimeoutError`).
fn body_timeout(err: &(dyn std::error::Error + 'static)) -> Option<ApiError> {
    let mut next = Some(err);
    while let Some(e) = next {
        if let Some(late) = e.downcast_ref::<BodyDeadlineExceeded>() {
            return Some(ApiError::new(
                StatusCode::REQUEST_TIMEOUT,
                ErrorCode::RequestTimeout,
                late.to_string(),
            ));
        }
        if e.is::<tower_http::timeout::TimeoutError>() {
            return Some(ApiError::request_timeout());
        }
        next = e.source();
    }
    None
}

/// The error of a request body once `--body-deadline` has passed (see
/// `limit_body_time` in the parent module): its `408` names the limit
/// that applied, which a stalled body's does not.
#[derive(Debug, Clone, Copy)]
pub struct BodyDeadlineExceeded(pub std::time::Duration);

impl std::fmt::Display for BodyDeadlineExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let deadline = self.0;
        write!(
            f,
            "the request body did not arrive completely within --body-deadline ("
        )?;
        if deadline.subsec_millis() == 0 {
            write!(f, "{} s)", deadline.as_secs())
        } else {
            write!(f, "{} ms)", deadline.as_millis())
        }
    }
}

impl std::error::Error for BodyDeadlineExceeded {}

impl From<JsonRejection> for ApiError {
    fn from(r: JsonRejection) -> Self {
        let status = r.status();
        ApiError::body_rejection(r, status, |r| r.body_text())
    }
}

impl From<QueryRejection> for ApiError {
    fn from(r: QueryRejection) -> Self {
        ApiError::invalid(r.body_text())
    }
}

impl From<PathRejection> for ApiError {
    fn from(r: PathRejection) -> Self {
        ApiError::invalid(r.body_text())
    }
}

/// Challenge sent with every 401 (RFC 9110 §11.6.1).
pub const WWW_AUTHENTICATE_BEARER: &str = "Bearer realm=\"chibitempo\"";

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = serde_json::to_vec(&self.problem()).unwrap_or_default();
        let mut res = (self.status, body).into_response();
        let headers = res.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(PROBLEM_CONTENT_TYPE),
        );
        if self.status == StatusCode::UNAUTHORIZED {
            headers.insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static(WWW_AUTHENTICATE_BEARER),
            );
        }
        if self.status == StatusCode::REQUEST_TIMEOUT {
            // The rest of the body may still arrive; never parse it as the
            // next request.
            headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
        }
        if let Some(seconds) = self.retry_after {
            headers.insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        res
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

// Reusable OpenAPI response components -------------------------------------

/// The request was malformed or invalid.
#[derive(ToResponse)]
#[response(
    description = "Invalid request",
    content_type = "application/problem+json"
)]
#[allow(dead_code)]
pub struct BadRequest(Problem);

/// Missing or invalid bearer token.
#[derive(ToResponse)]
#[response(
    description = "Unauthorized",
    content_type = "application/problem+json",
    headers(("WWW-Authenticate" = String, description = "`Bearer realm=\"chibitempo\"`"))
)]
#[allow(dead_code)]
pub struct Unauthorized(Problem);

/// Cross-site browser request, or unexpected `Host` header on a server
/// without an auth token.
#[derive(ToResponse)]
#[response(description = "Forbidden", content_type = "application/problem+json")]
#[allow(dead_code)]
pub struct Forbidden(Problem);

/// The request body exceeds the server's body limit, or storing it would
/// exceed a run's history limit (`payload_too_large`).
#[derive(ToResponse)]
#[response(
    description = "Payload too large",
    content_type = "application/problem+json"
)]
#[allow(dead_code)]
pub struct PayloadTooLarge(Problem);

/// The request body stopped arriving before it was complete
/// (`request_timeout`); the request was not processed and can be retried.
#[derive(ToResponse)]
#[response(
    description = "Request timeout",
    content_type = "application/problem+json"
)]
#[allow(dead_code)]
pub struct RequestTimeout(Problem);

/// The server is shutting down, or too busy receiving other large request
/// bodies to take this one (`unavailable`); the request was not processed.
/// Retry later, after `Retry-After` when given.
#[derive(ToResponse)]
#[response(
    description = "Service unavailable",
    content_type = "application/problem+json",
    headers(("Retry-After" = u64, description = "Seconds to wait before retrying (not sent by a server that is shutting down)"))
)]
#[allow(dead_code)]
pub struct ServiceUnavailable(Problem);

/// The free space of the server's disk is below its `--min-free-disk`
/// watermark (`insufficient_storage`): new runs, signals and schedule
/// triggers are refused until space is freed. Retry after `Retry-After`.
#[derive(ToResponse)]
#[response(
    description = "Insufficient storage",
    content_type = "application/problem+json",
    headers(("Retry-After" = u64, description = "Seconds to wait before retrying"))
)]
#[allow(dead_code)]
pub struct InsufficientStorage(Problem);

/// The resource does not exist.
#[derive(ToResponse)]
#[response(description = "Not found", content_type = "application/problem+json")]
#[allow(dead_code)]
pub struct NotFound(Problem);

/// The operation conflicts with the resource's current state
/// (`lease_lost`, `invalid_state` or `step_conflict`).
#[derive(ToResponse)]
#[response(description = "Conflict", content_type = "application/problem+json")]
#[allow(dead_code)]
pub struct Conflict(Problem);

/// Unexpected error.
#[derive(ToResponse)]
#[response(
    description = "Internal error",
    content_type = "application/problem+json"
)]
#[allow(dead_code)]
pub struct InternalError(Problem);
