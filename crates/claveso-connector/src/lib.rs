//! Public contract implemented by Claveso connectors.
#![deny(missing_docs)]
#![allow(
    clippy::must_use_candidate,
    clippy::missing_errors_doc,
    clippy::module_name_repetitions,
    reason = "a public contract: one line of documentation per item, no long prose"
)]

pub mod account;
pub mod config;
pub mod context;
pub mod http;
pub mod manifest;
pub mod outcome;
pub mod types;

pub use account::{AccountLinker, LinkedAccount};
pub use async_trait::async_trait;
pub use config::{
    ConfigField, ConfigFieldError, ConfigFieldKind, ConfigOption, ConfigSchema, ConfigValues,
};
pub use context::{Host, LogLevel};
pub use http::{HttpMethod, HttpRequest, HttpResponse};
pub use manifest::{
    AccountKind, Capability, Connector, MAX_REQUEST_INTERVAL_MS, MIN_REQUEST_INTERVAL_MS, Manifest,
    NetworkPolicy,
};
pub use outcome::Outcome;
pub use types::{
    Account, AlbumMetadata, AlbumQuery, ArtistArtworkSource, ArtistLookup, ArtistMetadata,
    ArtistQuery, ArtworkCandidate, ArtworkQuery, ArtworkSource, ExternalId, Listen, ListenReport,
    ListenSink, Lyrics, LyricsCandidate, LyricsQuery, LyricsSource, MetadataSource, NowPlaying,
    RelatedTrack, SimilarArtist, SimilaritySource, TrackRef,
};

/// Contract version; the host loads only connectors that report it.
pub const CONNECTOR_API_VERSION: u32 = 1;
