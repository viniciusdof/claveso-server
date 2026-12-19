//! Catalog DTOs: artists, albums, tracks and search.

use crate::Id;
use serde::{Deserialize, Serialize};

/// An artist reference inside an album or track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ArtistRef {
    /// Artist id.
    pub id: Id,
    /// Display name.
    pub name: String,
}

/// How an artist took part in a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Track artist.
    Artist,
    /// Album artist.
    AlbumArtist,
    /// Composer or writer.
    Composer,
    /// Lyricist.
    Lyricist,
    /// Conductor.
    Conductor,
    /// Arranger.
    Arranger,
    /// Producer.
    Producer,
    /// Recording engineer.
    Engineer,
    /// Mix engineer.
    Mixer,
    /// DJ mixer.
    DjMixer,
    /// Remixer.
    Remixer,
    /// Director.
    Director,
    /// Performer, usually with an instrument.
    Performer,
}

impl Role {
    /// The `snake_case` name used on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Artist => "artist",
            Self::AlbumArtist => "album_artist",
            Self::Composer => "composer",
            Self::Lyricist => "lyricist",
            Self::Conductor => "conductor",
            Self::Arranger => "arranger",
            Self::Producer => "producer",
            Self::Engineer => "engineer",
            Self::Mixer => "mixer",
            Self::DjMixer => "dj_mixer",
            Self::Remixer => "remixer",
            Self::Director => "director",
            Self::Performer => "performer",
        }
    }
}

/// A credited participant other than the track artists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Credit {
    /// Role in the track.
    pub role: Role,
    /// Instrument or voice, for performers.
    pub instrument: Option<String>,
    /// The credited artist.
    pub artist: ArtistRef,
}

/// An album reference inside a track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AlbumRef {
    /// Album id.
    pub id: Id,
    /// Album title.
    pub title: String,
    /// Whether `GET /api/v1/albums/{id}/cover` has an image.
    pub has_cover: bool,
}

/// An artist with at least one available track or album the user can access.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Artist {
    /// Artist id.
    pub id: Id,
    /// Display name.
    pub name: String,
    /// Name used for sorting, when tagged.
    pub sort_name: Option<String>,
    /// `MusicBrainz` artist id.
    pub musicbrainz_id: Option<String>,
    /// Whether `GET /api/v1/artists/{id}/image` has an image.
    pub has_image: bool,
    /// Whether the signed-in user favorited this artist.
    pub favorite: bool,
}

/// An artist with the albums they appear on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ArtistDetail {
    /// The artist.
    pub artist: Artist,
    /// Albums credited to the artist or containing their tracks, newest first.
    pub albums: Vec<Album>,
    /// Short biography from a connector, when known.
    pub bio: Option<String>,
    /// Canonical artist page from a connector, when known.
    pub url: Option<String>,
}

/// An album.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Album {
    /// Album id.
    pub id: Id,
    /// Library id.
    pub library_id: Id,
    /// Album title.
    pub title: String,
    /// Title used for sorting, when tagged.
    pub sort_title: Option<String>,
    /// Album artists, in tag order.
    pub artists: Vec<ArtistRef>,
    /// Release date as `YYYY`, `YYYY-MM` or `YYYY-MM-DD`.
    pub release_date: Option<String>,
    /// Whether the album is a compilation.
    pub is_compilation: bool,
    /// Whether `GET /api/v1/albums/{id}/cover` has an image.
    pub has_cover: bool,
    /// Number of available tracks.
    pub track_count: i64,
    /// Total duration of the available tracks, in milliseconds.
    pub duration_ms: i64,
    /// `MusicBrainz` release id.
    pub musicbrainz_release_id: Option<String>,
    /// `MusicBrainz` release group id.
    pub musicbrainz_release_group_id: Option<String>,
    /// Whether the signed-in user favorited this album.
    pub favorite: bool,
}

/// An album with its tracks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AlbumDetail {
    /// The album.
    pub album: Album,
    /// Available tracks, by disc and track number.
    pub tracks: Vec<Track>,
    /// Short description from a connector, when known.
    pub description: Option<String>,
    /// Canonical album page from a connector, when known.
    pub url: Option<String>,
}

