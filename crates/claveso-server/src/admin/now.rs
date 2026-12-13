use std::collections::HashMap;

use askama::Template;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::{AdminSignIn, Shell, render};
use crate::catalog::{AlbumCard, TrackCard};
use crate::http::error::HttpError;
use crate::state::AppState;
use crate::web::i18n::I18n;

/// Shown under the wordmark; the base layout reads it too.
#[must_use]
pub(crate) fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[derive(Template)]
#[template(path = "admin/now/index.html")]
struct NowPage {
    shell: Shell,
    i18n: I18n,
    tracks: i64,
    albums: i64,
    libraries: usize,
    users: usize,
    recent: Vec<AlbumCard>,
    listening: Vec<ListeningView>,
    needs: Vec<Need>,
    lately: Vec<Activity>,
}

#[derive(Template)]
#[template(path = "admin/now/listening.html")]
struct ListeningFragment {
    i18n: I18n,
    listening: Vec<ListeningView>,
}

#[derive(Template)]
#[template(path = "admin/layout/sidebar_status.html")]
struct StatusFragment {
    i18n: I18n,
    scan: Option<ScanProgress>,
    needs: usize,
    version: &'static str,
}

pub(super) struct ScanProgress {
    library: String,
    percent: i64,
}

pub(super) struct ListeningView {
    user: String,
    guests: String,
    device: String,
    title: String,
    artists: String,
    album: Option<String>,
    cover: Option<i64>,
    elapsed_ms: u64,
    duration_ms: u64,
    playing: bool,
}

impl ListeningView {
    #[must_use]
    pub(super) fn percent(&self) -> i64 {
        if self.duration_ms == 0 {
            return 0;
        }
        i64::try_from(self.elapsed_ms * 100 / self.duration_ms)
            .unwrap_or(100)
            .min(100)
    }

    #[must_use]
    pub(super) fn elapsed(&self) -> String {
        clock(self.elapsed_ms)
    }

    #[must_use]
    pub(super) fn duration(&self) -> String {
        clock(self.duration_ms)
    }
}

fn clock(ms: u64) -> String {
    let secs = ms / 1000;
    format!("{}:{:02}", secs / 60, secs % 60)
}

pub(super) struct Need {
    pub count: Option<i64>,
    pub text: String,
    pub action: String,
    pub href: String,
}

pub(super) struct Activity {
    pub at: i64,
    pub at_text: String,
    pub text: String,
}

pub(super) async fn needs(state: &AppState, i18n: I18n) -> Result<Vec<Need>, HttpError> {
    let libraries = state.libraries().list().await.map_err(HttpError::from)?;
    let mut needs = Vec::new();
    if libraries.is_empty() {
        needs.push(Need {
            count: None,
            text: i18n.t("admin.now.no_libraries").into(),
            action: i18n.t("admin.now.add_one").into(),
            href: "/admin/welcome/folder".to_owned(),
        });
    }
    let counts = state
        .catalog()
        .problem_counts()
        .await
        .map_err(|err| HttpError::internal(&err))?;
    for library in &libraries {
        let Some(problems) = counts.get(&library.id) else {
            continue;
        };
        for (count, text) in [
            (problems.coverless, i18n.t("admin.now.coverless")),
            (problems.unreadable, i18n.t("admin.now.unreadable")),
            (problems.missing, i18n.t("admin.now.missing")),
        ] {
            if count > 0 {
                needs.push(Need {
                    count: Some(count),
                    text: text.arg("library", &library.name).into(),
                    action: i18n.t("admin.now.open").into(),
                    href: format!("/admin/libraries/{}", library.id),
                });
            }
        }
    }
    for warning in super::server::warnings(state, i18n) {
        needs.push(Need {
            count: None,
            text: warning,
            action: i18n.t("admin.now.review").into(),
            href: "/admin/settings/server".to_owned(),
        });
    }
    Ok(needs)
}

