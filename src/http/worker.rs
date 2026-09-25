//! Worker protocol endpoints: polling, heartbeats and lease-authenticated
//! state transitions. These are used by SDK workers, not by end users.

use axum::extract::State;
use axum::{Extension, Json};

use super::AppState;
use super::error::{ApiResult, BadRequest, Conflict, NotFound, Unauthorized};
use super::extract::{ApiJson, ApiPath};
use super::json::SizedJson;
use super::serve::{YieldSignal, yield_requested};
use crate::model::*;

/// Poll for tasks.
///
/// Leases up to `max_tasks` runnable runs of the given workflows on `queue`.
/// Long-polls for up to `wait_ms` when nothing is runnable; answers earlier
/// without tasks while the server shuts down or needs the connection for
/// another client (poll again after a short pause). Every returned task
/// carries a `lease_id` that must be presented on all subsequent calls for that
/// run and must be kept alive with `heartbeat` (or any lease-authenticated call).
#[utoipa::path(
    post,
    path = "/v1/worker/poll",
    tag = "worker",
    operation_id = "pollTasks",
    request_body = PollRequest,
    responses(
        (status = 200, description = "Leased tasks (empty if the long-poll timed out or ended early)", body = PollResponse),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
    )
)]
pub async fn poll(
    State(s): State<AppState>,
    signal: Option<Extension<YieldSignal>>,
    ApiJson(req): ApiJson<PollRequest>,
) -> ApiResult<SizedJson<PollResponse>> {
    let interrupt = yield_requested(signal.map(|Extension(s)| s));
    Ok(SizedJson(s.engine.poll_until(req, interrupt).await?))
}

/// Extend leases.
///
/// Extends every listed lease that is still valid. Leases reported with
/// `ok: false` are lost (cancelled, timed out, deleted or re-leased); the worker
/// must abort executing those runs.
#[utoipa::path(
    post,
    path = "/v1/worker/heartbeat",
    tag = "worker",
    operation_id = "heartbeat",
    request_body = HeartbeatRequest,
    responses(
        (status = 200, description = "Per-lease results", body = HeartbeatResponse),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
    )
)]
pub async fn heartbeat(
    State(s): State<AppState>,
    ApiJson(req): ApiJson<HeartbeatRequest>,
) -> ApiResult<Json<HeartbeatResponse>> {
    Ok(Json(s.engine.heartbeat(req).await?))
}

/// Record a successful step.
///
/// Idempotent: if the step already completed, the stored step is returned
/// unchanged and its `output` must be used by the caller.
#[utoipa::path(
    post,
    path = "/v1/runs/{run_id}/steps/complete",
    tag = "worker",
    operation_id = "completeStep",
    params(("run_id" = String, Path, description = "Run id")),
    request_body = CompleteStepRequest,
    responses(
        (status = 200, description = "The recorded step", body = Step),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
        (status = 409, response = Conflict),
    )
)]
pub async fn complete_step(
    State(s): State<AppState>,
    ApiPath(run_id): ApiPath<String>,
    ApiJson(req): ApiJson<CompleteStepRequest>,
) -> ApiResult<Json<Step>> {
    Ok(Json(s.engine.complete_step(&run_id, req).await?))
}

/// Record a failed step attempt.
///
/// With `retry_delay_ms` the step becomes `retrying` and the run should be
/// suspended; it becomes runnable again when the delay elapses. Without it the
/// step fails permanently.
#[utoipa::path(
    post,
    path = "/v1/runs/{run_id}/steps/fail",
    tag = "worker",
    operation_id = "failStep",
    params(("run_id" = String, Path, description = "Run id")),
    request_body = FailStepRequest,
    responses(
        (status = 200, description = "The recorded step", body = Step),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
        (status = 409, response = Conflict),
    )
)]
pub async fn fail_step(
    State(s): State<AppState>,
    ApiPath(run_id): ApiPath<String>,
    ApiJson(req): ApiJson<FailStepRequest>,
) -> ApiResult<Json<Step>> {
    Ok(Json(s.engine.fail_step(&run_id, req).await?))
}

/// Start (or look up) a durable sleep step.
///
/// Returns the step: `completed` if the wake-up time has already passed,
/// otherwise `waiting` with `wake_at`. Idempotent per step key.
#[utoipa::path(
    post,
    path = "/v1/runs/{run_id}/steps/sleep",
    tag = "worker",
    operation_id = "sleepStep",
    params(("run_id" = String, Path, description = "Run id")),
    request_body = SleepStepRequest,
    responses(
        (status = 200, description = "The sleep step", body = Step),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
        (status = 409, response = Conflict),
    )
)]
pub async fn sleep_step(
    State(s): State<AppState>,
    ApiPath(run_id): ApiPath<String>,
    ApiJson(req): ApiJson<SleepStepRequest>,
) -> ApiResult<Json<Step>> {
    Ok(Json(s.engine.sleep_step(&run_id, req).await?))
}

/// Start (or look up) a signal wait step.
///
/// Consumes the oldest buffered signal with the given name if there is one
/// (step `completed` with the payload as `output`); otherwise returns the step
/// `waiting`. Idempotent per step key.
#[utoipa::path(
    post,
    path = "/v1/runs/{run_id}/steps/wait-signal",
    tag = "worker",
    operation_id = "waitSignalStep",
    params(("run_id" = String, Path, description = "Run id")),
    request_body = WaitSignalStepRequest,
    responses(
        (status = 200, description = "The signal step", body = Step),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
        (status = 409, response = Conflict),
    )
)]
pub async fn wait_signal_step(
    State(s): State<AppState>,
    ApiPath(run_id): ApiPath<String>,
    ApiJson(req): ApiJson<WaitSignalStepRequest>,
) -> ApiResult<Json<Step>> {
    Ok(Json(s.engine.wait_signal_step(&run_id, req).await?))
}

