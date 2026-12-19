use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{AdminSignIn, Fields, Shell, format_utc, render};
use crate::http::error::HttpError;
use crate::settings::{
    AuditEntry, PROFILES_KEY, SettingChange, SettingKey, Settings, SettingsError,
};
use crate::state::AppState;
use crate::streaming::profile::{
    Codec, MAX_PROFILE_BITRATE_KBPS, MIN_PROFILE_BITRATE_KBPS, Profile,
};
use crate::web::i18n::I18n;

const HISTORY_PAGE: i64 = 50;

pub(super) const SECTIONS: [(&str, &str); 12] = [
    ("security", "admin.settings.sections.security"),
    ("scanning", "admin.settings.sections.scanning"),
    ("tags", "admin.settings.sections.tags"),
    ("connect", "admin.settings.sections.connect"),
    ("streaming", "admin.settings.sections.streaming"),
    ("profiles", "admin.settings.sections.profiles"),
    ("listening", "admin.settings.sections.listening"),
    ("lyrics", "admin.settings.sections.lyrics"),
    ("analysis", "admin.settings.sections.analysis"),
    ("storage", "admin.settings.sections.storage"),
    ("backups", "admin.settings.sections.backups"),
    ("server", "admin.settings.sections.server"),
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
            SettingKey::WatchDebounceMs,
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
    section == "profiles" || !keys(section).is_empty()
}

pub(super) fn label(i18n: I18n, key: &str) -> Option<String> {
    if key == PROFILES_KEY {
        return Some(i18n.t("admin.settings.profiles.history_label").into());
    }
    SettingKey::ALL
        .into_iter()
        .find(|known| known.as_str() == key)
        .map(|known| i18n.t(&label_key(known)).into())
}

const fn describe(key: SettingKey) -> &'static str {
    match key {
        SettingKey::MinPasswordChars => "admin.settings.fields.min_password_chars",
        SettingKey::SignInAttemptsPerMinute => "admin.settings.fields.sign_in_attempts_per_minute",
        SettingKey::WebSignInIdleMinutes => "admin.settings.fields.web_sign_in_idle_minutes",
        SettingKey::WebSignInMaxHours => "admin.settings.fields.web_sign_in_max_hours",
        SettingKey::DeviceTokenIdleDays => "admin.settings.fields.device_token_idle_days",
        SettingKey::ScanIntervalMinutes => "admin.settings.fields.scan_interval_minutes",
        SettingKey::MissingTrackDays => "admin.settings.fields.missing_track_days",
        SettingKey::MaxMissingPercent => "admin.settings.fields.max_missing_percent",
        SettingKey::WatchDebounceMs => "admin.settings.fields.watch_debounce_ms",
        SettingKey::ArtistSeparators => "admin.settings.fields.artist_separators",
        SettingKey::RoleSeparators => "admin.settings.fields.role_separators",
        SettingKey::GenreSeparators => "admin.settings.fields.genre_separators",
        SettingKey::SplitExceptions => "admin.settings.fields.split_exceptions",
        SettingKey::CoverCacheMaxMb => "admin.settings.fields.cover_cache_max_mb",
        SettingKey::TranscodeCacheMaxMb => "admin.settings.fields.transcode_cache_max_mb",
        SettingKey::HistoryRetentionDays => "admin.settings.fields.history_retention_days",
        SettingKey::PresenceGraceSecs => "admin.settings.fields.presence_grace_secs",
        SettingKey::MaxConcurrentTranscodes => "admin.settings.fields.max_concurrent_transcodes",
        SettingKey::MaxTranscodesPerUser => "admin.settings.fields.max_transcodes_per_user",
        SettingKey::AnalysisWorkers => "admin.settings.fields.analysis_workers",
        SettingKey::ListenMinTrackMs => "admin.settings.fields.listen_min_track_ms",
        SettingKey::ListenPercent => "admin.settings.fields.listen_percent",
        SettingKey::ListenMaxMs => "admin.settings.fields.listen_max_ms",
        SettingKey::LyricsMissTtlDays => "admin.settings.fields.lyrics_miss_ttl_days",
        SettingKey::BackupIntervalHours => "admin.settings.fields.backup_interval_hours",
        SettingKey::BackupKeep => "admin.settings.fields.backup_keep",
    }
}

fn label_key(key: SettingKey) -> String {
    format!("{}.label", describe(key))
}

fn help_key(key: SettingKey) -> String {
    format!("{}.help", describe(key))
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
    i18n: I18n,
    sections: Vec<SectionLink>,
    active: &'static str,
    title: String,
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
    label: String,
    help: String,
    min: u32,
    value: String,
    default: String,
}

struct ListField {
    key: &'static str,
    label: String,
    help: String,
}