fn scan_progress(state: &AppState, names: &HashMap<i64, String>) -> Option<ScanProgress> {
    let running = state.scanner().running();
    let (done, total) = running
        .iter()
        .fold((0_i64, 0_i64), |(done, total), (_, status)| {
            if let crate::catalog::ScanStatus::Running { report, .. } = status {
                let found = i64::try_from(report.found).unwrap_or(i64::MAX);
                let pending = i64::try_from(report.pending).unwrap_or(i64::MAX);
                (done + found, total + found + pending)
            } else {
                (done, total)
            }
        });
    let (id, _) = running.first()?;
    let percent = if total > 0 {
        (done * 100 / total).min(100)
    } else {
        0
    };
    Some(ScanProgress {
        library: names.get(id).cloned().unwrap_or_default(),
        percent,
    })
}

pub(super) async fn page(State(state): State<AppState>, admin: AdminSignIn) -> Response {
    let libraries = match state.libraries().list().await {
        Ok(libraries) => libraries,
        Err(err) => return HttpError::from(err).into_response(),
    };
    // First run: nothing to show before there are libraries.
    if libraries.is_empty() {
        return axum::response::Redirect::to("/admin/welcome/folder").into_response();
    }
    let found = tokio::try_join!(
        async {
            state
                .catalog()
                .totals()
                .await
                .map_err(|err| HttpError::internal(&err))
        },
        async {
            state
                .catalog()
                .recent_albums(None, 12)
                .await
                .map_err(|err| HttpError::internal(&err))
        },
        async { state.auth().list_users().await.map_err(HttpError::from) },
        listening(&state),
        needs(&state, admin.i18n),
        lately(&state, admin.i18n),
    );
    let (totals, recent, users, listening, needs, lately) = match found {
        Ok(found) => found,
        Err(err) => return err.into_response(),
    };
    render(
        StatusCode::OK,
        &NowPage {
            shell: Shell::admin(&admin, "dashboard"),
            i18n: admin.i18n,
            tracks: totals.tracks,
            albums: totals.albums,
            libraries: libraries.len(),
            users: users.len(),
            recent,
            listening,
            needs,
            lately,
        },
    )
}

async fn listening(state: &AppState) -> Result<Vec<ListeningView>, HttpError> {
    let sessions = state.connect().listening();
    if sessions.is_empty() {
        return Ok(Vec::new());
    }
    let names: HashMap<i64, String> = state
        .auth()
        .list_users()
        .await
        .map_err(HttpError::from)?
        .into_iter()
        .map(|user| (user.id, user.username))
        .collect();
    let ids: Vec<i64> = sessions.iter().map(|session| session.track_id).collect();
    let cards = state
        .catalog()
        .track_cards(&ids)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    let now = crate::db::now_ms();
    Ok(sessions
        .into_iter()
        .filter_map(|session| {
            let track: &TrackCard = cards.get(&session.track_id)?;
            let elapsed_ms = session.playback.position_at(now).unwrap_or(0);
            let playing = matches!(session.playback, claveso_protocol::Playback::Playing { .. });
            Some(ListeningView {
                user: names.get(&session.user_id).cloned().unwrap_or_default(),
                guests: session.guests.join(", "),
                device: session.device.unwrap_or_default(),
                title: track.title.clone(),
                artists: track.artists.clone(),
                album: track.album_title.clone(),
                cover: track.has_cover.then_some(track.album_id).flatten(),
                elapsed_ms,
                duration_ms: u64::try_from(track.duration_ms).unwrap_or(0),
                playing,
            })
        })
        .collect())
}

