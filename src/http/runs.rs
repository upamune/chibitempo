//! Client facing run endpoints.

use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::{Extension, Json};

use super::AppState;
use super::error::{ApiResult, BadRequest, Conflict, InsufficientStorage, NotFound, Unauthorized};
use super::extract::{ApiJson, ApiPath, ApiQuery, OptionalJson};
use super::json::SizedJson;
use super::serve::{YieldSignal, yield_requested};
use crate::model::*;

/// Start a run.
///
/// Creates a new run of `workflow` that will be picked up by a worker polling
/// `queue`. With `idempotency_key`, starting the same key twice returns the
/// existing run (`200`, `created: false`) instead of creating a duplicate; a
/// key already used by a run of another workflow is a `409 idempotency_conflict`
/// whose problem document names the existing run in `run_id`.
///
/// Refused with `507 insufficient_storage` while the free space of the
/// server's disk is below its `--min-free-disk` watermark.
#[utoipa::path(
    post,
    path = "/v1/runs",
    tag = "runs",
    operation_id = "startRun",
    request_body = StartRunRequest,
    responses(
        (status = 201, description = "Run created", body = StartRunResponse),
        (status = 200, description = "Existing run returned for `idempotency_key`", body = StartRunResponse),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
        (status = 409, response = Conflict),
        (status = 507, response = InsufficientStorage),
    )
)]
pub async fn start_run(
    State(s): State<AppState>,
    ApiJson(req): ApiJson<StartRunRequest>,
) -> ApiResult<(StatusCode, Json<StartRunResponse>)> {
    let res = s.engine.start_run(req).await?;
    let status = if res.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(res)))
}

/// List runs.
///
/// Returns runs newest first. Filters are combined with AND. Use `next_cursor`
/// to page through results.
#[utoipa::path(
    get,
    path = "/v1/runs",
    tag = "runs",
    operation_id = "listRuns",
    params(ListRunsParams),
    responses(
        (status = 200, description = "A page of runs", body = RunList),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
    )
)]
pub async fn list_runs(
    State(s): State<AppState>,
    ApiQuery(params): ApiQuery<ListRunsParams>,
) -> ApiResult<Json<RunList>> {
    Ok(Json(s.engine.list_runs(params).await?))
}

/// Get a run.
#[utoipa::path(
    get,
    path = "/v1/runs/{run_id}",
    tag = "runs",
    operation_id = "getRun",
    params(("run_id" = String, Path, description = "Run id")),
    responses(
        (status = 200, description = "The run", body = Run),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
    )
)]
pub async fn get_run(
    State(s): State<AppState>,
    ApiPath(run_id): ApiPath<String>,
) -> ApiResult<Json<Run>> {
    Ok(Json(s.engine.get_run(&run_id).await?))
}

/// Get a run without its payloads.
///
/// The run's state as in `getRun`, but without `input` and `output` (which
/// can be large): cheap to poll for progress.
#[utoipa::path(
    get,
    path = "/v1/runs/{run_id}/summary",
    tag = "runs",
    operation_id = "getRunSummary",
    params(("run_id" = String, Path, description = "Run id")),
    responses(
        (status = 200, description = "The run without input and output", body = RunSummary),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
    )
)]
pub async fn get_run_summary(
    State(s): State<AppState>,
    ApiPath(run_id): ApiPath<String>,
) -> ApiResult<Json<RunSummary>> {
    Ok(Json(s.engine.get_run_summary(&run_id).await?))
}

