//! Connector declaration and capabilities.

use serde::{Deserialize, Serialize};

/// One service capability, advertised in the manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Submitting listens and now playing.
    Listens,
    /// Remote lyrics.
    Lyrics,
    /// Artist metadata.
    ArtistMetadata,
    /// Album metadata.
    AlbumMetadata,
    /// Artwork candidates.
    Artwork,
}

impl Capability {
    /// Every capability, in display order.
    pub const ALL: [Self; 5] = [
        Self::Listens,
        Self::Lyrics,
        Self::ArtistMetadata,
        Self::AlbumMetadata,
        Self::Artwork,
    ];

    /// The stable identifier stored in the database and sent over the API.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Listens => "listens",
            Self::Lyrics => "lyrics",
            Self::ArtistMetadata => "artist_metadata",
            Self::AlbumMetadata => "album_metadata",
            Self::Artwork => "artwork",
        }
    }

    /// Parses the stable identifier.
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|capability| capability.as_str() == value)
    }
}

/// A connector's declaration, read by the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// Stable lowercase id, e.g. `listenbrainz`.
    pub id: String,
    /// Display name.
    pub name: String,
    /// The connector's own version.
    pub version: String,
    /// Contract version; must equal [`crate::CONNECTOR_API_VERSION`].
    pub api_version: u32,
    /// One-line description.
    pub description: String,
    /// Project or documentation URL.
    pub homepage: Option<String>,
    /// Implemented capabilities.
    pub capabilities: Vec<Capability>,
    /// Outbound hosts this connector may reach.
    pub network: NetworkPolicy,
    /// Server-level settings, rendered as a form.
    pub server_config: crate::config::ConfigSchema,
    /// Per-user settings, rendered as a form.
    pub user_config: crate::config::ConfigSchema,
    /// How a user links their account.
    pub account: AccountKind,
}

impl Manifest {
    /// Checks the id shape and the contract version.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.id.is_empty()
            || self.id.len() > 64
            || !self.id.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
            })
        {
            return Err("connector id must be 1 to 64 lowercase letters, digits, `_` or `-`");
        }
        if self.name.is_empty() {
            return Err("connector name must not be empty");
        }
        if self.api_version != crate::CONNECTOR_API_VERSION {
            return Err("connector api_version does not match the host");
        }
        Ok(())
    }

    /// Whether the connector advertises `capability`.
    pub fn supports(&self, capability: Capability) -> bool {
        self.capabilities.contains(&capability)
    }
}

/// The hosts a connector may call through the network gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkPolicy {
    /// Exact hosts or `*.suffix` wildcards, e.g. `["api.listenbrainz.org"]`.
    pub allowed_hosts: Vec<String>,
}

/// How a user links an account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AccountKind {
    /// No account needed.
    None,
    /// The user pastes a token.
    Token {
        /// Where the user finds the token.
        help: String,
    },
    /// The user is sent to the service and comes back with a code.
    OAuth,
}

/// A connector implementation.
#[async_trait::async_trait]
pub trait Connector: Send + Sync {
    /// The connector's declaration.
    fn manifest(&self) -> &Manifest;

    /// Listens and now playing, when advertised.
    fn listens(&self) -> Option<&dyn ListenSink> {
        None
    }

    /// Remote lyrics, when advertised.
    fn lyrics(&self) -> Option<&dyn LyricsSource> {
        None
    }

    /// Account linking, when advertised.
    fn account(&self) -> Option<&dyn AccountLinker> {
        None
    }
}

use crate::account::AccountLinker;
use crate::types::ListenSink;
use crate::types::LyricsSource;
