use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::extract::ws::Utf8Bytes;
use claveso_protocol::{ConnectDevice, Id, ServerMessage, SessionCommand, SessionState};
use tokio::sync::broadcast;
use tokio_util::sync::{CancellationToken, WaitForCancellationFuture};
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TrackedFuture;

use claveso_protocol::limits::MAX_QUEUE_LEN;

use super::machine::{self, CommandError, Context};
use crate::auth::AuthService;
use crate::catalog::CatalogService;
use crate::db::now_ms;
use crate::metrics::Metrics;
use crate::settings::SettingsService;

const UPDATE_BUFFER: usize = 64;
/// A socket stuck sending to a frozen client must not hold up shutdown.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub struct ConnectService(Arc<Inner>);

struct Inner {
    sessions: Mutex<HashMap<i64, Arc<Session>>>,
    auth: AuthService,
    catalog: CatalogService,
    metrics: Metrics,
    settings: SettingsService,
    cancel: CancellationToken,
    tasks: TaskTracker,
}

impl std::fmt::Debug for ConnectService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectService").finish_non_exhaustive()
    }
}

pub struct Session {
    shared: Mutex<Shared>,
    updates: broadcast::Sender<Utf8Bytes>,
}

struct Shared {
    state: SessionState,
    devices: BTreeMap<Id, Presence>,
    next_epoch: u64,
}

struct Presence {
    device: ConnectDevice,
    link: Link,
}

enum Link {
    Connected { sockets: usize },
    Grace { epoch: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listening {
    pub user_id: i64,
    pub device: Option<String>,
    pub track_id: i64,
    pub playback: claveso_protocol::Playback,
}

pub struct Joined {
    pub session: Arc<Session>,
    pub welcome: Utf8Bytes,
    pub updates: broadcast::Receiver<Utf8Bytes>,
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
            sessions: Mutex::new(HashMap::new()),
            auth,
            catalog,
            metrics,
            settings,
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
        }))
    }

    #[must_use]
    pub fn metrics(&self) -> &Metrics {
        &self.0.metrics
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
        let sessions: Vec<(i64, Arc<Session>)> = lock(&self.0.sessions)
            .iter()
            .map(|(user_id, session)| (*user_id, Arc::clone(session)))
            .collect();
        sessions
            .into_iter()
            .filter_map(|(user_id, session)| {
                let shared = lock(&session.shared);
                let index = shared.state.playback.index()?;
                let track_id = shared.state.queue.get(index)?.get();
                let device = shared
                    .state
                    .active_device
                    .and_then(|id| shared.devices.get(&id))
                    .map(|presence| presence.device.name.clone());
                Some(Listening {
                    user_id,
                    device,
                    track_id,
                    playback: shared.state.playback,
                })
            })
            .collect()
    }

    #[tracing::instrument(skip(self, device), fields(device_id = %device.id))]
    pub fn join(&self, user_id: i64, device: ConnectDevice) -> Joined {
        let session = Arc::clone(
            lock(&self.0.sessions)
                .entry(user_id)
                .or_insert_with(|| Arc::new(Session::new())),
        );
        let mut shared = lock(&session.shared);
        let device_id = device.id;
        if let Some(Presence {
            link: Link::Connected { sockets },
            device: current,
        }) = shared.devices.get_mut(&device_id)
        {
            *sockets += 1;
            let merged = ConnectDevice {
                player: current.player || device.player,
                ..device
            };
            if *current != merged {
                *current = merged;
                session.send(&ServerMessage::Devices {
                    devices: shared.device_list(),
                });
            }
        } else {
            let changed = shared
                .devices
                .get(&device_id)
                .is_none_or(|previous| previous.device != device);
            let presence = Presence {
                device,
                link: Link::Connected { sockets: 1 },
            };
            shared.devices.insert(device_id, presence);
            if changed {
                session.send(&ServerMessage::Devices {
                    devices: shared.device_list(),
                });
            }
        }
        let updates = session.updates.subscribe();
        let welcome = frame(&ServerMessage::Welcome {
            device_id,
            server_time_ms: now_ms(),
            session: shared.state.clone(),
            devices: shared.device_list(),
        });
        drop(shared);
        Joined {
            session,
            welcome,
            updates,
        }
    }

    #[tracing::instrument(
        name = "connect.command",
        skip(self, session, expected_seq, command),
        fields(device_id = %device_id, command = machine::command_name(&command), result)
    )]
    pub async fn command(
        &self,
        user_id: i64,
        session: &Session,
        device_id: Id,
        id: u64,
        expected_seq: Option<u64>,
        command: SessionCommand,
    ) -> Utf8Bytes {
        let name = machine::command_name(&command);
        let (result, seq) = match self.check_tracks(user_id, &command).await {
            Ok(()) => session.apply(device_id, command, expected_seq),
            Err(err) => (Err(err), session.seq()),
        };
        let outcome = match &result {
            Ok(true) => "applied",
            Ok(false) => "unchanged",
            Err(err) => err.code(),
        };
        tracing::Span::current().record("result", outcome);
        self.0.metrics.connect_command(name, outcome);
        frame(&match result {
            Ok(_) => ServerMessage::Accepted { id, seq },
            Err(err) => ServerMessage::Rejected {
                id: Some(id),
                code: err.code().to_owned(),
                message: err.to_string(),
                seq,
            },
        })
    }

    #[tracing::instrument(skip(self, session))]
    pub fn leave(&self, session: &Arc<Session>, device_id: Id) {
        let epoch = {
            let mut shared = lock(&session.shared);
            let epoch = shared.next_epoch;
            let Some(presence) = shared.devices.get_mut(&device_id) else {
                return;
            };
            match &mut presence.link {
                Link::Connected { sockets } if *sockets > 1 => {
                    *sockets -= 1;
                    return;
                }
                link => *link = Link::Grace { epoch },
            }
            shared.next_epoch += 1;
            epoch
        };
        let grace = self.0.settings.current().connect.presence_grace();
        let service = self.clone();
        let session = Arc::clone(session);
        self.0.tasks.spawn(async move {
            tokio::select! {
                () = tokio::time::sleep(grace) => session.expire(device_id, epoch),
                () = service.0.cancel.cancelled() => {}
            }
        });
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
}

