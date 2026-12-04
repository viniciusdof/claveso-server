use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::libraries::{ScanView, scan_view};
use super::{AdminSession, Fields, Shell, capitalize, render};
use crate::auth::AuthError;
use crate::http::error::HttpError;
use crate::library::LibraryError;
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
#[template(path = "admin/welcome/people.html")]
struct PeoplePage {
    shell: Shell,
    libraries: Vec<(i64, String, i64)>,
    min_password_chars: usize,
    created: Option<String>,
    error: Option<String>,
    steps: Vec<(&'static str, &'static str, bool)>,
}

const STEPS: [(&str, &str); 4] = [
    ("1", "Your account"),
    ("2", "Music folder"),
    ("3", "First scan"),
    ("4", "People"),
];

fn steps(current: usize) -> Vec<(&'static str, &'static str, bool)> {
    STEPS
        .iter()
        .enumerate()
        .map(|(index, (number, label))| (*number, *label, index + 1 == current))
        .collect()
}

#[derive(Deserialize)]
pub(super) struct NewLibraryForm {
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: String,
}

pub(super) async fn start(State(state): State<AppState>, _: AdminSession) -> Response {
    match state.libraries().list().await {
        Ok(libraries) if libraries.is_empty() => {
            Redirect::to("/admin/welcome/folder").into_response()
        }
        Ok(_) => Redirect::to("/admin").into_response(),
        Err(err) => HttpError::from(err).into_response(),
    }
}

pub(super) async fn folder(_: State<AppState>, _: AdminSession) -> Response {
    folder_page(StatusCode::OK, None, String::new())
}

pub(super) async fn add_folder(
    State(state): State<AppState>,
    _: AdminSession,
    Form(form): Form<NewLibraryForm>,
) -> Response {
    match state.libraries().create(&form.name, &form.path).await {
        Ok(id) => {
            let _started = state.scanner().start(id);
            Redirect::to(&format!("/admin/welcome/scan/{id}")).into_response()
        }
        Err(err @ LibraryError::Database(_)) => HttpError::from(err).into_response(),
        Err(err) => {
            let status = match err {
                LibraryError::NameTaken(_) | LibraryError::Overlaps { .. } => StatusCode::CONFLICT,
                _ => StatusCode::UNPROCESSABLE_ENTITY,
            };
            let message = capitalize(&err.to_string());
            folder_page(status, Some(message), form.name)
        }
    }
}

pub(super) async fn scan(
    State(state): State<AppState>,
    _: AdminSession,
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
pub(super) struct PeopleQuery {
    created: Option<i64>,
}

pub(super) async fn people(
    State(state): State<AppState>,
    _: AdminSession,
    Query(query): Query<PeopleQuery>,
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
    people_page(&state, StatusCode::OK, created, None).await
}

pub(super) async fn add_person(
    State(state): State<AppState>,
    _: AdminSession,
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
                format!("/admin/welcome/people?created={user}")
            };
            super::users::grant_then(&state, user, &form.ids("library"), &next).await
        }
        Err(
            err @ (AuthError::InvalidUsername
            | AuthError::PasswordTooShort(_)
            | AuthError::UsernameTaken(_)),
        ) => {
            let message = capitalize(&err.to_string());
            people_page(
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

async fn people_page(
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
        &PeoplePage {
            shell: Shell::bare(),
            libraries,
            min_password_chars: state.auth().min_password_chars(),
            created,
            error,
            steps: steps(4),
        },
    )
}
