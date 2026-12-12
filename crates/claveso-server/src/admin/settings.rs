use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{AdminSignIn, Fields, Shell, format_utc, render};
use crate::http::error::HttpError;
use crate::settings::{AuditEntry, SettingChange, SettingKey, Settings, SettingsError};
use crate::state::AppState;

const HISTORY_PAGE: i64 = 50;

pub(super) const SECTIONS: [(&str, &str); 11] = [
    ("security", "Sign-in & security"),
    ("scanning", "Scanning"),
    ("tags", "Splitting tags"),
    ("connect", "Connect"),
    ("streaming", "Streaming"),
    ("listening", "Listens & scrobbling"),
    ("lyrics", "Lyrics"),
    ("analysis", "Audio analysis"),
    ("storage", "Storage"),
    ("backups", "Backups"),
    ("server", "Server"),
];

fn keys(section: &str) -> &'static [SettingKey] {
    match section {
        "security" => &[
            SettingKey::MinPasswordChars,
            SettingKey::SignInAttemptsPerMinute,
            SettingKey::WebSignInIdleMinutes,
            SettingKey::WebSignInMaxHours,
            SettingKey::DeviceTokenIdleDays,
        ],
        "scanning" => &[
            SettingKey::ScanIntervalMinutes,
            SettingKey::MaxMissingPercent,
            SettingKey::MissingTrackDays,
        ],
        "tags" => &[
            SettingKey::ArtistSeparators,
            SettingKey::RoleSeparators,
            SettingKey::GenreSeparators,
            SettingKey::SplitExceptions,
        ],
        "connect" => &[SettingKey::PresenceGraceSecs],
        "streaming" => &[
            SettingKey::MaxConcurrentTranscodes,
            SettingKey::MaxTranscodesPerUser,
        ],
        "listening" => &[
            SettingKey::ListenMinTrackMs,
            SettingKey::ListenPercent,
            SettingKey::ListenMaxMs,
        ],
        "lyrics" => &[SettingKey::LyricsMissTtlDays],
        "analysis" => &[SettingKey::AnalysisWorkers],
        "storage" => &[
            SettingKey::CoverCacheMaxMb,
            SettingKey::TranscodeCacheMaxMb,
            SettingKey::HistoryRetentionDays,
        ],
        "backups" => &[SettingKey::BackupIntervalHours, SettingKey::BackupKeep],
        _ => &[],
    }
}

fn known(section: &str) -> bool {
    !keys(section).is_empty()
}

pub(super) fn label(key: &str) -> Option<&'static str> {
    SettingKey::ALL
        .into_iter()
        .find(|known| known.as_str() == key)
        .map(|known| describe(known).0)
}

