use askama::Template;
use axum::Form;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use claveso_protocol::ListenRule;
use serde::Deserialize;

use crate::http::error::HttpError;
use crate::state::AppState;
use crate::web::{Shell, SignedIn, render};

#[derive(Template)]
#[template(path = "account/listening.html")]
struct ListeningPage {
    shell: Shell,
    rule: ListenRule,
    server: ListenRule,
    custom: bool,
    saved: bool,
    error: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct SavedQuery {
    #[serde(default)]
    saved: bool,
}

async fn view(
    state: &AppState,
    user: &SignedIn,
    saved: bool,
    error: Option<String>,
) -> Result<ListeningPage, HttpError> {
    let found = state.listens().rule(user.user.user_id).await?;
    Ok(ListeningPage {
        shell: Shell::account(user, "listening"),
        rule: found.rule,
        server: found.server,
        custom: found.custom,
        saved,
        error,
    })
}

pub(super) async fn page(
    State(state): State<AppState>,
    user: SignedIn,
    Query(query): Query<SavedQuery>,
) -> Response {
    match view(&state, &user, query.saved, None).await {
        Ok(page) => render(StatusCode::OK, &page),
        Err(err) => err.into_response(),
    }
}

#[derive(Deserialize)]
pub(super) struct ListenForm {
    #[serde(default)]
    inherit: bool,
    #[serde(default)]
    min_track_ms: String,
    #[serde(default)]
    percent: String,
    #[serde(default)]
    max_ms: String,
}

impl ListenForm {
    fn rule(&self) -> Result<Option<ListenRule>, String> {
        if self.inherit {
            return Ok(None);
        }
        let parse = |value: &str| {
            value
                .trim()
                .parse::<u32>()
                .map_err(|_| "Enter whole numbers for the rule.".to_owned())
        };
        Ok(Some(ListenRule {
            min_track_ms: parse(&self.min_track_ms)?,
            percent: parse(&self.percent)?,
            max_ms: parse(&self.max_ms)?,
        }))
    }
}

pub(super) async fn save(
    State(state): State<AppState>,
    user: SignedIn,
    Form(form): Form<ListenForm>,
) -> Response {
    let rule = match form.rule() {
        Ok(rule) => rule,
        Err(message) => return render_error(&state, &user, message).await,
    };
    match state.listens().set_rule(user.user.user_id, rule).await {
        Ok(_) => Redirect::to("/account/listening?saved=true").into_response(),
        Err(err) => render_error(&state, &user, err.to_string()).await,
    }
}

async fn render_error(state: &AppState, user: &SignedIn, message: String) -> Response {
    match view(state, user, false, Some(message)).await {
        Ok(page) => render(StatusCode::UNPROCESSABLE_ENTITY, &page),
        Err(err) => err.into_response(),
    }
}
