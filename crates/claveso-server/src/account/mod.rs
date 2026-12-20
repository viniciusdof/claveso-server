use askama::Template;
use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{from_fn, from_fn_with_state};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use serde::Deserialize;

mod connections;
mod listening;

use claveso_protocol::HistoryKind;

use crate::auth::{AuthError, Keep};
use crate::catalog::PageRequest;
use crate::http::error::HttpError;
use crate::metrics::SignInChannel;
use crate::state::AppState;
use crate::web::i18n::I18n;
use crate::web::{
    self, Shell, SignedIn, account_limit, auth_error, format_utc, i18n, parse_day, rate_limit,
    render,
};

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/account", get(overview))
        .route("/account/username", post(rename_user))
        .route(
            "/account/password",
            get(password_page).post(password_submit),
        )
        .route("/account/devices", get(devices_page))
        .route("/account/devices/{id}/rename", post(rename_device))
        .route("/account/devices/{id}/revoke", post(revoke_device))
        .route("/account/devices/{id}/shared", post(share_device))
        .route("/account/sessions", get(sessions_page))
        .route("/account/sessions/others", post(end_other_sessions))
        .route("/account/sessions/{id}/revoke", post(end_session))
        .route(
            "/account/preferences",
            get(preferences_page).post(preferences_submit),
        )
        .route("/account/history", get(history_page).post(delete_history))
        .route(
            "/account/listening",
            get(listening::page).post(listening::save),
        )
        .route("/account/connections", get(connections::page))
        .route(
            "/account/connections/{id}/link",
            post(connections::link_token),
        )
        .route(
            "/account/connections/{id}/settings",
            post(connections::save_settings),
        )
        .route(
            "/account/connections/{id}/listens",
            post(connections::set_listens),
        )
        .route(
            "/account/connections/{id}/unlink",
            post(connections::unlink),
        )
        .route(
            "/account/connections/{id}/authorize",
            post(connections::authorize),
        )
        .layer(from_fn(web::require_sign_in))
        .layer(from_fn_with_state(state.clone(), web::load_sign_in))
        .route(
            "/account/connections/{id}/callback/{state}",
            get(connections::callback),
        )
        .layer(from_fn_with_state(state.clone(), web::reject_cross_site))
        .with_state(state)
}

#[derive(Template)]
#[template(path = "account/overview.html")]
struct OverviewPage {
    shell: Shell,
    i18n: I18n,
    username: String,
    error: Option<String>,
    libraries: Vec<String>,
    devices: usize,
    sessions: usize,
}

async fn overview(State(state): State<AppState>, user: SignedIn) -> Response {
    let username = user.user.username.clone();
    overview_page(&state, &user, username, None).await
}

#[derive(Deserialize)]
struct UsernameForm {
    #[serde(default)]
    username: String,
}

async fn rename_user(
    State(state): State<AppState>,
    user: SignedIn,
    Form(form): Form<UsernameForm>,
) -> Response {
    let account = user.user.user_id.to_string();
    if let Err(message) = account_limit(&state, user.i18n, SignInChannel::Rename, &account) {
        let status = StatusCode::TOO_MANY_REQUESTS;
        return overview_page(&state, &user, form.username, Some((status, message))).await;
    }
    match state
        .auth()
        .rename_user(user.user.user_id, &form.username)
        .await
    {
        Ok(_) => Redirect::to("/account").into_response(),
        Err(err @ (AuthError::InvalidUsername | AuthError::UsernameTaken(_))) => {
            let message = auth_error(user.i18n, &err);
            let status = StatusCode::UNPROCESSABLE_ENTITY;
            overview_page(&state, &user, form.username, Some((status, message))).await
        }
        Err(err) => HttpError::from(err).into_response(),
    }
}

