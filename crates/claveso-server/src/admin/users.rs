use std::collections::{HashMap, HashSet};

use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::{AdminSignIn, Fields, Shell, format_utc, render};
use crate::auth::{AuthError, Keep, UserSummary};
use crate::catalog::{LibraryTotals, PageRequest};
use crate::http::error::HttpError;
use crate::library::LibrarySummary;
use crate::state::AppState;
use crate::web::auth_error;
use crate::web::i18n::I18n;

#[derive(Template)]
#[template(path = "admin/users/index.html")]
struct UsersPage {
    shell: Shell,
    i18n: I18n,
    me: i64,
    users: Vec<UserRow>,
    libraries: Vec<LibraryChoice>,
    open_add: bool,
    error: Option<String>,
    new_username: String,
    min_password_chars: usize,
}

struct UserRow {
    user: UserSummary,
    initial: String,
    listening: bool,
    libraries: Vec<String>,
    last_played: Option<String>,
}

struct LibraryChoice {
    library: LibrarySummary,
    albums: i64,
    tracks: i64,
    granted: bool,
    covers: Vec<i64>,
}

#[derive(Template)]
#[template(path = "admin/users/show.html")]
struct UserPage {
    shell: Shell,
    i18n: I18n,
    user: UserSummary,
    initial: String,
    me: bool,
    libraries: Vec<LibraryChoice>,
    devices: Vec<DeviceRow>,
    /// Browsers signed in to the web areas.
    sign_ins: Vec<(i64, String, String)>,
    recent: Vec<Played>,
    min_password_chars: usize,
    access_failed: bool,
}

struct DeviceRow {
    id: i64,
    name: String,
    shared: bool,
    created: String,
    last_seen: Option<String>,
}

struct Played {
    title: String,
    artists: String,
    when: String,
}

#[derive(Template)]
#[template(path = "admin/users/access_row.html")]
struct AccessSwitch {
    i18n: I18n,
    library_id: i64,
    user_id: i64,
    granted: bool,
    label: String,
}

#[derive(Deserialize)]
pub(super) struct PasswordForm {
    #[serde(default)]
    password: String,
}

#[derive(Deserialize)]
pub(super) struct RoleForm {
    is_admin: bool,
}

#[derive(Deserialize)]
pub(super) struct SharedForm {
    shared: bool,
}

#[derive(Deserialize)]
pub(super) struct AccessForm {
    user: i64,
    library: i64,
    granted: bool,
}

pub(super) async fn list(State(state): State<AppState>, admin: AdminSignIn) -> Response {
    page(&state, &admin, StatusCode::OK, None, String::new(), None).await
}

pub(super) async fn create(
    State(state): State<AppState>,
    admin: AdminSignIn,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    let form = Fields(pairs);
    let username = form.first("username").unwrap_or_default().to_owned();
    let password = form.first("password").unwrap_or_default().to_owned();
    let libraries = form.ids("library");
    let created = state
        .auth()
        .create_user(&username, &password, form.first("is_admin").is_some())
        .await;
    match created {
        Ok(user) => grant_then(&state, user, &libraries, "/admin/users").await,
        Err(err) => failed(&state, &admin, err, username, Some(&libraries)).await,
    }
}

/// A failed grant leaves the account in place, so send the admin to its switches.
pub(super) async fn grant_then(
    state: &AppState,
    user: i64,
    libraries: &[i64],
    next: &str,
) -> Response {
    match state.libraries().set_user_access(user, libraries).await {
        Ok(()) => Redirect::to(next).into_response(),
        Err(err) => {
            tracing::warn!(error = %err, user_id = user, "granting libraries to a new user failed");
            Redirect::to(&format!("/admin/users/{user}?access_failed=true")).into_response()
        }
    }
}

pub(super) async fn set_access(
    State(state): State<AppState>,
    admin: AdminSignIn,
    Form(form): Form<AccessForm>,
) -> Response {
    if let Err(err) = state
        .libraries()
        .set_one_access(form.library, form.user, form.granted)
        .await
    {
        return HttpError::from(err).into_response();
    }
    let label = match state.libraries().get(form.library).await {
        Ok(library) => library.name,
        Err(err) => return HttpError::from(err).into_response(),
    };
    render(
        StatusCode::OK,
        &AccessSwitch {
            i18n: admin.i18n,
            library_id: form.library,
            user_id: form.user,
            granted: form.granted,
            label,
        },
    )
}

pub(super) async fn delete(
    State(state): State<AppState>,
    admin: AdminSignIn,
    Path(user_id): Path<i64>,
) -> Response {
    match state.auth().delete_user(admin.user.user_id, user_id).await {
        Ok(()) => {
            state.connect().forget_user(user_id);
            Redirect::to("/admin/users").into_response()
        }
        Err(err) => failed(&state, &admin, err, String::new(), None).await,
    }
}

