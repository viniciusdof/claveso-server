//! Connect session runtime: keeps a live copy of the user's playback session.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use claveso_protocol::connect::{HELLO_TIMEOUT, IDLE_TIMEOUT, PING_INTERVAL};
use claveso_protocol::{
    ClientMessage, ConnectDevice, Id, Invitations, ServerMessage, SessionCommand, SessionState,
};
use futures_util::{SinkExt as _, StreamExt as _};
use rustls_platform_verifier::BuilderVerifierExt as _;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, interval, sleep, timeout};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::error::TlsError;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error as WsError, Message, Utf8Bytes};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

use crate::SdkError;

const REQUEST_BUFFER: usize = 32;

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Reply = oneshot::Sender<Result<(), SdkError>>;

/// Whether the session is live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectStatus {
    /// Connected; the state is current.
    Connected,
    /// Connection lost; retrying, and the state may be behind.
    Reconnecting,
    /// Stopped for good, for example because the device was revoked.
    Closed,
}

/// The local copy of the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectState {
    /// Whether the session is live.
    pub status: ConnectStatus,
    /// This device.
    pub device_id: Id,
    /// The session as of the last frame received.
    pub session: SessionState,
    /// Devices in the session, then shared devices elsewhere.
    pub devices: Vec<ConnectDevice>,
    /// The user's pending Jam invitations.
    pub invitations: Invitations,
    /// Server clock minus this device's clock, estimated when joining.
    pub clock_offset_ms: i64,
}

impl ConnectState {
    /// Current server time in Unix milliseconds.
    #[must_use]
    pub fn server_now_ms(&self) -> i64 {
        local_now_ms().saturating_add(self.clock_offset_ms)
    }

    /// Position in the current track right now; `None` when stopped.
    #[must_use]
    pub fn position_ms(&self) -> Option<u64> {
        self.session.playback.position_at(self.server_now_ms())
    }
}

/// A live Connect session; reconnects on its own until dropped.
#[derive(Debug)]
pub struct Connect {
    state: watch::Receiver<ConnectState>,
    requests: mpsc::Sender<Request>,
}

impl Connect {
    pub(crate) async fn open(
        url: String,
        token: Option<String>,
        player: bool,
        backoff: Backoff,
    ) -> Result<Self, SdkError> {
        let dial = Dial {
            url,
            token,
            player,
            backoff,
            connector: tls_connector()?,
        };
        let (ws, state) = dial.open().await?;
        let (state_tx, state) = watch::channel(state);
        let (requests, requests_rx) = mpsc::channel(REQUEST_BUFFER);
        tokio::spawn(run(dial, ws, state_tx, requests_rx));
        Ok(Self { state, requests })
    }

    /// A copy of the current state.
    #[must_use]
    pub fn state(&self) -> ConnectState {
        self.state.borrow().clone()
    }

    /// A receiver that wakes up on every change.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<ConnectState> {
        self.state.clone()
    }

    /// Sends a command and waits until the local state includes it, with the current revision when it needs one.
    ///
    /// # Errors
    ///
    /// [`SdkError::Rejected`] if the server refused it, [`SdkError::Disconnected`] if the
    /// session is not connected.
    pub async fn send(&self, command: SessionCommand) -> Result<(), SdkError> {
        let expected_seq = command.needs_seq().then(|| self.state.borrow().session.seq);
        let (reply, response) = oneshot::channel();
        let request = Request {
            command,
            expected_seq,
            reply,
        };
        self.requests
            .send(request)
            .await
            .map_err(|_| SdkError::Disconnected)?;
        response.await.map_err(|_| SdkError::Disconnected)?
    }
}

struct Request {
    command: SessionCommand,
    expected_seq: Option<u64>,
    reply: Reply,
}

/// Delays between reconnection attempts: the first, doubling up to the max.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Backoff {
    pub(crate) first: Duration,
    pub(crate) max: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            first: Duration::from_millis(500),
            max: Duration::from_secs(30),
        }
    }
}

struct Dial {
    url: String,
    token: Option<String>,
    player: bool,
    backoff: Backoff,
    connector: Connector,
}

fn tls_connector() -> Result<Connector, SdkError> {
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(tls_error)?
    .with_platform_verifier()
    .map_err(tls_error)?
    .with_no_client_auth();
    Ok(Connector::Rustls(Arc::new(config)))
}

fn tls_error(err: rustls::Error) -> SdkError {
    SdkError::from_websocket(WsError::Tls(TlsError::Rustls(Box::new(err))))
}

impl Dial {
    async fn open(&self) -> Result<(Ws, ConnectState), SdkError> {
        timeout(HELLO_TIMEOUT, self.handshake())
            .await
            .map_err(|_| SdkError::Disconnected)?
    }

    async fn handshake(&self) -> Result<(Ws, ConnectState), SdkError> {
        let mut request = self
            .url
            .as_str()
            .into_client_request()
            .map_err(SdkError::from_websocket)?;
        if let Some(token) = &self.token
            && let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}"))
        {
            request.headers_mut().insert("authorization", value);
        }
        let (mut ws, _) = tokio_tungstenite::connect_async_tls_with_config(
            request,
            None,
            false,
            Some(self.connector.clone()),
        )
        .await
        .map_err(SdkError::from_websocket)?;
        let sent = local_now_ms();
        let hello = ClientMessage::Hello {
            player: self.player,
        };
        ws.send(frame(&hello))
            .await
            .map_err(SdkError::from_websocket)?;
        let Some(ServerMessage::Welcome {
            device_id,
            server_time_ms,
            session,
            devices,
            invitations,
        }) = next_message(&mut ws).await
        else {
            return Err(SdkError::Disconnected);
        };
        let received = local_now_ms();
        let state = ConnectState {
            status: ConnectStatus::Connected,
            device_id,
            session,
            devices,
            invitations,
            clock_offset_ms: server_time_ms - sent.midpoint(received),
        };
        Ok((ws, state))
    }
}

