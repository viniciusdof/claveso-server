//! Listening history DTOs.

use crate::Id;
use serde::{Deserialize, Serialize};

/// How a playback ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum PlaybackKind {
    /// Listened through, or stopped by the queue ending.
    Play,
    /// Cut short by the listener.
    Skip,
}

/// One playback, reported by the device that played it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PlaybackEvent {
    /// UUID chosen by the device; sending the same one again is ignored.
    pub client_id: String,
    /// Track that played.
    pub track_id: Id,
    /// How it ended.
    pub kind: PlaybackKind,
    /// Unix milliseconds when it started.
    pub started_at: i64,
    /// Time actually listened.
    pub listened_ms: u64,
}

/// A batch of playbacks to record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecordHistoryRequest {
    /// 1 to 500 playbacks.
    pub events: Vec<PlaybackEvent>,
}

/// What happened to a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HistoryReceipt {
    /// New playbacks stored.
    pub recorded: u32,
    /// Already stored, or for a track the user cannot access.
    pub skipped: u32,
}

/// A stored playback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HistoryEntry {
    /// Track that played; `None` once its library is gone.
    pub track_id: Option<Id>,
    /// Device that played it; `None` once the device is gone.
    pub device_id: Option<Id>,
    /// How it ended.
    pub kind: PlaybackKind,
    /// Unix milliseconds when it started.
    pub started_at: i64,
    /// Time actually listened.
    pub listened_ms: u64,
}

/// Paging for the history.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "openapi",
    derive(utoipa::IntoParams),
    into_params(parameter_in = Query)
)]
pub struct HistoryQuery {
    /// Index of the first item; defaults to 0.
    pub offset: Option<i64>,
    /// Items per page, 1 to 500; defaults to 50.
    pub limit: Option<i64>,
}
