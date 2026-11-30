//! Authentication DTOs.

use serde::{Deserialize, Serialize};

/// Credentials exchanged for a per-device Bearer token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LoginRequest {
    /// Username (case-insensitive).
    pub username: String,
    /// Account password.
    pub password: String,
    /// Human-readable name of the device the token is issued to (e.g. `Pixel 9`).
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
    /// Bearer token for `Authorization: Bearer <token>`. Shown only once; the
    /// server stores just its hash.
    pub token: String,
    /// Device the token belongs to; revoking the device revokes the token.
    pub device_id: String,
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

/// The user a request is authenticated as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CurrentUser {
    /// User id (UUID).
    pub id: String,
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
            device_id: "d1".to_owned(),
            user: CurrentUser {
                id: "u1".to_owned(),
                username: "alice".to_owned(),
                is_admin: false,
            },
        };

        assert!(!format!("{request:?}").contains("hunter2-secret"));
        assert!(!format!("{response:?}").contains("secret-token"));
    }
}