pub(super) async fn set_role(
    State(state): State<AppState>,
    admin: AdminSignIn,
    Path(user_id): Path<i64>,
    Form(form): Form<RoleForm>,
) -> Response {
    match state
        .auth()
        .set_admin(admin.user.user_id, user_id, form.is_admin)
        .await
    {
        Ok(()) => Redirect::to("/admin/users").into_response(),
        Err(err) => failed(&state, &admin, err, String::new(), None).await,
    }
}

pub(super) async fn set_password(
    State(state): State<AppState>,
    admin: AdminSignIn,
    Path(user_id): Path<i64>,
    Form(form): Form<PasswordForm>,
) -> Response {
    match state
        .auth()
        .set_password(user_id, &form.password, Keep::Nothing)
        .await
    {
        Ok(()) => {
            state.connect().forget_user_devices(user_id, None);
            if user_id == admin.user.user_id {
                Redirect::to("/sign-in").into_response()
            } else {
                Redirect::to("/admin/users").into_response()
            }
        }
        Err(err) => failed(&state, &admin, err, String::new(), None).await,
    }
}

fn initial(name: &str) -> String {
    name.chars()
        .next()
        .map_or_else(String::new, |first| first.to_uppercase().to_string())
}

async fn failed(
    state: &AppState,
    admin: &AdminSignIn,
    err: AuthError,
    new_username: String,
    selected: Option<&[i64]>,
) -> Response {
    let status = match err {
        AuthError::InvalidUsername | AuthError::PasswordTooShort(_) => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        AuthError::UsernameTaken(_) | AuthError::CannotChangeSelf | AuthError::LastAdmin => {
            StatusCode::CONFLICT
        }
        AuthError::UserNotFound => StatusCode::NOT_FOUND,
        err => return HttpError::from(err).into_response(),
    };
    let message = auth_error(admin.i18n, &err);
    page(state, admin, status, Some(message), new_username, selected).await
}

async fn page(
    state: &AppState,
    admin: &AdminSignIn,
    status: StatusCode,
    error: Option<String>,
    new_username: String,
    selected: Option<&[i64]>,
) -> Response {
    let found = tokio::try_join!(
        async { state.auth().list_users().await.map_err(HttpError::from) },
        async { state.libraries().list().await.map_err(HttpError::from) },
        async {
            state
                .libraries()
                .all_grants()
                .await
                .map_err(HttpError::from)
        },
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
        async { state.history().last_played().await.map_err(HttpError::from) },
    );
    let (users, libraries, grants, totals, covers, last_played) = match found {
        Ok(found) => found,
        Err(err) => return err.into_response(),
    };
    let listening: HashSet<i64> = state
        .connect()
        .listening()
        .into_iter()
        .map(|session| session.user_id)
        .collect();
    let granted: HashMap<i64, HashSet<i64>> =
        grants
            .into_iter()
            .fold(HashMap::new(), |mut map, (user, library)| {
                map.entry(library).or_default().insert(user);
                map
            });
    let libraries = libraries
        .into_iter()
        .map(|library| {
            let total = totals.get(&library.id).copied().unwrap_or_default();
            LibraryChoice {
                albums: total.albums,
                tracks: total.tracks,
                covers: covers.get(&library.id).cloned().unwrap_or_default(),
                granted: selected.is_some_and(|ids| ids.contains(&library.id)),
                library,
            }
        })
        .collect::<Vec<_>>();
    let rows = users
        .into_iter()
        .map(|user| UserRow {
            initial: initial(&user.username),
            listening: listening.contains(&user.id),
            libraries: libraries
                .iter()
                .filter(|choice| {
                    granted
                        .get(&choice.library.id)
                        .is_some_and(|users| users.contains(&user.id))
                })
                .map(|choice| choice.library.name.clone())
                .collect(),
            last_played: last_played.get(&user.id).copied().map(|at| {
                let now = crate::db::now_ms();
                super::now::ago(admin.i18n, at, now)
            }),
            user,
        })
        .collect();
    render(
        status,
        &UsersPage {
            shell: Shell::admin(admin, "users"),
            i18n: admin.i18n,
            me: admin.user.user_id,
            users: rows,
            libraries,
            open_add: selected.is_some(),
            error,
            new_username,
            min_password_chars: state.auth().min_password_chars(),
        },
    )
}

#[derive(Deserialize)]
pub(super) struct ShowQuery {
    #[serde(default)]
    access_failed: bool,
}