async fn overview_page(
    state: &AppState,
    user: &SignedIn,
    username: String,
    error: Option<(StatusCode, String)>,
) -> Response {
    let found = tokio::try_join!(
        async {
            state
                .libraries()
                .accessible(user.user.user_id)
                .await
                .map_err(HttpError::from)
        },
        async {
            state
                .auth()
                .devices(user.user.user_id)
                .await
                .map_err(HttpError::from)
        },
        async {
            state
                .auth()
                .web_sign_ins(user.user.user_id)
                .await
                .map_err(HttpError::from)
        },
    );
    let (libraries, devices, sessions) = match found {
        Ok(found) => found,
        Err(err) => return err.into_response(),
    };
    let (status, error) = match error {
        Some((status, message)) => (status, Some(message)),
        None => (StatusCode::OK, None),
    };
    render(
        status,
        &OverviewPage {
            shell: Shell::account(user, "overview"),
            i18n: user.i18n,
            username,
            error,
            libraries: libraries.into_iter().map(|library| library.name).collect(),
            devices: devices.len(),
            sessions: sessions.len(),
        },
    )
}

#[derive(Template)]
#[template(path = "account/password.html")]
struct PasswordPage {
    shell: Shell,
    i18n: I18n,
    min_password_chars: usize,
    error: Option<String>,
    changed: bool,
}

#[derive(Deserialize)]
struct PasswordForm {
    #[serde(default)]
    current_password: String,
    #[serde(default)]
    new_password: String,
}

async fn password_page(
    State(state): State<AppState>,
    user: SignedIn,
    Query(query): Query<ChangedQuery>,
) -> Response {
    render(
        StatusCode::OK,
        &PasswordPage {
            shell: Shell::account(&user, "password"),
            i18n: user.i18n,
            min_password_chars: state.auth().min_password_chars(),
            error: None,
            changed: query.changed,
        },
    )
}

async fn password_submit(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    user: SignedIn,
    Form(form): Form<PasswordForm>,
) -> Response {
    let failed = |status, error: String| {
        render(
            status,
            &PasswordPage {
                shell: Shell::account(&user, "password"),
                i18n: user.i18n,
                min_password_chars: state.auth().min_password_chars(),
                error: Some(error),
                changed: false,
            },
        )
    };
    let channel = SignInChannel::PasswordChange;
    let account = user.user.user_id.to_string();
    if let Err(message) = rate_limit(&state, user.i18n, channel, peer, &headers)
        .and_then(|()| account_limit(&state, user.i18n, channel, &account))
    {
        return failed(StatusCode::TOO_MANY_REQUESTS, message);
    }
    let result = state
        .auth()
        .change_password(
            user.user.user_id,
            &user.user.username,
            &form.current_password,
            &form.new_password,
            Keep::WebSignIn(user.user.sign_in_id),
        )
        .await;
    match result {
        Ok(()) => {
            state.connect().forget_user_devices(user.user.user_id);
            Redirect::to("/account/password?changed=true").into_response()
        }
        Err(err @ (AuthError::WrongCredentials | AuthError::PasswordTooShort(_))) => {
            let message = match err {
                AuthError::WrongCredentials => user.i18n.t("account.password.wrong_current").into(),
                err => auth_error(user.i18n, &err),
            };
            failed(StatusCode::UNPROCESSABLE_ENTITY, message)
        }
        Err(err) => HttpError::from(err).into_response(),
    }
}

struct DeviceRow {
    id: i64,
    name: String,
    shared: bool,
    created: String,
    last_seen: Option<String>,
}

#[derive(Template)]
#[template(path = "account/devices.html")]
struct DevicesPage {
    shell: Shell,
    i18n: I18n,
    devices: Vec<DeviceRow>,
}

async fn devices_page(State(state): State<AppState>, user: SignedIn) -> Response {
    match state.auth().devices(user.user.user_id).await {
        Ok(devices) => render(
            StatusCode::OK,
            &DevicesPage {
                shell: Shell::account(&user, "devices"),
                i18n: user.i18n,
                devices: devices
                    .into_iter()
                    .map(|device| DeviceRow {
                        id: device.id,
                        name: device.name,
                        shared: device.shared,
                        created: format_utc(device.created_at),
                        last_seen: device.last_seen_at.map(format_utc),
                    })
                    .collect(),
            },
        ),
        Err(err) => HttpError::from(err).into_response(),
    }
}

