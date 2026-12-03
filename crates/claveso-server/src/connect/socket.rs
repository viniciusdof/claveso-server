use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket, close_code};
use claveso_protocol::connect::{HELLO_TIMEOUT, IDLE_TIMEOUT, PING_INTERVAL};
use claveso_protocol::{ClientMessage, ConnectDevice, Id, ServerMessage};
use tokio::sync::broadcast::error::RecvError;
use tokio::time::{Instant, interval, timeout};

use super::ConnectService;
use super::service::frame;
use crate::auth::{AuthUser, LAST_SEEN_RESOLUTION};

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
    let mut last_touched = Instant::now();

    if send(&mut socket, Message::Text(joined.welcome)).await {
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
                        && !send(&mut socket, Message::Text(reply)).await
                    {
                        break;
                    }
                }
                update = updates.recv() => match update {
                    Ok(frame) => {
                        if !send(&mut socket, Message::Text(frame)).await {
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
                        || !send(&mut socket, Message::Ping(axum::body::Bytes::new())).await
                    {
                        break;
                    }
                    if last_touched.elapsed() >= LAST_SEEN_RESOLUTION {
                        connect.keep_alive(user.device_id).await;
                        last_touched = Instant::now();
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
    send(socket, Message::Close(Some(frame))).await;
}

async fn send(socket: &mut WebSocket, message: Message) -> bool {
    matches!(
        timeout(IDLE_TIMEOUT, socket.send(message)).await,
        Ok(Ok(()))
    )
}
