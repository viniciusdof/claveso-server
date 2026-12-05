#![allow(
    clippy::struct_excessive_bools,
    clippy::too_many_lines,
    reason = "view models feed a template and map one-to-one to it"
)]

use std::collections::HashMap;

use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use claveso_connector::{AccountKind, Capability, ConfigFieldKind};
use claveso_protocol::{Connection, UpdateConnectionRequest};
use serde::Deserialize;
use serde_json::Value;

use crate::connectors::{ConnectorsError, config_form_values};
use crate::http::error::HttpError;
use crate::state::AppState;
use crate::web::{Shell, SignedIn, capitalize, format_utc, render};

struct FieldView {
    key: String,
    label: String,
    help: Option<String>,
    kind: &'static str,
    value: String,
    checked: bool,
    required: bool,
    min: Option<i64>,
    max: Option<i64>,
    options: Vec<OptionView>,
}

struct OptionView {
    value: String,
    label: String,
    selected: bool,
}

struct ConnectorView {
    id: String,
    name: String,
    description: String,
    capabilities: String,
    account: &'static str,
    token_help: Option<String>,
    linked: bool,
    needs_relink: bool,
    external_name: Option<String>,
    linked_at: Option<String>,
    last_error: Option<String>,
    send_listens: bool,
    has_listens: bool,
    has_fields: bool,
    fields: Vec<FieldView>,
}

#[derive(Template)]
#[template(path = "account/connections.html")]
struct ConnectionsPage {
    shell: Shell,
    connectors: Vec<ConnectorView>,
    linked: bool,
    failed: bool,
    error: Option<String>,
}

fn field_kind(kind: &ConfigFieldKind) -> &'static str {
    match kind {
        ConfigFieldKind::Text => "text",
        ConfigFieldKind::Secret => "secret",
        ConfigFieldKind::Bool => "bool",
        ConfigFieldKind::Integer { .. } => "integer",
        ConfigFieldKind::Select { .. } => "select",
        ConfigFieldKind::Url => "url",
    }
}

fn text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

