use claveso_protocol::limits::{MAX_QUEUE_LEN, MAX_VOLUME};
use claveso_protocol::{
    Id, MemberRole, Playback, Repeat, SessionChange, SessionCommand, SessionState,
};
use thiserror::Error;

const RESTART_THRESHOLD_MS: u64 = 3_000;
const DRIFT_TOLERANCE_MS: u64 = 1_000;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CommandError {
    #[error("session changed: now at revision {current}")]
    StaleSeq { current: u64 },

    #[error("commands that name a queue index need the session revision")]
    SeqRequired,

    #[error("no device is playing this session")]
    NoActiveDevice,

    #[error("only the device playing this session can report playback")]
    NotActivePlayer,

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

    #[error("your role in this session does not allow this")]
    Forbidden,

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
            Self::NotActivePlayer => "not_active_player",
            Self::UnknownDevice => "unknown_device",
            Self::NothingToPlay => "nothing_to_play",
            Self::NothingPlaying => "nothing_playing",
            Self::InvalidIndex { .. } => "invalid_index",
            Self::QueueTooLong => "queue_too_long",
            Self::InvalidVolume => "invalid_volume",
            Self::UnknownTrack => "unknown_track",
            Self::Forbidden => "forbidden",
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
        SessionCommand::SetShuffle { .. } => "set_shuffle",
        SessionCommand::SetRepeat { .. } => "set_repeat",
        SessionCommand::TrackEnded { .. } => "track_ended",
        SessionCommand::PlayerReport { .. } => "player_report",
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Context<'a> {
    pub now_ms: i64,
    pub players: &'a [Id],
    pub sender: Id,
    pub role: MemberRole,
    pub seed: u64,
    pub duration: Option<(Id, u64)>,
}

pub fn apply(
    state: &SessionState,
    command: SessionCommand,
    expected_seq: Option<u64>,
    ctx: Context<'_>,
) -> Result<(SessionState, Vec<SessionChange>), CommandError> {
    authorize(ctx.role, &command)?;
    match expected_seq {
        Some(seq) if seq != state.seq => return Err(CommandError::StaleSeq { current: state.seq }),
        None if command.needs_seq() => return Err(CommandError::SeqRequired),
        _ => {}
    }
    Ok(revise(state, execute(state, command, ctx)?))
}

#[must_use]
pub fn device_left(
    state: &SessionState,
    device_id: Id,
    now_ms: i64,
    duration: Option<(Id, u64)>,
) -> (SessionState, Vec<SessionChange>) {
    let mut next = state.clone();
    if state.active_device == Some(device_id) {
        next.active_device = None;
        next.playback = paused(state, now_ms, duration);
    }
    revise(state, next)
}

/// Contributors only add to the queue; reports come from whichever device plays.
pub fn authorize(role: MemberRole, command: &SessionCommand) -> Result<(), CommandError> {
    let allowed = match role {
        MemberRole::Owner | MemberRole::Controller => true,
        MemberRole::Contributor => matches!(
            command,
            SessionCommand::Enqueue { .. }
                | SessionCommand::TrackEnded { .. }
                | SessionCommand::PlayerReport { .. }
        ),
    };
    if allowed {
        Ok(())
    } else {
        Err(CommandError::Forbidden)
    }
}

