//! Library DTOs.

use crate::Id;
use serde::{Deserialize, Serialize};

/// A music library the user can access.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Library {
    /// Library id.
    pub id: Id,
    /// Display name.
    pub name: String,
}

/// Counts from a library scan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ScanReport {
    /// Audio files seen so far.
    pub found: u64,
    /// Files skipped because they did not change.
    pub unchanged: u64,
    /// New tracks.
    pub added: u64,
    /// Tracks whose file changed.
    pub updated: u64,
    /// Tracks whose file moved.
    pub moved: u64,
    /// Missing tracks whose file came back.
    pub restored: u64,
    /// Tracks whose file is gone.
    pub missing: u64,
    /// Files that could not be read.
    pub failed: u64,
    /// Folders that could not be read; their tracks are left untouched.
    pub unreadable_dirs: u64,
    /// Files waiting to be read.
    pub pending: u64,
}

/// The latest scan of a library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ScanStatus {
    /// In progress.
    Running {
        /// Counts so far.
        report: ScanReport,
        /// Unix milliseconds.
        started_at: i64,
    },
    /// Completed.
    Finished {
        /// Final counts.
        report: ScanReport,
        /// Unix milliseconds.
        finished_at: i64,
        /// How long it took.
        duration_ms: i64,
    },
    /// Stopped by an error.
    Failed {
        /// What went wrong.
        error: String,
        /// Unix milliseconds.
        finished_at: i64,
    },
    /// Stopped before marking more of the library missing than the server allows; nothing went missing.
    Stopped {
        /// Tracks the scan would have marked missing.
        missing: u64,
        /// Tracks present before the scan.
        present: u64,
        /// Unix milliseconds.
        finished_at: i64,
    },
}

/// Options for starting a scan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "openapi",
    derive(utoipa::IntoParams),
    into_params(parameter_in = Query)
)]
pub struct StartScanQuery {
    /// Skip the missing-file guard, for a library that really lost most of its files.
    #[serde(default)]
    pub force: bool,
}
