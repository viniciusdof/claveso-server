mod libraries;
mod now;
mod search;
mod server;
mod settings;
mod theme;
mod users;
mod welcome;

use std::net::SocketAddr;
use std::time::Duration;

use askama::Template;
use axum::extract::{ConnectInfo, FromRequestParts, Path, Query, Request, State};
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
use crate::metrics::{SignInChannel, SignInOutcome};
use crate::state::AppState;

const SIGN_IN_COOKIE: &str = "claveso_admin";
/// Versioned paths, so browsers may cache them forever.
pub(crate) const HTMX_PATH: &str = "/admin/static/vendor/htmx-2.0.11.min.js";
pub(crate) const ALPINE_PATH: &str = "/admin/static/vendor/alpine-3.17.6.min.js";
pub(crate) const MONO_FONT_PATH: &str = "/admin/static/vendor/martian-mono-5.3.0-latin-wdth.woff2";
pub(crate) const UI_FONT_PATH: &str = "/admin/static/vendor/instrument-sans-5.3.0-latin-wght.woff2";
/// Ours and unversioned, so they are revalidated instead.
pub(crate) const ADMIN_JS_PATH: &str = "/admin/static/admin.js";
pub(crate) const ADMIN_CSS_PATH: &str = "/admin/static/admin.css";
const SPLIT_JS_PATH: &str = "/admin/static/split.js";
const COMPONENTS_JS_PATH: &str = "/admin/static/components.js";

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/admin", get(now::page))
        .route("/admin/now/listening", get(now::listening_fragment))
        .route("/admin/status", get(now::status))
        .route("/admin/covers/{id}", get(cover))
        .route("/admin/me/preferences", post(preferences))
        .route("/admin/search", get(search::results))
        .route("/admin/setup", get(setup_page).post(setup_submit))
        .route("/admin/sign-in", get(sign_in_page).post(sign_in_submit))
        .route("/admin/sign-out", post(sign_out))
        .route("/admin/welcome", get(welcome::start))
        .route(
            "/admin/welcome/folder",
            get(welcome::folder).post(welcome::add_folder),
        )
        .route("/admin/welcome/scan/{id}", get(welcome::scan))
        .route(
            "/admin/welcome/users",
            get(welcome::users).post(welcome::add_user),
        )
        .route("/admin/users", get(users::list).post(users::create))
        .route("/admin/users/{id}", get(users::show))
        .route(
            "/admin/users/{id}/devices/{device_id}/revoke",
            post(users::revoke_device),
        )
        .route(
            "/admin/users/{id}/devices/{device_id}/shared",
            post(users::share_device),
        )
        .route(
            "/admin/users/{id}/sign-ins/{sign_in_id}/revoke",
            post(users::end_sign_in),
        )
        .route("/admin/users/{id}/delete", post(users::delete))
        .route("/admin/users/{id}/role", post(users::set_role))
        .route("/admin/users/{id}/password", post(users::set_password))
        .route("/admin/access", post(users::set_access))
        .route(
            "/admin/libraries",
            get(libraries::list).post(libraries::create),
        )
        .route("/admin/libraries/new", get(libraries::new))
        .route("/admin/libraries/scan", post(libraries::scan_all))
        .route("/admin/libraries/browse", get(libraries::browse))
        .route("/admin/libraries/{id}", get(libraries::show))
        .route("/admin/libraries/{id}/delete", post(libraries::delete))
        .route(
            "/admin/libraries/{id}/scan",
            get(libraries::scan_status).post(libraries::start_scan),
        )
        .route("/admin/settings", get(settings::index))
        .route(
            "/admin/settings/{section}",
            get(settings::page).post(settings::save),
        )
        .merge(assets())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            reject_cross_site,
        ))
        .with_state(state)
}

/// What every page needs around its content.
pub(super) struct Shell {
    pub username: String,
    pub theme: &'static str,
    pub shortcuts: bool,
    pub nav: &'static str,
    pub sidebar: bool,
}

impl Shell {
    fn of(admin: &AdminSignIn, nav: &'static str) -> Self {
        Self {
            username: admin.user.username.clone(),
            theme: theme::resolve(admin.user.theme.as_deref()),
            shortcuts: admin.user.shortcuts,
            nav,
            sidebar: true,
        }
    }

