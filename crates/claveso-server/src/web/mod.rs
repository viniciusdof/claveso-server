pub mod i18n;
pub mod theme;

use std::net::SocketAddr;
use std::time::Duration;

use askama::Template;
use axum::extract::{ConnectInfo, FromRequestParts, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use serde::Deserialize;

use claveso_connector::Capability;

use crate::auth::{AuthError, WebUser};
use crate::connectors::ConnectorsError;
use crate::http::client_ip::{client_ip, forwarded_https};
use crate::http::error::HttpError;
use crate::metrics::{SignInChannel, SignInOutcome};
use crate::state::AppState;
use crate::web::i18n::I18n;

const SIGN_IN_COOKIE: &str = "claveso_web";
/// Versioned paths, so browsers may cache them forever.
pub(crate) const HTMX_PATH: &str = "/static/vendor/htmx-2.0.11.min.js";
pub(crate) const ALPINE_PATH: &str = "/static/vendor/alpine-3.17.6.min.js";
pub(crate) const MONO_FONT_PATH: &str = "/static/vendor/martian-mono-5.3.0-latin-wdth.woff2";
pub(crate) const UI_FONT_PATH: &str = "/static/vendor/instrument-sans-5.3.0-latin-wght.woff2";
/// Ours and unversioned, so they are revalidated instead.
pub(crate) const WEB_JS_PATH: &str = "/static/web.js";
pub(crate) const WEB_CSS_PATH: &str = "/static/web.css";
const SPLIT_JS_PATH: &str = "/static/split.js";
const COMPONENTS_JS_PATH: &str = "/static/components.js";

/// What the shell shows around a page's content.
pub(crate) struct Shell {
    pub username: String,
    pub theme: &'static str,
    pub is_admin: bool,
    pub area: Area,
    pub nav: &'static str,
    pub sidebar: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Area {
    Admin,
    Account,
}

pub(crate) struct OtherArea {
    pub href: &'static str,
    pub label: &'static str,
}

pub(crate) struct NavEntry {
    pub id: &'static str,
    pub label: &'static str,
    pub href: &'static str,
}

const ADMIN_NAV: [NavEntry; 5] = [
    NavEntry {
        id: "dashboard",
        label: "nav.now",
        href: "/admin",
    },
    NavEntry {
        id: "users",
        label: "nav.users",
        href: "/admin/users",
    },
    NavEntry {
        id: "libraries",
        label: "nav.libraries",
        href: "/admin/libraries",
    },
    NavEntry {
        id: "connectors",
        label: "nav.connectors",
        href: "/admin/connectors",
    },
    NavEntry {
        id: "settings",
        label: "nav.settings",
        href: "/admin/settings",
    },
];

const ACCOUNT_NAV: [NavEntry; 8] = [
    NavEntry {
        id: "overview",
        label: "nav.overview",
        href: "/account",
    },
    NavEntry {
        id: "devices",
        label: "nav.devices",
        href: "/account/devices",
    },
    NavEntry {
        id: "sessions",
        label: "nav.sessions",
        href: "/account/sessions",
    },
    NavEntry {
        id: "connections",
        label: "nav.connections",
        href: "/account/connections",
    },
    NavEntry {
        id: "listening",
        label: "nav.listening",
        href: "/account/listening",
    },
    NavEntry {
        id: "preferences",
        label: "nav.preferences",
        href: "/account/preferences",
    },
    NavEntry {
        id: "history",
        label: "nav.history",
        href: "/account/history",
    },
    NavEntry {
        id: "password",
        label: "nav.password",
        href: "/account/password",
    },
];

impl Shell {
    pub fn admin(user: &SignedIn, nav: &'static str) -> Self {
        Self::of(user, Area::Admin, nav)
    }

    pub fn account(user: &SignedIn, nav: &'static str) -> Self {
        Self::of(user, Area::Account, nav)
    }

    fn of(user: &SignedIn, area: Area, nav: &'static str) -> Self {
        Self {
            username: user.user.username.clone(),
            theme: theme::resolve(user.user.theme.as_deref()),
            is_admin: user.user.is_admin,
            area,
            nav,
            sidebar: true,
        }
    }

    pub fn nav_is(&self, id: &str) -> bool {
        self.nav == id
    }

    pub fn entries(&self) -> &'static [NavEntry] {
        match self.area {
            Area::Admin => &ADMIN_NAV,
            Area::Account => &ACCOUNT_NAV,
        }
    }

    pub fn home(&self) -> &'static str {
        match self.area {
            Area::Admin => "/admin",
            Area::Account => "/account",
        }
    }

    pub fn shows_status(&self) -> bool {
        self.area == Area::Admin
    }

    pub fn other_area(&self) -> Option<OtherArea> {
        match self.area {
            Area::Admin => Some(OtherArea {
                href: "/account",
                label: "shell.your_account",
            }),
            Area::Account if self.is_admin => Some(OtherArea {
                href: "/admin",
                label: "shell.server_administration",
            }),
            Area::Account => None,
        }
    }

    /// Before sign-in, and in the first-run flow.
    pub(crate) fn bare() -> Self {
        Self {
            username: String::new(),
            theme: theme::DEFAULT,
            is_admin: false,
            area: Area::Account,
            nav: "",
            sidebar: false,
        }
    }
}

