use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::extract::ws::Utf8Bytes;
use claveso_protocol::limits::MAX_QUEUE_LEN;
use claveso_protocol::{
    ConnectDevice, DeviceStatus, Id, Invitation, Invitations, MemberRole, Playback, ServerMessage,
    SessionCommand, SessionMember, SessionState,
};
use governor::clock::{Clock as _, DefaultClock};
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::{CancellationToken, WaitForCancellationFuture};
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TrackedFuture;

use super::jam::{self, JamError};
use super::machine::{self, CommandError, Context};
use crate::auth::{AuthService, valid_username};
use crate::catalog::CatalogService;
use crate::db::now_ms;
use crate::metrics::Metrics;
use crate::settings::SettingsService;

const UPDATE_BUFFER: usize = 64;
const STARTED_BUFFER: usize = 64;
const INVITES_PER_MINUTE: NonZeroU32 = NonZeroU32::new(10).unwrap();
/// A socket stuck sending to a frozen client must not hold up shutdown.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(3);
pub const INVITATION_TTL: Duration = Duration::from_mins(15);

#[derive(Clone)]
pub struct ConnectService(Arc<Inner>);

struct Inner {
    world: Mutex<World>,
    auth: AuthService,
    catalog: CatalogService,
    metrics: Metrics,
    settings: SettingsService,
    started: broadcast::Sender<StartedTrack>,
    cancel: CancellationToken,
    tasks: TaskTracker,
    open: Mutex<OpenSockets>,
    invites: DefaultKeyedRateLimiter<Id>,
    #[cfg(test)]
    command_quota: Mutex<Option<Quota>>,
}

#[derive(Default)]
struct OpenSockets {
    devices: HashMap<i64, usize>,
    users: HashMap<i64, usize>,
}

pub struct SocketSlot {
    connect: ConnectService,
    user_id: i64,
    device_id: i64,
}

impl Drop for SocketSlot {
    fn drop(&mut self) {
        self.connect.close_socket(self.user_id, self.device_id);
    }
}

impl std::fmt::Debug for ConnectService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectService").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct World {
    sessions: HashMap<Id, Session>,
    personal: HashMap<Id, Id>,
    guest_in: HashMap<Id, Id>,
    /// Sessions a shared device sits in while nobody uses it.
    standby: HashMap<Id, Id>,
    devices: BTreeMap<Id, Presence>,
    users: HashMap<Id, broadcast::Sender<Utf8Bytes>>,
    invitations: Vec<Invite>,
    next_epoch: u64,
}

struct Session {
    state: SessionState,
    queuers: Vec<Id>,
    updates: broadcast::Sender<Utf8Bytes>,
}

enum QueueUpdate {
    Replace(usize),
    Extend(usize),
    Remove(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Joining {
    pub user_id: Id,
    pub username: String,
    pub device_id: Id,
    pub name: String,
    pub player: bool,
    pub shared: bool,
}

struct Presence {
    device: Joining,
    session: Id,
    link: Link,
    home: watch::Sender<Id>,
    cancel: CancellationToken,
}

enum Link {
    Connected { sockets: usize },
    Grace { epoch: u64 },
}

struct Invite {
    invitation: Invitation,
    from: Id,
    to: Id,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listening {
    pub user_id: i64,
    pub guests: Vec<String>,
    pub device: Option<String>,
    pub track_id: i64,
    pub playback: claveso_protocol::Playback,
}

/// A track started playing, for best-effort now-playing reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedTrack {
    /// Everyone listening in the session.
    pub user_ids: Vec<i64>,
    pub track_id: i64,
    pub started_at_ms: i64,
}

/// Whose listening a device's playback is, and which tracks it may use through its session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Access {
    pub listener: i64,
    pub queued: Vec<i64>,
}

pub struct Joined {
    pub home: watch::Receiver<Id>,
    pub personal: Option<broadcast::Receiver<Utf8Bytes>>,
    pub cancel: CancellationToken,
}

pub struct Attached {
    pub frames: Vec<Utf8Bytes>,
    pub updates: broadcast::Receiver<Utf8Bytes>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserRef {
    pub user_id: Id,
    pub username: String,
}

impl ConnectService {
    #[must_use]
    pub fn new(
        auth: AuthService,
        catalog: CatalogService,
        metrics: Metrics,
        settings: SettingsService,
    ) -> Self {
        Self(Arc::new(Inner {
            world: Mutex::new(World::default()),
            auth,
            catalog,
            metrics,
            settings,
            started: broadcast::channel(STARTED_BUFFER).0,
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
            open: Mutex::new(OpenSockets::default()),
            invites: RateLimiter::keyed(Quota::per_minute(INVITES_PER_MINUTE)),
            #[cfg(test)]
            command_quota: Mutex::new(None),
        }))
    }

    pub fn open_socket(&self, user_id: i64, device_id: i64) -> Option<SocketSlot> {
        let mut open = self.0.open.lock().unwrap_or_else(PoisonError::into_inner);
        if open.devices.get(&device_id).copied().unwrap_or(0) >= super::MAX_SOCKETS_PER_DEVICE
            || open.users.get(&user_id).copied().unwrap_or(0) >= super::MAX_SOCKETS_PER_USER
        {
            return None;
        }
        *open.devices.entry(device_id).or_default() += 1;
        *open.users.entry(user_id).or_default() += 1;
        Some(SocketSlot {
            connect: self.clone(),
            user_id,
            device_id,
        })
    }