#[derive(Deserialize)]
struct RenameForm {
    #[serde(default)]
    name: String,
}

async fn rename_device(
    State(state): State<AppState>,
    user: SignedIn,
    Path(device_id): Path<i64>,
    Form(form): Form<RenameForm>,
) -> Response {
    match state
        .auth()
        .rename_device(user.user.user_id, device_id, &form.name)
        .await
    {
        Ok(Some(_)) => Redirect::to("/account/devices").into_response(),
        Ok(None) => HttpError::not_found("Device not found").into_response(),
        Err(err @ AuthError::InvalidDeviceName) => HttpError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_device_name",
            auth_error(user.i18n, &err),
        )
        .into_response(),
        Err(err) => HttpError::from(err).into_response(),
    }
}

async fn revoke_device(
    State(state): State<AppState>,
    user: SignedIn,
    Path(device_id): Path<i64>,
) -> Response {
    match state
        .auth()
        .revoke_device(user.user.user_id, device_id)
        .await
    {
        Ok(true) => {
            state.connect().revoke_device(device_id);
            Redirect::to("/account/devices").into_response()
        }
        Ok(false) => HttpError::not_found("Device not found").into_response(),
        Err(err) => HttpError::from(err).into_response(),
    }
}

#[derive(Deserialize)]
struct SharedForm {
    shared: bool,
}

async fn share_device(
    State(state): State<AppState>,
    user: SignedIn,
    Path(device_id): Path<i64>,
    Form(form): Form<SharedForm>,
) -> Response {
    match state
        .auth()
        .set_shared(user.user.user_id, device_id, form.shared)
        .await
    {
        Ok(true) => {
            state.connect().set_shared(device_id, form.shared);
            Redirect::to("/account/devices").into_response()
        }
        Ok(false) => HttpError::not_found("Device not found").into_response(),
        Err(err) => HttpError::from(err).into_response(),
    }
}

struct SessionRow {
    id: i64,
    created: String,
    expires: String,
    current: bool,
}

#[derive(Template)]
#[template(path = "account/sessions.html")]
struct SessionsPage {
    shell: Shell,
    i18n: I18n,
    sessions: Vec<SessionRow>,
}

async fn sessions_page(State(state): State<AppState>, user: SignedIn) -> Response {
    match state.auth().web_sign_ins(user.user.user_id).await {
        Ok(sessions) => render(
            StatusCode::OK,
            &SessionsPage {
                shell: Shell::account(&user, "sessions"),
                i18n: user.i18n,
                sessions: sessions
                    .into_iter()
                    .map(|session| SessionRow {
                        id: session.id,
                        created: format_utc(session.created_at),
                        expires: format_utc(session.expires_at),
                        current: session.id == user.user.sign_in_id,
                    })
                    .collect(),
            },
        ),
        Err(err) => HttpError::from(err).into_response(),
    }
}

async fn end_session(
    State(state): State<AppState>,
    user: SignedIn,
    Path(session_id): Path<i64>,
) -> Response {
    match state
        .auth()
        .end_web_sign_in_by_id(user.user.user_id, session_id)
        .await
    {
        Ok(true) if session_id == user.user.sign_in_id => Redirect::to("/sign-in").into_response(),
        Ok(true) => Redirect::to("/account/sessions").into_response(),
        Ok(false) => HttpError::not_found("Session not found").into_response(),
        Err(err) => HttpError::from(err).into_response(),
    }
}

async fn end_other_sessions(State(state): State<AppState>, user: SignedIn) -> Response {
    match state
        .auth()
        .end_other_web_sign_ins(user.user.user_id, user.user.sign_in_id)
        .await
    {
        Ok(_) => Redirect::to("/account/sessions").into_response(),
        Err(err) => HttpError::from(err).into_response(),
    }
}

#[derive(Deserialize)]
struct SavedQuery {
    #[serde(default)]
    saved: bool,
}

#[derive(Deserialize)]
struct ChangedQuery {
    #[serde(default)]
    changed: bool,
}

