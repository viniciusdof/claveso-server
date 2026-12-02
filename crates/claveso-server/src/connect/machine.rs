use claveso_protocol::limits::{MAX_QUEUE_LEN, MAX_VOLUME};
use claveso_protocol::{Id, Playback, SessionChange, SessionCommand, SessionState};
use thiserror::Error;

const RESTART_THRESHOLD_MS: u64 = 3_000;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CommandError {
    #[error("session changed: now at revision {current}")]
    StaleSeq { current: u64 },

    #[error("commands that name a queue index need the session revision")]
    SeqRequired,

    #[error("no device is playing this session")]
    NoActiveDevice,

    #[error("device is not connected")]
    UnknownDevice,

    #[error("the queue is empty")]
    NothingToPlay,

    #[error("nothing is playing")]
    NothingPlaying,

    #[error("queue index {index} is out of range for {len} entries")]
    InvalidIndex { index: usize, len: usize },

    #[error("the queue holds at most {MAX_QUEUE_LEN} tracks")]
    QueueTooLong,

    #[error("volume must be 0 to {MAX_VOLUME}")]
    InvalidVolume,

    #[error("a track does not exist or is not in your libraries")]
    UnknownTrack,

    #[error("the server could not apply the command")]
    Internal,
}

impl CommandError {
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::StaleSeq { .. } => "stale_seq",
            Self::SeqRequired => "seq_required",
            Self::NoActiveDevice => "no_active_device",
            Self::UnknownDevice => "unknown_device",
            Self::NothingToPlay => "nothing_to_play",
            Self::NothingPlaying => "nothing_playing",
            Self::InvalidIndex { .. } => "invalid_index",
            Self::QueueTooLong => "queue_too_long",
            Self::InvalidVolume => "invalid_volume",
            Self::UnknownTrack => "unknown_track",
            Self::Internal => "internal",
        }
    }
}

#[must_use]
pub fn command_name(command: &SessionCommand) -> &'static str {
    match command {
        SessionCommand::PlayQueue { .. } => "play_queue",
        SessionCommand::Resume => "resume",
        SessionCommand::Pause => "pause",
        SessionCommand::Seek { .. } => "seek",
        SessionCommand::Next => "next",
        SessionCommand::Previous => "previous",
        SessionCommand::SkipTo { .. } => "skip_to",
        SessionCommand::Enqueue { .. } => "enqueue",
        SessionCommand::Remove { .. } => "remove",
        SessionCommand::SetVolume { .. } => "set_volume",
        SessionCommand::TransferTo { .. } => "transfer_to",
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Context<'a> {
    pub now_ms: i64,
    pub players: &'a [Id],
}

pub fn apply(
    state: &SessionState,
    command: SessionCommand,
    expected_seq: Option<u64>,
    ctx: Context<'_>,
) -> Result<(SessionState, Vec<SessionChange>), CommandError> {
    let names_index = matches!(
        command,
        SessionCommand::SkipTo { .. } | SessionCommand::Remove { .. }
    );
    match expected_seq {
        Some(seq) if seq != state.seq => return Err(CommandError::StaleSeq { current: state.seq }),
        None if names_index => return Err(CommandError::SeqRequired),
        _ => {}
    }
    Ok(revise(state, execute(state, command, ctx)?))
}

#[must_use]
pub fn device_left(
    state: &SessionState,
    device_id: Id,
    now_ms: i64,
) -> (SessionState, Vec<SessionChange>) {
    let mut next = state.clone();
    if state.active_device == Some(device_id) {
        next.active_device = None;
        if let Playback::Playing { index, .. } = state.playback {
            next.playback = Playback::Paused {
                index,
                position_ms: position(state, now_ms),
            };
        }
    }
    revise(state, next)
}

fn revise(old: &SessionState, mut next: SessionState) -> (SessionState, Vec<SessionChange>) {
    let changes = changes(old, &next);
    if !changes.is_empty() {
        next.seq += 1;
    }
    (next, changes)
}