    fn close_socket(&self, user_id: i64, device_id: i64) {
        let mut open = self.0.open.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = open.devices.get_mut(&device_id) {
            *count -= 1;
            if *count == 0 {
                open.devices.remove(&device_id);
            }
        }
        if let Some(count) = open.users.get_mut(&user_id) {
            *count -= 1;
            if *count == 0 {
                open.users.remove(&user_id);
            }
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn open_sockets(&self, device_id: i64) -> usize {
        let open = self.0.open.lock().unwrap_or_else(PoisonError::into_inner);
        open.devices.get(&device_id).copied().unwrap_or(0)
    }

    /// Tracks that start playing, for the listens worker; best effort.
    #[must_use]
    pub fn subscribe_started(&self) -> broadcast::Receiver<StartedTrack> {
        self.0.started.subscribe()
    }

    #[must_use]
    pub fn metrics(&self) -> &Metrics {
        &self.0.metrics
    }

    #[cfg(test)]
    pub(crate) fn command_quota(&self) -> Quota {
        self.0
            .command_quota
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .unwrap_or_else(|| {
                Quota::per_second(
                    NonZeroU32::new(super::MAX_COMMANDS_PER_SECOND).unwrap_or(NonZeroU32::MIN),
                )
            })
    }

    #[cfg(test)]
    pub(crate) fn set_command_quota(&self, quota: Quota) {
        *self
            .0
            .command_quota
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(quota);
    }

    /// A failed check counts as active, so a database hiccup does not drop players.
    pub async fn revoked(&self, device_id: i64) -> bool {
        match self.0.auth.device_active(device_id).await {
            Ok(active) => !active,
            Err(err) => {
                tracing::warn!(error = %err, "cannot check device");
                false
            }
        }
    }

    /// An open socket counts as use, so a player that only talks over Connect never expires.
    pub async fn keep_alive(&self, device_id: i64) {
        if let Err(err) = self.0.auth.touch_device(device_id).await {
            tracing::warn!(error = %err, "cannot record device activity");
        }
    }

    pub fn track<F: Future>(&self, future: F) -> TrackedFuture<F> {
        self.0.tasks.track_future(future)
    }

    pub fn cancelled(&self) -> WaitForCancellationFuture<'_> {
        self.0.cancel.cancelled()
    }

    /// Closes every socket and waits for them and pending presence timers.
    pub async fn shutdown(&self) {
        self.0.cancel.cancel();
        self.0.tasks.close();
        let _ = tokio::time::timeout(SHUTDOWN_WAIT, self.0.tasks.wait()).await;
    }

    /// Every session with a current track, for the admin overview.
    #[must_use]
    pub fn listening(&self) -> Vec<Listening> {
        let world = self.world();
        world
            .sessions
            .values()
            .filter_map(|session| {
                let state = &session.state;
                let owner = jam::owner(state)?;
                let index = state.playback.index()?;
                let device = state
                    .active_device
                    .and_then(|id| world.devices.get(&id))
                    .map(|presence| presence.device.name.clone());
                Some(Listening {
                    user_id: owner.user_id.get(),
                    guests: state
                        .members
                        .iter()
                        .skip(1)
                        .map(|member| member.username.clone())
                        .collect(),
                    device,
                    track_id: state.queue.get(index)?.get(),
                    playback: state.playback,
                })
            })
            .collect()
    }

    #[must_use]
    pub async fn access(&self, user_id: i64, device_id: i64) -> Access {
        let (listener, queued) = self.world().access(Id::from(user_id), Id::from(device_id));
        let pairs: Vec<(i64, i64)> = queued
            .into_iter()
            .map(|(track, queuer)| (track, queuer.get()))
            .collect();
        let queued = match self.0.catalog.playable_tracks(&pairs).await {
            Ok(allowed) => allowed,
            Err(err) => {
                tracing::warn!(error = %err, "cannot check queued tracks");
                Vec::new()
            }
        };
        Access { listener, queued }
    }

    #[must_use]
    pub fn seq(&self, device_id: Id) -> u64 {
        self.world().seq_of(device_id)
    }

    #[must_use]
    pub fn notifications(&self, device_id: Id) -> Option<broadcast::Receiver<Utf8Bytes>> {
        let mut world = self.world();
        let presence = world.devices.get(&device_id)?;
        if presence.device.shared {
            return None;
        }
        let user_id = presence.device.user_id;
        Some(
            world
                .users
                .entry(user_id)
                .or_insert_with(|| broadcast::channel(UPDATE_BUFFER).0)
                .subscribe(),
        )
    }

    pub fn revoke_device(&self, device_id: i64) {
        if let Some(presence) = self.world().devices.get(&Id::from(device_id)) {
            presence.cancel.cancel();
        }
    }

    pub fn forget_user_devices(&self, user_id: i64) {
        self.world()
            .forget_user_devices(Id::from(user_id), now_ms());
    }

    pub fn forget_user(&self, user_id: i64) {
        let user = Id::from(user_id);
        let now = now_ms();
        let mut world = self.world();
        world.forget_user_devices(user, now);
        world.forget_user(user, now);
    }

    #[tracing::instrument(skip(self, device), fields(device_id = %device.device_id, shared = device.shared))]
    pub fn join(&self, device: Joining) -> Joined {
        let mut world = self.world();
        let user_id = device.user_id;
        let shared = device.shared;
        let (home, cancel) = world.join(device, now_ms());
        let personal = (!shared).then(|| {
            world
                .users
                .entry(user_id)
                .or_insert_with(|| broadcast::channel(UPDATE_BUFFER).0)
                .subscribe()
        });
        Joined {
            home,
            personal,
            cancel,
        }
    }

    #[must_use]
    pub fn attach(&self, device_id: Id) -> Option<Attached> {
        let mut world = self.world();
        world.prune(now_ms());
        let presence = world.devices.get(&device_id)?;
        let session = world.sessions.get(&presence.session)?;
        let updates = session.updates.subscribe();
        let invitations = if presence.device.shared {
            Invitations::default()
        } else {
            world.invitations_of(presence.device.user_id)
        };
        let frames = vec![frame(&ServerMessage::Welcome {
            device_id,
            server_time_ms: now_ms(),
            session: session.state.clone(),
            devices: world.device_list(presence.session),
            invitations,
        })];
        Some(Attached { frames, updates })
    }

    pub async fn command(
        &self,
        user_id: Id,
        device_id: Id,
        id: u64,
        expected_seq: Option<u64>,
        command: SessionCommand,
    ) -> Utf8Bytes {
        let (result, seq) = self
            .run_command(user_id, device_id, expected_seq, command)
            .await;
        frame(&match result {
            Ok(()) => ServerMessage::Accepted { id, seq },
            Err(err) => ServerMessage::Rejected {
                id: Some(id),
                code: err.code().to_owned(),
                message: err.to_string(),
                seq,
            },
        })
    }

    #[tracing::instrument(
        name = "connect.command",
        skip(self, user_id, device_id, expected_seq, command),
        fields(%user_id, %device_id, command = machine::command_name(&command), result)
    )]
    async fn run_command(
        &self,
        user_id: Id,
        device_id: Id,
        expected_seq: Option<u64>,
        command: SessionCommand,
    ) -> (Result<(), CommandError>, u64) {
        let name = machine::command_name(&command);
        let checked = self.check_tracks(user_id.get(), &command).await;
        let duration = if matches!(
            command,
            SessionCommand::Pause | SessionCommand::TransferTo { .. }
        ) {
            self.playing_duration(device_id).await
        } else {
            None
        };
        let seed = getrandom::u64().unwrap_or_else(|_| now_ms().cast_unsigned());
        let (result, seq) = {
            let mut world = self.world();
            match checked {
                Ok(()) => world.command(
                    user_id,
                    device_id,
                    command,
                    expected_seq,
                    now_ms(),
                    seed,
                    duration,
                ),
                Err(err) => (Err(err), world.seq_of(device_id)),
            }
        };
        let outcome = match &result {
            Ok(Applied {
                claimed,
                released,
                changed,
                ..
            }) => {
                if *claimed {
                    self.0.metrics.connect_shared("claimed");
                }
                if *released {
                    self.0.metrics.connect_shared("released");
                }
                if *changed { "applied" } else { "unchanged" }
            }
            Err(err) => err.code(),
        };
        tracing::Span::current().record("result", outcome);
        self.0.metrics.connect_command(name, outcome);
        if let Ok(applied) = &result
            && let Some(started) = &applied.started
        {
            let _ = self.0.started.send(started.clone());
        }
        (result.map(drop), seq)
    }

    /// Appends tracks to the device's session queue; returns the new session revision.
    ///
    /// # Errors
    ///
    /// [`CommandError`] when the device is not in a session, its role cannot change the queue,
    /// the queue is full, or a track is not playable by the user.
    pub async fn enqueue(
        &self,
        user_id: Id,
        device_id: Id,
        tracks: Vec<Id>,
    ) -> Result<u64, CommandError> {
        let (result, seq) = self
            .run_command(user_id, device_id, None, SessionCommand::Enqueue { tracks })
            .await;
        result.map(|()| seq)
    }

