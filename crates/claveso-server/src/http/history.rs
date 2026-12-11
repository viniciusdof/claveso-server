use axum::Json;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Query, State};
use claveso_protocol::limits::MAX_HISTORY_BATCH;
use claveso_protocol::{
    ApiErrorResponse, ApiResponse, DeleteHistoryQuery, HistoryDeletion, HistoryEntry,
    HistoryReceipt, Page, PageQuery, RecordHistoryRequest,
};
use uuid::Uuid;

use crate::auth::AuthUser;
use crate::db::now_ms;
use crate::history::{HistoryError, NewEntry};
use crate::http::catalog::page_request;
use crate::http::error::{HttpError, field_error};
use crate::state::AppState;

const FUTURE_SLACK_MS: i64 = 5 * 60 * 1_000;
const MAX_AGE_MS: i64 = 365 * 24 * 60 * 60 * 1_000;

impl From<HistoryError> for HttpError {
    fn from(err: HistoryError) -> Self {
        Self::internal(&err)
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/history",
    operation_id = "recordHistory",
    summary = "Record listening history",
    description = "Stores history entries reported by this device. Safe to resend: a `client_id` is stored once.",
    tag = "history",
    security(("bearer_auth" = [])),
    request_body = RecordHistoryRequest,
    responses(
        (status = 200, description = "Batch handled", body = ApiResponse<HistoryReceipt>),
        (status = 400, description = "Malformed body", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 422, description = "Empty or too large batch, or a bad `client_id` or duration", body = ApiErrorResponse)
    )
)]
pub async fn record(
    State(state): State<AppState>,
    user: AuthUser,
    body: Result<Json<RecordHistoryRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<HistoryReceipt>>, HttpError> {
    let Json(request) = body?;
    if !(1..=MAX_HISTORY_BATCH).contains(&request.entries.len()) {
        return Err(HttpError::validation(vec![field_error(
            "entries",
            "out_of_range",
            &format!("Must hold 1 to {MAX_HISTORY_BATCH} entries"),
        )]));
    }
    let total = request.entries.len();
    let now = now_ms();
    let mut details = Vec::new();
    let mut entries = Vec::with_capacity(total);
    for (index, entry) in request.entries.into_iter().enumerate() {
        let client_id = Uuid::parse_str(&entry.client_id);
        let listened_ms = i64::try_from(entry.listened_ms);
        if client_id.is_err() {
            let field = format!("entries[{index}].client_id");
            details.push(field_error(&field, "invalid", "Must be a UUID"));
        }
        if listened_ms.is_err() {
            let field = format!("entries[{index}].listened_ms");
            details.push(field_error(&field, "out_of_range", "Too large"));
        }
        let started_at = entry.started_at;
        let started_at_ok = (now.saturating_sub(MAX_AGE_MS)..=now.saturating_add(FUTURE_SLACK_MS))
            .contains(&started_at);
        if started_at_ok && let (Ok(client_id), Ok(listened_ms)) = (client_id, listened_ms) {
            entries.push(NewEntry {
                client_id,
                track_id: entry.track_id.get(),
                kind: entry.kind,
                started_at,
                listened_ms,
            });
        }
    }
    if !details.is_empty() {
        return Err(HttpError::validation(details));
    }
    let recorded = if entries.is_empty() {
        0
    } else {
        let access = state.connect().access(user.user_id, user.device_id).await;
        state
            .history()
            .record(access.listener, user.device_id, &access.queued, &entries)
            .await?
    };
    let skipped = total - recorded;
    state.metrics().history(recorded as u64, skipped as u64);
    if recorded > 0 {
        state.listens().wake();
    }
    Ok(Json(ApiResponse::new(HistoryReceipt {
        recorded: u32::try_from(recorded).unwrap_or(u32::MAX),
        skipped: u32::try_from(skipped).unwrap_or(u32::MAX),
    })))
}

#[utoipa::path(
    get,
    path = "/api/v1/history",
    operation_id = "listHistory",
    summary = "List the user's listening history",
    description = "Newest first.",
    tag = "history",
    security(("bearer_auth" = [])),
    params(PageQuery),
    responses(
        (status = 200, description = "One page of history entries", body = ApiResponse<Page<HistoryEntry>>),
        (status = 400, description = "Malformed query string", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 422, description = "Invalid paging", body = ApiErrorResponse)
    )
)]
pub async fn list(
    State(state): State<AppState>,
    user: AuthUser,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<Page<HistoryEntry>>>, HttpError> {
    let Query(query) = query?;
    let page = page_request(query.offset, query.limit)?;
    Ok(Json(ApiResponse::new(
        state.history().list(user.user_id, page).await?,
    )))
}

#[utoipa::path(
    delete,
    path = "/api/v1/history",
    operation_id = "deleteHistory",
    summary = "Delete the user's listening history",
    description = "Everything, or only the entries started before `before`.",
    tag = "history",
    security(("bearer_auth" = [])),
    params(DeleteHistoryQuery),
    responses(
        (status = 200, description = "How many entries were deleted", body = ApiResponse<HistoryDeletion>),
        (status = 400, description = "Malformed query string", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse)
    )
)]
pub async fn delete(
    State(state): State<AppState>,
    user: AuthUser,
    query: Result<Query<DeleteHistoryQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<HistoryDeletion>>, HttpError> {
    let Query(query) = query?;
    let deleted = state
        .history()
        .delete_own(user.user_id, query.before)
        .await?;
    Ok(Json(ApiResponse::new(HistoryDeletion { deleted })))
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode, header};
    use http_body_util::BodyExt as _;
    use lofty::prelude::ItemKey;
    use serde_json::{Value, json};
    use tower::ServiceExt as _;

    use crate::config::Config;
    use crate::http::history::{FUTURE_SLACK_MS, MAX_AGE_MS};

    use crate::db::Database;
    use crate::http::build_router;
    use crate::settings::Settings;
    use crate::state::AppState;
    use crate::testing::{TempDir, put, scan};

    async fn call(
        app: &axum::Router,
        method: Method,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let uri = if body.is_some() {
            "/api/v1/history"
        } else {
            "/api/v1/history?limit=10"
        };
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    fn entry(client_id: &str, track_id: &str, started_at: i64) -> Value {
        json!({
            "client_id": client_id,
            "track_id": track_id,
            "kind": "play",
            "started_at": started_at,
            "listened_ms": 1_000,
        })
    }

    #[tokio::test]
    async fn entries_are_recorded_once_and_listed_newest_first() {
        let state = AppState::new(
            Config::default(),
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        let auth = state.auth();
        let alice = auth.create_user("alice", "password", false).await.unwrap();
        auth.create_user("bob", "password", false).await.unwrap();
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
        let duration: i64 = sqlx::query_scalar("SELECT duration_ms FROM tracks WHERE id = ?")
            .bind(track)
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        let track = track.to_string();
        let (alice_token, alice_device) = auth.sign_in("alice", "password", "phone").await.unwrap();
        let (bob_token, _) = auth.sign_in("bob", "password", "phone").await.unwrap();
        let state_libraries = state.libraries().clone();
        let app = build_router(state).unwrap();

        let first = "6f1c1f0e-0000-4000-8000-000000000001";
        let second = "6f1c1f0e-0000-4000-8000-000000000002";
        let now = crate::db::now_ms();
        let batch = json!({ "entries": [
            entry(first, &track, now - 3_000),
            entry(second, &track, now - 2_000),
            entry("6f1c1f0e-0000-4000-8000-000000000003", "42", now - 1_000),
        ]});
        let (status, body) = call(&app, Method::POST, &alice_token, Some(batch.clone())).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"], json!({ "recorded": 2, "skipped": 1 }));
        let (_, body) = call(&app, Method::POST, &alice_token, Some(batch)).await;
        assert_eq!(
            body["data"],
            json!({ "recorded": 0, "skipped": 3 }),
            "resending stores nothing twice"
        );
        let foreign = json!({ "entries": [entry("6f1c1f0e-0000-4000-8000-000000000004", &track, now - 1_000)] });
        let (_, body) = call(&app, Method::POST, &bob_token, Some(foreign)).await;
        assert_eq!(
            body["data"]["recorded"], 0,
            "tracks outside the user's libraries are skipped"
        );

        let (_, body) = call(&app, Method::GET, &alice_token, None).await;
        assert_eq!(body["data"]["total"], 2);
        let items = body["data"]["items"].as_array().unwrap();
        assert_eq!(items[0]["started_at"], now - 2_000);
        assert_eq!(items[0]["device_id"], alice_device.device_id.to_string());
        assert_eq!(items[0]["track"]["title"], "One");
        assert_eq!(items[1]["track_id"], track);
        assert_eq!(items[1]["track"]["id"], track);
        let (_, body) = call(&app, Method::GET, &bob_token, None).await;
        assert_eq!(body["data"]["total"], 0);

        let invalid = json!({ "entries": [entry("not-a-uuid", &track, now)] });
        let (status, body) = call(&app, Method::POST, &alice_token, Some(invalid)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["details"][0]["field"], "entries[0].client_id");
        let empty = json!({ "entries": [] });
        assert_eq!(
            call(&app, Method::POST, &alice_token, Some(empty)).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );

        deletion_checks(&app, &alice_token, &bob_token, now).await;
        started_at_bounds(&app, &alice_token, &track, now).await;
        listens_are_clamped(&app, &alice_token, &track, now, duration).await;
        libraries_revoked_clears_embedded_track(&state_libraries, library, &app, &alice_token)
            .await;
    }

    async fn libraries_revoked_clears_embedded_track(
        libraries: &crate::library::LibraryService,
        library: i64,
        app: &axum::Router,
        token: &str,
    ) {
        libraries.set_access(library, &[]).await.unwrap();
        let (_, body) = call(app, Method::GET, token, None).await;
        let items = body["data"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert!(items[0]["track_id"].is_string());
        assert!(items[0]["track"].is_null());
    }

    async fn started_at_bounds(app: &axum::Router, token: &str, track: &str, now: i64) {
        let too_new = now + FUTURE_SLACK_MS + 60_000;
        let too_old = now - MAX_AGE_MS - 60_000;

        let all_out_of_range = json!({ "entries": [
            entry("6f1c1f0e-0000-4000-8000-000000000005", track, too_new),
            entry("6f1c1f0e-0000-4000-8000-000000000007", track, too_old),
        ] });
        let (status, body) = call(app, Method::POST, token, Some(all_out_of_range)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"], json!({ "recorded": 0, "skipped": 2 }));
        let (_, body) = call(app, Method::GET, token, None).await;
        assert_eq!(body["data"]["total"], 0);

        let mixed = json!({ "entries": [
            entry("6f1c1f0e-0000-4000-8000-000000000008", track, too_old),
            entry("6f1c1f0e-0000-4000-8000-000000000009", track, now - 1_500),
            entry("6f1c1f0e-0000-4000-8000-00000000000a", track, too_new),
        ] });
        let (status, body) = call(app, Method::POST, token, Some(mixed)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"], json!({ "recorded": 1, "skipped": 2 }));
        let (_, body) = call(app, Method::GET, token, None).await;
        assert_eq!(body["data"]["total"], 1);
        assert_eq!(body["data"]["items"][0]["started_at"], now - 1_500);

        let overflow = json!({ "entries": [
            {
                "client_id": "6f1c1f0e-0000-4000-8000-00000000000b",
                "track_id": track,
                "kind": "play",
                "started_at": now - 1_000,
                "listened_ms": u64::MAX,
            },
            entry("6f1c1f0e-0000-4000-8000-00000000000c", track, too_old),
        ] });
        let (status, body) = call(app, Method::POST, token, Some(overflow)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["details"].as_array().unwrap().len(), 1);
        assert_eq!(
            body["error"]["details"][0]["field"],
            "entries[0].listened_ms"
        );
    }

    async fn listens_are_clamped(
        app: &axum::Router,
        token: &str,
        track: &str,
        now: i64,
        duration: i64,
    ) {
        let loud = json!({ "entries": [{
            "client_id": "6f1c1f0e-0000-4000-8000-000000000006",
            "track_id": track,
            "kind": "play",
            "started_at": now,
            "listened_ms": 5_000_000,
        }]});
        assert_eq!(
            call(app, Method::POST, token, Some(loud)).await.0,
            StatusCode::OK
        );
        let (_, body) = call(app, Method::GET, token, None).await;
        assert_eq!(
            body["data"]["items"][0]["listened_ms"],
            duration + 5_000,
            "a play cannot outlast its track by more than the slack"
        );
    }

    async fn deletion_checks(app: &axum::Router, alice: &str, bob: &str, now: i64) {
        let delete = async |uri: String, token: &str| {
            let request = Request::delete(uri)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            (status, serde_json::from_slice::<Value>(&bytes).unwrap())
        };
        let (status, body) = delete(format!("/api/v1/history?before={}", now - 2_500), alice).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["deleted"], 1, "only the older entry");
        let (_, body) = call(app, Method::GET, alice, None).await;
        assert_eq!(body["data"]["total"], 1);

        let (_, body) = delete("/api/v1/history".to_owned(), alice).await;
        assert_eq!(body["data"]["deleted"], 1);
        let (_, body) = delete("/api/v1/history".to_owned(), bob).await;
        assert_eq!(body["data"]["deleted"], 0, "only your own history");
    }
}
