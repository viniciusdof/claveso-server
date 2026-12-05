use askama::Template;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use super::{AdminSignIn, render};
use crate::http::error::HttpError;
use crate::state::AppState;

#[derive(Deserialize)]
pub(super) struct SearchQuery {
    #[serde(default)]
    q: String,
}

#[derive(Template)]
#[template(path = "admin/layout/search.html")]
struct SearchResults {
    users: Vec<(String, String)>,
    libraries: Vec<(String, String)>,
    sections: Vec<(&'static str, &'static str)>,
    actions: Vec<(&'static str, String)>,
}

fn matches(query: &str, text: &str) -> bool {
    query.is_empty() || text.to_lowercase().contains(query)
}

pub(super) async fn results(
    State(state): State<AppState>,
    _: AdminSignIn,
    Query(SearchQuery { q }): Query<SearchQuery>,
) -> Response {
    let query = q.trim().to_lowercase();
    let users = match state.auth().list_users().await {
        Ok(users) => users,
        Err(err) => return HttpError::from(err).into_response(),
    };
    let libraries = match state.libraries().list().await {
        Ok(libraries) => libraries,
        Err(err) => return HttpError::from(err).into_response(),
    };
    let matched_users = users
        .into_iter()
        .filter(|user| matches(&query, &user.username))
        .take(6)
        .map(|user| (user.username.clone(), format!("/admin/users/{}", user.id)))
        .collect();
    let found: Vec<(String, String)> = libraries
        .iter()
        .filter(|library| matches(&query, &library.name))
        .take(6)
        .map(|library| {
            (
                library.name.clone(),
                format!("/admin/libraries/{}", library.id),
            )
        })
        .collect();
    let sections = super::settings::SECTIONS
        .iter()
        .copied()
        .filter(|(_, label)| matches(&query, &label.to_lowercase()))
        .take(6)
        .collect::<Vec<_>>();
    let mut actions: Vec<(&'static str, String)> = vec![
        ("Add a user", "/admin/users".to_owned()),
        ("Add a library", "/admin/libraries/new".to_owned()),
        (
            "Settings change history",
            "/admin/settings/history".to_owned(),
        ),
    ];
    if !query.is_empty() {
        actions.retain(|(label, _)| matches(&query, &label.to_lowercase()));
    }
    render(
        StatusCode::OK,
        &SearchResults {
            users: matched_users,
            libraries: found,
            sections,
            actions: actions.into_iter().take(4).collect(),
        },
    )
}