    /// Tracks in the user's session queue, whether or not this device has an open socket.
    #[must_use]
    pub fn queued(&self, user_id: i64, device_id: i64) -> Vec<i64> {
        let world = self.world();
        let session = world
            .devices
            .get(&Id::from(device_id))
            .map(|presence| presence.session)
            .or_else(|| world.current_of(Id::from(user_id)))
            .and_then(|id| world.sessions.get(&id));
        session.map_or_else(Vec::new, |session| {
            session.state.queue.iter().map(|id| id.get()).collect()
        })
    }

    #[tracing::instrument(skip(self, device_id), fields(%device_id))]
    pub fn leave(&self, device_id: Id) {
        let Some(epoch) = self.world().disconnect(device_id) else {
            return;
        };
        let left_at = now_ms();
        let grace = self.0.settings.current().connect.presence_grace();
        let service = self.clone();
        self.0.tasks.spawn(async move {
            tokio::select! {
                () = tokio::time::sleep(grace) => {
                    let duration = service.playing_duration(device_id).await;
                    service.world().expire(device_id, epoch, left_at, duration);
                }
                () = service.0.cancel.cancelled() => {}
            }
        });
    }

    #[cfg(test)]
    pub(crate) fn grace_epoch(&self, device_id: Id) -> Option<u64> {
        let world = self.world();
        match world.devices.get(&device_id) {
            Some(Presence {
                link: Link::Grace { epoch },
                ..
            }) => Some(*epoch),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn expire_grace_epoch(&self, device_id: Id, epoch: u64, now: i64) {
        self.world().expire(device_id, epoch, now, None);
    }

    /// Moves a connected device to standby or back to its owner's session.
    #[tracing::instrument(skip(self))]
    pub fn set_shared(&self, device_id: i64, shared: bool) {
        self.world()
            .set_shared(Id::from(device_id), shared, now_ms());
    }

    #[tracing::instrument(name = "connect.jam.invite", skip_all, fields(user_id = %actor.user_id, ?role), err(level = "info"))]
    pub async fn invite(
        &self,
        actor: &UserRef,
        username: &str,
        role: MemberRole,
    ) -> Result<Invitation, JamError> {
        let username = valid_username(username).map_err(|_| JamError::UnknownUser)?;
        self.0.invites.check_key(&actor.user_id).map_err(|until| {
            let wait = until.wait_time_from(DefaultClock::default().now());
            JamError::TooManyInvitations(wait)
        })?;
        let found = self.0.auth.find_user(username).await.map_err(|err| {
            tracing::error!(error = %err, "cannot look up the invited user");
            JamError::Internal
        })?;
        let invitee = SessionMember {
            user_id: found.map_or_else(new_id, |(id, _)| Id::from(id)),
            username: username.to_owned(),
            role,
        };
        let result = self.world().invite(actor, invitee, now_ms());
        self.jam_metric("invite", &result);
        result
    }

    #[must_use]
    pub fn invitations(&self, user_id: Id) -> Invitations {
        let mut world = self.world();
        world.prune(now_ms());
        world.invitations_of(user_id)
    }

    #[tracing::instrument(name = "connect.jam.join", skip_all, fields(user_id = %user.user_id), err(level = "info"))]
    pub fn accept(&self, user: &UserRef, invitation_id: Id) -> Result<(), JamError> {
        let result = self.world().accept(user, invitation_id, now_ms());
        self.jam_metric("accept", &result);
        result
    }

    #[tracing::instrument(skip_all, fields(%user_id), err(level = "info"))]
    pub fn dismiss(&self, user_id: Id, invitation_id: Id) -> Result<(), JamError> {
        let result = self.world().dismiss(user_id, invitation_id);
        self.jam_metric("dismiss", &result);
        result
    }

    #[tracing::instrument(skip_all, fields(user_id = %actor.user_id, %member), err(level = "info"))]
    pub fn set_role(&self, actor: &UserRef, member: Id, role: MemberRole) -> Result<(), JamError> {
        let result = self.world().set_role(actor, member, role);
        self.jam_metric("set_role", &result);
        result
    }

    /// The owner removes `member`, or `member` is the actor and leaves.
    #[tracing::instrument(name = "connect.jam.leave", skip_all, fields(user_id = %actor.user_id, %member), err(level = "info"))]
    pub fn remove(&self, actor: &UserRef, member: Id) -> Result<(), JamError> {
        let result = self.world().remove(actor, member, now_ms());
        self.jam_metric(
            if actor.user_id == member {
                "leave"
            } else {
                "remove"
            },
            &result,
        );
        result
    }

    pub fn leave_jam(&self, user: &UserRef) -> Result<(), JamError> {
        self.remove(user, user.user_id)
    }

    #[tracing::instrument(name = "connect.jam.end", skip(self, owner), fields(user_id = %owner.user_id), err(level = "info"))]
    pub fn end(&self, owner: &UserRef) -> Result<(), JamError> {
        let result = self.world().end(owner, now_ms());
        self.jam_metric("end", &result);
        result
    }

    fn jam_metric<T>(&self, action: &'static str, result: &Result<T, JamError>) {
        let outcome = match result {
            Ok(_) => "ok",
            Err(err) => err.code(),
        };
        self.0.metrics.connect_jam(action, outcome);
    }

    async fn check_tracks(
        &self,
        user_id: i64,
        command: &SessionCommand,
    ) -> Result<(), CommandError> {
        let (SessionCommand::PlayQueue { tracks, .. } | SessionCommand::Enqueue { tracks }) =
            command
        else {
            return Ok(());
        };
        if tracks.len() > MAX_QUEUE_LEN {
            return Err(CommandError::QueueTooLong);
        }
        let ids: Vec<i64> = tracks.iter().map(|id| id.get()).collect();
        match self.0.catalog.can_play_all(user_id, &ids).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(CommandError::UnknownTrack),
            Err(err) => {
                tracing::error!(error = %err, "cannot check queued tracks");
                Err(CommandError::Internal)
            }
        }
    }

    fn world(&self) -> MutexGuard<'_, World> {
        self.0.world.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn playing_duration(&self, device_id: Id) -> Option<(Id, u64)> {
        let track = {
            let world = self.world();
            world.playing_track(device_id)
        }?;
        match self.0.catalog.track_duration(track.get()).await {
            Ok(duration) => duration.map(|duration| (track, duration)),
            Err(err) => {
                tracing::warn!(error = %err, "cannot read the track duration");
                None
            }
        }
    }
}

struct Applied {
    changed: bool,
    claimed: bool,
    released: bool,
    started: Option<StartedTrack>,
}

impl World {
    fn join(&mut self, device: Joining, now: i64) -> (watch::Receiver<Id>, CancellationToken) {
        let id = device.device_id;
        if let Some(presence) = self.devices.get_mut(&id) {
            if let Link::Connected { sockets } = &mut presence.link {
                *sockets += 1;
                let player = presence.device.player || device.player;
                let changed =
                    presence.device.name != device.name || presence.device.player != player;
                presence.device.name = device.name;
                presence.device.player = player;
                let home = presence.home.subscribe();
                let cancel = presence.cancel.clone();
                if changed {
                    self.announce_devices(id);
                }
                return (home, cancel);
            }
            presence.link = Link::Connected { sockets: 1 };
            let changed = presence.device != device;
            let from = presence.session;
            presence.device.clone_from(&device);
            let home = presence.home.subscribe();
            let cancel = presence.cancel.clone();
            let target = self.target(&device);
            self.move_device(id, target, now, None);
            if changed || from != target {
                self.announce_devices(id);
            }
            return (home, cancel);
        }
        let target = self.target(&device);
        let (home, receiver) = watch::channel(target);
        let cancel = CancellationToken::new();
        self.devices.insert(
            id,
            Presence {
                device,
                session: target,
                link: Link::Connected { sockets: 1 },
                home,
                cancel: cancel.clone(),
            },
        );
        self.announce_devices(id);
        (receiver, cancel)
    }

