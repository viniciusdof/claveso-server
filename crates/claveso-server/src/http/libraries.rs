use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use claveso_protocol::{ApiErrorResponse, ApiResponse, Library};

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
            LibraryError::Database(_) => Self::internal(&err),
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
        state.libraries().accessible(&user.user_id).await?,
    )))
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
    use crate::state::AppState;

    #[tokio::test]
    async fn lists_only_granted_libraries_without_paths() {
        let state = AppState::new(Config::default(), Database::open_in_memory().await.unwrap());
        let alice = state
            .auth()
            .create_user("alice", "password", true)
            .await
            .unwrap();
        let dir = std::env::temp_dir();
        let dir = std::fs::canonicalize(dir).unwrap();
        let music = dir.join(format!("claveso-api-{}", uuid::Uuid::new_v4()));
        let books = dir.join(format!("claveso-api-{}", uuid::Uuid::new_v4()));
        for path in [&music, &books] {
            std::fs::create_dir_all(path).unwrap();
        }
        let libraries = state.libraries();
        let music_id = libraries
            .create("Music", music.to_str().unwrap())
            .await
            .unwrap();
        libraries
            .create("Books", books.to_str().unwrap())
            .await
            .unwrap();
        libraries.set_access(&music_id, &[alice]).await.unwrap();
        let (token, _) = state
            .auth()
            .login("alice", "password", "phone")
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
        for path in [music, books] {
            std::fs::remove_dir_all(path).unwrap();
        }
    }
}
