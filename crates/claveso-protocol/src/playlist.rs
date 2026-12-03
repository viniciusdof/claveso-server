//! Playlist DTOs.

use crate::{Id, Track};
use serde::{Deserialize, Serialize};

/// A user's playlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Playlist {
    /// Playlist id.
    pub id: Id,
    /// Display name, 1 to 100 characters.
    pub name: String,
    /// Number of entries, available or not.
    pub track_count: i64,
    /// Total duration of the available entries, in milliseconds.
    pub duration_ms: i64,
    /// Bumped by every change; `test` it in a JSON Patch before editing by position.
    pub revision: i64,
    /// Creation time, in Unix milliseconds.
    pub created_at: i64,
    /// Last change, in Unix milliseconds.
    pub updated_at: i64,
}

/// A playlist with its entries in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PlaylistDetail {
    /// The playlist.
    pub playlist: Playlist,
    /// Entries in play order.
    pub entries: Vec<PlaylistEntry>,
}

/// One entry of a playlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PlaylistEntry {
    /// Index in the playlist, the `N` of `/tracks/N` in a JSON Patch.
    pub position: usize,
    /// Track id, kept even when the track is unavailable.
    pub track_id: Id,
    /// The track; `null` when its file is gone or its library is not accessible.
    pub track: Option<Track>,
}

/// A new playlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CreatePlaylistRequest {
    /// Display name, 1 to 100 characters.
    pub name: String,
    /// First tracks, at most 10000; empty when omitted.
    #[serde(default)]
    pub tracks: Vec<Id>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_playlist_may_start_empty() {
        let request: CreatePlaylistRequest =
            serde_json::from_str(r#"{"name":"Road trip"}"#).unwrap();
        assert_eq!(request.tracks, Vec::<Id>::new());
    }
}
