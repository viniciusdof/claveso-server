use axum::body::Body;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use claveso_protocol::{ApiErrorResponse, Id};
use serde::Deserialize;
use tower_http::services::ServeFile;
use tower_http::services::fs::ServeFileSystemResponseBody;

use crate::auth::AuthUser;
use crate::http::error::{HttpError, field_error};
use crate::state::AppState;
use crate::streaming::profile::{MAX_REQUEST_BITRATE_KBPS, MIN_REQUEST_BITRATE_KBPS, parse_accept};
use crate::streaming::{
    Decision, NegotiationError, PlaybackRequest, Profile, Slice, SourceInfo, StreamingError,
    TrackFile, Transcode, profile,
};

const STREAM_CACHE_CONTROL: HeaderValue = HeaderValue::from_static("private, no-cache");
const TRANSCODE_CACHE_CONTROL: HeaderValue = HeaderValue::from_static("private, no-store");
const PLAYBACK_HEADER: HeaderName = HeaderName::from_static("x-claveso-playback");
const PROFILE_HEADER: HeaderName = HeaderName::from_static("x-claveso-profile");

#[derive(Debug, Deserialize)]
pub struct StreamQuery {
    /// Explicit transcode profile id; cannot be combined with negotiation parameters.
    pub profile: Option<String>,
    /// Highest bitrate the client accepts, 1 to 1000 kbps.
    pub max_bitrate_kbps: Option<u32>,
    /// Comma-separated accepted containers, e.g. `ogg,adts,mp3`; `*` accepts any.
    pub accept: Option<String>,
    /// Start position in milliseconds; a positive value implies negotiation when no profile is given.
    pub start_ms: Option<u64>,
}

struct ParsedStream {
    profile: Option<String>,
    negotiated: bool,
    max_bitrate_kbps: Option<u32>,
    accept: Option<Vec<String>>,
    start_ms: u64,
}

fn parse_stream(params: StreamQuery) -> Result<ParsedStream, HttpError> {
    let has_filters = params.max_bitrate_kbps.is_some() || params.accept.is_some();
    let negotiated = has_filters || params.start_ms.is_some_and(|start| start > 0);
    if params.profile.is_some() && has_filters {
        return Err(HttpError::validation(vec![field_error(
            "profile",
            "conflict",
            "Use profile or max_bitrate_kbps/accept, not both",
        )]));
    }
    if let Some(max) = params.max_bitrate_kbps
        && !(MIN_REQUEST_BITRATE_KBPS..=MAX_REQUEST_BITRATE_KBPS).contains(&max)
    {
        return Err(HttpError::validation(vec![field_error(
            "max_bitrate_kbps",
            "out_of_range",
            &format!("Must be {MIN_REQUEST_BITRATE_KBPS} to {MAX_REQUEST_BITRATE_KBPS}"),
        )]));
    }
    let accept = params
        .accept
        .as_deref()
        .map(parse_accept)
        .transpose()
        .map_err(|reason| HttpError::validation(vec![field_error("accept", "invalid", &reason)]))?;
    let start_ms = params.start_ms.unwrap_or(0);
    Ok(ParsedStream {
        profile: params.profile,
        negotiated,
        max_bitrate_kbps: params.max_bitrate_kbps,
        accept,
        start_ms,
    })
}

