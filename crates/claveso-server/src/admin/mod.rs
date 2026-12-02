mod libraries;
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
/// Versioned path, so browsers may cache it forever.
const HTMX_PATH: &str = "/admin/static/htmx-2.0.11.min.js";

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/admin", get(dashboard))
        .route("/admin/setup", get(setup_page).post(setup_submit))
        .route("/admin/login", get(login_page).post(login_submit))
        .route("/admin/logout", post(logout))
        .route("/admin/users", get(users::list).post(users::create))
        .route("/admin/users/{id}/delete", post(users::delete))
        .route("/admin/users/{id}/role", post(users::set_role))
        .route("/admin/users/{id}/password", post(users::set_password))
        .route(
            "/admin/libraries",
            get(libraries::list).post(libraries::create),
        )
        .route("/admin/libraries/{id}", get(libraries::show))
        .route("/admin/libraries/{id}/access", post(libraries::set_access))
        .route("/admin/libraries/{id}/delete", post(libraries::delete))
        .route(
            "/admin/libraries/{id}/scan",
            get(libraries::scan_status).post(libraries::start_scan),
        )
        .route(HTMX_PATH, get(htmx))
        .layer(middleware::from_fn(reject_cross_site))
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
        let to_login = || Redirect::to("/admin/login").into_response();
        let token = session_token(&parts.headers).ok_or_else(to_login)?;
        match state.auth().authenticate_admin_session(&token).await {
            Ok(user) => Ok(Self { user, token }),
            Err(AuthError::InvalidToken) => Err(to_login()),
            Err(err) => Err(HttpError::from(err).into_response()),
        }
    }
}

/// CSRF: `Sec-Fetch-Site`, else `Origin`. Neither means it is not a browser.
fn is_same_origin(method: &Method, headers: &HeaderMap) -> bool {
    if method.is_safe() {
        return true;
    }
    let value = |name| headers.get(name).and_then(|v| v.to_str().ok());
    if let Some(site) = value(header::HeaderName::from_static("sec-fetch-site")) {
        return matches!(site, "same-origin" | "none");
    }
    match value(header::ORIGIN) {
        None => true,
        Some(origin) => origin.split_once("://").map(|(_, host)| host) == value(header::HOST),
    }
}

