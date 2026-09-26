//! HTTP API (axum) and OpenAPI document (utoipa).

pub mod budget;
pub mod error;
pub mod extract;
pub mod guard;
pub mod json;
pub mod runs;
pub mod schedules;
pub mod serve;
pub mod system;
pub mod ui;
pub mod worker;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::header;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::get;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::classify::ServerErrorsFailureClass;
use tower_http::timeout::{DeadlineBody, RequestBodyTimeoutLayer, TimeoutError};
use tower_http::trace::TraceLayer;
use utoipa::openapi::path::{Operation, ParameterIn};
use utoipa::openapi::security::{Http, HttpAuthScheme, SecurityScheme};
use utoipa::openapi::{Ref, RefOr};
use utoipa::{Modify, OpenApi};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::engine::Engine;
use crate::metrics::Metrics;
use crate::model::{ErrorCode, Problem};
use error::ApiError;

/// Shared handler state.
#[derive(Clone)]
pub struct AppState {
    pub engine: Arc<Engine>,
    pub metrics: Arc<Metrics>,
    /// Bearer token required on `/v1/*` and `/metrics` when set.
    pub auth_token: Option<Arc<str>>,
    /// Pre-rendered OpenAPI document.
    pub openapi_json: Bytes,
}

/// HTTP options.
#[derive(Debug, Clone, Default)]
pub struct HttpConfig {
    pub auth_token: Option<String>,
    pub max_body_bytes: usize,
    pub enable_ui: bool,
    /// Host names accepted without an auth token besides IP addresses and
    /// `localhost` (see [`guard`]).
    pub allowed_hosts: Vec<String>,
    /// Server-wide budget for request bodies being received and processed
    /// (see [`budget`]); `0` disables it.
    pub max_inflight_body_bytes: usize,
    /// A request body must be complete this long after its request head
    /// arrived (`408 request_timeout`); `None` sets no such limit.
    pub body_deadline: Option<Duration>,
}

/// A request body must keep arriving: a pause longer than this between two
/// chunks ends the request (`408 request_timeout`, connection closed).
const REQUEST_BODY_TIMEOUT: Duration = Duration::from_secs(30);

/// Default of `--max-inflight-body-bytes` (32 MiB: eight bodies of the
/// default 4 MiB limit, which take about 4x their size in memory).
pub const DEFAULT_MAX_INFLIGHT_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Default of `--body-deadline`.
pub const DEFAULT_BODY_DEADLINE: Duration = Duration::from_secs(60);

#[derive(OpenApi)]
#[openapi(
    info(
        title = "chibitempo",
        description = "A tiny, single-node durable execution engine backed by SQLite.\n\n\
Clients start **runs** of named **workflows**. Workers long-poll for runs, execute \
the workflow code and checkpoint every **step** through this API, so a run that is \
interrupted (worker crash, deploy, reboot) resumes from its last completed step.\n\n\
All endpoints require `Authorization: Bearer <token>` when the server was started \
with an auth token. Errors are returned as RFC 9457 `application/problem+json`.",
        license(name = "MIT", identifier = "MIT"),
    ),
    tags(
        (name = "runs", description = "Start, inspect and control runs."),
        (name = "schedules", description = "Cron schedules that start runs."),
        (name = "worker", description = "Worker protocol: poll for tasks and checkpoint progress. Used by SDK workers."),
        (name = "system", description = "Server status."),
    ),
    components(
        schemas(Problem, ErrorCode),
        responses(
            error::BadRequest,
            error::Unauthorized,
            error::Forbidden,
            error::NotFound,
            error::Conflict,
            error::PayloadTooLarge,
            error::RequestTimeout,
            error::InternalError,
            error::ServiceUnavailable,
            error::InsufficientStorage,
        ),
    ),
    modifiers(&SecurityAddon),
    security(("bearerAuth" = [])),
)]
pub struct ApiDoc;

struct SecurityAddon;

impl Modify for SecurityAddon {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "bearerAuth",
            SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer)),
        );
    }
}

/// Versioned API routes together with their OpenAPI description.
fn api_router() -> OpenApiRouter<AppState> {
    OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(runs::start_run, runs::list_runs))
        .routes(routes!(runs::get_run, runs::delete_run))
        .routes(routes!(runs::get_run_summary))
        .routes(routes!(runs::list_steps))
        .routes(routes!(runs::list_events))
        .routes(routes!(runs::cancel_run))
        .routes(routes!(runs::retry_run))
        .routes(routes!(runs::send_signal))
        .routes(routes!(runs::wait_run))
        .routes(routes!(runs::wait_runs))
        .routes(routes!(schedules::list_schedules))
        .routes(routes!(
            schedules::upsert_schedule,
            schedules::get_schedule,
            schedules::delete_schedule
        ))
        .routes(routes!(schedules::pause_schedule))
        .routes(routes!(schedules::resume_schedule))
        .routes(routes!(schedules::trigger_schedule))
        .routes(routes!(worker::poll))
        .routes(routes!(worker::heartbeat))
        .routes(routes!(worker::deregister_worker))
        .routes(routes!(worker::complete_step))
        .routes(routes!(worker::fail_step))
        .routes(routes!(worker::sleep_step))
        .routes(routes!(worker::wait_signal_step))
        .routes(routes!(worker::invoke_step))
        .routes(routes!(worker::suspend_run))
        .routes(routes!(worker::complete_run))
        .routes(routes!(worker::fail_run))
        .routes(routes!(worker::release_run))
        .routes(routes!(system::list_workers))
        .routes(routes!(system::stats))
}