/// A playable track.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Track {
    /// Track id.
    pub id: Id,
    /// Library id.
    pub library_id: Id,
    /// Track title.
    pub title: String,
    /// Track artists, in tag order.
    pub artists: Vec<ArtistRef>,
    /// Composers, producers, performers and other credits, by role.
    pub credits: Vec<Credit>,
    /// Album, when tagged.
    pub album: Option<AlbumRef>,
    /// Track number on its disc.
    pub track_number: Option<i64>,
    /// Tracks on its disc.
    pub track_total: Option<i64>,
    /// Disc number.
    pub disc_number: Option<i64>,
    /// Discs in the release.
    pub disc_total: Option<i64>,
    /// Title of its disc, such as `Live at Leeds`.
    pub disc_subtitle: Option<String>,
    /// Duration in milliseconds.
    pub duration_ms: i64,
    /// Container format, such as `flac` or `mp3`.
    pub format: String,
    /// Average bitrate in kbit/s.
    pub bitrate_kbps: Option<i64>,
    /// Sample rate in Hz.
    pub sample_rate_hz: Option<i64>,
    /// Bits per sample, for lossless formats.
    pub bit_depth: Option<i64>,
    /// Number of audio channels.
    pub channels: Option<i64>,
    /// Genres, alphabetically.
    pub genres: Vec<String>,
    /// International Standard Recording Code.
    pub isrc: Option<String>,
    /// `MusicBrainz` recording id.
    pub musicbrainz_recording_id: Option<String>,
    /// `MusicBrainz` track id.
    pub musicbrainz_track_id: Option<String>,
    /// Loudness normalization from the file's tags, else from analysis; `null` when neither has a track gain.
    pub replay_gain: Option<ReplayGain>,
    /// Whether local or cached remote lyrics exist for `GET /api/v1/tracks/{id}/lyrics`.
    pub has_lyrics: bool,
    /// Whether the signed-in user favorited this track.
    pub favorite: bool,
}

/// Track ids to look up in one request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct TrackBatchRequest {
    /// Up to 500 track ids.
    pub ids: Vec<Id>,
}

/// A track's lyrics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Lyrics {
    /// `embedded`, `sidecar`, or the remote connector id.
    pub source: String,
    /// The lines, timed or not.
    #[serde(flatten)]
    pub text: LyricsText,
}

/// One remote lyrics result, for a client to pick from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LyricsCandidate {
    /// Connector that returned the candidate.
    pub connector_id: String,
    /// Source-specific identifier, passed back to the connector.
    pub remote_id: String,
    /// Track title.
    pub title: String,
    /// Track artist.
    pub artist: String,
    /// Whether the candidate has synced lines.
    pub synced: bool,
    /// Match confidence, 0 to 100.
    pub score: u8,
    /// Signed proof that this candidate came from a search for this track; expires.
    pub token: String,
}

/// A remote lyrics candidate chosen by the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SaveRemoteLyrics {
    /// Token from the candidate this replaces.
    pub token: String,
}

/// Lyrics lines, with start times when synced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LyricsText {
    /// Timed lines, in time order.
    Synced {
        /// The lines.
        lines: Vec<SyncedLine>,
    },
    /// Untimed lines; empty ones separate verses.
    Plain {
        /// The lines.
        lines: Vec<String>,
    },
}

/// A lyrics line with its start time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SyncedLine {
    /// Start time, in milliseconds from the start of the track.
    pub start_ms: u64,
    /// The words; empty during instrumental parts.
    pub text: String,
}

/// `ReplayGain` 2.0 values, relative to -18 LUFS.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ReplayGain {
    /// Gain to apply to this track, in dB.
    pub track_gain_db: f64,
    /// Peak of this track, as a linear sample value where 1.0 is full scale; `null` when unknown (R128 tags carry none).
    pub track_peak: Option<f64>,
    /// Gain for album playback, from the tags or else from every track of the album; `null` until all are analyzed.
    pub album_gain_db: Option<f64>,
    /// Highest true peak across the album, as a linear sample value.
    pub album_peak: Option<f64>,
}

/// The shape of a track's audio, for drawing a seek bar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Waveform {
    /// 1000 peaks of the absolute amplitude, 0 to 255, spread evenly over the track.
    pub peaks: Vec<u8>,
}

/// One page of a list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Page<T> {
    /// Items on this page.
    pub items: Vec<T>,
    /// Number of items across all pages.
    pub total: i64,
    /// Index of the first item on this page.
    pub offset: i64,
    /// Maximum number of items per page.
    pub limit: i64,
}

/// Paging for a list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "openapi",
    derive(utoipa::IntoParams),
    into_params(parameter_in = Query)
)]
pub struct PageQuery {
    /// Index of the first item; defaults to 0.
    pub offset: Option<i64>,
    /// Items per page, 1 to 500; defaults to 50.
    pub limit: Option<i64>,
}

/// Catalog items related to an artist or track, best first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Related<T> {
    /// Items the user can play; the rest of what the sources returned is left out.
    pub items: Vec<T>,
    /// Ids of the connectors behind the items.
    pub sources: Vec<String>,
    /// Whether an enabled source has not answered yet, so asking again later may return more.
    pub pending: bool,
}

