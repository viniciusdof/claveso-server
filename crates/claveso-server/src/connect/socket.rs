use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket, close_code};
use claveso_protocol::connect::{HELLO_TIMEOUT, IDLE_TIMEOUT, PING_INTERVAL};
use claveso_protocol::{ClientMessage, Id, ServerMessage};
#[cfg(not(test))]
use governor::Quota;
use governor::RateLimiter;
#[cfg(not(test))]
use std::num::NonZeroU32;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::{Instant, interval, timeout};

use super::ConnectService;
use super::service::{Attached, Joined, Joining, frame};
use crate::auth::{AuthUser, LAST_SEEN_RESOLUTION};

#[tracing::instrument(
    name = "connect.socket",
    skip_all,
    fields(user_id = user.user_id, device_id = user.device_id)
)]
#[allow(
    clippy::too_many_lines,
    reason = "the select loop reads as one socket state machine"
)]
pub async fn serve(
    connect: ConnectService,
    mut socket: WebSocket,
    user: AuthUser,
    name: String,
    shared: bool,
) {
    let Some(player) = hello(&mut socket).await else {
        close(&mut socket, close_code::POLICY, "expected a hello frame").await;
        return;
    };
    connect.metrics().connect_socket(1);
    let device_id = Id::from(user.device_id);
    let user_id = Id::from(user.user_id);
    let Joined {
        mut home,
        mut personal,
        cancel,
    } = connect.join(Joining {
        user_id,
        username: user.username.clone(),
        device_id,
        name,
        player,
        shared,
    });
    let mut ping = interval(PING_INTERVAL);
    let mut last_heard = Instant::now();
    let mut last_touched = Instant::now();
    #[cfg(test)]
    let quota = connect.command_quota();
    #[cfg(not(test))]
    let quota = Quota::per_second(
        NonZeroU32::new(super::MAX_COMMANDS_PER_SECOND).unwrap_or(NonZeroU32::MIN),
    );
    let commands = RateLimiter::direct(quota);

    if let Some(mut attached) = reattach(&connect, &mut socket, device_id, &mut personal).await {
        loop {
            tokio::select! {
                () = connect.cancelled() => {
                    close(&mut socket, close_code::AWAY, "server shutting down").await;
                    break;
                }
                () = cancel.cancelled() => {
                    close(&mut socket, close_code::POLICY, "device revoked").await;
                    break;
                }
                moved = home.changed() => {
                    if moved.is_err() {
                        break;
                    }
                    let next = reattach(&connect, &mut socket, device_id, &mut personal).await;
                    let Some(next) = next else { break };
                    attached = next;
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
                            Ok(ClientMessage::Command { id, expected_seq, command }) => {
                                Some(if commands.check().is_err() {
                                    connect.metrics().connect_command(
                                        super::machine::command_name(&command),
                                        "rate_limited",
                                    );
                                    rejected(
                                        connect.seq(device_id),
                                        Some(id),
                                        "rate_limited",
                                        "Too many commands",
                                    )
                                } else {
                                    connect
                                        .command(user_id, device_id, id, expected_seq, command)
                                        .await
                                })
                            }
                            Ok(ClientMessage::Hello { .. }) => {
                                Some(invalid(connect.seq(device_id), "already joined"))
                            }
                            Err(err) => Some(invalid(connect.seq(device_id), &err.to_string())),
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
                update = attached.updates.recv() => {
                    // A standby session closes when its device is claimed, maybe before `home` says so.
                    if matches!(update, Err(RecvError::Closed)) {
                        home.borrow_and_update();
                        let next = reattach(&connect, &mut socket, device_id, &mut personal).await;
                        let Some(next) = next else { break };
                        attached = next;
                    } else if !forward(&mut socket, update).await {
                        break;
                    }
                }
                update = recv(personal.as_mut()) => {
                    if !forward(&mut socket, update).await {
                        break;
                    }
                }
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
    connect.leave(device_id);
    connect.metrics().connect_socket(-1);
}

/// Sends the welcome of the device's current session; `None` when the socket should close.
async fn reattach(
    connect: &ConnectService,
    socket: &mut WebSocket,
    device_id: Id,
    personal: &mut Option<broadcast::Receiver<Utf8Bytes>>,
) -> Option<Attached> {
    *personal = connect.notifications(device_id);
    // Queued invitations predate the welcome's snapshot, which already has their final state.
    if let Some(receiver) = personal {
        while receiver.try_recv().is_ok() {}
    }
    let mut attached = connect.attach(device_id)?;
    send_all(socket, std::mem::take(&mut attached.frames))
        .await
        .then_some(attached)
}

async fn recv(
    receiver: Option<&mut broadcast::Receiver<Utf8Bytes>>,
) -> Result<Utf8Bytes, RecvError> {
    match receiver {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

/// Returns `false` when the socket should close.
async fn forward(socket: &mut WebSocket, update: Result<Utf8Bytes, RecvError>) -> bool {
    match update {
        Ok(frame) => send(socket, Message::Text(frame)).await,
        Err(RecvError::Lagged(_)) => {
            close(socket, close_code::AGAIN, "fell behind; reconnect").await;
            false
        }
        Err(RecvError::Closed) => false,
    }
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

fn rejected(seq: u64, id: Option<u64>, code: &str, message: &str) -> Utf8Bytes {
    frame(&ServerMessage::Rejected {
        id,
        code: code.to_owned(),
        message: message.to_owned(),
        seq,
    })
}

fn invalid(seq: u64, message: &str) -> Utf8Bytes {
    rejected(seq, None, "invalid_message", message)
}

async fn close(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let frame = CloseFrame {
        code,
        reason: Utf8Bytes::from_static(reason),
    };
    send(socket, Message::Close(Some(frame))).await;
}

async fn send_all(socket: &mut WebSocket, frames: Vec<Utf8Bytes>) -> bool {
    for frame in frames {
        if !send(socket, Message::Text(frame)).await {
            return false;
        }
    }
    true
}

async fn send(socket: &mut WebSocket, message: Message) -> bool {
    matches!(
        timeout(IDLE_TIMEOUT, socket.send(message)).await,
        Ok(Ok(()))
    )
}