enum Ended {
    Dropped,
    Lost,
    Refused,
}

async fn run(
    dial: Dial,
    mut ws: Ws,
    state: watch::Sender<ConnectState>,
    mut requests: mpsc::Receiver<Request>,
) {
    loop {
        match serve(&mut ws, &state, &mut requests).await {
            Ended::Dropped => return,
            Ended::Refused => {
                state.send_modify(|state| state.status = ConnectStatus::Closed);
                return;
            }
            Ended::Lost => state.send_modify(|state| state.status = ConnectStatus::Reconnecting),
        }
        let Some(next) = reconnect(&dial, &state, &mut requests).await else {
            return;
        };
        ws = next;
    }
}

async fn reconnect(
    dial: &Dial,
    state: &watch::Sender<ConnectState>,
    requests: &mut mpsc::Receiver<Request>,
) -> Option<Ws> {
    let Backoff { first, max } = dial.backoff;
    let mut delay = first.min(max);
    loop {
        let wait = sleep(delay);
        tokio::pin!(wait);
        loop {
            tokio::select! {
                () = &mut wait => break,
                request = requests.recv() => {
                    let request = request?;
                    let _ = request.reply.send(Err(SdkError::Disconnected));
                }
            }
        }
        match dial.open().await {
            Ok((ws, fresh)) => {
                state.send_replace(fresh);
                return Some(ws);
            }
            Err(SdkError::Unauthorized(_)) => {
                state.send_modify(|state| state.status = ConnectStatus::Closed);
                return None;
            }
            Err(_) => delay = delay.saturating_mul(2).min(max),
        }
    }
}

async fn serve(
    ws: &mut Ws,
    state: &watch::Sender<ConnectState>,
    requests: &mut mpsc::Receiver<Request>,
) -> Ended {
    let mut pending: HashMap<u64, Reply> = HashMap::new();
    let mut waiting: Vec<(u64, Reply)> = Vec::new();
    let mut next_id = 0;
    let mut silence = interval(PING_INTERVAL);
    let mut last_heard = Instant::now();
    let ended = loop {
        tokio::select! {
            request = requests.recv() => {
                let Some(Request { command, expected_seq, reply }) = request else {
                    let _ = ws.close(None).await;
                    break Ended::Dropped;
                };
                next_id += 1;
                let message = ClientMessage::Command { id: next_id, expected_seq, command };
                if ws.send(frame(&message)).await.is_err() {
                    let _ = reply.send(Err(SdkError::Disconnected));
                    break Ended::Lost;
                }
                pending.insert(next_id, reply);
            }
            incoming = ws.next() => {
                last_heard = Instant::now();
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(message) = serde_json::from_str(&text) {
                            receive(message, state, &mut pending, &mut waiting);
                        }
                    }
                    Some(Ok(Message::Close(close))) => {
                        let refused = close.is_some_and(|close| close.code == CloseCode::Policy);
                        break if refused { Ended::Refused } else { Ended::Lost };
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => break Ended::Lost,
                }
            }
            _ = silence.tick() => {
                if last_heard.elapsed() > IDLE_TIMEOUT {
                    break Ended::Lost;
                }
            }
        }
    };
    for reply in pending
        .into_values()
        .chain(waiting.into_iter().map(|(_, reply)| reply))
    {
        let _ = reply.send(Err(SdkError::Disconnected));
    }
    ended
}

fn receive(
    message: ServerMessage,
    state: &watch::Sender<ConnectState>,
    pending: &mut HashMap<u64, Reply>,
    waiting: &mut Vec<(u64, Reply)>,
) {
    match message {
        ServerMessage::Update { seq, changes } => {
            state.send_modify(|state| state.session.apply_update(seq, changes));
            let (ready, still): (Vec<_>, Vec<_>) = std::mem::take(waiting)
                .into_iter()
                .partition(|(needed, _)| *needed <= seq);
            *waiting = still;
            for (_, reply) in ready {
                let _ = reply.send(Ok(()));
            }
        }
        ServerMessage::Devices { devices } => state.send_modify(|state| state.devices = devices),
        ServerMessage::Invitations { invitations } => {
            state.send_modify(|state| state.invitations = invitations);
        }
        ServerMessage::Welcome {
            session,
            devices,
            invitations,
            ..
        } => {
            state.send_modify(|state| {
                state.session = session;
                state.devices = devices;
                state.invitations = invitations;
            });
            // Accepted in the session this device just left, whose revisions no longer apply.
            for (_, reply) in waiting.drain(..) {
                let _ = reply.send(Ok(()));
            }
        }
        ServerMessage::Accepted { id, seq } => {
            if let Some(reply) = pending.remove(&id) {
                if state.borrow().session.seq >= seq {
                    let _ = reply.send(Ok(()));
                } else {
                    waiting.push((seq, reply));
                }
            }
        }
        ServerMessage::Rejected {
            id: Some(id),
            code,
            message,
            ..
        } => {
            if let Some(reply) = pending.remove(&id) {
                let _ = reply.send(Err(SdkError::Rejected { code, message }));
            }
        }
        ServerMessage::Rejected { id: None, .. } => {}
    }
}

async fn next_message(ws: &mut Ws) -> Option<ServerMessage> {
    loop {
        match ws.next().await?.ok()? {
            Message::Text(text) => return serde_json::from_str(&text).ok(),
            Message::Close(_) => return None,
            _ => {}
        }
    }
}

fn frame(message: &ClientMessage) -> Message {
    Message::Text(Utf8Bytes::from(
        serde_json::to_string(message).unwrap_or_default(),
    ))
}

fn local_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}
