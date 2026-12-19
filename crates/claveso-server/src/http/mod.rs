pub mod auth;
pub mod autoplay;
pub mod catalog;
pub mod client_ip;
pub mod connect;
pub mod connectors;
pub mod error;
pub mod favorites;
pub mod health;
pub mod history;
pub mod info;
pub mod libraries;
pub mod limits;
pub mod listens;
pub mod observe;
pub mod playlists;
pub mod serve;
pub mod session;
pub mod streaming;

use std::time::Duration;

use axum::extract::DefaultBodyLimit;
use axum::http::{HeaderValue, header};
use axum::middleware;
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use claveso_protocol::{AlbumSort, ApiError, ApiErrorResponse, FavoriteKind, FieldError};
use tower::limit::ConcurrencyLimitLayer;
use tower_http::compression::predicate::{NotForContentType, Predicate as _};
use tower_http::compression::{CompressionLayer, DefaultPredicate};
use tower_http::cors::{AllowOrigin, CorsLayer};
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::{Modify, OpenApi};
use utoipa_axum::router::{OpenApiRouter, UtoipaMethodRouterExt as _};
use utoipa_axum::routes;
use utoipa_scalar::{Scalar, Servable as _};

use crate::error::ServerError;
use crate::state::AppState;

struct SecurityAddon;

impl Modify for SecurityAddon {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let components = openapi.components.get_or_insert_default();
        components.add_security_scheme(
            "bearer_auth",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .bearer_format("token")
                    .description(Some("Revocable per-device Bearer token"))
                    .build(),
            ),
        );
    }
}

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Claveso API",
        version = env!("CARGO_PKG_VERSION"),
        description = "Self-hosted, headless music streaming and playback orchestration server."
    ),
    modifiers(&SecurityAddon),
    components(schemas(ApiErrorResponse, ApiError, FieldError, AlbumSort, FavoriteKind)),
    tags(
        (name = "system", description = "Health probes and server capability discovery"),
        (name = "auth", description = "Device sign-in and tokens"),
        (name = "library", description = "Music libraries"),
        (name = "catalog", description = "Artists, albums, tracks and search"),
        (name = "streaming", description = "Audio delivery"),
        (name = "connect", description = "Real-time playback sessions, shared devices and Jams"),
        (name = "history", description = "Listening history"),
        (name = "listening", description = "When a play counts as a listen"),
        (name = "playlists", description = "The user's playlists"),
        (name = "connectors", description = "External services linked to the user's account")
    )
)]
pub struct ApiDoc;

pub fn build_router(state: AppState) -> Result<Router, ServerError> {
    build_router_with(state, limits::REQUEST_TIMEOUT)
}

fn api_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(health::healthz))
        .routes(routes!(health::readyz))
        .routes(routes!(info::server_info))
        .routes(routes!(auth::sign_in))
        .routes(routes!(auth::sign_out))
        .routes(routes!(auth::current_user))
        .routes(routes!(favorites::list))
        .routes(routes!(favorites::add, favorites::remove))
        .routes(routes!(libraries::list))
        .routes(routes!(libraries::start_scan, libraries::scan_status))
        .routes(routes!(catalog::list_artists))
        .routes(routes!(catalog::get_artist))
        .routes(routes!(catalog::get_artist_image))
        .routes(routes!(catalog::list_similar_artists))
        .routes(routes!(catalog::list_top_tracks))
        .routes(routes!(catalog::list_similar_tracks))
        .routes(routes!(catalog::list_albums))
        .routes(routes!(catalog::list_tracks))
        .routes(routes!(catalog::list_genres))
        .routes(routes!(catalog::get_album))
        .routes(routes!(catalog::get_album_cover))
        .routes(routes!(catalog::get_track))
        .routes(routes!(catalog::get_tracks_batch))
        .routes(routes!(catalog::get_track_waveform))
        .routes(routes!(catalog::get_track_lyrics))
        .routes(routes!(catalog::get_track_lyrics_search))
        .routes(routes!(catalog::save_track_lyrics))
        .routes(routes!(catalog::reset_track_lyrics))
        .routes(routes!(streaming::stream_track))
        .routes(routes!(connect::connect))
        .routes(routes!(session::invite, session::invitations))
        .routes(routes!(session::accept))
        .routes(routes!(session::dismiss))
        .routes(routes!(session::set_role))
        .routes(routes!(session::remove_member))
        .routes(routes!(session::end))
        .routes(routes!(session::leave))
        .routes(routes!(autoplay::enqueue))
        .routes(
            routes!(history::record, history::list, history::delete)
                .layer(DefaultBodyLimit::max(limits::MAX_HISTORY_BODY_BYTES)),
        )
        .routes(routes!(listens::get_rule, listens::set_rule))
        .routes(routes!(catalog::search))
        .routes(
            routes!(playlists::list, playlists::create)
                .layer(DefaultBodyLimit::max(limits::MAX_PLAYLIST_BODY_BYTES)),
        )
        .routes(
            routes!(playlists::get, playlists::patch, playlists::delete)
                .layer(DefaultBodyLimit::max(limits::MAX_PLAYLIST_BODY_BYTES)),
        )
        .routes(routes!(connectors::list_connectors))
        .routes(routes!(connectors::list_connections))
        .routes(routes!(
            connectors::update_connection,
            connectors::unlink_connection
        ))
        .routes(routes!(connectors::authorize_connection))
}

