use askama::Template;
use axum::Form;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{AdminSession, format_utc, render};
use crate::http::error::HttpError;
use crate::settings::{AuditEntry, SettingChange, SettingKey, Settings, SettingsError};
use crate::state::AppState;

const HISTORY_PAGE: i64 = 50;

struct Tab {
    id: &'static str,
    title: &'static str,
    keys: &'static [SettingKey],
}

const TABS: [Tab; 5] = [
    Tab {
        id: "security",
        title: "Security",
        keys: &[
            SettingKey::MinPasswordChars,
            SettingKey::LoginAttemptsPerMinute,
            SettingKey::AdminSessionIdleMinutes,
            SettingKey::AdminSessionMaxHours,
            SettingKey::DeviceTokenIdleDays,
        ],
    },
    Tab {
        id: "library",
        title: "Library",
        keys: &[
            SettingKey::ScanIntervalMinutes,
            SettingKey::ArtistSeparators,
            SettingKey::RoleSeparators,
            SettingKey::GenreSeparators,
            SettingKey::SplitExceptions,
        ],
    },
    Tab {
        id: "connect",
        title: "Connect",
        keys: &[SettingKey::PresenceGraceSecs],
    },
    Tab {
        id: "streaming",
        title: "Streaming",
        keys: &[SettingKey::MaxConcurrentTranscodes],
    },
    Tab {
        id: "storage",
        title: "Storage",
        keys: &[
            SettingKey::CoverCacheMaxMb,
            SettingKey::TranscodeCacheMaxMb,
            SettingKey::HistoryRetentionDays,
        ],
    },
];

const fn describe(key: SettingKey) -> (&'static str, &'static str) {
    match key {
        SettingKey::MinPasswordChars => (
            "Minimum password length",
            "Applies to passwords set from now on.",
        ),
        SettingKey::LoginAttemptsPerMinute => (
            "Sign-in attempts per minute",
            "Per client address, counted separately for API login, admin login, setup and password changes.",
        ),
        SettingKey::AdminSessionIdleMinutes => (
            "Admin idle timeout (minutes)",
            "Signs an admin out after this long without activity.",
        ),
        SettingKey::AdminSessionMaxHours => (
            "Admin session lifetime (hours)",
            "Signs an admin out this long after signing in, even when active.",
        ),
        SettingKey::DeviceTokenIdleDays => (
            "Device sign-in expiry (days)",
            "Signs a device out after this long unused; 0 keeps it signed in.",
        ),
        SettingKey::ScanIntervalMinutes => (
            "Scan interval (minutes)",
            "Scans every library this often; 0 turns scheduled scans off.",
        ),
        SettingKey::ArtistSeparators => (
            "Artists",
            "Splits an artist tag that holds several names, e.g. Daft Punk feat. Pharrell Williams.",
        ),
        SettingKey::RoleSeparators => (
            "Credits",
            "Splits composer, lyricist and other credit tags, e.g. Lennon/McCartney.",
        ),
        SettingKey::GenreSeparators => ("Genres", "Splits genre tags, e.g. Rock; Indie."),
        SettingKey::SplitExceptions => (
            "Never split",
            "Names kept whole even when they contain a separator, e.g. AC/DC. Applies to artists and credits.",
        ),
        SettingKey::CoverCacheMaxMb => (
            "Cover cache limit (MiB)",
            "The oldest thumbnails are removed above this size; 0 means no limit.",
        ),
        SettingKey::TranscodeCacheMaxMb => (
            "Transcode cache limit (MiB)",
            "The oldest transcodes are removed above this size; 0 means no limit.",
        ),
        SettingKey::HistoryRetentionDays => (
            "Listening history retention (days)",
            "Playbacks older than this are deleted; 0 keeps them forever.",
        ),
        SettingKey::PresenceGraceSecs => (
            "Reconnect grace period (seconds)",
            "How long a device that loses its connection keeps its place in the session.",
        ),
        SettingKey::MaxConcurrentTranscodes => (
            "Simultaneous transcodes",
            "Extra requests wait for a free slot; lowering it lets running transcodes finish.",
        ),
    }
}

