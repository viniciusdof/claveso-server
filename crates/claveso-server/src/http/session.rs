use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use claveso_protocol::{
    ApiErrorResponse, ApiResponse, Id, Invitation, Invitations, InviteRequest, SetRoleRequest,
};

use crate::auth::AuthUser;
use crate::connect::{JamError, UserRef};
use crate::http::error::HttpError;
use crate::state::AppState;

fn caller(user: &AuthUser) -> UserRef {
    UserRef {
        user_id: Id::from(user.user_id),
        username: user.username.clone(),
    }
}

fn jam_error(err: &JamError) -> HttpError {
    if let JamError::TooManyInvitations(wait) = err {
        return HttpError::too_many_requests(*wait);
    }
    let status = match err {
        JamError::NotOwner => StatusCode::FORBIDDEN,
        JamError::SelfInvite | JamError::OwnerRole => StatusCode::UNPROCESSABLE_ENTITY,
        JamError::AlreadyMember(_) | JamError::HostingJam | JamError::NotGuest => {
            StatusCode::CONFLICT
        }
        JamError::NotMember | JamError::UnknownUser | JamError::InvitationNotFound => {
            StatusCode::NOT_FOUND
        }
        JamError::InvitationGone => StatusCode::GONE,
        JamError::TooManyInvitations(_) => StatusCode::TOO_MANY_REQUESTS,
        JamError::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    };
    HttpError::new(status, err.code(), err.to_string())
}

fn done(result: Result<(), JamError>) -> Result<StatusCode, HttpError> {
    result
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(|err| jam_error(&err))
}

#[utoipa::path(
    post,
    path = "/api/v1/session/invitations",
    operation_id = "inviteToSession",
    summary = "Invite another user to the user's session",
    description = "Starts a Jam. Only the session owner invites; the invitation lasts 15 minutes and the invited user's devices get an `invitations` frame. An unknown username gets the same response.",
    tag = "connect",
    security(("bearer_auth" = [])),
    request_body = InviteRequest,
    responses(
        (status = 201, description = "Invitation sent", body = ApiResponse<Invitation>),
        (status = 400, description = "Malformed body", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 403, description = "The user is a guest in another user's session", body = ApiErrorResponse),
        (status = 404, description = "Not a possible username", body = ApiErrorResponse),
        (status = 409, description = "Already in the session", body = ApiErrorResponse),
        (status = 422, description = "Inviting oneself, or as owner", body = ApiErrorResponse),
        (status = 429, description = "Too many invitations; see `Retry-After`", body = ApiErrorResponse)
    )
)]
pub async fn invite(
    State(state): State<AppState>,
    user: AuthUser,
    body: Result<Json<InviteRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ApiResponse<Invitation>>), HttpError> {
    let Json(request) = body?;
    let invitation = state
        .connect()
        .invite(&caller(&user), &request.username, request.role)
        .await
        .map_err(|err| jam_error(&err))?;
    Ok((StatusCode::CREATED, Json(ApiResponse::new(invitation))))
}

#[utoipa::path(
    get,
    path = "/api/v1/session/invitations",
    operation_id = "listSessionInvitations",
    summary = "List pending invitations",
    tag = "connect",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Invitations to and from the user", body = ApiResponse<Invitations>),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse)
    )
)]
pub async fn invitations(
    State(state): State<AppState>,
    user: AuthUser,
) -> Json<ApiResponse<Invitations>> {
    Json(ApiResponse::new(
        state.connect().invitations(Id::from(user.user_id)),
    ))
}

#[utoipa::path(
    post,
    path = "/api/v1/session/invitations/{id}/accept",
    operation_id = "acceptSessionInvitation",
    summary = "Join the session of an invitation",
    description = "Moves the user's devices into that session; leaves any other Jam first.",
    tag = "connect",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Invitation id")),
    responses(
        (status = 204, description = "Joined"),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such invitation to the user", body = ApiErrorResponse),
        (status = 409, description = "The user hosts a Jam with guests", body = ApiErrorResponse),
        (status = 410, description = "Expired, or its owner moved on", body = ApiErrorResponse)
    )
)]
pub async fn accept(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
) -> Result<StatusCode, HttpError> {
    done(state.connect().accept(&caller(&user), id?.0))
}

