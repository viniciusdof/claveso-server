use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use claveso_protocol::{
    ApiResponse, AuthorizeResponse, Connection, ConnectorInfo, UpdateConnectionRequest,
};

use crate::auth::AuthUser;
use crate::http::error::{HttpError, field_error};
use crate::state::AppState;

#[utoipa::path(
    get,
    path = "/api/v1/connectors",
    operation_id = "listConnectors",
    summary = "List enabled connectors",
    description = "Connectors the operator enabled, with their capabilities, account kind and user settings schema.",
    tag = "connectors",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Enabled connectors", body = ApiResponse<Vec<ConnectorInfo>>),
        (status = 401, description = "Missing, invalid or revoked token", body = claveso_protocol::ApiErrorResponse)
    )
)]
pub async fn list_connectors(
    State(state): State<AppState>,
    _user: AuthUser,
) -> Json<ApiResponse<Vec<ConnectorInfo>>> {
    Json(ApiResponse::new(state.connectors().user_facing()))
}

#[utoipa::path(
    get,
    path = "/api/v1/me/connections",
    operation_id = "listConnections",
    summary = "List the user's linked accounts",
    tag = "connectors",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Linked accounts", body = ApiResponse<Vec<Connection>>),
        (status = 401, description = "Missing, invalid or revoked token", body = claveso_protocol::ApiErrorResponse)
    )
)]
pub async fn list_connections(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<ApiResponse<Vec<Connection>>>, HttpError> {
    Ok(Json(ApiResponse::new(
        state.connectors().connections(user.user_id).await?,
    )))
}

#[utoipa::path(
    put,
    path = "/api/v1/me/connections/{id}",
    operation_id = "updateConnection",
    summary = "Link, relink or reconfigure one account",
    description = "Supplying a token links the account through the connector. Settings and the listen toggle may be sent alone.",
    tag = "connectors",
    security(("bearer_auth" = [])),
    params(("id" = String, Path, description = "Connector id")),
    request_body = UpdateConnectionRequest,
    responses(
        (status = 200, description = "Updated account", body = ApiResponse<Connection>),
        (status = 401, description = "Missing, invalid or revoked token", body = claveso_protocol::ApiErrorResponse),
        (status = 404, description = "Unknown connector or account", body = claveso_protocol::ApiErrorResponse),
        (status = 409, description = "Connector disabled or incompatible", body = claveso_protocol::ApiErrorResponse),
        (status = 422, description = "Invalid settings or rejected token", body = claveso_protocol::ApiErrorResponse)
    )
)]
pub async fn update_connection(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<String>, PathRejection>,
    body: Result<Json<UpdateConnectionRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<Connection>>, HttpError> {
    let id = id?.0;
    let Json(request) = body?;
    if request
        .token
        .as_deref()
        .is_some_and(|token| token.trim().is_empty())
    {
        return Err(HttpError::validation(vec![field_error(
            "token",
            "required",
            "Must not be empty",
        )]));
    }
    let connection = state
        .connectors()
        .update_connection(user.user_id, &id, &request)
        .await?;
    Ok(Json(ApiResponse::new(connection)))
}

#[utoipa::path(
    delete,
    path = "/api/v1/me/connections/{id}",
    operation_id = "unlinkConnection",
    summary = "Unlink one account",
    tag = "connectors",
    security(("bearer_auth" = [])),
    params(("id" = String, Path, description = "Connector id")),
    responses(
        (status = 204, description = "Account unlinked"),
        (status = 401, description = "Missing, invalid or revoked token", body = claveso_protocol::ApiErrorResponse),
        (status = 404, description = "No such linked account", body = claveso_protocol::ApiErrorResponse)
    )
)]
pub async fn unlink_connection(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<String>, PathRejection>,
) -> Result<StatusCode, HttpError> {
    let id = id?.0;
    if state.connectors().unlink(user.user_id, &id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(HttpError::not_found("Account not linked"))
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/me/connections/{id}/authorize",
    operation_id = "authorizeConnection",
    summary = "Start an OAuth link",
    description = "Returns the service URL the user must visit. The callback is handled by `/account`.",
    tag = "connectors",
    security(("bearer_auth" = [])),
    params(("id" = String, Path, description = "Connector id")),
    responses(
        (status = 200, description = "Authorization URL", body = ApiResponse<AuthorizeResponse>),
        (status = 401, description = "Missing, invalid or revoked token", body = claveso_protocol::ApiErrorResponse),
        (status = 404, description = "Unknown connector", body = claveso_protocol::ApiErrorResponse),
        (status = 409, description = "Connector disabled, not OAuth or missing public URL", body = claveso_protocol::ApiErrorResponse)
    )
)]
pub async fn authorize_connection(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<String>, PathRejection>,
) -> Result<Json<ApiResponse<AuthorizeResponse>>, HttpError> {
    let url = state.connectors().authorize(user.user_id, &id?.0)?;
    Ok(Json(ApiResponse::new(AuthorizeResponse { url })))
}

