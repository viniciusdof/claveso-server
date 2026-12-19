//! Autoplay DTOs.

use serde::{Deserialize, Serialize};

use crate::Id;
use crate::catalog::Track;

/// A request to pick tracks for autoplay and append them to the Connect queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AutoplayRequest {
    /// What the selection starts from.
    pub seed: AutoplaySeed,
    /// Tracks to pick, 1 to 50; defaults to 20.
    pub limit: Option<u32>,
}

/// What guides an autoplay selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AutoplaySeed {
    /// A track; its similar tracks, artist and genres guide the selection.
    Track {
        /// Track id.
        id: Id,
    },
    /// An artist; its top and similar artists' tracks, and its genres, guide the selection.
    Artist {
        /// Artist id.
        id: Id,
    },
}

impl AutoplaySeed {
    /// The stable `kind` value used on the wire and in metrics.
    #[must_use]
    pub const fn kind(self) -> &'static str {
        match self {
            Self::Track { .. } => "track",
            Self::Artist { .. } => "artist",
        }
    }
}

/// Tracks picked for autoplay and appended to the Connect queue.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AutoplayResult {
    /// Selected tracks, best first, in the order appended to the queue.
    pub tracks: Vec<Track>,
}