#[utoipa::path(
    delete,
    path = "/api/v1/session/invitations/{id}",
    operation_id = "dismissSessionInvitation",
    summary = "Decline or cancel an invitation",
    tag = "connect",
    security(("bearer_auth" = [])),
    params(("id" = Id, Path, description = "Invitation id")),
    responses(
        (status = 204, description = "Gone"),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 404, description = "No such invitation to or from the user", body = ApiErrorResponse)
    )
)]
pub async fn dismiss(
    State(state): State<AppState>,
    user: AuthUser,
    id: Result<Path<Id>, PathRejection>,
) -> Result<StatusCode, HttpError> {
    done(state.connect().dismiss(Id::from(user.user_id), id?.0))
}

#[utoipa::path(
    put,
    path = "/api/v1/session/members/{user_id}/role",
    operation_id = "setSessionMemberRole",
    summary = "Change what a guest may do",
    tag = "connect",
    security(("bearer_auth" = [])),
    params(("user_id" = Id, Path, description = "Guest's user id")),
    request_body = SetRoleRequest,
    responses(
        (status = 204, description = "Changed"),
        (status = 400, description = "Malformed id or body", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 403, description = "Not the session owner", body = ApiErrorResponse),
        (status = 404, description = "Not in the session", body = ApiErrorResponse),
        (status = 422, description = "The owner role, or the owner's own role", body = ApiErrorResponse)
    )
)]
pub async fn set_role(
    State(state): State<AppState>,
    user: AuthUser,
    member: Result<Path<Id>, PathRejection>,
    body: Result<Json<SetRoleRequest>, JsonRejection>,
) -> Result<StatusCode, HttpError> {
    let member = member?.0;
    let Json(request) = body?;
    done(
        state
            .connect()
            .set_role(&caller(&user), member, request.role),
    )
}

#[utoipa::path(
    delete,
    path = "/api/v1/session/members/{user_id}",
    operation_id = "removeSessionMember",
    summary = "Remove a guest from the user's session",
    description = "The guest's devices go back to their own session.",
    tag = "connect",
    security(("bearer_auth" = [])),
    params(("user_id" = Id, Path, description = "Guest's user id")),
    responses(
        (status = 204, description = "Removed"),
        (status = 400, description = "Malformed id", body = ApiErrorResponse),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 403, description = "Not the session owner", body = ApiErrorResponse),
        (status = 404, description = "Not in the session", body = ApiErrorResponse)
    )
)]
pub async fn remove_member(
    State(state): State<AppState>,
    user: AuthUser,
    member: Result<Path<Id>, PathRejection>,
) -> Result<StatusCode, HttpError> {
    done(state.connect().remove(&caller(&user), member?.0))
}

#[utoipa::path(
    delete,
    path = "/api/v1/session/members",
    operation_id = "endJam",
    summary = "Send every guest home",
    description = "Removes all guests and cancels the session's invitations.",
    tag = "connect",
    security(("bearer_auth" = [])),
    responses(
        (status = 204, description = "Ended"),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 403, description = "Not the session owner", body = ApiErrorResponse)
    )
)]
pub async fn end(State(state): State<AppState>, user: AuthUser) -> Result<StatusCode, HttpError> {
    done(state.connect().end(&caller(&user)))
}

#[utoipa::path(
    post,
    path = "/api/v1/session/leave",
    operation_id = "leaveJam",
    summary = "Leave the Jam the user joined",
    description = "The user's devices go back to their own session.",
    tag = "connect",
    security(("bearer_auth" = [])),
    responses(
        (status = 204, description = "Left"),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 409, description = "Not a guest in another user's session", body = ApiErrorResponse)
    )
)]
pub async fn leave(State(state): State<AppState>, user: AuthUser) -> Result<StatusCode, HttpError> {
    done(state.connect().leave_jam(&caller(&user)))
}
