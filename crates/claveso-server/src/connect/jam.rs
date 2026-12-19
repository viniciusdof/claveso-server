use claveso_protocol::{Id, MemberRole, SessionChange, SessionMember, SessionState};
use thiserror::Error;

use super::machine::revise;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum JamError {
    #[error("only the session owner can do this")]
    NotOwner,

    #[error("you cannot invite yourself")]
    SelfInvite,

    #[error("the owner role cannot be given away")]
    OwnerRole,

    #[error("{0} is already in the session")]
    AlreadyMember(String),

    #[error("that user is not in the session")]
    NotMember,

    #[error("no user with that name")]
    UnknownUser,

    #[error("too many invitations")]
    TooManyInvitations(std::time::Duration),

    #[error("invitation not found")]
    InvitationNotFound,

    #[error("the invitation expired or its session is over")]
    InvitationGone,

    #[error("end your own Jam before joining another")]
    HostingJam,

    #[error("you are not a guest in another user's session")]
    NotGuest,

    #[error("the server could not change the session")]
    Internal,
}

impl JamError {
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotOwner => "forbidden",
            Self::SelfInvite => "self_invite",
            Self::OwnerRole => "owner_role",
            Self::AlreadyMember(_) => "already_member",
            Self::NotMember => "not_member",
            Self::UnknownUser => "unknown_user",
            Self::TooManyInvitations(_) => "rate_limited",
            Self::InvitationNotFound => "not_found",
            Self::InvitationGone => "invitation_gone",
            Self::HostingJam => "hosting_jam",
            Self::NotGuest => "not_guest",
            Self::Internal => "internal",
        }
    }
}

type Revised = (SessionState, Vec<SessionChange>);

#[must_use]
pub fn role_of(state: &SessionState, user_id: Id) -> Option<MemberRole> {
    state
        .members
        .iter()
        .find(|member| member.user_id == user_id)
        .map(|member| member.role)
}

#[must_use]
pub fn owner(state: &SessionState) -> Option<&SessionMember> {
    state
        .members
        .first()
        .filter(|member| member.role == MemberRole::Owner)
}

#[must_use]
pub fn has_guests(state: &SessionState) -> bool {
    state.members.len() > 1
}

pub fn check_invite(
    state: &SessionState,
    actor: Id,
    invitee: &SessionMember,
) -> Result<(), JamError> {
    require_owner(state, actor)?;
    if invitee.user_id == actor {
        return Err(JamError::SelfInvite);
    }
    if invitee.role == MemberRole::Owner {
        return Err(JamError::OwnerRole);
    }
    if role_of(state, invitee.user_id).is_some() {
        return Err(JamError::AlreadyMember(invitee.username.clone()));
    }
    Ok(())
}

pub fn join(state: &SessionState, member: SessionMember) -> Result<Revised, JamError> {
    if member.role == MemberRole::Owner || owner(state).is_none() {
        return Err(JamError::OwnerRole);
    }
    if role_of(state, member.user_id).is_some() {
        return Err(JamError::AlreadyMember(member.username));
    }
    let mut next = state.clone();
    next.members.push(member);
    Ok(revise(state, next))
}

pub fn set_role(
    state: &SessionState,
    actor: Id,
    user_id: Id,
    role: MemberRole,
) -> Result<Revised, JamError> {
    require_owner(state, actor)?;
    if role == MemberRole::Owner || user_id == actor {
        return Err(JamError::OwnerRole);
    }
    let mut next = state.clone();
    let member = next
        .members
        .iter_mut()
        .find(|member| member.user_id == user_id)
        .ok_or(JamError::NotMember)?;
    member.role = role;
    Ok(revise(state, next))
}

/// The owner removes a guest, or a guest leaves; the owner never leaves their own session.
pub fn remove(state: &SessionState, actor: Id, user_id: Id) -> Result<Revised, JamError> {
    let is_owner = owner(state).is_some_and(|owner| owner.user_id == actor);
    if user_id == actor && is_owner {
        return Err(JamError::NotGuest);
    }
    if user_id != actor && !is_owner {
        return Err(JamError::NotOwner);
    }
    if role_of(state, user_id).is_none() {
        return Err(if user_id == actor {
            JamError::NotGuest
        } else {
            JamError::NotMember
        });
    }
    let mut next = state.clone();
    next.members.retain(|member| member.user_id != user_id);
    Ok(revise(state, next))
}

