use super::{AdminSignIn, Shell, capitalize, render};
use crate::catalog::{CoverlessAlbum, LibraryStats, ScanReport, ScanStatus, ScanTrigger};
use crate::http::error::HttpError;
use crate::library::{self, DirListing, Library, LibraryError, LibrarySummary};
use crate::state::AppState;
use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

const PROBLEMS_SHOWN: i64 = 24;

#[derive(Template)]
#[template(path = "admin/libraries/index.html")]
struct LibrariesPage {
    shell: Shell,
    libraries: Vec<LibraryRow>,
    error: Option<String>,
}

struct LibraryRow {
    library: LibrarySummary,
    albums: i64,
    tracks: i64,
    covers: Vec<i64>,
    coverless: i64,
    unreadable: i64,
    missing: i64,
    scanning: bool,
}

#[derive(Template)]
#[template(path = "admin/libraries/new.html")]
struct NewLibraryPage {
    shell: Shell,
    error: Option<String>,
    name: String,
    path: String,
}

#[derive(Template)]
#[template(path = "admin/libraries/show.html")]
struct LibraryPage {
    shell: Shell,
    library: Library,
    scan: ScanView,
    coverless: Vec<CoverlessAlbum>,
    coverless_more: i64,
    unreadable: Vec<(String, String)>,
    unreadable_more: i64,
    missing: Vec<String>,
    missing_more: i64,
    users: Vec<(String, String, i64, bool)>,
}

#[derive(Template)]
#[template(path = "admin/libraries/scan_status.html")]
struct ScanStatusPartial {
    library_id: i64,
    scan: ScanView,
}

#[derive(Clone)]
pub(super) struct ScanView {
    pub running: bool,
    pub failed: bool,
    pub stopped: bool,
    pub percent: i64,
    pub status: String,
    pub summary: String,
}

