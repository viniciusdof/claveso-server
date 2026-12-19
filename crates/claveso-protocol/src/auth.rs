//! Authentication DTOs.

use crate::Id;
use serde::{Deserialize, Serialize};

/// Credentials exchanged for a per-device Bearer token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SignInRequest {
    /// Username (case-insensitive).
    pub username: String,
    /// Password.
    pub password: String,
    /// Device display name, e.g. `Pixel 9`; at most 100 characters.
    pub device_name: String,
}

impl std::fmt::Debug for SignInRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignInRequest")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("device_name", &self.device_name)
            .finish()
    }
}

/// Issued device token and the authenticated user.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SignInResponse {
    /// Bearer token; returned only once.
    pub token: String,
    /// Device the token is bound to.
    pub device_id: Id,
    /// Authenticated user.
    pub user: CurrentUser,
}

impl std::fmt::Debug for SignInResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignInResponse")
            .field("token", &"<redacted>")
            .field("device_id", &self.device_id)
            .field("user", &self.user)
            .finish()
    }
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
    /// The device behind this request's token.
    pub device_id: Id,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_never_contains_secrets() {
        let request = SignInRequest {
            username: "alice".to_owned(),
            password: "hunter2-secret".to_owned(),
            device_name: "phone".to_owned(),
        };
        let response = SignInResponse {
            token: "claveso_secret-token".to_owned(),
            device_id: Id::from(1),
            user: CurrentUser {
                id: Id::from(1),
                username: "alice".to_owned(),
                is_admin: false,
                device_id: Id::from(1),
            },
        };

        assert!(!format!("{request:?}").contains("hunter2-secret"));
        assert!(!format!("{response:?}").contains("secret-token"));
    }
}