/// Delete a run.
///
/// Permanently deletes a terminal run together with its steps, signals and
/// history. Non-terminal runs must be cancelled first.
#[utoipa::path(
    delete,
    path = "/v1/runs/{run_id}",
    tag = "runs",
    operation_id = "deleteRun",
    params(("run_id" = String, Path, description = "Run id")),
    responses(
        (status = 204, description = "Deleted"),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
        (status = 409, response = Conflict),
    )
)]
pub async fn delete_run(
    State(s): State<AppState>,
    ApiPath(run_id): ApiPath<String>,
) -> ApiResult<StatusCode> {
    s.engine.delete_run(&run_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// List the steps of a run.
///
/// Returns every step in creation order. With `after_seq`, returns only the
/// steps resolved after the step with that `seq` (their `seq` is greater),
/// in `seq` order: poll with the highest `seq` seen so far to read just what
/// completed, failed or timed out since. With `status` (comma-separated),
/// returns only the steps in those statuses: `status=waiting,retrying` lists
/// the open steps, what a suspended run waits for, without loading the
/// outputs of the others. Both filters apply together; open steps have no
/// `seq`, so with `after_seq` only resolved statuses match. A step history
/// can be as large as the server's `--max-history-bytes`; the server holds
/// only so many large responses in memory at once, so while it is busy
/// handing out tasks and finished runs, a listing waits for room.
#[utoipa::path(
    get,
    path = "/v1/runs/{run_id}/steps",
    tag = "runs",
    operation_id = "listRunSteps",
    params(("run_id" = String, Path, description = "Run id"), ListStepsParams),
    responses(
        (status = 200, description = "Steps in creation order, or with `after_seq` in `seq` order", body = StepList),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
    )
)]
pub async fn list_steps(
    State(s): State<AppState>,
    ApiPath(run_id): ApiPath<String>,
    ApiQuery(params): ApiQuery<ListStepsParams>,
) -> ApiResult<SizedJson<StepList>> {
    Ok(SizedJson(s.engine.list_steps_with(&run_id, params).await?))
}

/// List the history events of a run.
#[utoipa::path(
    get,
    path = "/v1/runs/{run_id}/events",
    tag = "runs",
    operation_id = "listRunEvents",
    params(("run_id" = String, Path, description = "Run id"), ListEventsParams),
    responses(
        (status = 200, description = "A page of events, oldest first", body = EventList),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
    )
)]
pub async fn list_events(
    State(s): State<AppState>,
    ApiPath(run_id): ApiPath<String>,
    ApiQuery(params): ApiQuery<ListEventsParams>,
) -> ApiResult<Json<EventList>> {
    Ok(Json(s.engine.list_events(&run_id, params).await?))
}

/// Cancel a run.
///
/// Immediately moves a non-terminal run (and its non-terminal child runs) to
/// `cancelled`. A worker currently executing it loses its lease and is told to
/// stop on its next heartbeat or API call. Cancelling an already cancelled run
/// is a no-op.
#[utoipa::path(
    post,
    path = "/v1/runs/{run_id}/cancel",
    tag = "runs",
    operation_id = "cancelRun",
    params(("run_id" = String, Path, description = "Run id")),
    request_body(content = Option<CancelRunRequest>, description = "Optional cancellation reason"),
    responses(
        (status = 200, description = "The cancelled run", body = Run),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
        (status = 409, response = Conflict),
    )
)]
pub async fn cancel_run(
    State(s): State<AppState>,
    ApiPath(run_id): ApiPath<String>,
    OptionalJson(req): OptionalJson<CancelRunRequest>,
) -> ApiResult<Json<Run>> {
    Ok(Json(s.engine.cancel_run(&run_id, req).await?))
}

/// Retry (resume) a failed or cancelled run.
///
/// The run is re-queued and resumes from its last checkpoint: completed steps
/// are kept, permanently failed steps are cleared so they execute again.
/// Child runs (started by `invoke`) are retried through their parent run and
/// are rejected with `409 invalid_state` while the parent exists.
#[utoipa::path(
    post,
    path = "/v1/runs/{run_id}/retry",
    tag = "runs",
    operation_id = "retryRun",
    params(("run_id" = String, Path, description = "Run id")),
    responses(
        (status = 200, description = "The re-queued run", body = Run),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
        (status = 409, response = Conflict),
    )
)]
pub async fn retry_run(
    State(s): State<AppState>,
    ApiPath(run_id): ApiPath<String>,
) -> ApiResult<Json<Run>> {
    Ok(Json(s.engine.retry_run(&run_id).await?))
}