/// Form fields in order, repeats kept; `serde_urlencoded` cannot collect repeats into a vector.
pub(crate) struct Fields(pub(crate) Vec<(String, String)>);

impl Fields {
    pub fn first<'a>(&'a self, key: &'a str) -> Option<&'a str> {
        self.all(key).next()
    }

    pub fn all<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a str> {
        self.0
            .iter()
            .filter(move |(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    pub fn ids(&self, key: &str) -> Vec<i64> {
        self.all(key)
            .filter_map(|value| value.parse().ok())
            .collect()
    }
}

/// A signed-in browser, put in the request extensions by the sign-in layer.
#[derive(Clone)]
pub(crate) struct SignedIn {
    pub user: WebUser,
    pub i18n: I18n,
}

impl FromRequestParts<AppState> for SignedIn {
    type Rejection = Response;

    fn from_request_parts(
        parts: &mut Parts,
        _: &AppState,
    ) -> impl Future<Output = Result<Self, Response>> + Send {
        std::future::ready(match parts.extensions.get::<SignedIn>() {
            Some(signed_in) => Ok(signed_in.clone()),
            None => Err(HttpError::internal(&std::io::Error::other(
                "the sign-in layer did not run",
            ))
            .into_response()),
        })
    }
}

impl<S: Send + Sync> FromRequestParts<S> for I18n {
    type Rejection = std::convert::Infallible;

    fn from_request_parts(
        parts: &mut Parts,
        _: &S,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        std::future::ready(Ok(match parts.extensions.get::<SignedIn>() {
            Some(signed_in) => signed_in.i18n,
            None => i18n::resolve(None, i18n::accept_language(&parts.headers)),
        }))
    }
}

/// Rejects `/admin` for non-admins, including admins demoted mid-session.
pub(crate) async fn require_admin(request: Request, next: Next) -> Response {
    match request.extensions().get::<SignedIn>() {
        Some(signed_in) if signed_in.user.is_admin => next.run(request).await,
        Some(signed_in) => forbidden(signed_in.i18n),
        None => forbidden(i18n::resolve(
            None,
            i18n::accept_language(request.headers()),
        )),
    }
}

fn forbidden(i18n: I18n) -> Response {
    render(
        StatusCode::FORBIDDEN,
        &Forbidden {
            shell: Shell::bare(),
            i18n,
        },
    )
}

#[derive(Template)]
#[template(path = "web/forbidden.html")]
struct Forbidden {
    shell: Shell,
    i18n: I18n,
}

/// Sign-in is optional here; each area decides what a missing one means.
pub(crate) async fn load_sign_in(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let token = sign_in_token(request.headers());
    if let Some(token) = &token {
        match state.auth().authenticate_web_sign_in(token).await {
            Ok(user) => {
                let i18n = i18n::resolve(
                    user.locale.as_deref(),
                    i18n::accept_language(request.headers()),
                );
                request.extensions_mut().insert(SignedIn { user, i18n });
            }
            Err(AuthError::InvalidToken) => {}
            Err(err) => return HttpError::from(err).into_response(),
        }
    }
    next.run(request).await
}

/// Sends browsers to sign in, keeping the page they asked for.
pub(crate) async fn require_sign_in(request: Request, next: Next) -> Response {
    if request.extensions().get::<SignedIn>().is_some() {
        return next.run(request).await;
    }
    let htmx = request.headers().contains_key("hx-request");
    let target = if htmx {
        htmx_page(request.headers()).and_then(safe_next)
    } else {
        request
            .uri()
            .path_and_query()
            .and_then(|path| safe_next(path.as_str()))
    };
    let target = sign_in_url(target.unwrap_or(""));
    if htmx {
        return (StatusCode::UNAUTHORIZED, [("hx-redirect", target)]).into_response();
    }
    Redirect::to(&target).into_response()
}

/// The page the browser is on, not the fragment it asked for.
fn htmx_page(headers: &HeaderMap) -> Option<&str> {
    let url = headers.get("hx-current-url")?.to_str().ok()?;
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.find('/').map(|at| &rest[at..])
}

fn sign_in_url(next: &str) -> String {
    if next.is_empty() {
        "/sign-in".to_owned()
    } else {
        format!("/sign-in?next={}", encode_query(next))
    }
}

fn encode_query(value: &str) -> String {
    use std::fmt::Write as _;

    value.bytes().fold(String::new(), |mut out, byte| {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(byte));
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
        out
    })
}

/// Only paths on this server; a browser treats `//host` and `/\host` as another origin.
pub(crate) fn safe_next(next: &str) -> Option<&str> {
    let rest = next.strip_prefix('/')?;
    (!rest.starts_with('/') && !rest.contains('\\') && !next.chars().any(char::is_control))
        .then_some(next)
}

#[derive(Template)]
#[template(path = "web/setup.html")]
struct SetupPage {
    shell: Shell,
    i18n: I18n,
    username: String,
    error: Option<String>,
    min_password_chars: usize,
}

#[derive(Template)]
#[template(path = "web/sign_in.html")]
struct SignInPage {
    shell: Shell,
    i18n: I18n,
    username: String,
    error: Option<String>,
    next: String,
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
    #[serde(default)]
    next: String,
}

#[derive(Deserialize)]
struct NextQuery {
    #[serde(default)]
    next: String,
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

pub(crate) async fn reject_cross_site(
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

pub fn router(state: AppState) -> Router {
    let pages = Router::new()
        .route("/", get(home))
        .route("/sign-in", get(sign_in_page).post(sign_in_submit))
        .route("/sign-out", post(sign_out))
        .route("/setup", get(setup_page).post(setup_submit))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            reject_cross_site,
        ))
        .layer(middleware::from_fn_with_state(state.clone(), load_sign_in));
    pages.merge(assets()).with_state(state)
}

async fn home(request: Request) -> Response {
    match request.extensions().get::<SignedIn>() {
        Some(signed_in) if signed_in.user.is_admin => Redirect::to("/admin").into_response(),
        Some(_) => Redirect::to("/account").into_response(),
        None => Redirect::to("/sign-in").into_response(),
    }
}

async fn setup_page(State(state): State<AppState>, i18n: I18n) -> Response {
    match state.auth().has_users().await {
        Ok(true) => Redirect::to("/sign-in").into_response(),
        Ok(false) => render(
            StatusCode::OK,
            &setup_form(&state, i18n, String::new(), None),
        ),
        Err(err) => HttpError::from(err).into_response(),
    }
}

async fn setup_submit(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    i18n: I18n,
    Form(form): Form<SetupForm>,
) -> Response {
    if let Err(message) = rate_limit(&state, i18n, SignInChannel::Setup, peer, &headers) {
        let page = setup_form(&state, i18n, form.username, Some(message));
        return render(StatusCode::TOO_MANY_REQUESTS, &page);
    }
    let admin = match state
        .auth()
        .create_first_admin(&form.setup_code, &form.username, &form.password)
        .await
    {
        Ok(admin) => admin,
        Err(AuthError::SetupComplete) => return Redirect::to("/sign-in").into_response(),
        Err(
            err @ (AuthError::InvalidSetupCode
            | AuthError::InvalidUsername
            | AuthError::PasswordTooShort(_)),
        ) => {
            let message = auth_error(i18n, &err);
            let page = setup_form(&state, i18n, form.username, Some(message));
            return render(StatusCode::UNPROCESSABLE_ENTITY, &page);
        }
        Err(err) => return HttpError::from(err).into_response(),
    };
    match state.auth().start_web_sign_in(admin).await {
        Ok(token) => signed_in(&state, peer, &headers, &token, true, ""),
        Err(err) => HttpError::from(err).into_response(),
    }
}

async fn sign_in_page(
    State(state): State<AppState>,
    i18n: I18n,
    Query(query): Query<NextQuery>,
) -> Response {
    match state.auth().has_users().await {
        Ok(false) => Redirect::to("/setup").into_response(),
        Ok(true) => render(
            StatusCode::OK,
            &SignInPage {
                shell: Shell::bare(),
                i18n,
                username: String::new(),
                error: None,
                next: safe_next(&query.next).unwrap_or("").to_owned(),
            },
        ),
        Err(err) => HttpError::from(err).into_response(),
    }
}

async fn sign_in_submit(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    i18n: I18n,
    Form(form): Form<SignInForm>,
) -> Response {
    let next = safe_next(&form.next).unwrap_or("").to_owned();
    let failed = |status, error: String| {
        render(
            status,
            &SignInPage {
                shell: Shell::bare(),
                i18n,
                username: form.username.clone(),
                error: Some(error),
                next: next.clone(),
            },
        )
    };

    if let Err(message) = rate_limit(&state, i18n, SignInChannel::Web, peer, &headers) {
        return failed(StatusCode::TOO_MANY_REQUESTS, message);
    }
    if let Err(message) = account_limit(&state, i18n, SignInChannel::Web, form.username.trim()) {
        return failed(StatusCode::TOO_MANY_REQUESTS, message);
    }

    let result = state
        .auth()
        .web_sign_in(form.username.trim(), &form.password)
        .await;
    state
        .metrics()
        .sign_in(SignInChannel::Web, SignInOutcome::of(&result));
    match result {
        Ok(new) => signed_in(&state, peer, &headers, &new.token, new.is_admin, &next),
        Err(AuthError::WrongCredentials) => failed(
            StatusCode::UNAUTHORIZED,
            i18n.t("sign_in.wrong_credentials").into(),
        ),
        Err(err) => HttpError::from(err).into_response(),
    }
}

/// Ends the sign-in in the cookie, if there is one.
async fn sign_out(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(token) = sign_in_token(&headers)
        && let Err(err) = state.auth().end_web_sign_in(&token).await
    {
        return HttpError::from(err).into_response();
    }
    let clear = format!("{SIGN_IN_COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0");
    match HeaderValue::try_from(clear) {
        Ok(cookie) => ([(header::SET_COOKIE, cookie)], Redirect::to("/sign-in")).into_response(),
        Err(err) => HttpError::internal(&err).into_response(),
    }
}

/// `Err` is the message to show.
pub(crate) fn rate_limit(
    state: &AppState,
    i18n: I18n,
    channel: SignInChannel,
    peer: SocketAddr,
    headers: &HeaderMap,
) -> Result<(), String> {
    let client = client_ip(peer.ip(), headers, &state.config().server.trusted_proxies);
    refuse(
        state,
        i18n,
        channel,
        state.sign_in_limiter().check(channel, client),
    )
}

/// `Err` is the message to show.
pub(crate) fn account_limit(
    state: &AppState,
    i18n: I18n,
    channel: SignInChannel,
    account: &str,
) -> Result<(), String> {
    refuse(
        state,
        i18n,
        channel,
        state.sign_in_limiter().check_account(channel, account),
    )
}

fn refuse(
    state: &AppState,
    i18n: I18n,
    channel: SignInChannel,
    checked: Result<(), Duration>,
) -> Result<(), String> {
    checked.map_err(|wait| {
        state.metrics().sign_in(channel, SignInOutcome::RateLimited);
        let secs = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
        i18n.t("sign_in.too_many_attempts")
            .arg("seconds", secs)
            .into()
    })
}

pub(crate) fn auth_error(i18n: I18n, err: &AuthError) -> String {
    let text = match err {
        AuthError::WrongCredentials => i18n.t("errors.auth.wrong_credentials"),
        AuthError::InvalidUsername => i18n
            .t("errors.auth.invalid_username")
            .arg("max", claveso_protocol::limits::MAX_USERNAME_CHARS),
        AuthError::InvalidDeviceName => i18n
            .t("errors.auth.invalid_device_name")
            .arg("max", claveso_protocol::limits::MAX_DEVICE_NAME_CHARS),
        AuthError::PasswordTooShort(min) => {
            i18n.t("errors.auth.password_too_short").arg("min", min)
        }
        AuthError::InvalidSetupCode => i18n.t("errors.auth.invalid_setup_code"),
        AuthError::CannotChangeSelf => i18n.t("errors.auth.cannot_change_self"),
        AuthError::LastAdmin => i18n.t("errors.auth.last_admin"),
        AuthError::UserNotFound => i18n.t("errors.auth.user_not_found"),
        AuthError::UsernameTaken(name) => i18n.t("errors.auth.username_taken").arg("name", name),
        other => return capitalize(&other.to_string()),
    };
    text.into()
}

pub(crate) fn connector_error(i18n: I18n, err: &ConnectorsError) -> String {
    let text = match err {
        ConnectorsError::Invalid(errors) => {
            return errors
                .iter()
                .map(|error| format!("{}: {}", error.key, capitalize(&error.message)))
                .collect::<Vec<_>>()
                .join("; ");
        }
        ConnectorsError::NotFound => i18n.t("errors.connector.not_found"),
        ConnectorsError::Disabled => i18n.t("errors.connector.disabled"),
        ConnectorsError::Incompatible => i18n.t("errors.connector.incompatible"),
        ConnectorsError::Unsupported(capability) => i18n
            .t("errors.connector.unsupported")
            .arg("capability", capability),
        ConnectorsError::NotTokenAccount => i18n.t("errors.connector.not_token_account"),
        ConnectorsError::NotOAuthAccount => i18n.t("errors.connector.not_oauth_account"),
        ConnectorsError::Rejected(reason) => {
            i18n.t("errors.connector.rejected").arg("reason", reason)
        }
        ConnectorsError::NoPublicUrl => i18n.t("errors.connector.no_public_url"),
        ConnectorsError::IntervalOutOfRange => i18n
            .t("errors.connector.interval_out_of_range")
            .arg("min", claveso_connector::MIN_REQUEST_INTERVAL_MS)
            .arg("max", claveso_connector::MAX_REQUEST_INTERVAL_MS),
        other => return capitalize(&other.to_string()),
    };
    text.into()
}

pub(crate) fn capability_label(capability: Capability) -> &'static str {
    match capability {
        Capability::Listens => "capability.listens",
        Capability::Lyrics => "capability.lyrics",
        Capability::ArtistMetadata => "capability.artist_metadata",
        Capability::AlbumMetadata => "capability.album_metadata",
        Capability::Artwork => "capability.artwork",
        Capability::ArtistArtwork => "capability.artist_artwork",
        Capability::Similarity => "capability.similarity",
    }
}

fn signed_in(
    state: &AppState,
    peer: SocketAddr,
    headers: &HeaderMap,
    token: &str,
    is_admin: bool,
    next: &str,
) -> Response {
    let server = &state.config().server;
    let secure =
        server.public_https() || forwarded_https(peer.ip(), headers, &server.trusted_proxies);
    // Idle expiry is enforced server-side.
    match session_cookie(token, state.auth().web_sign_in_limits().max, secure) {
        Ok(cookie) => {
            let target = if next.is_empty() {
                if is_admin { "/admin" } else { "/account" }
            } else {
                next
            };
            ([(header::SET_COOKIE, cookie)], Redirect::to(target)).into_response()
        }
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
        "{SIGN_IN_COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}{secure}",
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

fn setup_form(state: &AppState, i18n: I18n, username: String, error: Option<String>) -> SetupPage {
    SetupPage {
        shell: Shell::bare(),
        i18n,
        username,
        error,
        min_password_chars: state.auth().min_password_chars(),
    }
}

/// Unix milliseconds as `YYYY-MM-DD HH:MM` in UTC.
pub(crate) fn format_utc(ms: i64) -> String {
    let (year, month, day, hour, minute, _) = crate::db::utc_parts(ms);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

/// A `YYYY-MM-DD` day as Unix milliseconds at its UTC midnight.
pub(crate) fn parse_day(day: &str) -> Option<i64> {
    let mut parts = day.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some()
        || !(1..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
    {
        return None;
    }
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month_index = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some((era * 146_097 + day_of_era - 719_468) * 86_400_000)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

pub(crate) fn capitalize(message: &str) -> String {
    let mut chars = message.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

pub(crate) fn render(status: StatusCode, page: &impl Template) -> Response {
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
            WEB_JS_PATH,
            get(|| async { asset(JS, "no-cache", include_bytes!("../../static/web.js")) }),
        )
        .route(
            WEB_CSS_PATH,
            get(|| async { asset(CSS, "no-cache", include_bytes!("../../static/web.css")) }),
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
pub(crate) mod tests {
    use axum::body::Body;
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;

    use super::*;
    use crate::config::Config;
    use crate::db::Database;
    use crate::settings::Settings;

    async fn app() -> (Router, String) {
        let state = AppState::new(
            Config::default(),
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        let code = format!("setup_code={}&", state.auth().setup_code());
        (crate::http::build_router(state).unwrap(), code)
    }

    pub(crate) async fn signed_in(config: Config) -> (Router, AppState, String) {
        signed_in_db(config, Database::open_in_memory().await.unwrap()).await
    }

    pub(crate) async fn signed_in_with(
        config: Config,
        settings: Settings,
    ) -> (Router, AppState, String) {
        signed_in_db_with(config, settings, Database::open_in_memory().await.unwrap()).await
    }

    pub(crate) async fn signed_in_db(config: Config, db: Database) -> (Router, AppState, String) {
        signed_in_db_with(config, Settings::default(), db).await
    }

    async fn signed_in_db_with(
        config: Config,
        settings: Settings,
        db: Database,
    ) -> (Router, AppState, String) {
        let state = AppState::new(config, settings, db);
        let code = state.auth().setup_code().to_owned();
        let app = crate::http::build_router(state.clone()).unwrap();
        let body = format!("setup_code={code}&username=root&password=password1");
        let (_, headers, _) = send(&app, post_form("/setup", &body, None)).await;
        (app, state, cookie(&headers))
    }

    pub(crate) fn get_with(uri: &str, cookie: Option<&str>) -> axum::http::Request<Body> {
        let mut request = axum::http::Request::get(uri);
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        request.body(Body::empty()).unwrap()
    }

    pub(crate) fn post_form(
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

    pub(crate) async fn send(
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

    pub(crate) fn location(headers: &HeaderMap) -> &str {
        headers[header::LOCATION].to_str().unwrap()
    }

    pub(crate) fn cookie(headers: &HeaderMap) -> String {
        let set_cookie = headers[header::SET_COOKIE].to_str().unwrap();
        set_cookie.split(';').next().unwrap().to_owned()
    }

    pub(crate) const QUOTE_PAYLOAD: &str = "x'),alert(document.domain),('\"<b>";

    pub(crate) fn alpine_attributes(html: &str) -> Vec<(&str, &str)> {
        let mut found = Vec::new();
        let mut rest = html;
        while let Some(start) = rest.find(char::is_whitespace) {
            rest = &rest[start + 1..];
            let name_len = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || "-:@._".contains(c)))
                .unwrap_or(rest.len());
            let (name, after) = rest.split_at(name_len);
            let Some(quote) = after
                .strip_prefix('=')
                .and_then(|value| value.chars().next())
                .filter(|quote| *quote == '"' || *quote == '\'')
            else {
                continue;
            };
            let after = &after[2..];
            if ["x-", "@", ":", "hx-on"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
            {
                let end = after.find(quote).unwrap_or(after.len());
                found.push((name, &after[..end]));
            }
        }
        found
    }

    pub(crate) fn assert_payload_is_inert(html: &str) {
        for (name, value) in alpine_attributes(html) {
            assert!(!value.contains("alert"), "{name}=\"{value}\" runs data");
        }
        assert!(!html.contains(QUOTE_PAYLOAD), "the payload is escaped");
        assert!(html.contains("x&#39;),alert(document.domain),(&#39;&#34;&#60;b&#62;"));
    }

    #[test]
    fn every_capability_label_is_translated() {
        for capability in Capability::ALL {
            i18n::tests::assert_translated(capability_label(capability));
        }
    }

    #[test]
    fn every_navigation_label_is_translated() {
        for entry in ADMIN_NAV.iter().chain(&ACCOUNT_NAV) {
            i18n::tests::assert_translated(entry.label);
        }
        let mut admin = Shell::bare();
        admin.is_admin = true;
        for area in [Area::Admin, Area::Account] {
            admin.area = area;
            let other = admin.other_area().map_or("", |other| other.label);
            i18n::tests::assert_translated(other);
        }
    }

    #[test]
    fn the_scanner_finds_every_quoting_and_htmx_handlers() {
        let html =
            r#"<p x-data="a" @click='b("c")' :class="d" hx-on:click="e" hx-get="f" data-x="g">"#;
        assert_eq!(
            alpine_attributes(html),
            [
                ("x-data", "a"),
                ("@click", "b(\"c\")"),
                (":class", "d"),
                ("hx-on:click", "e"),
            ]
        );
    }

    #[test]
    fn templates_never_interpolate_into_alpine_expressions() {
        let mut dirs = vec![std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/templates"
        ))];
        let mut checked = 0;
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let source = std::fs::read_to_string(&path).unwrap();
                for (name, value) in alpine_attributes(&source) {
                    checked += 1;
                    assert!(
                        !value.contains("{{") && !value.contains("{%"),
                        "{}: {name}=\"{value}\"",
                        path.display()
                    );
                }
            }
        }
        assert!(checked > 20, "the scanner finds Alpine attributes");
    }

    #[tokio::test]
    async fn first_run_signs_in_and_sends_you_to_the_music_folder() {
        let (app, code) = app().await;
        let (status, headers, _) = send(&app, get_with("/admin", None)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/sign-in?next=%2Fadmin");
        let (_, headers, _) = send(&app, get_with("/sign-in", None)).await;
        assert_eq!(location(&headers), "/setup");

        let (status, headers, _) = send(
            &app,
            post_form(
                "/setup",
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
    async fn the_root_sends_everyone_where_they_belong() {
        let (anonymous, _) = app().await;
        let (status, headers, _) = send(&anonymous, get_with("/", None)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/sign-in");

        let (router, state, admin_cookie) = signed_in(Config::default()).await;
        let (_, headers, _) = send(&router, get_with("/", Some(&admin_cookie))).await;
        assert_eq!(location(&headers), "/admin");

        state
            .auth()
            .create_user("alice", "password1", false)
            .await
            .unwrap();
        let (_, headers, _) = send(
            &router,
            post_form("/sign-in", "username=alice&password=password1", None),
        )
        .await;
        let alice_cookie = cookie(&headers);
        let (_, headers, _) = send(&router, get_with("/", Some(&alice_cookie))).await;
        assert_eq!(location(&headers), "/account");
    }

    #[tokio::test]
    async fn sign_in_and_sign_out() {
        let (app, code) = app().await;
        send(
            &app,
            post_form(
                "/setup",
                &format!("{code}username=root&password=password1"),
                None,
            ),
        )
        .await;
        let (status, _, html) = send(
            &app,
            post_form("/sign-in", "username=root&password=wrong", None),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(html.contains("Wrong username or password"));
        assert!(html.contains(r#"value="root""#), "keeps the username");

        let (_, headers, _) = send(
            &app,
            post_form("/sign-in", "username=root&password=password1", None),
        )
        .await;
        let admin_cookie = cookie(&headers);
        let (_, headers, _) = send(&app, post_form("/sign-out", "", Some(&admin_cookie))).await;
        assert_eq!(location(&headers), "/sign-in");
        let (status, _, _) = send(&app, get_with("/admin", Some(&admin_cookie))).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "signed out");
    }

    #[tokio::test]
    async fn everyone_lands_where_they_belong_and_next_returns_them() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        state
            .auth()
            .create_user("alice", "password1", false)
            .await
            .unwrap();

        let (_, headers, _) = send(
            &app,
            post_form("/sign-in", "username=alice&password=password1", None),
        )
        .await;
        assert_eq!(location(&headers), "/account");
        let alice_cookie = cookie(&headers);

        let (_, headers, _) = send(
            &app,
            post_form(
                "/sign-in",
                "username=alice&password=password1&next=%2Faccount%2Fdevices",
                None,
            ),
        )
        .await;
        assert_eq!(location(&headers), "/account/devices");
        for next in [
            "%2F%2Fevil.example",
            "%2F%5Cevil.example",
            "https%3A%2F%2Fevil.example",
        ] {
            let (_, headers, _) = send(
                &app,
                post_form(
                    "/sign-in",
                    &format!("username=alice&password=password1&next={next}"),
                    None,
                ),
            )
            .await;
            assert_eq!(location(&headers), "/account", "{next}");
        }

        let (status, _, _) = send(&app, get_with("/admin", Some(&alice_cookie))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _, _) = send(&app, get_with("/admin", Some(&admin_cookie))).await;
        assert_ne!(status, StatusCode::FORBIDDEN, "admins are let in");
    }

    #[tokio::test]
    async fn demoting_an_admin_takes_effect_on_the_next_request() {
        let (app, state, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());
        state
            .auth()
            .create_user("other", "password1", true)
            .await
            .unwrap();

        let (status, _, _) = send(&app, get_with("/admin", me)).await;
        assert_ne!(status, StatusCode::FORBIDDEN);
        sqlx::query("UPDATE users SET is_admin = 0 WHERE username = 'root'")
            .execute(state.db().pool())
            .await
            .unwrap();
        let (status, _, _) = send(&app, get_with("/admin", me)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _, page) = send(&app, get_with("/account", me)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains("root"), "{page}");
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
        for path in [SPLIT_JS_PATH, COMPONENTS_JS_PATH, WEB_CSS_PATH] {
            let (status, headers, _) = send(&app, get_with(path, None)).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
        }
        let (_, _, css) = send(&app, get_with(WEB_CSS_PATH, None)).await;
        assert!(css.contains(MONO_FONT_PATH) && css.contains(UI_FONT_PATH));
        for path in [MONO_FONT_PATH, UI_FONT_PATH] {
            let font = app.clone().oneshot(get_with(path, None)).await.unwrap();
            assert_eq!(font.status(), StatusCode::OK);
            assert_eq!(font.headers()[header::CONTENT_TYPE], "font/woff2");
        }
        let (_, _, page) = send(&app, get_with("/setup", None)).await;
        for path in [HTMX_PATH, WEB_JS_PATH, ALPINE_PATH] {
            assert!(page.contains(&format!("src=\"{path}\"")), "{page}");
        }
        assert!(page.contains(&format!("href=\"{WEB_CSS_PATH}\"")));
        assert!(page.contains(r#"data-theme="terminal""#));
    }

    #[tokio::test]
    async fn themes_are_saved_per_person() {
        let (app, _, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());

        let (status, _, _) = send(
            &app,
            post_form("/account/preferences", "theme=terminal-dark", me),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let (_, _, page) = send(&app, get_with("/admin/settings/security", me)).await;
        assert!(page.contains(r#"data-theme="terminal-dark""#), "{page}");

        // The default theme is stored as "follow the system".
        send(
            &app,
            post_form("/account/preferences", "theme=terminal", me),
        )
        .await;
        let (_, _, page) = send(&app, get_with("/admin/settings/security", me)).await;
        assert!(page.contains(r#"data-theme="terminal""#));

        let (status, _, _) = send(&app, post_form("/account/preferences", "theme=nope", me)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    fn in_portuguese(mut request: axum::http::Request<Body>) -> axum::http::Request<Body> {
        request.headers_mut().insert(
            header::ACCEPT_LANGUAGE,
            HeaderValue::from_static("pt-BR,pt;q=0.9,en;q=0.8"),
        );
        request
    }

    #[tokio::test]
    async fn signed_out_pages_follow_the_browser_language() {
        let (app, code) = app().await;
        send(
            &app,
            post_form(
                "/setup",
                &format!("{code}username=root&password=password1"),
                None,
            ),
        )
        .await;
        let (_, _, page) = send(&app, in_portuguese(get_with("/sign-in", None))).await;
        assert!(page.contains(r#"<html lang="pt-BR""#), "{page}");
        assert!(page.contains("<h1>Entrar</h1>"));

        let (status, _, page) = send(
            &app,
            in_portuguese(post_form("/sign-in", "username=root&password=wrong", None)),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(
            page.contains("Nome de usuário ou senha incorretos"),
            "{page}"
        );

        let (_, _, page) = send(&app, get_with("/sign-in", None)).await;
        assert!(page.contains(r#"<html lang="en""#));
    }

    #[tokio::test]
    async fn a_chosen_language_wins_and_survives_theme_changes() {
        let (app, _, admin_cookie) = signed_in(Config::default()).await;
        let me = Some(admin_cookie.as_str());

        let (_, _, page) = send(&app, in_portuguese(get_with("/account", me))).await;
        assert!(page.contains("<h1>Sua conta</h1>"), "follows the browser");

        let (status, _, _) = send(
            &app,
            post_form("/account/preferences", "theme=terminal&locale=pt-BR", me),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let (_, _, page) = send(&app, get_with("/admin/users", me)).await;
        assert!(page.contains(r#"<html lang="pt-BR""#));
        assert!(page.contains(">Adicionar usuário</button>"), "{page}");
        let (_, _, page) = send(&app, get_with("/account/preferences", me)).await;
        assert!(page.contains(r#"value="pt-BR" checked"#), "{page}");
        let (_, _, page) = send(&app, get_with("/account", me)).await;
        assert!(
            page.contains("<dd>1 conectado ·"),
            "one session is singular"
        );

        send(
            &app,
            post_form("/account/preferences", "theme=terminal-dark", me),
        )
        .await;
        let (_, _, page) = send(&app, get_with("/account", me)).await;
        assert!(page.contains(r#"<html lang="pt-BR" data-theme="terminal-dark""#));

        send(
            &app,
            post_form("/account/preferences", "theme=terminal&locale=", me),
        )
        .await;
        let (_, _, page) = send(&app, get_with("/account", me)).await;
        assert!(page.contains(r#"<html lang="en""#), "back to the browser's");

        let (status, _, _) = send(
            &app,
            post_form("/account/preferences", "theme=terminal&locale=xx", me),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn cross_site_posts_are_rejected() {
        let (router, _) = app().await;
        let mut request = post_form("/sign-in", "username=a&password=b", None);
        request
            .headers_mut()
            .insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        let (status, _, _) = send(&router, request).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (fresh, code) = app().await;
        let (_, headers, _) = send(
            &fresh,
            post_form(
                "/setup",
                &format!("{code}username=root&password=password1"),
                None,
            ),
        )
        .await;
        let cookie = cookie(&headers);
        let mut request = post_form("/account/history", "before=", Some(&cookie));
        request
            .headers_mut()
            .insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        let (status, _, _) = send(&fresh, request).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "the account area too");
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
    fn only_this_servers_paths_are_followed_after_sign_in() {
        assert_eq!(safe_next("/account/devices"), Some("/account/devices"));
        assert_eq!(safe_next("/"), Some("/"));
        for next in ["", "account", "//evil.example", "/\\evil.example", "/a\nb"] {
            assert_eq!(safe_next(next), None, "{next:?}");
        }
    }

    #[test]
    fn utc_dates_format_and_parse_across_eras_and_leap_days() {
        assert_eq!(format_utc(0), "1970-01-01 00:00");
        assert_eq!(format_utc(951_782_400_000), "2000-02-29 00:00");
        assert_eq!(format_utc(-1_000), "1969-12-31 23:59");
        for day in ["1970-01-01", "2000-02-29", "2026-12-05"] {
            assert_eq!(format_utc(parse_day(day).unwrap()), format!("{day} 00:00"));
        }
        assert!(parse_day("2024-02-29").is_some(), "leap year");
        for day in [
            "",
            "2026-13-01",
            "2026-01",
            "2026-01-01-01",
            "soon",
            "2026-02-31",
            "2023-02-29",
            "0000-01-01",
            "99999999999999999-01-01",
        ] {
            assert_eq!(parse_day(day), None, "{day:?}");
        }
    }

    #[test]
    fn the_sign_in_url_keeps_the_page_and_its_query() {
        assert_eq!(sign_in_url(""), "/sign-in");
        assert_eq!(
            sign_in_url("/account/devices"),
            "/sign-in?next=%2Faccount%2Fdevices"
        );
        assert_eq!(
            sign_in_url("/admin/libraries/browse?path=/srv/a&b"),
            "/sign-in?next=%2Fadmin%2Flibraries%2Fbrowse%3Fpath%3D%2Fsrv%2Fa%26b"
        );
    }

    #[tokio::test]
    async fn static_assets_do_not_touch_the_session() {
        let (app, state, cookie) = signed_in(Config::default()).await;
        let now = crate::db::now_ms();
        let renew = || async {
            sqlx::query("UPDATE web_sign_ins SET expires_at = ?, created_at = ?")
                .bind(now + 60_000)
                .bind(now)
                .execute(state.db().pool())
                .await
                .unwrap();
        };
        let expires = || async {
            sqlx::query_scalar::<_, i64>("SELECT expires_at FROM web_sign_ins")
                .fetch_one(state.db().pool())
                .await
                .unwrap()
        };

        renew().await;
        let (status, _, _) = send(&app, get_with(WEB_CSS_PATH, Some(&cookie))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(expires().await, now + 60_000, "assets stay out of the DB");

        renew().await;
        let (status, _, _) = send(&app, get_with("/account", Some(&cookie))).await;
        assert_eq!(status, StatusCode::OK);
        assert!(expires().await > now + 60_000, "pages renew the session");
    }

    #[tokio::test]
    async fn htmx_requests_come_back_to_the_page() {
        let (app, _) = app().await;
        let mut request = get_with("/admin/status", None);
        request
            .headers_mut()
            .insert("hx-request", HeaderValue::from_static("true"));
        request.headers_mut().insert(
            "hx-current-url",
            HeaderValue::from_static("http://music.example/admin"),
        );
        let (status, headers, _) = send(&app, request).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            headers["hx-redirect"].to_str().unwrap(),
            "/sign-in?next=%2Fadmin"
        );
    }

    #[tokio::test]
    async fn protected_pages_keep_their_query_after_signing_in() {
        let (app, _, _) = signed_in(Config::default()).await;
        let (status, headers, _) =
            send(&app, get_with("/admin/libraries/browse?path=/music", None)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let target = location(&headers).to_owned();
        assert_eq!(
            target,
            "/sign-in?next=%2Fadmin%2Flibraries%2Fbrowse%3Fpath%3D%2Fmusic"
        );
        let (_, _, page) = send(&app, get_with(&target, None)).await;
        assert!(
            page.contains(r#"value="/admin/libraries/browse?path=/music""#),
            "{page}"
        );
    }

    #[test]
    fn sign_in_token_is_read_among_other_cookies() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("theme=dark; claveso_web=abc; other=1"),
        );
        assert_eq!(sign_in_token(&headers).as_deref(), Some("abc"));
        assert_eq!(sign_in_token(&HeaderMap::new()), None);
    }
}
