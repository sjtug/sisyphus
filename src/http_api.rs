use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::manager::{ControlError, Manager};

#[derive(Clone)]
pub struct ApiState {
    pub manager: Arc<Manager>,
    pub shutdown_tx: watch::Sender<bool>,
}

#[derive(Debug, Deserialize)]
struct WorkerQuery {
    name: String,
    #[serde(default)]
    force: bool,
}

#[derive(Debug, Serialize)]
struct ErrorBody {
    error: String,
}

#[derive(Debug, Serialize)]
struct OkBody {
    ok: bool,
}

/// Public read-only router mounted on bridge-facing TCP (`172.31.0.1:7001`).
///
/// Serves ONLY `GET /sisyphus/v1/manager/summary` (plus the backwards-compatible alias
/// `GET /lug/v1/manager/summary`) and explicitly rejects any `/sisyphus/v1/admin/*` or
/// `/lug/v1/admin/*` request with `403 Forbidden`.
pub fn public_router(state: ApiState) -> Router {
    Router::new()
        .route("/sisyphus/v1/manager/summary", get(get_summary))
        .route("/lug/v1/manager/summary", get(get_summary))
        .route("/sisyphus/v1/admin", any(reject_admin))
        .route("/sisyphus/v1/admin/{*rest}", any(reject_admin))
        .route("/lug/v1/admin", any(reject_admin))
        .route("/lug/v1/admin/{*rest}", any(reject_admin))
        .with_state(state)
}

/// Full admin router mounted ONLY on the root-owned `0600` Unix socket
/// (`/run/sisyphus/sisyphus.sock`) (or explicit admin/local listener).
pub fn admin_router(state: ApiState) -> Router {
    Router::new()
        .route("/sisyphus/v1/manager/summary", get(get_summary))
        .route("/lug/v1/manager/summary", get(get_summary))
        .route("/sisyphus/v1/admin/manager/detail", get(get_detail))
        .route("/sisyphus/v1/admin/manager/start", post(start_manager))
        .route("/sisyphus/v1/admin/manager/stop", post(stop_manager))
        .route("/sisyphus/v1/admin/manager/reload", post(reload_manager))
        .route("/sisyphus/v1/admin/manager", delete(exit_manager))
        .route("/sisyphus/v1/admin/workers", get(list_workers))
        .route("/sisyphus/v1/admin/worker", get(get_worker))
        .route("/sisyphus/v1/admin/worker/start", post(start_worker))
        .route("/sisyphus/v1/admin/worker/stop", post(stop_worker))
        .route("/sisyphus/v1/admin/worker/restart", post(restart_worker))
        .with_state(state)
}

/// Prometheus exporter router serving `GET /metrics`.
pub fn exporter_router(manager: Arc<Manager>) -> Router {
    Router::new()
        .route("/metrics", get(get_metrics))
        .with_state(manager)
}

async fn reject_admin() -> impl IntoResponse {
    (
        StatusCode::FORBIDDEN,
        Json(ErrorBody {
            error: "admin API is disabled on this listener; use the local admin Unix socket"
                .to_owned(),
        }),
    )
}

async fn get_summary(State(state): State<ApiState>) -> impl IntoResponse {
    Json(state.manager.summary())
}

async fn get_detail(State(state): State<ApiState>) -> impl IntoResponse {
    Json(state.manager.detail())
}

async fn start_manager(State(state): State<ApiState>) -> impl IntoResponse {
    state.manager.resume().await;
    Json(OkBody { ok: true })
}

async fn stop_manager(State(state): State<ApiState>) -> impl IntoResponse {
    state.manager.pause().await;
    Json(OkBody { ok: true })
}

async fn reload_manager(State(state): State<ApiState>) -> Response {
    match state.manager.reload_from_file().await {
        Ok(summary) => (StatusCode::OK, Json(summary)).into_response(),
        Err(err) => control_error_response(err),
    }
}

async fn exit_manager(State(state): State<ApiState>) -> impl IntoResponse {
    let _ = state.shutdown_tx.send(true);
    Json(OkBody { ok: true })
}

async fn list_workers(State(state): State<ApiState>) -> impl IntoResponse {
    Json(state.manager.list_workers())
}

async fn get_worker(State(state): State<ApiState>, Query(query): Query<WorkerQuery>) -> Response {
    match state.manager.get_worker(&query.name) {
        Some(detail) => (StatusCode::OK, Json(detail)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(ErrorBody {
                error: format!("worker {:?} not found", query.name),
            }),
        )
            .into_response(),
    }
}

async fn start_worker(State(state): State<ApiState>, Query(query): Query<WorkerQuery>) -> Response {
    match state.manager.trigger_worker(&query.name, query.force).await {
        Ok(detail) => (StatusCode::OK, Json(detail)).into_response(),
        Err(err) => control_error_response(err),
    }
}

async fn stop_worker(State(state): State<ApiState>, Query(query): Query<WorkerQuery>) -> Response {
    match state.manager.stop_worker(&query.name).await {
        Ok(detail) => (StatusCode::OK, Json(detail)).into_response(),
        Err(err) => control_error_response(err),
    }
}

async fn restart_worker(
    State(state): State<ApiState>,
    Query(query): Query<WorkerQuery>,
) -> Response {
    match state.manager.restart_worker(&query.name, query.force).await {
        Ok(detail) => (StatusCode::OK, Json(detail)).into_response(),
        Err(err) => control_error_response(err),
    }
}

async fn get_metrics(State(manager): State<Arc<Manager>>) -> Response {
    match manager.metrics().encode_text() {
        Ok(body) => (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
            )],
            body,
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to encode metrics: {err}"),
        )
            .into_response(),
    }
}

fn control_error_response(err: ControlError) -> Response {
    let status = match &err {
        ControlError::NotFound(_) => StatusCode::NOT_FOUND,
        ControlError::NotExecutable(_) => StatusCode::BAD_REQUEST,
        ControlError::AlreadyRunning(_) => StatusCode::CONFLICT,
        ControlError::ReloadFailed(_) => StatusCode::BAD_REQUEST,
        ControlError::Backend(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (
        status,
        Json(ErrorBody {
            error: err.to_string(),
        }),
    )
        .into_response()
}