fn require_owner(state: &SessionState, actor: Id) -> Result<(), JamError> {
    if owner(state).is_some_and(|owner| owner.user_id == actor) {
        Ok(())
    } else {
        Err(JamError::NotOwner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(id: i64, role: MemberRole) -> SessionMember {
        SessionMember {
            user_id: Id::from(id),
            username: format!("user{id}"),
            role,
        }
    }

    fn alone() -> SessionState {
        SessionState {
            members: vec![member(1, MemberRole::Owner)],
            ..SessionState::default()
        }
    }

    fn owner_id() -> Id {
        Id::from(1)
    }

    #[test]
    fn only_the_owner_invites_and_only_new_users_as_guests() {
        let state = alone();
        let bob = member(2, MemberRole::Controller);
        assert_eq!(check_invite(&state, owner_id(), &bob), Ok(()));
        assert_eq!(
            check_invite(&state, Id::from(2), &bob),
            Err(JamError::NotOwner)
        );
        assert_eq!(
            check_invite(&state, owner_id(), &member(1, MemberRole::Controller)),
            Err(JamError::SelfInvite)
        );
        assert_eq!(
            check_invite(&state, owner_id(), &member(2, MemberRole::Owner)),
            Err(JamError::OwnerRole)
        );
        let (joined, changes) = join(&state, bob.clone()).unwrap();
        assert_eq!(joined.seq, state.seq + 1);
        assert!(matches!(changes[..], [SessionChange::Members { .. }]));
        assert!(has_guests(&joined));
        assert_eq!(
            check_invite(&joined, owner_id(), &bob),
            Err(JamError::AlreadyMember("user2".to_owned()))
        );
        assert_eq!(
            join(&SessionState::default(), bob),
            Err(JamError::OwnerRole),
            "a standby session has no owner to join"
        );
    }

    #[test]
    fn the_owner_sets_roles_but_never_hands_over_ownership() {
        let (state, _) = join(&alone(), member(2, MemberRole::Controller)).unwrap();
        let (demoted, _) =
            set_role(&state, owner_id(), Id::from(2), MemberRole::Contributor).unwrap();
        assert_eq!(
            role_of(&demoted, Id::from(2)),
            Some(MemberRole::Contributor)
        );
        assert_eq!(
            set_role(&state, Id::from(2), Id::from(2), MemberRole::Controller),
            Err(JamError::NotOwner)
        );
        assert_eq!(
            set_role(&state, owner_id(), Id::from(2), MemberRole::Owner),
            Err(JamError::OwnerRole)
        );
        assert_eq!(
            set_role(&state, owner_id(), owner_id(), MemberRole::Contributor),
            Err(JamError::OwnerRole)
        );
        assert_eq!(
            set_role(&state, owner_id(), Id::from(9), MemberRole::Contributor),
            Err(JamError::NotMember)
        );
    }

    #[test]
    fn guests_leave_or_are_removed_but_the_owner_stays() {
        let (state, _) = join(&alone(), member(2, MemberRole::Controller)).unwrap();
        let (state, _) = join(&state, member(3, MemberRole::Contributor)).unwrap();
        let (left, _) = remove(&state, Id::from(2), Id::from(2)).unwrap();
        assert_eq!(left.members.len(), 2);
        let (kicked, _) = remove(&state, owner_id(), Id::from(3)).unwrap();
        assert_eq!(role_of(&kicked, Id::from(3)), None);
        assert_eq!(
            remove(&state, Id::from(2), Id::from(3)),
            Err(JamError::NotOwner)
        );
        assert_eq!(
            remove(&state, owner_id(), owner_id()),
            Err(JamError::NotGuest)
        );
        assert_eq!(
            remove(&state, Id::from(9), Id::from(9)),
            Err(JamError::NotGuest)
        );
        assert_eq!(
            remove(&state, owner_id(), Id::from(9)),
            Err(JamError::NotMember)
        );
    }
}