    /// Where a device belongs right now, creating that session if needed.
    fn target(&mut self, device: &Joining) -> Id {
        if !device.shared {
            return self.current(device.user_id, &device.username);
        }
        if let Some(presence) = self.devices.get(&device.device_id)
            && presence.device.shared
            && self.sessions.contains_key(&presence.session)
        {
            return presence.session;
        }
        self.standby_for(device.device_id)
    }

    fn current(&mut self, user_id: Id, username: &str) -> Id {
        if let Some(session) = self.guest_in.get(&user_id) {
            return *session;
        }
        self.personal(user_id, username)
    }

    fn current_of(&self, user_id: Id) -> Option<Id> {
        self.guest_in
            .get(&user_id)
            .or_else(|| self.personal.get(&user_id))
            .copied()
    }

    fn personal(&mut self, user_id: Id, username: &str) -> Id {
        if let Some(session) = self.personal.get(&user_id) {
            return *session;
        }
        let owner = SessionMember {
            user_id,
            username: username.to_owned(),
            role: MemberRole::Owner,
        };
        let session = self.create_session(vec![owner]);
        self.personal.insert(user_id, session);
        session
    }

    fn standby_for(&mut self, device_id: Id) -> Id {
        if let Some(session) = self.standby.get(&device_id) {
            return *session;
        }
        let session = self.create_session(Vec::new());
        self.standby.insert(device_id, session);
        session
    }

    fn create_session(&mut self, members: Vec<SessionMember>) -> Id {
        let id = new_id();
        let state = SessionState {
            id,
            members,
            ..SessionState::default()
        };
        self.sessions.insert(
            id,
            Session {
                state,
                queuers: Vec::new(),
                updates: broadcast::channel(UPDATE_BUFFER).0,
            },
        );
        id
    }

    /// The old session sees the device leave; the device's sockets reattach to `to`.
    fn move_device(&mut self, device_id: Id, to: Id, now: i64, duration: Option<(Id, u64)>) {
        let Some(presence) = self.devices.get_mut(&device_id) else {
            return;
        };
        let from = presence.session;
        if from == to {
            return;
        }
        presence.session = to;
        presence.home.send_replace(to);
        let shared = presence.device.shared;
        self.device_left(from, device_id, now, duration);
        if self.standby.get(&device_id) == Some(&from) {
            self.standby.remove(&device_id);
            self.sessions.remove(&from);
        }
        if !shared {
            self.send_devices(from);
        }
    }

    fn device_left(
        &mut self,
        session_id: Id,
        device_id: Id,
        now: i64,
        duration: Option<(Id, u64)>,
    ) {
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return;
        };
        let (state, changes) = machine::device_left(&session.state, device_id, now, duration);
        if !changes.is_empty() {
            session.state = state;
            session.send(&ServerMessage::Update {
                seq: session.state.seq,
                changes,
            });
        }
    }