fn view(
    state: &AppState,
    user: &SignedIn,
    connections: &[Connection],
    linked: bool,
    failed: bool,
    error: Option<String>,
) -> ConnectionsPage {
    let stored: HashMap<&str, &Connection> = connections
        .iter()
        .map(|connection| (connection.connector_id.as_str(), connection))
        .collect();
    let snapshot = state.connectors().snapshot();
    let connectors = snapshot
        .entries()
        .iter()
        .filter(|entry| entry.enabled())
        .filter_map(|entry| {
            let manifest = entry.manifest();
            match manifest.account {
                AccountKind::None => None,
                _ => Some(manifest),
            }
        })
        .map(|manifest| {
            let connection = stored.get(manifest.id.as_str()).copied();
            let settings = connection.map(|connection| &connection.settings);
            let fields: Vec<FieldView> = manifest
                .user_config
                .fields
                .iter()
                .map(|field| {
                    let raw = settings
                        .and_then(|settings| settings.get(&field.key))
                        .or(field.default.as_ref());
                    let (value, checked) = match &field.kind {
                        ConfigFieldKind::Bool => {
                            (String::new(), raw.and_then(Value::as_bool).unwrap_or(false))
                        }
                        ConfigFieldKind::Secret => (String::new(), false),
                        _ => (text(raw), false),
                    };
                    let (min, max, options) = match &field.kind {
                        ConfigFieldKind::Integer { min, max } => (*min, *max, Vec::new()),
                        ConfigFieldKind::Select { options } => (
                            None,
                            None,
                            options
                                .iter()
                                .map(|option| OptionView {
                                    value: option.value.clone(),
                                    label: option.label.clone(),
                                    selected: raw.and_then(Value::as_str)
                                        == Some(option.value.as_str()),
                                })
                                .collect(),
                        ),
                        _ => (None, None, Vec::new()),
                    };
                    FieldView {
                        key: field.key.clone(),
                        label: field.label.clone(),
                        help: field.help.clone(),
                        kind: field_kind(&field.kind),
                        value,
                        checked,
                        required: field.required,
                        min,
                        max,
                        options,
                    }
                })
                .collect();
            ConnectorView {
                id: manifest.id.clone(),
                name: manifest.name.clone(),
                description: manifest.description.clone(),
                capabilities: manifest
                    .capabilities
                    .iter()
                    .map(|capability| match capability {
                        Capability::Listens => "listens",
                        Capability::Lyrics => "lyrics",
                        Capability::ArtistMetadata => "artist metadata",
                        Capability::AlbumMetadata => "album metadata",
                        Capability::Artwork => "artwork",
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
                account: match &manifest.account {
                    AccountKind::None => "none",
                    AccountKind::Token { .. } => "token",
                    AccountKind::OAuth => "oauth",
                },
                token_help: match &manifest.account {
                    AccountKind::Token { help } => Some(help.clone()),
                    _ => None,
                },
                linked: connection.is_some(),
                needs_relink: connection.is_some_and(|connection| {
                    connection.status == claveso_protocol::ConnectionStatus::NeedsRelink
                }),
                external_name: connection.and_then(|connection| connection.external_name.clone()),
                linked_at: connection.map(|connection| format_utc(connection.linked_at)),
                last_error: connection.and_then(|connection| connection.last_error.clone()),
                send_listens: connection.is_none_or(|connection| connection.send_listens),
                has_listens: manifest.supports(Capability::Listens),
                has_fields: !manifest.user_config.fields.is_empty(),
                fields,
            }
        })
        .collect();
    ConnectionsPage {
        shell: Shell::account(user, "connections"),
        connectors,
        linked,
        failed,
        error,
    }
}

#[derive(Deserialize)]
pub(super) struct PageQuery {
    #[serde(default)]
    linked: bool,
    #[serde(default)]
    failed: bool,
}

pub(super) async fn page(
    State(state): State<AppState>,
    user: SignedIn,
    Query(query): Query<PageQuery>,
) -> Response {
    match state.connectors().connections(user.user.user_id).await {
        Ok(connections) => render(
            StatusCode::OK,
            &view(
                &state,
                &user,
                &connections,
                query.linked,
                query.failed,
                None,
            ),
        ),
        Err(err) => HttpError::from(err).into_response(),
    }
}

async fn render_error(state: &AppState, user: &SignedIn, message: String) -> Response {
    let connections = state
        .connectors()
        .connections(user.user.user_id)
        .await
        .unwrap_or_default();
    render(
        StatusCode::UNPROCESSABLE_ENTITY,
        &view(state, user, &connections, false, false, Some(message)),
    )
}

#[derive(Deserialize)]
pub(super) struct LinkForm {
    #[serde(default)]
    token: String,
}

pub(super) async fn link_token(
    State(state): State<AppState>,
    user: SignedIn,
    Path(id): Path<String>,
    Form(form): Form<LinkForm>,
) -> Response {
    match state
        .connectors()
        .link_token(user.user.user_id, &id, form.token.trim())
        .await
    {
        Ok(_) => Redirect::to("/account/connections?linked=true").into_response(),
        Err(err) => render_error(&state, &user, describe(err)).await,
    }
}

pub(super) async fn save_settings(
    State(state): State<AppState>,
    user: SignedIn,
    Path(id): Path<String>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some(entry) = state.connectors().snapshot().get(&id).cloned() else {
        return HttpError::not_found("No such connector").into_response();
    };
    let values = config_form_values(&entry.manifest().user_config, &fields);
    let request = UpdateConnectionRequest {
        token: None,
        settings: Some(Value::Object(values)),
        send_listens: None,
    };
    match state
        .connectors()
        .update_connection(user.user.user_id, &id, &request)
        .await
    {
        Ok(_) => Redirect::to("/account/connections").into_response(),
        Err(err) => render_error(&state, &user, describe(err)).await,
    }
}

#[derive(Deserialize)]
pub(super) struct ListensForm {
    send_listens: bool,
}

pub(super) async fn set_listens(
    State(state): State<AppState>,
    user: SignedIn,
    Path(id): Path<String>,
    Form(form): Form<ListensForm>,
) -> Response {
    let request = UpdateConnectionRequest {
        token: None,
        settings: None,
        send_listens: Some(form.send_listens),
    };
    match state
        .connectors()
        .update_connection(user.user.user_id, &id, &request)
        .await
    {
        Ok(_) => Redirect::to("/account/connections").into_response(),
        Err(err) => render_error(&state, &user, describe(err)).await,
    }
}

pub(super) async fn unlink(
    State(state): State<AppState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Response {
    match state.connectors().unlink(user.user.user_id, &id).await {
        Ok(_) => Redirect::to("/account/connections").into_response(),
        Err(err) => render_error(&state, &user, describe(err)).await,
    }
}

pub(super) async fn authorize(
    State(state): State<AppState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Response {
    match state.connectors().authorize(user.user.user_id, &id) {
        Ok(url) => Redirect::to(&url).into_response(),
        Err(err) => render_error(&state, &user, describe(err)).await,
    }
}

#[derive(Deserialize)]
pub(super) struct CallbackQuery {
    #[serde(default)]
    state: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    error: Option<String>,
}

pub(super) async fn callback(
    State(state): State<AppState>,
    user: SignedIn,
    Path(id): Path<String>,
    Query(query): Query<CallbackQuery>,
) -> Response {
    if query.error.is_some() || query.state.is_empty() || query.code.is_empty() {
        return Redirect::to("/account/connections?failed=true").into_response();
    }
    match state
        .connectors()
        .complete_oauth(user.user.user_id, &id, &query.state, &query.code)
        .await
    {
        Ok(()) => Redirect::to("/account/connections?linked=true").into_response(),
        Err(err) => {
            tracing::warn!(connector = id, error = %err, "OAuth link failed");
            Redirect::to("/account/connections?failed=true").into_response()
        }
    }
}

fn describe(err: ConnectorsError) -> String {
    match err {
        ConnectorsError::Invalid(errors) => errors
            .iter()
            .map(|error| format!("{}: {}", error.key, capitalize(&error.message)))
            .collect::<Vec<_>>()
            .join("; "),
        err => capitalize(&err.to_string()),
    }
}
