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
}

impl ApiError {
    pub fn new(status: StatusCode, code: ErrorCode, detail: impl Into<String>) -> Self {
        Self {
            status,
            code,
            detail: detail.into(),
            run_id: None,
        }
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
            ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        };
        let detail = match &e {
            // Do not leak internals; they are logged instead.
            EngineError::Internal(err) => {
                tracing::error!(error = ?err, "internal error");
                "internal server error".to_owned()
            }
            other => other.to_string(),
        };
        let run_id = match e {
            EngineError::IdempotencyConflict { run_id, .. } => Some(run_id),
            _ => None,
        };
        ApiError {
            run_id,
            ..ApiError::new(status, code, detail)
        }
    }
}

impl From<JsonRejection> for ApiError {
    fn from(r: JsonRejection) -> Self {
        match r {
            JsonRejection::BytesRejection(b) if b.status() == StatusCode::PAYLOAD_TOO_LARGE => {
                ApiError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    ErrorCode::PayloadTooLarge,
                    "request body too large",
                )
            }
            other => ApiError::invalid(other.body_text()),
        }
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

/// The server is shutting down (`unavailable`); retry later.
#[derive(ToResponse)]
#[response(
    description = "Service unavailable",
    content_type = "application/problem+json"
)]
#[allow(dead_code)]
pub struct ServiceUnavailable(Problem);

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
