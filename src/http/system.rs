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

/// Readiness probe: 200 when the database is reachable.
pub async fn readyz(State(s): State<AppState>) -> Response {
    match s.engine.ready().await {
        Ok(()) => (StatusCode::OK, "ok").into_response(),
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

/// Interactive API reference (Scalar, loaded from a CDN).
pub async fn docs() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
<html>
  <head>
    <title>chibitempo API</title>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
  </head>
  <body>
    <script id="api-reference" data-url="/openapi.json"></script>
    <script src="https://cdn.jsdelivr.net/npm/@scalar/api-reference"></script>
  </body>
</html>"#,
    )
}
