mod libraries;
mod settings;
mod system;
mod users;

use std::net::SocketAddr;
use std::time::Duration;

use askama::Template;
use axum::extract::{ConnectInfo, FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use serde::Deserialize;

use crate::auth::{AdminUser, AuthError};
use crate::http::client_ip::{client_ip, forwarded_https};
use crate::http::error::HttpError;
use crate::metrics::{LoginChannel, LoginOutcome};
use crate::state::AppState;

const SESSION_COOKIE: &str = "claveso_admin";
/// Versioned paths, so browsers may cache them forever.
pub(crate) const HTMX_PATH: &str = "/admin/static/vendor/htmx-2.0.11.min.js";
pub(crate) const ALPINE_PATH: &str = "/admin/static/vendor/alpine-3.17.6.min.js";
/// Ours and unversioned, so they are revalidated instead.
pub(crate) const ADMIN_JS_PATH: &str = "/admin/static/admin.js";
pub(crate) const ADMIN_CSS_PATH: &str = "/admin/static/admin.css";
const SPLIT_JS_PATH: &str = "/admin/static/split.js";

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/admin", get(dashboard))
        .route("/admin/setup", get(setup_page).post(setup_submit))
        .route("/admin/login", get(login_page).post(login_submit))
        .route("/admin/logout", post(logout))
        .route("/admin/users", get(users::list).post(users::create))
        .route("/admin/users/{id}", get(users::show))
        .route(
            "/admin/users/{id}/devices/{device_id}/revoke",
            post(users::revoke_device),
        )
        .route(
            "/admin/users/{id}/sessions/{session_id}/revoke",
            post(users::end_session),
        )
        .route("/admin/users/{id}/delete", post(users::delete))
        .route("/admin/users/{id}/role", post(users::set_role))
        .route("/admin/users/{id}/password", post(users::set_password))
        .route(
            "/admin/libraries",
            get(libraries::list).post(libraries::create),
        )
        .route("/admin/libraries/scan", post(libraries::scan_all))
        .route("/admin/libraries/browse", get(libraries::browse))
        .route("/admin/libraries/{id}", get(libraries::show))
        .route("/admin/libraries/{id}/access", post(libraries::set_access))
        .route("/admin/libraries/{id}/delete", post(libraries::delete))
        .route(
            "/admin/libraries/{id}/scan",
            get(libraries::scan_status).post(libraries::start_scan),
        )
        .route("/admin/system", get(system::page))
        .route("/admin/settings", get(settings::page).post(settings::save))
        .route("/admin/settings/history", get(settings::history))
        .route(
            HTMX_PATH,
            get(|| async {
                asset(
                    JS,
                    IMMUTABLE,
                    include_bytes!("../../static/vendor/htmx-2.0.11.min.js"),
                )
            }),
        )
        .route(
            ADMIN_JS_PATH,
            get(|| async { asset(JS, "no-cache", include_bytes!("../../static/admin.js")) }),
        )
        .route(
            ADMIN_CSS_PATH,
            get(|| async { asset(CSS, "no-cache", include_bytes!("../../static/admin.css")) }),
        )
        .route(
            SPLIT_JS_PATH,
            get(|| async { asset(JS, "no-cache", include_bytes!("../../static/split.js")) }),
        )
        .route(
            ALPINE_PATH,
            get(|| async {
                asset(
                    JS,
                    IMMUTABLE,
                    include_bytes!("../../static/vendor/alpine-3.17.6.min.js"),
                )
            }),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            reject_cross_site,
        ))
        .with_state(state)
}

#[derive(Template)]
#[template(path = "admin/setup.html")]
struct SetupPage {
    username: String,
    error: Option<String>,
    min_password_chars: usize,
}

#[derive(Template)]
#[template(path = "admin/login.html")]
struct LoginPage {
    username: String,
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "admin/dashboard.html")]
struct DashboardPage {
    username: String,
}

#[derive(Deserialize)]
struct SetupForm {
    #[serde(default)]
    setup_code: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    password_confirm: String,
}

#[derive(Deserialize)]
struct LoginForm {
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
}

struct AdminSession {
    user: AdminUser,
    token: String,
}

