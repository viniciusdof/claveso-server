use axum::Json;
use axum::extract::State;
use claveso_protocol::{ApiResponse, ServerInfo};

use crate::state::AppState;

#[utoipa::path(
    get,
    path = "/api/v1/info",
    operation_id = "getServerInfo",
    summary = "Discover server capabilities",
    description = "Returns server version, active API and Connect protocol versions, supported transcode profiles, and enabled capabilities.",
    tag = "system",
    responses(
        (status = 200, description = "Server capabilities and metadata", body = ApiResponse<ServerInfo>)
    )
)]
pub async fn server_info(State(state): State<AppState>) -> Json<ApiResponse<ServerInfo>> {
    Json(ApiResponse::new(state.server_info()))
}
