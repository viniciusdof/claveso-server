//! Listening history DTOs.

use crate::{Id, Track};
use serde::{Deserialize, Serialize};

/// Whether a track played through or was skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum HistoryKind {
    /// Listened through, or stopped by the queue ending.
    Play,
    /// Cut short by the listener.
    Skip,
}

/// One history entry, reported by the device that played it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct NewHistoryEntry {
    /// UUID chosen by the device; sending the same one again is ignored.
    pub client_id: String,
    /// Track that played.
    pub track_id: Id,
    /// How it ended.
    pub kind: HistoryKind,
    /// Unix milliseconds when it started; entries older than a year or more than 5 minutes ahead are skipped.
    pub started_at: i64,
    /// Time actually listened; the server caps it at the track duration plus 5 s.
    pub listened_ms: u64,
}

/// A batch of history entries to record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecordHistoryRequest {
    /// 1 to 500 entries.
    pub entries: Vec<NewHistoryEntry>,
}

/// What happened to a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HistoryReceipt {
    /// New entries stored.
    pub recorded: u32,
    /// Entries left out: already stored, out-of-range `started_at`, or for a track the user cannot access.
    pub skipped: u32,
}

/// A stored history entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HistoryEntry {
    /// Track that played; `None` once its library is gone.
    pub track_id: Option<Id>,
    /// The track; `None` when its file is gone or its library is no longer accessible.
    pub track: Option<Track>,
    /// Device that played it; `None` once the device is gone.
    pub device_id: Option<Id>,
    /// How it ended.
    pub kind: HistoryKind,
    /// Unix milliseconds when it started.
    pub started_at: i64,
    /// Time actually listened.
    pub listened_ms: u64,
}

/// Which of the user's history entries to delete.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "openapi",
    derive(utoipa::IntoParams),
    into_params(parameter_in = Query)
)]
pub struct DeleteHistoryQuery {
    /// Only entries started before this, in Unix milliseconds; all of them when absent.
    pub before: Option<i64>,
}

/// What a history deletion removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HistoryDeletion {
    /// Entries deleted.
    pub deleted: u64,
}