#[utoipa::path(
    get,
    path = "/api/v1/tracks/{id}/stream",
    operation_id = "streamTrack",
    summary = "Stream a track's original file or a compatible transcode",
    description = "Without parameters, serves the file as stored, with HTTP `Range`, `If-None-Match` and `If-Modified-Since`. `max_bitrate_kbps` and `accept` negotiate playback: the original file is served directly when its container is accepted (or `accept` is omitted or `*`) and its bitrate fits; otherwise the highest-bitrate profile whose container is accepted and fits the cap is chosen, and `406` is returned when none fits. `profile` forces a profile by id. A positive `start_ms` requires a transcode and implies negotiation when no profile is given; direct files seek with `Range`. Responses carry `X-Claveso-Playback: direct|transcode` and, for transcodes, `X-Claveso-Profile`. A transcode is encoded at full speed into the disk cache; while it is still encoding, `bytes=N-M` is answered as soon as those bytes exist (`Content-Range` ends in `/*` until the length is known), other single ranges once the encode ends, and no range streams as it is encoded. `HEAD` returns headers and starts no transcoder.",
    tag = "streaming",
    security(("bearer_auth" = [])),
    params(
        ("id" = Id, Path, description = "Track id"),
        ("profile" = Option<String>, Query, description = "Explicit transcode profile id from `GET /api/v1/info`"),
        ("max_bitrate_kbps" = Option<u32>, Query, description = "Highest accepted bitrate, 1 to 1000 kbps"),
        ("accept" = Option<String>, Query, description = "Accepted container ids separated by commas, e.g. `ogg,adts,mp3`; `*` accepts any"),
        ("start_ms" = Option<u64>, Query, description = "Transcode start position in milliseconds")
    ),
    responses(
        (status = 200, description = "The original file or transcoded audio", content((Vec<u8> = "audio/*"))),
        (status = 206, description = "The requested byte range", content((Vec<u8> = "audio/*"))),
        (status = 304, description = "Unchanged since the `If-None-Match` ETag or `If-Modified-Since`"),
        (status = 400, description = "Malformed id or query, or an unknown explicit profile", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such track in the user's libraries, or its file is gone", body = ApiErrorResponse),
        (status = 406, description = "No accepted container fits the bitrate cap, or seek needs a profile", body = ApiErrorResponse),
        (status = 416, description = "Range outside the file"),
        (status = 422, description = "Invalid negotiation parameters", body = ApiErrorResponse),
        (status = 503, description = "FFmpeg is missing, cannot be started, fails, or no transcode slot freed up in time", body = ApiErrorResponse)
    )
)]
pub async fn stream_track(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
    params: Result<Query<StreamQuery>, QueryRejection>,
    request: Request,
) -> Result<Response, HttpError> {
    let Query(params) = params?;
    let parsed = parse_stream(params)?;
    let track_id = id?.0.get();
    let viewer = crate::http::catalog::track_viewer(&state, &user, track_id).await;
    let start_ms = parsed.start_ms;
    let profiles = state.settings().current().streaming.profiles.clone();
    if let Some(profile_id) = parsed.profile.as_deref() {
        let profile = profiles
            .iter()
            .find(|profile| profile.id == profile_id)
            .cloned()
            .ok_or_else(|| {
                HttpError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_profile",
                    format!("Unknown transcode profile {profile_id:?}"),
                )
            })?;
        return transcode(
            &state,
            user.user_id,
            viewer,
            track_id,
            &profile,
            start_ms,
            request,
        )
        .await;
    }
    if parsed.negotiated {
        let file = state
            .streaming()
            .track_file(viewer, track_id)
            .await
            .map_err(|err| HttpError::internal(&err))?
            .ok_or_else(|| HttpError::not_found("Track not found"))?;
        let request_options = PlaybackRequest {
            max_bitrate_kbps: parsed.max_bitrate_kbps,
            accept: parsed.accept.clone(),
            start_ms,
        };
        let source = SourceInfo {
            container: &file.container,
            bitrate_kbps: file.bitrate_kbps,
        };
        let decision = profile::choose(&source, &profiles, &request_options).map_err(|err| {
            let NegotiationError::NoCompatibleFormat = err;
            HttpError::new(
                StatusCode::NOT_ACCEPTABLE,
                "no_compatible_format",
                err.to_string(),
            )
        })?;
        return match decision {
            Decision::Direct => serve_direct(&state, file, request).await,
            Decision::Transcode(profile) => {
                transcode(
                    &state,
                    user.user_id,
                    viewer,
                    track_id,
                    &profile,
                    start_ms,
                    request,
                )
                .await
            }
        };
    }
    let file = state
        .streaming()
        .track_file(viewer, track_id)
        .await
        .map_err(|err| HttpError::internal(&err))?
        .ok_or_else(|| HttpError::not_found("Track not found"))?;
    serve_direct(&state, file, request).await
}

