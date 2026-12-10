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
use claveso_connector::{AccountKind, Capability};
use claveso_protocol::{Connection, UpdateConnectionRequest};
use serde::Deserialize;
use serde_json::Value;

use crate::connectors::{ConfigFieldView, ConnectorsError, config_field_views, config_form_values};
use crate::http::error::HttpError;
use crate::state::AppState;
use crate::web::{Shell, SignedIn, capitalize, format_utc, render};

struct ConnectorView {
    id: String,
    name: String,
    description: String,
    capabilities: String,
    account: &'static str,
    token_help: Option<String>,
    enabled: bool,
    linked: bool,
    needs_relink: bool,
    external_name: Option<String>,
    linked_at: Option<String>,
    last_error: Option<String>,
    send_listens: bool,
    has_listens: bool,
    has_fields: bool,
    fields: Vec<ConfigFieldView>,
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
        .filter(|entry| {
            !matches!(entry.manifest().account, AccountKind::None)
                && (entry.enabled() || stored.contains_key(entry.manifest().id.as_str()))
        })
        .map(|entry| {
            let manifest = entry.manifest();
            let connection = stored.get(manifest.id.as_str()).copied();
            let settings = connection.map(|connection| &connection.settings);
            let fields = config_field_views(&manifest.user_config, settings, |_| false);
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
                enabled: entry.enabled(),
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
    code: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "account/oauth_done.html")]
struct OAuthDone {
    shell: Shell,
    heading: &'static str,
    target: &'static str,
}

pub(super) async fn callback(
    State(state): State<AppState>,
    Path((id, state_token)): Path<(String, String)>,
    Query(query): Query<CallbackQuery>,
) -> Response {
    let code = if query.code.is_empty() {
        query.token
    } else {
        query.code
    };
    let linked = if query.error.is_some() || state_token.is_empty() || code.is_empty() {
        false
    } else {
        match state
            .connectors()
            .complete_oauth(&id, &state_token, &code)
            .await
        {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(connector = id, error = %err, "OAuth link failed");
                false
            }
        }
    };
    let (heading, target) = if linked {
        ("Account linked", "/account/connections?linked=true")
    } else {
        ("Linking failed", "/account/connections?failed=true")
    };
    let page = OAuthDone {
        shell: Shell::bare(),
        heading,
        target,
    };
    render(StatusCode::OK, &page)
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