pub(super) fn revise(
    old: &SessionState,
    mut next: SessionState,
) -> (SessionState, Vec<SessionChange>) {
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
    let mut rng = Rng(ctx.seed);
    let mut next = state.clone();
    if claims_active_device(state, &command) && ctx.players.contains(&ctx.sender) {
        next.active_device = Some(ctx.sender);
    }
    match command {
        SessionCommand::PlayQueue {
            tracks,
            start_index,
        } => {
            check_len(tracks.len())?;
            check_index(start_index, tracks.len())?;
            require_player(&next)?;
            if state.shuffle.is_some() {
                next.shuffle = Some(shuffled(tracks.len(), Some(start_index), &mut rng));
            }
            next.queue = tracks;
            next.playback = playing(start_index, 0, now);
        }
        SessionCommand::Resume => next.playback = resume(&next, now)?,
        SessionCommand::Pause => next.playback = paused(state, now, ctx.duration),
        SessionCommand::Seek { position_ms } => {
            next.playback = match state.playback {
                Playback::Stopped => return Err(CommandError::NothingPlaying),
                Playback::Paused { index, .. } => Playback::Paused { index, position_ms },
                Playback::Playing { index, .. } | Playback::Buffering { index, .. } => {
                    playing(index, position_ms, now)
                }
            };
        }
        SessionCommand::Next => {
            next.playback = match neighbor(state, current(state)?, true) {
                Some(index) => restart(state.playback, index, now),
                None => Playback::Stopped,
            };
        }
        SessionCommand::Previous => {
            let index = current(state)?;
            let target = if position(state, now) > RESTART_THRESHOLD_MS {
                index
            } else {
                neighbor(state, index, false).unwrap_or(index)
            };
            next.playback = restart(state.playback, target, now);
        }
        SessionCommand::SkipTo { index } => {
            check_index(index, state.queue.len())?;
            require_player(&next)?;
            next.playback = playing(index, 0, now);
        }
        SessionCommand::Enqueue { tracks } => {
            check_len(state.queue.len() + tracks.len())?;
            if let Some(order) = &mut next.shuffle {
                let added = state.queue.len()..state.queue.len() + tracks.len();
                shuffle_in(order, state.playback.index(), added, &mut rng);
            }
            next.queue.extend(tracks);
        }
        SessionCommand::Remove { index } => {
            check_index(index, state.queue.len())?;
            next = remove(state, index, now);
        }
        SessionCommand::SetVolume { volume } => {
            if volume > MAX_VOLUME {
                return Err(CommandError::InvalidVolume);
            }
            next.volume = volume;
        }
        SessionCommand::TransferTo { device_id } => next = transfer(state, device_id, ctx)?,
        SessionCommand::SetShuffle { enabled } => {
            next.shuffle = match (enabled, &state.shuffle) {
                (true, None) => Some(shuffled(
                    state.queue.len(),
                    state.playback.index(),
                    &mut rng,
                )),
                (true, order) => order.clone(),
                (false, _) => None,
            };
        }
        SessionCommand::SetRepeat { repeat } => next.repeat = repeat,
        SessionCommand::TrackEnded { index } => {
            require_sender(state, ctx)?;
            next.playback = track_ended(state, index, now);
        }
        SessionCommand::PlayerReport {
            index,
            position_ms,
            buffering,
        } => {
            require_sender(state, ctx)?;
            next.playback = report(state.playback, index, position_ms, buffering, now);
        }
    }
    Ok(next)
}

fn paused(state: &SessionState, now: i64, duration: Option<(Id, u64)>) -> Playback {
    match state.playback {
        Playback::Playing { index, .. } | Playback::Buffering { index, .. } => {
            let mut position_ms = position(state, now);
            if let Some((track, duration_ms)) = duration
                && state.queue.get(index) == Some(&track)
            {
                position_ms = position_ms.min(duration_ms);
            }
            Playback::Paused { index, position_ms }
        }
        playback => playback,
    }
}

fn resume(state: &SessionState, now: i64) -> Result<Playback, CommandError> {
    match state.playback {
        Playback::Playing { .. } | Playback::Buffering { .. } => Ok(state.playback),
        Playback::Stopped if state.queue.is_empty() => Err(CommandError::NothingToPlay),
        Playback::Paused { index, position_ms } => {
            require_player(state)?;
            Ok(playing(index, position_ms, now))
        }
        Playback::Stopped => {
            require_player(state)?;
            let first = state.shuffle.as_ref().and_then(|order| order.first());
            Ok(playing(first.copied().unwrap_or(0), 0, now))
        }
    }
}

