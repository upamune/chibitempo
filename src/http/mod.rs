//! HTTP API (axum) and OpenAPI document (utoipa).

pub mod error;
pub mod extract;
pub mod runs;
pub mod schedules;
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
use tower_http::trace::TraceLayer;
use utoipa::openapi::security::{Http, HttpAuthScheme, SecurityScheme};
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
#[derive(Debug, Clone)]
pub struct HttpConfig {
    pub auth_token: Option<String>,
    pub max_body_bytes: usize,
    pub enable_ui: bool,
}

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
        responses(error::BadRequest, error::Unauthorized, error::NotFound, error::Conflict, error::InternalError),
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
        .routes(routes!(runs::list_steps))
        .routes(routes!(runs::list_events))
        .routes(routes!(runs::cancel_run))
        .routes(routes!(runs::retry_run))
        .routes(routes!(runs::send_signal))
        .routes(routes!(runs::wait_run))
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
    api_router().split_for_parts().1
}

/// Builds the complete application router.
pub fn router(engine: Arc<Engine>, metrics: Arc<Metrics>, cfg: &HttpConfig) -> Router {
    let (api, doc) = api_router().split_for_parts();
    let openapi_json = Bytes::from(doc.to_pretty_json().expect("serialize OpenAPI document"));
    let state = AppState {
        engine,
        metrics,
        auth_token: cfg.auth_token.clone().map(Arc::from),
        openapi_json,
    };

    let protected = api
        .route("/metrics", get(system::metrics))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_auth));

    let mut app = Router::new()
        .merge(protected)
        .route("/healthz", get(system::healthz))
        .route("/readyz", get(system::readyz))
        .route("/openapi.json", get(system::openapi_json))
        .route("/docs", get(system::docs));
    if cfg.enable_ui {
        app = app.route("/", get(ui::index)).route("/ui", get(ui::index));
    }

    app.fallback(not_found)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            count_requests,
        ))
        // Enforced by the body extractors (not by a middleware that answers on
        // its own) so that oversized bodies get a `payload_too_large` problem.
        .layer(DefaultBodyLimit::max(cfg.max_body_bytes))
        .layer(TraceLayer::new_for_http())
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
            .and_then(|v| {
                v.strip_prefix("Bearer ")
                    .or_else(|| v.strip_prefix("bearer "))
            })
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

/// Long-poll handlers may hold a request for up to this long.
pub const MAX_LONG_POLL: Duration = Duration::from_secs(60);