    fn nav_is(&self, id: &str) -> bool {
        self.nav == id
    }

    /// Before sign-in, and in the first-run flow.
    fn bare() -> Self {
        Self {
            username: String::new(),
            theme: theme::DEFAULT,
            shortcuts: false,
            nav: "",
            sidebar: false,
        }
    }
}

/// Form fields in order, repeats kept; `serde_urlencoded` cannot collect repeats into a vector.
pub(super) struct Fields(Vec<(String, String)>);

impl Fields {
    fn first<'a>(&'a self, key: &'a str) -> Option<&'a str> {
        self.all(key).next()
    }

    fn all<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a str> {
        self.0
            .iter()
            .filter(move |(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    fn ids(&self, key: &str) -> Vec<i64> {
        self.all(key)
            .filter_map(|value| value.parse().ok())
            .collect()
    }
}

#[derive(Deserialize)]
struct PreferencesForm {
    theme: String,
    #[serde(default)]
    shortcuts: Option<String>,
}

async fn preferences(
    State(state): State<AppState>,
    admin: AdminSignIn,
    Form(form): Form<PreferencesForm>,
) -> Response {
    let Some(theme) = theme::find(&form.theme) else {
        return HttpError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "unknown_theme",
            "Unknown theme",
        )
        .into_response();
    };
    let stored = (theme.id != theme::DEFAULT).then_some(theme.id);
    match state
        .auth()
        .set_admin_preferences(admin.user.user_id, stored, form.shortcuts.is_some())
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => HttpError::from(err).into_response(),
    }
}

#[derive(Deserialize)]
struct CoverQuery {
    size: Option<u32>,
}

async fn cover(
    State(state): State<AppState>,
    _: AdminSignIn,
    Path(id): Path<i64>,
    Query(query): Query<CoverQuery>,
    headers: HeaderMap,
) -> Response {
    if query
        .size
        .is_some_and(|size| !claveso_protocol::limits::COVER_SIZES.contains(&size))
    {
        return HttpError::not_found("Cover not found").into_response();
    }
    crate::http::catalog::cover_response(&state, None, id, query.size, &headers)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}

#[derive(Template)]
#[template(path = "admin/auth/setup.html")]
struct SetupPage {
    shell: Shell,
    username: String,
    error: Option<String>,
    min_password_chars: usize,
}

#[derive(Template)]
#[template(path = "admin/auth/sign_in.html")]
struct SignInPage {
    shell: Shell,
    username: String,
    error: Option<String>,
}

#[derive(Deserialize)]
struct SetupForm {
    #[serde(default)]
    setup_code: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
}

#[derive(Deserialize)]
struct SignInForm {
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
}

struct AdminSignIn {
    user: AdminUser,
    token: String,
}

impl FromRequestParts<AppState> for AdminSignIn {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Response> {
        let to_sign_in = || {
            if parts.headers.contains_key("hx-request") {
                (
                    StatusCode::UNAUTHORIZED,
                    [("hx-redirect", "/admin/sign-in")],
                )
                    .into_response()
            } else {
                Redirect::to("/admin/sign-in").into_response()
            }
        };
        let token = sign_in_token(&parts.headers).ok_or_else(to_sign_in)?;
        match state.auth().authenticate_admin_sign_in(&token).await {
            Ok(user) => Ok(Self { user, token }),
            Err(AuthError::InvalidToken) => Err(to_sign_in()),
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
const WOFF2: &str = "font/woff2";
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

async fn setup_page(State(state): State<AppState>) -> Response {
    match state.auth().has_users().await {
        Ok(true) => Redirect::to("/admin/sign-in").into_response(),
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
    if let Err(message) = rate_limit(&state, SignInChannel::Setup, peer, &headers) {
        let page = setup_form(&state, form.username, Some(message));
        return render(StatusCode::TOO_MANY_REQUESTS, &page);
    }
    let admin = match state
        .auth()
        .create_first_admin(&form.setup_code, &form.username, &form.password)
        .await
    {
        Ok(admin) => admin,
        Err(AuthError::SetupComplete) => return Redirect::to("/admin/sign-in").into_response(),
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
    match state.auth().start_admin_sign_in(&admin).await {
        Ok(token) => signed_in(&state, peer, &headers, &token),
        Err(err) => HttpError::from(err).into_response(),
    }
}

async fn sign_in_page(State(state): State<AppState>) -> Response {
    match state.auth().has_users().await {
        Ok(false) => Redirect::to("/admin/setup").into_response(),
        Ok(true) => render(
            StatusCode::OK,
            &SignInPage {
                shell: Shell::bare(),
                username: String::new(),
                error: None,
            },
        ),
        Err(err) => HttpError::from(err).into_response(),
    }
}

async fn sign_in_submit(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(form): Form<SignInForm>,
) -> Response {
    let failed = |status, error: String| {
        render(
            status,
            &SignInPage {
                shell: Shell::bare(),
                username: form.username.clone(),
                error: Some(error),
            },
        )
    };

    if let Err(message) = rate_limit(&state, SignInChannel::Admin, peer, &headers) {
        return failed(StatusCode::TOO_MANY_REQUESTS, message);
    }

    let result = state
        .auth()
        .admin_sign_in(form.username.trim(), &form.password)
        .await;
    state
        .metrics()
        .sign_in(SignInChannel::Admin, SignInOutcome::of(&result));
    match result {
        Ok((token, _)) => signed_in(&state, peer, &headers, &token),
        Err(AuthError::WrongCredentials) => failed(
            StatusCode::UNAUTHORIZED,
            "Wrong username or password. Check both and try again.".to_owned(),
        ),
        Err(err) => HttpError::from(err).into_response(),
    }
}

async fn sign_out(State(state): State<AppState>, admin: AdminSignIn) -> Response {
    if let Err(err) = state.auth().end_admin_sign_in(&admin.token).await {
        return HttpError::from(err).into_response();
    }
    let clear = format!("{SIGN_IN_COOKIE}=; Path=/admin; HttpOnly; SameSite=Strict; Max-Age=0");
    match HeaderValue::try_from(clear) {
        Ok(cookie) => (
            [(header::SET_COOKIE, cookie)],
            Redirect::to("/admin/sign-in"),
        )
            .into_response(),
        Err(err) => HttpError::internal(&err).into_response(),
    }
}

/// `Err` is the message to show.
fn rate_limit(
    state: &AppState,
    channel: SignInChannel,
    peer: SocketAddr,
    headers: &HeaderMap,
) -> Result<(), String> {
    let client = client_ip(peer.ip(), headers, &state.config().server.trusted_proxies);
    state
        .sign_in_limiter()
        .check(channel, client)
        .map_err(|wait| {
            state.metrics().sign_in(channel, SignInOutcome::RateLimited);
            let secs = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
            format!("Too many sign-in attempts. Wait {secs} s, then try again.")
        })
}

fn signed_in(state: &AppState, peer: SocketAddr, headers: &HeaderMap, token: &str) -> Response {
    let server = &state.config().server;
    let secure =
        server.public_https() || forwarded_https(peer.ip(), headers, &server.trusted_proxies);
    // Idle expiry is enforced server-side.
    match session_cookie(token, state.auth().admin_sign_in_limits().max, secure) {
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
        "{SIGN_IN_COOKIE}={token}; Path=/admin; HttpOnly; SameSite=Strict; Max-Age={}{secure}",
        max_age.as_secs()
    ))
}

fn sign_in_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| *name == SIGN_IN_COOKIE)
        .map(|(_, value)| value.to_owned())
}

fn setup_form(state: &AppState, username: String, error: Option<String>) -> SetupPage {
    SetupPage {
        shell: Shell::bare(),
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

fn assets<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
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
            ALPINE_PATH,
            get(|| async {
                asset(
                    JS,
                    IMMUTABLE,
                    include_bytes!("../../static/vendor/alpine-3.17.6.min.js"),
                )
            }),
        )
        .route(
            MONO_FONT_PATH,
            get(|| async {
                asset(
                    WOFF2,
                    IMMUTABLE,
                    include_bytes!("../../static/vendor/martian-mono-5.3.0-latin-wdth.woff2"),
                )
            }),
        )
        .route(
            UI_FONT_PATH,
            get(|| async {
                asset(
                    WOFF2,
                    IMMUTABLE,
                    include_bytes!("../../static/vendor/instrument-sans-5.3.0-latin-wght.woff2"),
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
            COMPONENTS_JS_PATH,
            get(|| async { asset(JS, "no-cache", include_bytes!("../../static/components.js")) }),
        )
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
        let body = format!("setup_code={code}&username=root&password=password1");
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
    async fn first_run_signs_in_and_sends_you_to_the_music_folder() {
        let (app, code) = app().await;
        let (status, headers, _) = send(&app, get_with("/admin", None)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/admin/sign-in");
        let (_, headers, _) = send(&app, get_with("/admin/sign-in", None)).await;
        assert_eq!(location(&headers), "/admin/setup");

        let (status, headers, _) = send(
            &app,
            post_form(
                "/admin/setup",
                &format!("{code}username=root&password=password1"),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/admin");
        let admin_cookie = cookie(&headers);
        assert!(
            headers[header::SET_COOKIE]
                .to_str()
                .unwrap()
                .contains("HttpOnly")
        );

        let (status, headers, body) = send(&app, get_with("/admin", Some(&admin_cookie))).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/admin/welcome/folder");
        assert!(!body.contains("<script>"));
    }

    #[tokio::test]
    async fn sign_in_and_sign_out() {
        let (app, code) = app().await;
        send(
            &app,
            post_form(
                "/admin/setup",
                &format!("{code}username=root&password=password1"),
                None,
            ),
        )
        .await;
        let (status, _, html) = send(
            &app,
            post_form("/admin/sign-in", "username=root&password=wrong", None),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(html.contains("Wrong username or password"));
        assert!(html.contains(r#"value="root""#), "keeps the username");

        let (_, headers, _) = send(
            &app,
            post_form("/admin/sign-in", "username=root&password=password1", None),
        )
        .await;
        let admin_cookie = cookie(&headers);
        let (_, headers, _) =
            send(&app, post_form("/admin/sign-out", "", Some(&admin_cookie))).await;
        assert_eq!(location(&headers), "/admin/sign-in");
        let (status, _, _) = send(&app, get_with("/admin", Some(&admin_cookie))).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "signed out");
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
        for path in [SPLIT_JS_PATH, COMPONENTS_JS_PATH, ADMIN_CSS_PATH] {
            let (status, headers, _) = send(&app, get_with(path, None)).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
        }
        let (_, _, css) = send(&app, get_with(ADMIN_CSS_PATH, None)).await;
        assert!(css.contains(MONO_FONT_PATH) && css.contains(UI_FONT_PATH));
        for path in [MONO_FONT_PATH, UI_FONT_PATH] {
            let font = app.clone().oneshot(get_with(path, None)).await.unwrap();
            assert_eq!(font.status(), StatusCode::OK);
            assert_eq!(font.headers()[header::CONTENT_TYPE], "font/woff2");
        }
        let (_, _, page) = send(&app, get_with("/admin/setup", None)).await;
        for path in [HTMX_PATH, ADMIN_JS_PATH, ALPINE_PATH] {
            assert!(page.contains(&format!("src=\"{path}\"")), "{page}");
        }
        assert!(page.contains(&format!("href=\"{ADMIN_CSS_PATH}\"")));
        assert!(page.contains(r#"data-theme="terminal""#));
        assert!(page.contains(r#"data-shortcuts="off""#), "bare pages");
    }

    #[tokio::test]
    async fn themes_and_shortcuts_are_saved_per_person() {
        let (app, _, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());

        let (_, _, page) = send(&app, get_with("/admin/settings/security", me)).await;
        assert!(page.contains(r#"data-shortcuts="on""#), "{page}");

        let (status, _, _) = send(
            &app,
            post_form(
                "/admin/me/preferences",
                "theme=terminal-dark&shortcuts=on",
                me,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (_, _, page) = send(&app, get_with("/admin/settings/security", me)).await;
        assert!(page.contains(r#"data-theme="terminal-dark""#), "{page}");

        // The default theme is stored as "follow the system".
        send(
            &app,
            post_form("/admin/me/preferences", "theme=terminal", me),
        )
        .await;
        let (_, _, page) = send(&app, get_with("/admin/settings/security", me)).await;
        assert!(page.contains(r#"data-theme="terminal""#));

        let (status, _, _) = send(&app, post_form("/admin/me/preferences", "theme=nope", me)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        send(
            &app,
            post_form("/admin/me/preferences", "theme=terminal", me),
        )
        .await;
        let (_, _, page) = send(&app, get_with("/admin/settings/security", me)).await;
        assert!(page.contains(r#"data-shortcuts="off""#), "shortcuts off");
    }

    #[tokio::test]
    async fn users_are_created_with_their_libraries_in_one_step() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let jazz_dir = TempDir::new();
        let rock_dir = TempDir::new();
        let jazz = state
            .libraries()
            .create("Jazz", jazz_dir.path(), None)
            .await
            .unwrap();
        let rock = state
            .libraries()
            .create("Rock", rock_dir.path(), None)
            .await
            .unwrap();

        let (_, _, page) = send(&app, get_with("/admin/users", me)).await;
        assert!(page.contains("Jazz") && page.contains("name=\"library\""));

        let body = format!("username=alice&password=password1&library={jazz}");
        let (status, headers, _) = send(&app, post_form("/admin/users", &body, me)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/admin/users");

        let alice = state
            .auth()
            .list_users()
            .await
            .unwrap()
            .into_iter()
            .find(|user| user.username == "alice")
            .unwrap();
        let granted = state.libraries().accessible(alice.id).await.unwrap();
        assert_eq!(granted.len(), 1);
        assert_eq!(granted[0].id.get(), jazz);
        assert_ne!(jazz, rock);

        let body = format!("username=alice&password=password1&library={rock}");
        let (status, _, page) = send(&app, post_form("/admin/users", &body, me)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            page.contains("{ open: true }"),
            "the form stays open: {page}"
        );
        assert!(
            page.contains(&format!("value=\"{rock}\" checked")),
            "the chosen library stays ticked: {page}"
        );
        assert!(
            !page.contains(&format!("value=\"{jazz}\" checked")),
            "{page}"
        );

        let (_, _, page) = send(&app, get_with("/admin/users", me)).await;
        assert!(page.contains(">alice<"), "new user listed");
        assert!(page.contains("{ open: false }"), "{page}");
        let (_, _, page) = send(&app, get_with(&format!("/admin/users/{}", alice.id), me)).await;
        assert!(page.contains("aria-checked=\"true\""), "{page}");
    }

    #[tokio::test]
    async fn access_can_be_toggled_from_either_side() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let dir = TempDir::new();
        let library = state
            .libraries()
            .create("Jazz", dir.path(), None)
            .await
            .unwrap();
        let alice = state
            .auth()
            .create_user("alice", "password1", false)
            .await
            .unwrap();

        let body = format!("user={alice}&library={library}&granted=true");
        let (status, _, html) = send(&app, post_form("/admin/access", &body, me)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("aria-checked=\"true\""), "fragment: {html}");
        assert_eq!(state.libraries().accessible(alice).await.unwrap().len(), 1);

        let body = format!("user={alice}&library={library}&granted=false");
        let (_, _, html) = send(&app, post_form("/admin/access", &body, me)).await;
        assert!(html.contains("aria-checked=\"false\""), "fragment: {html}");
        assert_eq!(state.libraries().accessible(alice).await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn adding_a_library_lets_whoever_added_it_listen() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let dir = TempDir::new();
        let body = format!("name=Jazz&path={}", dir.path());
        let (status, _, _) = send(&app, post_form("/admin/libraries", &body, me)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let root = state.auth().list_users().await.unwrap()[0].id;
        let names: Vec<String> = state
            .libraries()
            .accessible(root)
            .await
            .unwrap()
            .into_iter()
            .map(|library| library.name)
            .collect();
        assert_eq!(names, ["Jazz"]);

        let (status, _, _) = send(&app, post_form("/admin/libraries", &body, me)).await;
        assert_eq!(status, StatusCode::CONFLICT, "same name and folder");
        assert_eq!(state.libraries().list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn devices_can_be_shared_with_everyone_and_back() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let alice = state
            .auth()
            .create_user("alice", "password1", false)
            .await
            .unwrap();
        let (_, speaker) = state
            .auth()
            .sign_in("alice", "password1", "living room")
            .await
            .unwrap();
        let uri = format!("/admin/users/{alice}/devices/{}/shared", speaker.device_id);
        let shared = || async { state.auth().devices(alice).await.unwrap()[0].shared };

        let (status, headers, _) = send(&app, post_form(&uri, "shared=true", me)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), format!("/admin/users/{alice}"));
        assert!(shared().await);
        let (_, _, page) = send(&app, get_with(&format!("/admin/users/{alice}"), me)).await;
        assert!(page.contains("Stop sharing"), "{page}");

        send(&app, post_form(&uri, "shared=false", me)).await;
        assert!(!shared().await);
        let elsewhere = format!("/admin/users/{alice}/devices/42/shared");
        let (status, _, _) = send(&app, post_form(&elsewhere, "shared=true", me)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn covers_are_admin_only_and_validate_their_size() {
        let (app, _, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let (status, _, _) = send(&app, get_with("/admin/covers/1", me)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "no such album");
        let (status, _, _) = send(&app, get_with("/admin/covers/1?size=9999", me)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (_, headers, _) = send(&app, get_with("/admin/covers/1", None)).await;
        assert_eq!(location(&headers), "/admin/sign-in");
    }

    #[tokio::test]
    async fn the_palette_finds_users_libraries_and_settings() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let dir = TempDir::new();
        state
            .libraries()
            .create("Jazz", dir.path(), None)
            .await
            .unwrap();
        state
            .auth()
            .create_user("alice", "password1", false)
            .await
            .unwrap();

        let (status, _, html) = send(&app, get_with("/admin/search?q=ja", me)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("Jazz"), "{html}");

        let (_, _, html) = send(&app, get_with("/admin/search?q=ali", me)).await;
        assert!(html.contains("alice"), "{html}");

        let (_, _, html) = send(&app, get_with("/admin/search?q=security", me)).await;
        assert!(html.contains("Sign-in &#38; security"), "{html}");

        let (_, _, html) = send(&app, get_with("/admin/search?q=nothingatall", me)).await;
        assert!(html.contains("Nothing matches"), "{html}");
    }

    #[tokio::test]
    async fn settings_are_one_section_at_a_time() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());

        let (status, _, _) = send(&app, get_with("/admin/settings", me)).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "the index picks a section");
        let (_, _, page) = send(&app, get_with("/admin/settings/scanning", me)).await;
        assert!(page.contains("Scan interval (minutes)"), "{page}");
        assert!(page.contains("name=\"scan.interval_minutes\""));

        let (status, headers, _) = send(
            &app,
            post_form("/admin/settings/scanning", "scan.interval_minutes=15", me),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/admin/settings/scanning?saved=true");
        assert_eq!(state.settings().current().scan.interval_minutes, 15);

        let (status, _, page) = send(
            &app,
            post_form("/admin/settings/scanning", "scan.interval_minutes=soon", me),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(page.contains("must be a whole number"), "{page}");

        let (status, _, _) = send(&app, get_with("/admin/settings/nope", me)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (_, _, page) = send(&app, get_with("/admin/settings/server", me)).await;
        assert!(page.contains("127.0.0.1:3000"), "{page}");
        let (_, _, page) = send(&app, get_with("/admin/settings/scanning", me)).await;
        assert!(page.contains("Last changed just now by root"), "{page}");
        let (_, _, page) = send(&app, get_with("/admin/settings/streaming", me)).await;
        assert!(!page.contains("Last changed"), "{page}");

        let (_, _, page) = send(&app, get_with("/admin/settings/history", me)).await;
        assert!(page.contains("Scan interval (minutes)"), "{page}");
        let (_, _, page) = send(
            &app,
            get_with("/admin/settings/history?section=streaming", me),
        )
        .await;
        assert!(page.contains("Nothing has been changed yet"), "{page}");
        assert!(page.contains("← Streaming"), "{page}");
    }

    #[tokio::test]
    async fn the_first_run_walks_from_folder_to_scan_to_users() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let dir = TempDir::new();
        std::fs::copy(fixture("silence.flac"), dir.join("a.flac")).unwrap();

        let (_, headers, _) = send(&app, get_with("/admin/welcome", me)).await;
        assert_eq!(location(&headers), "/admin/welcome/folder");

        let (status, _, page) = send(&app, get_with("/admin/welcome/folder", me)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains("Music folder"), "{page}");

        let body = format!("name=Music&path={}", dir.path());
        let (status, headers, _) = send(&app, post_form("/admin/welcome/folder", &body, me)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let scan = location(&headers).to_owned();
        assert!(scan.starts_with("/admin/welcome/scan/"), "{scan}");

        let (status, _, page) = send(&app, get_with(&scan, me)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            page.contains("Scanning Music") || page.contains("Last scan"),
            "{page}"
        );

        let (_, headers, _) = send(&app, get_with("/admin/welcome", me)).await;
        assert_eq!(location(&headers), "/admin", "there is a library now");

        let library = state.libraries().list().await.unwrap()[0].id;
        let root = state.auth().list_users().await.unwrap()[0].id;
        assert_eq!(
            state.libraries().granted_user_ids(library).await.unwrap(),
            [root],
            "whoever adds a library can listen to it"
        );
        let body = format!("username=bruno&password=password1&library={library}");
        let (status, headers, _) = send(&app, post_form("/admin/welcome/users", &body, me)).await;
        assert_eq!(
            status,
            StatusCode::SEE_OTHER,
            "a reload must not post again"
        );
        let created = location(&headers).to_owned();
        assert!(
            created.starts_with("/admin/welcome/users?created="),
            "{created}"
        );
        let (_, _, page) = send(&app, get_with(&created, me)).await;
        assert!(page.contains("bruno is in"), "{page}");
        let (status, _, page) = send(&app, post_form("/admin/welcome/users", &body, me)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(page.contains("already taken"), "{page}");

        let body = format!("username=alice&password=password1&library={library}&finish=1");
        let (status, headers, _) = send(&app, post_form("/admin/welcome/users", &body, me)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/admin");
        let alice = state
            .auth()
            .list_users()
            .await
            .unwrap()
            .into_iter()
            .find(|user| user.username == "alice")
            .unwrap();
        assert_eq!(
            state.libraries().accessible(alice.id).await.unwrap().len(),
            1
        );
    }

    async fn scan_and_wait(state: &AppState, library: i64) {
        state
            .scanner()
            .scan_all(crate::catalog::ScanTrigger::Manual)
            .await;
        for _ in 0..100_000 {
            if state
                .scanner()
                .status(library)
                .is_some_and(|status| !matches!(status, crate::catalog::ScanStatus::Running { .. }))
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn every_cover_an_admin_page_shows_loads() {
        let dir = TempDir::new();
        let mut config = Config::default();
        config.storage.data_dir = dir.join("data");
        let (app, state, admin_cookie) = signed_in(config).await;
        let me = Some(admin_cookie.as_str());
        crate::testing::put(
            std::path::Path::new(dir.path()),
            "a/1.flac",
            "silence.flac",
            &[(lofty::prelude::ItemKey::AlbumTitle, "Covered")],
        );
        std::fs::write(dir.join("a/cover.jpg"), crate::testing::jpeg(4, 4)).unwrap();
        let library = state
            .libraries()
            .create("Music", dir.path(), None)
            .await
            .unwrap();
        let root = state.auth().list_users().await.unwrap()[0].id;
        state
            .libraries()
            .set_one_access(library, root, true)
            .await
            .unwrap();
        scan_and_wait(&state, library).await;

        let mut covers = Vec::new();
        for page in [
            "/admin".to_owned(),
            "/admin/libraries".to_owned(),
            format!("/admin/libraries/{library}"),
            "/admin/users".to_owned(),
            format!("/admin/users/{root}"),
        ] {
            let (_, _, html) = send(&app, get_with(&page, me)).await;
            covers.extend(
                html.split("src=\"")
                    .skip(1)
                    .filter_map(|rest| rest.split('"').next())
                    .filter(|src| src.starts_with("/admin/covers/"))
                    .map(|src| src.replace("&#38;", "&")),
            );
        }
        assert!(!covers.is_empty(), "no page showed a cover");
        for cover in covers {
            let response = app.clone().oneshot(get_with(&cover, me)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{cover}");
        }
    }

    #[tokio::test]
    async fn the_overview_shows_the_collection_and_what_needs_you() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        let dir = TempDir::new();
        std::fs::copy(fixture("silence.flac"), dir.join("a.flac")).unwrap();
        let library = state
            .libraries()
            .create("Music", dir.path(), None)
            .await
            .unwrap();
        std::mem::drop(state.libraries().accessible(0).await);
        send(
            &app,
            post_form(
                "/admin/access",
                &format!(
                    "user={}&library={library}&granted=true",
                    state.auth().list_users().await.unwrap()[0].id
                ),
                me,
            ),
        )
        .await;
        scan_and_wait(&state, library).await;

        let (status, _, page) = send(&app, get_with("/admin", me)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains("On this server"), "{page}");
        assert!(page.contains("1 track"), "totals: {page}");
        assert!(
            !page.contains("Add users"),
            "using Claveso alone is fine: {page}"
        );

        let (_, _, status) = send(&app, get_with("/admin/status", me)).await;
        assert!(!status.contains("need"), "nothing needs you: {status}");
    }

    #[tokio::test]
    async fn the_overview_shows_who_is_listening_together() {
        use claveso_protocol::{Id, MemberRole, SessionCommand};

        use crate::connect::{Joining, UserRef};

        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let dir = TempDir::new();
        std::fs::copy(fixture("silence.flac"), dir.join("a.flac")).unwrap();
        let library = state
            .libraries()
            .create("Music", dir.path(), None)
            .await
            .unwrap();
        let mut users = Vec::new();
        for name in ["alice", "bob"] {
            let id = state
                .auth()
                .create_user(name, "password1", false)
                .await
                .unwrap();
            users.push(UserRef {
                user_id: Id::from(id),
                username: name.to_owned(),
            });
        }
        let [alice, bob] = [&users[0], &users[1]];
        state
            .libraries()
            .set_access(library, &[alice.user_id.get()])
            .await
            .unwrap();
        scan_and_wait(&state, library).await;
        let track: i64 = sqlx::query_scalar("SELECT id FROM tracks")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        let connect = state.connect();
        let phone = Id::from(7);
        let _joined = connect.join(Joining {
            user_id: alice.user_id,
            username: alice.username.clone(),
            device_id: phone,
            name: "kitchen".to_owned(),
            player: true,
            shared: false,
        });
        let transfer = SessionCommand::TransferTo { device_id: phone };
        connect
            .command(alice.user_id, phone, 1, None, transfer)
            .await;
        let play = SessionCommand::PlayQueue {
            tracks: vec![Id::from(track)],
            start_index: 0,
        };
        connect.command(alice.user_id, phone, 2, None, play).await;
        let invitation = connect
            .invite(alice, "bob", MemberRole::Contributor)
            .await
            .unwrap();
        connect.accept(bob, invitation.id).unwrap();

        let (_, _, page) = send(&app, get_with("/admin/now/listening", Some(&admin_cookie))).await;
        assert!(page.contains("alice · kitchen"), "{page}");
        assert!(page.contains("with bob"), "{page}");
        connect.end(alice).unwrap();
        let (_, _, page) = send(&app, get_with("/admin/now/listening", Some(&admin_cookie))).await;
        assert!(!page.contains("with bob"), "{page}");
    }

    #[tokio::test]
    async fn cross_site_posts_are_rejected() {
        let (app, _) = app().await;
        let mut request = post_form("/admin/sign-in", "username=a&password=b", None);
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
    }

    #[test]
    fn utc_dates_format_across_eras_and_leap_days() {
        assert_eq!(format_utc(0), "1970-01-01 00:00");
        assert_eq!(format_utc(951_782_400_000), "2000-02-29 00:00");
        assert_eq!(format_utc(-1_000), "1969-12-31 23:59");
    }

    #[test]
    fn sign_in_token_is_read_among_other_cookies() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("theme=dark; claveso_admin=abc; other=1"),
        );
        assert_eq!(sign_in_token(&headers).as_deref(), Some("abc"));
        assert_eq!(sign_in_token(&HeaderMap::new()), None);
    }
}