async fn lately(state: &AppState, i18n: I18n) -> Result<Vec<Activity>, HttpError> {
    let mut items: Vec<Activity> = Vec::new();
    let (audit, _) = state
        .settings()
        .history(None, 0, 5)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    for entry in audit {
        items.push(Activity {
            at: entry.at,
            at_text: String::new(),
            text: i18n
                .t("admin.now.setting_changed")
                .arg(
                    "setting",
                    super::settings::label(i18n, &entry.key).unwrap_or_else(|| entry.key.clone()),
                )
                .into(),
        });
    }
    for device in state
        .auth()
        .recent_devices(5)
        .await
        .map_err(HttpError::from)?
    {
        items.push(Activity {
            at: device.created_at,
            at_text: String::new(),
            text: i18n
                .t("admin.now.device_signed_in")
                .arg("user", device.username)
                .arg("device", device.name)
                .into(),
        });
    }
    for user in state.auth().list_users().await.map_err(HttpError::from)? {
        items.push(Activity {
            at: user.created_at,
            at_text: String::new(),
            text: i18n.t("admin.now.joined").arg("user", user.username).into(),
        });
    }
    for library in state.libraries().list().await.map_err(HttpError::from)? {
        if let Some(crate::catalog::ScanStatus::Finished {
            report,
            finished_at,
            ..
        }) = state.scanner().status(library.id)
        {
            let changes: Vec<String> = [
                (report.added, i18n.count("admin.scan.added", report.added)),
                (
                    report.missing,
                    i18n.count("admin.scan.missing", report.missing),
                ),
                (
                    report.failed,
                    i18n.count("admin.scan.unreadable", report.failed),
                ),
            ]
            .into_iter()
            .filter(|(count, _)| *count > 0)
            .map(|(_, text)| text.into())
            .collect();
            let summary = if changes.is_empty() {
                i18n.t("admin.scan.nothing_changed").into()
            } else {
                changes.join(", ")
            };
            items.push(Activity {
                at: finished_at,
                at_text: String::new(),
                text: i18n
                    .t("admin.now.scan_of")
                    .arg("library", library.name)
                    .arg("summary", summary)
                    .into(),
            });
        }
    }
    items.sort_by_key(|item| std::cmp::Reverse(item.at));
    items.truncate(8);
    let now = crate::db::now_ms();
    for item in &mut items {
        item.at_text = ago(i18n, item.at, now);
    }
    Ok(items)
}

#[must_use]
pub(super) fn ago(i18n: I18n, at: i64, now: i64) -> String {
    let minutes = (now.saturating_sub(at) / 60_000).max(0);
    match minutes {
        0 => i18n.t("admin.ago.just_now"),
        1..=59 => i18n.t("admin.ago.minutes").arg("count", minutes),
        60..=1_439 => i18n.t("admin.ago.hours").arg("count", minutes / 60),
        1_440..=2_879 => i18n.t("admin.ago.yesterday"),
        _ => i18n.t("admin.ago.days").arg("count", minutes / 1_440),
    }
    .into()
}

pub(super) async fn listening_fragment(
    State(state): State<AppState>,
    admin: AdminSignIn,
) -> Response {
    match listening(&state).await {
        Ok(listening) => render(
            StatusCode::OK,
            &ListeningFragment {
                i18n: admin.i18n,
                listening,
            },
        ),
        Err(err) => err.into_response(),
    }
}

pub(super) async fn status(State(state): State<AppState>, admin: AdminSignIn) -> Response {
    let names: HashMap<i64, String> = match state.libraries().list().await {
        Ok(libraries) => libraries
            .into_iter()
            .map(|library| (library.id, library.name))
            .collect(),
        Err(err) => return HttpError::from(err).into_response(),
    };
    let needs = match needs(&state, admin.i18n).await {
        Ok(needs) => needs.len(),
        Err(err) => return err.into_response(),
    };
    render(
        StatusCode::OK,
        &StatusFragment {
            i18n: admin.i18n,
            scan: scan_progress(&state, &names),
            needs,
            version: version(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ago_reads_naturally() {
        let now = 10 * 86_400_000;
        let english = I18n::new("en");
        assert_eq!(ago(english, now, now), "just now");
        assert_eq!(ago(english, now - 5 * 60_000, now), "5 min ago");
        assert_eq!(ago(english, now - 3 * 3_600_000, now), "3 h ago");
        assert_eq!(ago(english, now - 30 * 3_600_000, now), "yesterday");
        assert_eq!(ago(english, now - 5 * 86_400_000, now), "5 days ago");
        let portuguese = I18n::new("pt-BR");
        assert_eq!(ago(portuguese, now - 5 * 60_000, now), "há 5 min");
        assert_eq!(ago(portuguese, now - 30 * 3_600_000, now), "ontem");
    }
}
