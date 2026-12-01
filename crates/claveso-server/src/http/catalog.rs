use crate::auth::AuthUser;
use crate::catalog::PageRequest;
use crate::http::error::{HttpError, field_error};
use crate::state::AppState;
use axum::Json;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use claveso_protocol::{
    Album, AlbumDetail, ApiErrorResponse, ApiResponse, Artist, ArtistDetail, Id, Page,
    SearchResults, Track,
};
use serde::Deserialize;
use utoipa::IntoParams;

const DEFAULT_PAGE_LIMIT: i64 = 50;
const MAX_PAGE_LIMIT: i64 = 500;
const DEFAULT_SEARCH_LIMIT: i64 = 20;
const MAX_SEARCH_LIMIT: i64 = 100;
const MAX_QUERY_CHARS: usize = 200;

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListParams {
    /// Only items from this library.
    library_id: Option<Id>,
    /// Index of the first item; defaults to 0.
    offset: Option<i64>,
    /// Items per page, 1 to 500; defaults to 50.
    limit: Option<i64>,
}

impl ListParams {
    fn page(&self) -> Result<PageRequest, HttpError> {
        let offset = self.offset.unwrap_or(0);
        let limit = self.limit.unwrap_or(DEFAULT_PAGE_LIMIT);
        let mut details = Vec::new();
        if offset < 0 {
            details.push(field_error("offset", "out_of_range", "Must be at least 0"));
        }
        if !(1..=MAX_PAGE_LIMIT).contains(&limit) {
            details.push(field_error("limit", "out_of_range", "Must be 1 to 500"));
        }
        if details.is_empty() {
            Ok(PageRequest { offset, limit })
        } else {
            Err(HttpError::validation(details))
        }
    }
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SearchParams {
    /// Words to look for in names and titles; each matches as a prefix.
    q: String,
    /// Only items from this library.
    library_id: Option<Id>,
    /// Maximum results per kind, 1 to 100; defaults to 20.
    limit: Option<i64>,
}

#[utoipa::path(
    get,
    path = "/api/v1/artists",
    operation_id = "listArtists",
    summary = "List artists",
    description = "Artists with an available track or album in a library the user can access, by sort name.",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(ListParams),
    responses(
        (status = 200, description = "One page of artists", body = ApiResponse<Page<Artist>>),
        (status = 400, description = "Malformed query string", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 422, description = "Invalid paging", body = ApiErrorResponse)
    )
)]
pub async fn list_artists(
    State(state): State<AppState>,
    user: AuthUser,
    params: Result<Query<ListParams>, QueryRejection>,
) -> Result<Json<ApiResponse<Page<Artist>>>, HttpError> {
    let Query(params) = params?;
    let page = state
        .catalog()
        .artists(user.user_id, params.library_id.map(Id::get), params.page()?)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    Ok(Json(ApiResponse::new(page)))
}

#[utoipa::path(
    get,
    path = "/api/v1/artists/{id}",
    operation_id = "getArtist",
    summary = "Get an artist and their albums",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Artist id")),
    responses(
        (status = 200, description = "The artist", body = ApiResponse<ArtistDetail>),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such artist in the user's libraries", body = ApiErrorResponse)
    )
)]
pub async fn get_artist(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
) -> Result<Json<ApiResponse<ArtistDetail>>, HttpError> {
    found(
        state.catalog().artist(user.user_id, id?.0.get()).await,
        "Artist",
    )
}

#[utoipa::path(
    get,
    path = "/api/v1/albums",
    operation_id = "listAlbums",
    summary = "List albums",
    description = "Available albums in the libraries the user can access, by sort title.",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(ListParams),
    responses(
        (status = 200, description = "One page of albums", body = ApiResponse<Page<Album>>),
        (status = 400, description = "Malformed query string", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 422, description = "Invalid paging", body = ApiErrorResponse)
    )
)]
pub async fn list_albums(
    State(state): State<AppState>,
    user: AuthUser,
    params: Result<Query<ListParams>, QueryRejection>,
) -> Result<Json<ApiResponse<Page<Album>>>, HttpError> {
    let Query(params) = params?;
    let page = state
        .catalog()
        .albums(user.user_id, params.library_id.map(Id::get), params.page()?)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    Ok(Json(ApiResponse::new(page)))
}

#[utoipa::path(
    get,
    path = "/api/v1/albums/{id}",
    operation_id = "getAlbum",
    summary = "Get an album and its tracks",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Album id")),
    responses(
        (status = 200, description = "The album", body = ApiResponse<AlbumDetail>),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such album in the user's libraries", body = ApiErrorResponse)
    )
)]
pub async fn get_album(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
) -> Result<Json<ApiResponse<AlbumDetail>>, HttpError> {
    found(
        state.catalog().album(user.user_id, id?.0.get()).await,
        "Album",
    )
}

#[utoipa::path(
    get,
    path = "/api/v1/tracks/{id}",
    operation_id = "getTrack",
    summary = "Get a track",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Track id")),
    responses(
        (status = 200, description = "The track", body = ApiResponse<Track>),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such track in the user's libraries", body = ApiErrorResponse)
    )
)]
pub async fn get_track(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
) -> Result<Json<ApiResponse<Track>>, HttpError> {
    found(
        state.catalog().track(user.user_id, id?.0.get()).await,
        "Track",
    )
}