struct ProfileRow {
    id: String,
    codec: String,
    container: String,
    bitrate_kbps: u32,
}

struct CodecChoice {
    value: &'static str,
    selected: bool,
}

#[derive(Template)]
#[template(path = "admin/settings/profiles.html")]
struct ProfilesPage {
    shell: Shell,
    i18n: I18n,
    sections: Vec<SectionLink>,
    profiles: Vec<ProfileRow>,
    codecs: Vec<CodecChoice>,
    id: String,
    bitrate_kbps: String,
    min_bitrate: u32,
    max_bitrate: u32,
    saved: bool,
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "admin/settings/server.html")]
struct ServerPage {
    shell: Shell,
    i18n: I18n,
    sections: Vec<SectionLink>,
    start_notes: Vec<(String, String)>,
    warnings: Vec<String>,
    rows: Vec<(String, String)>,
}

#[derive(Template)]
#[template(path = "admin/settings/history.html")]
struct HistoryPage {
    shell: Shell,
    i18n: I18n,
    /// `(id, label)` when filtered to one section.
    section: Option<(&'static str, &'static str)>,
    entries: Vec<(String, Option<String>, AuditEntry)>,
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
    i18n: I18n,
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
        let label = i18n.t(&label_key(key)).into();
        let help = i18n.t(&help_key(key)).into();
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
        i18n,
        sections: links(active),
        active,
        title: SECTIONS
            .iter()
            .find(|(id, _)| *id == active)
            .map_or_else(|| i18n.t("nav.settings"), |(_, label)| i18n.t(label))
            .into(),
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
                super::now::ago(admin.i18n, entry.at, crate::db::now_ms()),
                entry
                    .username
                    .unwrap_or_else(|| admin.i18n.t("admin.settings.a_deleted_user").into()),
            )
        }),
        Err(err) => return HttpError::internal(&err).into_response(),
    };
    let mut page = settings_page(
        Shell::admin(&admin, "settings"),
        admin.i18n,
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
        page.backups = Some(backup_card(&state, admin.i18n).await);
    }
    render(StatusCode::OK, &page)
}