#[derive(Template)]
#[template(path = "account/preferences.html")]
struct PreferencesPage {
    shell: Shell,
    i18n: I18n,
    theme: &'static str,
    locale: &'static str,
    saved: bool,
}

async fn preferences_page(user: SignedIn, Query(query): Query<SavedQuery>) -> Response {
    render(
        StatusCode::OK,
        &PreferencesPage {
            shell: Shell::account(&user, "preferences"),
            i18n: user.i18n,
            theme: crate::web::theme::resolve(user.user.theme.as_deref()),
            locale: user
                .user
                .locale
                .as_deref()
                .and_then(i18n::find)
                .map_or("", |language| language.id),
            saved: query.saved,
        },
    )
}

#[derive(Deserialize)]
struct PreferencesForm {
    theme: Option<String>,
    locale: Option<String>,
}

/// The shell menu posts here too, so it answers a plain form with a redirect.
async fn preferences_submit(
    State(state): State<AppState>,
    user: SignedIn,
    Form(form): Form<PreferencesForm>,
) -> Response {
    let unknown = |code, message| {
        HttpError::new(StatusCode::UNPROCESSABLE_ENTITY, code, message).into_response()
    };
    let theme = match form.theme.as_deref() {
        None => user.user.theme.clone(),
        Some(id) => match crate::web::theme::find(id) {
            Some(theme) => (theme.id != crate::web::theme::DEFAULT).then(|| theme.id.to_owned()),
            None => return unknown("unknown_theme", "Unknown theme"),
        },
    };
    let locale = match form.locale.as_deref() {
        None => user.user.locale.clone(),
        Some("") => None,
        Some(id) => match i18n::find(id) {
            Some(language) => Some(language.id.to_owned()),
            None => return unknown("unknown_locale", "Unknown language"),
        },
    };
    let preferences = crate::auth::Preferences { theme, locale };
    match state
        .auth()
        .set_preferences(user.user.user_id, &preferences)
        .await
    {
        Ok(()) => Redirect::to("/account/preferences?saved=true").into_response(),
        Err(err) => HttpError::from(err).into_response(),
    }
}

const HISTORY_PAGE: i64 = 50;

#[derive(Deserialize)]
struct HistoryQuery {
    #[serde(default)]
    deleted: Option<i64>,
    #[serde(default)]
    offset: i64,
}

struct HistoryRow {
    when: String,
    title: String,
    artist: String,
    heard: String,
    skipped: bool,
}