#[cfg(test)]
mod tests {
    use std::path::Path as FsPath;

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Method, Request, header};
    use http_body_util::BodyExt as _;
    use serde_json::{Value, json};
    use tower::ServiceExt as _;

    use super::*;
    use crate::config::{Config, ConnectorsConfig};
    use crate::db::Database;
    use crate::http::build_router;
    use crate::settings::Settings;
    use crate::testing::TempDir;

    struct Api {
        app: Router,
        token: String,
        state: AppState,
        _dir: TempDir,
    }

    async fn api_with(config: Config) -> Api {
        let dir = TempDir::new();
        let state = AppState::new(
            config,
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        state.connectors().init_secrets(FsPath::new(dir.path()));
        state.connectors().reload().await.unwrap();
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
        Api {
            app: build_router(state.clone()).unwrap(),
            token,
            state,
            _dir: dir,
        }
    }

    async fn api() -> Api {
        let api = api_with(Config::default()).await;
        api.state
            .connectors()
            .set_enabled("fake", true)
            .await
            .unwrap();
        api
    }

    async fn call(
        api: &Api,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let request = request
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .unwrap();
        let response = api.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn put(api: &Api, uri: &str, body: Value) -> (StatusCode, Value) {
        call(api, Method::PUT, uri, Some(&api.token), Some(body)).await
    }

    #[tokio::test]
    async fn every_connector_route_needs_a_token() {
        let api = api().await;
        for (method, uri) in [
            (Method::GET, "/api/v1/connectors"),
            (Method::GET, "/api/v1/me/connections"),
            (Method::PUT, "/api/v1/me/connections/fake"),
            (Method::DELETE, "/api/v1/me/connections/fake"),
            (Method::POST, "/api/v1/me/connections/oauth-fake/authorize"),
        ] {
            let (status, _) = call(&api, method.clone(), uri, None, Some(json!({}))).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn only_enabled_connectors_are_listed() {
        let api = api_with(Config::default()).await;
        let (status, body) = call(
            &api,
            Method::GET,
            "/api/v1/connectors",
            Some(&api.token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"], json!([]));

        api.state
            .connectors()
            .set_enabled("fake", true)
            .await
            .unwrap();
        let (_, body) = call(
            &api,
            Method::GET,
            "/api/v1/connectors",
            Some(&api.token),
            None,
        )
        .await;
        assert_eq!(body["data"][0]["id"], "fake");
    }

    #[tokio::test]
    async fn a_token_links_then_settings_change_and_unlink_removes_it() {
        let api = api().await;
        let (status, body) = put(
            &api,
            "/api/v1/me/connections/fake",
            json!({ "token": "offline" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["status"], "linked");

        let (status, body) = put(
            &api,
            "/api/v1/me/connections/fake",
            json!({ "send_listens": false }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["send_listens"], false);

        let (_, body) = call(
            &api,
            Method::GET,
            "/api/v1/me/connections",
            Some(&api.token),
            None,
        )
        .await;
        assert_eq!(body["data"][0]["connector_id"], "fake");
        assert_eq!(body["data"][0]["send_listens"], false);

        let (status, _) = call(
            &api,
            Method::DELETE,
            "/api/v1/me/connections/fake",
            Some(&api.token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call(
            &api,
            Method::DELETE,
            "/api/v1/me/connections/fake",
            Some(&api.token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn bad_link_requests_get_clear_errors() {
        let api = api().await;
        let (status, body) = put(
            &api,
            "/api/v1/me/connections/fake",
            json!({ "token": "  " }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"]["details"][0]["field"], "token");

        let (status, _) = put(
            &api,
            "/api/v1/me/connections/nope",
            json!({ "token": "offline" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = put(
            &api,
            "/api/v1/me/connections/fake",
            json!({ "send_listens": true }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "settings alone need a linked account"
        );

        api.state
            .connectors()
            .set_enabled("fake", false)
            .await
            .unwrap();
        let (status, _) = put(
            &api,
            "/api/v1/me/connections/fake",
            json!({ "token": "offline" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn a_token_the_service_cannot_check_is_rejected() {
        let api = api_with(Config {
            connectors: ConnectorsConfig { outbound: false },
            ..Config::default()
        })
        .await;
        api.state
            .connectors()
            .set_enabled("fake", true)
            .await
            .unwrap();
        let (status, body) = put(
            &api,
            "/api/v1/me/connections/fake",
            json!({ "token": "real-token" }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"]["code"], "connector_rejected");
    }

    #[tokio::test]
    async fn authorize_needs_an_enabled_oauth_connector_and_a_public_url() {
        let api = api().await;
        let uri = "/api/v1/me/connections/oauth-fake/authorize";
        let (status, _) = call(&api, Method::POST, uri, Some(&api.token), None).await;
        assert_eq!(status, StatusCode::CONFLICT, "disabled");

        api.state
            .connectors()
            .set_enabled("oauth-fake", true)
            .await
            .unwrap();
        let (status, _) = call(&api, Method::POST, uri, Some(&api.token), None).await;
        assert_eq!(status, StatusCode::CONFLICT, "no public URL");

        let (status, _) = call(
            &api,
            Method::POST,
            "/api/v1/me/connections/fake/authorize",
            Some(&api.token),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "token connectors have no OAuth"
        );
    }

    #[tokio::test]
    async fn authorize_returns_the_service_url_with_a_signed_state() {
        let mut config = Config::default();
        config.server.public_url = Some("https://music.example".to_owned());
        let api = api_with(config).await;
        api.state
            .connectors()
            .set_enabled("oauth-fake", true)
            .await
            .unwrap();
        let (status, body) = call(
            &api,
            Method::POST,
            "/api/v1/me/connections/oauth-fake/authorize",
            Some(&api.token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let url = body["data"]["url"].as_str().unwrap();
        assert!(
            url.starts_with("https://example.invalid/authorize/"),
            "{url}"
        );
        assert!(url.len() > "https://example.invalid/authorize/".len());
    }
}
