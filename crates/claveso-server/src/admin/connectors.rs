#![allow(clippy::too_many_lines, reason = "one view builder for one template")]

use askama::Template;
use axum::Form;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use claveso_connector::Capability;
use serde::Deserialize;

use super::{AdminSignIn, Shell, format_utc, render};
use crate::connectors::{ConfigFieldView, config_field_views, config_form_values};
use crate::db::now_ms;
use crate::http::error::HttpError;
use crate::state::AppState;
use crate::web::i18n::I18n;
use crate::web::{capability_label, connector_error};

#[derive(Deserialize)]
pub(super) struct PageQuery {
    #[serde(default)]
    saved: bool,
}

struct ConnectorView {
    id: String,
    name: String,
    version: String,
    description: String,
    enabled: bool,
    compatible: bool,
    secret_error: bool,
    capabilities: String,
    account: String,
    last_success: Option<String>,
    last_error: Option<String>,
    last_error_at: Option<String>,
    cooldown_until: Option<String>,
    queued: i64,
    fields: Vec<ConfigFieldView>,
}

struct OrderEntry {
    id: String,
    name: String,
    can_up: bool,
    can_down: bool,
}

struct OrderView {
    capability: &'static str,
    label: &'static str,
    entries: Vec<OrderEntry>,
}

#[derive(Template)]
#[template(path = "admin/connectors.html")]
struct ConnectorsPage {
    shell: Shell,
    i18n: I18n,
    outbound: bool,
    oauth_without_public_url: bool,
    secret_error: Option<String>,
    connectors: Vec<ConnectorView>,
    orders: Vec<OrderView>,
    saved: bool,
    error: Option<String>,
}

async fn view(
    state: &AppState,
    admin: &AdminSignIn,
    saved: bool,
    error: Option<String>,
) -> ConnectorsPage {
    let snapshot = state.connectors().snapshot();
    let now = now_ms();
    let depths = state.listens().queue_depths().await.unwrap_or_default();
    let oauth_without_public_url = state.config().server.public_url.is_none()
        && snapshot.entries().iter().any(|entry| {
            entry.enabled() && entry.manifest().account == claveso_connector::AccountKind::OAuth
        });
    let connectors = snapshot
        .entries()
        .iter()
        .map(|entry| {
            let manifest = entry.manifest();
            let health = state.connectors().health(&manifest.id);
            let fields = config_field_views(&manifest.server_config, Some(entry.config()), |key| {
                entry.has_secret(key)
            });
            ConnectorView {
                id: manifest.id.clone(),
                name: manifest.name.clone(),
                version: manifest.version.clone(),
                description: manifest.description.clone(),
                enabled: entry.enabled(),
                compatible: entry.compatible(),
                secret_error: entry.secret_error(),
                capabilities: manifest
                    .capabilities
                    .iter()
                    .map(|capability| admin.i18n.t(capability_label(*capability)).to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                account: match manifest.account {
                    claveso_connector::AccountKind::None => {
                        admin.i18n.t("admin.connectors.account_none")
                    }
                    claveso_connector::AccountKind::Token { .. } => {
                        admin.i18n.t("admin.connectors.account_token")
                    }
                    claveso_connector::AccountKind::OAuth => {
                        admin.i18n.t("admin.connectors.account_oauth")
                    }
                }
                .into(),
                last_success: health
                    .last_success_ms
                    .filter(|success| health.last_error_ms.is_none_or(|error| success > &error))
                    .map(format_utc),
                last_error: health.last_error,
                last_error_at: health.last_error_ms.map(format_utc),
                cooldown_until: health
                    .cooldown_until_ms
                    .filter(|until| *until > now)
                    .map(format_utc),
                queued: depths.get(&manifest.id).copied().unwrap_or(0),
                fields,
            }
        })
        .collect();
    let orders = Capability::ALL
        .into_iter()
        .filter_map(|capability| {
            let sources = snapshot.sources(capability);
            if sources.is_empty() {
                return None;
            }
            let last = sources.len().saturating_sub(1);
            Some(OrderView {
                capability: capability.as_str(),
                label: capability_label(capability),
                entries: sources
                    .into_iter()
                    .enumerate()
                    .map(|(index, entry)| OrderEntry {
                        id: entry.manifest().id.clone(),
                        name: entry.manifest().name.clone(),
                        can_up: index > 0,
                        can_down: index < last,
                    })
                    .collect(),
            })
        })
        .collect();
    ConnectorsPage {
        shell: Shell::admin(admin, "connectors"),
        i18n: admin.i18n,
        outbound: state.connectors().outbound(),
        oauth_without_public_url,
        secret_error: state.connectors().secret_error(),
        connectors,
        orders,
        saved,
        error,
    }
}

pub(super) async fn page(
    State(state): State<AppState>,
    admin: AdminSignIn,
    Query(query): Query<PageQuery>,
) -> Response {
    render(
        StatusCode::OK,
        &view(&state, &admin, query.saved, None).await,
    )
}

#[derive(Deserialize)]
pub(super) struct ToggleForm {
    #[serde(default)]
    enabled: bool,
}

pub(super) async fn toggle(
    State(state): State<AppState>,
    admin: AdminSignIn,
    axum::extract::Path(id): axum::extract::Path<String>,
    Form(form): Form<ToggleForm>,
) -> Response {
    match state.connectors().set_enabled(&id, form.enabled).await {
        Ok(()) => Redirect::to("/admin/connectors").into_response(),
        Err(err) => render(
            StatusCode::UNPROCESSABLE_ENTITY,
            &view(
                &state,
                &admin,
                false,
                Some(connector_error(admin.i18n, &err)),
            )
            .await,
        ),
    }
}

pub(super) async fn save_config(
    State(state): State<AppState>,
    admin: AdminSignIn,
    axum::extract::Path(id): axum::extract::Path<String>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some(entry) = state.connectors().snapshot().get(&id).cloned() else {
        return HttpError::not_found("No such connector").into_response();
    };
    let values = config_form_values(&entry.manifest().server_config, &fields);
    match state.connectors().set_server_config(&id, &values).await {
        Ok(()) => Redirect::to("/admin/connectors?saved=true").into_response(),
        Err(err) => render(
            StatusCode::UNPROCESSABLE_ENTITY,
            &view(
                &state,
                &admin,
                false,
                Some(connector_error(admin.i18n, &err)),
            )
            .await,
        ),
    }
}

#[derive(Deserialize)]
pub(super) struct MoveForm {
    #[serde(default)]
    capability: String,
    #[serde(default)]
    connector: String,
    #[serde(default)]
    direction: String,
}

pub(super) async fn move_connector(
    State(state): State<AppState>,
    admin: AdminSignIn,
    Form(form): Form<MoveForm>,
) -> Response {
    let Some(capability) = Capability::parse(&form.capability) else {
        return HttpError::not_found("No such capability").into_response();
    };
    match state
        .connectors()
        .move_in_order(capability, &form.connector, form.direction == "up")
        .await
    {
        Ok(()) => Redirect::to("/admin/connectors").into_response(),
        Err(err) => render(
            StatusCode::UNPROCESSABLE_ENTITY,
            &view(
                &state,
                &admin,
                false,
                Some(connector_error(admin.i18n, &err)),
            )
            .await,
        ),
    }
}