impl FromRequestParts<AppState> for AdminSession {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Response> {
        let to_login = || {
            if parts.headers.contains_key("hx-request") {
                (StatusCode::UNAUTHORIZED, [("hx-redirect", "/admin/login")]).into_response()
            } else {
                Redirect::to("/admin/login").into_response()
            }
        };
        let token = session_token(&parts.headers).ok_or_else(to_login)?;
        match state.auth().authenticate_admin_session(&token).await {
            Ok(user) => Ok(Self { user, token }),
            Err(AuthError::InvalidToken) => Err(to_login()),
            Err(err) => Err(HttpError::from(err).into_response()),
        }
    }
}

/// CSRF: `Sec-Fetch-Site`, else `Origin`. Neither means it is not a browser.
fn is_same_origin(method: &Method, headers: &HeaderMap, public_url: Option<&str>) -> bool {
    if method.is_safe() {
        return true;
    }
    let value = |name| headers.get(name).and_then(|v| v.to_str().ok());
    if let Some(site) = value(header::HeaderName::from_static("sec-fetch-site")) {
        return matches!(site, "same-origin" | "none");
    }
    match value(header::ORIGIN) {
        None => true,
        Some(origin) => {
            public_url == Some(origin)
                || origin.split_once("://").map(|(_, host)| host) == value(header::HOST)
        }
    }
}

async fn reject_cross_site(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let public_url = state.config().server.public_url.as_deref();
    if is_same_origin(request.method(), request.headers(), public_url) {
        next.run(request).await
    } else {
        HttpError::new(
            StatusCode::FORBIDDEN,
            "cross_site_request",
            "Cross-site request rejected",
        )
        .into_response()
    }
}

const JS: &str = "text/javascript; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";
/// Vendored files have versioned names, so they never change under one URL.
const IMMUTABLE: &str = "public, max-age=31536000, immutable";

fn asset(
    content_type: &'static str,
    cache: &'static str,
    body: &'static [u8],
) -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, cache),
        ],
        body,
    )
}

async fn dashboard(session: AdminSession) -> Response {
    render(
        StatusCode::OK,
        &DashboardPage {
            username: session.user.username,
        },
    )
}

async fn setup_page(State(state): State<AppState>) -> Response {
    match state.auth().has_users().await {
        Ok(true) => Redirect::to("/admin/login").into_response(),
        Ok(false) => render(StatusCode::OK, &setup_form(&state, String::new(), None)),
        Err(err) => HttpError::from(err).into_response(),
    }
}

async fn setup_submit(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(form): Form<SetupForm>,
) -> Response {
    if let Err(message) = rate_limit(&state, LoginChannel::Setup, peer, &headers) {
        let page = setup_form(&state, form.username, Some(message));
        return render(StatusCode::TOO_MANY_REQUESTS, &page);
    }
    if form.password != form.password_confirm {
        let page = setup_form(
            &state,
            form.username,
            Some("Passwords do not match".to_owned()),
        );
        return render(StatusCode::UNPROCESSABLE_ENTITY, &page);
    }
    let admin = match state
        .auth()
        .create_first_admin(&form.setup_code, &form.username, &form.password)
        .await
    {
        Ok(admin) => admin,
        Err(AuthError::SetupComplete) => return Redirect::to("/admin/login").into_response(),
        Err(
            err @ (AuthError::InvalidSetupCode
            | AuthError::InvalidUsername
            | AuthError::PasswordTooShort(_)),
        ) => {
            let page = setup_form(&state, form.username, Some(capitalize(&err.to_string())));
            return render(StatusCode::UNPROCESSABLE_ENTITY, &page);
        }
        Err(err) => return HttpError::from(err).into_response(),
    };
    match state.auth().start_admin_session(&admin).await {
        Ok(token) => signed_in(&state, peer, &headers, &token),
        Err(err) => HttpError::from(err).into_response(),
    }
}

async fn login_page(State(state): State<AppState>) -> Response {
    match state.auth().has_users().await {
        Ok(false) => Redirect::to("/admin/setup").into_response(),
        Ok(true) => render(
            StatusCode::OK,
            &LoginPage {
                username: String::new(),
                error: None,
            },
        ),
        Err(err) => HttpError::from(err).into_response(),
    }
}