impl Session {
    fn new() -> Self {
        Self {
            shared: Mutex::new(Shared {
                state: SessionState::default(),
                devices: BTreeMap::new(),
                next_epoch: 0,
            }),
            updates: broadcast::channel(UPDATE_BUFFER).0,
        }
    }

    pub(super) fn seq(&self) -> u64 {
        lock(&self.shared).state.seq
    }

    fn apply(
        &self,
        sender: Id,
        command: SessionCommand,
        expected_seq: Option<u64>,
    ) -> (Result<bool, CommandError>, u64) {
        let seed = getrandom::u64().unwrap_or_else(|_| now_ms().cast_unsigned());
        let mut shared = lock(&self.shared);
        let players = shared.players();
        let ctx = Context {
            now_ms: now_ms(),
            players: &players,
            sender,
            seed,
        };
        let result = machine::apply(&shared.state, command, expected_seq, ctx);
        let applied = match result {
            Ok((state, changes)) if !changes.is_empty() => {
                shared.state = state;
                self.send(&ServerMessage::Update {
                    seq: shared.state.seq,
                    changes,
                });
                Ok(true)
            }
            Ok(_) => Ok(false),
            Err(err) => Err(err),
        };
        (applied, shared.state.seq)
    }

    fn expire(&self, device_id: Id, epoch: u64) {
        let mut shared = lock(&self.shared);
        let still_away = matches!(
            shared.devices.get(&device_id),
            Some(Presence { link: Link::Grace { epoch: current }, .. }) if *current == epoch
        );
        if !still_away {
            return;
        }
        shared.devices.remove(&device_id);
        tracing::info!(%device_id, "device left its session");
        let (state, changes) = machine::device_left(&shared.state, device_id, now_ms());
        if !changes.is_empty() {
            shared.state = state;
            self.send(&ServerMessage::Update {
                seq: shared.state.seq,
                changes,
            });
        }
        self.send(&ServerMessage::Devices {
            devices: shared.device_list(),
        });
    }

    fn send(&self, message: &ServerMessage) {
        let _ = self.updates.send(frame(message));
    }
}

impl Shared {
    fn device_list(&self) -> Vec<ConnectDevice> {
        self.devices
            .values()
            .map(|presence| presence.device.clone())
            .collect()
    }

    fn players(&self) -> Vec<Id> {
        self.devices
            .values()
            .filter(|p| p.device.player && matches!(p.link, Link::Connected { .. }))
            .map(|p| p.device.id)
            .collect()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn frame(message: &ServerMessage) -> Utf8Bytes {
    Utf8Bytes::from(serde_json::to_string(message).unwrap_or_default())
}
