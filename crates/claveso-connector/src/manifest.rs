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
    /// Album artwork candidates.
    Artwork,
    /// Artist image candidates.
    ArtistArtwork,
    /// Similar artists, similar tracks and top tracks.
    Similarity,
}

impl Capability {
    /// Every capability, in display order.
    pub const ALL: [Self; 7] = [
        Self::Listens,
        Self::Lyrics,
        Self::ArtistMetadata,
        Self::AlbumMetadata,
        Self::Artwork,
        Self::ArtistArtwork,
        Self::Similarity,
    ];

    /// The stable identifier stored in the database and sent over the API.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Listens => "listens",
            Self::Lyrics => "lyrics",
            Self::ArtistMetadata => "artist_metadata",
            Self::AlbumMetadata => "album_metadata",
            Self::Artwork => "artwork",
            Self::ArtistArtwork => "artist_artwork",
            Self::Similarity => "similarity",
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
    /// Checks the id shape and the display name.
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
        if !(MIN_REQUEST_INTERVAL_MS..=MAX_REQUEST_INTERVAL_MS)
            .contains(&self.network.min_interval_ms)
        {
            return Err("min_interval_ms is out of range");
        }
        Ok(())
    }

    /// Whether the connector advertises `capability`.
    pub fn supports(&self, capability: Capability) -> bool {
        self.capabilities.contains(&capability)
    }
}

/// Shortest spacing a connector or an admin may ask for.
pub const MIN_REQUEST_INTERVAL_MS: u32 = 200;
/// Longest spacing a connector or an admin may ask for.
pub const MAX_REQUEST_INTERVAL_MS: u32 = 10_000;

/// What a connector may do through the network gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkPolicy {
    /// Exact hosts or `*.suffix` wildcards, e.g. `["api.listenbrainz.org"]`.
    pub allowed_hosts: Vec<String>,
    /// Default spacing between requests, honoring the service's rules; admins may change it.
    pub min_interval_ms: u32,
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

    /// Remote artist and album metadata, when advertised.
    fn metadata(&self) -> Option<&dyn MetadataSource> {
        None
    }

    /// Remote album artwork, when advertised.
    fn artwork(&self) -> Option<&dyn ArtworkSource> {
        None
    }

    /// Remote artist images, when advertised.
    fn artist_artwork(&self) -> Option<&dyn ArtistArtworkSource> {
        None
    }

    /// Similar artists and tracks, when advertised.
    fn similarity(&self) -> Option<&dyn SimilaritySource> {
        None
    }

    /// Account linking, when advertised.
    fn account(&self) -> Option<&dyn AccountLinker> {
        None
    }
}

use crate::account::AccountLinker;
use crate::types::{
    ArtistArtworkSource, ArtworkSource, ListenSink, LyricsSource, MetadataSource, SimilaritySource,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigSchema;

    fn manifest(api_version: u32) -> Manifest {
        Manifest {
            id: "test".to_owned(),
            name: "Test".to_owned(),
            version: "0.1.0".to_owned(),
            api_version,
            description: String::new(),
            homepage: None,
            capabilities: Vec::new(),
            network: NetworkPolicy {
                allowed_hosts: Vec::new(),
                min_interval_ms: MIN_REQUEST_INTERVAL_MS,
            },
            server_config: ConfigSchema { fields: Vec::new() },
            user_config: ConfigSchema { fields: Vec::new() },
            account: AccountKind::None,
        }
    }

    #[test]
    fn the_request_interval_stays_in_range() {
        for (interval, valid) in [
            (MIN_REQUEST_INTERVAL_MS - 1, false),
            (MIN_REQUEST_INTERVAL_MS, true),
            (MAX_REQUEST_INTERVAL_MS, true),
            (MAX_REQUEST_INTERVAL_MS + 1, false),
        ] {
            let mut manifest = manifest(crate::CONNECTOR_API_VERSION);
            manifest.network.min_interval_ms = interval;
            assert_eq!(manifest.validate().is_ok(), valid, "{interval}");
        }
    }

    #[test]
    fn a_version_mismatch_is_not_a_validation_error() {
        assert!(
            manifest(crate::CONNECTOR_API_VERSION + 1)
                .validate()
                .is_ok()
        );
        assert_eq!(
            manifest(crate::CONNECTOR_API_VERSION + 1).api_version,
            crate::CONNECTOR_API_VERSION + 1
        );
    }

    #[test]
    fn ids_are_lowercase_and_names_are_required() {
        let mut bad_id = manifest(crate::CONNECTOR_API_VERSION);
        bad_id.id = "Test".to_owned();
        assert!(bad_id.validate().is_err());
        let mut no_name = manifest(crate::CONNECTOR_API_VERSION);
        no_name.name.clear();
        assert!(no_name.validate().is_err());
    }
}
