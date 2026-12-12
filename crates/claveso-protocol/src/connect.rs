//! Connect session state, commands and changes.

use std::time::Duration;

use crate::Id;
use serde::{Deserialize, Serialize};

/// How long the server waits for `hello` after the upgrade.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the server pings an idle socket.
pub const PING_INTERVAL: Duration = Duration::from_secs(15);

/// Silence after which either side drops the socket.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(45);

/// What the session is playing, anchored in server time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Playback {
    /// Nothing loaded.
    #[default]
    Stopped,
    /// Queue entry `index` paused at `position_ms`.
    Paused {
        /// Index into the queue.
        index: usize,
        /// Position in the track.
        position_ms: u64,
    },
    /// Queue entry `index` should play but its player is waiting for data at `position_ms`.
    Buffering {
        /// Index into the queue.
        index: usize,
        /// Position in the track.
        position_ms: u64,
    },
    /// Queue entry `index` was at `position_ms` at server time `anchored_at_ms` and keeps moving.
    Playing {
        /// Index into the queue.
        index: usize,
        /// Position in the track at `anchored_at_ms`.
        position_ms: u64,
        /// Server time in Unix milliseconds.
        anchored_at_ms: i64,
    },
}

impl Playback {
    /// Queue index of the current entry; `None` when stopped.
    #[must_use]
    pub fn index(&self) -> Option<usize> {
        match *self {
            Self::Stopped => None,
            Self::Paused { index, .. }
            | Self::Buffering { index, .. }
            | Self::Playing { index, .. } => Some(index),
        }
    }

    /// Position at server time `now_ms`; `None` when stopped.
    #[must_use]
    pub fn position_at(&self, now_ms: i64) -> Option<u64> {
        match *self {
            Self::Stopped => None,
            Self::Paused { position_ms, .. } | Self::Buffering { position_ms, .. } => {
                Some(position_ms)
            }
            Self::Playing {
                position_ms,
                anchored_at_ms,
                ..
            } => {
                let elapsed = u64::try_from(now_ms.saturating_sub(anchored_at_ms)).unwrap_or(0);
                Some(position_ms.saturating_add(elapsed))
            }
        }
    }
}

/// What plays when a track ends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Repeat {
    /// The queue stops after its last entry.
    #[default]
    Off,
    /// The queue starts over after its last entry.
    All,
    /// The current track plays again.
    One,
}

/// What a member of a session may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum MemberRole {
    /// Started the session: everything, and the only one who manages members.
    Owner,
    /// Controls playback and the queue.
    Controller,
    /// Only adds tracks to the queue.
    Contributor,
}

/// A user in a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMember {
    /// User id.
    pub user_id: Id,
    /// Username.
    pub username: String,
    /// What they may do.
    pub role: MemberRole,
}

/// A playback session; the server holds the authoritative copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionState {
    /// Session id.
    pub id: Id,
    /// Revision, bumped by every change.
    pub seq: u64,
    /// Track ids in play order.
    pub queue: Vec<Id>,
    /// Current entry and position.
    pub playback: Playback,
    /// Device that renders the audio.
    pub active_device: Option<Id>,
    /// Volume, 0 to 100.
    pub volume: u8,
    /// Play order as queue indices while shuffled.
    pub shuffle: Option<Vec<usize>>,
    /// What plays when a track ends.
    pub repeat: Repeat,
    /// Users in the session, owner first; empty while a shared device waits to be claimed.
    pub members: Vec<SessionMember>,
}

impl SessionState {
    /// Applies the changes of an `update` frame.
    pub fn apply_update(&mut self, seq: u64, changes: Vec<SessionChange>) {
        self.seq = seq;
        for change in changes {
            match change {
                SessionChange::Queue { queue } => self.queue = queue,
                SessionChange::Playback { playback } => self.playback = playback,
                SessionChange::Volume { volume } => self.volume = volume,
                SessionChange::ActiveDevice { device_id } => self.active_device = device_id,
                SessionChange::Shuffle { order } => self.shuffle = order,
                SessionChange::Repeat { repeat } => self.repeat = repeat,
                SessionChange::Members { members } => self.members = members,
            }
        }
    }
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            id: Id::from(0),
            seq: 0,
            queue: Vec::new(),
            playback: Playback::Stopped,
            active_device: None,
            volume: crate::limits::MAX_VOLUME,
            shuffle: None,
            repeat: Repeat::Off,
            members: Vec::new(),
        }
    }
}