fn transfer(
    state: &SessionState,
    device_id: Id,
    ctx: Context<'_>,
) -> Result<SessionState, CommandError> {
    if !ctx.players.contains(&device_id) {
        return Err(CommandError::UnknownDevice);
    }
    let mut next = state.clone();
    if state.active_device == Some(device_id) {
        return Ok(next);
    }
    next.active_device = Some(device_id);
    if let Playback::Playing { index, .. } | Playback::Buffering { index, .. } = state.playback {
        next.playback = playing(index, position(state, ctx.now_ms), ctx.now_ms);
    }
    Ok(next)
}

fn remove(state: &SessionState, index: usize, now: i64) -> SessionState {
    let shift = |i: usize| if i > index { i - 1 } else { i };
    let mut next = state.clone();
    next.queue.remove(index);
    if let Some(order) = &mut next.shuffle {
        order.retain(|&i| i != index);
        for i in order.iter_mut() {
            *i = shift(*i);
        }
    }
    next.playback = match state.playback.index() {
        Some(current) if index < current => with_index(state.playback, current - 1),
        Some(current) if index == current => match neighbor(state, current, true) {
            Some(following) if following != current => {
                restart(state.playback, shift(following), now)
            }
            _ => Playback::Stopped,
        },
        _ => state.playback,
    };
    next
}

fn track_ended(state: &SessionState, index: usize, now: i64) -> Playback {
    match state.playback {
        Playback::Playing { index: current, .. } | Playback::Buffering { index: current, .. }
            if current == index =>
        {
            let target = if state.repeat == Repeat::One {
                Some(index)
            } else {
                neighbor(state, index, true)
            };
            target.map_or(Playback::Stopped, |i| playing(i, 0, now))
        }
        playback => playback,
    }
}

fn shuffle_in(
    order: &mut Vec<usize>,
    current: Option<usize>,
    added: std::ops::Range<usize>,
    rng: &mut Rng,
) {
    let after = current
        .and_then(|current| order.iter().position(|&i| i == current))
        .map_or(0, |at| at + 1);
    for entry in added {
        let at = after + rng.below(order.len() - after + 1);
        order.insert(at, entry);
    }
}

fn report(
    playback: Playback,
    index: usize,
    position_ms: u64,
    buffering: bool,
    now: i64,
) -> Playback {
    match playback {
        Playback::Paused { index: current, .. } if current == index => {
            Playback::Paused { index, position_ms }
        }
        Playback::Playing { index: current, .. } | Playback::Buffering { index: current, .. }
            if current == index && buffering =>
        {
            Playback::Buffering { index, position_ms }
        }
        Playback::Playing { index: current, .. }
            if current == index
                && playback.position_at(now).is_some_and(|expected| {
                    expected.abs_diff(position_ms) <= DRIFT_TOLERANCE_MS
                }) =>
        {
            playback
        }
        Playback::Playing { index: current, .. } | Playback::Buffering { index: current, .. }
            if current == index =>
        {
            playing(index, position_ms, now)
        }
        _ => playback,
    }
}

fn neighbor(state: &SessionState, index: usize, forward: bool) -> Option<usize> {
    let len = state.queue.len();
    let at = match &state.shuffle {
        Some(order) => order.iter().position(|&i| i == index)?,
        None => index,
    };
    let wrap = state.repeat == Repeat::All;
    let target = match (forward, at) {
        (true, at) if at + 1 < len => at + 1,
        (true, _) if wrap => 0,
        (false, 0) if wrap => len.checked_sub(1)?,
        (false, at) if at > 0 => at - 1,
        _ => return None,
    };
    match &state.shuffle {
        Some(order) => order.get(target).copied(),
        None => Some(target),
    }
}

fn shuffled(len: usize, first: Option<usize>, rng: &mut Rng) -> Vec<usize> {
    let mut order: Vec<usize> = (0..len).filter(|&i| Some(i) != first).collect();
    for i in (1..order.len()).rev() {
        order.swap(i, rng.below(i + 1));
    }
    if let Some(first) = first.filter(|&first| first < len) {
        order.insert(0, first);
    }
    order
}