fn build_router_with(state: AppState, request_timeout: Duration) -> Result<Router, ServerError> {
    let cors = build_cors_layer(&state.config().server.cors_allowed_origins)?;
    let openapi_enabled = state.config().openapi.enabled;
    let public_url = state.config().server.public_url.clone();
    let admin = crate::admin::router(state.clone());
    let account = crate::account::router(state.clone());
    let web = crate::web::router(state.clone());
    let observe = middleware::from_fn_with_state(state.clone(), observe::observe);

    let (router, api) = api_routes().with_state(state).split_for_parts();

    let router = router.merge(admin).merge(account).merge(web);
    let mut api = api;
    if let Some(url) = &public_url {
        api.servers = Some(vec![utoipa::openapi::Server::new(url)]);
    }
    let router = if openapi_enabled {
        let openapi_json = api.clone();
        router.merge(Scalar::with_url("/api/docs", api)).route(
            "/api/openapi.json",
            get(move || {
                let spec = openapi_json.clone();
                async move { Json(spec) }
            }),
        )
    } else {
        router
    };

    Ok(router
        .fallback(error::not_found_fallback)
        .layer(DefaultBodyLimit::max(limits::MAX_BODY_BYTES))
        .layer(ConcurrencyLimitLayer::new(limits::MAX_CONCURRENT_REQUESTS))
        .layer(middleware::from_fn_with_state(
            request_timeout,
            limits::timeout,
        ))
        .layer(observe)
        .layer(
            CompressionLayer::new()
                .compress_when(DefaultPredicate::new().and(NotForContentType::const_new("audio/"))),
        )
        .layer(cors)
        .layer(middleware::map_response(security_headers)))
}

async fn security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, "frame-ancestors 'none'"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "same-origin"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

