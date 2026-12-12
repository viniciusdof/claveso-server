use axum::Json;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use claveso_protocol::{ApiErrorResponse, ApiResponse, Id, Library, ScanStatus, StartScanQuery};

use crate::auth::AuthUser;
use crate::http::error::HttpError;
use crate::library::LibraryError;
use crate::state::AppState;

impl From<LibraryError> for HttpError {
    fn from(err: LibraryError) -> Self {
        match err {
            LibraryError::EmptyName
            | LibraryError::NameTooLong
            | LibraryError::RelativePath
            | LibraryError::Unreadable { .. }
            | LibraryError::NotADirectory(_)
            | LibraryError::NonUtf8Path => Self::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_library",
                err.to_string(),
            ),
            LibraryError::NameTaken(_) | LibraryError::Overlaps { .. } => {
                Self::new(StatusCode::CONFLICT, "conflict", err.to_string())
            }
            LibraryError::NotFound => Self::not_found(err.to_string()),
            LibraryError::Database(_) | LibraryError::Clock(_) => Self::internal(&err),
        }
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/libraries",
    operation_id = "listLibraries",
    summary = "List the libraries the user can access",
    tag = "library",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Accessible libraries", body = ApiResponse<Vec<Library>>),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse)
    )
)]
pub async fn list(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<ApiResponse<Vec<Library>>>, HttpError> {
    Ok(Json(ApiResponse::new(
        state.libraries().accessible(user.user_id).await?,
    )))
}

#[utoipa::path(
    post,
    path = "/api/v1/libraries/{id}/scan",
    operation_id = "startLibraryScan",
    summary = "Scan a library",
    description = "Starts a scan unless one is already running, and returns its status. The scan stops instead of marking more than `scan.max_missing_percent` of the tracks missing at once, which is what an unmounted share looks like; `force=true` skips that check. Admins only.",
    tag = "library",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Library id"), StartScanQuery),
    responses(
        (status = 202, description = "Scan running", body = ApiResponse<Option<ScanStatus>>),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 403, description = "Not an admin", body = ApiErrorResponse),
        (status = 404, description = "No such library", body = ApiErrorResponse)
    )
)]
pub async fn start_scan(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
    params: Result<Query<StartScanQuery>, QueryRejection>,
) -> Result<(StatusCode, Json<ApiResponse<Option<ScanStatus>>>), HttpError> {
    let Query(params) = params?;
    let id = admin_library(&state, &user, id).await?;
    let _started = state.scanner().start(id, params.force);
    let status = state.scanner().status(id);
    Ok((StatusCode::ACCEPTED, Json(ApiResponse::new(status))))
}

#[utoipa::path(
    get,
    path = "/api/v1/libraries/{id}/scan",
    operation_id = "getLibraryScan",
    summary = "Get the latest scan of a library",
    description = "`null` when the library was never scanned. Admins only.",
    tag = "library",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Library id")),
    responses(
        (status = 200, description = "Latest scan", body = ApiResponse<Option<ScanStatus>>),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 403, description = "Not an admin", body = ApiErrorResponse),
        (status = 404, description = "No such library", body = ApiErrorResponse)
    )
)]
pub async fn scan_status(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
) -> Result<Json<ApiResponse<Option<ScanStatus>>>, HttpError> {
    let id = admin_library(&state, &user, id).await?;
    Ok(Json(ApiResponse::new(state.scanner().status(id))))
}

async fn admin_library(
    state: &AppState,
    user: &AuthUser,
    id: Result<Path<Id>, PathRejection>,
) -> Result<i64, HttpError> {
    if !user.is_admin {
        return Err(HttpError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Only admins can scan libraries",
        ));
    }
    let id = id?.0.get();
    state.libraries().get(id).await?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, header};
    use http_body_util::BodyExt as _;
    use serde_json::Value;
    use tower::ServiceExt as _;

    use crate::config::Config;

    use crate::db::Database;
    use crate::http::build_router;
    use crate::settings::Settings;
    use crate::state::AppState;
    use crate::testing::TempDir;

    #[tokio::test]
    async fn lists_only_granted_libraries_without_paths() {
        let state = AppState::new(
            Config::default(),
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        let alice = state
            .auth()
            .create_user("alice", "password", true)
            .await
            .unwrap();
        let dir = TempDir::new();
        let libraries = state.libraries();
        let music_id = libraries
            .create("Music", &dir.child("music"), None)
            .await
            .unwrap();
        libraries
            .create("Books", &dir.child("books"), None)
            .await
            .unwrap();
        libraries.set_access(music_id, &[alice]).await.unwrap();
        let (token, _) = state
            .auth()
            .sign_in("alice", "password", "phone")
            .await
            .unwrap();

        let response = build_router(state)
            .unwrap()
            .oneshot(
                Request::get("/api/v1/libraries")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(
            body["data"].as_array().unwrap().len(),
            1,
            "admins need a grant too"
        );
        assert_eq!(body["data"][0]["name"], "Music");
        assert!(body["data"][0].get("root_path").is_none());
    }

    #[tokio::test]
    async fn only_admins_scan_libraries() {
        let state = AppState::new(
            Config::default(),
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        let auth = state.auth();
        auth.create_user("root", "password", true).await.unwrap();
        auth.create_user("bob", "password", false).await.unwrap();
        let dir = TempDir::new();
        let id = state
            .libraries()
            .create("Music", &dir.child("music"), None)
            .await
            .unwrap();
        let (root, _) = auth.sign_in("root", "password", "phone").await.unwrap();
        let (bob, _) = auth.sign_in("bob", "password", "phone").await.unwrap();
        let app = build_router(state).unwrap();
        let send = |method: &str, uri: String, token: &str| {
            let request = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap();
            let app = app.clone();
            async move {
                let response = app.oneshot(request).await.unwrap();
                let status = response.status();
                let bytes = response.into_body().collect().await.unwrap().to_bytes();
                (status, serde_json::from_slice::<Value>(&bytes).unwrap())
            }
        };
        let scan = format!("/api/v1/libraries/{id}/scan");

        assert_eq!(
            send("GET", scan.clone(), &root).await.1["data"],
            Value::Null
        );
        assert_eq!(
            send("POST", scan.clone(), &bob).await.0,
            axum::http::StatusCode::FORBIDDEN
        );
        let (status, body) = send("POST", scan.clone(), &root).await;
        assert_eq!(status, axum::http::StatusCode::ACCEPTED);
        assert!(body["data"]["state"].is_string(), "{body}");
        let (status, body) = send("POST", format!("{scan}?force=true"), &root).await;
        assert_eq!(status, axum::http::StatusCode::ACCEPTED, "{body}");
        let (status, body) = send("POST", format!("{scan}?force=soon"), &root).await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
        let (status, body) = send("GET", scan, &root).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert!(body["data"]["state"].is_string(), "{body}");
        assert_eq!(
            send("POST", "/api/v1/libraries/1/scan".to_owned(), &root)
                .await
                .0,
            axum::http::StatusCode::NOT_FOUND
        );
    }
}