fn heard(listened_ms: u64) -> String {
    let hours = listened_ms / 3_600_000;
    let minutes = listened_ms % 3_600_000 / 60_000;
    let seconds = listened_ms % 60_000 / 1000;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

#[derive(Template)]
#[template(path = "account/history.html")]
struct HistoryPage {
    shell: Shell,
    i18n: I18n,
    entries: i64,
    retention_days: u32,
    deleted: Option<i64>,
    rows: Vec<HistoryRow>,
    newer: Option<String>,
    older: Option<String>,
}

async fn history_page(
    State(state): State<AppState>,
    user: SignedIn,
    Query(query): Query<HistoryQuery>,
) -> Response {
    let offset = query.offset.max(0);
    let page = match state
        .history()
        .list(
            user.user.user_id,
            PageRequest {
                offset,
                limit: HISTORY_PAGE,
            },
        )
        .await
    {
        Ok(page) => page,
        Err(err) => return HttpError::from(err).into_response(),
    };
    let link = |offset: i64| format!("/account/history?offset={offset}");
    let rows = page
        .items
        .iter()
        .map(|entry| {
            let track = entry.track.as_ref();
            HistoryRow {
                when: format_utc(entry.started_at),
                title: track.map_or_else(
                    || user.i18n.t("account.history.track_gone").into(),
                    |track| track.title.clone(),
                ),
                artist: track.map_or_else(String::new, |track| {
                    track
                        .artists
                        .iter()
                        .map(|artist| artist.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                }),
                heard: heard(entry.listened_ms),
                skipped: entry.kind == HistoryKind::Skip,
            }
        })
        .collect();
    let more = page.offset + i64::try_from(page.items.len()).unwrap_or(i64::MAX) < page.total;
    render(
        StatusCode::OK,
        &HistoryPage {
            shell: Shell::account(&user, "history"),
            i18n: user.i18n,
            entries: page.total,
            retention_days: state.settings().current().history.retention_days,
            rows,
            newer: (offset > 0).then(|| link((offset - HISTORY_PAGE).max(0))),
            older: more.then(|| link(offset + HISTORY_PAGE)),
            deleted: query.deleted,
        },
    )
}

#[derive(Deserialize)]
struct DeleteHistoryForm {
    #[serde(default)]
    before: String,
}

async fn delete_history(
    State(state): State<AppState>,
    user: SignedIn,
    Form(form): Form<DeleteHistoryForm>,
) -> Response {
    let before = if form.before.trim().is_empty() {
        None
    } else {
        match parse_day(form.before.trim()) {
            Some(before) => Some(before),
            None => {
                return HttpError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_date",
                    "Enter a date like 2026-12-05",
                )
                .into_response();
            }
        }
    };
    match state.history().delete_own(user.user.user_id, before).await {
        Ok(deleted) => {
            let deleted = i64::try_from(deleted).unwrap_or(i64::MAX);
            Redirect::to(&format!("/account/history?deleted={deleted}")).into_response()
        }
        Err(err) => HttpError::from(err).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU32;

    use crate::config::Config;
    use crate::settings::Settings;
    use crate::web::tests::{
        QUOTE_PAYLOAD, assert_payload_is_inert, get_with, location, post_form, send, signed_in,
        signed_in_with,
    };

    async fn signed_in_with_one_attempt() -> (axum::Router, AppState, String) {
        let mut settings = Settings::default();
        settings.auth.sign_in_attempts_per_minute = NonZeroU32::new(1).unwrap();
        signed_in_with(Config::default(), settings).await
    }

    #[tokio::test]
    async fn pages_render_for_a_signed_in_user() {
        let (app, _, cookie) = signed_in(Config::default()).await;
        let me = Some(cookie.as_str());
        for page in [
            "/account",
            "/account/devices",
            "/account/sessions",
            "/account/preferences",
            "/account/history",
            "/account/listening",
            "/account/password",
        ] {
            let (status, _, html) = send(&app, get_with(page, me)).await;
            assert_eq!(status, StatusCode::OK, "{page}");
            assert!(html.contains("root"), "{page}");
        }
        let (status, _, _) = send(&app, get_with("/account", None)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
    }

    #[tokio::test]
    async fn a_password_change_keeps_this_browser_signed_in() {
        let (app, state, cookie) = signed_in(Config::default()).await;
        let me = Some(cookie.as_str());
        let other = state
            .auth()
            .start_web_sign_in(state.auth().list_users().await.unwrap()[0].id)
            .await
            .unwrap();
        let other = format!("claveso_web={other}");

        let body = "current_password=wrong&new_password=password2";
        let (status, _, html) = send(&app, post_form("/account/password", body, me)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(html.contains("does not match"), "{html}");

        let body = "current_password=password1&new_password=password2";
        let (status, headers, _) = send(&app, post_form("/account/password", body, me)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/account/password?changed=true");
        let (status, _, _) = send(&app, get_with("/account", me)).await;
        assert_eq!(status, StatusCode::OK, "this browser stays");
        let (status, _, _) = send(&app, get_with("/account", Some(&other))).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "other browsers are out");
    }

    #[tokio::test]
    async fn password_attempts_are_rate_limited() {
        let (app, state, cookie) = signed_in_with_one_attempt().await;
        let me = Some(cookie.as_str());
        let quota = state.settings().current().auth.sign_in_attempts_per_minute;
        let body = "current_password=wrong&new_password=short";
        for _ in 0..quota.get() {
            let (status, _, _) = send(&app, post_form("/account/password", body, me)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        }
        let right = "current_password=password1&new_password=password2";
        let (status, _, html) = send(&app, post_form("/account/password", right, me)).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(html.contains("Too many attempts"), "{html}");

        let rename = post_form("/account/username", "username=renamed", me);
        assert_eq!(send(&app, rename).await.0, StatusCode::SEE_OTHER);
        let mut elsewhere = post_form("/account/password", right, me);
        elsewhere
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([198, 51, 100, 7], 5000))));
        let (status, _, _) = send(&app, elsewhere).await;
        assert_eq!(
            status,
            StatusCode::TOO_MANY_REQUESTS,
            "neither another address nor another name resets the count"
        );
        state
            .auth()
            .web_sign_in("renamed", "password1")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn users_rename_themselves() {
        let (app, state, cookie) = signed_in(Config::default()).await;
        let me = Some(cookie.as_str());
        state
            .auth()
            .create_user("bob", "password", false)
            .await
            .unwrap();
        let rename = |body: &str| send(&app, post_form("/account/username", body, me));

        let (status, _, html) = rename("username=BOB").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(html.contains("is taken"), "{html}");
        assert!(html.contains(r#"value="BOB""#), "{html}");
        let (status, _, _) = rename("username=+").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        let (status, headers, _) = rename("username=+Ally+").await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/account");
        let (_, _, html) = send(&app, get_with("/account", me)).await;
        assert!(html.contains(r#"value="Ally""#), "{html}");
        state.auth().web_sign_in("ally", "password1").await.unwrap();

        let anonymous = post_form("/account/username", "username=eve", None);
        let (status, headers, _) = send(&app, anonymous).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert!(location(&headers).starts_with("/sign-in"));
    }

    #[tokio::test]
    async fn rename_attempts_are_rate_limited() {
        let (app, state, cookie) = signed_in_with_one_attempt().await;
        let me = Some(cookie.as_str());
        state
            .auth()
            .create_user("bob", "password", false)
            .await
            .unwrap();
        let rename = |body: &str| send(&app, post_form("/account/username", body, me));
        let quota = state.settings().current().auth.sign_in_attempts_per_minute;
        for _ in 0..quota.get() {
            let (status, _, _) = rename("username=bob").await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        }
        for body in ["username=bob", "username=free"] {
            let (status, _, html) = rename(body).await;
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
            assert!(html.contains("Too many attempts"), "{html}");
            assert!(!html.contains("is taken"), "{html}");
        }
    }

    #[tokio::test]
    async fn other_users_devices_and_sessions_are_out_of_reach() {
        let (app, state, cookie) = signed_in(Config::default()).await;
        let me = Some(cookie.as_str());
        let bob = state
            .auth()
            .create_user("bob", "password", false)
            .await
            .unwrap();
        let (token, device) = state
            .auth()
            .sign_in("bob", "password", "tablet")
            .await
            .unwrap();
        let browser = state.auth().start_web_sign_in(bob).await.unwrap();
        let session = state.auth().web_sign_ins(bob).await.unwrap()[0].id;
        let device = device.device_id;

        for (uri, body) in [
            (format!("/account/devices/{device}/rename"), "name=mine"),
            (format!("/account/devices/{device}/shared"), "shared=true"),
            (format!("/account/devices/{device}/revoke"), ""),
            (format!("/account/sessions/{session}/revoke"), ""),
        ] {
            let (status, _, _) = send(&app, post_form(&uri, body, me)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        }
        let devices = state.auth().devices(bob).await.unwrap();
        assert_eq!(
            (devices[0].name.as_str(), devices[0].shared),
            ("tablet", false)
        );
        assert!(state.auth().authenticate(&token).await.is_ok());
        assert!(
            state
                .auth()
                .authenticate_web_sign_in(&browser)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn history_can_be_deleted_all_or_before_a_day() {
        let (app, state, cookie) = signed_in(Config::default()).await;
        let me = Some(cookie.as_str());
        let root = state.auth().list_users().await.unwrap()[0].id;
        for (id, day) in [(1_i64, "2026-01-01"), (2, "2026-06-01")] {
            let started_at = parse_day(day).unwrap();
            sqlx::query(
                "INSERT INTO history_entries
                   (id, client_id, user_id, kind, started_at, listened_ms, created_at)
                 VALUES (?1, randomblob(16), ?2, 'play', ?3, 1000, ?3)",
            )
            .bind(id)
            .bind(root)
            .bind(started_at)
            .execute(state.db().pool())
            .await
            .unwrap();
        }

        let (_, headers, _) =
            send(&app, post_form("/account/history", "before=2026-03-01", me)).await;
        assert_eq!(location(&headers), "/account/history?deleted=1");
        let (_, _, html) = send(&app, get_with("/account/history", me)).await;
        assert!(html.contains("1 entry"), "{html}");

        let (status, _, _) = send(&app, post_form("/account/history", "before=soon", me)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (_, headers, _) = send(&app, post_form("/account/history", "before=", me)).await;
        assert_eq!(location(&headers), "/account/history?deleted=1");
        let (_, _, html) = send(&app, get_with("/account/history", me)).await;
        assert!(html.contains("No listening history yet"), "{html}");
    }

    #[tokio::test]
    async fn history_lists_the_newest_first_and_pages_by_offset() {
        let (app, state, cookie) = signed_in(Config::default()).await;
        let me = Some(cookie.as_str());
        let root = state.auth().list_users().await.unwrap()[0].id;
        for (id, day) in [(1_i64, "2026-01-01"), (2, "2026-06-01")] {
            let started_at = parse_day(day).unwrap();
            sqlx::query(
                "INSERT INTO history_entries
                   (id, client_id, user_id, kind, started_at, listened_ms, created_at)
                 VALUES (?1, randomblob(16), ?2, 'play', ?3, 1000, ?3)",
            )
            .bind(id)
            .bind(root)
            .bind(started_at)
            .execute(state.db().pool())
            .await
            .unwrap();
        }

        let (_, _, html) = send(&app, get_with("/account/history", me)).await;
        assert!(html.contains("2 entries"), "{html}");
        assert!(html.contains("2026-06-01 00:00"), "{html}");
        assert!(html.contains("2026-01-01 00:00"), "{html}");
        assert_eq!(html.matches("Track no longer in your library").count(), 2);

        let (_, _, html) = send(&app, get_with("/account/history?offset=1", me)).await;
        assert!(!html.contains("2026-06-01 00:00"), "{html}");
        assert!(html.contains("2026-01-01 00:00"), "{html}");
        assert_eq!(html.matches("Track no longer in your library").count(), 1);

        let older = parse_day("2025-01-01").unwrap();
        for id in 10..=58 {
            sqlx::query(
                "INSERT INTO history_entries
                   (id, client_id, user_id, kind, started_at, listened_ms, created_at)
                 VALUES (?1, randomblob(16), ?2, 'play', ?3, 1000, ?3)",
            )
            .bind(id)
            .bind(root)
            .bind(older + (id - 10) * 60_000)
            .execute(state.db().pool())
            .await
            .unwrap();
        }

        let (_, _, html) = send(&app, get_with("/account/history", me)).await;
        assert!(html.contains("51 entries"), "{html}");
        assert!(
            html.contains("href=\"/account/history?offset=50\""),
            "the older page is reachable: {html}"
        );
        let (_, _, html) = send(&app, get_with("/account/history?offset=50", me)).await;
        assert_eq!(html.matches("Track no longer in your library").count(), 1);
        assert!(!html.contains("2026-06-01 00:00"), "{html}");
        assert!(
            html.contains("href=\"/account/history?offset=0\""),
            "the newer page is reachable: {html}"
        );
    }

    #[test]
    fn listened_time_shows_hours_only_when_needed() {
        assert_eq!(heard(0), "0:00");
        assert_eq!(heard(59_000), "0:59");
        assert_eq!(heard(3_599_000), "59:59");
        assert_eq!(heard(3_600_000), "1:00:00");
        assert_eq!(heard(4_500_000), "1:15:00");
    }

    #[tokio::test]
    async fn the_preferences_form_needs_a_session() {
        let (app, _, _) = signed_in(Config::default()).await;
        let (status, headers, _) = send(
            &app,
            post_form("/account/preferences", "theme=terminal", None),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/sign-in?next=%2Faccount%2Fpreferences");
    }

    #[tokio::test]
    async fn a_hostile_device_name_stays_text_in_the_sign_out_confirmation() {
        let (app, state, cookie) = signed_in(Config::default()).await;
        state
            .auth()
            .sign_in("root", "password1", QUOTE_PAYLOAD)
            .await
            .unwrap();
        let (status, _, html) = send(&app, get_with("/account/devices", Some(&cookie))).await;
        assert_eq!(status, StatusCode::OK);
        assert_payload_is_inert(&html);
        assert!(html.contains("data-confirm=\"Sign x&#39;),alert"), "{html}");
    }

    #[tokio::test]
    async fn devices_and_sessions_can_be_managed_from_the_account() {
        let (app, state, cookie) = signed_in(Config::default()).await;
        let me = Some(cookie.as_str());
        let root = state.auth().list_users().await.unwrap()[0].id;
        let (_, device) = state
            .auth()
            .sign_in("root", "password1", "kitchen")
            .await
            .unwrap();
        let device_id = device.device_id;

        let (status, headers, _) = send(
            &app,
            post_form(
                &format!("/account/devices/{device_id}/rename"),
                "name=Living%20room",
                me,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/account/devices");
        assert_eq!(
            state.auth().devices(root).await.unwrap()[0].name,
            "Living room"
        );

        let (status, _, _) = send(
            &app,
            post_form(
                &format!("/account/devices/{device_id}/shared"),
                "shared=true",
                me,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert!(state.auth().devices(root).await.unwrap()[0].shared);

        let other = state.auth().start_web_sign_in(root).await.unwrap();
        let (status, headers, _) = send(&app, post_form("/account/sessions/others", "", me)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/account/sessions");
        let other_cookie = format!("claveso_web={other}");
        let (status, _, _) = send(&app, get_with("/account", Some(&other_cookie))).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "the other browser is out");
        let (status, _, _) = send(&app, get_with("/account", me)).await;
        assert_eq!(status, StatusCode::OK, "this browser stays");

        let last = state.auth().start_web_sign_in(root).await.unwrap();
        let last_id = state
            .auth()
            .authenticate_web_sign_in(&last)
            .await
            .unwrap()
            .sign_in_id;
        let (status, headers, _) = send(
            &app,
            post_form(&format!("/account/sessions/{last_id}/revoke"), "", me),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/account/sessions");
        assert!(state.auth().authenticate_web_sign_in(&last).await.is_err());

        let (status, _, _) = send(
            &app,
            post_form(&format!("/account/devices/{device_id}/revoke"), "", me),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(state.auth().devices(root).await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn the_listen_rule_form_overrides_and_inherits() {
        let (app, state, cookie) = signed_in(Config::default()).await;
        let me = Some(cookie.as_str());
        let body = "min_track_ms=0&percent=1&max_ms=0";
        let (status, headers, _) = send(&app, post_form("/account/listening", body, me)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), "/account/listening?saved=true");

        let user = state.auth().list_users().await.unwrap()[0].id;
        let found = state.listens().rule(user).await.unwrap();
        assert!(found.custom);
        assert_eq!(found.rule.percent, 1);

        let (status, _, _) = send(
            &app,
            post_form(
                "/account/listening",
                "inherit=true&min_track_ms=&percent=&max_ms=",
                me,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert!(!state.listens().rule(user).await.unwrap().custom);
    }

    #[tokio::test]
    async fn preferences_are_the_ones_the_shell_shows() {
        let (app, _, cookie) = signed_in(Config::default()).await;
        let me = Some(cookie.as_str());
        let (_, _, html) = send(&app, get_with("/account/preferences", me)).await;
        assert!(html.contains(r#"data-theme="terminal""#), "{html}");

        send(
            &app,
            post_form("/account/preferences", "theme=terminal-dark", me),
        )
        .await;
        let (_, _, html) = send(&app, get_with("/account/preferences", me)).await;
        assert!(html.contains(r#"data-theme="terminal-dark""#), "{html}");
    }
}
