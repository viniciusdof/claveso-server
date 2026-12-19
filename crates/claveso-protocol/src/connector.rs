//! Connector discovery and account DTOs.

use serde::{Deserialize, Serialize};

/// A connector capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ConnectorCapability {
    /// Listens and now playing.
    Listens,
    /// Remote lyrics.
    Lyrics,
    /// Artist metadata.
    ArtistMetadata,
    /// Album metadata.
    AlbumMetadata,
    /// Album artwork.
    Artwork,
    /// Artist images.
    ArtistArtwork,
    /// Similar artists, similar tracks and top tracks.
    Similarity,
}

/// How a user links an account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConnectorAccountKind {
    /// No account needed.
    None,
    /// Paste a token.
    Token {
        /// Where the user finds the token.
        help: String,
    },
    /// Redirect to the service and back.
    OAuth,
}

/// Input type of a connector setting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConnectorFieldKind {
    /// Free text.
    Text,
    /// Secret text; never returned again.
    Secret,
    /// Checkbox.
    Bool,
    /// Whole number with optional bounds.
    Integer {
        /// Smallest accepted value.
        min: Option<i64>,
        /// Largest accepted value.
        max: Option<i64>,
    },
    /// One of a fixed list.
    Select {
        /// Allowed options.
        options: Vec<ConnectorOption>,
    },
    /// Absolute URL.
    Url,
}

/// One option of a select field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ConnectorOption {
    /// Stored value.
    pub value: String,
    /// Label shown to the user.
    pub label: String,
}

/// One setting a connector declares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ConnectorField {
    /// Stable key.
    pub key: String,
    /// Form label.
    pub label: String,
    /// One-line help.
    pub help: Option<String>,
    /// Input type.
    pub kind: ConnectorFieldKind,
    /// Whether a value must be present.
    pub required: bool,
    /// Value used when missing.
    pub default: Option<serde_json::Value>,
}

/// An enabled connector, as clients see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ConnectorInfo {
    /// Stable id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Connector version.
    pub version: String,
    /// One-line description.
    pub description: String,
    /// Implemented capabilities.
    pub capabilities: Vec<ConnectorCapability>,
    /// How a user links an account.
    pub account: ConnectorAccountKind,
    /// Per-user settings.
    pub user_config: Vec<ConnectorField>,
}

/// A connector advertised by `GET /api/v1/info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct EnabledConnector {
    /// Stable id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Implemented capabilities.
    pub capabilities: Vec<ConnectorCapability>,
}

/// Status of a user's linked account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ConnectionStatus {
    /// Credentials are present and usable.
    Linked,
    /// Credentials cannot be used until the user links again.
    NeedsRelink,
}

/// One account a user has linked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Connection {
    /// Connector id.
    pub connector_id: String,
    /// Name returned by the service.
    pub external_name: Option<String>,
    /// Whether the account can be used.
    pub status: ConnectionStatus,
    /// Whether listens are sent to this account.
    pub send_listens: bool,
    /// Per-user settings.
    pub settings: serde_json::Value,
    /// Link time, in Unix milliseconds.
    pub linked_at: i64,
    /// Last failure shown to the user.
    pub last_error: Option<String>,
}

/// Changes to one linked account; absent fields are left alone.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UpdateConnectionRequest {
    /// A token to link or relink the account.
    pub token: Option<String>,
    /// Replacement per-user settings.
    pub settings: Option<serde_json::Value>,
    /// Whether listens are sent to this account.
    pub send_listens: Option<bool>,
}

impl std::fmt::Debug for UpdateConnectionRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateConnectionRequest")
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("settings", &self.settings)
            .field("send_listens", &self.send_listens)
            .finish()
    }
}

/// The service URL an OAuth user must visit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AuthorizeResponse {
    /// Absolute service URL.
    pub url: String,
}
