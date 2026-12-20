//! Shared protocol DTOs for Claveso.
#![deny(missing_docs)]

pub mod auth;
pub mod autoplay;
pub mod catalog;
pub mod connect;
pub mod connector;
pub mod error;
pub mod history;
pub mod id;
pub mod info;
pub mod library;
pub mod limits;
pub mod listen;
pub mod playlist;

use serde::{Deserialize, Serialize};

pub use auth::{CurrentUser, SignInRequest, SignInResponse};
pub use autoplay::{AutoplayRequest, AutoplayResult, AutoplaySeed};
pub use catalog::{
    Album, AlbumDetail, AlbumRef, AlbumSort, Artist, ArtistDetail, ArtistListQuery, ArtistRef,
    CoverQuery, Credit, Favorite, FavoriteKind, ListQuery, Lyrics, LyricsCandidate, LyricsText,
    Page, PageQuery, Related, RelatedQuery, ReplayGain, Role, SaveRemoteLyrics, SearchQuery,
    SearchResults, SyncedLine, Track, TrackBatchRequest, TrackListQuery, Waveform,
};
pub use connect::{
    ClientMessage, ConnectDevice, DeviceStatus, Invitation, Invitations, InviteRequest, MemberRole,
    Playback, Repeat, ServerMessage, SessionChange, SessionCommand, SessionMember, SessionState,
    SetRoleRequest,
};
pub use connector::{
    AuthorizeResponse, Connection, ConnectionStatus, ConnectorAccountKind, ConnectorCapability,
    ConnectorField, ConnectorFieldKind, ConnectorInfo, ConnectorOption, EnabledConnector,
    UpdateConnectionRequest,
};
pub use error::{ApiError, ApiErrorResponse, FieldError};
pub use history::{
    DeleteHistoryQuery, HistoryDeletion, HistoryEntry, HistoryKind, HistoryReceipt,
    NewHistoryEntry, RecordHistoryRequest,
};
pub use id::Id;
pub use info::{HealthResponse, HealthStatus, ServerFeatures, ServerInfo, TranscodeProfile};
pub use library::{Library, ScanReport, ScanStatus, StartScanQuery};
pub use listen::{ListenRule, SetListenRule, UserListenRule};
pub use playlist::{
    Condition, CreatePlaylistRequest, DateMatch, IdMatch, ImportPlaylistRequest, NumberMatch,
    Playlist, PlaylistDetail, PlaylistEntry, PlaylistOp, PlaylistPatch, Rule, SmartLimit,
    SmartRules, SortBy, SortKey, TextMatch, TextOp,
};

/// HTTP API version segment.
pub const API_VERSION: &str = "v1";

/// Connect WebSocket protocol version.
pub const CONNECT_PROTOCOL_VERSION: u32 = 1;

/// JSON response envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ApiResponse<T> {
    /// Response payload.
    pub data: T,
}

impl<T> ApiResponse<T> {
    /// Wraps `data` in an [`ApiResponse`].
    #[must_use]
    pub const fn new(data: T) -> Self {
        Self { data }
    }
}