fn build_cors_layer(allowed_origins: &[String]) -> Result<CorsLayer, ServerError> {
    if allowed_origins.is_empty() {
        return Ok(CorsLayer::new());
    }

    if allowed_origins.iter().any(|origin| origin == "*") {
        return Ok(CorsLayer::permissive());
    }

    let origins = allowed_origins
        .iter()
        .map(|origin| {
            HeaderValue::from_str(origin).map_err(|err| ServerError::InvalidCorsOrigin {
                origin: origin.clone(),
                reason: err.to_string(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods(tower_http::cors::Any)
        .allow_headers(tower_http::cors::Any))
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use claveso_protocol::{
        API_VERSION, ApiErrorResponse, ApiResponse, CONNECT_PROTOCOL_VERSION, HealthResponse,
        HealthStatus, ServerInfo,
    };
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;

    use super::*;
    use crate::config::Config;
    use crate::db::Database;
    use crate::settings::Settings;

    async fn test_state(config: Config) -> AppState {
        AppState::new(
            config,
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        )
    }

    async fn json_body<T: serde::de::DeserializeOwned>(response: axum::response::Response) -> T {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn every_response_carries_the_security_headers() {
        let app = build_router(test_state(Config::default()).await).unwrap();
        for uri in ["/setup", "/api/v1/info", "/api/v1/me", "/missing"] {
            let request = Request::get(uri).body(Body::empty()).unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            let headers = response.headers();
            assert_eq!(
                headers[header::CONTENT_SECURITY_POLICY],
                "frame-ancestors 'none'",
                "{uri}"
            );
            assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff", "{uri}");
            assert_eq!(headers[header::REFERRER_POLICY], "same-origin", "{uri}");
        }
    }

    #[tokio::test]
    async fn healthz_and_readyz_reflect_readiness_state() {
        let state = test_state(Config::default()).await;
        let app = build_router(state.clone()).unwrap();

        let health_res = app
            .clone()
            .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(health_res.status(), StatusCode::OK);
        assert_eq!(
            json_body::<HealthResponse>(health_res).await.status,
            HealthStatus::Ok
        );

        let ready_res = app
            .clone()
            .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(ready_res.status(), StatusCode::OK);

        state.set_ready(false);

        let not_ready_res = app
            .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(not_ready_res.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            json_body::<HealthResponse>(not_ready_res).await.status,
            HealthStatus::Unavailable
        );
    }

    #[tokio::test]
    async fn info_endpoint_returns_enveloped_capabilities() {
        let app = build_router(test_state(Config::default()).await).unwrap();

        let response = app
            .oneshot(Request::get("/api/v1/info").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let envelope: ApiResponse<ServerInfo> = json_body(response).await;
        assert_eq!(envelope.data.name, "claveso");
        assert_eq!(envelope.data.api_version, API_VERSION);
        assert_eq!(
            envelope.data.connect_protocol_version,
            CONNECT_PROTOCOL_VERSION
        );
        assert!(envelope.data.features.openapi);
        assert!(envelope.data.features.transcoding);
        assert_eq!(envelope.data.transcode_profiles.len(), 2);
    }

    #[tokio::test]
    async fn info_hides_transcoding_when_ffmpeg_is_unavailable() {
        let state = test_state(Config::default()).await;
        state.set_transcoding(false);
        let app = build_router(state).unwrap();

        let response = app
            .oneshot(Request::get("/api/v1/info").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let envelope: ApiResponse<ServerInfo> = json_body(response).await;
        assert!(!envelope.data.features.transcoding);
        assert_eq!(envelope.data.transcode_profiles, Vec::new());
    }

    #[tokio::test]
    async fn request_bodies_have_explicit_limits() {
        let state = test_state(Config::default()).await;
        state
            .auth()
            .create_user("alice", "password", false)
            .await
            .unwrap();
        let (token, _) = state
            .auth()
            .sign_in("alice", "password", "phone")
            .await
            .unwrap();
        let app = build_router(state).unwrap();

        let oversized = app
            .clone()
            .oneshot(
                Request::post("/api/v1/auth/sign-in")
                    .header(header::CONTENT_TYPE, "application/json")
                    .extension(axum::extract::ConnectInfo(
                        "192.0.2.1:1".parse::<std::net::SocketAddr>().unwrap(),
                    ))
                    .body(Body::from(" ".repeat(limits::MAX_BODY_BYTES + 1)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let entries: Vec<_> = (0..500)
            .map(|index| {
                serde_json::json!({
                    "client_id": "x".repeat(200),
                    "track_id": index.to_string(),
                    "kind": "play",
                    "started_at": 0,
                    "listened_ms": 0,
                })
            })
            .collect();
        let body = serde_json::json!({ "entries": entries }).to_string();
        assert!(body.len() > limits::MAX_BODY_BYTES);
        let response = app
            .oneshot(
                Request::post("/api/v1/history")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn the_request_timeout_is_wired_into_the_router() {
        let state = test_state(Config::default()).await;
        state
            .auth()
            .create_user("alice", "password", false)
            .await
            .unwrap();
        let sign_in = |app: &Router| {
            app.clone().oneshot(
                Request::post("/api/v1/auth/sign-in")
                    .header(header::CONTENT_TYPE, "application/json")
                    .extension(axum::extract::ConnectInfo(
                        "192.0.2.1:1".parse::<std::net::SocketAddr>().unwrap(),
                    ))
                    .body(Body::from(
                        serde_json::json!({
                            "username": "alice",
                            "password": "wrong",
                            "device_name": "phone",
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
        };

        let impatient = build_router_with(state.clone(), Duration::from_millis(1)).unwrap();
        assert_eq!(
            sign_in(&impatient).await.unwrap().status(),
            StatusCode::REQUEST_TIMEOUT
        );

        let patient = build_router(state).unwrap();
        assert_eq!(
            sign_in(&patient).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn the_stream_exemption_matches_the_real_route() {
        let app = build_router(test_state(Config::default()).await).unwrap();
        let spec: serde_json::Value = json_body(
            app.oneshot(
                Request::get("/api/openapi.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
        )
        .await;
        let paths = spec["paths"].as_object().unwrap();
        let stream_paths: Vec<_> = paths
            .keys()
            .filter(|path| path.ends_with("/stream"))
            .collect();
        assert_eq!(stream_paths, ["/api/v1/tracks/{id}/stream"]);

        let concrete = |path: &str| {
            Request::get(path.replace("{id}", "1"))
                .body(Body::empty())
                .unwrap()
        };
        assert!(limits::is_stream(&concrete(stream_paths[0])));
        for path in paths.keys().filter(|path| *path != stream_paths[0]) {
            assert!(!limits::is_stream(&concrete(path)), "{path}");
        }
    }

    #[tokio::test]
    async fn unknown_route_returns_standard_json_not_found() {
        let app = build_router(test_state(Config::default()).await).unwrap();

        let response = app
            .oneshot(
                Request::get("/api/v1/does-not-exist")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let body: ApiErrorResponse = json_body(response).await;
        assert_eq!(body.error.code, "not_found");
    }

    #[tokio::test]
    async fn openapi_and_scalar_routes_serve_complete_spec() {
        let app = build_router(test_state(Config::default()).await).unwrap();

        let spec_res = app
            .clone()
            .oneshot(
                Request::get("/api/openapi.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(spec_res.status(), StatusCode::OK);
        let spec: serde_json::Value = json_body(spec_res).await;

        assert_eq!(
            spec["paths"]["/api/v1/info"]["get"]["operationId"],
            "getServerInfo"
        );
        assert!(spec["paths"]["/api/v1/info"]["get"]["summary"].is_string());
        assert!(spec["paths"]["/healthz"]["get"]["operationId"].is_string());
        assert!(spec["paths"]["/readyz"]["get"]["operationId"].is_string());
        assert!(spec["components"]["securitySchemes"]["bearer_auth"].is_object());
        assert!(spec["components"]["schemas"]["ApiErrorResponse"].is_object());

        let docs_res = app
            .oneshot(Request::get("/api/docs").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(docs_res.status(), StatusCode::OK);
        assert!(spec.get("servers").is_none());
    }

    #[tokio::test]
    async fn openapi_documents_the_enforced_limits() {
        use claveso_protocol::limits::{
            COVER_SIZES, DEFAULT_PAGE_LIMIT, DEFAULT_SEARCH_LIMIT, MAX_DEVICE_NAME_CHARS,
            MAX_HISTORY_BATCH, MAX_PAGE_LIMIT, MAX_PLAYLIST_LEN, MAX_PLAYLIST_NAME_CHARS,
            MAX_RULE_DEPTH, MAX_RULE_TEXT_CHARS, MAX_RULES, MAX_SEARCH_LIMIT,
            MAX_SEARCH_QUERY_CHARS, MAX_SORT_KEYS,
        };

        let app = build_router(test_state(Config::default()).await).unwrap();
        let response = app
            .oneshot(
                Request::get("/api/openapi.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let spec: serde_json::Value = json_body(response).await;
        let param = |path: &str, name: &str| {
            spec["paths"][path]["get"]["parameters"]
                .as_array()
                .and_then(|params| params.iter().find(|param| param["name"] == name))
                .and_then(|param| param["description"].as_str())
                .unwrap_or_default()
                .to_owned()
        };
        let property = |schema: &str, name: &str| {
            spec["components"]["schemas"][schema]["properties"][name]["description"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        };
        let page = [
            format!("1 to {MAX_PAGE_LIMIT}"),
            format!("defaults to {DEFAULT_PAGE_LIMIT}"),
        ];
        let sizes: Vec<String> = COVER_SIZES.iter().map(u32::to_string).collect();
        let cases = [
            (param("/api/v1/artists", "limit"), page.to_vec()),
            (param("/api/v1/albums", "limit"), page.to_vec()),
            (param("/api/v1/history", "limit"), page.to_vec()),
            (
                param("/api/v1/search", "limit"),
                vec![
                    format!("1 to {MAX_SEARCH_LIMIT}"),
                    format!("defaults to {DEFAULT_SEARCH_LIMIT}"),
                ],
            ),
            (
                param("/api/v1/search", "q"),
                vec![format!("at most {MAX_SEARCH_QUERY_CHARS} characters")],
            ),
            (
                param("/api/v1/albums/{id}/cover", "size"),
                vec![sizes.join(" or ")],
            ),
            (
                property("RecordHistoryRequest", "entries"),
                vec![format!("1 to {MAX_HISTORY_BATCH}")],
            ),
            (
                property("SignInRequest", "device_name"),
                vec![format!("at most {MAX_DEVICE_NAME_CHARS} characters")],
            ),
            (
                property("CreatePlaylistRequest", "name"),
                vec![format!("1 to {MAX_PLAYLIST_NAME_CHARS} characters")],
            ),
            (
                property("CreatePlaylistRequest", "tracks"),
                vec![format!("at most {MAX_PLAYLIST_LEN}")],
            ),
            (
                property("SmartRules", "match"),
                vec![
                    format!("at most {MAX_RULES} rules"),
                    format!("at most {MAX_RULE_DEPTH} deep"),
                ],
            ),
            (
                property("SmartRules", "sort"),
                vec![format!("at most {MAX_SORT_KEYS}")],
            ),
            (
                property("TextMatch", "value"),
                vec![format!("1 to {MAX_RULE_TEXT_CHARS} characters")],
            ),
        ];
        for (description, expected) in cases {
            for text in expected {
                assert!(
                    description.contains(&text),
                    "{description:?} lacks {text:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn openapi_lists_the_public_url_as_server() {
        let mut config = Config::default();
        config.server.public_url = Some("https://music.example".to_owned());
        let app = build_router(test_state(config).await).unwrap();

        let response = app
            .oneshot(
                Request::get("/api/openapi.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let spec: serde_json::Value = json_body(response).await;
        assert_eq!(spec["servers"][0]["url"], "https://music.example");
    }

    #[tokio::test]
    async fn openapi_routes_disabled_when_configured_off() {
        let mut config = Config::default();
        config.openapi.enabled = false;
        let app = build_router(test_state(config).await).unwrap();

        let spec_res = app
            .oneshot(
                Request::get("/api/openapi.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(spec_res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn cors_allows_configured_origin() {
        let mut config = Config::default();
        config.server.cors_allowed_origins = vec!["https://player.example.com".to_owned()];
        let app = build_router(test_state(config).await).unwrap();

        let response = app
            .oneshot(
                Request::get("/api/v1/info")
                    .header(header::ORIGIN, "https://player.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&HeaderValue::from_static("https://player.example.com"))
        );
    }

    #[tokio::test]
    async fn cors_allows_wildcard_origin() {
        let mut config = Config::default();
        config.server.cors_allowed_origins = vec!["*".to_owned()];
        let app = build_router(test_state(config).await).unwrap();

        let response = app
            .oneshot(
                Request::get("/api/v1/info")
                    .header(header::ORIGIN, "https://any.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&HeaderValue::from_static("*"))
        );
    }

    #[tokio::test]
    async fn cors_rejects_invalid_origin_header() {
        let mut config = Config::default();
        config.server.cors_allowed_origins = vec!["https://bad\norigin".to_owned()];

        let err = build_router(test_state(config).await).unwrap_err();
        assert!(matches!(err, ServerError::InvalidCorsOrigin { .. }));
    }
}
