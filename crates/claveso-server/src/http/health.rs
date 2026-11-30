use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use claveso_protocol::{HealthResponse, HealthStatus};

use crate::state::AppState;

#[utoipa::path(
    get,
    path = "/healthz",
    operation_id = "getHealth",
    summary = "Liveness probe",
    description = "Returns 200 OK whenever the server process is alive.",
    tag = "system",
    responses(
        (status = 200, description = "Server process is alive", body = HealthResponse)
    )
)]
pub async fn healthz() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: HealthStatus::Ok,
    })
}

#[utoipa::path(
    get,
    path = "/readyz",
    operation_id = "getReadiness",
    summary = "Readiness probe",
    description = "Returns 200 OK when the server can accept traffic, or 503 while starting up or draining.",
    tag = "system",
    responses(
        (status = 200, description = "Server is ready to serve requests", body = HealthResponse),
        (status = 503, description = "Server is not ready or is shutting down", body = HealthResponse)
    )
)]
pub async fn readyz(State(state): State<AppState>) -> (StatusCode, Json<HealthResponse>) {
    if state.is_ready() {
        (
            StatusCode::OK,
            Json(HealthResponse {
                status: HealthStatus::Ok,
            }),
        )
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(HealthResponse {
                status: HealthStatus::Unavailable,
            }),
        )
    }
}