pub(super) async fn show(
    State(state): State<AppState>,
    admin: AdminSignIn,
    Path(user_id): Path<i64>,
    Query(query): Query<ShowQuery>,
) -> Response {
    let auth = state.auth();
    let found = tokio::try_join!(
        async { auth.list_users().await.map_err(HttpError::from) },
        async { auth.devices(user_id).await.map_err(HttpError::from) },
        async { auth.web_sign_ins(user_id).await.map_err(HttpError::from) },
        async { state.libraries().list().await.map_err(HttpError::from) },
        async { choices(&state, user_id).await },
        async { recent_plays(&state, admin.i18n, user_id).await },
    );
    let (users, devices, sign_ins, libraries, choices, recent) = match found {
        Ok(found) => found,
        Err(err) => return err.into_response(),
    };
    let Some(user) = users.into_iter().find(|user| user.id == user_id) else {
        return HttpError::not_found("User not found").into_response();
    };
    let libraries = libraries
        .into_iter()
        .map(|library| {
            let id = library.id;
            let total = choices.totals.get(&id).copied().unwrap_or_default();
            LibraryChoice {
                granted: choices.granted.contains(&id),
                albums: total.albums,
                tracks: total.tracks,
                covers: choices.covers.get(&id).cloned().unwrap_or_default(),
                library,
            }
        })
        .collect();
    render(
        StatusCode::OK,
        &UserPage {
            shell: Shell::admin(&admin, "users"),
            i18n: admin.i18n,
            initial: initial(&user.username),
            me: user.id == admin.user.user_id,
            devices: devices
                .into_iter()
                .map(|device| DeviceRow {
                    id: device.id,
                    name: device.name,
                    shared: device.shared,
                    created: format_utc(device.created_at),
                    last_seen: device.last_seen_at.map(format_utc),
                })
                .collect(),
            sign_ins: sign_ins
                .into_iter()
                .map(|sign_in| {
                    (
                        sign_in.id,
                        format_utc(sign_in.created_at),
                        format_utc(sign_in.expires_at),
                    )
                })
                .collect(),
            libraries,
            recent,
            min_password_chars: state.auth().min_password_chars(),
            access_failed: query.access_failed,
            user,
        },
    )
}

struct Choices {
    totals: HashMap<i64, LibraryTotals>,
    covers: HashMap<i64, Vec<i64>>,
    granted: HashSet<i64>,
}

async fn choices(state: &AppState, user_id: i64) -> Result<Choices, HttpError> {
    let totals = state
        .catalog()
        .library_totals()
        .await
        .map_err(|err| HttpError::internal(&err))?;
    let covers = state
        .catalog()
        .library_covers(4)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    let granted = state
        .libraries()
        .accessible(user_id)
        .await
        .map_err(HttpError::from)?
        .into_iter()
        .map(|library| library.id.get())
        .collect();
    Ok(Choices {
        totals,
        covers,
        granted,
    })
}

async fn recent_plays(
    state: &AppState,
    i18n: I18n,
    user_id: i64,
) -> Result<Vec<Played>, HttpError> {
    let recent = state
        .history()
        .list(
            user_id,
            PageRequest {
                offset: 0,
                limit: 5,
            },
        )
        .await
        .map_err(HttpError::from)?;
    let ids: Vec<i64> = recent
        .items
        .iter()
        .filter_map(|entry| entry.track_id.map(claveso_protocol::Id::get))
        .collect();
    let cards = state
        .catalog()
        .track_cards(&ids)
        .await
        .map_err(|err| HttpError::internal(&err))?;
    let now = crate::db::now_ms();
    Ok(recent
        .items
        .into_iter()
        .filter_map(|entry| {
            let card = cards.get(&entry.track_id?.get())?;
            Some(Played {
                title: card.title.clone(),
                artists: card.artists.clone(),
                when: super::now::ago(i18n, entry.started_at, now),
            })
        })
        .collect())
}

pub(super) async fn revoke_device(
    State(state): State<AppState>,
    _: AdminSignIn,
    Path((user_id, device_id)): Path<(i64, i64)>,
) -> Response {
    match state.auth().revoke_device(user_id, device_id).await {
        Ok(true) => {
            state.connect().revoke_device(device_id);
            Redirect::to(&format!("/admin/users/{user_id}")).into_response()
        }
        Ok(false) => HttpError::not_found("Device not found").into_response(),
        Err(err) => HttpError::from(err).into_response(),
    }
}

pub(super) async fn share_device(
    State(state): State<AppState>,
    _: AdminSignIn,
    Path((user_id, device_id)): Path<(i64, i64)>,
    Form(form): Form<SharedForm>,
) -> Response {
    match state
        .auth()
        .set_shared(user_id, device_id, form.shared)
        .await
    {
        Ok(true) => {
            state.connect().set_shared(device_id, form.shared);
            Redirect::to(&format!("/admin/users/{user_id}")).into_response()
        }
        Ok(false) => HttpError::not_found("Device not found").into_response(),
        Err(err) => HttpError::from(err).into_response(),
    }
}

pub(super) async fn end_sign_in(
    State(state): State<AppState>,
    _: AdminSignIn,
    Path((user_id, session_id)): Path<(i64, i64)>,
) -> Response {
    match state
        .auth()
        .end_web_sign_in_by_id(user_id, session_id)
        .await
    {
        Ok(true) => Redirect::to(&format!("/admin/users/{user_id}")).into_response(),
        Ok(false) => HttpError::not_found("Sign-in not found").into_response(),
        Err(err) => HttpError::from(err).into_response(),
    }
}