fn execute(
    state: &SessionState,
    command: SessionCommand,
    ctx: Context<'_>,
) -> Result<SessionState, CommandError> {
    let now = ctx.now_ms;
    let mut next = state.clone();
    match command {
        SessionCommand::PlayQueue {
            tracks,
            start_index,
        } => {
            check_len(tracks.len())?;
            check_index(start_index, tracks.len())?;
            require_player(state)?;
            next.queue = tracks;
            next.playback = playing(start_index, 0, now);
        }
        SessionCommand::Resume => match state.playback {
            Playback::Playing { .. } => {}
            Playback::Paused { index, position_ms } => {
                require_player(state)?;
                next.playback = playing(index, position_ms, now);
            }
            Playback::Stopped if state.queue.is_empty() => return Err(CommandError::NothingToPlay),
            Playback::Stopped => {
                require_player(state)?;
                next.playback = playing(0, 0, now);
            }
        },
        SessionCommand::Pause => {
            if let Playback::Playing { index, .. } = state.playback {
                next.playback = Playback::Paused {
                    index,
                    position_ms: position(state, now),
                };
            }
        }
        SessionCommand::Seek { position_ms } => {
            next.playback = match state.playback {
                Playback::Stopped => return Err(CommandError::NothingPlaying),
                Playback::Paused { index, .. } => Playback::Paused { index, position_ms },
                Playback::Playing { index, .. } => playing(index, position_ms, now),
            };
        }
        SessionCommand::Next => {
            let index = current(state)? + 1;
            next.playback = if index < state.queue.len() {
                restart(state.playback, index, now)
            } else {
                Playback::Stopped
            };
        }
        SessionCommand::Previous => {
            let index = current(state)?;
            let target = if index == 0 || position(state, now) > RESTART_THRESHOLD_MS {
                index
            } else {
                index - 1
            };
            next.playback = restart(state.playback, target, now);
        }
        SessionCommand::SkipTo { index } => {
            check_index(index, state.queue.len())?;
            require_player(state)?;
            next.playback = playing(index, 0, now);
        }
        SessionCommand::Enqueue { tracks } => {
            check_len(state.queue.len() + tracks.len())?;
            next.queue.extend(tracks);
        }
        SessionCommand::Remove { index } => {
            check_index(index, state.queue.len())?;
            next.queue.remove(index);
            next.playback = match state.playback.index() {
                Some(current) if index < current => with_index(state.playback, current - 1),
                Some(current) if index == current && current < next.queue.len() => {
                    restart(state.playback, current, now)
                }
                Some(current) if index == current => Playback::Stopped,
                _ => state.playback,
            };
        }
        SessionCommand::SetVolume { volume } => {
            if volume > MAX_VOLUME {
                return Err(CommandError::InvalidVolume);
            }
            next.volume = volume;
        }
        SessionCommand::TransferTo { device_id } => {
            if !ctx.players.contains(&device_id) {
                return Err(CommandError::UnknownDevice);
            }
            if state.active_device == Some(device_id) {
                return Ok(next);
            }
            next.active_device = Some(device_id);
            if let Playback::Playing { index, .. } = state.playback {
                next.playback = playing(index, position(state, now), now);
            }
        }
    }
    Ok(next)
}

fn playing(index: usize, position_ms: u64, now: i64) -> Playback {
    Playback::Playing {
        index,
        position_ms,
        anchored_at_ms: now,
    }
}

fn restart(playback: Playback, index: usize, now: i64) -> Playback {
    match playback {
        Playback::Playing { .. } => playing(index, 0, now),
        _ => Playback::Paused {
            index,
            position_ms: 0,
        },
    }
}

fn with_index(playback: Playback, index: usize) -> Playback {
    match playback {
        Playback::Stopped => Playback::Stopped,
        Playback::Paused { position_ms, .. } => Playback::Paused { index, position_ms },
        Playback::Playing {
            position_ms,
            anchored_at_ms,
            ..
        } => Playback::Playing {
            index,
            position_ms,
            anchored_at_ms,
        },
    }
}