/// A request to change a session.
///
/// `PlayQueue`, `Resume` and `SkipTo` make a player sender the active device when the session
/// has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionCommand {
    /// Replaces the queue and plays entry `start_index`.
    PlayQueue {
        /// Track ids in play order.
        tracks: Vec<Id>,
        /// Index of the first entry to play.
        start_index: usize,
    },
    /// Resumes, or starts the queue over when stopped.
    Resume,
    /// Pauses.
    Pause,
    /// Moves within the current track.
    Seek {
        /// Target position.
        position_ms: u64,
    },
    /// Goes to the next entry in play order; stops after the last unless repeating all.
    Next,
    /// Restarts the track, or goes to the previous entry in play order near its start.
    Previous,
    /// Plays entry `index`; needs the session revision it was based on.
    SkipTo {
        /// Index into the queue.
        index: usize,
    },
    /// Appends tracks to the queue.
    Enqueue {
        /// Track ids to append.
        tracks: Vec<Id>,
    },
    /// Removes entry `index` from the queue; needs the session revision it was based on.
    Remove {
        /// Index into the queue.
        index: usize,
    },
    /// Sets the volume, 0 to 100.
    SetVolume {
        /// New volume.
        volume: u8,
    },
    /// Moves playback to another device, keeping the position; claims a shared device.
    TransferTo {
        /// Device that should render the audio.
        device_id: Id,
    },
    /// Shuffles the play order, keeping the current entry, or restores queue order.
    SetShuffle {
        /// Whether to shuffle.
        enabled: bool,
    },
    /// Sets what plays when a track ends.
    SetRepeat {
        /// New mode.
        repeat: Repeat,
    },
    /// Active player only: entry `index` played to its end; needs the session revision it was based on.
    TrackEnded {
        /// Index of the entry that ended.
        index: usize,
    },
    /// Active player only: where entry `index` really is; needs the session revision it was based on.
    PlayerReport {
        /// Index of the entry being played.
        index: usize,
        /// Position the player is at.
        position_ms: u64,
        /// Whether the player is waiting for data.
        buffering: bool,
    },
}

impl SessionCommand {
    /// Whether the command must carry the session revision it was based on.
    #[must_use]
    pub fn needs_seq(&self) -> bool {
        matches!(
            self,
            Self::SkipTo { .. }
                | Self::Remove { .. }
                | Self::TrackEnded { .. }
                | Self::PlayerReport { .. }
        )
    }
}

/// One part of a session that changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionChange {
    /// The queue changed.
    Queue {
        /// New queue.
        queue: Vec<Id>,
    },
    /// The current entry, position or play state changed.
    Playback {
        /// New playback.
        playback: Playback,
    },
    /// The volume changed.
    Volume {
        /// New volume.
        volume: u8,
    },
    /// Another device renders the audio.
    ActiveDevice {
        /// New active device.
        device_id: Option<Id>,
    },
    /// Shuffle was turned on or off, or the play order changed.
    Shuffle {
        /// New play order as queue indices; `None` when not shuffled.
        order: Option<Vec<usize>>,
    },
    /// The repeat mode changed.
    Repeat {
        /// New mode.
        repeat: Repeat,
    },
    /// A user joined or left, or a role changed.
    Members {
        /// New members, owner first.
        members: Vec<SessionMember>,
    },
}

/// Where a device is, as seen from one session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DeviceStatus {
    /// In this session.
    InSession,
    /// A shared device nobody is using; a `transfer_to` claims it.
    Available,
    /// A shared device another session is using; a `transfer_to` takes it over.
    InUse {
        /// Owner of the session using it.
        by: String,
    },
}

/// A device present in a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectDevice {
    /// Device id, as issued at sign-in.
    pub id: Id,
    /// Name given at sign-in.
    pub name: String,
    /// Whether it can render audio.
    pub player: bool,
    /// User who signed it in.
    pub user_id: Id,
    /// Whether every user of the server may play on it.
    pub shared: bool,
    /// Where it is.
    pub status: DeviceStatus,
}