#[utoipa::path(
    get,
    path = "/api/v1/search",
    operation_id = "search",
    summary = "Search artists, albums and tracks",
    description = "Full-text search over artist names, album titles and artists, and track titles, artists and albums, best matches first. Accents and case are ignored.",
    tag = "catalog",
    security(("bearer_auth" = [])),
    params(SearchParams),
    responses(
        (status = 200, description = "Best matches per kind", body = ApiResponse<SearchResults>),
        (status = 400, description = "Malformed query string", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 422, description = "Empty or too long query, or invalid limit", body = ApiErrorResponse)
    )
)]
pub async fn search(
    State(state): State<AppState>,
    user: AuthUser,
    params: Result<Query<SearchParams>, QueryRejection>,
) -> Result<Json<ApiResponse<SearchResults>>, HttpError> {
    let Query(params) = params?;
    let query = params.q.trim();
    let limit = params.limit.unwrap_or(DEFAULT_SEARCH_LIMIT);
    let mut details = Vec::new();
    if query.is_empty() {
        details.push(field_error("q", "required", "Must not be empty"));
    } else if query.chars().count() > MAX_QUERY_CHARS {
        details.push(field_error(
            "q",
            "too_long",
            "Must be at most 200 characters",
        ));
    }
    if !(1..=MAX_SEARCH_LIMIT).contains(&limit) {
        details.push(field_error("limit", "out_of_range", "Must be 1 to 100"));
    }
    if !details.is_empty() {
        return Err(HttpError::validation(details));
    }
    let results = state
        .catalog()
        .search(user.user_id, params.library_id.map(Id::get), query, limit)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    Ok(Json(ApiResponse::new(results)))
}

fn found<T>(
    result: Result<Option<T>, sqlx::Error>,
    kind: &str,
) -> Result<Json<ApiResponse<T>>, HttpError> {
    match result {
        Ok(Some(item)) => Ok(Json(ApiResponse::new(item))),
        Ok(None) => Err(HttpError::not_found(format!("{kind} not found"))),
        Err(err) => Err(HttpError::internal(&err)),
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use http_body_util::BodyExt as _;
    use lofty::prelude::ItemKey;
    use serde_json::Value;
    use tower::ServiceExt as _;

    use crate::config::Config;
    use crate::db::Database;
    use crate::http::build_router;
    use crate::state::AppState;
    use crate::testing::{TempDir, put};

    async fn get(app: &axum::Router, uri: &str, token: Option<&str>) -> (StatusCode, Value) {
        let mut request = Request::get(uri);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn catalog_routes_validate_authenticate_and_search() {
        let state = AppState::new(Config::default(), Database::open_in_memory().await.unwrap());
        let alice = state
            .auth()
            .create_user("alice", "password", false)
            .await
            .unwrap();
        let dir = TempDir::new();
        let root = dir.child("music");
        put(
            std::path::Path::new(&root),
            "a.flac",
            "silence.flac",
            &[
                (ItemKey::TrackTitle, "Creep"),
                (ItemKey::AlbumTitle, "Pablo Honey"),
            ],
        );
        let id = state.libraries().create("Music", &root).await.unwrap();
        state.libraries().set_access(id, &[alice]).await.unwrap();
        let library = state.libraries().get(id).await.unwrap();
        crate::catalog::scan::scan_library(
            state.db(),
            &library,
            &tokio_util::sync::CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        let (token, _) = state
            .auth()
            .login("alice", "password", "phone")
            .await
            .unwrap();
        let app = build_router(state).unwrap();
        let me = Some(token.as_str());

        assert_eq!(
            get(&app, "/api/v1/albums", None).await.0,
            StatusCode::UNAUTHORIZED
        );
        let (status, body) = get(&app, "/api/v1/albums?limit=0&offset=-1", me).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["details"].as_array().unwrap().len(), 2);
        assert_eq!(
            get(&app, "/api/v1/albums?limit=abc", me).await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            get(&app, "/api/v1/search?q=%20", me).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let (status, body) = get(&app, "/api/v1/tracks/nope", me).await;
        assert_eq!(
            (status, body["error"]["code"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_path"))
        );
        let (status, body) = get(&app, "/api/v1/tracks/1864221539372343296", me).await;
        assert_eq!(
            (status, body["error"]["code"].as_str()),
            (StatusCode::NOT_FOUND, Some("not_found"))
        );

        let (status, body) = get(&app, "/api/v1/search?q=pablo", me).await;
        assert_eq!(status, StatusCode::OK);
        let track = &body["data"]["tracks"][0];
        assert_eq!(track["title"], "Creep");
        assert!(
            track.get("relative_path").is_none(),
            "paths never leave the server"
        );

        let uri = format!("/api/v1/tracks/{}", track["id"].as_str().unwrap());
        assert_eq!(
            get(&app, &uri, me).await.1["data"]["album"]["title"],
            "Pablo Honey"
        );
        let (_, albums) = get(&app, "/api/v1/albums", me).await;
        assert_eq!(albums["data"]["total"], 1);

        let (_, spec) = get(&app, "/api/openapi.json", None).await;
        for path in [
            "/api/v1/artists/{id}",
            "/api/v1/albums/{id}",
            "/api/v1/search",
        ] {
            assert!(
                spec["paths"][path]["get"]["operationId"].is_string(),
                "{path}"
            );
        }
    }
}
