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

/// An external identifier found for an artist or album.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalId {
    /// Provider namespace, e.g. `lastfm` or `musicbrainz`.
    pub namespace: String,
    /// Value inside that namespace.
    pub value: String,
}

/// A remote artist lookup, canonical IDs first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtistQuery {
    /// Artist name.
    pub name: String,
    /// `MusicBrainz` artist id, when known.
    pub musicbrainz_id: Option<String>,
}

/// Remote artist metadata; absent fields are not known.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ArtistMetadata {
    /// `MusicBrainz` artist id.
    pub musicbrainz_id: Option<String>,
    /// Short biography.
    pub bio: Option<String>,
    /// Canonical page.
    pub url: Option<String>,
    /// External identifiers found for the artist.
    pub external_ids: Vec<ExternalId>,
}

/// A remote album lookup, canonical IDs first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumQuery {
    /// Album artist.
    pub artist: String,
    /// Album title.
    pub title: String,
    /// `MusicBrainz` release id, when known.
    pub musicbrainz_release_id: Option<String>,
    /// `MusicBrainz` release group id, when known.
    pub musicbrainz_release_group_id: Option<String>,
}

/// Remote album metadata; absent fields are not known.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AlbumMetadata {
    /// `MusicBrainz` release id.
    pub musicbrainz_release_id: Option<String>,
    /// `MusicBrainz` release group id.
    pub musicbrainz_release_group_id: Option<String>,
    /// Short description or wiki text.
    pub description: Option<String>,
    /// Canonical page.
    pub url: Option<String>,
    /// External identifiers found for the album.
    pub external_ids: Vec<ExternalId>,
}

/// A remote album artwork lookup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtworkQuery {
    /// Album artist.
    pub artist: String,
    /// Album title.
    pub title: String,
    /// `MusicBrainz` release id, when known.
    pub musicbrainz_release_id: Option<String>,
    /// `MusicBrainz` release group id, when known.
    pub musicbrainz_release_group_id: Option<String>,
}

/// An artist to resolve on a service, canonical IDs first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtistLookup {
    /// Artist name.
    pub name: String,
    /// `MusicBrainz` artist id, when known.
    pub musicbrainz_id: Option<String>,
    /// ISRCs of a few of the artist's tracks, as tagged.
    pub isrcs: Vec<String>,
}

/// One artwork URL from a connector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtworkCandidate {
    /// HTTPS URL the host may download.
    pub url: String,
    /// Match confidence, 0 to 100.
    pub score: u8,
}

/// A source of remote artist and album metadata.
#[async_trait::async_trait]
pub trait MetadataSource: Send + Sync {
    /// Looks up an artist.
    async fn artist(&self, cx: &dyn Host, query: ArtistQuery) -> Outcome<ArtistMetadata>;

    /// Looks up an album.
    async fn album(&self, cx: &dyn Host, query: AlbumQuery) -> Outcome<AlbumMetadata>;
}

/// A source of remote album artwork.
#[async_trait::async_trait]
pub trait ArtworkSource: Send + Sync {
    /// Returns artwork candidates for an album.
    async fn album_artwork(
        &self,
        cx: &dyn Host,
        query: ArtworkQuery,
    ) -> Outcome<Vec<ArtworkCandidate>>;
}

/// A source of remote artist images.
#[async_trait::async_trait]
pub trait ArtistArtworkSource: Send + Sync {
    /// Returns image candidates for an artist.
    async fn artist_images(
        &self,
        cx: &dyn Host,
        query: ArtistLookup,
    ) -> Outcome<Vec<ArtworkCandidate>>;
}

/// An artist a service considers similar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimilarArtist {
    /// Artist name.
    pub name: String,
    /// `MusicBrainz` artist id, when known.
    pub musicbrainz_id: Option<String>,
}

/// A track a service relates to an artist or another track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelatedTrack {
    /// Track title.
    pub title: String,
    /// Track artist.
    pub artist: String,
    /// `MusicBrainz` recording id, when known.
    pub musicbrainz_recording_id: Option<String>,
}

/// A source of similar artists and tracks; every list is best first.
#[async_trait::async_trait]
pub trait SimilaritySource: Send + Sync {
    /// Returns artists similar to an artist.
    async fn similar_artists(
        &self,
        cx: &dyn Host,
        artist: ArtistLookup,
    ) -> Outcome<Vec<SimilarArtist>>;

    /// Returns an artist's most popular tracks.
    async fn top_tracks(&self, cx: &dyn Host, artist: ArtistLookup) -> Outcome<Vec<RelatedTrack>>;

    /// Returns tracks similar to a track; services without them keep the default.
    async fn similar_tracks(&self, _cx: &dyn Host, _track: TrackRef) -> Outcome<Vec<RelatedTrack>> {
        Outcome::NotFound
    }
}
