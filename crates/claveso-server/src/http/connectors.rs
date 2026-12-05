use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use claveso_protocol::{
    ApiResponse, AuthorizeResponse, Connection, ConnectorInfo, UpdateConnectionRequest,
};

use crate::auth::AuthUser;
use crate::http::error::{HttpError, field_error};
use crate::state::AppState;

#[utoipa::path(
    get,
    path = "/api/v1/connectors",
    operation_id = "listConnectors",
    summary = "List enabled connectors",
    description = "Connectors the operator enabled, with their capabilities, account kind and user settings schema.",
    tag = "connectors",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Enabled connectors", body = ApiResponse<Vec<ConnectorInfo>>),
        (status = 401, description = "Missing, invalid or revoked token", body = claveso_protocol::ApiErrorResponse)
    )
)]
pub async fn list_connectors(
    State(state): State<AppState>,
    _user: AuthUser,
) -> Json<ApiResponse<Vec<ConnectorInfo>>> {
    Json(ApiResponse::new(state.connectors().user_facing()))
}

#[utoipa::path(
    get,
    path = "/api/v1/me/connections",
    operation_id = "listConnections",
    summary = "List the user's linked accounts",
    tag = "connectors",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Linked accounts", body = ApiResponse<Vec<Connection>>),
        (status = 401, description = "Missing, invalid or revoked token", body = claveso_protocol::ApiErrorResponse)
    )
)]
pub async fn list_connections(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<ApiResponse<Vec<Connection>>>, HttpError> {
    Ok(Json(ApiResponse::new(
        state.connectors().connections(user.user_id).await?,
    )))
}

#[utoipa::path(
    put,
    path = "/api/v1/me/connections/{id}",
    operation_id = "updateConnection",
    summary = "Link, relink or reconfigure one account",
    description = "Supplying a token links the account through the connector. Settings and the listen toggle may be sent alone.",
    tag = "connectors",
    security(("bearer_auth" = [])),
    params(("id" = String, Path, description = "Connector id")),
    request_body = UpdateConnectionRequest,
    responses(
        (status = 200, description = "Updated account", body = ApiResponse<Connection>),
        (status = 401, description = "Missing, invalid or revoked token", body = claveso_protocol::ApiErrorResponse),
        (status = 404, description = "Unknown connector or account", body = claveso_protocol::ApiErrorResponse),
        (status = 409, description = "Connector disabled or incompatible", body = claveso_protocol::ApiErrorResponse),
        (status = 422, description = "Invalid settings or rejected token", body = claveso_protocol::ApiErrorResponse)
    )
)]
pub async fn update_connection(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<String>, PathRejection>,
    body: Result<Json<UpdateConnectionRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<Connection>>, HttpError> {
    let id = id?.0;
    let Json(request) = body?;
    if request
        .token
        .as_deref()
        .is_some_and(|token| token.trim().is_empty())
    {
        return Err(HttpError::validation(vec![field_error(
            "token",
            "required",
            "Must not be empty",
        )]));
    }
    let connection = state
        .connectors()
        .update_connection(user.user_id, &id, &request)
        .await?;
    Ok(Json(ApiResponse::new(connection)))
}

#[utoipa::path(
    delete,
    path = "/api/v1/me/connections/{id}",
    operation_id = "unlinkConnection",
    summary = "Unlink one account",
    tag = "connectors",
    security(("bearer_auth" = [])),
    params(("id" = String, Path, description = "Connector id")),
    responses(
        (status = 204, description = "Account unlinked"),
        (status = 401, description = "Missing, invalid or revoked token", body = claveso_protocol::ApiErrorResponse),
        (status = 404, description = "No such linked account", body = claveso_protocol::ApiErrorResponse)
    )
)]
pub async fn unlink_connection(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<String>, PathRejection>,
) -> Result<StatusCode, HttpError> {
    let id = id?.0;
    if state.connectors().unlink(user.user_id, &id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(HttpError::not_found("Account not linked"))
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/me/connections/{id}/authorize",
    operation_id = "authorizeConnection",
    summary = "Start an OAuth link",
    description = "Returns the service URL the user must visit. The callback is handled by `/account`.",
    tag = "connectors",
    security(("bearer_auth" = [])),
    params(("id" = String, Path, description = "Connector id")),
    responses(
        (status = 200, description = "Authorization URL", body = ApiResponse<AuthorizeResponse>),
        (status = 401, description = "Missing, invalid or revoked token", body = claveso_protocol::ApiErrorResponse),
        (status = 404, description = "Unknown connector", body = claveso_protocol::ApiErrorResponse),
        (status = 409, description = "Connector disabled, not OAuth or missing public URL", body = claveso_protocol::ApiErrorResponse)
    )
)]
pub async fn authorize_connection(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<String>, PathRejection>,
) -> Result<Json<ApiResponse<AuthorizeResponse>>, HttpError> {
    let url = state.connectors().authorize(user.user_id, &id?.0)?;
    Ok(Json(ApiResponse::new(AuthorizeResponse { url })))
}
