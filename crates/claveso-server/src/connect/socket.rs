use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket, close_code};
use claveso_protocol::{ClientMessage, ConnectDevice, Id, ServerMessage};
use tokio::sync::broadcast::error::RecvError;
use tokio::time::{Instant, interval, timeout};

use super::ConnectService;
use super::service::frame;
use crate::auth::AuthUser;

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const PING_INTERVAL: Duration = Duration::from_secs(15);
const IDLE_TIMEOUT: Duration = Duration::from_secs(45);

#[tracing::instrument(
    name = "connect.socket",
    skip_all,
    fields(user_id = user.user_id, device_id = user.device_id)
)]
pub async fn serve(connect: ConnectService, mut socket: WebSocket, user: AuthUser, name: String) {
    let Some(player) = hello(&mut socket).await else {
        close(&mut socket, close_code::POLICY, "expected a hello frame").await;
        return;
    };
    connect.metrics().connect_socket(1);
    let device_id = Id::from(user.device_id);
    let joined = connect.join(
        user.user_id,
        ConnectDevice {
            id: device_id,
            name,
            player,
        },
    );
    let session = joined.session;
    let mut updates = joined.updates;
    let mut ping = interval(PING_INTERVAL);
    let mut last_heard = Instant::now();

    if socket.send(Message::Text(joined.welcome)).await.is_ok() {
        loop {
            tokio::select! {
                () = connect.cancelled() => {
                    close(&mut socket, close_code::AWAY, "server shutting down").await;
                    break;
                }
                incoming = socket.recv() => {
                    let Some(Ok(message)) = incoming else { break };
                    last_heard = Instant::now();
                    if matches!(message, Message::Text(_)) && connect.revoked(user.device_id).await {
                        close(&mut socket, close_code::POLICY, "device revoked").await;
                        break;
                    }
                    let reply = match message {
                        Message::Text(text) => match serde_json::from_str::<ClientMessage>(&text) {
                            Ok(ClientMessage::Command { id, expected_seq, command }) => Some(
                                connect
                                    .command(user.user_id, &session, device_id, id, expected_seq, command)
                                    .await,
                            ),
                            Ok(ClientMessage::Hello { .. }) => {
                                Some(invalid(session.seq(), "already joined"))
                            }
                            Err(err) => Some(invalid(session.seq(), &err.to_string())),
                        },
                        Message::Close(_) => break,
                        _ => None,
                    };
                    if let Some(reply) = reply
                        && socket.send(Message::Text(reply)).await.is_err()
                    {
                        break;
                    }
                }
                update = updates.recv() => match update {
                    Ok(frame) => {
                        if socket.send(Message::Text(frame)).await.is_err() {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        close(&mut socket, close_code::AGAIN, "fell behind; reconnect").await;
                        break;
                    }
                    Err(RecvError::Closed) => break,
                },
                _ = ping.tick() => {
                    if connect.revoked(user.device_id).await {
                        close(&mut socket, close_code::POLICY, "device revoked").await;
                        break;
                    }
                    if last_heard.elapsed() > IDLE_TIMEOUT
                        || socket.send(Message::Ping(axum::body::Bytes::new())).await.is_err()
                    {
                        break;
                    }
                }
            }
        }
    }
    connect.leave(&session, device_id);
    connect.metrics().connect_socket(-1);
}

async fn hello(socket: &mut WebSocket) -> Option<bool> {
    let message = timeout(HELLO_TIMEOUT, socket.recv()).await.ok()??.ok()?;
    let Message::Text(text) = message else {
        return None;
    };
    match serde_json::from_str(&text).ok()? {
        ClientMessage::Hello { player } => Some(player),
        ClientMessage::Command { .. } => None,
    }
}

fn invalid(seq: u64, message: &str) -> Utf8Bytes {
    frame(&ServerMessage::Rejected {
        id: None,
        code: "invalid_message".to_owned(),
        message: message.to_owned(),
        seq,
    })
}

async fn close(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let frame = CloseFrame {
        code,
        reason: Utf8Bytes::from_static(reason),
    };
    let _ = socket.send(Message::Close(Some(frame))).await;
}
