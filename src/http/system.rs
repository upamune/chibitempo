//! Operational endpoints: workers, stats, health, metrics, docs.

use axum::Json;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};

use super::AppState;
use super::error::{ApiResult, Unauthorized};
use crate::model::*;

/// List recently active workers.
#[utoipa::path(
    get,
    path = "/v1/workers",
    tag = "system",
    operation_id = "listWorkers",
    responses(
        (status = 200, description = "Workers seen within the last few minutes", body = WorkerList),
        (status = 401, response = Unauthorized),
    )
)]
pub async fn list_workers(State(s): State<AppState>) -> ApiResult<Json<WorkerList>> {
    Ok(Json(s.engine.list_workers().await?))
}

/// Server statistics.
#[utoipa::path(
    get,
    path = "/v1/stats",
    tag = "system",
    operation_id = "getStats",
    responses(
        (status = 200, description = "Run counts and server info", body = Stats),
        (status = 401, response = Unauthorized),
    )
)]
pub async fn stats(State(s): State<AppState>) -> ApiResult<Json<Stats>> {
    Ok(Json(s.engine.stats().await?))
}

/// Liveness probe (not part of the versioned API).
pub async fn healthz() -> &'static str {
    "ok"
}

/// Readiness probe: 200 when the database is reachable. The body is `ok`, or
/// `degraded: <reason>` while the free disk space is below `--min-free-disk`:
/// the server still serves the requests that finish and remove work (and
/// must keep receiving heartbeats), so a load balancer or health check must
/// not take it out of service for that.
pub async fn readyz(State(s): State<AppState>) -> Response {
    match s.engine.ready().await {
        Ok(()) => match s.engine.disk().degraded_reason() {
            None => (StatusCode::OK, "ok".to_owned()).into_response(),
            Some(reason) => (StatusCode::OK, format!("degraded: {reason}")).into_response(),
        },
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, e.to_string()).into_response(),
    }
}

/// Prometheus metrics.
pub async fn metrics(State(s): State<AppState>) -> Response {
    match s.engine.gauges().await {
        Ok(g) => (
            [(
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            s.metrics.render(&g),
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// The OpenAPI document.
pub async fn openapi_json(State(s): State<AppState>) -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        s.openapi_json.clone(),
    )
        .into_response()
}

/// Scalar API reference bundle, pinned to an exact version and checked with
/// Subresource Integrity. The page shares its origin with the dashboard,
/// which keeps the API token in `localStorage`: an unpinned CDN script would
/// run whatever the CDN serves next with access to that token.
///
/// To upgrade: change the version, download the file and set the hash to
/// `sha384-` + base64(SHA-384 of the file); verify it against the file in
/// the package's npm tarball.
const SCALAR_SCRIPT: &str =
    "https://cdn.jsdelivr.net/npm/@scalar/api-reference@1.72.0/dist/browser/standalone.js";
const SCALAR_INTEGRITY: &str =
    "sha384-OPr81V05YKGVtMFR7bgn6teWINJ+Qb5LIgvuAi2xv2C/5Y1/PcjZ0DrvpMdP39ix";

/// Restricts the docs page to the pinned script, its fonts and same-origin
/// requests, so that even a compromised bundle cannot send data elsewhere
/// with `fetch`.
fn docs_csp() -> String {
    format!(
        "default-src 'none'; script-src {SCALAR_SCRIPT}; style-src 'unsafe-inline'; \
         font-src https://fonts.scalar.com data:; img-src 'self' data: blob: https:; \
         connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
    )
}

/// Interactive API reference (Scalar, loaded from a CDN).
pub async fn docs() -> Response {
    let html = format!(
        r#"<!doctype html>
<html>
  <head>
    <title>chibitempo API</title>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
  </head>
  <body>
    <script id="api-reference" data-url="/openapi.json"></script>
    <script src="{SCALAR_SCRIPT}" integrity="{SCALAR_INTEGRITY}" crossorigin="anonymous" referrerpolicy="no-referrer"></script>
  </body>
</html>"#
    );
    (
        [
            (header::CONTENT_SECURITY_POLICY, docs_csp()),
            (header::REFERRER_POLICY, "no-referrer".to_owned()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        ],
        Html(html),
    )
        .into_response()
}