const fn minimum(key: SettingKey) -> u32 {
    match key {
        SettingKey::MinPasswordChars
        | SettingKey::LoginAttemptsPerMinute
        | SettingKey::AdminSessionIdleMinutes
        | SettingKey::AdminSessionMaxHours
        | SettingKey::MaxConcurrentTranscodes => 1,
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

const fn sample(key: SettingKey) -> &'static str {
    match key {
        SettingKey::ArtistSeparators => "Daft Punk feat. Pharrell Williams; Nile Rodgers",
        SettingKey::RoleSeparators => "Lennon/McCartney",
        SettingKey::GenreSeparators => "Rock; Indie/Alternative",
        _ => "AC/DC/Angus Young",
    }
}

#[derive(Template)]
#[template(path = "admin/settings.html")]
struct SettingsPage {
    tabs: Vec<TabView>,
    active: &'static str,
    saved: bool,
    error: Option<String>,
    /// JSON for Alpine: tabs whose rerendered input differs from what is saved.
    unsaved_json: String,
    rules_unsaved: bool,
    /// JSON for Alpine: each list's entries, defaults and test sample.
    lists_json: String,
}

struct TabView {
    id: &'static str,
    title: &'static str,
    numbers: Vec<NumberField>,
    lists: Vec<ListField>,
}

struct NumberField {
    key: &'static str,
    label: &'static str,
    help: &'static str,
    min: u32,
    /// JSON strings for Alpine.
    value_json: String,
    default_json: String,
    default: String,
}

struct ListField {
    key: &'static str,
    label: &'static str,
    help: &'static str,
}

/// Form fields keep their order and may repeat, as list entries do.
pub(super) struct Submitted(Vec<(String, String)>);

impl Submitted {
    fn first(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    fn entries(&self, key: &str) -> Vec<String> {
        self.0
            .iter()
            .filter(|(name, value)| name == key && !value.trim().is_empty())
            .map(|(_, value)| value.clone())
            .collect()
    }
}

#[derive(Template)]
#[template(path = "admin/settings_history.html")]
struct HistoryPage {
    /// `(when, entry)` pairs.
    entries: Vec<(String, AuditEntry)>,
    newer: Option<i64>,
    older: Option<i64>,
}

#[derive(Deserialize)]
pub(super) struct SavedQuery {
    #[serde(default)]
    saved: bool,
}

#[derive(Deserialize)]
pub(super) struct HistoryQuery {
    #[serde(default)]
    offset: i64,
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.as_str().map(ToOwned::to_owned))
        .collect()
}

fn tab_of(key: SettingKey) -> &'static str {
    TABS.iter()
        .find(|tab| tab.keys.contains(&key))
        .map_or("security", |tab| tab.id)
}

/// `submitted` keeps what the admin typed when the save was rejected.
fn settings_page(current: &Settings, submitted: Option<&Submitted>) -> SettingsPage {
    let defaults = Settings::default();
    let mut lists = serde_json::Map::new();
    let mut unsaved: Vec<&str> = Vec::new();
    let mut rules_unsaved = false;
    let tabs = TABS
        .iter()
        .map(|tab| {
            let mut numbers = Vec::new();
            let mut fields = Vec::new();
            for &key in tab.keys {
                let (label, help) = describe(key);
                let value = key.read(current);
                let default = key.read(&defaults);
                if is_list(key) {
                    let entries = submitted
                        .map_or_else(|| strings(&value), |form| form.entries(key.as_str()));
                    let trimmed: Vec<&str> = entries.iter().map(|entry| entry.trim()).collect();
                    if trimmed != strings(&value) {
                        unsaved.push(tab.id);
                        rules_unsaved = true;
                    }
                    lists.insert(
                        key.as_str().to_owned(),
                        json!({ "entries": entries, "defaults": default, "sample": sample(key) }),
                    );
                    fields.push(ListField {
                        key: key.as_str(),
                        label,
                        help,
                    });
                } else {
                    let typed = submitted
                        .and_then(|form| form.first(key.as_str()))
                        .map_or_else(|| value.to_string(), ToOwned::to_owned);
                    if typed.trim().parse::<u64>().ok() != value.as_u64() {
                        unsaved.push(tab.id);
                    }
                    numbers.push(NumberField {
                        key: key.as_str(),
                        label,
                        help,
                        min: minimum(key),
                        value_json: Value::from(typed).to_string(),
                        default_json: Value::from(default.to_string()).to_string(),
                        default: default.to_string(),
                    });
                }
            }
            TabView {
                id: tab.id,
                title: tab.title,
                numbers,
                lists: fields,
            }
        })
        .collect();
    unsaved.dedup();
    SettingsPage {
        tabs,
        active: "",
        saved: false,
        error: None,
        unsaved_json: Value::from(unsaved).to_string(),
        rules_unsaved,
        lists_json: Value::Object(lists).to_string(),
    }
}

