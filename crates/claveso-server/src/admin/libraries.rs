use std::collections::HashMap;

use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::{AdminSession, capitalize, render};
use crate::auth::UserSummary;
use crate::http::error::HttpError;
use crate::library::{self, DirListing, Library, LibraryError, LibrarySummary};
use crate::state::AppState;

const USER_FIELD: &str = "user_";

#[derive(Template)]
#[template(path = "admin/libraries.html")]
struct LibrariesPage {
    libraries: Vec<LibrarySummary>,
    error: Option<String>,
    name: String,
    path: String,
    browser: Option<Browser>,
}

struct Browser {
    path: String,
    parent: Option<String>,
    /// `(name, full path)` pairs.
    subdirs: Vec<(String, String)>,
    truncated: bool,
    error: Option<String>,
}

impl Browser {
    async fn open(path: &str) -> Self {
        match library::list_subdirs(path).await {
            Ok(DirListing {
                path,
                parent,
                subdirs,
                truncated,
            }) => Self {
                subdirs: subdirs
                    .into_iter()
                    .map(|name| {
                        let full = std::path::Path::new(&path).join(&name);
                        (name, full.to_string_lossy().into_owned())
                    })
                    .collect(),
                path,
                parent,
                truncated,
                error: None,
            },
            Err(err) => Self {
                path: path.to_owned(),
                parent: None,
                subdirs: Vec::new(),
                truncated: false,
                error: Some(capitalize(&err.to_string())),
            },
        }
    }
}

/// Browsing round-trips the form through the URL, so typed values survive.
#[derive(Deserialize)]
pub(super) struct BrowseQuery {
    browse: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: String,
}

#[derive(Template)]
#[template(path = "admin/library.html")]
struct LibraryPage {
    library: Library,
    users: Vec<(UserSummary, bool)>,
}

#[derive(Deserialize)]
pub(super) struct CreateLibraryForm {
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: String,
}

pub(super) async fn list(
    State(state): State<AppState>,
    _: AdminSession,
    Query(query): Query<BrowseQuery>,
) -> Response {
    let browser = match query.browse.as_deref().map(str::trim) {
        Some("") if query.path.trim().is_empty() => Some(Browser::open("/").await),
        Some("") => Some(Browser::open(&query.path).await),
        Some(dir) => Some(Browser::open(dir).await),
        None => None,
    };
    list_page(
        &state,
        StatusCode::OK,
        None,
        query.name,
        query.path,
        browser,
    )
    .await
}

pub(super) async fn create(
    State(state): State<AppState>,
    _: AdminSession,
    Form(form): Form<CreateLibraryForm>,
) -> Response {
    match state.libraries().create(&form.name, &form.path).await {
        Ok(id) => Redirect::to(&format!("/admin/libraries/{id}")).into_response(),
        Err(err @ LibraryError::Database(_)) => HttpError::from(err).into_response(),
        Err(err) => {
            let status = match err {
                LibraryError::NameTaken(_) | LibraryError::Overlaps { .. } => StatusCode::CONFLICT,
                _ => StatusCode::UNPROCESSABLE_ENTITY,
            };
            let message = capitalize(&err.to_string());
            list_page(&state, status, Some(message), form.name, form.path, None).await
        }
    }
}

pub(super) async fn show(
    State(state): State<AppState>,
    _: AdminSession,
    Path(id): Path<String>,
) -> Response {
    let library = match state.libraries().get(&id).await {
        Ok(library) => library,
        Err(err) => return HttpError::from(err).into_response(),
    };
    let (users, granted) = match tokio::try_join!(
        async { state.auth().list_users().await.map_err(HttpError::from) },
        async {
            state
                .libraries()
                .granted_user_ids(&id)
                .await
                .map_err(HttpError::from)
        },
    ) {
        Ok(found) => found,
        Err(err) => return err.into_response(),
    };
    let users = users
        .into_iter()
        .map(|user| {
            let has_access = granted.contains(&user.id);
            (user, has_access)
        })
        .collect();
    render(StatusCode::OK, &LibraryPage { library, users })
}

pub(super) async fn set_access(
    State(state): State<AppState>,
    _: AdminSession,
    Path(id): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let user_ids: Vec<String> = form
        .keys()
        .filter_map(|key| key.strip_prefix(USER_FIELD))
        .map(ToOwned::to_owned)
        .collect();
    match state.libraries().set_access(&id, &user_ids).await {
        Ok(()) => Redirect::to(&format!("/admin/libraries/{id}")).into_response(),
        Err(err) => HttpError::from(err).into_response(),
    }
}

pub(super) async fn delete(
    State(state): State<AppState>,
    _: AdminSession,
    Path(id): Path<String>,
) -> Response {
    match state.libraries().delete(&id).await {
        Ok(()) => Redirect::to("/admin/libraries").into_response(),
        Err(err) => HttpError::from(err).into_response(),
    }
}

async fn list_page(
    state: &AppState,
    status: StatusCode,
    error: Option<String>,
    name: String,
    path: String,
    browser: Option<Browser>,
) -> Response {
    match state.libraries().list().await {
        Ok(libraries) => render(
            status,
            &LibrariesPage {
                libraries,
                error,
                name,
                path,
                browser,
            },
        ),
        Err(err) => HttpError::from(err).into_response(),
    }
}
