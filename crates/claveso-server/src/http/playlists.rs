use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use claveso_protocol::{
    ApiErrorResponse, ApiResponse, CreatePlaylistRequest, Id, ImportPlaylistRequest, Page,
    PageQuery, Playlist, PlaylistDetail, PlaylistPatch,
};

use super::catalog::page_request;
use crate::auth::AuthUser;
use crate::http::error::{HttpError, field_error};
use crate::playlists::PlaylistError;
use crate::state::AppState;

impl From<PlaylistError> for HttpError {
    fn from(err: PlaylistError) -> Self {
        let message = err.to_string();
        match err {
            PlaylistError::NotFound => Self::not_found("Playlist not found"),
            PlaylistError::Conflict => {
                Self::new(StatusCode::CONFLICT, "revision_conflict", message)
            }
            PlaylistError::ReadOnly => Self::new(StatusCode::FORBIDDEN, "read_only", message),
            PlaylistError::InvalidEdit(_) => {
                Self::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_edit", message)
            }
            PlaylistError::InvalidM3u(_) => {
                Self::validation(vec![field_error("content", "invalid", &message)])
            }
            PlaylistError::InvalidName => {
                Self::validation(vec![field_error("name", "invalid", &message)])
            }
            PlaylistError::TooLong => {
                Self::validation(vec![field_error("tracks", "too_long", &message)])
            }
            PlaylistError::UnknownTrack => {
                Self::validation(vec![field_error("tracks", "unknown_track", &message)])
            }
            PlaylistError::InvalidRules(_) => {
                Self::validation(vec![field_error("rules", "invalid", &message)])
            }
            PlaylistError::TooSlow(_) => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "smart_playlist_too_slow",
                message,
            ),
            PlaylistError::Database(err) => Self::internal(&err),
            PlaylistError::Clock(err) => Self::internal(&err),
            PlaylistError::Task(err) => Self::internal(&err),
        }
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/playlists",
    operation_id = "listPlaylists",
    summary = "List the user's playlists",
    description = "Most recently changed first.",
    tag = "playlists",
    security(("bearer_auth" = [])),
    params(PageQuery),
    responses(
        (status = 200, description = "One page of playlists", body = ApiResponse<Page<Playlist>>),
        (status = 400, description = "Malformed query string", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 422, description = "Invalid paging", body = ApiErrorResponse)
    )
)]
pub async fn list(
    State(state): State<AppState>,
    user: AuthUser,
    params: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<Page<Playlist>>>, HttpError> {
    let Query(params) = params?;
    let page = state
        .playlists()
        .list(user.user_id, page_request(params.offset, params.limit)?)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    Ok(Json(ApiResponse::new(page)))
}

#[utoipa::path(
    post,
    path = "/api/v1/playlists",
    operation_id = "createPlaylist",
    summary = "Create a playlist",
    tag = "playlists",
    security(("bearer_auth" = [])),
    request_body = CreatePlaylistRequest,
    responses(
        (status = 201, description = "The new playlist", body = ApiResponse<PlaylistDetail>),
        (status = 400, description = "Malformed body", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 422, description = "Invalid name or rules, more than 10000 tracks, a track that is not accessible, or both tracks and rules", body = ApiErrorResponse),
        (status = 503, description = "Saved, but the smart playlist's rules ran past the evaluation time budget", body = ApiErrorResponse)
    )
)]
pub async fn create(
    State(state): State<AppState>,
    user: AuthUser,
    body: Result<Json<CreatePlaylistRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ApiResponse<PlaylistDetail>>), HttpError> {
    let Json(request) = body?;
    let detail = state
        .playlists()
        .create(
            user.user_id,
            &request.name,
            &request.tracks,
            request.rules.as_ref(),
        )
        .await?;
    Ok((StatusCode::CREATED, Json(ApiResponse::new(detail))))
}