    #[allow(
        clippy::too_many_lines,
        clippy::too_many_arguments,
        reason = "one command path: authorize, apply, update the session, release the device"
    )]
    fn command(
        &mut self,
        user_id: Id,
        device_id: Id,
        command: SessionCommand,
        expected_seq: Option<u64>,
        now: i64,
        seed: u64,
        duration: Option<(Id, u64)>,
    ) -> (Result<Applied, CommandError>, u64) {
        let Some(presence) = self.devices.get(&device_id) else {
            return (Err(CommandError::UnknownDevice), 0);
        };
        let session_id = presence.session;
        let role = if presence.device.shared {
            Some(MemberRole::Controller)
        } else {
            self.sessions
                .get(&session_id)
                .and_then(|session| jam::role_of(&session.state, user_id))
        };
        let seq = self.seq_of(device_id);
        let Some(role) = role else {
            return (Err(CommandError::Forbidden), seq);
        };
        let mut claimed = false;
        if let SessionCommand::TransferTo { device_id: target } = &command
            && self.claimable(*target, session_id)
        {
            if let Err(err) = machine::authorize(role, &command) {
                return (Err(err), seq);
            }
            if expected_seq.is_some_and(|expected| expected != seq) {
                return (Err(CommandError::StaleSeq { current: seq }), seq);
            }
            self.move_device(*target, session_id, now, duration);
            self.announce_devices(*target);
            claimed = true;
        }
        let players = self.players(session_id);
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return (Err(CommandError::UnknownDevice), seq);
        };
        let ctx = Context {
            now_ms: now,
            players: &players,
            sender: device_id,
            role,
            seed,
            duration,
        };
        let queued = match &command {
            SessionCommand::PlayQueue { tracks, .. } => Some(QueueUpdate::Replace(tracks.len())),
            SessionCommand::Enqueue { tracks } => Some(QueueUpdate::Extend(tracks.len())),
            SessionCommand::Remove { index } => Some(QueueUpdate::Remove(*index)),
            _ => None,
        };
        let previous = session.state.active_device;
        let previous_track = session
            .state
            .playback
            .index()
            .and_then(|index| session.state.queue.get(index))
            .map(|id| id.get());
        let (state, changes) = match machine::apply(&session.state, command, expected_seq, ctx) {
            Ok(applied) => applied,
            Err(err) => return (Err(err), session.state.seq),
        };
        let applied = !changes.is_empty();
        if applied {
            session.state = state;
            match queued {
                Some(QueueUpdate::Replace(len)) => session.queuers = vec![user_id; len],
                Some(QueueUpdate::Extend(len)) => {
                    session.queuers.extend(std::iter::repeat_n(user_id, len));
                }
                Some(QueueUpdate::Remove(index)) if index < session.queuers.len() => {
                    session.queuers.remove(index);
                }
                Some(QueueUpdate::Remove(_)) | None => {}
            }
            session.send(&ServerMessage::Update {
                seq: session.state.seq,
                changes,
            });
        }
        let started = if applied {
            match session.state.playback {
                Playback::Playing { index, .. } => session
                    .state
                    .queue
                    .get(index)
                    .map(|id| id.get())
                    .filter(|track| Some(*track) != previous_track)
                    .map(|track| StartedTrack {
                        user_ids: session
                            .state
                            .members
                            .iter()
                            .map(|member| member.user_id.get())
                            .collect(),
                        track_id: track,
                        started_at_ms: now,
                    }),
                _ => None,
            }
        } else {
            None
        };
        let seq = session.state.seq;
        let active = session.state.active_device;
        let released = match previous {
            Some(old) if active != Some(old) && self.is_shared(old) => {
                let standby = self.standby_for(old);
                self.move_device(old, standby, now, None);
                self.announce_devices(old);
                true
            }
            _ => false,
        };
        (
            Ok(Applied {
                changed: applied,
                claimed,
                released,
                started,
            }),
            seq,
        )
    }

    fn claimable(&self, device_id: Id, session_id: Id) -> bool {
        self.devices.get(&device_id).is_some_and(|presence| {
            presence.device.shared
                && presence.device.player
                && presence.session != session_id
                && matches!(presence.link, Link::Connected { .. })
        })
    }

    fn is_shared(&self, device_id: Id) -> bool {
        self.devices
            .get(&device_id)
            .is_some_and(|presence| presence.device.shared)
    }

    fn seq_of(&self, device_id: Id) -> u64 {
        self.devices
            .get(&device_id)
            .and_then(|presence| self.sessions.get(&presence.session))
            .map_or(0, |session| session.state.seq)
    }

    fn playing_track(&self, device_id: Id) -> Option<Id> {
        let session = self.sessions.get(&self.devices.get(&device_id)?.session)?;
        let index = session.state.playback.index()?;
        session.state.queue.get(index).copied()
    }

    fn disconnect(&mut self, device_id: Id) -> Option<u64> {
        let epoch = self.next_epoch;
        let presence = self.devices.get_mut(&device_id)?;
        match &mut presence.link {
            Link::Connected { sockets } if *sockets > 1 => {
                *sockets -= 1;
                return None;
            }
            link => *link = Link::Grace { epoch },
        }
        self.next_epoch += 1;
        Some(epoch)
    }

    fn expire(&mut self, device_id: Id, epoch: u64, now: i64, duration: Option<(Id, u64)>) {
        let still_away = matches!(
            self.devices.get(&device_id),
            Some(Presence { link: Link::Grace { epoch: current }, .. }) if *current == epoch
        );
        if !still_away {
            return;
        }
        let Some(presence) = self.devices.remove(&device_id) else {
            return;
        };
        tracing::info!(%device_id, "device left its session");
        self.device_left(presence.session, device_id, now, duration);
        self.drop_device(&presence, device_id);
    }

    fn forget_device(&mut self, device_id: Id, now: i64) {
        let Some(presence) = self.devices.remove(&device_id) else {
            return;
        };
        presence.cancel.cancel();
        self.device_left(presence.session, device_id, now, None);
        self.drop_device(&presence, device_id);
    }

    fn drop_device(&mut self, presence: &Presence, device_id: Id) {
        if self.standby.get(&device_id) == Some(&presence.session) {
            self.standby.remove(&device_id);
            self.sessions.remove(&presence.session);
        }
        if presence.device.shared {
            self.send_all_devices();
        } else {
            self.send_devices(presence.session);
        }
    }

    fn forget_user_devices(&mut self, user_id: Id, now: i64) {
        let devices: Vec<Id> = self
            .devices
            .values()
            .filter(|p| p.device.user_id == user_id)
            .map(|p| p.device.device_id)
            .collect();
        for device in devices {
            self.forget_device(device, now);
        }
    }

    fn forget_user(&mut self, user_id: Id, now: i64) {
        let owned: Vec<Id> = self
            .sessions
            .iter()
            .filter(|(_, session)| {
                jam::owner(&session.state).is_some_and(|owner| owner.user_id == user_id)
            })
            .map(|(id, _)| *id)
            .collect();
        for session in owned {
            let members = self.sessions[&session].state.members.clone();
            let host = members
                .iter()
                .find(|m| m.user_id == user_id)
                .map(|m| UserRef {
                    user_id: m.user_id,
                    username: m.username.clone(),
                });
            if let Some(host) = &host {
                for member in members.iter().filter(|m| m.user_id != user_id) {
                    let _ = self.remove(host, member.user_id, now);
                }
            }
            let shared: Vec<Id> = self
                .devices
                .values()
                .filter(|presence| presence.session == session && presence.device.shared)
                .map(|presence| presence.device.device_id)
                .collect();
            for device in shared {
                let standby = self.standby_for(device);
                self.move_device(device, standby, now, None);
            }
            self.sessions.remove(&session);
        }
        for session in self.sessions.values_mut() {
            session.state.members.retain(|m| m.user_id != user_id);
        }
        self.personal.remove(&user_id);
        self.guest_in.remove(&user_id);
        self.users.remove(&user_id);
        self.invitations
            .retain(|invite| invite.from != user_id && invite.to != user_id);
    }

    fn set_shared(&mut self, device_id: Id, shared: bool, now: i64) {
        let Some(presence) = self.devices.get_mut(&device_id) else {
            return;
        };
        if presence.device.shared == shared {
            return;
        }
        presence.device.shared = shared;
        let device = presence.device.clone();
        let target = if shared {
            self.standby_for(device_id)
        } else {
            self.current(device.user_id, &device.username)
        };
        self.move_device(device_id, target, now, None);
        self.send_all_devices();
    }

    fn players(&self, session_id: Id) -> Vec<Id> {
        self.devices
            .values()
            .filter(|p| {
                p.session == session_id
                    && p.device.player
                    && matches!(p.link, Link::Connected { .. })
            })
            .map(|p| p.device.device_id)
            .collect()
    }

    fn device_list(&self, session_id: Id) -> Vec<ConnectDevice> {
        let (mut here, elsewhere): (Vec<_>, Vec<_>) = self
            .devices
            .values()
            .filter(|p| p.session == session_id || p.device.shared)
            .map(|p| {
                let status = if p.session == session_id {
                    DeviceStatus::InSession
                } else {
                    match self
                        .sessions
                        .get(&p.session)
                        .and_then(|s| jam::owner(&s.state))
                    {
                        Some(owner) => DeviceStatus::InUse {
                            by: owner.username.clone(),
                        },
                        None => DeviceStatus::Available,
                    }
                };
                ConnectDevice {
                    id: p.device.device_id,
                    name: p.device.name.clone(),
                    player: p.device.player,
                    user_id: p.device.user_id,
                    shared: p.device.shared,
                    status,
                }
            })
            .partition(|device| device.status == DeviceStatus::InSession);
        here.extend(elsewhere);
        here
    }

    /// Shared devices show up in every session, so their changes reach all of them.
    fn announce_devices(&self, device_id: Id) {
        match self.devices.get(&device_id) {
            Some(presence) if !presence.device.shared => self.send_devices(presence.session),
            _ => self.send_all_devices(),
        }
    }

    fn send_devices(&self, session_id: Id) {
        if let Some(session) = self.sessions.get(&session_id) {
            session.send(&ServerMessage::Devices {
                devices: self.device_list(session_id),
            });
        }
    }

    fn send_all_devices(&self) {
        for id in self.sessions.keys() {
            self.send_devices(*id);
        }
    }

    fn access(&self, user_id: Id, device_id: Id) -> (i64, Vec<(i64, Id)>) {
        let presence = self.devices.get(&device_id);
        let session_id = presence
            .map(|p| p.session)
            .or_else(|| self.current_of(user_id));
        let Some(session) = session_id.and_then(|id| self.sessions.get(&id)) else {
            return (user_id.get(), Vec::new());
        };
        let state = &session.state;
        let queued = || {
            state
                .queue
                .iter()
                .zip(&session.queuers)
                .map(|(track, queuer)| (track.get(), *queuer))
                .collect()
        };
        if presence.is_some_and(|p| p.device.shared) {
            return match jam::owner(state) {
                Some(owner) => (owner.user_id.get(), queued()),
                None => (user_id.get(), Vec::new()),
            };
        }
        (
            user_id.get(),
            if jam::has_guests(state) {
                queued()
            } else {
                Vec::new()
            },
        )
    }

    fn invite(
        &mut self,
        actor: &UserRef,
        invitee: SessionMember,
        now: i64,
    ) -> Result<Invitation, JamError> {
        let session_id = self.current(actor.user_id, &actor.username);
        let state = &self.sessions[&session_id].state;
        jam::check_invite(state, actor.user_id, &invitee)?;
        self.prune(now);
        self.invitations.retain(|i| {
            i.invitation.session_id != session_id
                || (i.to != invitee.user_id
                    && !i.invitation.to.eq_ignore_ascii_case(&invitee.username))
        });
        let invitation = Invitation {
            id: new_id(),
            session_id,
            from: actor.username.clone(),
            to: invitee.username,
            role: invitee.role,
            expires_at_ms: now + i64::try_from(INVITATION_TTL.as_millis()).unwrap_or(i64::MAX),
        };
        self.invitations.push(Invite {
            invitation: invitation.clone(),
            from: actor.user_id,
            to: invitee.user_id,
        });
        self.notify(actor.user_id);
        self.notify(invitee.user_id);
        Ok(invitation)
    }

    fn accept(&mut self, user: &UserRef, invitation_id: Id, now: i64) -> Result<(), JamError> {
        let user_id = user.user_id;
        let at = self
            .invitations
            .iter()
            .position(|i| i.invitation.id == invitation_id && i.to == user_id)
            .ok_or(JamError::InvitationNotFound)?;
        let session_id = self.invitations[at].invitation.session_id;
        let inviter = self.invitations[at].from;
        let gone = self.invitations[at].invitation.expires_at_ms <= now
            || self.current_of(inviter) != Some(session_id)
            || !self.sessions.contains_key(&session_id);
        if gone {
            self.invitations.remove(at);
            self.notify(inviter);
            self.notify(user_id);
            return Err(JamError::InvitationGone);
        }
        if !self.guest_in.contains_key(&user_id)
            && self
                .personal
                .get(&user_id)
                .and_then(|id| self.sessions.get(id))
                .is_some_and(|session| jam::has_guests(&session.state))
        {
            return Err(JamError::HostingJam);
        }
        let role = self.invitations[at].invitation.role;
        self.invitations.remove(at);
        if self.guest_in.contains_key(&user_id) {
            self.leave_as_guest(user_id)?;
        }
        self.personal(user_id, &user.username);
        let member = SessionMember {
            user_id,
            username: user.username.clone(),
            role,
        };
        self.update_session(session_id, |state| jam::join(state, member))?;
        self.guest_in.insert(user_id, session_id);
        self.move_user_devices(user_id, session_id, now);
        self.notify(inviter);
        self.notify(user_id);
        Ok(())
    }

    fn dismiss(&mut self, user_id: Id, invitation_id: Id) -> Result<(), JamError> {
        let at = self
            .invitations
            .iter()
            .position(|i| {
                i.invitation.id == invitation_id && (i.to == user_id || i.from == user_id)
            })
            .ok_or(JamError::InvitationNotFound)?;
        let invite = self.invitations.remove(at);
        self.notify(invite.from);
        self.notify(invite.to);
        Ok(())
    }

    fn set_role(&mut self, actor: &UserRef, member: Id, role: MemberRole) -> Result<(), JamError> {
        let session_id = self.current(actor.user_id, &actor.username);
        self.update_session(session_id, |state| {
            jam::set_role(state, actor.user_id, member, role)
        })
    }

    fn remove(&mut self, actor: &UserRef, member: Id, now: i64) -> Result<(), JamError> {
        let session_id = self.current(actor.user_id, &actor.username);
        let username = self.sessions[&session_id]
            .state
            .members
            .iter()
            .find(|m| m.user_id == member)
            .map(|m| m.username.clone());
        self.update_session(session_id, |state| {
            jam::remove(state, actor.user_id, member)
        })?;
        self.guest_in.remove(&member);
        let home = self.personal(member, username.as_deref().unwrap_or_default());
        self.move_user_devices(member, home, now);
        Ok(())
    }

    /// Leaves the Jam without moving devices; the caller moves them on.
    fn leave_as_guest(&mut self, user_id: Id) -> Result<(), JamError> {
        let session_id = *self.guest_in.get(&user_id).ok_or(JamError::NotGuest)?;
        self.update_session(session_id, |state| jam::remove(state, user_id, user_id))?;
        self.guest_in.remove(&user_id);
        Ok(())
    }

    fn end(&mut self, owner: &UserRef, now: i64) -> Result<(), JamError> {
        let session_id = self.current(owner.user_id, &owner.username);
        let state = &self.sessions[&session_id].state;
        if jam::owner(state).is_none_or(|o| o.user_id != owner.user_id) {
            return Err(JamError::NotOwner);
        }
        let guests: Vec<Id> = state.members.iter().skip(1).map(|m| m.user_id).collect();
        for guest in guests {
            self.remove(owner, guest, now)?;
        }
        let cancelled: Vec<Id> = self
            .invitations
            .iter()
            .filter(|i| i.invitation.session_id == session_id)
            .map(|i| i.to)
            .collect();
        self.invitations
            .retain(|i| i.invitation.session_id != session_id);
        self.notify(owner.user_id);
        for invitee in cancelled {
            self.notify(invitee);
        }
        Ok(())
    }

    fn update_session(
        &mut self,
        session_id: Id,
        change: impl FnOnce(
            &SessionState,
        )
            -> Result<(SessionState, Vec<claveso_protocol::SessionChange>), JamError>,
    ) -> Result<(), JamError> {
        let session = self
            .sessions
            .get_mut(&session_id)
            .ok_or(JamError::InvitationGone)?;
        let (state, changes) = change(&session.state)?;
        if !changes.is_empty() {
            session.state = state;
            session.send(&ServerMessage::Update {
                seq: session.state.seq,
                changes,
            });
        }
        Ok(())
    }

    fn move_user_devices(&mut self, user_id: Id, to: Id, now: i64) {
        let devices: Vec<Id> = self
            .devices
            .values()
            .filter(|p| p.device.user_id == user_id && !p.device.shared)
            .map(|p| p.device.device_id)
            .collect();
        for device in devices {
            self.move_device(device, to, now, None);
        }
        self.send_devices(to);
    }

    fn prune(&mut self, now: i64) {
        let expired: Vec<(Id, Id)> = self
            .invitations
            .iter()
            .filter(|i| i.invitation.expires_at_ms <= now)
            .map(|i| (i.from, i.to))
            .collect();
        self.invitations
            .retain(|i| i.invitation.expires_at_ms > now);
        for (from, to) in expired {
            self.notify(from);
            self.notify(to);
        }
    }

    fn invitations_of(&self, user_id: Id) -> Invitations {
        let of = |pick: fn(&Invite) -> Id| {
            self.invitations
                .iter()
                .filter(|i| pick(i) == user_id)
                .map(|i| i.invitation.clone())
                .collect()
        };
        Invitations {
            received: of(|i| i.to),
            sent: of(|i| i.from),
        }
    }

    fn notify(&self, user_id: Id) {
        if let Some(channel) = self.users.get(&user_id) {
            let _ = channel.send(frame(&ServerMessage::Invitations {
                invitations: self.invitations_of(user_id),
            }));
        }
    }
}

