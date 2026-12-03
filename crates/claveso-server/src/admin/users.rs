use super::{AdminSession, capitalize, format_utc, render};
use crate::auth::{AuthError, UserSummary};
use crate::http::error::HttpError;
use crate::state::AppState;
use askama::Template;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

#[derive(Template)]
#[template(path = "admin/users.html")]
struct UsersPage {
    me: i64,
    users: Vec<UserSummary>,
    error: Option<String>,
    new_username: String,
    min_password_chars: usize,
}

#[derive(Template)]
#[template(path = "admin/user.html")]
struct UserPage {
    user: UserSummary,
    me: bool,
    /// `(id, name, created, last seen)`.
    devices: Vec<(i64, String, String, String)>,
    /// `(id, started, expires)`.
    sessions: Vec<(i64, String, String)>,
    libraries: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct CreateUserForm {
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    is_admin: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct PasswordForm {
    #[serde(default)]
    password: String,
}

#[derive(Deserialize)]
pub(super) struct RoleForm {
    is_admin: bool,
}

pub(super) async fn list(State(state): State<AppState>, session: AdminSession) -> Response {
    page(&state, &session, StatusCode::OK, None, String::new()).await
}

pub(super) async fn create(
    State(state): State<AppState>,
    session: AdminSession,
    Form(form): Form<CreateUserForm>,
) -> Response {
    let result = state
        .auth()
        .create_user(&form.username, &form.password, form.is_admin.is_some())
        .await;
    match result {
        Ok(_) => Redirect::to("/admin/users").into_response(),
        Err(err) => failed(&state, &session, err, form.username).await,
    }
}

pub(super) async fn delete(
    State(state): State<AppState>,
    session: AdminSession,
    Path(user_id): Path<i64>,
) -> Response {
    match state
        .auth()
        .delete_user(session.user.user_id, user_id)
        .await
    {
        Ok(()) => Redirect::to("/admin/users").into_response(),
        Err(err) => failed(&state, &session, err, String::new()).await,
    }
}

pub(super) async fn set_role(
    State(state): State<AppState>,
    session: AdminSession,
    Path(user_id): Path<i64>,
    Form(form): Form<RoleForm>,
) -> Response {
    match state
        .auth()
        .set_admin(session.user.user_id, user_id, form.is_admin)
        .await
    {
        Ok(()) => Redirect::to("/admin/users").into_response(),
        Err(err) => failed(&state, &session, err, String::new()).await,
    }
}

pub(super) async fn set_password(
    State(state): State<AppState>,
    session: AdminSession,
    Path(user_id): Path<i64>,
    Form(form): Form<PasswordForm>,
) -> Response {
    match state
        .auth()
        .set_password(user_id, &form.password, None)
        .await
    {
        Ok(()) if user_id == session.user.user_id => Redirect::to("/admin/login").into_response(),
        Ok(()) => Redirect::to("/admin/users").into_response(),
        Err(err) => failed(&state, &session, err, String::new()).await,
    }
}

async fn failed(
    state: &AppState,
    session: &AdminSession,
    err: AuthError,
    new_username: String,
) -> Response {
    let status = match err {
        AuthError::InvalidUsername | AuthError::PasswordTooShort(_) => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        AuthError::UsernameTaken(_) | AuthError::CannotChangeSelf | AuthError::LastAdmin => {
            StatusCode::CONFLICT
        }
        AuthError::UserNotFound => StatusCode::NOT_FOUND,
        err => return HttpError::from(err).into_response(),
    };
    let message = capitalize(&err.to_string());
    page(state, session, status, Some(message), new_username).await
}

async fn page(
    state: &AppState,
    session: &AdminSession,
    status: StatusCode,
    error: Option<String>,
    new_username: String,
) -> Response {
    match state.auth().list_users().await {
        Ok(users) => render(
            status,
            &UsersPage {
                me: session.user.user_id,
                users,
                error,
                new_username,
                min_password_chars: state.auth().min_password_chars(),
            },
        ),
        Err(err) => HttpError::from(err).into_response(),
    }
}

pub(super) async fn show(
    State(state): State<AppState>,
    session: AdminSession,
    Path(user_id): Path<i64>,
) -> Response {
    let auth = state.auth();
    let found = tokio::try_join!(
        async { auth.list_users().await.map_err(HttpError::from) },
        async { auth.devices(user_id).await.map_err(HttpError::from) },
        async { auth.admin_sessions(user_id).await.map_err(HttpError::from) },
        async {
            state
                .libraries()
                .accessible(user_id)
                .await
                .map_err(HttpError::from)
        },
    );
    let (users, devices, sessions, libraries) = match found {
        Ok(found) => found,
        Err(err) => return err.into_response(),
    };
    let Some(user) = users.into_iter().find(|user| user.id == user_id) else {
        return HttpError::not_found("User not found").into_response();
    };
    render(
        StatusCode::OK,
        &UserPage {
            me: user.id == session.user.user_id,
            user,
            devices: devices
                .into_iter()
                .map(|device| {
                    (
                        device.id,
                        device.name,
                        format_utc(device.created_at),
                        device
                            .last_seen_at
                            .map_or_else(|| "never".to_owned(), format_utc),
                    )
                })
                .collect(),
            sessions: sessions
                .into_iter()
                .map(|admin| {
                    (
                        admin.id,
                        format_utc(admin.created_at),
                        format_utc(admin.expires_at),
                    )
                })
                .collect(),
            libraries: libraries.into_iter().map(|library| library.name).collect(),
        },
    )
}

pub(super) async fn revoke_device(
    State(state): State<AppState>,
    _: AdminSession,
    Path((user_id, device_id)): Path<(i64, i64)>,
) -> Response {
    match state.auth().revoke_device(user_id, device_id).await {
        Ok(true) => Redirect::to(&format!("/admin/users/{user_id}")).into_response(),
        Ok(false) => HttpError::not_found("Device not found").into_response(),
        Err(err) => HttpError::from(err).into_response(),
    }
}

pub(super) async fn end_session(
    State(state): State<AppState>,
    _: AdminSession,
    Path((user_id, session_id)): Path<(i64, i64)>,
) -> Response {
    match state
        .auth()
        .end_admin_session_by_id(user_id, session_id)
        .await
    {
        Ok(true) => Redirect::to(&format!("/admin/users/{user_id}")).into_response(),
        Ok(false) => HttpError::not_found("Session not found").into_response(),
        Err(err) => HttpError::from(err).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::tests::{get_with, location, post_form, send, signed_in};
    use crate::config::Config;

    #[tokio::test]
    async fn the_detail_page_lists_and_revokes_devices() {
        let (app, state, session) = signed_in(Config::default()).await;
        let alice = state
            .auth()
            .create_user("alice", "password", false)
            .await
            .unwrap();
        let (token, phone) = state
            .auth()
            .login("alice", "password", "Pixel 9")
            .await
            .unwrap();
        let library = state.libraries().create("Music", "/").await.unwrap();
        state
            .libraries()
            .set_access(library, &[alice])
            .await
            .unwrap();

        let page = format!("/admin/users/{alice}");
        let (status, _, html) = send(&app, get_with(&page, Some(&session))).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            html.contains("Pixel 9") && html.contains("<li>Music</li>"),
            "{html}"
        );
        assert!(!html.contains("Admin sessions"), "not an admin");

        let revoke = format!("{page}/devices/{}/revoke", phone.device_id);
        let (status, headers, _) = send(&app, post_form(&revoke, "", Some(&session))).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location(&headers), page);
        assert!(state.auth().authenticate(&token).await.is_err());
        let (status, _, _) = send(&app, post_form(&revoke, "", Some(&session))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _, _) = send(&app, get_with("/admin/users/1", Some(&session))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn ending_an_admin_session_signs_it_out() {
        let (app, state, session) = signed_in(Config::default()).await;
        let me = state.auth().list_users().await.unwrap()[0].id;
        let (other, _) = state.auth().admin_login("root", "password1").await.unwrap();
        let sessions = state.auth().admin_sessions(me).await.unwrap();
        assert_eq!(sessions.len(), 2);

        let (_, _, html) = send(
            &app,
            get_with(&format!("/admin/users/{me}"), Some(&session)),
        )
        .await;
        assert!(html.contains("Admin sessions") && html.contains("(you)"));

        for summary in sessions {
            let end = format!("/admin/users/{me}/sessions/{}/revoke", summary.id);
            send(&app, post_form(&end, "", Some(&session))).await;
        }
        assert!(
            state
                .auth()
                .authenticate_admin_session(&other)
                .await
                .is_err()
        );
        let (_, headers, _) = send(&app, get_with("/admin", Some(&session))).await;
        assert_eq!(location(&headers), "/admin/login");
    }
}