async fn login_submit(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    let failed = |status, error: String| {
        render(
            status,
            &LoginPage {
                username: form.username.clone(),
                error: Some(error),
            },
        )
    };

    if let Err(message) = rate_limit(&state, LoginChannel::Admin, peer, &headers) {
        return failed(StatusCode::TOO_MANY_REQUESTS, message);
    }

    let result = state
        .auth()
        .admin_login(form.username.trim(), &form.password)
        .await;
    state
        .metrics()
        .login(LoginChannel::Admin, LoginOutcome::of(&result));
    match result {
        Ok((token, _)) => signed_in(&state, peer, &headers, &token),
        Err(AuthError::InvalidCredentials) => failed(
            StatusCode::UNAUTHORIZED,
            "Invalid username or password".to_owned(),
        ),
        Err(err) => HttpError::from(err).into_response(),
    }
}

async fn logout(State(state): State<AppState>, session: AdminSession) -> Response {
    if let Err(err) = state.auth().end_admin_session(&session.token).await {
        return HttpError::from(err).into_response();
    }
    let clear = format!("{SESSION_COOKIE}=; Path=/admin; HttpOnly; SameSite=Strict; Max-Age=0");
    match HeaderValue::try_from(clear) {
        Ok(cookie) => {
            ([(header::SET_COOKIE, cookie)], Redirect::to("/admin/login")).into_response()
        }
        Err(err) => HttpError::internal(&err).into_response(),
    }
}

/// `Err` is the message to show.
fn rate_limit(
    state: &AppState,
    channel: LoginChannel,
    peer: SocketAddr,
    headers: &HeaderMap,
) -> Result<(), String> {
    let client = client_ip(peer.ip(), headers, &state.config().server.trusted_proxies);
    state
        .login_limiter()
        .check(channel, client)
        .map_err(|wait| {
            state.metrics().login(channel, LoginOutcome::RateLimited);
            let secs = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
            format!("Too many attempts; try again in {secs} s")
        })
}

fn signed_in(state: &AppState, peer: SocketAddr, headers: &HeaderMap, token: &str) -> Response {
    let server = &state.config().server;
    let secure =
        server.public_https() || forwarded_https(peer.ip(), headers, &server.trusted_proxies);
    // Idle expiry is enforced server-side.
    match session_cookie(token, state.auth().admin_session_limits().max, secure) {
        Ok(cookie) => ([(header::SET_COOKIE, cookie)], Redirect::to("/admin")).into_response(),
        Err(err) => HttpError::internal(&err).into_response(),
    }
}

fn session_cookie(
    token: &str,
    max_age: Duration,
    secure: bool,
) -> Result<HeaderValue, header::InvalidHeaderValue> {
    let secure = if secure { "; Secure" } else { "" };
    HeaderValue::try_from(format!(
        "{SESSION_COOKIE}={token}; Path=/admin; HttpOnly; SameSite=Strict; Max-Age={}{secure}",
        max_age.as_secs()
    ))
}

fn session_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| *name == SESSION_COOKIE)
        .map(|(_, value)| value.to_owned())
}

fn setup_form(state: &AppState, username: String, error: Option<String>) -> SetupPage {
    SetupPage {
        username,
        error,
        min_password_chars: state.auth().min_password_chars(),
    }
}

/// Unix milliseconds as `YYYY-MM-DD HH:MM` in UTC.
fn format_utc(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, time) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's days-to-civil algorithm.
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        time / 3600,
        time % 3600 / 60
    )
}

