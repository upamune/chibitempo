//! Cron schedule endpoints.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;

use super::AppState;
use super::error::{ApiResult, BadRequest, InsufficientStorage, NotFound, Unauthorized};
use super::extract::{ApiJson, ApiPath, OptionalJson};
use crate::model::*;

/// Create or replace a schedule.
///
/// Idempotent upsert keyed by `schedule_id`, so workers can declare their
/// schedules on every start-up. Changing `cron` or `timezone` recomputes the
/// next fire time; re-submitting an unchanged definition keeps it. Omitting
/// `paused` keeps the current paused state.
#[utoipa::path(
    put,
    path = "/v1/schedules/{schedule_id}",
    tag = "schedules",
    operation_id = "upsertSchedule",
    params(("schedule_id" = String, Path, description = "Schedule id (1-128 chars of `A-Za-z0-9._:-`)", pattern = "^[A-Za-z0-9._:-]{1,128}$")),
    request_body = UpsertScheduleRequest,
    responses(
        (status = 201, description = "Schedule created", body = Schedule),
        (status = 200, description = "Schedule updated", body = Schedule),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
    )
)]
pub async fn upsert_schedule(
    State(s): State<AppState>,
    ApiPath(id): ApiPath<String>,
    ApiJson(req): ApiJson<UpsertScheduleRequest>,
) -> ApiResult<(StatusCode, Json<Schedule>)> {
    let (schedule, created) = s.engine.upsert_schedule(&id, req).await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(schedule)))
}

/// List schedules.
#[utoipa::path(
    get,
    path = "/v1/schedules",
    tag = "schedules",
    operation_id = "listSchedules",
    responses(
        (status = 200, description = "All schedules", body = ScheduleList),
        (status = 401, response = Unauthorized),
    )
)]
pub async fn list_schedules(State(s): State<AppState>) -> ApiResult<Json<ScheduleList>> {
    Ok(Json(s.engine.list_schedules().await?))
}

/// Get a schedule.
#[utoipa::path(
    get,
    path = "/v1/schedules/{schedule_id}",
    tag = "schedules",
    operation_id = "getSchedule",
    params(("schedule_id" = String, Path, description = "Schedule id (1-128 chars of `A-Za-z0-9._:-`)", pattern = "^[A-Za-z0-9._:-]{1,128}$")),
    responses(
        (status = 200, description = "The schedule", body = Schedule),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
    )
)]
pub async fn get_schedule(
    State(s): State<AppState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<Schedule>> {
    Ok(Json(s.engine.get_schedule(&id).await?))
}

/// Delete a schedule. Runs it already started are not affected.
#[utoipa::path(
    delete,
    path = "/v1/schedules/{schedule_id}",
    tag = "schedules",
    operation_id = "deleteSchedule",
    params(("schedule_id" = String, Path, description = "Schedule id (1-128 chars of `A-Za-z0-9._:-`)", pattern = "^[A-Za-z0-9._:-]{1,128}$")),
    responses(
        (status = 204, description = "Deleted"),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
    )
)]
pub async fn delete_schedule(
    State(s): State<AppState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<StatusCode> {
    s.engine.delete_schedule(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Pause a schedule.
///
/// Stops firing until the schedule is resumed. Idempotent. An optional
/// `reason` is kept in the schedule's `paused_reason` until it is resumed.
#[utoipa::path(
    post,
    path = "/v1/schedules/{schedule_id}/pause",
    tag = "schedules",
    operation_id = "pauseSchedule",
    params(("schedule_id" = String, Path, description = "Schedule id (1-128 chars of `A-Za-z0-9._:-`)", pattern = "^[A-Za-z0-9._:-]{1,128}$")),
    request_body(content = Option<PauseScheduleRequest>, description = "Optional reason for pausing"),
    responses(
        (status = 200, description = "The paused schedule", body = Schedule),
        (status = 400, response = BadRequest),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
    )
)]
pub async fn pause_schedule(
    State(s): State<AppState>,
    ApiPath(id): ApiPath<String>,
    OptionalJson(req): OptionalJson<PauseScheduleRequest>,
) -> ApiResult<Json<Schedule>> {
    Ok(Json(s.engine.pause_schedule(&id, req).await?))
}

/// Resume a paused schedule. Firings missed while paused are not caught up.
#[utoipa::path(
    post,
    path = "/v1/schedules/{schedule_id}/resume",
    tag = "schedules",
    operation_id = "resumeSchedule",
    params(("schedule_id" = String, Path, description = "Schedule id (1-128 chars of `A-Za-z0-9._:-`)", pattern = "^[A-Za-z0-9._:-]{1,128}$")),
    responses(
        (status = 200, description = "The resumed schedule", body = Schedule),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
    )
)]
pub async fn resume_schedule(
    State(s): State<AppState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<Schedule>> {
    Ok(Json(s.engine.resume_schedule(&id).await?))
}

/// Trigger a schedule now.
///
/// Starts a run from the schedule's definition immediately, regardless of the
/// cron expression, paused state or overlap policy.
///
/// Refused with `507 insufficient_storage` while the free space of the
/// server's disk is below its `--min-free-disk` watermark.
#[utoipa::path(
    post,
    path = "/v1/schedules/{schedule_id}/trigger",
    tag = "schedules",
    operation_id = "triggerSchedule",
    params(("schedule_id" = String, Path, description = "Schedule id (1-128 chars of `A-Za-z0-9._:-`)", pattern = "^[A-Za-z0-9._:-]{1,128}$")),
    responses(
        (status = 201, description = "Run started", body = StartRunResponse),
        (status = 401, response = Unauthorized),
        (status = 404, response = NotFound),
        (status = 507, response = InsufficientStorage),
    )
)]
pub async fn trigger_schedule(
    State(s): State<AppState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<(StatusCode, Json<StartRunResponse>)> {
    Ok((
        StatusCode::CREATED,
        Json(s.engine.trigger_schedule(&id).await?),
    ))
}