const fn describe(key: SettingKey) -> (&'static str, &'static str) {
    match key {
        SettingKey::MinPasswordChars => (
            "Minimum password length",
            "Applies to passwords set from now on.",
        ),
        SettingKey::SignInAttemptsPerMinute => (
            "Sign-in attempts per minute",
            "Per client address, counted separately for app sign-ins, web sign-ins, setup and password changes.",
        ),
        SettingKey::WebSignInIdleMinutes => (
            "Web idle timeout (minutes)",
            "Signs a browser out after this long without activity.",
        ),
        SettingKey::WebSignInMaxHours => (
            "Web sign-in lifetime (hours)",
            "Signs a browser out this long after signing in, even when active.",
        ),
        SettingKey::DeviceTokenIdleDays => (
            "Device sign-in expiry (days)",
            "Signs a device out after this long unused; 0 keeps it signed in.",
        ),
        SettingKey::ScanIntervalMinutes => (
            "Scan interval (minutes)",
            "Scans every library this often; 0 turns scheduled scans off.",
        ),
        SettingKey::MissingTrackDays => (
            "Purge missing tracks after (days)",
            "Deletes a file missing from the disk for longer than this, with its playlist and history links; 0 keeps it forever.",
        ),
        SettingKey::MaxMissingPercent => (
            "Stop a scan above missing (percent)",
            "A scan that would mark more of a library missing at once stops instead, which is how an unmounted folder looks; 100 turns the check off.",
        ),
        SettingKey::ArtistSeparators => (
            "Artist separators",
            "Splits an artist tag that holds several names, e.g. Daft Punk feat. Pharrell Williams.",
        ),
        SettingKey::RoleSeparators => (
            "Credit separators",
            "Splits composer, lyricist and other credit tags, e.g. Lennon/McCartney.",
        ),
        SettingKey::GenreSeparators => ("Genre separators", "Splits genre tags, e.g. Rock; Indie."),
        SettingKey::SplitExceptions => (
            "Never split",
            "Names kept whole even when they contain a separator, e.g. AC/DC. Applies to artists and credits.",
        ),
        SettingKey::CoverCacheMaxMb => (
            "Cover cache limit (MiB)",
            "The oldest cover thumbnails are removed above this size; 0 means no limit.",
        ),
        SettingKey::TranscodeCacheMaxMb => (
            "Transcode cache limit (MiB)",
            "The oldest transcodes are removed above this size; 0 means no limit.",
        ),
        SettingKey::HistoryRetentionDays => (
            "Listening history retention (days)",
            "Listening history older than this is deleted; 0 keeps it forever.",
        ),
        SettingKey::PresenceGraceSecs => (
            "Reconnect grace period (seconds)",
            "How long a device that loses its connection keeps its place in the session.",
        ),
        SettingKey::MaxConcurrentTranscodes => (
            "Simultaneous transcodes",
            "Encodes running at once, each at full speed into the cache; listeners hold no slot. Extra encodes wait for a free one.",
        ),
        SettingKey::MaxTranscodesPerUser => (
            "Transcodes per user",
            "Encodes one user can run at once, so a single client cannot take every slot.",
        ),
        SettingKey::AnalysisWorkers => (
            "Simultaneous analyses",
            "Tracks measured at once in the background; 0 turns analysis off.",
        ),
        SettingKey::ListenMinTrackMs => (
            "Shortest track (ms)",
            "Plays of shorter tracks never count as a listen; also the per-user default.",
        ),
        SettingKey::ListenPercent => (
            "Share heard (percent)",
            "How much of a track must be heard to count, unless its cap is lower.",
        ),
        SettingKey::ListenMaxMs => (
            "Cap (ms)",
            "The share above never asks for more than this; 0 means no cap.",
        ),
        SettingKey::LyricsMissTtlDays => (
            "Retry a miss after (days)",
            "How long a track with no remote lyrics waits before it is looked up again; 0 never retries.",
        ),
        SettingKey::BackupIntervalHours => (
            "Automatic backups (hours)",
            "Writes a database backup this often; 0 turns scheduled backups off.",
        ),
        SettingKey::BackupKeep => (
            "Backups to keep",
            "Older backups are removed above this count.",
        ),
    }
}

const fn minimum(key: SettingKey) -> u32 {
    match key {
        SettingKey::MinPasswordChars
        | SettingKey::SignInAttemptsPerMinute
        | SettingKey::WebSignInIdleMinutes
        | SettingKey::WebSignInMaxHours
        | SettingKey::MaxConcurrentTranscodes
        | SettingKey::MaxTranscodesPerUser
        | SettingKey::MaxMissingPercent
        | SettingKey::ListenPercent
        | SettingKey::BackupKeep => 1,
        _ => 0,
    }
}

const fn is_list(key: SettingKey) -> bool {
    matches!(
        key,
        SettingKey::ArtistSeparators
            | SettingKey::RoleSeparators
            | SettingKey::GenreSeparators
            | SettingKey::SplitExceptions
    )
}

pub(super) struct SectionLink {
    pub id: &'static str,
    pub label: &'static str,
    pub active: bool,
}

fn links(active: &str) -> Vec<SectionLink> {
    SECTIONS
        .iter()
        .map(|(id, label)| SectionLink {
            id,
            label,
            active: *id == active,
        })
        .collect()
}

#[derive(Template)]
#[template(path = "admin/settings/section.html")]
struct SettingsPage {
    shell: Shell,
    sections: Vec<SectionLink>,
    active: &'static str,
    title: &'static str,
    numbers: Vec<NumberField>,
    lists: Vec<ListField>,
    saved: bool,
    started: bool,
    busy: bool,
    error: Option<String>,
    /// JSON for Alpine: list entries, defaults, samples and tag examples.
    data_json: String,
    tags_total: i64,
    samples: Vec<String>,
    /// `(when, who)` of the newest change in this section.
    last_change: Option<(String, String)>,
    backups: Option<BackupsCard>,
}

struct BackupsCard {
    dir: String,
    /// `(name, size, when)` newest first.
    rows: Vec<(String, String, String)>,
    error: Option<String>,
}

struct NumberField {
    key: &'static str,
    label: &'static str,
    help: &'static str,
    min: u32,
    value: String,
    default: String,
}

struct ListField {
    key: &'static str,
    label: &'static str,
    help: &'static str,
}

