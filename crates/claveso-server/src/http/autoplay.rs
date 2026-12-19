use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::StatusCode;
use claveso_protocol::limits::{DEFAULT_AUTOPLAY_LIMIT, MAX_AUTOPLAY_LIMIT};
use claveso_protocol::{ApiErrorResponse, ApiResponse, AutoplayRequest, AutoplayResult, Id};

use crate::auth::AuthUser;
use crate::autoplay::AutoplayError;
use crate::connect::CommandError;
use crate::http::error::{HttpError, field_error};
use crate::state::AppState;

impl From<AutoplayError> for HttpError {
    fn from(err: AutoplayError) -> Self {
        match err {
            AutoplayError::UnknownTrack => Self::not_found("Track not found"),
            AutoplayError::UnknownArtist => Self::not_found("Artist not found"),
            AutoplayError::Database(err) => Self::internal(&err),
        }
    }
}

fn command_error(err: &CommandError) -> HttpError {
    if matches!(err, CommandError::UnknownDevice) {
        return HttpError::new(
            StatusCode::CONFLICT,
            "not_connected",
            "Join Connect before requesting autoplay",
        );
    }
    let code = err.code();
    let status = match &err {
        CommandError::Forbidden => StatusCode::FORBIDDEN,
        CommandError::Internal => return HttpError::internal(err),
        _ => StatusCode::CONFLICT,
    };
    HttpError::new(status, code, err.to_string())
}

fn autoplay_limit(limit: Option<u32>) -> Result<usize, HttpError> {
    let limit = limit.unwrap_or(DEFAULT_AUTOPLAY_LIMIT);
    if !(1..=MAX_AUTOPLAY_LIMIT).contains(&limit) {
        return Err(HttpError::validation(vec![field_error(
            "limit",
            "out_of_range",
            &format!("Must be 1 to {MAX_AUTOPLAY_LIMIT}"),
        )]));
    }
    Ok(usize::try_from(limit).unwrap_or_default())
}

