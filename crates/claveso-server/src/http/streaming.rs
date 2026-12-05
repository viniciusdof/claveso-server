use axum::body::Body;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use claveso_protocol::{ApiErrorResponse, Id};
use serde::Deserialize;
use tower_http::services::ServeFile;

use crate::auth::AuthUser;
use crate::http::error::HttpError;
use crate::state::AppState;
use crate::streaming::{Profile, StreamingError, Transcode};

const STREAM_CACHE_CONTROL: HeaderValue = HeaderValue::from_static("private, no-cache");
const TRANSCODE_CACHE_CONTROL: HeaderValue = HeaderValue::from_static("private, no-store");

#[derive(Debug, Deserialize)]
pub struct StreamQuery {
    /// Transcode profile id; omit to stream the original file.
    pub profile: Option<String>,
    /// Start position of the transcode in milliseconds.
    pub start_ms: Option<u64>,
}

#[utoipa::path(
    get,
    path = "/api/v1/tracks/{id}/stream",
    operation_id = "streamTrack",
    summary = "Stream a track's original file or a live transcode",
    description = "Without `profile`, the file as stored. Honors single `Range` requests, `If-None-Match` and `If-Modified-Since`; several ranges, or a range with `If-Range`, get the whole file. With `profile`, a live FFmpeg transcode from `start_ms`, or a finished one reused from the disk cache; byte ranges only work on the cached file. `HEAD` returns only the headers and starts no transcoder.",
    tag = "streaming",
    security(("bearer_auth" = [])),
    params(
        ("id" = Id, Path, description = "Track id"),
        ("profile" = Option<String>, Query, description = "Transcode profile id from `GET /api/v1/info`"),
        ("start_ms" = Option<u64>, Query, description = "Transcode start position in milliseconds")
    ),
    responses(
        (status = 200, description = "The whole file, or the transcoded audio", content((Vec<u8> = "audio/*"))),
        (status = 206, description = "The requested byte range", content((Vec<u8> = "audio/*"))),
        (status = 304, description = "Unchanged since the `If-None-Match` ETag or `If-Modified-Since`"),
        (status = 400, description = "Malformed id, query or profile", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such track in the user's libraries, or its file is gone", body = ApiErrorResponse),
        (status = 416, description = "Range outside the file"),
        (status = 503, description = "FFmpeg is missing, cannot be started, or no transcode slot freed up in time", body = ApiErrorResponse)
    )
)]
pub async fn stream_track(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
    params: Result<Query<StreamQuery>, QueryRejection>,
    mut request: Request,
) -> Result<Response, HttpError> {
    let Query(params) = params?;
    let track_id = id?.0.get();
    let viewer = crate::http::catalog::track_viewer(&state, &user, track_id);
    // ServeFile ignores If-Range; a full response is always a valid answer to it.
    if request.headers().contains_key(header::IF_RANGE) {
        request.headers_mut().remove(header::RANGE);
    }
    if let Some(profile) = params.profile.as_deref() {
        let profile = Profile::from_id(profile).ok_or_else(|| {
            HttpError::new(
                StatusCode::BAD_REQUEST,
                "invalid_profile",
                format!("Unknown transcode profile {profile:?}"),
            )
        })?;
        return transcode(
            &state,
            viewer,
            track_id,
            profile,
            params.start_ms.unwrap_or(0),
            request,
        )
        .await;
    }
    let file = state
        .streaming()
        .track_file(viewer, track_id)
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

async fn transcode(
    state: &AppState,
    viewer: Option<i64>,
    track_id: i64,
    profile: Profile,
    start_ms: u64,
    request: Request,
) -> Result<Response, HttpError> {
    if request.method() == Method::HEAD {
        state
            .streaming()
            .track_file(viewer, track_id)
            .await
            .map_err(|err| HttpError::internal(&err))?
            .ok_or_else(|| HttpError::not_found("Track not found"))?;
        let mut response = Response::new(Body::empty());
        set_transcode_headers(response.headers_mut(), profile, TRANSCODE_CACHE_CONTROL);
        return Ok(response);
    }
    match state
        .streaming()
        .transcode(viewer, track_id, profile, start_ms)
        .await
        .map_err(transcode_error)?
    {
        None => Err(HttpError::not_found("Track not found")),
        Some(Transcode::Live(body)) => {
            let mut response = Response::new(body);
            set_transcode_headers(response.headers_mut(), profile, TRANSCODE_CACHE_CONTROL);
            Ok(response)
        }
        Some(Transcode::Cached(path)) => {
            let response = ServeFile::new(&path)
                .ignore_multi_range_requests(true)
                .try_call(request)
                .await
                .map_err(|err| HttpError::internal(&err))?;
            if response.status() != StatusCode::NOT_FOUND {
                let (mut parts, body) = response.into_parts();
                set_transcode_headers(&mut parts.headers, profile, STREAM_CACHE_CONTROL);
                return Ok(Response::from_parts(parts, Body::new(body)));
            }
            // Trimmed between the cache hit and opening it; encode now.
            match state
                .streaming()
                .transcode(viewer, track_id, profile, start_ms)
                .await
                .map_err(transcode_error)?
            {
                Some(Transcode::Live(body)) => {
                    let mut response = Response::new(body);
                    set_transcode_headers(response.headers_mut(), profile, TRANSCODE_CACHE_CONTROL);
                    Ok(response)
                }
                Some(Transcode::Cached(path)) => {
                    let response = ServeFile::new(&path)
                        .ignore_multi_range_requests(true)
                        .try_call(Request::new(Body::empty()))
                        .await
                        .map_err(|err| HttpError::internal(&err))?;
                    let (mut parts, body) = response.into_parts();
                    set_transcode_headers(&mut parts.headers, profile, STREAM_CACHE_CONTROL);
                    Ok(Response::from_parts(parts, Body::new(body)))
                }
                None => Err(HttpError::not_found("Track not found")),
            }
        }
    }
}

fn set_transcode_headers(
    headers: &mut axum::http::HeaderMap,
    profile: Profile,
    cache_control: HeaderValue,
) {
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(profile.content_type()),
    );
    headers.insert(header::CACHE_CONTROL, cache_control);
}

