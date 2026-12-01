use std::collections::HashMap;

use super::{AdminSession, capitalize, render};
use crate::auth::UserSummary;
use crate::catalog::{LibraryProblems, LibraryStats, ScanReport, ScanStatus};
use crate::http::error::HttpError;
use crate::library::{self, DirListing, Library, LibraryError, LibrarySummary};
use crate::state::AppState;
use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

const USER_FIELD: &str = "user_";

const PROBLEMS_SHOWN: i64 = 100;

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
    scan: ScanView,
    problems: LibraryProblems,
}

#[derive(Template)]
#[template(path = "admin/scan_status.html")]
struct ScanStatusPartial {
    scan: ScanView,
}

struct ScanView {
    library_id: i64,
    running: bool,
    failed: bool,
    stats: String,
    summary: String,
}

impl ScanView {
    fn new(library_id: i64, counts: LibraryStats, latest: Option<ScanStatus>) -> Self {
        let missing = if counts.missing > 0 {
            format!(" · {} missing files", counts.missing)
        } else {
            String::new()
        };
        let stats = format!(
            "{} tracks · {} albums{missing}",
            counts.tracks, counts.albums
        );
        let (running, failed, summary) = match latest {
            None => (false, false, "Not scanned yet.".to_owned()),
            Some(ScanStatus::Running { report, .. }) if report.found == 0 => {
                (true, false, "Scanning: looking for files…".to_owned())
            }
            Some(ScanStatus::Running { report, .. }) => (
                true,
                false,
                format!(
                    "Scanning: {} files found, {} left to read…",
                    report.found, report.pending
                ),
            ),
            Some(ScanStatus::Finished {
                report,
                duration_ms,
                ..
            }) => (false, false, finished_summary(&report, duration_ms)),
            Some(ScanStatus::Failed { error, .. }) => {
                (false, true, format!("Last scan failed: {error}."))
            }
        };
        Self {
            library_id,
            running,
            failed,
            stats,
            summary,
        }
    }
}

fn finished_summary(report: &ScanReport, duration_ms: i64) -> String {
    let changes: Vec<String> = [
        (report.added, "added"),
        (report.updated, "updated"),
        (report.moved, "moved"),
        (report.restored, "restored"),
        (report.missing, "missing"),
        (report.failed, "unreadable"),
        (report.unreadable_dirs, "folders skipped"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, label)| format!("{count} {label}"))
    .collect();
    let changes = if changes.is_empty() {
        "nothing changed".to_owned()
    } else {
        changes.join(", ")
    };
    let took = if duration_ms < 1000 {
        format!("{duration_ms} ms")
    } else {
        format!("{}.{} s", duration_ms / 1000, duration_ms % 1000 / 100)
    };
    format!("Last scan: {changes}, in {took}.")
}

async fn scan_view(state: &AppState, library_id: i64) -> Result<ScanView, HttpError> {
    let counts = state
        .catalog()
        .library_stats(library_id)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    Ok(ScanView::new(
        library_id,
        counts,
        state.scanner().status(library_id),
    ))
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
        Ok(id) => {
            let _started = state.scanner().start(id);
            Redirect::to(&format!("/admin/libraries/{id}")).into_response()
        }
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
    Path(id): Path<i64>,
) -> Response {
    let library = match state.libraries().get(id).await {
        Ok(library) => library,
        Err(err) => return HttpError::from(err).into_response(),
    };
    let (users, granted, scan, problems) = match tokio::try_join!(
        async { state.auth().list_users().await.map_err(HttpError::from) },
        async {
            state
                .libraries()
                .granted_user_ids(id)
                .await
                .map_err(HttpError::from)
        },
        scan_view(&state, id),
        async {
            state
                .catalog()
                .library_problems(id, PROBLEMS_SHOWN)
                .await
                .map_err(|err| HttpError::internal(&err))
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
    render(
        StatusCode::OK,
        &LibraryPage {
            library,
            users,
            scan,
            problems,
        },
    )
}

pub(super) async fn scan_status(
    State(state): State<AppState>,
    _: AdminSession,
    Path(id): Path<i64>,
) -> Response {
    match scan_view(&state, id).await {
        Ok(scan) => render(StatusCode::OK, &ScanStatusPartial { scan }),
        Err(err) => err.into_response(),
    }
}

/// HTMX gets the status fragment back; a plain form post gets the page.
pub(super) async fn start_scan(
    State(state): State<AppState>,
    _: AdminSession,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Response {
    if let Err(err) = state.libraries().get(id).await {
        return HttpError::from(err).into_response();
    }
    let _started = state.scanner().start(id);
    if !headers.contains_key("hx-request") {
        return Redirect::to(&format!("/admin/libraries/{id}")).into_response();
    }
    match scan_view(&state, id).await {
        Ok(scan) => render(StatusCode::OK, &ScanStatusPartial { scan }),
        Err(err) => err.into_response(),
    }
}

pub(super) async fn set_access(
    State(state): State<AppState>,
    _: AdminSession,
    Path(id): Path<i64>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let user_ids: Vec<i64> = form
        .keys()
        .filter_map(|key| key.strip_prefix(USER_FIELD)?.parse().ok())
        .collect();
    match state.libraries().set_access(id, &user_ids).await {
        Ok(()) => Redirect::to(&format!("/admin/libraries/{id}")).into_response(),
        Err(err) => HttpError::from(err).into_response(),
    }
}

pub(super) async fn delete(
    State(state): State<AppState>,
    _: AdminSession,
    Path(id): Path<i64>,
) -> Response {
    match state.libraries().delete(id).await {
        Ok(()) => {
            if let Err(err) = state.artwork().remove_orphans().await {
                tracing::warn!(error = %err, "cannot remove cached covers");
            }
            Redirect::to("/admin/libraries").into_response()
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_summary_lists_only_changes() {
        let report = ScanReport {
            added: 10,
            missing: 1,
            unchanged: 200,
            ..ScanReport::default()
        };
        assert_eq!(
            finished_summary(&report, 24),
            "Last scan: 10 added, 1 missing, in 24 ms."
        );
        let quiet = ScanReport {
            unchanged: 200,
            ..ScanReport::default()
        };
        assert_eq!(
            finished_summary(&quiet, 2_350),
            "Last scan: nothing changed, in 2.3 s."
        );
    }
}