async fn serve_direct(
    state: &AppState,
    file: TrackFile,
    request: Request,
) -> Result<Response, HttpError> {
    let response = serve_file(&file.path, request)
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
    parts
        .headers
        .insert(PLAYBACK_HEADER, HeaderValue::from_static("direct"));
    Ok(Response::from_parts(parts, Body::new(body)))
}

async fn transcode(
    state: &AppState,
    user_id: i64,
    viewer: Option<i64>,
    track_id: i64,
    profile: &Profile,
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
    let open = || async {
        state
            .streaming()
            .transcode(user_id, viewer, track_id, profile, start_ms)
            .await
            .map_err(transcode_error)?
            .ok_or_else(|| HttpError::not_found("Track not found"))
    };
    let path = match open().await? {
        Transcode::Cached(path) => path,
        Transcode::Live(live) => match live_range(request.headers()) {
            LiveRange::Whole => return Ok(live_response(live.stream(), profile)),
            LiveRange::Bytes(start, end) => {
                let slice = live.slice(start, end).await.map_err(transcode_error)?;
                return Ok(slice_response(slice, profile));
            }
            LiveRange::Finished => live.finished().await.map_err(transcode_error)?,
        },
    };
    let response = serve_file(&path, request)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    if response.status() != StatusCode::NOT_FOUND {
        let (mut parts, body) = response.into_parts();
        set_transcode_headers(&mut parts.headers, profile, STREAM_CACHE_CONTROL);
        return Ok(Response::from_parts(parts, Body::new(body)));
    }
    // Trimmed between the cache hit and opening it; encode again and send it whole.
    match open().await? {
        Transcode::Live(live) => Ok(live_response(live.stream(), profile)),
        Transcode::Cached(path) => {
            let response = ServeFile::new(&path)
                .try_call(Request::new(Body::empty()))
                .await
                .map_err(|err| HttpError::internal(&err))?;
            let (mut parts, body) = response.into_parts();
            set_transcode_headers(&mut parts.headers, profile, STREAM_CACHE_CONTROL);
            Ok(Response::from_parts(parts, Body::new(body)))
        }
    }
}

async fn serve_file(
    path: &std::path::Path,
    request: Request,
) -> std::io::Result<axum::http::Response<ServeFileSystemResponseBody>> {
    let mut file = ServeFile::new(path).ignore_multi_range_requests(true);
    let Some(validator) = request.headers().get(header::IF_RANGE).cloned() else {
        return file.try_call(request).await;
    };
    let mut whole = Request::new(Body::empty());
    whole.method_mut().clone_from(request.method());
    whole.headers_mut().clone_from(request.headers());
    whole.headers_mut().remove(header::RANGE);
    let response = file.try_call(request).await?;
    let ranged = matches!(
        response.status(),
        StatusCode::PARTIAL_CONTENT | StatusCode::RANGE_NOT_SATISFIABLE
    );
    let current = [header::ETAG, header::LAST_MODIFIED]
        .iter()
        .any(|name| response.headers().get(name) == Some(&validator));
    if ranged && !current {
        return file.try_call(whole).await;
    }
    Ok(response)
}

#[derive(Debug, PartialEq, Eq)]
enum LiveRange {
    Whole,
    Bytes(u64, u64),
    Finished,
}

/// What a still-encoding transcode can answer; unusable ranges get the whole stream, as for files.
fn live_range(headers: &axum::http::HeaderMap) -> LiveRange {
    if headers.contains_key(header::IF_RANGE) {
        return LiveRange::Whole;
    }
    let Some(spec) = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().strip_prefix("bytes="))
    else {
        return LiveRange::Whole;
    };
    let Some((start, end)) = spec.split_once('-').filter(|_| !spec.contains(',')) else {
        return LiveRange::Whole;
    };
    match (start.trim().parse::<u64>().ok(), end.trim()) {
        (Some(0), "") => LiveRange::Whole,
        (Some(_), "") => LiveRange::Finished,
        (Some(start), end) => match end.parse::<u64>() {
            Ok(end) if end >= start => LiveRange::Bytes(start, end),
            _ => LiveRange::Whole,
        },
        (None, end) if start.trim().is_empty() && end.parse::<u64>().is_ok() => LiveRange::Finished,
        (None, _) => LiveRange::Whole,
    }
}