impl ScanView {
    fn new(counts: LibraryStats, latest: Option<ScanStatus>, max_missing_percent: u32) -> Self {
        let stopped = matches!(latest, Some(ScanStatus::Stopped { .. }));
        let (running, failed, percent, status, summary) = match latest {
            None => (false, false, 0, "Not scanned yet".to_owned(), String::new()),
            Some(ScanStatus::Running { report, .. }) => {
                let total = report.found + report.pending;
                let percent = report
                    .found
                    .checked_mul(100)
                    .and_then(|scaled| scaled.checked_div(total))
                    .map_or(0, |percent| i64::try_from(percent).unwrap_or(100).min(100));
                (
                    true,
                    false,
                    percent,
                    format!("Scanning, {} of {total} files read", report.found),
                    "You can leave this page; it keeps going.".to_owned(),
                )
            }
            Some(ScanStatus::Finished {
                report,
                duration_ms,
                ..
            }) => (
                false,
                false,
                100,
                "Last scan finished".to_owned(),
                finished_summary(&report, duration_ms),
            ),
            Some(ScanStatus::Failed { error, .. }) => (
                false,
                true,
                0,
                "Last scan failed".to_owned(),
                format!("{error}."),
            ),
            Some(ScanStatus::Stopped {
                missing, present, ..
            }) => (
                false,
                false,
                0,
                "Last scan stopped".to_owned(),
                format!(
                    "{missing} of {present} files would have gone missing, more than the {max_missing_percent}% a scan may mark at once. Files it found are already added; scan anyway to finish."
                ),
            ),
        };
        let summary = if counts.missing > 0 {
            format!("{summary} {} files are missing.", counts.missing)
        } else {
            summary
        };
        Self {
            running,
            failed,
            stopped,
            percent,
            status,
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
    format!("{changes} in {took}.")
}

pub(super) async fn scan_view(state: &AppState, library_id: i64) -> Result<ScanView, HttpError> {
    let counts = state
        .catalog()
        .library_stats(library_id)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    let max_missing_percent = state.settings().current().scan.max_missing_percent;
    Ok(ScanView::new(
        counts,
        state.scanner().status(library_id),
        max_missing_percent,
    ))
}

#[derive(Deserialize)]
pub(super) struct BrowseQuery {
    path: String,
}

#[derive(Template)]
#[template(path = "admin/libraries/browse.html")]
struct BrowseFragment {
    browser: Browser,
    max_listed_dirs: usize,
}

struct Browser {
    path: String,
    parent: Option<String>,
    /// `(name, full path, has audio)`.
    subdirs: Vec<(String, String, Option<bool>)>,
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
            }) => {
                let paths: Vec<std::path::PathBuf> = subdirs
                    .iter()
                    .map(|name| std::path::Path::new(&path).join(name))
                    .collect();
                let audio = library::probe_audio(paths.clone()).await;
                Self {
                    subdirs: subdirs
                        .into_iter()
                        .zip(audio)
                        .map(|(name, has_audio)| {
                            let full = std::path::Path::new(&path).join(&name);
                            (name, full.to_string_lossy().into_owned(), has_audio)
                        })
                        .collect(),
                    path,
                    parent,
                    truncated,
                    error: None,
                }
            }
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

#[derive(Deserialize, Default)]
pub(super) struct LibraryForm {
    #[serde(default)]
    pub(super) name: String,
    #[serde(default)]
    pub(super) path: String,
}

pub(super) async fn list(State(state): State<AppState>, admin: AdminSignIn) -> Response {
    list_page(&state, &admin, StatusCode::OK, None).await
}

pub(super) async fn new(_: State<AppState>, admin: AdminSignIn) -> Response {
    new_page(&admin, StatusCode::OK, None, &LibraryForm::default())
}

pub(super) async fn browse(_: AdminSignIn, Query(query): Query<BrowseQuery>) -> Response {
    render(
        StatusCode::OK,
        &BrowseFragment {
            browser: Browser::open(&query.path).await,
            max_listed_dirs: library::MAX_LISTED_DIRS,
        },
    )
}

/// Adds the library for the admin to listen to and starts its first scan; `form_page` shows a rejected form again.
pub(super) async fn add(
    state: &AppState,
    admin: &AdminSignIn,
    form: &LibraryForm,
    created: impl FnOnce(i64) -> Response,
    form_page: impl FnOnce(StatusCode, String) -> Response,
) -> Response {
    let result = state
        .libraries()
        .create(&form.name, &form.path, Some(admin.user.user_id))
        .await;
    match result {
        Ok(id) => {
            let _started = state.scanner().start(id, false);
            created(id)
        }
        Err(err @ LibraryError::Database(_)) => HttpError::from(err).into_response(),
        Err(err) => {
            let status = match err {
                LibraryError::NameTaken(_) | LibraryError::Overlaps { .. } => StatusCode::CONFLICT,
                _ => StatusCode::UNPROCESSABLE_ENTITY,
            };
            form_page(status, capitalize(&err.to_string()))
        }
    }
}

pub(super) async fn create(
    State(state): State<AppState>,
    admin: AdminSignIn,
    Form(form): Form<LibraryForm>,
) -> Response {
    let created = |id| Redirect::to(&format!("/admin/libraries/{id}")).into_response();
    let rejected = |status, message| new_page(&admin, status, Some(message), &form);
    add(&state, &admin, &form, created, rejected).await
}

pub(super) async fn show(
    State(state): State<AppState>,
    admin: AdminSignIn,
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
    let problem_counts = &problems;
    let users = users
        .into_iter()
        .map(|user| {
            let initial = user
                .username
                .chars()
                .next()
                .map_or_else(String::new, |first| first.to_uppercase().to_string());
            (
                initial,
                user.username.clone(),
                user.id,
                granted.contains(&user.id),
            )
        })
        .collect();
    render(
        StatusCode::OK,
        &LibraryPage {
            shell: Shell::admin(&admin, "libraries"),
            library,
            scan,
            coverless: problem_counts.coverless.items.clone(),
            coverless_more: problem_counts.coverless.more(),
            unreadable: problem_counts.unreadable.items.clone(),
            unreadable_more: problem_counts.unreadable.more(),
            missing: problem_counts.missing.items.clone(),
            missing_more: problem_counts.missing.more(),
            users,
        },
    )
}

pub(super) async fn scan_status(
    State(state): State<AppState>,
    _: AdminSignIn,
    Path(id): Path<i64>,
) -> Response {
    match scan_view(&state, id).await {
        Ok(scan) => render(
            StatusCode::OK,
            &ScanStatusPartial {
                library_id: id,
                scan,
            },
        ),
        Err(err) => err.into_response(),
    }
}

#[derive(Deserialize)]
pub(super) struct ScanForm {
    #[serde(default)]
    force: bool,
}

pub(super) async fn start_scan(
    State(state): State<AppState>,
    _: AdminSignIn,
    Path(id): Path<i64>,
    Query(form): Query<ScanForm>,
) -> Response {
    if let Err(err) = state.libraries().get(id).await {
        return HttpError::from(err).into_response();
    }
    let _started = state.scanner().start(id, form.force);
    match scan_view(&state, id).await {
        Ok(scan) => render(
            StatusCode::OK,
            &ScanStatusPartial {
                library_id: id,
                scan,
            },
        ),
        Err(err) => err.into_response(),
    }
}

pub(super) async fn scan_all(State(state): State<AppState>, _: AdminSignIn) -> Response {
    state.scanner().scan_all(ScanTrigger::Manual).await;
    StatusCode::NO_CONTENT.into_response()
}

pub(super) async fn delete(
    State(state): State<AppState>,
    _: AdminSignIn,
    Path(id): Path<i64>,
) -> Response {
    match state.libraries().delete(id).await {
        Ok(()) => {
            crate::catalog::prune_and_record(state.db(), state.metrics(), None).await;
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
    admin: &AdminSignIn,
    status: StatusCode,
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
        async {
            state
                .catalog()
                .library_covers(4)
                .await
                .map_err(|err| HttpError::internal(&err))
        },
        async {
            state
                .catalog()
                .problem_counts()
                .await
                .map_err(|err| HttpError::internal(&err))
        },
    );
    let (libraries, totals, covers, problems) = match found {
        Ok(found) => found,
        Err(err) => return err.into_response(),
    };
    let rows = libraries
        .iter()
        .map(|library| {
            let total = totals.get(&library.id).copied().unwrap_or_default();
            let counts = problems.get(&library.id).copied().unwrap_or_default();
            LibraryRow {
                library: library.clone(),
                albums: total.albums,
                tracks: total.tracks,
                covers: covers.get(&library.id).cloned().unwrap_or_default(),
                coverless: counts.coverless,
                unreadable: counts.unreadable,
                missing: counts.missing,
                scanning: matches!(
                    state.scanner().status(library.id),
                    Some(ScanStatus::Running { .. })
                ),
            }
        })
        .collect();
    render(
        status,
        &LibrariesPage {
            shell: Shell::admin(admin, "libraries"),
            libraries: rows,
            error,
        },
    )
}

fn new_page(
    admin: &AdminSignIn,
    status: StatusCode,
    error: Option<String>,
    form: &LibraryForm,
) -> Response {
    render(
        status,
        &NewLibraryPage {
            shell: Shell::admin(admin, "libraries"),
            error,
            name: form.name.clone(),
            path: form.path.clone(),
        },
    )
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
            "10 added, 1 missing in 24 ms."
        );
        let quiet = ScanReport {
            unchanged: 200,
            ..ScanReport::default()
        };
        assert_eq!(finished_summary(&quiet, 2_350), "nothing changed in 2.3 s.");
    }
}
