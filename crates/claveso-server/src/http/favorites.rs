use axum::Json;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use claveso_protocol::{
    ApiErrorResponse, ApiResponse, Favorite, FavoriteKind, Id, Page, PageQuery,
};

use super::catalog::page_request;
use crate::auth::AuthUser;
use crate::http::error::HttpError;
use crate::state::AppState;

#[utoipa::path(
    get,
    path = "/api/v1/me/favorites",
    operation_id = "listFavorites",
    summary = "List the user's favorites",
    description = "Tracks, albums and artists mixed, newest first.",
    tag = "favorites",
    security(("bearer_auth" = [])),
    params(PageQuery),
    responses(
        (status = 200, description = "One page of favorites", body = ApiResponse<Page<Favorite>>),
        (status = 400, description = "Malformed query string", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 422, description = "Invalid paging", body = ApiErrorResponse)
    )
)]
pub async fn list(
    State(state): State<AppState>,
    user: AuthUser,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<Page<Favorite>>>, HttpError> {
    let Query(query) = query?;
    let page = state
        .catalog()
        .favorites(user.user_id, page_request(query.offset, query.limit)?)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    Ok(Json(ApiResponse::new(page)))
}

#[utoipa::path(
    put,
    path = "/api/v1/me/favorites/{kind}/{id}",
    operation_id = "addFavorite",
    summary = "Favorite a track, album or artist",
    tag = "favorites",
    security(("bearer_auth" = [])),
    params(
        ("kind" = FavoriteKind, Path, description = "What to favorite"),
        ("id" = Id, Path, description = "Track, album or artist id")
    ),
    responses(
        (status = 204, description = "Favorited"),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such item in the user's libraries", body = ApiErrorResponse)
    )
)]
pub async fn add(
    State(state): State<AppState>,
    user: AuthUser,
    path: Result<Path<(FavoriteKind, Id)>, PathRejection>,
) -> Result<StatusCode, HttpError> {
    let Path((kind, id)) = path?;
    match state.catalog().favorite(user.user_id, kind, id.get()).await {
        Ok(true) => {
            state.metrics().favorite(kind.as_str(), "added");
            Ok(StatusCode::NO_CONTENT)
        }
        Ok(false) => Err(HttpError::not_found("Favorite target not found")),
        Err(err) => Err(HttpError::internal(&err)),
    }
}

#[utoipa::path(
    delete,
    path = "/api/v1/me/favorites/{kind}/{id}",
    operation_id = "removeFavorite",
    summary = "Remove a favorite",
    tag = "favorites",
    security(("bearer_auth" = [])),
    params(
        ("kind" = FavoriteKind, Path, description = "What to unfavorite"),
        ("id" = Id, Path, description = "Track, album or artist id")
    ),
    responses(
        (status = 204, description = "Removed"),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse)
    )
)]
pub async fn remove(
    State(state): State<AppState>,
    user: AuthUser,
    path: Result<Path<(FavoriteKind, Id)>, PathRejection>,
) -> Result<StatusCode, HttpError> {
    let Path((kind, id)) = path?;
    state
        .catalog()
        .unfavorite(user.user_id, kind, id.get())
        .await
        .map_err(|err| HttpError::internal(&err))?;
    state.metrics().favorite(kind.as_str(), "removed");
    Ok(StatusCode::NO_CONTENT)
}