async fn backup_card(state: &AppState, i18n: I18n) -> BackupsCard {
    let dir = state.backup().dir().display().to_string();
    match state.backup().list().await {
        Ok(backups) => BackupsCard {
            dir,
            rows: backups
                .into_iter()
                .map(|backup| {
                    (
                        backup.name(),
                        super::server::megabytes(i18n, backup.bytes),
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

fn profiles_view(
    state: &AppState,
    admin: &AdminSignIn,
    saved: bool,
    error: Option<String>,
    id: String,
    codec: &str,
    bitrate_kbps: String,
) -> ProfilesPage {
    let profiles = state.settings().current().streaming.profiles.clone();
    ProfilesPage {
        shell: Shell::admin(admin, "settings"),
        i18n: admin.i18n,
        sections: links("profiles"),
        profiles: profiles
            .iter()
            .map(|profile| ProfileRow {
                id: profile.id.clone(),
                codec: profile.codec.as_str().to_owned(),
                container: profile.container().to_owned(),
                bitrate_kbps: profile.bitrate_kbps,
            })
            .collect(),
        codecs: Codec::ALL
            .into_iter()
            .map(|choice| CodecChoice {
                value: choice.as_str(),
                selected: choice.as_str() == codec,
            })
            .collect(),
        id,
        bitrate_kbps,
        min_bitrate: MIN_PROFILE_BITRATE_KBPS,
        max_bitrate: MAX_PROFILE_BITRATE_KBPS,
        saved,
        error,
    }
}

pub(super) async fn profiles_page(
    State(state): State<AppState>,
    admin: AdminSignIn,
    Query(query): Query<PageQuery>,
) -> Response {
    render(
        StatusCode::OK,
        &profiles_view(
            &state,
            &admin,
            query.saved,
            None,
            String::new(),
            "opus",
            "128".to_owned(),
        ),
    )
}

pub(super) async fn add_profile(
    State(state): State<AppState>,
    admin: AdminSignIn,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let form = Fields(fields);
    let id = form.first("id").unwrap_or_default().trim().to_owned();
    let codec_text = form.first("codec").unwrap_or_default().trim().to_owned();
    let bitrate_text = form
        .first("bitrate_kbps")
        .unwrap_or_default()
        .trim()
        .to_owned();
    let failed = |state: &AppState, error: String| {
        render(
            StatusCode::UNPROCESSABLE_ENTITY,
            &profiles_view(
                state,
                &admin,
                false,
                Some(error),
                id.clone(),
                &codec_text,
                bitrate_text.clone(),
            ),
        )
    };
    let Some(codec) = Codec::parse(&codec_text) else {
        return failed(
            &state,
            admin
                .i18n
                .t("admin.settings.profiles.invalid_codec")
                .to_string(),
        );
    };
    let Ok(bitrate_kbps) = bitrate_text.parse::<u32>() else {
        return failed(
            &state,
            admin
                .i18n
                .t("admin.settings.profiles.invalid_bitrate")
                .to_string(),
        );
    };
    let profile = Profile::new(id.clone(), codec, bitrate_kbps);
    let mut profiles = state.settings().current().streaming.profiles.clone();
    if let Some(existing) = profiles
        .iter_mut()
        .find(|existing| existing.id == profile.id)
    {
        *existing = profile;
    } else {
        profiles.push(profile);
    }
    match state
        .settings()
        .update_profiles(admin.user.user_id, profiles)
        .await
    {
        Ok(_) => Redirect::to("/admin/settings/profiles?saved=true").into_response(),
        Err(SettingsError::InvalidProfiles(reason)) => failed(&state, reason),
        Err(err) => HttpError::internal(&err).into_response(),
    }
}

pub(super) async fn delete_profile(
    State(state): State<AppState>,
    admin: AdminSignIn,
    Path(id): Path<String>,
) -> Response {
    let mut profiles = state.settings().current().streaming.profiles.clone();
    let before = profiles.len();
    profiles.retain(|profile| profile.id != id);
    if profiles.len() == before {
        return HttpError::not_found("No such transcode profile").into_response();
    }
    match state
        .settings()
        .update_profiles(admin.user.user_id, profiles)
        .await
    {
        Ok(_) => Redirect::to("/admin/settings/profiles?saved=true").into_response(),
        Err(SettingsError::InvalidProfiles(reason)) => render(
            StatusCode::UNPROCESSABLE_ENTITY,
            &profiles_view(
                &state,
                &admin,
                false,
                Some(reason),
                String::new(),
                "opus",
                "128".to_owned(),
            ),
        ),
        Err(err) => HttpError::internal(&err).into_response(),
    }
}

pub(super) async fn restore_profiles(
    State(state): State<AppState>,
    admin: AdminSignIn,
) -> Response {
    match state
        .settings()
        .update_profiles(admin.user.user_id, Profile::defaults())
        .await
    {
        Ok(_) => Redirect::to("/admin/settings/profiles?saved=true").into_response(),
        Err(err) => HttpError::internal(&err).into_response(),
    }
}

/// Every value of this section as submitted; `update` stores only what differs.
fn changes(
    i18n: I18n,
    active: &str,
    form: &Fields,
) -> Result<Vec<SettingChange>, (SettingKey, String)> {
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
                    .map_err(|_| (key, i18n.t("admin.settings.whole_number").into()))?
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
    let rejected = match changes(admin.i18n, active, &form) {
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
                admin.i18n,
                active,
                &current,
                Some(&form),
                samples,
                tags_total,
            );
            page.error = Some(format!("{}: {reason}", admin.i18n.t(&label_key(key))));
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
                i18n: admin.i18n,
                section,
                entries: entries
                    .into_iter()
                    .map(|entry| (format_utc(entry.at), label(admin.i18n, &entry.key), entry))
                    .collect(),
                newer: (offset > 0).then(|| page_link((offset - HISTORY_PAGE).max(0))),
                older: (next < total).then(|| page_link(next)),
            },
        ),
        Err(err) => HttpError::internal(&err).into_response(),
    }
}

async fn server_page(State(state): State<AppState>, admin: AdminSignIn) -> Response {
    match super::server::view(&state, admin.i18n).await {
        Ok(view) => render(
            StatusCode::OK,
            &ServerPage {
                shell: Shell::admin(&admin, "settings"),
                i18n: admin.i18n,
                sections: links("server"),
                start_notes: view.start_notes,
                warnings: view.warnings,
                rows: view.rows,
            },
        ),
        Err(err) => err.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::i18n::tests::assert_translated;

    #[test]
    fn every_setting_and_section_is_translated() {
        for key in SettingKey::ALL {
            assert_translated(&label_key(key));
            assert_translated(&help_key(key));
        }
        for (_, label) in SECTIONS {
            assert_translated(label);
        }
        for key in [
            "admin.settings.profiles.history_label",
            "admin.settings.profiles.help",
            "admin.settings.profiles.id",
            "admin.settings.profiles.id_help",
            "admin.settings.profiles.codec",
            "admin.settings.profiles.container",
            "admin.settings.profiles.bitrate",
            "admin.settings.profiles.form_title",
            "admin.settings.profiles.save",
            "admin.settings.profiles.delete",
            "admin.settings.profiles.restore_defaults",
            "admin.settings.profiles.empty",
            "admin.settings.profiles.invalid_codec",
            "admin.settings.profiles.invalid_bitrate",
        ] {
            assert_translated(key);
        }
    }
}
