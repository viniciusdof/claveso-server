//! Authentication DTOs.

use crate::Id;
use serde::{Deserialize, Serialize};

/// Credentials exchanged for a per-device Bearer token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LoginRequest {
    /// Username (case-insensitive).
    pub username: String,
    /// Account password.
    pub password: String,
    /// Device display name, e.g. `Pixel 9`; at most 100 characters.
    pub device_name: String,
}

impl std::fmt::Debug for LoginRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginRequest")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("device_name", &self.device_name)
            .finish()
    }
}

/// Issued device token and the authenticated user.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LoginResponse {
    /// Bearer token; returned only once.
    pub token: String,
    /// Device the token is bound to.
    pub device_id: Id,
    /// Authenticated user.
    pub user: CurrentUser,
}

impl std::fmt::Debug for LoginResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginResponse")
            .field("token", &"<redacted>")
            .field("device_id", &self.device_id)
            .field("user", &self.user)
            .finish()
    }
}

/// New profile values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UpdateProfileRequest {
    /// New username (case-insensitive, unique); 1 to 100 characters.
    pub username: String,
}

/// Replaces the user's password.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ChangePasswordRequest {
    /// The password in use now.
    pub current_password: String,
    /// The new password.
    pub new_password: String,
}

impl std::fmt::Debug for ChangePasswordRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChangePasswordRequest")
            .finish_non_exhaustive()
    }
}

/// A device holding an active token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Device {
    /// Device id.
    pub id: Id,
    /// Display name given at login.
    pub name: String,
    /// Login time, in Unix milliseconds.
    pub created_at: i64,
    /// Last request, in Unix milliseconds, updated at most every 5 minutes.
    pub last_seen_at: Option<i64>,
    /// Whether this is the device making the request.
    pub current: bool,
}

/// The user a request is authenticated as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CurrentUser {
    /// User id.
    pub id: Id,
    /// Username.
    pub username: String,
    /// Whether the user can administer the server.
    pub is_admin: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_never_contains_secrets() {
        let request = LoginRequest {
            username: "alice".to_owned(),
            password: "hunter2-secret".to_owned(),
            device_name: "phone".to_owned(),
        };
        let response = LoginResponse {
            token: "claveso_secret-token".to_owned(),
            device_id: Id::from(1),
            user: CurrentUser {
                id: Id::from(1),
                username: "alice".to_owned(),
                is_admin: false,
            },
        };

        assert!(!format!("{request:?}").contains("hunter2-secret"));
        assert!(!format!("{response:?}").contains("secret-token"));
    }
}