pub(super) async fn page(
    State(state): State<AppState>,
    _: AdminSession,
    Query(query): Query<SavedQuery>,
) -> Response {
    let page = SettingsPage {
        saved: query.saved,
        ..settings_page(&state.settings().current(), None)
    };
    render(StatusCode::OK, &page)
}

/// Every setting as submitted; `update` stores only what differs.
fn changes(form: &Submitted) -> Result<Vec<SettingChange>, (SettingKey, String)> {
    SettingKey::ALL
        .into_iter()
        .map(|key| {
            let value = if is_list(key) {
                Value::from(form.entries(key.as_str()))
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
    session: AdminSession,
    Form(form): Form<Vec<(String, String)>>,
) -> Response {
    let form = Submitted(form);
    let current = state.settings().current();
    let rejected = match changes(&form) {
        Ok(changes) => match state
            .settings()
            .update(session.user.user_id, &changes)
            .await
        {
            Ok(_) => {
                let tab = form
                    .first("tab")
                    .and_then(|tab| TABS.iter().find(|known| known.id == tab))
                    .map_or("security", |tab| tab.id);
                return Redirect::to(&format!("/admin/settings?saved=true#{tab}")).into_response();
            }
            Err(SettingsError::Invalid { key, reason }) => Ok((key, reason)),
            Err(err) => Err(HttpError::internal(&err)),
        },
        Err(rejected) => Ok(rejected),
    };
    match rejected {
        Ok((key, reason)) => {
            let page = SettingsPage {
                active: tab_of(key),
                error: Some(format!("{}: {reason}", describe(key).0)),
                ..settings_page(&current, Some(&form))
            };
            render(StatusCode::UNPROCESSABLE_ENTITY, &page)
        }
        Err(err) => err.into_response(),
    }
}

pub(super) async fn history(
    State(state): State<AppState>,
    _: AdminSession,
    Query(query): Query<HistoryQuery>,
) -> Response {
    let offset = query.offset.max(0);
    let next = offset.saturating_add(HISTORY_PAGE);
    match state.settings().history(offset, HISTORY_PAGE).await {
        Ok((entries, total)) => render(
            StatusCode::OK,
            &HistoryPage {
                entries: entries
                    .into_iter()
                    .map(|entry| (format_utc(entry.at), entry))
                    .collect(),
                newer: (offset > 0).then(|| (offset - HISTORY_PAGE).max(0)),
                older: (next < total).then_some(next),
            },
        ),
        Err(err) => HttpError::internal(&err).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::tests::{get_with, location, post_form, send, signed_in};
    use crate::config::Config;

    fn form(pairs: &[(&str, &str)]) -> String {
        let encode = |text: &str| {
            text.bytes()
                .map(|byte| match byte {
                    b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'_' => {
                        char::from(byte).to_string()
                    }
                    _ => format!("%{byte:02X}"),
                })
                .collect::<String>()
        };
        pairs
            .iter()
            .map(|(key, value)| format!("{}={}", encode(key), encode(value)))
            .collect::<Vec<_>>()
            .join("&")
    }

    /// Every setting as the page submits it, with `overrides` applied.
    fn full_form(overrides: &[(&str, &[&str])]) -> String {
        let defaults = Settings::default();
        let mut pairs: Vec<(String, String)> = Vec::new();
        for key in SettingKey::ALL {
            let values: Vec<String> = match overrides.iter().find(|(name, _)| *name == key.as_str())
            {
                Some((_, values)) => values.iter().map(|value| (*value).to_owned()).collect(),
                None if is_list(key) => strings(&key.read(&defaults)),
                None => vec![key.read(&defaults).to_string()],
            };
            pairs.extend(
                values
                    .into_iter()
                    .map(|value| (key.as_str().to_owned(), value)),
            );
        }
        let borrowed: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        form(&borrowed)
    }

    #[tokio::test]
    async fn the_page_has_tabs_and_every_setting() {
        let (app, _, session) = signed_in(Config::default()).await;
        let (status, _, html) = send(&app, get_with("/admin/settings", Some(&session))).await;
        assert_eq!(status, StatusCode::OK);
        for key in SettingKey::ALL {
            assert!(
                html.contains(&format!("name=\"{}\"", key.as_str())),
                "{key:?}"
            );
        }
        for tab in TABS {
            assert!(
                html.contains(&format!(r#"data-tab="{}""#, tab.id)),
                "{}",
                tab.id
            );
        }
        assert_eq!(
            html.matches(r#"type="submit""#).count(),
            1,
            "one save button"
        );
        assert!(html.contains(r#"href="/admin/settings/history""#));
        assert!(html.contains("x-data=\"{ value: &#34;8&#34;, initial: &#34;8&#34; }\""));
        assert!(
            html.contains("&#34;tags.artist_separators&#34;:{&#34;defaults&#34;:[&#34;feat.&#34;"),
            "{html}"
        );

        let (_, headers, _) = send(&app, get_with("/admin/settings", None)).await;
        assert_eq!(location(&headers), "/admin/login");
    }

    #[tokio::test]
    async fn one_save_applies_every_tab_and_is_audited() {
        let (app, state, session) = signed_in(Config::default()).await;
        let body = full_form(&[
            ("scan.interval_minutes", &["15"]),
            ("auth.min_password_chars", &["12"]),
            ("tags.genre_separators", &[" ; ", "", "  "]),
        ]);
        let (status, headers, _) = send(
            &app,
            post_form(
                "/admin/settings",
                &format!("{body}&tab=library"),
                Some(&session),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(
            location(&headers),
            "/admin/settings?saved=true#library",
            "stays on the tab"
        );

        let current = state.settings().current();
        assert_eq!(current.scan.interval_minutes, 15);
        assert_eq!(state.auth().min_password_chars(), 12);
        assert_eq!(
            current.tags.genre_separators,
            [";"],
            "trimmed, blanks dropped"
        );
        assert_eq!(
            current.tags.artist_separators,
            Settings::default().tags.artist_separators
        );

        let (_, _, html) = send(&app, get_with("/admin/settings?saved=true", Some(&session))).await;
        assert!(html.contains("Saved."));

        let (_, _, history) = send(&app, get_with("/admin/settings/history", Some(&session))).await;
        assert!(
            history.contains("<code>scan.interval_minutes</code>"),
            "{history}"
        );
        assert!(history.contains("<td>root</td>"));

        send(
            &app,
            post_form("/admin/settings", &full_form(&[]), Some(&session)),
        )
        .await;
        assert_eq!(
            *state.settings().current(),
            Settings::default(),
            "defaults restore"
        );
        let (_, _, history) = send(&app, get_with("/admin/settings/history", Some(&session))).await;
        assert!(history.contains("<td>default</td>"), "restored, not pinned");

        let (status, _, _) = send(
            &app,
            get_with(
                &format!("/admin/settings/history?offset={}", i64::MAX),
                Some(&session),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let body = full_form(&[("tags.split_exceptions", &[])]);
        send(&app, post_form("/admin/settings", &body, Some(&session))).await;
        assert_eq!(state.settings().current().tags.split_exceptions.len(), 0);
    }

    #[tokio::test]
    async fn a_rejected_save_keeps_the_input_and_opens_its_tab() {
        let (app, state, session) = signed_in(Config::default()).await;
        let body = full_form(&[
            ("scan.interval_minutes", &["15"]),
            ("connect.presence_grace_secs", &["soon"]),
        ]);
        let (status, _, html) =
            send(&app, post_form("/admin/settings", &body, Some(&session))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            html.contains("Reconnect grace period (seconds): must be a whole number"),
            "{html}"
        );
        assert!(html.contains("'connect', ["), "opens the tab: {html}");
        assert!(
            html.contains("{ value: &#34;soon&#34;,"),
            "the typed value survives"
        );
        assert!(html.contains("{ value: &#34;15&#34;,"));
        assert!(
            html.contains("[&#34;library&#34;,&#34;connect&#34;], false)"),
            "only changed tabs are unsaved: {html}"
        );

        let body = full_form(&[("auth.min_password_chars", &["0"])]);
        let (status, _, html) =
            send(&app, post_form("/admin/settings", &body, Some(&session))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(html.contains("Minimum password length:"), "{html}");
        assert_eq!(*state.settings().current(), Settings::default());
    }
}
