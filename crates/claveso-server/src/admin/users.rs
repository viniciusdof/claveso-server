use super::{AdminSession, capitalize, render};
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
        AuthError::EmptyUsername | AuthError::PasswordTooShort(_) => {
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
