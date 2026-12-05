use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use claveso_protocol::{ApiResponse, SetListenRule, UserListenRule};

use crate::auth::AuthUser;
use crate::http::error::{HttpError, field_error};
use crate::listens::ListensError;
use crate::state::AppState;

impl From<ListensError> for HttpError {
    fn from(err: ListensError) -> Self {
        match err {
            ListensError::Invalid(reason) => {
                Self::validation(vec![field_error("rule", "invalid", reason)])
            }
            ListensError::Database(_) => Self::internal(&err),
        }
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/me/listen-rule",
    operation_id = "getListenRule",
    summary = "Get the user's listen rule",
    description = "The effective rule, the server default it inherits, and whether the user set their own.",
    tag = "listening",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Effective rule", body = ApiResponse<UserListenRule>),
        (status = 401, description = "Missing, invalid or revoked token", body = claveso_protocol::ApiErrorResponse)
    )
)]
pub async fn get_rule(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<ApiResponse<UserListenRule>>, HttpError> {
    Ok(Json(ApiResponse::new(
        state.listens().rule(user.user_id).await?,
    )))
}

#[utoipa::path(
    put,
    path = "/api/v1/me/listen-rule",
    operation_id = "setListenRule",
    summary = "Set or clear the user's listen rule",
    description = "Send `{\"rule\": {…}}` to override the server default, or `{\"rule\": null}` to inherit it again.",
    tag = "listening",
    security(("bearer_auth" = [])),
    request_body = SetListenRule,
    responses(
        (status = 200, description = "Effective rule", body = ApiResponse<UserListenRule>),
        (status = 400, description = "Malformed body", body = claveso_protocol::ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = claveso_protocol::ApiErrorResponse),
        (status = 422, description = "Invalid rule", body = claveso_protocol::ApiErrorResponse)
    )
)]
pub async fn set_rule(
    State(state): State<AppState>,
    user: AuthUser,
    body: Result<Json<SetListenRule>, JsonRejection>,
) -> Result<Json<ApiResponse<UserListenRule>>, HttpError> {
    let Json(request) = body?;
    Ok(Json(ApiResponse::new(
        state.listens().set_rule(user.user_id, request.rule).await?,
    )))
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode, header};
    use http_body_util::BodyExt as _;
    use serde_json::{Value, json};
    use tower::ServiceExt as _;

    use crate::config::Config;
    use crate::db::Database;
    use crate::http::build_router;
    use crate::settings::Settings;
    use crate::state::AppState;

    async fn signed_in() -> (Router, String) {
        let state = AppState::new(
            Config::default(),
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        state
            .auth()
            .create_user("alice", "password1", false)
            .await
            .unwrap();
        let (token, _) = state
            .auth()
            .sign_in("alice", "password1", "phone")
            .await
            .unwrap();
        (build_router(state).unwrap(), token)
    }

    async fn call(
        app: &Router,
        method: Method,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri("/api/v1/me/listen-rule")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn the_rule_can_be_overridden_and_inherited_again() {
        let (app, token) = signed_in().await;

        let (status, body) = call(&app, Method::GET, &token, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["custom"], false);
        assert_eq!(body["data"]["rule"], body["data"]["server"]);
        assert_eq!(body["data"]["rule"]["min_track_ms"], 30_000);
        assert_eq!(body["data"]["rule"]["percent"], 50);
        assert_eq!(body["data"]["rule"]["max_ms"], 240_000);

        let custom = json!({ "min_track_ms": 0, "percent": 1, "max_ms": 0 });
        let (status, body) = call(&app, Method::PUT, &token, Some(json!({ "rule": custom }))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["custom"], true);
        assert_eq!(body["data"]["rule"], custom);

        let (status, _) = call(
            &app,
            Method::PUT,
            &token,
            Some(json!({ "rule": { "min_track_ms": 0, "percent": 0, "max_ms": 0 } })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        let (status, body) = call(&app, Method::PUT, &token, Some(json!({ "rule": null }))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["custom"], false);
        assert_eq!(body["data"]["rule"], body["data"]["server"]);
    }
}