fn transcode_error(err: StreamingError) -> HttpError {
    match err {
        StreamingError::Ffmpeg(err) => {
            tracing::error!(error = %err, "cannot start ffmpeg");
            HttpError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "transcoding_unavailable",
                "Transcoding is unavailable",
            )
        }
        err => HttpError::internal(&err),
    }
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
        state: AppState,
        app: axum::Router,
        alice: String,
        bob: String,
        uri: String,
        original: Vec<u8>,
    }

    async fn fixture() -> Fixture {
        fixture_with("printf 'fake-transcode'\n").await
    }

    async fn fixture_with(tail: &str) -> Fixture {
        let dir = TempDir::new();
        let mut config = Config::default();
        config.storage.data_dir = dir.join("data");
        config.streaming.ffmpeg_path = fake_ffmpeg(&dir, tail);
        let state = AppState::new(
            config,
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
        let id = state
            .libraries()
            .create("Music", &root, None)
            .await
            .unwrap();
        state.libraries().set_access(id, &[alice]).await.unwrap();
        scan(state.db(), &state.libraries().get(id).await.unwrap()).await;
        let track_id: i64 = sqlx::query_scalar("SELECT id FROM tracks")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        let sign_in = |name| state.auth().sign_in(name, "password", "phone");
        let (alice, _) = sign_in("alice").await.unwrap();
        let (bob, _) = sign_in("bob").await.unwrap();
        Fixture {
            dir,
            app: build_router(state.clone()).unwrap(),
            state,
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

    #[cfg(unix)]
    fn fake_ffmpeg(dir: &TempDir, tail: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt as _;

        let path = dir.join("ffmpeg");
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf 'run\\n' >> '{}'\n{tail}",
                dir.join("ffmpeg-args").display(),
                dir.join("ffmpeg-runs").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(not(unix))]
    fn fake_ffmpeg(_dir: &TempDir, _tail: &str) -> std::path::PathBuf {
        std::path::PathBuf::from("ffmpeg")
    }

    fn cache_files(dir: &TempDir) -> usize {
        std::fs::read_dir(dir.join("data/cache/transcodes")).map_or(0, std::iter::Iterator::count)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn profile_streams_run_ffmpeg_from_the_requested_position() {
        let Fixture {
            dir,
            app,
            alice,
            uri,
            ..
        } = fixture().await;
        let args = dir.join("ffmpeg-args");

        let head = send(
            &app,
            Method::HEAD,
            &format!("{uri}?profile=opus-128"),
            &alice,
            &[],
        )
        .await;
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(
            head.headers()[header::CONTENT_TYPE],
            "audio/ogg; codecs=opus"
        );
        assert_eq!(head.headers()[header::CACHE_CONTROL], "private, no-store");
        assert_eq!(bytes(head).await, Vec::<u8>::new());
        assert!(!args.exists(), "HEAD starts no transcoder");

        let transcode_uri = format!("{uri}?profile=opus-128&start_ms=1500");
        let response = send(&app, Method::GET, &transcode_uri, &alice, &[]).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "audio/ogg; codecs=opus"
        );
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
        assert!(!response.headers().contains_key(header::CONTENT_ENCODING));
        assert_eq!(bytes(response).await, b"fake-transcode".to_vec());

        let recorded = std::fs::read_to_string(&args).unwrap();
        let recorded: Vec<&str> = recorded.lines().collect();
        let paired = |first: &str, second: &str| {
            recorded
                .windows(2)
                .any(|pair| pair[0] == first && pair[1] == second)
        };
        assert!(paired("-ss", "1.500"));
        assert!(
            recorded
                .windows(2)
                .any(|pair| pair[0] == "-i" && pair[1].ends_with("a/1.flac"))
        );
        assert!(paired("-c:a", "libopus"));
        assert!(paired("-b:a", "128k"));
        assert!(paired("-f", "ogg"));
        assert_eq!(recorded.last(), Some(&"pipe:1"));

        std::fs::remove_file(&args).unwrap();
        let cached = send(&app, Method::GET, &transcode_uri, &alice, &[]).await;
        assert_eq!(cached.status(), StatusCode::OK);
        assert_eq!(
            cached.headers()[header::CONTENT_LENGTH],
            b"fake-transcode".len().to_string().as_str()
        );
        assert_eq!(cached.headers()[header::CACHE_CONTROL], "private, no-cache");
        assert_eq!(bytes(cached).await, b"fake-transcode".to_vec());
        assert!(!args.exists(), "a cache hit starts no transcoder");

        let range = [(header::RANGE, "bytes=0-3")];
        let partial = send(&app, Method::GET, &transcode_uri, &alice, &range).await;
        assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(bytes(partial).await, b"fake".to_vec());

        let other = send(
            &app,
            Method::GET,
            &format!("{uri}?profile=opus-128"),
            &alice,
            &[],
        )
        .await;
        assert_eq!(other.status(), StatusCode::OK);
        bytes(other).await;
        assert!(args.exists(), "another position encodes again");

        let unknown = send(
            &app,
            Method::GET,
            &format!("{uri}?profile=mp3"),
            &alice,
            &[],
        )
        .await;
        assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failing_ffmpeg_returns_503_instead_of_an_empty_stream() {
        let Fixture {
            dir: _dir,
            app,
            alice,
            uri,
            ..
        } = fixture_with("exit 1\n").await;
        let response = send(
            &app,
            Method::GET,
            &format!("{uri}?profile=opus-128"),
            &alice,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn partial_audio_is_not_cached_and_breaks_the_stream() {
        let Fixture {
            dir,
            app,
            alice,
            uri,
            ..
        } = fixture_with("printf 'partial'\nexit 1\n").await;
        let response = send(
            &app,
            Method::GET,
            &format!("{uri}?profile=opus-128"),
            &alice,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response.into_body().collect().await.is_err(),
            "the client sees a broken stream, not a clean end"
        );
        assert_eq!(cache_files(&dir), 0, "partial audio is never stored");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ffmpeg_may_finish_cleaning_up_after_its_last_byte() {
        let Fixture {
            dir,
            app,
            alice,
            uri,
            ..
        } = fixture_with("printf 'fake-transcode'\nexec 1>&-\nsleep 0.2\n").await;
        let response = send(
            &app,
            Method::GET,
            &format!("{uri}?profile=opus-128"),
            &alice,
            &[],
        )
        .await;
        assert_eq!(bytes(response).await, b"fake-transcode".to_vec());
        for _ in 0..50 {
            if cache_files(&dir) == 1 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("the finished transcode was not cached");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_stops_a_paused_transcode_at_once() {
        let Fixture {
            dir: _dir,
            state,
            app,
            alice,
            uri,
            ..
        } = fixture_with("head -c 1000000 /dev/zero\nexec sleep 30\n").await;
        let paused = send(
            &app,
            Method::GET,
            &format!("{uri}?profile=opus-128"),
            &alice,
            &[],
        )
        .await;
        assert_eq!(paused.status(), StatusCode::OK);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            state.streaming().shutdown(),
        )
        .await
        .expect("shutdown waited for the paused stream");
        drop(paused);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn simultaneous_requests_for_one_position_spawn_once() {
        let Fixture {
            dir,
            app,
            alice,
            uri,
            ..
        } = fixture_with("sleep 0.2\nprintf 'fake-transcode'\n").await;
        let url = format!("{uri}?profile=opus-128&start_ms=1000");
        let (first, second) = tokio::join!(
            send(&app, Method::GET, &url, &alice, &[]),
            send(&app, Method::GET, &url, &alice, &[]),
        );
        let (first, second) = tokio::join!(bytes(first), bytes(second));
        assert_eq!(first, b"fake-transcode".to_vec());
        assert_eq!(second, b"fake-transcode".to_vec());
        let runs = std::fs::read_to_string(dir.join("ffmpeg-runs")).unwrap();
        assert_eq!(runs.lines().count(), 1, "one encode for one position");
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

        let resume = [
            (header::RANGE, "bytes=10-19"),
            (header::IF_RANGE, "\"stale\""),
        ];
        let whole = send(&app, Method::GET, &uri, &alice, &resume).await;
        assert_eq!(
            whole.status(),
            StatusCode::OK,
            "a stale resume gets the whole file"
        );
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