/// How many related items to return.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "openapi",
    derive(utoipa::IntoParams),
    into_params(parameter_in = Query)
)]
pub struct RelatedQuery {
    /// Maximum number of items, 1 to 500; defaults to 50.
    pub limit: Option<i64>,
}

/// Best matches for a search query, per kind.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SearchResults {
    /// Matching artists.
    pub artists: Vec<Artist>,
    /// Matching albums.
    pub albums: Vec<Album>,
    /// Matching tracks.
    pub tracks: Vec<Track>,
}

/// How album lists are ordered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum AlbumSort {
    /// By sort title.
    #[default]
    Title,
    /// By the first album artist's sort name.
    Artist,
    /// Newest release first.
    ReleaseDate,
    /// Most recently added first.
    Added,
    /// A different order on every request; page with `limit` only.
    Random,
}

/// Paging, filters and sort order for album lists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "openapi",
    derive(utoipa::IntoParams),
    into_params(parameter_in = Query)
)]
pub struct ListQuery {
    /// Only items from this library.
    pub library_id: Option<Id>,
    /// Only the user's favorites when `true`, only the rest when `false`; both when omitted.
    pub favorite: Option<bool>,
    /// Only albums with a track in this genre, at most 200 characters.
    pub genre: Option<String>,
    /// Only albums released in this year.
    pub year: Option<u16>,
    /// Only compilations when `true`, only the rest when `false`; both when omitted.
    pub compilation: Option<bool>,
    /// Order of the list; by sort title when omitted.
    pub sort: Option<AlbumSort>,
    /// Index of the first item; defaults to 0.
    pub offset: Option<i64>,
    /// Items per page, 1 to 500; defaults to 50.
    pub limit: Option<i64>,
}

/// Paging and filters for track lists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "openapi",
    derive(utoipa::IntoParams),
    into_params(parameter_in = Query)
)]
pub struct TrackListQuery {
    /// Only items from this library.
    pub library_id: Option<Id>,
    /// Only the user's favorites when `true`, only the rest when `false`; both when omitted.
    pub favorite: Option<bool>,
    /// Only tracks in this genre, at most 200 characters.
    pub genre: Option<String>,
    /// Only tracks released in this year.
    pub year: Option<u16>,
    /// Only compilations when `true`, only the rest when `false`; both when omitted.
    pub compilation: Option<bool>,
    /// Index of the first item; defaults to 0.
    pub offset: Option<i64>,
    /// Items per page, 1 to 500; defaults to 50.
    pub limit: Option<i64>,
}

/// Paging and filters for artist lists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "openapi",
    derive(utoipa::IntoParams),
    into_params(parameter_in = Query)
)]
pub struct ArtistListQuery {
    /// Only artists credited with this role; artists and album artists when omitted.
    pub role: Option<Role>,
    /// Only items from this library.
    pub library_id: Option<Id>,
    /// Only the user's favorites when `true`, only the rest when `false`; both when omitted.
    pub favorite: Option<bool>,
    /// Index of the first item; defaults to 0.
    pub offset: Option<i64>,
    /// Items per page, 1 to 500; defaults to 50.
    pub limit: Option<i64>,
}

/// Full-text search query.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "openapi",
    derive(utoipa::IntoParams),
    into_params(parameter_in = Query)
)]
pub struct SearchQuery {
    /// Words to look for in names and titles, at most 200 characters; each matches as a prefix.
    pub q: String,
    /// Only items from this library.
    pub library_id: Option<Id>,
    /// Index of the first result per kind; defaults to 0. Only the 1000 most recently added matches per kind are ranked, so results end there.
    pub offset: Option<i64>,
    /// Maximum results per kind, 1 to 100; defaults to 20.
    pub limit: Option<i64>,
}

/// What a favorite points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum FavoriteKind {
    /// A track.
    Track,
    /// An album.
    Album,
    /// An artist.
    Artist,
}

impl FavoriteKind {
    /// The name used in paths and stored kinds.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Track => "track",
            Self::Album => "album",
            Self::Artist => "artist",
        }
    }
}

/// One of the user's favorites, newest first.
#[allow(
    clippy::large_enum_variant,
    reason = "each variant carries the full item the client renders"
)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Favorite {
    /// A favorited track.
    Track {
        /// The track.
        track: Track,
    },
    /// A favorited album.
    Album {
        /// The album.
        album: Album,
    },
    /// A favorited artist.
    Artist {
        /// The artist.
        artist: Artist,
    },
}

/// Album cover or artist image size.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "openapi",
    derive(utoipa::IntoParams),
    into_params(parameter_in = Query)
)]
pub struct CoverQuery {
    /// Longest side in pixels, 256 or 512; the original image when omitted.
    pub size: Option<u32>,
}