fn live_response(body: Body, profile: &Profile) -> Response {
    let mut response = Response::new(body);
    set_transcode_headers(response.headers_mut(), profile, TRANSCODE_CACHE_CONTROL);
    response
        .headers_mut()
        .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    response
}

fn slice_response(slice: Option<Slice>, profile: &Profile) -> Response {
    let Some(slice) = slice else {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
        return response;
    };
    let total = slice
        .total
        .map_or_else(|| "*".to_owned(), |total| total.to_string());
    let range = format!("bytes {}-{}/{total}", slice.start, slice.end);
    let mut response = live_response(slice.body, profile);
    *response.status_mut() = StatusCode::PARTIAL_CONTENT;
    let headers = response.headers_mut();
    if let Ok(range) = HeaderValue::from_str(&range) {
        headers.insert(header::CONTENT_RANGE, range);
    }
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from(slice.end - slice.start + 1),
    );
    response
}

fn set_transcode_headers(
    headers: &mut axum::http::HeaderMap,
    profile: &Profile,
    cache_control: HeaderValue,
) {
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(profile.content_type()),
    );
    headers.insert(header::CACHE_CONTROL, cache_control);
    headers.insert(PLAYBACK_HEADER, HeaderValue::from_static("transcode"));
    if let Ok(id) = HeaderValue::from_str(&profile.id) {
        headers.insert(PROFILE_HEADER, id);
    }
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
        fixture_limited(tail, Settings::default()).await
    }

    async fn fixture_limited(tail: &str, settings: Settings) -> Fixture {
        let dir = TempDir::new();
        let mut config = Config::default();
        config.storage.data_dir = dir.join("data");
        config.streaming.ffmpeg_path = fake_ffmpeg(&dir, tail);
        let state = AppState::new(config, settings, Database::open_in_memory().await.unwrap());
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

    #[cfg(unix)]
    const HOLD: &str = "while [ ! -e \"$(dirname \"$0\")/go\" ]; do sleep 0.05; done\n";

    #[cfg(unix)]
    fn release(dir: &TempDir) {
        std::fs::write(dir.join("go"), "").unwrap();
    }

    fn cache_files(dir: &TempDir) -> usize {
        std::fs::read_dir(dir.join("data/cache/transcodes")).map_or(0, std::iter::Iterator::count)
    }

    fn finished_cache_files(dir: &TempDir) -> usize {
        std::fs::read_dir(dir.join("data/cache/transcodes")).map_or(0, |entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().is_none_or(|ext| ext != "part"))
                .count()
        })
    }

    async fn wait_activity(activity: &mut tokio::sync::watch::Receiver<u64>, wanted: u64) {
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            activity.wait_for(|tick| *tick >= wanted),
        )
        .await
        .expect("transcode activity timed out");
        result.expect("transcode activity channel closed");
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
        } = fixture_with(&format!("printf 'fake-transcode'\n{HOLD}")).await;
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
        release(&dir);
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
        } = fixture_with(&format!("printf 'partial'\n{HOLD}exit 1\n")).await;
        let response = send(
            &app,
            Method::GET,
            &format!("{uri}?profile=opus-128"),
            &alice,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        release(&dir);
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
        } = fixture_with(
            "printf 'fake-transcode'\nexec 1>&-\n\
             : > \"$(dirname \"$0\")/closed\"\n\
             while [ ! -e \"$(dirname \"$0\")/exit\" ]; do sleep 0.02; done\n",
        )
        .await;
        let response = send(
            &app,
            Method::GET,
            &format!("{uri}?profile=opus-128"),
            &alice,
            &[],
        )
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !dir.join("closed").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("ffmpeg did not close its output");
        assert_eq!(
            finished_cache_files(&dir),
            0,
            "nothing is stored before ffmpeg exits"
        );
        std::fs::write(dir.join("exit"), "").unwrap();
        assert_eq!(bytes(response).await, b"fake-transcode".to_vec());
        assert_eq!(
            (cache_files(&dir), finished_cache_files(&dir)),
            (1, 1),
            "the finished transcode is cached"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_stops_a_paused_transcode_at_once() {
        let Fixture {
            dir,
            state,
            app,
            alice,
            uri,
            ..
        } = fixture_with(
            "printf 'started' > \"$(dirname \"$0\")/started\"\n\
             printf 'a'\nexec sleep 30\n",
        )
        .await;
        let paused = send(
            &app,
            Method::GET,
            &format!("{uri}?profile=opus-128"),
            &alice,
            &[],
        )
        .await;
        assert_eq!(paused.status(), StatusCode::OK);
        assert!(dir.join("started").exists());
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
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
        } = fixture_with(&format!("printf 'fake-transcode'\n{HOLD}")).await;
        let url = format!("{uri}?profile=opus-128&start_ms=1000");
        let (first, second) = tokio::join!(
            send(&app, Method::GET, &url, &alice, &[]),
            send(&app, Method::GET, &url, &alice, &[]),
        );
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(second.status(), StatusCode::OK);
        release(&dir);
        let (first, second) = tokio::join!(bytes(first), bytes(second));
        assert_eq!(first, b"fake-transcode".to_vec());
        assert_eq!(second, b"fake-transcode".to_vec());
        let runs = std::fs::read_to_string(dir.join("ffmpeg-runs")).unwrap();
        assert_eq!(runs.lines().count(), 1, "one encode for one position");
    }

    async fn let_everyone_in(state: &AppState) {
        let users: Vec<i64> = state
            .auth()
            .list_users()
            .await
            .unwrap()
            .iter()
            .map(|user| user.id)
            .collect();
        let library = state.libraries().list().await.unwrap()[0].id;
        state.libraries().set_access(library, &users).await.unwrap();
    }

    fn limits(server: u32, per_user: u32) -> Settings {
        let mut settings = Settings::default();
        settings.streaming.max_concurrent_transcodes = server.try_into().unwrap();
        settings.streaming.max_transcodes_per_user = per_user.try_into().unwrap();
        settings
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn paused_listeners_do_not_hold_transcode_slots() {
        let Fixture {
            dir: _dir,
            state,
            app,
            alice,
            bob,
            uri,
            ..
        } = fixture_limited("head -c 200000 /dev/zero\n", limits(1, 1)).await;
        let_everyone_in(&state).await;
        let at = |ms: u32| format!("{uri}?profile=opus-128&start_ms={ms}");
        let paused_alice = send(&app, Method::GET, &at(0), &alice, &[]).await;
        let paused_bob = send(&app, Method::GET, &at(1000), &bob, &[]).await;
        assert_eq!(
            (paused_alice.status(), paused_bob.status()),
            (StatusCode::OK, StatusCode::OK)
        );
        let third = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            send(&app, Method::GET, &at(2000), &alice, &[]),
        )
        .await
        .expect("two paused listeners kept the only slot");
        assert_eq!(third.status(), StatusCode::OK);
        assert_eq!(
            bytes(paused_alice).await.len(),
            200_000,
            "a paused listener still gets it all"
        );
        drop(paused_bob);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn one_user_cannot_take_every_slot() {
        let Fixture {
            dir,
            state,
            app,
            alice,
            bob,
            uri,
            ..
        } = fixture_limited(&format!("printf 'a'\n{HOLD}printf 'b'\n"), limits(2, 1)).await;
        let_everyone_in(&state).await;
        let at = |ms: u32| format!("{uri}?profile=opus-128&start_ms={ms}");
        let first = send(&app, Method::GET, &at(0), &alice, &[]).await;
        assert_eq!(first.status(), StatusCode::OK);

        let runs = || {
            std::fs::read_to_string(dir.join("ffmpeg-runs"))
                .unwrap()
                .lines()
                .count()
        };
        let mut activity = state.streaming().transcode_activity();
        let before = *activity.borrow_and_update();
        let second = tokio::spawn({
            let (app, url, alice) = (app.clone(), at(1000), alice.clone());
            async move { send(&app, Method::GET, &url, &alice, &[]).await }
        });
        wait_activity(&mut activity, before + 1).await;
        assert_eq!(runs(), 1, "alice's second encode waits for her first");

        let other = send(&app, Method::GET, &at(2000), &bob, &[]).await;
        assert_eq!(other.status(), StatusCode::OK);
        assert_eq!(runs(), 2, "bob takes the free slot while alice waits");
        release(&dir);
        assert_eq!(second.await.unwrap().status(), StatusCode::OK);
        assert_eq!(runs(), 3);
        assert_eq!(bytes(first).await, b"ab".to_vec());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_listener_leaving_stops_its_encode_and_frees_the_slot() {
        let Fixture {
            dir,
            app,
            alice,
            uri,
            ..
        } = fixture_limited("printf 'a'\nexec sleep 30\n", limits(1, 1)).await;
        let at = |ms: u32| format!("{uri}?profile=opus-128&start_ms={ms}");
        let skipped = send(&app, Method::GET, &at(0), &alice, &[]).await;
        assert_eq!(skipped.status(), StatusCode::OK);
        drop(skipped);

        let next = send(&app, Method::GET, &at(1000), &alice, &[]).await;
        assert_eq!(
            next.status(),
            StatusCode::OK,
            "the skipped encode gave its slot back"
        );
        assert_eq!(
            cache_files(&dir),
            1,
            "only the live part file, nothing cached"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn followers_are_not_left_waiting_when_the_owner_gives_up() {
        let Fixture {
            dir: _dir,
            state,
            app,
            alice,
            bob,
            uri,
            ..
        } = fixture_limited("printf 'a'\nexec sleep 30\n", limits(1, 2)).await;
        let_everyone_in(&state).await;
        let at = |ms: u32| format!("{uri}?profile=opus-128&start_ms={ms}");
        let busy = send(&app, Method::GET, &at(0), &alice, &[]).await;
        assert_eq!(busy.status(), StatusCode::OK);

        let mut activity = state.streaming().transcode_activity();
        let before_owner = *activity.borrow_and_update();
        let owner = tokio::spawn({
            let (app, url, alice) = (app.clone(), at(1000), alice.clone());
            async move { send(&app, Method::GET, &url, &alice, &[]).await }
        });
        wait_activity(&mut activity, before_owner + 1).await;
        let before_follower = *activity.borrow_and_update();
        let follower = tokio::spawn({
            let (app, url, bob) = (app.clone(), at(1000), bob.clone());
            async move { send(&app, Method::GET, &url, &bob, &[]).await }
        });
        wait_activity(&mut activity, before_follower + 1).await;
        owner.abort();

        let follower = tokio::time::timeout(std::time::Duration::from_secs(30), follower)
            .await
            .expect("the follower kept waiting for an encode nobody would start")
            .unwrap();
        assert_eq!(follower.status(), StatusCode::SERVICE_UNAVAILABLE);
        drop(busy);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn byte_ranges_work_while_encoding() {
        let Fixture {
            dir,
            app,
            alice,
            uri,
            ..
        } = fixture_with(&format!("printf 'fake-'\n{HOLD}printf 'transcode'\n")).await;
        let url = format!("{uri}?profile=opus-128");
        let head = send(
            &app,
            Method::GET,
            &url,
            &alice,
            &[(header::RANGE, "bytes=0-3")],
        )
        .await;
        assert_eq!(head.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(head.headers()[header::CONTENT_RANGE], "bytes 0-3/*");
        assert_eq!(bytes(head).await, b"fake".to_vec());
        release(&dir);

        let rest = send(
            &app,
            Method::GET,
            &url,
            &alice,
            &[(header::RANGE, "bytes=5-")],
        )
        .await;
        assert_eq!(rest.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(rest.headers()[header::CONTENT_RANGE], "bytes 5-13/14");
        assert_eq!(bytes(rest).await, b"transcode".to_vec());

        let past = send(
            &app,
            Method::GET,
            &url,
            &alice,
            &[(header::RANGE, "bytes=99-120")],
        )
        .await;
        assert_eq!(past.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    }

    #[test]
    fn live_ranges_are_read_like_file_ranges() {
        use super::{LiveRange, live_range};
        let range = |value: &str| {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(header::RANGE, value.parse().unwrap());
            live_range(&headers)
        };
        assert_eq!(live_range(&axum::http::HeaderMap::new()), LiveRange::Whole);
        assert_eq!(range("bytes=0-"), LiveRange::Whole);
        assert_eq!(range("bytes=0-1"), LiveRange::Bytes(0, 1));
        assert_eq!(range("bytes=10-"), LiveRange::Finished);
        assert_eq!(range("bytes=-500"), LiveRange::Finished);
        for whole in [
            "bytes=5-2",
            "bytes=0-1,4-5",
            "items=0-1",
            "bytes=x-1",
            "bytes=-",
        ] {
            assert_eq!(range(whole), LiveRange::Whole, "{whole}");
        }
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
        let etag = headers[header::ETAG].to_str().unwrap().to_owned();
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

        for validator in [etag.as_str(), last_modified.as_str()] {
            let resume = [
                (header::RANGE, "bytes=10-19"),
                (header::IF_RANGE, validator),
            ];
            let partial = send(&app, Method::GET, &uri, &alice, &resume).await;
            assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT, "{validator}");
            assert_eq!(bytes(partial).await, &original[10..20]);
        }
        let weak = format!("W/{etag}");
        let past_end = format!("bytes={len}-");
        for (range, validator) in [("bytes=10-19", weak.as_str()), (&past_end, "\"stale\"")] {
            let resume = [(header::RANGE, range), (header::IF_RANGE, validator)];
            let whole = send(&app, Method::GET, &uri, &alice, &resume).await;
            assert_eq!(whole.status(), StatusCode::OK, "{range} {validator}");
        }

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

    #[cfg(unix)]
    #[tokio::test]
    async fn negotiation_chooses_direct_or_the_best_compatible_profile() {
        let Fixture {
            dir,
            state,
            app,
            alice,
            uri,
            original,
            ..
        } = fixture().await;
        let args = dir.join("ffmpeg-args");

        let direct = send(
            &app,
            Method::GET,
            &format!("{uri}?accept=flac"),
            &alice,
            &[],
        )
        .await;
        assert_eq!(direct.status(), StatusCode::OK);
        assert_eq!(direct.headers()["x-claveso-playback"], "direct");
        assert_eq!(direct.headers()[header::CONTENT_TYPE], "audio/flac");
        assert_eq!(bytes(direct).await, original);
        assert!(!args.exists(), "direct playback starts no transcoder");

        let transcode_uri = format!("{uri}?accept=ogg&max_bitrate_kbps=128");
        let response = send(&app, Method::GET, &transcode_uri, &alice, &[]).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-claveso-playback"], "transcode");
        assert_eq!(response.headers()["x-claveso-profile"], "opus-128");
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "audio/ogg; codecs=opus"
        );
        assert_eq!(bytes(response).await, b"fake-transcode".to_vec());
        let recorded = std::fs::read_to_string(&args).unwrap();
        let recorded: Vec<&str> = recorded.lines().collect();
        for pair in [("-c:a", "libopus"), ("-b:a", "128k"), ("-f", "ogg")] {
            assert!(
                recorded.windows(2).any(|window| window == [pair.0, pair.1]),
                "{recorded:?}"
            );
        }

        std::fs::remove_file(&args).unwrap();
        let head = send(&app, Method::HEAD, &transcode_uri, &alice, &[]).await;
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(head.headers()["x-claveso-profile"], "opus-128");
        assert!(!args.exists(), "HEAD starts no transcoder");

        let too_low = send(
            &app,
            Method::GET,
            &format!("{uri}?accept=adts&max_bitrate_kbps=128"),
            &alice,
            &[],
        )
        .await;
        assert_eq!(too_low.status(), StatusCode::NOT_ACCEPTABLE);

        let mut settings = Settings::default();
        settings
            .streaming
            .profiles
            .push(crate::streaming::Profile::new(
                "mp3-192",
                crate::streaming::Codec::Mp3,
                192,
            ));
        state.settings().replace(settings);
        let mp3 = send(
            &app,
            Method::GET,
            &format!("{uri}?accept=mp3&max_bitrate_kbps=200&start_ms=1000"),
            &alice,
            &[],
        )
        .await;
        assert_eq!(mp3.status(), StatusCode::OK);
        assert_eq!(mp3.headers()["x-claveso-profile"], "mp3-192");
        assert_eq!(bytes(mp3).await, b"fake-transcode".to_vec());
        let recorded = std::fs::read_to_string(&args).unwrap();
        let recorded: Vec<&str> = recorded.lines().collect();
        for pair in [
            ("-ss", "1.000"),
            ("-c:a", "libmp3lame"),
            ("-b:a", "192k"),
            ("-f", "mp3"),
        ] {
            assert!(
                recorded.windows(2).any(|window| window == [pair.0, pair.1]),
                "{recorded:?}"
            );
        }
    }

    #[tokio::test]
    async fn negotiation_rejects_bad_parameters_and_impossible_seeks() {
        let Fixture {
            dir,
            state,
            app,
            alice,
            uri,
            ..
        } = fixture().await;
        for query in [
            "profile=opus-128&accept=ogg",
            "accept=audio/ogg",
            "accept=",
            "max_bitrate_kbps=0&accept=ogg",
            "profile=opus-128&max_bitrate_kbps=128",
        ] {
            assert_eq!(
                send(&app, Method::GET, &format!("{uri}?{query}"), &alice, &[])
                    .await
                    .status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{query}"
            );
        }
        assert_eq!(
            send(
                &app,
                Method::GET,
                &format!("{uri}?profile=missing"),
                &alice,
                &[]
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );
        let seek_only_flac = send(
            &app,
            Method::GET,
            &format!("{uri}?accept=flac&start_ms=1000"),
            &alice,
            &[],
        )
        .await;
        assert_eq!(seek_only_flac.status(), StatusCode::NOT_ACCEPTABLE);

        let start_alone = send(
            &app,
            Method::GET,
            &format!("{uri}?start_ms=1000"),
            &alice,
            &[],
        )
        .await;
        assert_eq!(start_alone.status(), StatusCode::OK);
        assert_eq!(start_alone.headers()["x-claveso-playback"], "transcode");
        assert_eq!(start_alone.headers()["x-claveso-profile"], "aac-256");
        assert_eq!(bytes(start_alone).await, b"fake-transcode".to_vec());
        let recorded = std::fs::read_to_string(dir.join("ffmpeg-args")).unwrap();
        let recorded: Vec<&str> = recorded.lines().collect();
        assert!(recorded.windows(2).any(|window| window == ["-ss", "1.000"]));

        let zero = send(&app, Method::GET, &format!("{uri}?start_ms=0"), &alice, &[]).await;
        assert_eq!(zero.status(), StatusCode::OK);
        assert_eq!(zero.headers()["x-claveso-playback"], "direct");
        let _ = state;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn updated_profiles_reach_info_and_stream_selection() {
        let Fixture {
            dir: _dir,
            state,
            app,
            alice,
            uri,
            ..
        } = fixture().await;
        let user: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'alice'")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        let mut profiles = state.settings().current().streaming.profiles.clone();
        profiles.push(crate::streaming::Profile::new(
            "mp3-192",
            crate::streaming::Codec::Mp3,
            192,
        ));
        state
            .settings()
            .update_profiles(user, profiles)
            .await
            .unwrap();

        let info = app
            .clone()
            .oneshot(Request::get("/api/v1/info").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(info.status(), StatusCode::OK);
        let info: serde_json::Value = serde_json::from_slice(&bytes(info).await).unwrap();
        assert!(
            info["data"]["transcode_profiles"]
                .as_array()
                .unwrap()
                .iter()
                .any(|profile| profile["id"] == "mp3-192"),
            "{info}"
        );

        let response = send(
            &app,
            Method::GET,
            &format!("{uri}?accept=mp3&max_bitrate_kbps=200"),
            &alice,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-claveso-profile"], "mp3-192");
        assert_eq!(bytes(response).await, b"fake-transcode".to_vec());

        state
            .settings()
            .update_profiles(user, crate::streaming::Profile::defaults())
            .await
            .unwrap();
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