impl Session {
    fn send(&self, message: &ServerMessage) {
        let _ = self.updates.send(frame(message));
    }
}

fn new_id() -> Id {
    let random = getrandom::u64().unwrap_or_else(|_| now_ms().cast_unsigned());
    Id::from(i64::try_from(random >> 1).unwrap_or_default())
}

pub(super) fn frame(message: &ServerMessage) -> Utf8Bytes {
    Utf8Bytes::from(serde_json::to_string(message).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::db::Database;
    use crate::settings::{ConnectSettings, Settings};

    fn user(id: i64, name: &str) -> UserRef {
        UserRef {
            user_id: Id::from(id),
            username: name.to_owned(),
        }
    }

    fn guest(who: &UserRef) -> SessionMember {
        SessionMember {
            user_id: who.user_id,
            username: who.username.clone(),
            role: MemberRole::Controller,
        }
    }

    fn members(world: &World, of: &UserRef) -> Vec<String> {
        let session = world.current_of(of.user_id).unwrap();
        world.sessions[&session]
            .state
            .members
            .iter()
            .map(|m| m.username.clone())
            .collect()
    }

    #[test]
    fn invitations_expire_lapse_with_their_host_and_never_nest_jams() {
        let mut world = World::default();
        let [alice, bob, carol, dan] =
            [(1, "alice"), (2, "bob"), (3, "carol"), (4, "dan")].map(|(id, name)| user(id, name));
        let ttl = i64::try_from(INVITATION_TTL.as_millis()).unwrap();

        let late = world.invite(&alice, guest(&bob), 0).unwrap();
        assert_eq!(
            world.accept(&bob, late.id, ttl),
            Err(JamError::InvitationGone)
        );
        assert_eq!(world.invitations_of(bob.user_id), Invitations::default());

        let to_carol = world.invite(&bob, guest(&carol), 0).unwrap();
        world.accept(&carol, to_carol.id, 1).unwrap();
        let to_bob = world.invite(&alice, guest(&bob), 1).unwrap();
        assert_eq!(world.accept(&bob, to_bob.id, 2), Err(JamError::HostingJam));

        let hop = world.invite(&alice, guest(&carol), 2).unwrap();
        world.accept(&carol, hop.id, 3).unwrap();
        assert_eq!(
            members(&world, &bob),
            ["bob"],
            "carol left bob's Jam to join alice's"
        );
        assert_eq!(members(&world, &alice), ["alice", "carol"]);

        let to_dan = world.invite(&alice, guest(&dan), 3).unwrap();
        let away = world.invite(&bob, guest(&alice), 3).unwrap();
        assert_eq!(
            world.accept(&alice, away.id, 4),
            Err(JamError::HostingJam),
            "alice hosts carol"
        );
        let mut dans_devices = world
            .users
            .entry(dan.user_id)
            .or_insert_with(|| broadcast::channel(UPDATE_BUFFER).0)
            .subscribe();
        world.end(&alice, 4).unwrap();
        assert!(
            world.invitations_of(dan.user_id).received.is_empty(),
            "ending a Jam cancels its invitations"
        );
        let told = dans_devices.try_recv().unwrap();
        assert!(
            told.as_str().contains(r#""received":[]"#),
            "and tells whoever was invited: {told}"
        );
        world.accept(&alice, away.id, 5).unwrap();
        assert_eq!(
            world.accept(&dan, to_dan.id, 6),
            Err(JamError::InvitationNotFound)
        );

        let from_carol = world.invite(&carol, guest(&dan), 6).unwrap();
        let to_carol = world.invite(&bob, guest(&carol), 6).unwrap();
        world.accept(&carol, to_carol.id, 7).unwrap();
        assert_eq!(
            world.accept(&dan, from_carol.id, 8),
            Err(JamError::InvitationGone),
            "carol is a guest elsewhere now"
        );
    }

    fn device(user: &UserRef, id: i64, shared: bool) -> Joining {
        Joining {
            user_id: user.user_id,
            username: user.username.clone(),
            device_id: Id::from(id),
            name: format!("device {id}"),
            player: true,
            shared,
        }
    }

    #[test]
    fn unsharing_a_claimed_device_brings_it_home_and_pauses_the_borrower() {
        let mut world = World::default();
        let [alice, bob] = [(1, "alice"), (2, "bob")].map(|(id, name)| user(id, name));
        let speaker = Id::from(10);
        let laptop = Id::from(20);
        let (_speaker, _) = world.join(device(&alice, 10, true), 0);
        let (_laptop, _) = world.join(device(&bob, 20, false), 0);
        let transfer = SessionCommand::TransferTo { device_id: speaker };
        let (claimed, _) = world.command(bob.user_id, laptop, transfer, None, 1, 7, None);
        assert!(claimed.unwrap().claimed);
        let bobs = world.current_of(bob.user_id).unwrap();
        assert_eq!(world.devices[&speaker].session, bobs);
        assert_eq!(world.sessions[&bobs].state.active_device, Some(speaker));

        world.set_shared(speaker, false, 2);
        assert_eq!(
            world.devices[&speaker].session,
            world.current_of(alice.user_id).unwrap(),
            "back in its owner's session"
        );
        assert_eq!(
            world.sessions[&bobs].state.active_device, None,
            "bob's session lost it"
        );
        assert!(world.standby.is_empty());

        world.set_shared(speaker, true, 3);
        let standby = world.standby[&speaker];
        assert_eq!(world.devices[&speaker].session, standby);
    }

    #[test]
    fn a_shared_device_gone_for_good_takes_its_standby_session_along() {
        let mut world = World::default();
        let speaker = Joining {
            user_id: Id::from(1),
            username: "alice".to_owned(),
            device_id: Id::from(10),
            name: "living room".to_owned(),
            player: true,
            shared: true,
        };
        let (home, _) = world.join(speaker, 0);
        let standby = *home.borrow();
        assert_eq!(world.standby.get(&Id::from(10)), Some(&standby));
        assert_eq!(world.sessions[&standby].state.members, Vec::new());

        let epoch = world.disconnect(Id::from(10)).unwrap();
        world.expire(Id::from(10), epoch, 1, None);
        assert!(world.devices.is_empty() && world.standby.is_empty());
        assert!(!world.sessions.contains_key(&standby));
    }

    #[test]
    fn a_started_track_is_reported_once_per_change() {
        let mut world = World::default();
        let alice = user(1, "alice");
        let device = Id::from(10);
        let (_home, _) = world.join(self::device(&alice, 10, false), 0);
        let claim = SessionCommand::TransferTo { device_id: device };
        world
            .command(alice.user_id, device, claim, None, 0, 7, None)
            .0
            .unwrap();
        let play = SessionCommand::PlayQueue {
            tracks: vec![Id::from(100), Id::from(101)],
            start_index: 0,
        };
        let (applied, _) = world.command(alice.user_id, device, play, None, 1, 7, None);
        let started = applied.unwrap().started.unwrap();
        assert_eq!(started.track_id, 100);
        assert_eq!(started.user_ids, [alice.user_id.get()]);

        let (applied, _) = world.command(
            alice.user_id,
            device,
            SessionCommand::Pause,
            None,
            2,
            7,
            None,
        );
        assert!(applied.unwrap().started.is_none(), "pausing starts nothing");

        let seq = world.seq_of(device);
        let skip = SessionCommand::SkipTo { index: 1 };
        let (applied, _) = world.command(alice.user_id, device, skip, Some(seq), 3, 7, None);
        assert_eq!(applied.unwrap().started.unwrap().track_id, 101);
    }

    fn service_with_grace(db: &Database, grace_secs: u32) -> (ConnectService, Id) {
        let metrics = Metrics::new();
        let settings = Settings {
            connect: ConnectSettings {
                presence_grace_secs: grace_secs,
            },
            ..Settings::default()
        };
        let settings = SettingsService::new(db.clone(), metrics.clone(), settings);
        let service = ConnectService::new(
            AuthService::new(db.clone(), settings.clone()),
            CatalogService::new(db.clone()),
            metrics,
            settings,
        );
        let alice = Id::from(1);
        service.join(Joining {
            user_id: alice,
            username: "alice".to_owned(),
            device_id: Id::from(10),
            name: "phone".to_owned(),
            player: true,
            shared: false,
        });
        (service, alice)
    }

    async fn queue_one_track(db: &Database, duration_ms: i64) -> Id {
        sqlx::query(
            "INSERT INTO libraries (id, name, root_path, created_at, updated_at)
             VALUES (1, 'Music', '/music', 0, 0)",
        )
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO tracks
               (id, library_id, relative_path, title, duration_ms, format, file_size_bytes,
                file_modified_at, pid, created_at, updated_at)
             VALUES (1, 1, 'a.flac', 'A', ?, 'flac', 1, 0, 'p', 0, 0)",
        )
        .bind(duration_ms)
        .execute(db.pool())
        .await
        .unwrap();
        Id::from(1)
    }

    fn play(service: &ConnectService, alice: Id, track: Id, now: i64) {
        let mut world = service.world();
        let session = world.current_of(alice).unwrap();
        world
            .sessions
            .get_mut(&session)
            .unwrap()
            .state
            .active_device = Some(Id::from(10));
        let play = SessionCommand::PlayQueue {
            tracks: vec![track],
            start_index: 0,
        };
        world
            .command(alice, Id::from(10), play, None, now, 7, None)
            .0
            .unwrap();
    }

    #[tokio::test]
    async fn a_dropped_player_pauses_at_its_socket_close_not_after_the_grace() {
        let db = Database::open_in_memory().await.unwrap();
        let (service, alice) = service_with_grace(&db, 1);
        let track = queue_one_track(&db, 28_000).await;
        let started = now_ms();
        play(&service, alice, track, started);
        service.leave(Id::from(10));
        let left = now_ms();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let position_ms = loop {
            {
                let world = service.world();
                let session = world.current_of(alice).unwrap();
                if let Playback::Paused { position_ms, .. } =
                    world.sessions[&session].state.playback
                {
                    break position_ms;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the session is not paused"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let before_leave = u64::try_from(left.saturating_sub(started)).unwrap_or(0);
        assert!(
            position_ms <= before_leave + 100,
            "the grace window must not count as playback: {position_ms} ms, left after {before_leave} ms"
        );
    }

    #[tokio::test]
    async fn forgetting_a_user_drops_their_devices_and_session() {
        let db = Database::open_in_memory().await.unwrap();
        let (service, alice) = service_with_grace(&db, 30);
        assert!(service.world().current_of(alice).is_some());

        service.forget_user(alice.get());

        let world = service.world();
        assert!(world.devices.is_empty());
        assert!(world.sessions.is_empty());
        assert!(world.current_of(alice).is_none());
    }

    #[tokio::test]
    async fn deleting_a_jam_host_moves_guests_home() {
        let db = Database::open_in_memory().await.unwrap();
        let (service, alice) = service_with_grace(&db, 30);
        let bob = Id::from(2);
        service.join(Joining {
            user_id: bob,
            username: "bob".to_owned(),
            device_id: Id::from(20),
            name: "laptop".to_owned(),
            player: false,
            shared: false,
        });
        let alice_ref = user(1, "alice");
        let bob_ref = user(2, "bob");
        let invitation = service
            .world()
            .invite(&alice_ref, guest(&bob_ref), 0)
            .unwrap();
        service.world().accept(&bob_ref, invitation.id, 1).unwrap();

        service.forget_user(alice.get());

        let world = service.world();
        assert!(world.guest_in.is_empty());
        let home = world.current_of(bob).unwrap();
        assert!(world.sessions.contains_key(&home));
        assert_eq!(world.devices[&Id::from(20)].session, home);
        assert!(world.sessions.values().all(|session| {
            jam::owner(&session.state).is_none_or(|owner| owner.user_id != alice)
        }));
    }

    #[tokio::test]
    async fn losing_a_password_keeps_the_session_but_drops_the_devices() {
        let db = Database::open_in_memory().await.unwrap();
        let (service, alice) = service_with_grace(&db, 30);

        service.forget_user_devices(alice.get());

        let world = service.world();
        assert!(world.devices.is_empty());
        assert!(
            world.current_of(alice).is_some(),
            "the personal session survives until the user comes back"
        );
    }

    #[tokio::test]
    async fn switching_shared_resubscribes_the_invitation_channel() {
        let db = Database::open_in_memory().await.unwrap();
        let (service, _) = service_with_grace(&db, 30);
        let device = Id::from(10);
        assert!(service.notifications(device).is_some());

        service.set_shared(device.get(), true);
        assert!(service.notifications(device).is_none());

        service.set_shared(device.get(), false);
        assert!(service.notifications(device).is_some());
    }

    #[tokio::test]
    async fn pausing_after_the_end_stops_at_the_track_duration() {
        let db = Database::open_in_memory().await.unwrap();
        let (service, alice) = service_with_grace(&db, 30);
        let track = queue_one_track(&db, 28_000).await;
        play(&service, alice, track, now_ms() - 60_000);
        service
            .command(alice, Id::from(10), 1, None, SessionCommand::Pause)
            .await;

        let world = service.world();
        let session = world.current_of(alice).unwrap();
        assert_eq!(
            world.sessions[&session].state.playback,
            Playback::Paused {
                index: 0,
                position_ms: 28_000
            }
        );
    }
}