/// Start (or look up) a child run step.
///
/// Creates the child run on first call and returns the step `waiting` with
/// `child_run_id`. When the child finishes, the step becomes `completed` (child
/// output) or `failed` (child error) and the parent is woken. Idempotent per step key.
#[utoipa::path(
    post,
    path = "/v1/runs/{run_id}/steps/invoke",
    tag = "worker",
    operation_id = "invokeStep",
    params(("run_id" = String, Path, description = "Run id")),
    request_body = InvokeStepRequest,
    responses(
        (status = 200, description = "The invoke step", body = Step),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
        (status = 409, response = Conflict),
    )
)]
pub async fn invoke_step(
    State(s): State<AppState>,
    ApiPath(run_id): ApiPath<String>,
    ApiJson(req): ApiJson<InvokeStepRequest>,
) -> ApiResult<Json<Step>> {
    Ok(Json(s.engine.invoke_step(&run_id, req).await?))
}

/// Suspend a run.
///
/// Releases the lease because the workflow cannot make progress until a timer,
/// retry back-off, signal or child run resolves. The server computes the
/// wake-up time from the run's waiting / retrying steps.
#[utoipa::path(
    post,
    path = "/v1/runs/{run_id}/suspend",
    tag = "worker",
    operation_id = "suspendRun",
    params(("run_id" = String, Path, description = "Run id")),
    request_body = LeaseRequest,
    responses(
        (status = 200, description = "The suspended run", body = RunSummary),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
        (status = 409, response = Conflict),
    )
)]
pub async fn suspend_run(
    State(s): State<AppState>,
    ApiPath(run_id): ApiPath<String>,
    ApiJson(req): ApiJson<LeaseRequest>,
) -> ApiResult<Json<RunSummary>> {
    Ok(Json(s.engine.suspend_run(&run_id, req).await?))
}

/// Complete a run with its return value.
#[utoipa::path(
    post,
    path = "/v1/runs/{run_id}/complete",
    tag = "worker",
    operation_id = "completeRun",
    params(("run_id" = String, Path, description = "Run id")),
    request_body = CompleteRunRequest,
    responses(
        (status = 200, description = "The completed run", body = RunSummary),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
        (status = 409, response = Conflict),
    )
)]
pub async fn complete_run(
    State(s): State<AppState>,
    ApiPath(run_id): ApiPath<String>,
    ApiJson(req): ApiJson<CompleteRunRequest>,
) -> ApiResult<Json<RunSummary>> {
    Ok(Json(s.engine.complete_run(&run_id, req).await?))
}

/// Fail a run.
#[utoipa::path(
    post,
    path = "/v1/runs/{run_id}/fail",
    tag = "worker",
    operation_id = "failRun",
    params(("run_id" = String, Path, description = "Run id")),
    request_body = FailRunRequest,
    responses(
        (status = 200, description = "The failed run", body = RunSummary),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
        (status = 409, response = Conflict),
    )
)]
pub async fn fail_run(
    State(s): State<AppState>,
    ApiPath(run_id): ApiPath<String>,
    ApiJson(req): ApiJson<FailRunRequest>,
) -> ApiResult<Json<RunSummary>> {
    Ok(Json(s.engine.fail_run(&run_id, req).await?))
}

/// Give a run back without finishing it.
///
/// Used by workers that shut down gracefully: the run becomes `pending` again
/// (after `delay_ms`) and resumes from its checkpoints on the next worker.
#[utoipa::path(
    post,
    path = "/v1/runs/{run_id}/release",
    tag = "worker",
    operation_id = "releaseRun",
    params(("run_id" = String, Path, description = "Run id")),
    request_body = ReleaseRunRequest,
    responses(
        (status = 200, description = "The released run", body = RunSummary),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
        (status = 409, response = Conflict),
    )
)]
pub async fn release_run(
    State(s): State<AppState>,
    ApiPath(run_id): ApiPath<String>,
    ApiJson(req): ApiJson<ReleaseRunRequest>,
) -> ApiResult<Json<RunSummary>> {
    Ok(Json(s.engine.release_run(&run_id, req).await?))
}

/// Deregister a worker that is shutting down.
///
/// Every run still leased to `worker_id` becomes `pending` again at once
/// (event `run.released` with reason `worker deregistered`), polls of this
/// worker still in flight lease nothing more, and the worker disappears from
/// the worker list. Workers call this at the end of a graceful shutdown so
/// that runs leased to a poll they abandoned do not wait for their lease to
/// expire. Worker ids must therefore be unique per worker process.
#[utoipa::path(
    post,
    path = "/v1/worker/deregister",
    tag = "worker",
    operation_id = "deregisterWorker",
    request_body = DeregisterWorkerRequest,
    responses(
        (status = 200, description = "The runs that were released", body = DeregisterWorkerResponse),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
    )
)]
pub async fn deregister_worker(
    State(s): State<AppState>,
    ApiJson(req): ApiJson<DeregisterWorkerRequest>,
) -> ApiResult<Json<DeregisterWorkerResponse>> {
    Ok(Json(s.engine.deregister_worker(req).await?))
}