#[derive(Template)]
#[template(path = "admin/settings/server.html")]
struct ServerPage {
    shell: Shell,
    sections: Vec<SectionLink>,
    start_notes: Vec<(&'static str, String)>,
    warnings: Vec<&'static str>,
    rows: Vec<(&'static str, String)>,
}

#[derive(Template)]
#[template(path = "admin/settings/history.html")]
struct HistoryPage {
    shell: Shell,
    /// `(id, label)` when filtered to one section.
    section: Option<(&'static str, &'static str)>,
    entries: Vec<(String, Option<&'static str>, AuditEntry)>,
    newer: Option<String>,
    older: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct PageQuery {
    #[serde(default)]
    saved: bool,
    #[serde(default)]
    started: bool,
    #[serde(default)]
    busy: bool,
    #[serde(default)]
    offset: i64,
    section: Option<String>,
}

fn entries(form: &Fields, key: &str) -> Vec<String> {
    form.all(key)
        .filter(|value| !value.trim().is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.as_str().map(ToOwned::to_owned))
        .collect()
}

/// `submitted` keeps what the admin typed when the save was rejected.
fn settings_page(
    shell: Shell,
    active: &'static str,
    current: &Settings,
    submitted: Option<&Fields>,
    samples: Vec<String>,
    tags_total: i64,
) -> SettingsPage {
    let defaults = Settings::default();
    let mut lists_data = serde_json::Map::new();
    let mut numbers_data = serde_json::Map::new();
    let mut numbers = Vec::new();
    let mut lists = Vec::new();
    for &key in keys(active) {
        let (label, help) = describe(key);
        let value = key.read(current);
        let default = key.read(&defaults);
        if is_list(key) {
            let entries =
                submitted.map_or_else(|| strings(&value), |form| entries(form, key.as_str()));
            lists_data.insert(
                key.as_str().to_owned(),
                json!({ "entries": entries, "defaults": default }),
            );
            lists.push(ListField {
                key: key.as_str(),
                label,
                help,
            });
        } else {
            let typed = submitted
                .and_then(|form| form.first(key.as_str()))
                .map_or_else(|| value.to_string(), ToOwned::to_owned);
            numbers_data.insert(key.as_str().to_owned(), json!(typed));
            numbers.push(NumberField {
                key: key.as_str(),
                label,
                help,
                min: minimum(key),
                value: typed,
                default: default.to_string(),
            });
        }
    }
    SettingsPage {
        shell,
        sections: links(active),
        active,
        title: SECTIONS
            .iter()
            .find(|(id, _)| *id == active)
            .map_or("Settings", |(_, label)| *label),
        numbers,
        lists,
        saved: false,
        started: false,
        busy: false,
        error: None,
        data_json: json!({ "lists": lists_data, "numbers": numbers_data, "samples": samples })
            .to_string(),
        tags_total,
        samples,
        last_change: None,
        backups: None,
    }
}

// Two full scans of tracks, so only the section that shows them pays.
async fn tag_samples(state: &AppState, section: &str) -> Result<(Vec<String>, i64), HttpError> {
    if section != "tags" {
        return Ok((Vec::new(), 0));
    }
    state
        .catalog()
        .artist_tag_samples(8)
        .await
        .map_err(|err| HttpError::internal(&err))
}

pub(super) async fn index() -> Response {
    Redirect::to("/admin/settings/security").into_response()
}

pub(super) async fn page(
    State(state): State<AppState>,
    admin: AdminSignIn,
    Path(section): Path<String>,
    Query(query): Query<PageQuery>,
) -> Response {
    match section.as_str() {
        "history" => return history_page(&state, &admin, &query).await,
        "server" => return server_page(State(state), admin).await,
        _ if known(&section) => {}
        _ => return HttpError::not_found("No such setting").into_response(),
    }
    let active = SECTIONS
        .iter()
        .find(|(id, _)| *id == section)
        .map_or("security", |(id, _)| *id);
    let (samples, tags_total) = match tag_samples(&state, active).await {
        Ok(samples) => samples,
        Err(err) => return err.into_response(),
    };
    let last_change = match state.settings().history(Some(keys(active)), 0, 1).await {
        Ok((entries, _)) => entries.into_iter().next().map(|entry| {
            (
                super::now::ago(entry.at, crate::db::now_ms()),
                entry
                    .username
                    .unwrap_or_else(|| "a deleted user".to_owned()),
            )
        }),
        Err(err) => return HttpError::internal(&err).into_response(),
    };
    let mut page = settings_page(
        Shell::admin(&admin, "settings"),
        active,
        &state.settings().current(),
        None,
        samples,
        tags_total,
    );
    page.saved = query.saved;
    page.started = query.started;
    page.busy = query.busy;
    page.last_change = last_change;
    if active == "backups" {
        page.backups = Some(backup_card(&state).await);
    }
    render(StatusCode::OK, &page)
}

async fn backup_card(state: &AppState) -> BackupsCard {
    let dir = state.backup().dir().display().to_string();
    match state.backup().list().await {
        Ok(backups) => BackupsCard {
            dir,
            rows: backups
                .into_iter()
                .map(|backup| {
                    (
                        backup.name(),
                        super::server::megabytes(backup.bytes),
                        format_utc(backup.modified),
                    )
                })
                .collect(),
            error: None,
        },
        Err(err) => BackupsCard {
            dir,
            rows: Vec::new(),
            error: Some(err.to_string()),
        },
    }
}

pub(super) async fn backup_now(State(state): State<AppState>, _: AdminSignIn) -> Response {
    let target = if state.backup().start() {
        "/admin/settings/backups?started=true"
    } else {
        "/admin/settings/backups?busy=true"
    };
    Redirect::to(target).into_response()
}

/// Every value of this section as submitted; `update` stores only what differs.
fn changes(active: &str, form: &Fields) -> Result<Vec<SettingChange>, (SettingKey, String)> {
    keys(active)
        .iter()
        .copied()
        .map(|key| {
            let value = if is_list(key) {
                Value::from(entries(form, key.as_str()))
            } else {
                form.first(key.as_str())
                    .unwrap_or_default()
                    .trim()
                    .parse::<u64>()
                    .map(Value::from)
                    .map_err(|_| (key, "must be a whole number".to_owned()))?
            };
            Ok((key, Some(value)))
        })
        .collect()
}

pub(super) async fn save(
    State(state): State<AppState>,
    admin: AdminSignIn,
    Path(section): Path<String>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    if !known(&section) {
        return HttpError::not_found("No such setting").into_response();
    }
    let active = SECTIONS
        .iter()
        .find(|(id, _)| *id == section)
        .map_or("security", |(id, _)| *id);
    let form = Fields(fields);
    let current = state.settings().current();
    let rejected = match changes(active, &form) {
        Ok(changes) => match state.settings().update(admin.user.user_id, &changes).await {
            Ok(_) => {
                return Redirect::to(&format!("/admin/settings/{active}?saved=true"))
                    .into_response();
            }
            Err(SettingsError::Invalid { key, reason }) => Ok((key, reason)),
            Err(err) => Err(HttpError::internal(&err)),
        },
        Err(rejected) => Ok(rejected),
    };
    match rejected {
        Ok((key, reason)) => {
            let (samples, tags_total) = match tag_samples(&state, active).await {
                Ok(samples) => samples,
                Err(err) => return err.into_response(),
            };
            let mut page = settings_page(
                Shell::admin(&admin, "settings"),
                active,
                &current,
                Some(&form),
                samples,
                tags_total,
            );
            page.error = Some(format!("{}: {reason}", describe(key).0));
            render(StatusCode::UNPROCESSABLE_ENTITY, &page)
        }
        Err(err) => err.into_response(),
    }
}

async fn history_page(state: &AppState, admin: &AdminSignIn, query: &PageQuery) -> Response {
    let section = query
        .section
        .as_deref()
        .and_then(|id| SECTIONS.iter().copied().find(|(known, _)| *known == id))
        .filter(|(id, _)| known(id));
    let offset = query.offset.max(0);
    let next = offset.saturating_add(HISTORY_PAGE);
    let page_link = |offset: i64| match section {
        Some((id, _)) => format!("?section={id}&offset={offset}"),
        None => format!("?offset={offset}"),
    };
    match state
        .settings()
        .history(section.map(|(id, _)| keys(id)), offset, HISTORY_PAGE)
        .await
    {
        Ok((entries, total)) => render(
            StatusCode::OK,
            &HistoryPage {
                shell: Shell::admin(admin, "settings"),
                section,
                entries: entries
                    .into_iter()
                    .map(|entry| (format_utc(entry.at), label(&entry.key), entry))
                    .collect(),
                newer: (offset > 0).then(|| page_link((offset - HISTORY_PAGE).max(0))),
                older: (next < total).then(|| page_link(next)),
            },
        ),
        Err(err) => HttpError::internal(&err).into_response(),
    }
}

async fn server_page(State(state): State<AppState>, admin: AdminSignIn) -> Response {
    match super::server::view(&state).await {
        Ok(view) => render(
            StatusCode::OK,
            &ServerPage {
                shell: Shell::admin(&admin, "settings"),
                sections: links("server"),
                start_notes: view.start_notes,
                warnings: view.warnings,
                rows: view.rows,
            },
        ),
        Err(err) => err.into_response(),
    }
}