fn capitalize(message: &str) -> String {
    let mut chars = message.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn render(status: StatusCode, page: &impl Template) -> Response {
    match page.render() {
        Ok(html) => (status, [(header::CACHE_CONTROL, "no-store")], Html(html)).into_response(),
        Err(err) => HttpError::internal(&err).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;

    use super::*;
    use crate::config::Config;
    use crate::db::Database;
    use crate::settings::Settings;
    use crate::testing::{TempDir, fixture};

    async fn app() -> (Router, String) {
        let state = AppState::new(
            Config::default(),
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        let code = format!("setup_code={}&", state.auth().setup_code());
        (crate::http::build_router(state).unwrap(), code)
    }

    pub(super) async fn signed_in(config: Config) -> (Router, AppState, String) {
        let state = AppState::new(
            config,
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        let code = state.auth().setup_code().to_owned();
        let app = crate::http::build_router(state.clone()).unwrap();
        let body = format!(
            "setup_code={code}&username=root&password=password1&password_confirm=password1"
        );
        let (_, headers, _) = send(&app, post_form("/admin/setup", &body, None)).await;
        (app, state, cookie(&headers))
    }

    pub(super) fn get_with(uri: &str, cookie: Option<&str>) -> axum::http::Request<Body> {
        let mut request = axum::http::Request::get(uri);
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        request.body(Body::empty()).unwrap()
    }

    pub(super) fn post_form(
        uri: &str,
        body: &str,
        cookie: Option<&str>,
    ) -> axum::http::Request<Body> {
        let mut request = axum::http::Request::post(uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("sec-fetch-site", "same-origin")
            .extension(ConnectInfo(SocketAddr::from(([192, 0, 2, 1], 5000))));
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        request.body(Body::from(body.to_owned())).unwrap()
    }

    pub(super) async fn send(
        app: &Router,
        request: axum::http::Request<Body>,
    ) -> (StatusCode, HeaderMap, String) {
        let response = app.clone().oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        (
            parts.status,
            parts.headers,
            String::from_utf8(bytes.to_vec()).unwrap(),
        )
    }

    pub(super) fn location(headers: &HeaderMap) -> &str {
        headers[header::LOCATION].to_str().unwrap()
    }

    pub(super) fn cookie(headers: &HeaderMap) -> String {
        let set_cookie = headers[header::SET_COOKIE].to_str().unwrap();
        set_cookie.split(';').next().unwrap().to_owned()
    }

    #[tokio::test]
    async fn first_run_setup_signs_the_admin_in_and_closes_setup() {
        let (app, code) = app().await;

        let (status, headers, _) = send(&app, get_with("/admin", None)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/admin/login");
        let (_, headers, _) = send(&app, get_with("/admin/login", None)).await;
        assert_eq!(location(&headers), "/admin/setup");

        let (status, headers, _) = send(
            &app,
            post_form(
                "/admin/setup",
                &format!("{code}username=root&password=password1&password_confirm=password1"),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/admin");
        let set_cookie = headers[header::SET_COOKIE].to_str().unwrap();
        assert!(set_cookie.contains("HttpOnly") && set_cookie.contains("SameSite=Strict"));
        assert!(!set_cookie.contains("Secure"), "plain HTTP without a proxy");
        let session = cookie(&headers);

        let (status, headers, body) = send(&app, get_with("/admin", Some(&session))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert!(body.contains("<strong>root</strong>"));

        let (_, headers, _) = send(&app, get_with("/admin/setup", None)).await;
        assert_eq!(location(&headers), "/admin/login");
        let (_, headers, _) = send(
            &app,
            post_form(
                "/admin/setup",
                &format!("{code}username=evil&password=password1&password_confirm=password1"),
                None,
            ),
        )
        .await;
        assert_eq!(location(&headers), "/admin/login");
    }

    #[tokio::test]
    async fn https_public_url_marks_the_session_cookie_secure() {
        let mut config = Config::default();
        config.server.public_url = Some("https://music.example".to_owned());
        let state = AppState::new(
            config,
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        let code = format!("setup_code={}&", state.auth().setup_code());
        let app = crate::http::build_router(state).unwrap();

        let body = format!("{code}username=root&password=password1&password_confirm=password1");
        let (status, headers, _) = send(&app, post_form("/admin/setup", &body, None)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let set_cookie = headers[header::SET_COOKIE].to_str().unwrap();
        assert!(set_cookie.ends_with("; Secure"), "{set_cookie}");
    }

    #[tokio::test]
    async fn setup_attempts_are_rate_limited() {
        let mut settings = Settings::default();
        settings.auth.login_attempts_per_minute = std::num::NonZeroU32::MIN;
        let state = AppState::new(
            Config::default(),
            settings,
            Database::open_in_memory().await.unwrap(),
        );
        let app = crate::http::build_router(state).unwrap();
        let body = "setup_code=wrong&username=root&password=password1&password_confirm=password1";

        let (status, _, _) = send(&app, post_form("/admin/setup", body, None)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _, html) = send(&app, post_form("/admin/setup", body, None)).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(html.contains("Too many attempts"), "{html}");
    }

    #[tokio::test]
    async fn setup_shows_validation_errors() {
        let (app, code) = app().await;
        for (body, message) in [
            (
                "username=root&password=password1&password_confirm=other",
                "Passwords do not match",
            ),
            (
                "username=root&password=short&password_confirm=short",
                "at least 8 characters",
            ),
            (
                "username=+&password=password1&password_confirm=password1",
                "Username must be 1 to 100 characters",
            ),
        ] {
            let body = format!("{code}{body}");
            let (status, _, html) = send(&app, post_form("/admin/setup", &body, None)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert!(html.contains(message), "{body}: {html}");
        }

        let body = "setup_code=wrong&username=root&password=password1&password_confirm=password1";
        let (status, _, html) = send(&app, post_form("/admin/setup", body, None)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(html.contains("Invalid setup code"), "{html}");
    }

    #[tokio::test]
    async fn login_and_logout() {
        let (app, code) = app().await;
        send(
            &app,
            post_form(
                "/admin/setup",
                &format!("{code}username=root&password=password1&password_confirm=password1"),
                None,
            ),
        )
        .await;

        let (status, _, html) = send(
            &app,
            post_form("/admin/login", "username=root&password=wrong", None),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(html.contains("Invalid username or password"));
        assert!(html.contains(r#"value="root""#), "keeps the username");

        let (status, headers, _) = send(
            &app,
            post_form("/admin/login", "username=root&password=password1", None),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let session = cookie(&headers);

        let (_, headers, _) = send(&app, post_form("/admin/logout", "", Some(&session))).await;
        assert_eq!(location(&headers), "/admin/login");
        assert!(
            headers[header::SET_COOKIE]
                .to_str()
                .unwrap()
                .contains("Max-Age=0")
        );
        let (status, _, _) = send(&app, get_with("/admin", Some(&session))).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "session ended");
    }

    #[tokio::test]
    async fn usernames_are_html_escaped() {
        let (app, code) = app().await;
        let (_, html_headers, html) = send(
            &app,
            post_form(
                "/admin/setup",
                &format!("{code}username=%3Cscript%3E&password=short&password_confirm=short"),
                None,
            ),
        )
        .await;
        assert!(!html.contains("<script>"), "{html}");
        assert!(
            html_headers[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/html")
        );
    }

    async fn signed_in_root(app: &Router, code: &str) -> String {
        let body = format!("{code}username=root&password=password1&password_confirm=password1");
        let (_, headers, _) = send(app, post_form("/admin/setup", &body, None)).await;
        cookie(&headers)
    }

    fn user_id(html: &str, username: &str) -> String {
        let row = &html[html.find(&format!(">{username}</a>")).unwrap()..];
        let action = &row[row.find("/admin/users/").unwrap() + "/admin/users/".len()..];
        action[..action.find('/').unwrap()].to_owned()
    }

    #[tokio::test]
    async fn user_pages_require_a_session() {
        let (app, _) = app().await;
        let (status, headers, _) = send(&app, get_with("/admin/users", None)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/admin/login");
        let (_, headers, _) = send(
            &app,
            post_form("/admin/users", "username=x&password=password1", None),
        )
        .await;
        assert_eq!(location(&headers), "/admin/login");
    }

    #[tokio::test]
    async fn admins_set_passwords_and_their_own_signs_them_out() {
        let (app, code) = app().await;
        let session = signed_in_root(&app, &code).await;
        let me = Some(session.as_str());
        send(
            &app,
            post_form("/admin/users", "username=bob&password=password1", me),
        )
        .await;
        let (_, _, html) = send(&app, get_with("/admin/users", me)).await;
        let (bob, root) = (user_id(&html, "bob"), user_id(&html, "root"));

        let (status, _, html) = send(
            &app,
            post_form(&format!("/admin/users/{bob}/password"), "password=x", me),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(html.contains("at least 8"), "{html}");
        let (_, headers, _) = send(
            &app,
            post_form(
                &format!("/admin/users/{bob}/password"),
                "password=bob-new-pass",
                me,
            ),
        )
        .await;
        assert_eq!(location(&headers), "/admin/users");

        let (_, headers, _) = send(
            &app,
            post_form(
                &format!("/admin/users/{root}/password"),
                "password=root-new-pass",
                me,
            ),
        )
        .await;
        assert_eq!(location(&headers), "/admin/login");
        let (_, headers, _) = send(&app, get_with("/admin/users", me)).await;
        assert_eq!(
            location(&headers),
            "/admin/login",
            "the old session is gone"
        );
    }

    #[tokio::test]
    async fn admins_manage_users() {
        let (app, code) = app().await;
        let session = signed_in_root(&app, &code).await;
        let me = Some(session.as_str());

        let (status, headers, _) = send(
            &app,
            post_form("/admin/users", "username=bob&password=password1", me),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/admin/users");

        let (status, _, html) = send(
            &app,
            post_form("/admin/users", "username=BOB&password=password1", me),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            html.contains("already taken") && html.contains(r#"value="BOB""#),
            "{html}"
        );

        let (_, _, html) = send(&app, get_with("/admin/users", me)).await;
        assert!(html.contains("root</a> (you)"));
        let bob = user_id(&html, "bob");

        let role = format!("/admin/users/{bob}/role");
        send(&app, post_form(&role, "is_admin=true", me)).await;
        let (_, _, html) = send(&app, get_with("/admin/users", me)).await;
        assert!(html.contains("Remove admin"), "bob is now an admin");
        send(&app, post_form(&role, "is_admin=false", me)).await;

        let (status, _, _) = send(
            &app,
            post_form(&format!("/admin/users/{bob}/delete"), "", me),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let (_, _, html) = send(&app, get_with("/admin/users", me)).await;
        assert!(!html.contains("<td>bob</td>"));

        let (status, _, html) = send(
            &app,
            post_form(&format!("/admin/users/{bob}/delete"), "", me),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(html.contains("User not found"));
    }

    #[tokio::test]
    async fn own_row_has_no_actions() {
        let (app, code) = app().await;
        let session = signed_in_root(&app, &code).await;
        let (_, _, html) = send(&app, get_with("/admin/users", Some(&session))).await;
        assert!(html.contains("root</a> (you)"));
        assert!(
            !html.contains("/delete") && !html.contains("/role"),
            "{html}"
        );
    }

    /// Alpine ignores directives outside an `x-data` scope, so these would submit unasked.
    #[tokio::test]
    async fn destructive_forms_ask_for_confirmation() {
        let (app, code) = app().await;
        let session = signed_in_root(&app, &code).await;
        let me = Some(session.as_str());
        let alice = "username=alice&password=password1";
        send(&app, post_form("/admin/users", alice, me)).await;
        let dir = TempDir::new();
        let body = format!("name=Music&path={}", dir.path());
        let (_, headers, _) = send(&app, post_form("/admin/libraries", &body, me)).await;
        let library = location(&headers).to_owned();
        let (_, _, users) = send(&app, get_with("/admin/users", me)).await;
        let alice_id = users
            .split("/admin/users/")
            .filter_map(|rest| rest.split('"').next())
            .find(|id| {
                id.chars().all(|c| c.is_ascii_digit()) && users.contains(&format!("{id}\">alice"))
            })
            .unwrap()
            .to_owned();
        let (_, _, user) = send(&app, get_with(&format!("/admin/users/{alice_id}"), me)).await;
        let (_, _, library) = send(&app, get_with(&library, me)).await;

        for html in [users, user, library] {
            for form in html.split("<form").skip(1) {
                let tag = &form[..form.find('>').unwrap()];
                if tag.contains("$store.confirm.ask") {
                    assert!(
                        tag.contains("x-data") || tag.contains(r#"x-show="editing""#),
                        "{tag}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn admins_scan_every_library_at_once() {
        let (app, code) = app().await;
        let session = signed_in_root(&app, &code).await;
        let dir = TempDir::new();
        let body = format!("name=Music&path={}", dir.path());
        send(&app, post_form("/admin/libraries", &body, Some(&session))).await;

        let (_, _, html) = send(&app, get_with("/admin/libraries", Some(&session))).await;
        assert!(html.contains(r#"hx-post="/admin/libraries/scan""#));
        let (status, _, _) =
            send(&app, post_form("/admin/libraries/scan", "", Some(&session))).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn admins_manage_libraries_and_access() {
        let (app, code) = app().await;
        let session = signed_in_root(&app, &code).await;
        let me = Some(session.as_str());
        let dir = TempDir::new();
        let path = dir.path();

        let (status, _, html) = send(
            &app,
            post_form("/admin/libraries", "name=Music&path=relative/dir", me),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(html.contains("Path must be absolute") && html.contains(r#"value="Music""#));

        let (status, headers, _) = send(
            &app,
            post_form("/admin/libraries", &format!("name=Music&path={path}"), me),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let page = location(&headers).to_owned();

        let (_, _, html) = send(&app, get_with(&page, me)).await;
        assert!(html.contains(path) && !html.contains(" checked"));
        let field = &html[html.find("name=\"user_").unwrap() + "name=\"".len()..];
        let field = &field[..field.find('"').unwrap()];

        send(
            &app,
            post_form(&format!("{page}/access"), &format!("{field}=on"), me),
        )
        .await;
        let (_, _, html) = send(&app, get_with(&page, me)).await;
        assert!(html.contains(" checked"), "root now has access");
        let (_, _, html) = send(&app, get_with("/admin/libraries", me)).await;
        assert!(html.contains("<td>1</td>"), "{html}");

        let (_, headers, _) = send(&app, post_form(&format!("{page}/delete"), "", me)).await;
        assert_eq!(location(&headers), "/admin/libraries");
        let (status, _, _) = send(&app, get_with(&page, me)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_folder_picker_lists_subfolders_as_a_fragment() {
        let (app, code) = app().await;
        let session = signed_in_root(&app, &code).await;
        let me = Some(session.as_str());
        let dir = TempDir::new();
        dir.child("My Music");
        let path = dir.path();

        let (_, _, page) = send(&app, get_with("/admin/libraries", me)).await;
        assert!(
            page.contains(r#"x-data="folderPicker(&#34;&#34;)""#),
            "{page}"
        );

        let uri = format!("/admin/libraries/browse?path={}", path.replace(' ', "%20"));
        let (status, _, html) = send(&app, get_with(&uri, me)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            html.starts_with(r#"<div id="browser">"#),
            "fragment: {html}"
        );
        assert!(
            html.contains(">My Music/<") && html.contains("My%20Music"),
            "{html}"
        );
        assert!(html.contains(&format!(r#"data-path="{path}""#)), "{html}");

        let (_, _, html) = send(
            &app,
            get_with("/admin/libraries/browse?path=/no/such/dir", me),
        )
        .await;
        assert!(html.contains("Cannot read /no/such/dir") && !html.contains("Select this folder"));

        let (_, headers, _) = send(&app, get_with(&uri, None)).await;
        assert_eq!(location(&headers), "/admin/login");

        let mut expired = post_form("/admin/libraries/scan", "", None);
        expired
            .headers_mut()
            .insert("hx-request", HeaderValue::from_static("true"));
        let (status, headers, _) = send(&app, expired).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(headers["hx-redirect"], "/admin/login");
    }

    #[tokio::test]
    async fn new_libraries_are_scanned_and_scans_can_be_restarted() {
        let (app, code) = app().await;
        let session = signed_in_root(&app, &code).await;
        let me = Some(session.as_str());
        let dir = TempDir::new();
        std::fs::copy(fixture("silence.flac"), dir.join("a.flac")).unwrap();

        let body = format!("name=Music&path={}", dir.path());
        let (_, headers, _) = send(&app, post_form("/admin/libraries", &body, me)).await;
        let page = location(&headers).to_owned();
        let status_uri = format!("{page}/scan");

        let mut html = String::new();
        for _ in 0..100_000 {
            html = send(&app, get_with(&status_uri, me)).await.2;
            if html.contains("Last scan") {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            html.contains("1 tracks") && html.contains("1 added"),
            "{html}"
        );
        assert!(
            !html.contains("hx-trigger"),
            "polling stops when idle: {html}"
        );

        let (status, _, html) = send(&app, post_form(&status_uri, "", me)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            html.starts_with(r#"<div id="scan-status""#),
            "fragment: {html}"
        );
    }

    #[tokio::test]
    async fn static_assets_are_served_with_the_right_caching() {
        let (app, _) = app().await;
        for (path, start) in [(HTMX_PATH, "var htmx"), (ALPINE_PATH, "(()=>{")] {
            let (status, headers, body) = send(&app, get_with(path, None)).await;
            assert_eq!(status, StatusCode::OK);
            assert!(
                headers[header::CACHE_CONTROL]
                    .to_str()
                    .unwrap()
                    .contains("immutable")
            );
            assert!(body.starts_with(start), "{path}");
        }

        for (path, start) in [
            (SPLIT_JS_PATH, "export function splitTag"),
            (ADMIN_CSS_PATH, "tailwindcss"),
        ] {
            let (status, headers, body) = send(&app, get_with(path, None)).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
            assert!(body.contains(start), "{path}");
        }

        let (status, headers, _) = send(&app, get_with(ADMIN_CSS_PATH, None)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/css; charset=utf-8");

        let (_, _, page) = send(&app, get_with("/admin/setup", None)).await;
        for path in [HTMX_PATH, ADMIN_JS_PATH, ALPINE_PATH] {
            assert!(page.contains(&format!("src=\"{path}\"")), "{page}");
        }
        assert!(
            page.contains(&format!("href=\"{ADMIN_CSS_PATH}\"")),
            "{page}"
        );
    }

    #[tokio::test]
    async fn cross_site_posts_are_rejected() {
        let (app, _) = app().await;
        let mut request = post_form("/admin/login", "username=a&password=b", None);
        request
            .headers_mut()
            .insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        let (status, _, _) = send(&app, request).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[test]
    fn same_origin_check() {
        let headers = |pairs: &[(&'static str, &'static str)]| {
            let mut map = HeaderMap::new();
            for (name, value) in pairs {
                map.insert(*name, HeaderValue::from_static(value));
            }
            map
        };
        let post = Method::POST;

        assert!(is_same_origin(
            &Method::GET,
            &headers(&[("sec-fetch-site", "cross-site")]),
            None
        ));
        assert!(is_same_origin(
            &post,
            &headers(&[("sec-fetch-site", "same-origin")]),
            None
        ));
        assert!(is_same_origin(
            &post,
            &headers(&[("sec-fetch-site", "none")]),
            None
        ));
        assert!(!is_same_origin(
            &post,
            &headers(&[("sec-fetch-site", "same-site")]),
            None
        ));
        assert!(!is_same_origin(
            &post,
            &headers(&[("sec-fetch-site", "cross-site")]),
            None
        ));

        let host = ("host", "music.example:8080");
        assert!(is_same_origin(
            &post,
            &headers(&[host, ("origin", "https://music.example:8080")]),
            None
        ));
        assert!(!is_same_origin(
            &post,
            &headers(&[host, ("origin", "https://evil.example")]),
            None
        ));
        assert!(!is_same_origin(
            &post,
            &headers(&[host, ("origin", "null")]),
            None
        ));
        assert!(
            is_same_origin(&post, &headers(&[host]), None),
            "non-browser client"
        );
    }

    #[test]
    fn utc_dates_format_across_eras_and_leap_days() {
        assert_eq!(format_utc(0), "1970-01-01 00:00");
        assert_eq!(format_utc(951_782_400_000), "2000-02-29 00:00");
        assert_eq!(
            format_utc(1_764_460_800_000 + 3_723_000),
            "2025-11-30 01:02"
        );
        assert_eq!(format_utc(-1_000), "1969-12-31 23:59");
    }

    #[test]
    fn session_token_is_read_among_other_cookies() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("theme=dark; claveso_admin=abc; other=1"),
        );
        assert_eq!(session_token(&headers).as_deref(), Some("abc"));
        assert_eq!(session_token(&HeaderMap::new()), None);
    }
}