#[utoipa::path(
    post,
    path = "/api/v1/playlists/import",
    operation_id = "importPlaylist",
    summary = "Import an M3U/M3U8 playlist",
    description = "Resolves entries against the user's accessible libraries by path first, then by `#EXTINF` metadata; unmatched entries are skipped and repeated entries are kept.",
    tag = "playlists",
    security(("bearer_auth" = [])),
    request_body = ImportPlaylistRequest,
    responses(
        (status = 201, description = "The new playlist", body = ApiResponse<PlaylistDetail>),
        (status = 400, description = "Malformed body", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 422, description = "Invalid name or M3U content", body = ApiErrorResponse)
    )
)]
pub async fn import(
    State(state): State<AppState>,
    user: AuthUser,
    body: Result<Json<ImportPlaylistRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ApiResponse<PlaylistDetail>>), HttpError> {
    let Json(request) = body?;
    let detail = state
        .playlists()
        .import_m3u(user.user_id, request.name.as_deref(), &request.content)
        .await?;
    Ok((StatusCode::CREATED, Json(ApiResponse::new(detail))))
}

#[utoipa::path(
    get,
    path = "/api/v1/playlists/{id}/export",
    operation_id = "exportPlaylist",
    summary = "Export a playlist as M3U8",
    description = "Entries whose track is unavailable are skipped; paths are relative to each track's library root and `#EXTINF` carries metadata for matching elsewhere.",
    tag = "playlists",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Playlist id")),
    responses(
        (status = 200, description = "The playlist as M3U8", content((String = "audio/x-mpegurl"))),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such playlist of this user", body = ApiErrorResponse),
        (status = 503, description = "A smart playlist's rules ran past the evaluation time budget", body = ApiErrorResponse)
    )
)]
pub async fn export(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
) -> Result<Response, HttpError> {
    let id = id?.0.get();
    let m3u = state.playlists().export_m3u(user.user_id, id).await?;
    let mut response = m3u.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("audio/x-mpegurl; charset=utf-8"),
    );
    let disposition =
        HeaderValue::from_str(&format!("attachment; filename=\"playlist-{id}.m3u8\""))
            .map_err(|err| HttpError::internal(&err))?;
    headers.insert(header::CONTENT_DISPOSITION, disposition);
    Ok(response)
}

#[utoipa::path(
    get,
    path = "/api/v1/playlists/{id}",
    operation_id = "getPlaylist",
    summary = "Get a playlist and its entries",
    description = "Entries whose file is gone or whose library is not accessible keep their position, with `track` set to `null`. A smart playlist's entries are the tracks its rules match right now.",
    tag = "playlists",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Playlist id")),
    responses(
        (status = 200, description = "The playlist", body = ApiResponse<PlaylistDetail>),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such playlist of this user", body = ApiErrorResponse),
        (status = 503, description = "A smart playlist's rules ran past the evaluation time budget", body = ApiErrorResponse)
    )
)]
pub async fn get(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
) -> Result<Json<ApiResponse<PlaylistDetail>>, HttpError> {
    let detail = state
        .playlists()
        .get(user.user_id, id?.0.get())
        .await?
        .ok_or(PlaylistError::NotFound)?;
    Ok(Json(ApiResponse::new(detail)))
}

#[utoipa::path(
    patch,
    path = "/api/v1/playlists/{id}",
    operation_id = "patchPlaylist",
    summary = "Edit a playlist",
    description = "Applies `ops` in order to the playlist as it was at `revision`; any other revision changes nothing and returns 409. Operations are `append { tracks }`, `insert { index, tracks }`, `remove { index }`, `move { from, to }` (`to` is the index once the entry is out of the list), `rename { name }` and `set_rules { rules }`. The entry count bounds `index`. A smart playlist takes `set_rules` and no tracks; a plain one the reverse. Tracks new to the playlist must be accessible; unavailable entries can still be moved or removed. At most 1000 operations and 10000 entries; every operation is validated before any applies.",
    tag = "playlists",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Playlist id")),
    request_body = PlaylistPatch,
    responses(
        (status = 200, description = "The edited playlist", body = ApiResponse<PlaylistDetail>),
        (status = 400, description = "Malformed id or body", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 403, description = "The playlist is kept in sync from a library file", body = ApiErrorResponse),
        (status = 404, description = "No such playlist of this user", body = ApiErrorResponse),
        (status = 409, description = "The playlist changed since `revision`", body = ApiErrorResponse),
        (status = 415, description = "Not a JSON body", body = ApiErrorResponse),
        (status = 422, description = "Invalid operation or result", body = ApiErrorResponse),
        (status = 503, description = "Saved, but the smart playlist's rules ran past the evaluation time budget", body = ApiErrorResponse)
    )
)]
pub async fn patch(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
    body: Result<Json<PlaylistPatch>, JsonRejection>,
) -> Result<Json<ApiResponse<PlaylistDetail>>, HttpError> {
    let id = id?.0.get();
    let Json(patch) = body?;
    let result = state.playlists().patch(user.user_id, id, &patch).await;
    state.metrics().playlist_edit(match &result {
        Ok(_) => "applied",
        Err(PlaylistError::Conflict) => "conflict",
        Err(PlaylistError::NotFound) => "not_found",
        Err(
            PlaylistError::Database(_)
            | PlaylistError::Clock(_)
            | PlaylistError::Task(_)
            | PlaylistError::TooSlow(_),
        ) => "failed",
        Err(PlaylistError::ReadOnly) => "read_only",
        Err(_) => "invalid",
    });
    Ok(Json(ApiResponse::new(result?)))
}

