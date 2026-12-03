use axum::extract::{State, WebSocketUpgrade};
use axum::response::Response;
use claveso_protocol::ApiErrorResponse;
use tracing::Instrument as _;

use crate::auth::AuthUser;
use crate::http::error::HttpError;
use crate::state::AppState;

#[utoipa::path(
    get,
    path = "/ws/v1/connect",
    operation_id = "connect",
    summary = "Join the user's Connect session",
    description = "WebSocket upgrade. Send `hello` first; frames are JSON `ClientMessage`s and `ServerMessage`s.",
    tag = "connect",
    security(("bearer_auth" = [])),
    responses(
        (status = 101, description = "Switched to WebSocket"),
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse)
    )
)]
pub async fn connect(
    State(state): State<AppState>,
    user: AuthUser,
    upgrade: WebSocketUpgrade,
) -> Result<Response, HttpError> {
    let name = state
        .auth()
        .devices(user.user_id)
        .await
        .map_err(|err| HttpError::internal(&err))?
        .into_iter()
        .find(|device| device.id == user.device_id)
        .map_or_else(String::new, |device| device.name);
    let connect = state.connect().clone();
    let request_span = tracing::Span::current();
    Ok(upgrade.max_message_size(1 << 20).on_upgrade(move |socket| {
        let serve = crate::connect::serve(connect.clone(), socket, user, name);
        connect.track(serve.instrument(request_span))
    }))
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::time::Duration;

    use claveso_protocol::{
        ClientMessage, Id, Playback, ServerMessage, SessionChange, SessionCommand,
    };
    use futures_util::{SinkExt as _, StreamExt as _};
    use lofty::prelude::ItemKey;
    use tokio::net::TcpStream;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::{self, Message};
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

    use crate::config::Config;

    use crate::db::Database;
    use crate::http::build_router;
    use crate::settings::Settings;
    use crate::state::AppState;
    use crate::testing::{TempDir, put, scan};

    type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

    struct Fixture {
        _dir: TempDir,
        state: AppState,
        url: String,
        phone: String,
        laptop: String,
        tracks: Vec<Id>,
    }

    async fn fixture(grace_secs: u32) -> Fixture {
        let dir = TempDir::new();
        let mut settings = Settings::default();
        settings.connect.presence_grace_secs = grace_secs;
        let state = AppState::new(
            Config::default(),
            settings,
            Database::open_in_memory().await.unwrap(),
        );
        let alice = state
            .auth()
            .create_user("alice", "password", false)
            .await
            .unwrap();
        let root = dir.child("music");
        for (file, title) in [("1.flac", "One"), ("2.flac", "Two")] {
            put(
                std::path::Path::new(&root),
                file,
                "silence.flac",
                &[(ItemKey::TrackTitle, title)],
            );
        }
        let library = state.libraries().create("Music", &root).await.unwrap();
        state
            .libraries()
            .set_access(library, &[alice])
            .await
            .unwrap();
        scan(state.db(), &state.libraries().get(library).await.unwrap()).await;
        let tracks: Vec<i64> = sqlx::query_scalar("SELECT id FROM tracks ORDER BY relative_path")
            .fetch_all(state.db().pool())
            .await
            .unwrap();
        let login = |device| state.auth().login("alice", "password", device);
        let (phone, _) = login("phone").await.unwrap();
        let (laptop, _) = login("laptop").await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws/v1/connect", listener.local_addr().unwrap());
        let app = build_router(state.clone())
            .unwrap()
            .into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, app).await });
        Fixture {
            _dir: dir,
            state,
            url,
            phone,
            laptop,
            tracks: tracks.into_iter().map(Id::from).collect(),
        }
    }

    async fn open(url: &str, token: &str, player: bool) -> (Ws, ServerMessage) {
        let mut request = url.into_client_request().unwrap();
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        send(&mut ws, &ClientMessage::Hello { player }).await;
        let welcome = recv(&mut ws).await;
        (ws, welcome)
    }

    async fn send(ws: &mut Ws, message: &ClientMessage) {
        let text = serde_json::to_string(message).unwrap();
        ws.send(Message::Text(text.into())).await.unwrap();
    }

    async fn command(ws: &mut Ws, id: u64, expected_seq: Option<u64>, command: SessionCommand) {
        let message = ClientMessage::Command {
            id,
            expected_seq,
            command,
        };
        send(ws, &message).await;
    }

    async fn next(ws: &mut Ws, wait: Duration) -> Option<Message> {
        loop {
            let message = tokio::time::timeout(wait, ws.next()).await.ok()?;
            match message.unwrap().unwrap() {
                Message::Ping(_) | Message::Pong(_) => {}
                message => return Some(message),
            }
        }
    }

    async fn recv_any(ws: &mut Ws) -> ServerMessage {
        match next(ws, Duration::from_secs(5)).await {
            Some(Message::Text(text)) => serde_json::from_str(&text).unwrap(),
            other => panic!("expected a server message, got {other:?}"),
        }
    }

    async fn recv(ws: &mut Ws) -> ServerMessage {
        loop {
            match recv_any(ws).await {
                ServerMessage::Accepted { .. } => {}
                message => return message,
            }
        }
    }

    fn device_count(message: &ServerMessage) -> usize {
        match message {
            ServerMessage::Welcome { devices, .. } | ServerMessage::Devices { devices } => {
                devices.len()
            }
            other => panic!("expected devices, got {other:?}"),
        }
    }

    fn rejection(message: &ServerMessage) -> (Option<u64>, &str) {
        match message {
            ServerMessage::Rejected { id, code, .. } => (*id, code.as_str()),
            other => panic!("expected a rejection, got {other:?}"),
        }
    }

    fn welcome_device(welcome: &ServerMessage) -> Id {
        match welcome {
            ServerMessage::Welcome { device_id, .. } => *device_id,
            other => panic!("expected a welcome, got {other:?}"),
        }
    }

    async fn playing_on_phone(f: &Fixture) -> (Ws, Ws, Id, Id) {
        let (mut phone, welcome) = open(&f.url, &f.phone, true).await;
        assert_eq!(device_count(&welcome), 1);
        let phone_id = welcome_device(&welcome);
        let (mut laptop, welcome) = open(&f.url, &f.laptop, false).await;
        assert_eq!(device_count(&welcome), 2);
        let laptop_id = welcome_device(&welcome);
        assert_eq!(device_count(&recv(&mut phone).await), 2);
        command(
            &mut laptop,
            1,
            None,
            SessionCommand::TransferTo {
                device_id: phone_id,
            },
        )
        .await;
        let tracks = f.tracks.clone();
        command(
            &mut laptop,
            2,
            None,
            SessionCommand::PlayQueue {
                tracks,
                start_index: 0,
            },
        )
        .await;
        for ws in [&mut phone, &mut laptop] {
            assert!(matches!(
                recv(ws).await,
                ServerMessage::Update { seq: 1, .. }
            ));
            assert!(matches!(
                recv(ws).await,
                ServerMessage::Update { seq: 2, .. }
            ));
        }
        (phone, laptop, phone_id, laptop_id)
    }

    #[tokio::test]
    async fn devices_share_one_session_and_see_each_others_commands() {
        let f = fixture(30).await;
        let anonymous = tokio_tungstenite::connect_async(f.url.as_str()).await;
        assert!(
            matches!(&anonymous, Err(tungstenite::Error::Http(response)) if response.status() == 401),
            "{anonymous:?}"
        );

        let (mut phone, mut laptop, _, laptop_id) = playing_on_phone(&f).await;

        command(&mut laptop, 3, None, SessionCommand::Remove { index: 1 }).await;
        assert_eq!(
            rejection(&recv(&mut laptop).await),
            (Some(3), "seq_required")
        );
        let unknown = vec![Id::from(42)];
        command(
            &mut laptop,
            4,
            None,
            SessionCommand::Enqueue { tracks: unknown },
        )
        .await;
        assert_eq!(
            rejection(&recv(&mut laptop).await),
            (Some(4), "unknown_track")
        );
        command(
            &mut laptop,
            5,
            None,
            SessionCommand::TransferTo {
                device_id: laptop_id,
            },
        )
        .await;
        assert_eq!(
            rejection(&recv(&mut laptop).await),
            (Some(5), "unknown_device")
        );
        laptop.send(Message::Text("nonsense".into())).await.unwrap();
        assert_eq!(
            rejection(&recv(&mut laptop).await),
            (None, "invalid_message")
        );

        command(&mut phone, 6, Some(2), SessionCommand::Pause).await;
        let mut frames = [recv_any(&mut phone).await, recv_any(&mut phone).await];
        frames.sort_by_key(|frame| matches!(frame, ServerMessage::Update { .. }));
        assert!(
            matches!(
                frames,
                [
                    ServerMessage::Accepted { id: 6, seq: 3 },
                    ServerMessage::Update { seq: 3, .. }
                ]
            ),
            "{frames:?}"
        );
        assert!(
            matches!(
                recv(&mut laptop).await,
                ServerMessage::Update { seq: 3, .. }
            ),
            "rejections and acceptances went only to the sender"
        );
    }

    #[tokio::test]
    async fn only_the_active_player_reports_track_ends() {
        let f = fixture(30).await;
        let (mut phone, mut laptop, ..) = playing_on_phone(&f).await;

        command(
            &mut laptop,
            3,
            Some(2),
            SessionCommand::TrackEnded { index: 0 },
        )
        .await;
        assert_eq!(
            rejection(&recv(&mut laptop).await),
            (Some(3), "not_active_player")
        );
        command(
            &mut phone,
            4,
            Some(2),
            SessionCommand::TrackEnded { index: 0 },
        )
        .await;
        let ServerMessage::Update { seq: 3, changes } = recv(&mut laptop).await else {
            panic!("expected the queue to advance");
        };
        assert!(matches!(
            changes[..],
            [SessionChange::Playback {
                playback: Playback::Playing { index: 1, .. }
            }]
        ));
    }

    #[tokio::test]
    async fn a_second_socket_for_a_device_updates_it_and_closing_one_keeps_it() {
        let f = fixture(0).await;
        let (mut phone, _) = open(&f.url, &f.phone, true).await;
        let (_controller, welcome) = open(&f.url, &f.laptop, false).await;
        let laptop_id = welcome_device(&welcome);
        recv(&mut phone).await;
        let (player, _) = open(&f.url, &f.laptop, true).await;
        let ServerMessage::Devices { devices } = recv(&mut phone).await else {
            panic!("expected the laptop to become a player");
        };
        assert!(devices.iter().any(|d| d.id == laptop_id && d.player));
        let (_late_controller, _) = open(&f.url, &f.laptop, false).await;
        assert!(
            next(&mut phone, Duration::from_millis(300)).await.is_none(),
            "a later controller socket does not demote the player"
        );

        command(
            &mut phone,
            1,
            None,
            SessionCommand::TransferTo {
                device_id: laptop_id,
            },
        )
        .await;
        assert!(matches!(
            recv(&mut phone).await,
            ServerMessage::Update { seq: 1, .. }
        ));
        drop(player);
        assert!(
            next(&mut phone, Duration::from_millis(300)).await.is_none(),
            "the device is still connected through its other socket"
        );
    }

    #[tokio::test]
    async fn oversized_frames_close_the_socket() {
        let f = fixture(30).await;
        let (mut phone, _) = open(&f.url, &f.phone, true).await;
        let huge = "x".repeat(2 << 20);
        let _ = phone.send(Message::Text(huge.into())).await;
        let reply = tokio::time::timeout(Duration::from_secs(5), phone.next())
            .await
            .unwrap();
        assert!(
            !matches!(reply, Some(Ok(Message::Text(_)))),
            "the server drops the connection instead of parsing the frame: {reply:?}"
        );
    }

    #[tokio::test]
    async fn an_active_player_that_stays_away_pauses_the_session() {
        let f = fixture(0).await;
        let (mut phone, mut laptop, ..) = playing_on_phone(&f).await;
        phone.close(None).await.unwrap();

        let ServerMessage::Update { seq: 3, changes } = recv(&mut laptop).await else {
            panic!("expected the session to pause");
        };
        assert!(changes.contains(&SessionChange::ActiveDevice { device_id: None }));
        assert!(changes.iter().any(|change| matches!(
            change,
            SessionChange::Playback {
                playback: Playback::Paused { index: 0, .. }
            }
        )));
        assert_eq!(device_count(&recv(&mut laptop).await), 1);
    }

    #[tokio::test]
    async fn a_new_grace_period_applies_to_the_next_disconnect() {
        let f = fixture(30).await;
        let (mut phone, mut laptop, ..) = playing_on_phone(&f).await;
        let mut settings = Settings::default();
        settings.connect.presence_grace_secs = 0;
        f.state.settings().replace(settings);
        phone.close(None).await.unwrap();

        let ServerMessage::Update { changes, .. } = recv(&mut laptop).await else {
            panic!("expected the session to pause at once");
        };
        assert!(changes.contains(&SessionChange::ActiveDevice { device_id: None }));
    }

    #[tokio::test]
    async fn a_player_back_within_the_grace_period_keeps_playing() {
        let f = fixture(1).await;
        let (mut phone, mut laptop, phone_id, _) = playing_on_phone(&f).await;
        phone.close(None).await.unwrap();
        let (_phone, welcome) = open(&f.url, &f.phone, true).await;

        let ServerMessage::Welcome { session, .. } = welcome else {
            panic!("expected a welcome");
        };
        assert_eq!(session.active_device, Some(phone_id));
        assert!(matches!(session.playback, Playback::Playing { .. }));
        assert_eq!(
            next(&mut laptop, Duration::from_millis(1_500)).await,
            None,
            "the laptop sees no pause and no device change"
        );
    }

    #[tokio::test]
    async fn shutdown_closes_sockets_as_going_away() {
        let f = fixture(30).await;
        let (mut phone, _) = open(&f.url, &f.phone, true).await;
        let connect = f.state.connect().clone();
        let shutdown = tokio::spawn(async move { connect.shutdown().await });

        let Some(Message::Close(Some(frame))) = next(&mut phone, Duration::from_secs(5)).await
        else {
            panic!("expected a close frame");
        };
        assert_eq!(frame.code, CloseCode::Away);
        tokio::time::timeout(Duration::from_secs(5), shutdown)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_revoked_device_is_disconnected() {
        let f = fixture(30).await;
        let (mut phone, welcome) = open(&f.url, &f.phone, true).await;
        let phone_id = welcome_device(&welcome);
        let user = f.state.auth().authenticate(&f.phone).await.unwrap().user_id;
        assert!(
            f.state
                .auth()
                .revoke_device(user, phone_id.get())
                .await
                .unwrap()
        );

        command(&mut phone, 1, None, SessionCommand::Pause).await;
        let Some(Message::Close(Some(frame))) = next(&mut phone, Duration::from_secs(5)).await
        else {
            panic!("expected a close frame");
        };
        assert_eq!(frame.code, CloseCode::Policy);
    }
}