fn position(state: &SessionState, now: i64) -> u64 {
    state.playback.position_at(now).unwrap_or(0)
}

fn current(state: &SessionState) -> Result<usize, CommandError> {
    state.playback.index().ok_or(CommandError::NothingPlaying)
}

fn require_player(state: &SessionState) -> Result<(), CommandError> {
    state
        .active_device
        .map(drop)
        .ok_or(CommandError::NoActiveDevice)
}

fn check_index(index: usize, len: usize) -> Result<(), CommandError> {
    if index < len {
        Ok(())
    } else {
        Err(CommandError::InvalidIndex { index, len })
    }
}

fn check_len(len: usize) -> Result<(), CommandError> {
    if len <= MAX_QUEUE_LEN {
        Ok(())
    } else {
        Err(CommandError::QueueTooLong)
    }
}

fn changes(old: &SessionState, new: &SessionState) -> Vec<SessionChange> {
    let mut changes = Vec::new();
    if old.queue != new.queue {
        changes.push(SessionChange::Queue {
            queue: new.queue.clone(),
        });
    }
    if old.playback != new.playback {
        changes.push(SessionChange::Playback {
            playback: new.playback,
        });
    }
    if old.volume != new.volume {
        changes.push(SessionChange::Volume { volume: new.volume });
    }
    if old.active_device != new.active_device {
        changes.push(SessionChange::ActiveDevice {
            device_id: new.active_device,
        });
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phone() -> Id {
        Id::from(1)
    }

    fn speaker() -> Id {
        Id::from(2)
    }

    fn apply_at(
        state: &SessionState,
        command: SessionCommand,
        expected_seq: Option<u64>,
        now_ms: i64,
    ) -> Result<(SessionState, Vec<SessionChange>), CommandError> {
        let players = [phone(), speaker()];
        let ctx = Context {
            now_ms,
            players: &players,
        };
        apply(state, command, expected_seq, ctx)
    }

    fn tracks(n: i64) -> Vec<Id> {
        (1..=n).map(|id| Id::from(100 + id)).collect()
    }

    fn run(state: &SessionState, command: SessionCommand, now_ms: i64) -> SessionState {
        apply_at(state, command, Some(state.seq), now_ms).unwrap().0
    }

    fn err(state: &SessionState, command: SessionCommand) -> CommandError {
        apply_at(state, command, Some(state.seq), 0).unwrap_err()
    }

    fn playing_at(index: usize, position_ms: u64) -> SessionState {
        SessionState {
            seq: 5,
            queue: tracks(3),
            playback: playing(index, position_ms, 0),
            active_device: Some(phone()),
            volume: 100,
        }
    }

    #[test]
    fn play_queue_needs_a_player_and_a_valid_start() {
        let idle = SessionState::default();
        let play = |start_index| SessionCommand::PlayQueue {
            tracks: tracks(3),
            start_index,
        };
        assert_eq!(err(&idle, play(0)), CommandError::NoActiveDevice);

        let ready = run(&idle, SessionCommand::TransferTo { device_id: phone() }, 0);
        assert_eq!(
            err(&ready, play(3)),
            CommandError::InvalidIndex { index: 3, len: 3 }
        );
        let (state, changes) = apply_at(&ready, play(1), None, 42).unwrap();
        assert_eq!(state.playback, playing(1, 0, 42));
        assert_eq!(state.seq, ready.seq + 1);
        assert_eq!(changes.len(), 2, "queue and playback: {changes:?}");
        assert_eq!(
            err(
                &ready,
                SessionCommand::PlayQueue {
                    tracks: vec![phone(); MAX_QUEUE_LEN + 1],
                    start_index: 0
                }
            ),
            CommandError::QueueTooLong
        );
    }

    #[test]
    fn pause_and_resume_keep_the_position_and_re_anchor() {
        let paused = run(&playing_at(0, 1_000), SessionCommand::Pause, 4_000);
        assert_eq!(
            paused.playback,
            Playback::Paused {
                index: 0,
                position_ms: 5_000
            }
        );
        let resumed = run(&paused, SessionCommand::Resume, 60_000);
        assert_eq!(resumed.playback, playing(0, 5_000, 60_000));
    }

    #[test]
    fn repeated_commands_change_nothing_and_keep_the_revision() {
        let state = playing_at(0, 0);
        let (same, changes) = apply_at(&state, SessionCommand::Resume, None, 9).unwrap();
        assert_eq!((same, changes), (state.clone(), vec![]));
        let paused = run(&state, SessionCommand::Pause, 5);
        let (again, changes) = apply_at(&paused, SessionCommand::Pause, None, 9).unwrap();
        assert_eq!((again.seq, changes), (paused.seq, vec![]));
    }

    #[test]
    fn stale_revisions_are_rejected() {
        let state = playing_at(0, 0);
        assert_eq!(
            apply_at(&state, SessionCommand::Pause, Some(4), 0),
            Err(CommandError::StaleSeq { current: 5 })
        );
        assert!(apply_at(&state, SessionCommand::Pause, None, 0).is_ok());
    }

    #[test]
    fn index_commands_from_an_outdated_queue_are_rejected() {
        let seen = playing_at(0, 0);
        let removed = run(&seen, SessionCommand::Remove { index: 0 }, 0);
        let remove_b = SessionCommand::Remove { index: 1 };
        assert_eq!(
            apply_at(&removed, remove_b.clone(), Some(seen.seq), 0),
            Err(CommandError::StaleSeq {
                current: removed.seq
            })
        );
        assert_eq!(
            apply_at(&removed, remove_b, None, 0),
            Err(CommandError::SeqRequired)
        );
        assert_eq!(
            apply_at(&removed, SessionCommand::SkipTo { index: 0 }, None, 0),
            Err(CommandError::SeqRequired)
        );
    }

    #[test]
    fn a_departed_active_device_pauses_the_session() {
        let (state, changes) = device_left(&playing_at(1, 1_000), phone(), 3_000);
        assert_eq!(state.active_device, None);
        assert_eq!(
            state.playback,
            Playback::Paused {
                index: 1,
                position_ms: 4_000
            }
        );
        assert_eq!(changes.len(), 2, "{changes:?}");
        assert_eq!(
            err(&state, SessionCommand::Resume),
            CommandError::NoActiveDevice
        );

        let other = playing_at(1, 1_000);
        assert_eq!(
            device_left(&other, speaker(), 3_000),
            (other.clone(), vec![]),
            "other devices leaving change nothing"
        );
    }

    #[test]
    fn resume_starts_a_stopped_queue_over_or_fails_without_one() {
        let mut stopped = playing_at(2, 0);
        stopped.playback = Playback::Stopped;
        assert_eq!(
            run(&stopped, SessionCommand::Resume, 7).playback,
            playing(0, 0, 7)
        );
        stopped.queue.clear();
        assert_eq!(
            err(&stopped, SessionCommand::Resume),
            CommandError::NothingToPlay
        );
    }

    #[test]
    fn seek_moves_paused_and_playing_tracks() {
        let state = playing_at(1, 0);
        let seek = SessionCommand::Seek {
            position_ms: 30_000,
        };
        assert_eq!(run(&state, seek.clone(), 8).playback, playing(1, 30_000, 8));
        let paused = run(&state, SessionCommand::Pause, 0);
        assert_eq!(
            run(&paused, seek.clone(), 8).playback,
            Playback::Paused {
                index: 1,
                position_ms: 30_000
            }
        );
        assert_eq!(
            err(&SessionState::default(), seek),
            CommandError::NothingPlaying
        );
    }

    #[test]
    fn next_and_previous_walk_the_queue() {
        assert_eq!(
            run(&playing_at(0, 0), SessionCommand::Next, 10).playback,
            playing(1, 0, 10)
        );
        assert_eq!(
            run(&playing_at(2, 0), SessionCommand::Next, 10).playback,
            Playback::Stopped
        );
        let paused = run(&playing_at(0, 0), SessionCommand::Pause, 0);
        assert_eq!(
            run(&paused, SessionCommand::Next, 10).playback,
            Playback::Paused {
                index: 1,
                position_ms: 0
            },
            "a paused session stays paused"
        );

        assert_eq!(
            run(&playing_at(1, 0), SessionCommand::Previous, 1_000).playback,
            playing(0, 0, 1_000)
        );
        assert_eq!(
            run(&playing_at(1, 0), SessionCommand::Previous, 5_000).playback,
            playing(1, 0, 5_000),
            "past 3 seconds, previous restarts the track"
        );
        assert_eq!(
            run(&playing_at(0, 0), SessionCommand::Previous, 0).playback,
            playing(0, 0, 0)
        );
        assert_eq!(
            err(&SessionState::default(), SessionCommand::Next),
            CommandError::NothingPlaying
        );
    }

    #[test]
    fn skip_to_plays_the_chosen_entry() {
        assert_eq!(
            run(&playing_at(0, 0), SessionCommand::SkipTo { index: 2 }, 3).playback,
            playing(2, 0, 3)
        );
        assert_eq!(
            err(&playing_at(0, 0), SessionCommand::SkipTo { index: 3 }),
            CommandError::InvalidIndex { index: 3, len: 3 }
        );
    }

    #[test]
    fn enqueue_appends_without_touching_playback() {
        let state = playing_at(0, 0);
        let (next, changes) = apply_at(
            &state,
            SessionCommand::Enqueue { tracks: tracks(1) },
            None,
            0,
        )
        .unwrap();
        assert_eq!(next.queue.len(), 4);
        assert!(matches!(changes[..], [SessionChange::Queue { .. }]));
    }

    #[test]
    fn remove_keeps_the_current_entry_in_place() {
        let remove = |index| SessionCommand::Remove { index };
        assert_eq!(
            run(&playing_at(1, 500), remove(0), 0).playback,
            playing(0, 500, 0),
            "an earlier entry shifts the index"
        );
        assert_eq!(
            run(&playing_at(1, 500), remove(2), 0).playback,
            playing(1, 500, 0)
        );
        assert_eq!(
            run(&playing_at(1, 500), remove(1), 9).playback,
            playing(1, 0, 9),
            "the next track takes the removed one's place"
        );
        assert_eq!(
            run(&playing_at(2, 500), remove(2), 9).playback,
            Playback::Stopped
        );
        assert_eq!(
            err(&playing_at(0, 0), remove(3)),
            CommandError::InvalidIndex { index: 3, len: 3 }
        );
    }

    #[test]
    fn volume_is_bounded() {
        let state = playing_at(0, 0);
        assert_eq!(
            run(&state, SessionCommand::SetVolume { volume: 40 }, 0).volume,
            40
        );
        assert_eq!(
            err(&state, SessionCommand::SetVolume { volume: 101 }),
            CommandError::InvalidVolume
        );
    }

    #[test]
    fn transfer_moves_playback_to_a_connected_player_at_the_same_position() {
        let (state, changes) = apply_at(
            &playing_at(0, 1_000),
            SessionCommand::TransferTo {
                device_id: speaker(),
            },
            None,
            2_000,
        )
        .unwrap();
        assert_eq!(state.active_device, Some(speaker()));
        assert_eq!(state.playback, playing(0, 3_000, 2_000));
        assert_eq!(changes.len(), 2, "{changes:?}");
        let (same, changes) = apply_at(
            &state,
            SessionCommand::TransferTo {
                device_id: speaker(),
            },
            None,
            9_000,
        )
        .unwrap();
        assert_eq!(
            (same, changes),
            (state.clone(), vec![]),
            "the active device again"
        );
        assert_eq!(
            err(
                &state,
                SessionCommand::TransferTo {
                    device_id: Id::from(99)
                }
            ),
            CommandError::UnknownDevice
        );
    }
}