#[utoipa::path(
    delete,
    path = "/api/v1/playlists/{id}",
    operation_id = "deletePlaylist",
    summary = "Delete a playlist",
    tag = "playlists",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Playlist id")),
    responses(
        (status = 204, description = "Deleted"),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 403, description = "The playlist is kept in sync from a library file", body = ApiErrorResponse),
        (status = 404, description = "No such playlist of this user", body = ApiErrorResponse)
    )
)]
pub async fn delete(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
) -> Result<StatusCode, HttpError> {
    let deleted = state.playlists().delete(user.user_id, id?.0.get()).await?;
    if deleted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(HttpError::not_found("Playlist not found"))
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode, header};
    use http_body_util::BodyExt as _;
    use lofty::prelude::ItemKey;
    use serde_json::{Value, json};
    use tower::ServiceExt as _;

    use claveso_protocol::limits::MAX_M3U_BYTES;

    use crate::config::Config;
    use crate::db::Database;
    use crate::http::build_router;
    use crate::settings::Settings;
    use crate::state::AppState;
    use crate::testing::{TempDir, put, scan};

    struct Fixture {
        _dir: TempDir,
        app: axum::Router,
        alice: String,
        bob: String,
        track: String,
    }

    async fn fixture() -> Fixture {
        let state = AppState::new(
            Config::default(),
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        let alice = state
            .auth()
            .create_user("alice", "password", false)
            .await
            .unwrap();
        state
            .auth()
            .create_user("bob", "password", false)
            .await
            .unwrap();
        let dir = TempDir::new();
        let root = dir.child("music");
        put(
            std::path::Path::new(&root),
            "a.flac",
            "silence.flac",
            &[(ItemKey::TrackTitle, "One")],
        );
        let library = state
            .libraries()
            .create("Music", &root, None)
            .await
            .unwrap();
        state
            .libraries()
            .set_access(library, &[alice])
            .await
            .unwrap();
        scan(state.db(), &state.libraries().get(library).await.unwrap()).await;
        let track: i64 = sqlx::query_scalar("SELECT id FROM tracks")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        let (alice, _) = state
            .auth()
            .sign_in("alice", "password", "phone")
            .await
            .unwrap();
        let (bob, _) = state
            .auth()
            .sign_in("bob", "password", "phone")
            .await
            .unwrap();
        Fixture {
            _dir: dir,
            app: build_router(state).unwrap(),
            alice,
            bob,
            track: track.to_string(),
        }
    }

    async fn call(
        app: &axum::Router,
        method: Method,
        uri: &str,
        token: &str,
        body: Option<(&str, Value)>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        let body = match body {
            Some((content_type, body)) => {
                request = request.header(header::CONTENT_TYPE, content_type);
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let response = app
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn playlists_are_created_edited_and_deleted_by_their_owner() {
        let f = fixture().await;
        let (status, created) = call(
            &f.app,
            Method::POST,
            "/api/v1/playlists",
            &f.alice,
            Some((
                "application/json",
                json!({ "name": "Mix", "tracks": [f.track] }),
            )),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let uri = format!(
            "/api/v1/playlists/{}",
            created["data"]["playlist"]["id"].as_str().unwrap()
        );
        assert_eq!(created["data"]["entries"][0]["track"]["title"], "One");

        let (status, edited) = call(
            &f.app,
            Method::PATCH,
            &uri,
            &f.alice,
            Some((
                "application/json",
                json!({ "revision": 0, "ops": [
                    { "op": "rename", "name": "Road trip" },
                    { "op": "append", "tracks": [f.track] },
                ]}),
            )),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{edited}");
        assert_eq!(edited["data"]["playlist"]["name"], "Road trip");
        assert_eq!(edited["data"]["playlist"]["revision"], 1);
        assert_eq!(edited["data"]["entries"].as_array().unwrap().len(), 2);

        let remove = |revision: i64| json!({ "revision": revision, "ops": [{ "op": "remove", "index": 0 }] });
        let (status, body) = call(
            &f.app,
            Method::PATCH,
            &uri,
            &f.alice,
            Some(("application/json", remove(0))),
        )
        .await;
        assert_eq!(
            (status, &body["error"]["code"]),
            (StatusCode::CONFLICT, &json!("revision_conflict"))
        );
        let (status, _) = call(
            &f.app,
            Method::PATCH,
            &uri,
            &f.alice,
            Some(("text/plain", remove(1))),
        )
        .await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let (status, body) = call(
            &f.app,
            Method::PATCH,
            &uri,
            &f.alice,
            Some(("application/json", remove(1))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, listed) = call(&f.app, Method::GET, "/api/v1/playlists", &f.alice, None).await;
        assert_eq!(
            (status, &listed["data"]["total"]),
            (StatusCode::OK, &json!(1))
        );
        let (status, _) = call(&f.app, Method::GET, &uri, &f.bob, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(&f.app, Method::DELETE, &uri, &f.bob, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = call(&f.app, Method::DELETE, &uri, &f.alice, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call(&f.app, Method::GET, &uri, &f.alice, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn an_edit_is_a_closed_set_of_operations() {
        let f = fixture().await;
        let (_, created) = call(
            &f.app,
            Method::POST,
            "/api/v1/playlists",
            &f.alice,
            Some(("application/json", json!({ "name": "Mix" }))),
        )
        .await;
        let uri = format!(
            "/api/v1/playlists/{}",
            created["data"]["playlist"]["id"].as_str().unwrap()
        );
        for body in [
            json!({ "revision": 0, "ops": [{ "op": "copy", "from": 0, "to": 1 }] }),
            json!({ "revision": 0, "ops": [{ "op": "remove", "path": "/tracks/0" }] }),
        ] {
            let (status, reply) = call(
                &f.app,
                Method::PATCH,
                &uri,
                &f.alice,
                Some(("application/json", body)),
            )
            .await;
            assert_eq!(
                (status, &reply["error"]["code"]),
                (StatusCode::UNPROCESSABLE_ENTITY, &json!("invalid_body"))
            );
        }
        let many = json!({
            "revision": 0,
            "ops": (0..1001).map(|_| json!({ "op": "remove", "index": 0 })).collect::<Vec<_>>(),
        });
        let (status, reply) = call(
            &f.app,
            Method::PATCH,
            &uri,
            &f.alice,
            Some(("application/json", many)),
        )
        .await;
        assert_eq!(
            (status, &reply["error"]["code"]),
            (StatusCode::UNPROCESSABLE_ENTITY, &json!("invalid_edit"))
        );
        let out_of_range = json!({ "revision": 0, "ops": [{ "op": "remove", "index": 0 }] });
        let (status, reply) = call(
            &f.app,
            Method::PATCH,
            &uri,
            &f.alice,
            Some(("application/json", out_of_range)),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    }

    #[tokio::test]
    async fn invalid_playlists_are_rejected_per_field() {
        let f = fixture().await;
        for (body, field, code) in [
            (json!({ "name": " " }), "name", "invalid"),
            (
                json!({ "name": "Mix", "tracks": ["1"] }),
                "tracks",
                "unknown_track",
            ),
        ] {
            let (status, reply) = call(
                &f.app,
                Method::POST,
                "/api/v1/playlists",
                &f.alice,
                Some(("application/json", body)),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            let detail = &reply["error"]["details"][0];
            assert_eq!(
                (&detail["field"], &detail["code"]),
                (&json!(field), &json!(code))
            );
        }
    }

    #[tokio::test]
    async fn smart_playlists_are_created_from_rules() {
        let f = fixture().await;
        let rules = json!({
            "match": { "where": { "field": "title", "op": "is", "value": "one" } },
            "sort": [],
            "limit": { "tracks": 10 }
        });
        let (status, created) = call(
            &f.app,
            Method::POST,
            "/api/v1/playlists",
            &f.alice,
            Some((
                "application/json",
                json!({ "name": "Ones", "rules": rules }),
            )),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["data"]["playlist"]["rules"], rules);
        assert_eq!(created["data"]["entries"][0]["track"]["title"], "One");

        for body in [
            json!({ "name": "Both", "tracks": [f.track], "rules": rules }),
            json!({ "name": "Zero", "rules": { "match": { "all": [] }, "limit": { "tracks": 0 } } }),
        ] {
            let (status, reply) = call(
                &f.app,
                Method::POST,
                "/api/v1/playlists",
                &f.alice,
                Some(("application/json", body)),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(reply["error"]["details"][0]["field"], "rules");
        }
    }

    #[tokio::test]
    async fn a_concurrent_edit_loses_to_the_first() {
        let f = fixture().await;
        let (_, created) = call(
            &f.app,
            Method::POST,
            "/api/v1/playlists",
            &f.alice,
            Some(("application/json", json!({ "name": "Mix" }))),
        )
        .await;
        let uri = format!(
            "/api/v1/playlists/{}",
            created["data"]["playlist"]["id"].as_str().unwrap()
        );
        let append = || {
            Some((
                "application/json",
                json!({ "revision": 0, "ops": [{ "op": "append", "tracks": [f.track] }] }),
            ))
        };
        let (first, second) = tokio::join!(
            call(&f.app, Method::PATCH, &uri, &f.alice, append()),
            call(&f.app, Method::PATCH, &uri, &f.alice, append()),
        );
        let statuses = [first.0, second.0];
        assert_eq!(
            statuses
                .iter()
                .filter(|status| **status == StatusCode::OK)
                .count(),
            1
        );
        assert_eq!(
            statuses
                .iter()
                .filter(|status| **status == StatusCode::CONFLICT)
                .count(),
            1
        );
        let (_, detail) = call(&f.app, Method::GET, &uri, &f.alice, None).await;
        assert_eq!(detail["data"]["entries"].as_array().unwrap().len(), 1);
        assert_eq!(detail["data"]["playlist"]["revision"], 1);
    }

    #[tokio::test]
    async fn imports_and_exports_m3u_over_http() {
        let f = fixture().await;
        let (_, created) = call(
            &f.app,
            Method::POST,
            "/api/v1/playlists",
            &f.alice,
            Some((
                "application/json",
                json!({ "name": "Mix", "tracks": [f.track] }),
            )),
        )
        .await;
        let id = created["data"]["playlist"]["id"].as_str().unwrap();
        let export_uri = format!("/api/v1/playlists/{id}/export");
        let response = f
            .app
            .clone()
            .oneshot(
                Request::get(&export_uri)
                    .header(header::AUTHORIZATION, format!("Bearer {}", f.alice))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "audio/x-mpegurl; charset=utf-8"
        );
        let disposition = response.headers()[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap();
        assert!(
            disposition.contains(&format!("playlist-{id}.m3u8")),
            "{disposition}"
        );
        let m3u = String::from_utf8(
            response
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(m3u.starts_with("#EXTM3U\n#PLAYLIST:Mix\n"), "{m3u}");

        let (status, imported) = call(
            &f.app,
            Method::POST,
            "/api/v1/playlists/import",
            &f.alice,
            Some(("application/json", json!({ "content": m3u }))),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{imported}");
        assert_eq!(imported["data"]["playlist"]["name"], "Mix");
        assert_eq!(imported["data"]["entries"][0]["track"]["title"], "One");

        let (status, reply) = call(
            &f.app,
            Method::POST,
            "/api/v1/playlists/import",
            &f.alice,
            Some((
                "application/json",
                json!({ "name": "Big", "content": "a".repeat(MAX_M3U_BYTES + 1) }),
            )),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
        assert_eq!(reply["error"]["details"][0]["field"], "content");
    }
}
