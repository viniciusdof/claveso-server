//! Listening rule DTOs.

use serde::{Deserialize, Serialize};

/// When a play counts as a listen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ListenRule {
    /// Tracks shorter than this never count.
    pub min_track_ms: u32,
    /// Share of the track that must be heard, in percent.
    pub percent: u32,
    /// Cap on the share above, in milliseconds; 0 means no cap.
    pub max_ms: u32,
}

/// The user's effective rule next to the server default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UserListenRule {
    /// The rule that applies to this user.
    pub rule: ListenRule,
    /// The server default other users inherit.
    pub server: ListenRule,
    /// Whether the user set their own rule.
    pub custom: bool,
}

/// A new rule for the caller; `null` restores the server default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SetListenRule {
    /// `None` inherits the server default.
    pub rule: Option<ListenRule>,
}