/// The OpenAPI document of the versioned API.
pub fn openapi() -> utoipa::openapi::OpenApi {
    let mut doc = api_router().split_for_parts().1;
    add_common_responses(&mut doc);
    doc
}

/// Documents the error responses every operation can produce, so that they
/// cannot drift from the handlers: `401` (auth), `403` (browser guard),
/// `500`, `503` (shutdown), plus `400` (malformed parameters or body), and
/// `408` (body stalled) and `413` (body too large) where a body is parsed.
fn add_common_responses(doc: &mut utoipa::openapi::OpenApi) {
    fn add(op: &mut Operation) {
        let has_body = op.request_body.is_some();
        let has_params = op.parameters.as_ref().is_some_and(|p| {
            p.iter()
                .any(|p| matches!(p.parameter_in, ParameterIn::Query | ParameterIn::Path))
        });
        let mut common = vec![
            ("401", "Unauthorized"),
            ("403", "Forbidden"),
            ("500", "InternalError"),
            ("503", "ServiceUnavailable"),
        ];
        if has_body || has_params {
            common.push(("400", "BadRequest"));
        }
        if has_body {
            common.push(("408", "RequestTimeout"));
            common.push(("413", "PayloadTooLarge"));
        }
        for (status, name) in common {
            op.responses
                .responses
                .entry(status.to_owned())
                .or_insert_with(|| RefOr::Ref(Ref::from_response_name(name)));
        }
    }
    for item in doc.paths.paths.values_mut() {
        for op in [
            &mut item.get,
            &mut item.put,
            &mut item.post,
            &mut item.delete,
            &mut item.patch,
        ]
        .into_iter()
        .flatten()
        {
            add(op);
        }
    }
}

/// Builds the complete application router.
pub fn router(engine: Arc<Engine>, metrics: Arc<Metrics>, cfg: &HttpConfig) -> Router {
    let (api, mut doc) = api_router().split_for_parts();
    add_common_responses(&mut doc);
    let openapi_json = Bytes::from(doc.to_pretty_json().expect("serialize OpenAPI document"));
    let state = AppState {
        engine,
        metrics,
        auth_token: cfg.auth_token.clone().map(Arc::from),
        openapi_json,
    };

    let mut protected = api.route("/metrics", get(system::metrics));
    if cfg.max_inflight_body_bytes > 0 {
        // Inside the authentication below: only authenticated requests
        // reserve anything; and before the handlers extract their bodies.
        protected = protected.route_layer(middleware::from_fn_with_state(
            budget::BodyBudget::new(cfg.max_inflight_body_bytes, cfg.max_body_bytes),
            budget::limit_bodies,
        ));
    }
    let protected =
        protected.route_layer(middleware::from_fn_with_state(state.clone(), require_auth));

    let mut app = Router::new()
        .merge(protected)
        .route("/healthz", get(system::healthz))
        .route("/readyz", get(system::readyz))
        .route("/openapi.json", get(system::openapi_json))
        .route("/docs", get(system::docs));
    if cfg.enable_ui {
        app = app.route("/", get(ui::index)).route("/ui", get(ui::index));
    }
    app = app
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed);
    if cfg.auth_token.is_none() {
        app = app.layer(middleware::from_fn_with_state(
            guard::AllowedHosts::new(&cfg.allowed_hosts),
            guard::guard,
        ));
    }

    app = app
        .layer(middleware::from_fn_with_state(
            state.clone(),
            count_requests,
        ))
        // Enforced by the body extractors (not by a middleware that answers
        // on its own) so that oversized bodies get a `payload_too_large`
        // problem.
        .layer(DefaultBodyLimit::max(cfg.max_body_bytes))
        .layer(RequestBodyTimeoutLayer::new(REQUEST_BODY_TIMEOUT));
    if let Some(deadline) = cfg.body_deadline {
        // A body trickling in (a byte every few seconds) never stalls for
        // the timeout above, but would hold its connection slot and its
        // budget reservation forever.
        app = app.layer(middleware::from_fn_with_state(deadline, limit_body_time));
    }
    app.layer(TraceLayer::new_for_http().on_failure(log_failure))
        .layer(CatchPanicLayer::custom(|_| {
            let err = ApiError::new(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                ErrorCode::Internal,
                "internal server error",
            );
            axum::response::IntoResponse::into_response(err)
        }))
        .with_state(state)
}

async fn not_found() -> ApiError {
    ApiError::new(
        axum::http::StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
        "no such endpoint",
    )
}