async fn reject_cross_site(request: Request, next: Next) -> Response {
    if is_same_origin(request.method(), request.headers()) {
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

async fn htmx() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        include_bytes!("../../static/htmx-2.0.11.min.js"),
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
            | AuthError::EmptyUsername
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

    let client = client_ip(peer.ip(), &headers, &state.config().server.trusted_proxies);
    if let Err(wait) = state.login_limiter().check(client) {
        state
            .metrics()
            .login(LoginChannel::Admin, LoginOutcome::RateLimited);
        let secs = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
        return failed(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Too many attempts; try again in {secs} s"),
        );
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

fn signed_in(state: &AppState, peer: SocketAddr, headers: &HeaderMap, token: &str) -> Response {
    let secure = forwarded_https(peer.ip(), headers, &state.config().server.trusted_proxies);
    // Idle expiry is enforced server-side.
    match session_cookie(
        token,
        state.config().auth.admin_session_limits().max,
        secure,
    ) {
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
    use crate::testing::{TempDir, fixture};

    async fn app() -> (Router, String) {
        let state = AppState::new(Config::default(), Database::open_in_memory().await.unwrap());
        let code = format!("setup_code={}&", state.auth().setup_code());
        (crate::http::build_router(state).unwrap(), code)
    }

    fn get_with(uri: &str, cookie: Option<&str>) -> axum::http::Request<Body> {
        let mut request = axum::http::Request::get(uri);
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        request.body(Body::empty()).unwrap()
    }

    fn post_form(uri: &str, body: &str, cookie: Option<&str>) -> axum::http::Request<Body> {
        let mut request = axum::http::Request::post(uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("sec-fetch-site", "same-origin")
            .extension(ConnectInfo(SocketAddr::from(([192, 0, 2, 1], 5000))));
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        request.body(Body::from(body.to_owned())).unwrap()
    }

    async fn send(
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

    fn location(headers: &HeaderMap) -> &str {
        headers[header::LOCATION].to_str().unwrap()
    }

    fn cookie(headers: &HeaderMap) -> String {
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
                "Username must not be empty",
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
        let row = &html[html.find(&format!("<td>{username}")).unwrap()..];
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
        assert!(html.contains("root (you)"));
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
        assert!(html.contains("root (you)"));
        assert!(
            !html.contains("/delete") && !html.contains("/role"),
            "{html}"
        );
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
    async fn folder_picker_keeps_the_form_and_selects_a_folder() {
        let (app, code) = app().await;
        let session = signed_in_root(&app, &code).await;
        let me = Some(session.as_str());
        let dir = TempDir::new();
        dir.child("My Music");
        let path = dir.path();
        let encoded = path.replace(' ', "%20");

        // "Browse…" submits the form by GET: empty `browse` opens the typed path.
        let uri = format!("/admin/libraries?name=Rock&path={path}&browse=");
        let (status, _, html) = send(&app, get_with(&uri, me)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            html.contains(r#"role="dialog""#) && html.contains(">My Music/<"),
            "{html}"
        );
        assert!(
            html.contains("My%20Music&amp;name=Rock"),
            "links carry the form: {html}"
        );
        assert!(
            html.contains(&format!(
                "name=Rock&amp;path={encoded}\">Select this folder"
            )),
            "{html}"
        );

        let (_, _, html) = send(
            &app,
            get_with(&format!("/admin/libraries?name=Rock&path={path}"), me),
        )
        .await;
        assert!(!html.contains(r#"role="dialog""#), "selected: modal closed");
        assert!(html.contains(r#"value="Rock""#) && html.contains(&format!(r#"value="{path}""#)));

        let (_, _, html) = send(&app, get_with("/admin/libraries?browse=/no/such/dir", me)).await;
        assert!(html.contains("Cannot read /no/such/dir") && !html.contains("Select this folder"));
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

        let mut request = post_form(&status_uri, "", me);
        request
            .headers_mut()
            .insert("hx-request", HeaderValue::from_static("true"));
        let (status, _, html) = send(&app, request).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            html.starts_with(r#"<div id="scan-status""#),
            "fragment: {html}"
        );

        let (status, headers, _) = send(&app, post_form(&status_uri, "", me)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), page);
    }

    #[tokio::test]
    async fn htmx_is_served_with_long_caching() {
        let (app, _) = app().await;
        let (status, headers, body) = send(&app, get_with(HTMX_PATH, None)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            headers[header::CACHE_CONTROL]
                .to_str()
                .unwrap()
                .contains("immutable")
        );
        assert!(body.starts_with("var htmx"));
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
            &headers(&[("sec-fetch-site", "cross-site")])
        ));
        assert!(is_same_origin(
            &post,
            &headers(&[("sec-fetch-site", "same-origin")])
        ));
        assert!(is_same_origin(
            &post,
            &headers(&[("sec-fetch-site", "none")])
        ));
        assert!(!is_same_origin(
            &post,
            &headers(&[("sec-fetch-site", "same-site")])
        ));
        assert!(!is_same_origin(
            &post,
            &headers(&[("sec-fetch-site", "cross-site")])
        ));

        let host = ("host", "music.example:8080");
        assert!(is_same_origin(
            &post,
            &headers(&[host, ("origin", "https://music.example:8080")])
        ));
        assert!(!is_same_origin(
            &post,
            &headers(&[host, ("origin", "https://evil.example")])
        ));
        assert!(!is_same_origin(
            &post,
            &headers(&[host, ("origin", "null")])
        ));
        assert!(
            is_same_origin(&post, &headers(&[host])),
            "non-browser client"
        );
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