/// An invitation to join another user's session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Invitation {
    /// Invitation id.
    pub id: Id,
    /// Session to join.
    pub session_id: Id,
    /// Who invited.
    pub from: String,
    /// Who is invited.
    pub to: String,
    /// Role on joining.
    pub role: MemberRole,
    /// When it stops being valid, in Unix milliseconds.
    pub expires_at_ms: i64,
}

/// Pending invitations of the user.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Invitations {
    /// Invitations to the user.
    pub received: Vec<Invitation>,
    /// Invitations the user sent.
    pub sent: Vec<Invitation>,
}

/// Invites another user to the user's session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct InviteRequest {
    /// Who to invite.
    pub username: String,
    /// `controller` or `contributor`.
    pub role: MemberRole,
}

/// Changes what a member may do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SetRoleRequest {
    /// `controller` or `contributor`.
    pub role: MemberRole,
}

/// A frame a device sends over the Connect WebSocket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    /// First frame: joins the session.
    Hello {
        /// Whether this device can render audio.
        player: bool,
    },
    /// Asks to change the session.
    Command {
        /// Chosen by the client and echoed in a rejection.
        id: u64,
        /// Session revision the command was based on.
        expected_seq: Option<u64>,
        /// The change.
        command: SessionCommand,
    },
}

/// A frame the server sends over the Connect WebSocket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    /// Reply to `hello`, and again whenever this device moves to another session.
    Welcome {
        /// This connection's device.
        device_id: Id,
        /// Server time in Unix milliseconds when this frame was sent.
        server_time_ms: i64,
        /// Current session.
        session: SessionState,
        /// Devices in the session, then shared devices elsewhere.
        devices: Vec<ConnectDevice>,
        /// Pending invitations; empty for shared devices.
        invitations: Invitations,
    },
    /// The session changed.
    Update {
        /// Session revision after the changes.
        seq: u64,
        /// What changed.
        changes: Vec<SessionChange>,
    },
    /// A device joined, left or changed.
    Devices {
        /// Devices in the session, then shared devices elsewhere.
        devices: Vec<ConnectDevice>,
    },
    /// The user's pending invitations changed.
    Invitations {
        /// Pending invitations.
        invitations: Invitations,
    },
    /// A command from this device was applied, or changed nothing.
    Accepted {
        /// Id of the command.
        id: u64,
        /// Session revision that includes it.
        seq: u64,
    },
    /// A frame from this device was refused.
    Rejected {
        /// Id of the refused command; `None` for unreadable frames.
        id: Option<u64>,
        /// Machine-readable reason, such as `stale_seq`.
        code: String,
        /// Human-readable reason.
        message: String,
        /// Current session revision.
        seq: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_timeout_spans_several_pings() {
        assert!(IDLE_TIMEOUT >= PING_INTERVAL * 2);
    }

    #[test]
    fn playing_positions_move_with_server_time() {
        let playing = Playback::Playing {
            index: 2,
            position_ms: 10_000,
            anchored_at_ms: 1_000,
        };
        assert_eq!(playing.index(), Some(2));
        assert_eq!(playing.position_at(4_000), Some(13_000));
        assert_eq!(
            playing.position_at(500),
            Some(10_000),
            "skewed clocks never rewind"
        );
        let paused = Playback::Paused {
            index: 0,
            position_ms: 7,
        };
        assert_eq!(paused.position_at(99_999), Some(7));
        assert_eq!(Playback::Stopped.position_at(1), None);
        let buffering = Playback::Buffering {
            index: 1,
            position_ms: 7,
        };
        assert_eq!(
            (buffering.index(), buffering.position_at(99_999)),
            (Some(1), Some(7))
        );
    }

    #[test]
    fn commands_and_changes_travel_as_tagged_json() {
        let command: SessionCommand =
            serde_json::from_str(r#"{"type":"seek","position_ms":1500}"#).unwrap();
        assert_eq!(command, SessionCommand::Seek { position_ms: 1500 });

        let change = SessionChange::Playback {
            playback: Playback::Paused {
                index: 1,
                position_ms: 2,
            },
        };
        assert_eq!(
            serde_json::to_string(&change).unwrap(),
            r#"{"type":"playback","playback":{"state":"paused","index":1,"position_ms":2}}"#
        );
        let command: SessionCommand =
            serde_json::from_str(r#"{"type":"set_repeat","repeat":"one"}"#).unwrap();
        assert_eq!(
            command,
            SessionCommand::SetRepeat {
                repeat: Repeat::One
            }
        );
    }
}