/// axum keeps the `Allow` header on the response.
async fn method_not_allowed(method: axum::http::Method) -> ApiError {
    ApiError::new(
        axum::http::StatusCode::METHOD_NOT_ALLOWED,
        ErrorCode::MethodNotAllowed,
        format!("method {method} is not allowed on this endpoint"),
    )
}

/// The credentials of an `Authorization: Bearer <token>` header. The scheme
/// is case-insensitive (RFC 9110 §11.1); surrounding whitespace is ignored.
fn bearer_token(value: &str) -> Option<&str> {
    let (scheme, token) = value.trim().split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim_start())
}

/// Constant-time bearer token check.
async fn require_auth(
    State(s): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    if let Some(expected) = &s.auth_token {
        let provided = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(bearer_token)
            .unwrap_or("");
        if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
            return Err(ApiError::unauthorized());
        }
    }
    Ok(next.run(req).await)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn count_requests(State(s): State<AppState>, req: Request, next: Next) -> Response {
    let res = next.run(req).await;
    s.metrics.http_requests.inc();
    let status = res.status();
    if status.is_client_error() {
        s.metrics.http_errors_4xx.inc();
    } else if status.is_server_error() {
        s.metrics.http_errors_5xx.inc();
    }
    res
}

/// `--body-deadline`: the request body must be complete within `deadline`
/// of the request head. As `tower_http`'s `RequestBodyDeadlineLayer`, but
/// the body's error then is [`error::BodyDeadlineExceeded`], so that the
/// `408` says which limit applied (the stall timeout's error is the same
/// `TimeoutError` otherwise).
async fn limit_body_time(State(deadline): State<Duration>, req: Request, next: Next) -> Response {
    next.run(req.map(|body| {
        axum::body::Body::new(LateBody {
            inner: Box::pin(DeadlineBody::new(deadline, body)),
            deadline,
        })
    }))
    .await
}

/// A request body under `--body-deadline` (see [`limit_body_time`]).
struct LateBody {
    inner: std::pin::Pin<Box<DeadlineBody<axum::body::Body>>>,
    deadline: Duration,
}

impl hyper::body::Body for LateBody {
    type Data = Bytes;
    type Error = axum::BoxError;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
        let deadline = self.deadline;
        match self.inner.as_mut().poll_frame(cx) {
            std::task::Poll::Ready(Some(Err(e))) if e.is::<TimeoutError>() => {
                std::task::Poll::Ready(Some(Err(Box::new(error::BodyDeadlineExceeded(deadline)))))
            }
            other => other,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

/// How a `5xx` response is logged. `tower_http` logs every one at ERROR,
/// but `503` (the server is busy or shutting down) and `507` (the free disk
/// space is below `--min-free-disk`) are expected answers to conditions
/// that are logged once when they begin: a client retrying them logged an
/// ERROR line per attempt (measured: about 90 in 21 s with a nearly full
/// disk, into a journal on that disk too). They are logged at DEBUG.
fn failure_level(class: &ServerErrorsFailureClass) -> tracing::Level {
    match class {
        ServerErrorsFailureClass::StatusCode(
            axum::http::StatusCode::SERVICE_UNAVAILABLE
            | axum::http::StatusCode::INSUFFICIENT_STORAGE,
        ) => tracing::Level::DEBUG,
        _ => tracing::Level::ERROR,
    }
}

/// `TraceLayer`'s `on_failure` (as its default, at [`failure_level`]).
fn log_failure(class: ServerErrorsFailureClass, latency: Duration, _span: &tracing::Span) {
    let latency_ms = latency.as_millis();
    if failure_level(&class) == tracing::Level::DEBUG {
        tracing::debug!(classification = %class, latency_ms, "response failed");
    } else {
        tracing::error!(classification = %class, latency_ms, "response failed");
    }
}

/// Long-poll handlers may hold a request for up to this long.
pub const MAX_LONG_POLL: Duration = Duration::from_secs(60);

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use super::*;

    #[test]
    fn expected_5xx_answers_are_logged_at_debug() {
        let status = |s| failure_level(&ServerErrorsFailureClass::StatusCode(s));
        assert_eq!(
            status(StatusCode::SERVICE_UNAVAILABLE),
            tracing::Level::DEBUG
        );
        assert_eq!(
            status(StatusCode::INSUFFICIENT_STORAGE),
            tracing::Level::DEBUG
        );
        assert_eq!(
            status(StatusCode::INTERNAL_SERVER_ERROR),
            tracing::Level::ERROR
        );
        assert_eq!(status(StatusCode::BAD_GATEWAY), tracing::Level::ERROR);
        let error = ServerErrorsFailureClass::Error("connection reset".to_owned());
        assert_eq!(failure_level(&error), tracing::Level::ERROR);
    }

    #[test]
    fn the_body_deadline_names_itself() {
        assert_eq!(
            error::BodyDeadlineExceeded(Duration::from_secs(60)).to_string(),
            "the request body did not arrive completely within --body-deadline (60 s)"
        );
        assert_eq!(
            error::BodyDeadlineExceeded(Duration::from_millis(400)).to_string(),
            "the request body did not arrive completely within --body-deadline (400 ms)"
        );
    }
}
