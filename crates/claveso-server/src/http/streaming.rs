use axum::body::Body;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderValue, header};
use axum::response::Response;
use claveso_protocol::{ApiErrorResponse, Id};
use tower_http::services::ServeFile;

use crate::auth::AuthUser;
use crate::http::error::HttpError;
use crate::state::AppState;

const STREAM_CACHE_CONTROL: HeaderValue = HeaderValue::from_static("private, no-cache");

#[utoipa::path(
    get,
    path = "/api/v1/tracks/{id}/stream",
    operation_id = "streamTrack",
    summary = "Stream a track's original file",
    description = "The file as stored, without transcoding. Honors single `Range` requests, `If-None-Match` and `If-Modified-Since`; several ranges get the whole file. `HEAD` returns only the headers.",
    tag = "streaming",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Track id")),
    responses(
        (status = 200, description = "The whole file", content((Vec<u8> = "audio/*"))),
        (status = 206, description = "The requested byte range", content((Vec<u8> = "audio/*"))),
        (status = 304, description = "Unchanged since the `If-None-Match` ETag or `If-Modified-Since`"),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such track in the user's libraries, or its file is gone", body = ApiErrorResponse),
        (status = 416, description = "Range outside the file")
    )
)]
pub async fn stream_track(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
    request: Request,
) -> Result<Response, HttpError> {
    let file = state
        .streaming()
        .track_file(user.user_id, id?.0.get())
        .await
        .map_err(|err| HttpError::internal(&err))?
        .ok_or_else(|| HttpError::not_found("Track not found"))?;
    let response = ServeFile::new(&file.path)
        .ignore_multi_range_requests(true)
        .try_call(request)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    state.metrics().stream(response.status());
    let (mut parts, body) = response.into_parts();
    if parts.headers.contains_key(header::CONTENT_TYPE) {
        parts.headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(file.content_type),
        );
    }
    parts
        .headers
        .insert(header::CACHE_CONTROL, STREAM_CACHE_CONTROL);
    Ok(Response::from_parts(parts, Body::new(body)))
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode, header};
    use http_body_util::BodyExt as _;
    use lofty::prelude::ItemKey;
    use tower::ServiceExt as _;

    use crate::config::Config;

    use crate::db::Database;
    use crate::http::build_router;
    use crate::settings::Settings;
    use crate::state::AppState;
    use crate::testing::{TempDir, put, scan};

    struct Fixture {
        dir: TempDir,
        app: axum::Router,
        alice: String,
        bob: String,
        uri: String,
        original: Vec<u8>,
    }

    async fn fixture() -> Fixture {
        let dir = TempDir::new();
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
        let root = dir.child("music");
        put(
            std::path::Path::new(&root),
            "a/1.flac",
            "silence.flac",
            &[(ItemKey::TrackTitle, "One")],
        );
        let original = std::fs::read(dir.join("music/a/1.flac")).unwrap();
        let id = state.libraries().create("Music", &root).await.unwrap();
        state.libraries().set_access(id, &[alice]).await.unwrap();
        scan(state.db(), &state.libraries().get(id).await.unwrap()).await;
        let track_id: i64 = sqlx::query_scalar("SELECT id FROM tracks")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        let login = |name| state.auth().login(name, "password", "phone");
        let (alice, _) = login("alice").await.unwrap();
        let (bob, _) = login("bob").await.unwrap();
        Fixture {
            dir,
            app: build_router(state.clone()).unwrap(),
            alice,
            bob,
            uri: format!("/api/v1/tracks/{track_id}/stream"),
            original,
        }
    }

    async fn send(
        app: &axum::Router,
        method: Method,
        uri: &str,
        token: &str,
        headers: &[(header::HeaderName, &str)],
    ) -> axum::response::Response {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::ACCEPT_ENCODING, "gzip, zstd");
        for (name, value) in headers {
            request = request.header(name, *value);
        }
        app.clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn bytes(response: axum::response::Response) -> Vec<u8> {
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec()
    }

    #[tokio::test]
    async fn tracks_stream_whole_or_by_range_and_uncompressed() {
        let Fixture {
            dir: _dir,
            app,
            alice,
            uri,
            original,
            ..
        } = fixture().await;
        let len = original.len();

        let full = send(&app, Method::GET, &uri, &alice, &[]).await;
        assert_eq!(full.status(), StatusCode::OK);
        let headers = full.headers();
        assert_eq!(headers[header::CONTENT_TYPE], "audio/flac");
        assert_eq!(headers[header::ACCEPT_RANGES], "bytes");
        assert_eq!(headers[header::CACHE_CONTROL], "private, no-cache");
        assert!(
            !headers.contains_key(header::CONTENT_ENCODING),
            "audio is never recompressed"
        );
        let last_modified = headers[header::LAST_MODIFIED].to_str().unwrap().to_owned();
        assert_eq!(bytes(full).await, original);

        let range = [(header::RANGE, "bytes=10-19")];
        let partial = send(&app, Method::GET, &uri, &alice, &range).await;
        assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            partial.headers()[header::CONTENT_RANGE],
            format!("bytes 10-19/{len}").as_str()
        );
        assert_eq!(bytes(partial).await, &original[10..20]);

        let suffix = [(header::RANGE, "bytes=-5")];
        let tail = send(&app, Method::GET, &uri, &alice, &suffix).await;
        assert_eq!(bytes(tail).await, &original[len - 5..]);

        let past_end = format!("bytes={len}-");
        let past_end = [(header::RANGE, past_end.as_str())];
        let unsatisfiable = send(&app, Method::GET, &uri, &alice, &past_end).await;
        assert_eq!(unsatisfiable.status(), StatusCode::RANGE_NOT_SATISFIABLE);

        let several = [(header::RANGE, "bytes=0-9,20-29")];
        let whole = send(&app, Method::GET, &uri, &alice, &several).await;
        assert_eq!(whole.status(), StatusCode::OK);
        assert_eq!(bytes(whole).await, original);

        let since = [(header::IF_MODIFIED_SINCE, last_modified.as_str())];
        let unchanged = send(&app, Method::GET, &uri, &alice, &since).await;
        assert_eq!(unchanged.status(), StatusCode::NOT_MODIFIED);

        let head = send(&app, Method::HEAD, &uri, &alice, &[]).await;
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(
            head.headers()[header::CONTENT_LENGTH],
            len.to_string().as_str()
        );
        assert_eq!(bytes(head).await, Vec::<u8>::new());
    }

    #[tokio::test]
    async fn streams_require_access_and_a_present_file() {
        let Fixture {
            dir,
            app,
            alice,
            bob,
            uri,
            ..
        } = fixture().await;

        let anonymous = app
            .clone()
            .oneshot(Request::get(&uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            send(&app, Method::GET, &uri, &bob, &[]).await.status(),
            StatusCode::NOT_FOUND,
            "another user's library looks like a missing track"
        );
        assert_eq!(
            send(&app, Method::GET, "/api/v1/tracks/x/stream", &alice, &[])
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );

        std::fs::remove_file(dir.join("music/a/1.flac")).unwrap();
        assert_eq!(
            send(&app, Method::GET, &uri, &alice, &[]).await.status(),
            StatusCode::NOT_FOUND
        );
    }
}