#[utoipa::path(
    post,
    path = "/api/v1/session/autoplay",
    operation_id = "enqueueAutoplay",
    summary = "Pick tracks for a seed and append them to the Connect queue",
    description = "Uses similar artists and tracks, genres, favorites and listening history, limited to tracks the user can play. Tracks already in the queue and the seed track are left out. The caller's device must have joined Connect first.",
    tag = "connect",
    security(("bearer_auth" = [])),
    request_body = AutoplayRequest,
    responses(
        (status = 200, description = "Tracks appended to the queue, best first", body = ApiResponse<AutoplayResult>),
        (status = 400, description = "Malformed body", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 403, description = "The caller's role in the session cannot change the queue", body = ApiErrorResponse),
        (status = 404, description = "No such seed track or artist in the user's libraries", body = ApiErrorResponse),
        (status = 409, description = "The device is not in a Connect session, or the queue would exceed its limit", body = ApiErrorResponse),
        (status = 422, description = "Invalid limit", body = ApiErrorResponse)
    )
)]
pub async fn enqueue(
    State(state): State<AppState>,
    user: AuthUser,
    body: Result<Json<AutoplayRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<AutoplayResult>>, HttpError> {
    let Json(request) = body?;
    let limit = autoplay_limit(request.limit)?;
    let queued = state.connect().queued(user.user_id, user.device_id);
    let tracks = state
        .autoplay()
        .select(user.user_id, &queued, request.seed, limit)
        .await?;
    if !tracks.is_empty() {
        let ids: Vec<Id> = tracks.iter().map(|track| track.id).collect();
        state
            .connect()
            .enqueue(Id::from(user.user_id), Id::from(user.device_id), ids)
            .await
            .map_err(|err| command_error(&err))?;
    }
    Ok(Json(ApiResponse::new(AutoplayResult { tracks })))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use axum::body::Body;
    use axum::http::{Request, header};
    use http_body_util::BodyExt as _;
    use lofty::prelude::ItemKey;
    use tower::ServiceExt as _;

    use crate::config::Config;
    use crate::connect::Joining;
    use crate::db::Database;
    use crate::http::build_router;
    use crate::settings::Settings;
    use crate::state::AppState;
    use crate::testing::{TempDir, put, scan};

    use super::*;

    struct Fixture {
        _dir: TempDir,
        state: AppState,
        app: axum::Router,
        token: String,
        device_id: i64,
        seed: i64,
        related: i64,
        same_artist: i64,
        other: i64,
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one fixture builds the music library and its relations"
    )]
    async fn fixture() -> Fixture {
        let dir = TempDir::new();
        let state = AppState::new(
            Config::default(),
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        let user = state
            .auth()
            .create_user("alice", "password", false)
            .await
            .unwrap();
        let root = dir.child("music");
        let tags = |title, artist, genre| {
            [
                (ItemKey::TrackTitle, title),
                (ItemKey::TrackArtist, artist),
                (ItemKey::Genre, genre),
            ]
        };
        put(
            Path::new(&root),
            "1.flac",
            "silence.flac",
            &tags("Seed", "Band A", "Rock"),
        );
        put(
            Path::new(&root),
            "2.flac",
            "silence.flac",
            &tags("Related", "Band B", "Pop"),
        );
        put(
            Path::new(&root),
            "3.flac",
            "silence.flac",
            &tags("Same", "Band A", "Rock"),
        );
        put(
            Path::new(&root),
            "4.flac",
            "silence.flac",
            &tags("Other", "Band C", "Jazz"),
        );
        let library = state
            .libraries()
            .create("Music", &root, None)
            .await
            .unwrap();
        state
            .libraries()
            .set_access(library, &[user])
            .await
            .unwrap();
        scan(state.db(), &state.libraries().get(library).await.unwrap()).await;
        state.connectors().set_enabled("fake", true).await.unwrap();
        let id = |title: &'static str| {
            let pool = state.db().pool().clone();
            async move {
                sqlx::query_scalar::<_, i64>("SELECT id FROM tracks WHERE title = ?")
                    .bind(title)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        let seed = id("Seed").await;
        let related = id("Related").await;
        let same_artist = id("Same").await;
        let other = id("Other").await;
        sqlx::query("INSERT INTO track_related VALUES (?, 'fake', ?, ?)")
            .bind(seed)
            .bind(r#"[{"key":"related","artist":"bandb"}]"#)
            .bind(crate::db::now_ms())
            .execute(state.db().pool())
            .await
            .unwrap();
        let (token, auth) = state
            .auth()
            .sign_in("alice", "password", "phone")
            .await
            .unwrap();
        let device_id = auth.device_id;
        let joined = state.connect().join(Joining {
            user_id: Id::from(user),
            username: "alice".to_owned(),
            device_id: Id::from(device_id),
            name: "phone".to_owned(),
            player: true,
            shared: false,
        });
        let app = build_router(state.clone()).unwrap();
        drop(joined);
        Fixture {
            _dir: dir,
            state,
            app,
            token,
            device_id,
            seed,
            related,
            same_artist,
            other,
        }
    }

    async fn post(
        app: &axum::Router,
        token: &str,
        body: &serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/session/autoplay")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn autoplay_enqueues_selected_tracks_and_skips_queued_or_hidden_ones() {
        let f = fixture().await;
        let user_id = sqlx::query_scalar::<_, i64>("SELECT id FROM users")
            .fetch_one(f.state.db().pool())
            .await
            .unwrap();
        let joined_tracks = vec![Id::from(f.seed), Id::from(f.other)];
        f.state
            .connect()
            .enqueue(Id::from(user_id), Id::from(f.device_id), joined_tracks)
            .await
            .unwrap();
        let body = serde_json::json!({
            "seed": {"kind": "track", "id": f.seed.to_string()},
            "limit": 10,
        });
        let (status, response) = post(&f.app, &f.token, &body).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let titles: Vec<&str> = response["data"]["tracks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|track| track["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, ["Related", "Same"]);
        let queued = f.state.connect().queued(user_id, f.device_id);
        assert_eq!(
            queued,
            [f.seed, f.other, f.related, f.same_artist],
            "autoplay appends to the existing queue"
        );
        assert_eq!(queued.iter().filter(|&&id| id == f.other).count(), 1);
        assert_eq!(queued.iter().filter(|&&id| id == f.seed).count(), 1);
    }

    #[tokio::test]
    async fn autoplay_requires_a_connected_device_and_valid_input() {
        let f = fixture().await;
        let body = serde_json::json!({
            "seed": {"kind": "track", "id": f.seed.to_string()},
            "limit": 10,
        });
        for limit in [0, 51] {
            let mut invalid = body.clone();
            invalid["limit"] = serde_json::json!(limit);
            let (status, _) = post(&f.app, &f.token, &invalid).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{limit}");
        }
        let unknown = serde_json::json!({
            "seed": {"kind": "artist", "id": "999999"},
            "limit": 10,
        });
        let (status, response) = post(&f.app, &f.token, &unknown).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{response}");

        let (other_token, _) = f
            .state
            .auth()
            .sign_in("alice", "password", "laptop")
            .await
            .unwrap();
        let (status, response) = post(&f.app, &other_token, &body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{response}");
        assert_eq!(response["error"]["code"], "not_connected");
    }
}