/// Send a signal to a run.
///
/// If the run is waiting for a signal with this name it is resumed immediately;
/// otherwise the signal is buffered until the workflow waits for it. With
/// `idempotency_key`, sending the same key to the run again returns the
/// original delivery (`200`, `duplicate: true`) without changes, even after
/// the run has finished, so a request whose response was lost is safe to
/// retry. The key identifies the signal: with the same `name` the first
/// delivery stands whatever the payload; a key already used for a signal of
/// another name is a `409 idempotency_conflict`.
///
/// Refused with `507 insufficient_storage` while the free space of the
/// server's disk is below its `--min-free-disk` watermark.
#[utoipa::path(
    post,
    path = "/v1/runs/{run_id}/signals",
    tag = "runs",
    operation_id = "sendSignal",
    params(("run_id" = String, Path, description = "Run id")),
    request_body = SendSignalRequest,
    responses(
        (status = 202, description = "Signal accepted", body = SendSignalResponse),
        (status = 200, description = "Signal already sent with this `idempotency_key`", body = SendSignalResponse),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
        (status = 409, response = Conflict),
        (status = 507, response = InsufficientStorage),
    )
)]
pub async fn send_signal(
    State(s): State<AppState>,
    ApiPath(run_id): ApiPath<String>,
    ApiJson(req): ApiJson<SendSignalRequest>,
) -> ApiResult<(StatusCode, Json<SendSignalResponse>)> {
    let res = s.engine.send_signal(&run_id, req).await?;
    let status = if res.duplicate {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    Ok((status, Json(res)))
}

/// Wait for a run to finish.
///
/// Long-polls until the run reaches a terminal state or `timeout_ms` elapses
/// (earlier while the server shuts down or needs the connection for another
/// client), then returns the run as it is at that moment. Check `status` to
/// see whether it finished; call again to keep waiting.
#[utoipa::path(
    get,
    path = "/v1/runs/{run_id}/wait",
    tag = "runs",
    operation_id = "waitRun",
    params(("run_id" = String, Path, description = "Run id"), WaitRunParams),
    responses(
        (status = 200, description = "The run (terminal unless the wait timed out)", body = Run),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
    )
)]
pub async fn wait_run(
    State(s): State<AppState>,
    signal: Option<Extension<YieldSignal>>,
    ApiPath(run_id): ApiPath<String>,
    ApiQuery(params): ApiQuery<WaitRunParams>,
) -> ApiResult<Json<Run>> {
    let timeout = Duration::from_millis(params.timeout_ms.unwrap_or(30_000).min(60_000));
    let interrupt = yield_requested(signal.map(|Extension(s)| s));
    Ok(Json(
        s.engine.wait_run_until(&run_id, timeout, interrupt).await?,
    ))
}

/// Wait for any of several runs to finish.
///
/// Long-polls until at least one of the listed runs is terminal, `timeout_ms`
/// elapses, the server begins to shut down or needs the connection for
/// another client, then returns every listed run
/// that is terminal at that moment (with its output or error) and every
/// listed id that does not exist. Returns at once if any listed run is
/// already terminal or missing; after a timeout both lists may be empty.
/// Waiting for many runs this way needs a single connection instead of one
/// `waitRun` long-poll each: remove the reported ids and call again with the
/// rest. A response carries at most about 16 MiB of run payloads; further
/// terminal runs are reported by the next call, which then returns at once.
/// The server also holds only so many large responses in memory at once:
/// while it is busy handing out tasks and other finished runs, terminal runs
/// are held back until it has room (missing ids are still reported at once).
#[utoipa::path(
    post,
    path = "/v1/runs/wait",
    tag = "runs",
    operation_id = "waitRuns",
    request_body = WaitRunsRequest,
    responses(
        (status = 200, description = "The terminal and the missing runs among `run_ids` (both empty if the wait timed out)", body = WaitRunsResponse),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
    )
)]
pub async fn wait_runs(
    State(s): State<AppState>,
    signal: Option<Extension<YieldSignal>>,
    ApiJson(req): ApiJson<WaitRunsRequest>,
) -> ApiResult<SizedJson<WaitRunsResponse>> {
    let interrupt = yield_requested(signal.map(|Extension(s)| s));
    Ok(SizedJson(s.engine.wait_runs_until(req, interrupt).await?))
}
