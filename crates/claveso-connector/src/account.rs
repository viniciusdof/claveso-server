//! Account linking methods.

use crate::context::Host;
use crate::outcome::Outcome;

/// An account linked by the service.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LinkedAccount {
    /// Display name shown back to the user.
    pub external_name: Option<String>,
    /// Credential blob, encrypted by the host before storage.
    pub credentials: String,
}

/// Account linking methods of a connector.
#[async_trait::async_trait]
pub trait AccountLinker: Send + Sync {
    /// Verifies a pasted token and returns the linked account.
    async fn validate_token(&self, cx: &dyn Host, token: &str) -> Outcome<LinkedAccount>;

    /// Builds the service URL the user is sent to. Put the state in the callback path as `/callback/{state}`.
    fn authorize_url(&self, cx: &dyn Host, state: &str, callback: &str) -> Outcome<String>;

    /// Exchanges the callback code for credentials.
    async fn complete_oauth(&self, cx: &dyn Host, code: &str) -> Outcome<LinkedAccount>;
}
