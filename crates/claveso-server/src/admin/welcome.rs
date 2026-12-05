use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::libraries::{LibraryForm, ScanView, add, scan_view};
use super::{AdminSignIn, Fields, Shell, capitalize, render};
use crate::auth::AuthError;
use crate::http::error::HttpError;
use crate::state::AppState;

#[derive(Template)]
#[template(path = "admin/welcome/folder.html")]
struct FolderPage {
    shell: Shell,
    error: Option<String>,
    name: String,
    path_json: String,
    steps: Vec<(&'static str, &'static str, bool)>,
}

#[derive(Template)]
#[template(path = "admin/welcome/scan.html")]
struct ScanPage {
    shell: Shell,
    library_id: i64,
    library_name: String,
    scan: ScanView,
    steps: Vec<(&'static str, &'static str, bool)>,
}

#[derive(Template)]
#[template(path = "admin/welcome/users.html")]
struct UsersPage {
    shell: Shell,
    libraries: Vec<(i64, String, i64)>,
    min_password_chars: usize,
    created: Option<String>,
    error: Option<String>,
    steps: Vec<(&'static str, &'static str, bool)>,
}

const STEPS: [(&str, &str); 4] = [
    ("1", "Admin"),
    ("2", "Music folder"),
    ("3", "First scan"),
    ("4", "Users"),
];

fn steps(current: usize) -> Vec<(&'static str, &'static str, bool)> {
    STEPS
        .iter()
        .enumerate()
        .map(|(index, (number, label))| (*number, *label, index + 1 == current))
        .collect()
}

pub(super) async fn start(State(state): State<AppState>, _: AdminSignIn) -> Response {
    match state.libraries().list().await {
        Ok(libraries) if libraries.is_empty() => {
            Redirect::to("/admin/welcome/folder").into_response()
        }
        Ok(_) => Redirect::to("/admin").into_response(),
        Err(err) => HttpError::from(err).into_response(),
    }
}

pub(super) async fn folder(_: State<AppState>, _: AdminSignIn) -> Response {
    folder_page(StatusCode::OK, None, String::new())
}

pub(super) async fn add_folder(
    State(state): State<AppState>,
    admin: AdminSignIn,
    Form(form): Form<LibraryForm>,
) -> Response {
    let created = |id| Redirect::to(&format!("/admin/welcome/scan/{id}")).into_response();
    let rejected = |status, message| folder_page(status, Some(message), form.name.clone());
    add(&state, &admin, &form, created, rejected).await
}

pub(super) async fn scan(
    State(state): State<AppState>,
    _: AdminSignIn,
    Path(id): Path<i64>,
) -> Response {
    let library = match state.libraries().get(id).await {
        Ok(library) => library,
        Err(err) => return HttpError::from(err).into_response(),
    };
    match scan_view(&state, id).await {
        Ok(scan) => render(
            StatusCode::OK,
            &ScanPage {
                shell: Shell::bare(),
                library_id: id,
                library_name: library.name,
                scan,
                steps: steps(3),
            },
        ),
        Err(err) => err.into_response(),
    }
}

#[derive(Deserialize)]
pub(super) struct UsersQuery {
    created: Option<i64>,
}

pub(super) async fn users(
    State(state): State<AppState>,
    _: AdminSignIn,
    Query(query): Query<UsersQuery>,
) -> Response {
    let created = match query.created {
        Some(id) => match state.auth().list_users().await {
            Ok(users) => users
                .into_iter()
                .find(|user| user.id == id)
                .map(|user| user.username),
            Err(err) => return HttpError::from(err).into_response(),
        },
        None => None,
    };
    users_page(&state, StatusCode::OK, created, None).await
}

pub(super) async fn add_user(
    State(state): State<AppState>,
    _: AdminSignIn,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    let form = Fields(pairs);
    let username = form.first("username").unwrap_or_default();
    let password = form.first("password").unwrap_or_default();
    match state.auth().create_user(username, password, false).await {
        Ok(user) => {
            let next = if form.first("finish").is_some() {
                "/admin".to_owned()
            } else {
                format!("/admin/welcome/users?created={user}")
            };
            super::users::grant_then(&state, user, &form.ids("library"), &next).await
        }
        Err(
            err @ (AuthError::InvalidUsername
            | AuthError::PasswordTooShort(_)
            | AuthError::UsernameTaken(_)),
        ) => {
            let message = capitalize(&err.to_string());
            users_page(
                &state,
                StatusCode::UNPROCESSABLE_ENTITY,
                None,
                Some(message),
            )
            .await
        }
        Err(err) => HttpError::from(err).into_response(),
    }
}

fn folder_page(status: StatusCode, error: Option<String>, name: String) -> Response {
    render(
        status,
        &FolderPage {
            shell: Shell::bare(),
            error,
            name,
            path_json: serde_json::Value::from("").to_string(),
            steps: steps(2),
        },
    )
}

async fn users_page(
    state: &AppState,
    status: StatusCode,
    created: Option<String>,
    error: Option<String>,
) -> Response {
    let found = tokio::try_join!(
        async { state.libraries().list().await.map_err(HttpError::from) },
        async {
            state
                .catalog()
                .library_totals()
                .await
                .map_err(|err| HttpError::internal(&err))
        },
    );
    let (libraries, totals) = match found {
        Ok(found) => found,
        Err(err) => return err.into_response(),
    };
    let libraries = libraries
        .into_iter()
        .map(|library| {
            let albums = totals.get(&library.id).map_or(0, |total| total.albums);
            (library.id, library.name, albums)
        })
        .collect();
    render(
        status,
        &UsersPage {
            shell: Shell::bare(),
            libraries,
            min_password_chars: state.auth().min_password_chars(),
            created,
            error,
            steps: steps(4),
        },
    )
}
