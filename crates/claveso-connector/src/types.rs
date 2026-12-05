//! Capability DTOs and traits.

use serde::{Deserialize, Serialize};

use crate::context::Host;
use crate::outcome::Outcome;

/// A track as seen by a connector, canonical IDs first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackRef {
    /// Track title.
    pub title: String,
    /// Track artist.
    pub artist: String,
    /// Album title.
    pub album: Option<String>,
    /// Duration in milliseconds.
    pub duration_ms: i64,
    /// `MusicBrainz` recording id, when known.
    pub musicbrainz_recording_id: Option<String>,
    /// International Standard Recording Code, when known.
    pub isrc: Option<String>,
    /// Track number within its disc.
    pub track_number: Option<u32>,
}

/// A track that started playing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NowPlaying {
    /// The track.
    pub track: TrackRef,
    /// Start time in Unix milliseconds.
    pub started_at_ms: i64,
}

/// One completed listen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listen {
    /// The track.
    pub track: TrackRef,
    /// Listen time in Unix milliseconds.
    pub listened_at_ms: i64,
    /// How much of the track was heard.
    pub listened_ms: i64,
}

/// What a service accepted from a batch of listens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ListenReport {
    /// Listens the service accepted.
    pub accepted: usize,
    /// Listens the service rejected permanently.
    pub rejected: usize,
}

/// The linked account handed to a capability call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    /// Display name returned by the service.
    pub external_name: Option<String>,
    /// The decrypted credential, e.g. a token.
    pub credentials: String,
    /// Per-user settings from the manifest schema.
    pub settings: serde_json::Value,
}

/// A submitted or now-playing listen.
#[async_trait::async_trait]
pub trait ListenSink: Send + Sync {
    /// Reports the track that started playing; best effort.
    async fn now_playing(
        &self,
        cx: &dyn Host,
        account: &Account,
        now_playing: NowPlaying,
    ) -> Outcome<()>;

    /// Submits completed listens.
    async fn submit(
        &self,
        cx: &dyn Host,
        account: &Account,
        listens: &[Listen],
    ) -> Outcome<ListenReport>;
}

/// A lookup request for remote lyrics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsQuery {
    /// Track title.
    pub title: String,
    /// Track artist.
    pub artist: String,
    /// Album title.
    pub album: Option<String>,
    /// Duration in milliseconds, used for matching.
    pub duration_ms: i64,
}

/// One result from a lyrics search, for the user to pick.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsCandidate {
    /// Source-specific identifier, passed back to [`LyricsSource::fetch`].
    pub remote_id: String,
    /// Track title.
    pub title: String,
    /// Track artist.
    pub artist: String,
    /// Whether the candidate has synced lines.
    pub synced: bool,
    /// Match confidence, 0 to 100.
    pub score: u8,
}

/// Fetched lyrics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lyrics {
    /// Plain text, or LRC text when `synced`.
    pub body: String,
    /// Whether `body` carries timestamps.
    pub synced: bool,
}

/// A source of remote lyrics.
#[async_trait::async_trait]
pub trait LyricsSource: Send + Sync {
    /// Searches candidates for a track.
    async fn search(&self, cx: &dyn Host, query: LyricsQuery) -> Outcome<Vec<LyricsCandidate>>;

    /// Fetches one candidate by its source id.
    async fn fetch(&self, cx: &dyn Host, remote_id: &str) -> Outcome<Lyrics>;
}