/// `SplitMix64`, seeded by the shell so the core stays deterministic.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        let n = u64::try_from(n).unwrap_or(u64::MAX).max(1);
        usize::try_from(z % n).unwrap_or(0)
    }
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
        Playback::Playing { .. } | Playback::Buffering { .. } => playing(index, 0, now),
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
        Playback::Buffering { position_ms, .. } => Playback::Buffering { index, position_ms },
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

fn claims_active_device(state: &SessionState, command: &SessionCommand) -> bool {
    state.active_device.is_none()
        && match command {
            SessionCommand::PlayQueue { .. } | SessionCommand::SkipTo { .. } => true,
            SessionCommand::Resume => !matches!(
                state.playback,
                Playback::Playing { .. } | Playback::Buffering { .. }
            ),
            _ => false,
        }
}

fn require_player(state: &SessionState) -> Result<(), CommandError> {
    state
        .active_device
        .map(drop)
        .ok_or(CommandError::NoActiveDevice)
}

fn require_sender(state: &SessionState, ctx: Context<'_>) -> Result<(), CommandError> {
    if state.active_device == Some(ctx.sender) {
        Ok(())
    } else {
        Err(CommandError::NotActivePlayer)
    }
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
    if old.shuffle != new.shuffle {
        changes.push(SessionChange::Shuffle {
            order: new.shuffle.clone(),
        });
    }
    if old.repeat != new.repeat {
        changes.push(SessionChange::Repeat { repeat: new.repeat });
    }
    if old.members != new.members {
        changes.push(SessionChange::Members {
            members: new.members.clone(),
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
        apply_from(state, command, expected_seq, now_ms, phone())
    }

    fn apply_from(
        state: &SessionState,
        command: SessionCommand,
        expected_seq: Option<u64>,
        now_ms: i64,
        sender: Id,
    ) -> Result<(SessionState, Vec<SessionChange>), CommandError> {
        let players = [phone(), speaker()];
        let ctx = Context {
            now_ms,
            players: &players,
            sender,
            role: MemberRole::Owner,
            seed: 7,
            duration: None,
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
            ..SessionState::default()
        }
    }

    fn with(mut state: SessionState, shuffle: Option<Vec<usize>>, repeat: Repeat) -> SessionState {
        state.shuffle = shuffle;
        state.repeat = repeat;
        state
    }

    fn ended(index: usize) -> SessionCommand {
        SessionCommand::TrackEnded { index }
    }

    fn report(index: usize, position_ms: u64, buffering: bool) -> SessionCommand {
        SessionCommand::PlayerReport {
            index,
            position_ms,
            buffering,
        }
    }

    #[test]
    fn a_track_end_advances_once_and_only_from_the_active_player() {
        let state = playing_at(0, 0);
        let advanced = run(&state, ended(0), 9);
        assert_eq!(advanced.playback, playing(1, 0, 9));
        assert_eq!(
            apply_at(&advanced, ended(0), Some(state.seq), 10),
            Err(CommandError::StaleSeq {
                current: advanced.seq
            }),
            "a late or repeated end is stale"
        );
        assert_eq!(
            apply_at(&state, ended(0), None, 9),
            Err(CommandError::SeqRequired)
        );
        assert_eq!(
            apply_from(&state, ended(0), Some(state.seq), 9, speaker()),
            Err(CommandError::NotActivePlayer)
        );
        let (same, changes) = apply_at(&advanced, ended(0), Some(advanced.seq), 10).unwrap();
        assert_eq!(
            (same, changes),
            (advanced.clone(), vec![]),
            "an end for an entry that is not current changes nothing"
        );
        let paused = run(&state, SessionCommand::Pause, 5);
        assert_eq!(run(&paused, ended(0), 9).playback, paused.playback);
        assert_eq!(
            run(&playing_at(2, 0), ended(2), 9).playback,
            Playback::Stopped
        );
    }

    #[test]
    fn repeat_modes_decide_what_follows_the_end() {
        let one = with(playing_at(1, 0), None, Repeat::One);
        assert_eq!(run(&one, ended(1), 9).playback, playing(1, 0, 9));
        assert_eq!(
            run(&one, SessionCommand::Next, 9).playback,
            playing(2, 0, 9),
            "skipping by hand still moves on"
        );

        let all = with(playing_at(2, 0), None, Repeat::All);
        assert_eq!(run(&all, ended(2), 9).playback, playing(0, 0, 9));
        assert_eq!(
            run(&all, SessionCommand::Next, 9).playback,
            playing(0, 0, 9)
        );
        let first = with(playing_at(0, 0), None, Repeat::All);
        assert_eq!(
            run(&first, SessionCommand::Previous, 0).playback,
            playing(2, 0, 0)
        );
        assert_eq!(
            run(&all, SessionCommand::Remove { index: 2 }, 9).playback,
            playing(0, 0, 9)
        );

        let (state, changes) = apply_at(
            &playing_at(0, 0),
            SessionCommand::SetRepeat {
                repeat: Repeat::All,
            },
            None,
            0,
        )
        .unwrap();
        assert_eq!(state.repeat, Repeat::All);
        assert_eq!(
            changes,
            [SessionChange::Repeat {
                repeat: Repeat::All
            }]
        );
    }

    #[test]
    fn player_reports_freeze_and_correct_the_position() {
        let state = playing_at(0, 0);
        let stalled = run(&state, report(0, 4_000, true), 5_000);
        assert_eq!(
            stalled.playback,
            Playback::Buffering {
                index: 0,
                position_ms: 4_000
            }
        );
        assert_eq!(stalled.playback.position_at(60_000), Some(4_000));
        let flowing = run(&stalled, report(0, 4_000, false), 9_000);
        assert_eq!(flowing.playback, playing(0, 4_000, 9_000));

        let (same, changes) =
            apply_at(&flowing, report(0, 4_800, false), Some(flowing.seq), 10_000).unwrap();
        assert_eq!(
            (same.seq, changes),
            (flowing.seq, vec![]),
            "small drift is not news"
        );
        assert_eq!(
            run(&flowing, report(0, 2_000, false), 10_000).playback,
            playing(0, 2_000, 10_000)
        );

        assert_eq!(
            run(&stalled, SessionCommand::Pause, 99_000).playback,
            Playback::Paused {
                index: 0,
                position_ms: 4_000
            }
        );
        let paused = run(&state, SessionCommand::Pause, 5_000);
        assert_eq!(
            run(&paused, report(0, 4_900, false), 6_000).playback,
            Playback::Paused {
                index: 0,
                position_ms: 4_900
            },
            "a paused player can correct the position"
        );
        assert_eq!(
            run(&state, report(1, 0, true), 1).playback,
            state.playback,
            "reports about another entry are ignored"
        );
        assert_eq!(
            apply_from(&state, report(0, 0, true), Some(state.seq), 0, speaker()),
            Err(CommandError::NotActivePlayer)
        );
    }

    #[test]
    fn reports_sent_before_a_change_cannot_undo_it() {
        let state = playing_at(0, 0);
        let late = report(0, 120_000, false);
        let commands = [
            SessionCommand::Seek {
                position_ms: 10_000,
            },
            SessionCommand::SkipTo { index: 0 },
            SessionCommand::Pause,
            SessionCommand::PlayQueue {
                tracks: tracks(2),
                start_index: 0,
            },
        ];
        for command in commands {
            let changed = run(&state, command, 120_000);
            assert_eq!(
                apply_at(&changed, late.clone(), Some(state.seq), 120_050),
                Err(CommandError::StaleSeq {
                    current: changed.seq
                })
            );
        }
    }

    #[test]
    fn shuffle_keeps_the_current_entry_and_walks_a_permutation() {
        let mut state = playing_at(2, 0);
        state.queue = tracks(6);
        let shuffled = run(&state, SessionCommand::SetShuffle { enabled: true }, 0);
        let order = shuffled.shuffle.clone().unwrap();
        assert_eq!(order[0], 2);
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, [0, 1, 2, 3, 4, 5]);
        assert_eq!(shuffled.queue, state.queue, "the queue keeps its order");

        let mut walked = vec![2];
        let mut at = shuffled.clone();
        for _ in 1..6 {
            at = run(&at, SessionCommand::Next, 0);
            walked.push(at.playback.index().unwrap());
        }
        assert_eq!(walked, order);
        assert_eq!(
            run(&at, SessionCommand::Next, 0).playback,
            Playback::Stopped
        );
        assert_eq!(
            run(&at, SessionCommand::Previous, 0).playback.index(),
            Some(order[4])
        );

        let plain = run(&at, SessionCommand::SetShuffle { enabled: false }, 0);
        assert_eq!(plain.shuffle, None);
        assert_eq!(plain.playback, at.playback);
    }

    #[test]
    fn shuffled_queues_stay_consistent_through_edits() {
        let state = with(playing_at(1, 0), Some(vec![1, 2, 0]), Repeat::Off);
        let grown = run(&state, SessionCommand::Enqueue { tracks: tracks(2) }, 0);
        let order = grown.shuffle.clone().unwrap();
        assert_eq!(order.len(), 5);
        assert_eq!(order[0], 1, "new entries come after the current one");
        assert!(order.contains(&3) && order.contains(&4));

        let removed = run(&state, SessionCommand::Remove { index: 0 }, 0);
        assert_eq!(removed.shuffle, Some(vec![0, 1]));
        assert_eq!(removed.playback, playing(0, 0, 0));
        let current_removed = run(&state, SessionCommand::Remove { index: 1 }, 4);
        assert_eq!(current_removed.shuffle, Some(vec![1, 0]));
        assert_eq!(
            current_removed.playback,
            playing(1, 0, 4),
            "the next entry in play order takes over"
        );

        let replaced = run(
            &state,
            SessionCommand::PlayQueue {
                tracks: tracks(4),
                start_index: 3,
            },
            0,
        );
        assert_eq!(
            replaced.shuffle.as_ref().map(|o| (o.len(), o[0])),
            Some((4, 3))
        );

        let mut stopped = state.clone();
        stopped.playback = Playback::Stopped;
        assert_eq!(
            run(&stopped, SessionCommand::Resume, 3).playback,
            playing(1, 0, 3),
            "a stopped shuffled queue starts at its first entry in play order"
        );
    }

    #[test]
    fn play_queue_needs_a_player_and_a_valid_start() {
        let idle = SessionState::default();
        let play = |start_index| SessionCommand::PlayQueue {
            tracks: tracks(3),
            start_index,
        };
        assert_eq!(
            apply_from(&idle, play(0), None, 0, Id::from(3)),
            Err(CommandError::NoActiveDevice),
            "a sender that is not a player cannot claim the session"
        );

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
        let (state, changes) = device_left(&playing_at(1, 1_000), phone(), 3_000, None);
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
            apply_from(
                &state,
                SessionCommand::Resume,
                Some(state.seq),
                0,
                Id::from(3)
            ),
            Err(CommandError::NoActiveDevice),
            "a device that is not a player cannot resume"
        );

        let other = playing_at(1, 1_000);
        assert_eq!(
            device_left(&other, speaker(), 3_000, None),
            (other.clone(), vec![]),
            "other devices leaving change nothing"
        );
    }

    #[test]
    fn a_player_claims_a_cold_session_with_the_command_that_needs_it() {
        let cold = SessionState {
            seq: 5,
            queue: tracks(3),
            playback: Playback::Paused {
                index: 1,
                position_ms: 2_000,
            },
            ..SessionState::default()
        };

        let (resumed, changes) =
            apply_from(&cold, SessionCommand::Resume, Some(cold.seq), 9, speaker()).unwrap();
        assert_eq!(resumed.active_device, Some(speaker()));
        assert_eq!(resumed.playback, playing(1, 2_000, 9));
        assert!(changes.contains(&SessionChange::ActiveDevice {
            device_id: Some(speaker())
        }));

        let (played, _) = apply_from(
            &SessionState::default(),
            SessionCommand::PlayQueue {
                tracks: tracks(2),
                start_index: 1,
            },
            None,
            4,
            phone(),
        )
        .unwrap();
        assert_eq!(played.active_device, Some(phone()));
        assert_eq!(played.playback, playing(1, 0, 4));

        let (skipped, _) = apply_from(
            &cold,
            SessionCommand::SkipTo { index: 2 },
            Some(cold.seq),
            7,
            phone(),
        )
        .unwrap();
        assert_eq!(skipped.active_device, Some(phone()));
        assert_eq!(skipped.playback, playing(2, 0, 7));
    }

    #[test]
    fn only_a_player_claims_a_cold_session_and_a_no_op_resume_claims_nothing() {
        let cold = SessionState {
            queue: tracks(3),
            playback: Playback::Paused {
                index: 0,
                position_ms: 1_000,
            },
            ..SessionState::default()
        };
        assert_eq!(
            apply_from(
                &cold,
                SessionCommand::Resume,
                Some(cold.seq),
                9,
                Id::from(3)
            ),
            Err(CommandError::NoActiveDevice)
        );

        let mut playing = playing_at(0, 0);
        playing.active_device = None;
        let (resumed, changes) = apply_from(
            &playing,
            SessionCommand::Resume,
            Some(playing.seq),
            9,
            speaker(),
        )
        .unwrap();
        assert_eq!(resumed.active_device, None);
        assert!(changes.is_empty(), "{changes:?}");
    }

    #[test]
    fn a_departed_device_never_pauses_past_the_track() {
        let state = playing_at(1, 25_000);
        let duration = Some((state.queue[1], 28_000));
        let (left, _) = device_left(&state, phone(), 60_000, duration);
        assert_eq!(
            left.playback,
            Playback::Paused {
                index: 1,
                position_ms: 28_000
            }
        );
    }

    #[test]
    fn pausing_never_stores_a_position_past_the_track() {
        let state = playing_at(0, 25_000);
        let players = [phone()];
        let ctx = Context {
            now_ms: 60_000,
            players: &players,
            sender: phone(),
            role: MemberRole::Owner,
            seed: 7,
            duration: Some((state.queue[0], 28_000)),
        };
        let (paused, _) = apply(&state, SessionCommand::Pause, Some(state.seq), ctx).unwrap();
        assert_eq!(
            paused.playback,
            Playback::Paused {
                index: 0,
                position_ms: 28_000
            }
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

    #[test]
    fn contributors_only_add_to_the_queue_but_still_report_as_players() {
        let state = playing_at(0, 0);
        let as_contributor = |command: SessionCommand, sender: Id| {
            let players = [phone(), speaker()];
            let ctx = Context {
                now_ms: 9,
                players: &players,
                sender,
                role: MemberRole::Contributor,
                seed: 7,
                duration: None,
            };
            apply(&state, command, Some(state.seq), ctx)
        };
        for command in [
            SessionCommand::Pause,
            SessionCommand::Next,
            SessionCommand::SetVolume { volume: 10 },
            SessionCommand::Remove { index: 0 },
            SessionCommand::TransferTo {
                device_id: speaker(),
            },
        ] {
            assert_eq!(
                as_contributor(command.clone(), speaker()),
                Err(CommandError::Forbidden),
                "{command:?}"
            );
        }
        let (queued, _) =
            as_contributor(SessionCommand::Enqueue { tracks: tracks(1) }, speaker()).unwrap();
        assert_eq!(queued.queue.len(), 4);
        assert!(
            as_contributor(ended(0), phone()).is_ok(),
            "the active player reports whatever its owner's role"
        );
        for role in [MemberRole::Owner, MemberRole::Controller] {
            assert_eq!(authorize(role, &SessionCommand::Pause), Ok(()));
        }
    }
}
