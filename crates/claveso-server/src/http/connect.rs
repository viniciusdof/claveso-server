use axum::extract::{State, WebSocketUpgrade};
use axum::http::StatusCode;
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
        (status = 401, description = "Missing, invalid or revoked token", body = ApiErrorResponse),
        (status = 503, description = "Too many open sockets for this device or user", body = ApiErrorResponse)
    )
)]
pub async fn connect(
    State(state): State<AppState>,
    user: AuthUser,
    upgrade: WebSocketUpgrade,
) -> Result<Response, HttpError> {
    let slot = state
        .connect()
        .open_socket(user.user_id, user.device_id)
        .ok_or_else(|| {
            HttpError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "too_many_sockets",
                "Too many open sockets for this account",
            )
        })?;
    let (name, shared) = state
        .auth()
        .devices(user.user_id)
        .await
        .map_err(|err| HttpError::internal(&err))?
        .into_iter()
        .find(|device| device.id == user.device_id)
        .map_or_else(
            || (String::new(), false),
            |device| (device.name, device.shared),
        );
    let connect = state.connect().clone();
    let request_span = tracing::Span::current();
    Ok(upgrade
        .max_message_size(1 << 20)
        .max_frame_size(1 << 20)
        .on_upgrade(move |socket| {
            let serve = crate::connect::serve(connect.clone(), socket, user, name, shared);
            connect.track(async move {
                let _slot = slot;
                serve.instrument(request_span).await;
            })
        }))
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::time::Duration;

    use claveso_protocol::{
        ClientMessage, DeviceStatus, Id, MemberRole, Playback, ServerMessage, SessionChange,
        SessionCommand,
    };
    use futures_util::{SinkExt as _, StreamExt as _};
    use lofty::prelude::ItemKey;
    use tokio::net::TcpStream;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::{self, Message};
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

    use crate::config::Config;
    use crate::connect::{MAX_COMMANDS_PER_SECOND, MAX_SOCKETS_PER_DEVICE, MAX_SOCKETS_PER_USER};

    use crate::db::Database;
    use crate::db::now_ms;
    use crate::http::build_router;
    use crate::settings::Settings;
    use crate::state::AppState;
    use crate::testing::{TempDir, put, scan};

    type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;
    const TEST_WAIT: Duration = Duration::from_secs(30);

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
        let library = state
            .libraries()
            .create("Music", &root, None)
            .await
            .unwrap();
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
        let sign_in = |device| state.auth().sign_in("alice", "password", device);
        let (phone, _) = sign_in("phone").await.unwrap();
        let (laptop, _) = sign_in("laptop").await.unwrap();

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
        let mut ws = connect_ws(url, token).await.unwrap();
        send(&mut ws, &ClientMessage::Hello { player }).await;
        let welcome = recv(&mut ws).await;
        (ws, welcome)
    }

    async fn try_open(url: &str, token: &str) -> bool {
        connect_ws(url, token).await.is_ok()
    }

    async fn connect_ws(url: &str, token: &str) -> Result<Ws, tungstenite::Error> {
        let mut request = url.into_client_request().unwrap();
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        tokio_tungstenite::connect_async(request)
            .await
            .map(|(ws, _)| ws)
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
        match next(ws, TEST_WAIT).await {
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

        command(
            &mut phone,
            1,
            None,
            SessionCommand::TransferTo {
                device_id: laptop_id,
            },
        )
        .await;
        let reply = recv(&mut phone).await;
        assert!(
            matches!(reply, ServerMessage::Update { seq: 1, .. }),
            "a later controller socket does not demote the player: {reply:?}"
        );
        drop(player);
        let deadline = tokio::time::Instant::now() + TEST_WAIT;
        while f.state.connect().open_sockets(laptop_id.get()) > 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the dropped socket is never closed"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        command(
            &mut phone,
            2,
            None,
            SessionCommand::SetVolume { volume: 37 },
        )
        .await;
        let reply = recv(&mut phone).await;
        assert!(
            matches!(
                &reply,
                ServerMessage::Update { seq: 2, changes }
                    if changes[..] == [SessionChange::Volume { volume: 37 }]
            ),
            "the device is still connected through its other socket: {reply:?}"
        );
    }

    #[tokio::test]
    async fn a_device_cannot_open_unbounded_sockets() {
        let f = fixture(30).await;
        let mut sockets = Vec::new();
        for _ in 0..MAX_SOCKETS_PER_DEVICE {
            sockets.push(open(&f.url, &f.phone, true).await.0);
        }
        assert!(
            !try_open(&f.url, &f.phone).await,
            "the cap refuses one more socket"
        );

        let mut first = sockets.remove(0);
        first.close(None).await.unwrap();
        let deadline = tokio::time::Instant::now() + TEST_WAIT;
        while !try_open(&f.url, &f.phone).await {
            assert!(
                tokio::time::Instant::now() < deadline,
                "a closed socket frees its slot"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn the_account_cap_counts_sockets_across_devices() {
        let f = fixture(30).await;
        let connect = f.state.connect();
        let slots: Vec<_> = (0..MAX_SOCKETS_PER_USER)
            .map(|n| {
                let device = 100 + i64::try_from(n).unwrap();
                connect.open_socket(1, device).expect("a free slot")
            })
            .collect();
        assert!(
            connect.open_socket(1, 100).is_none(),
            "the account cap refuses one more socket"
        );
        drop(slots);
        assert!(
            connect.open_socket(1, 100).is_some(),
            "closed sockets free their slots"
        );
    }

    #[tokio::test]
    async fn a_socket_cannot_flood_commands() {
        let f = fixture(30).await;
        f.state
            .connect()
            .set_command_quota(governor::Quota::with_period(Duration::from_secs(3600)).unwrap());
        let (mut phone, _) = open(&f.url, &f.phone, true).await;
        for id in 1..=u64::from(MAX_COMMANDS_PER_SECOND) * 10 {
            let message = serde_json::to_string(&ClientMessage::Command {
                id,
                expected_seq: None,
                command: SessionCommand::SetVolume { volume: 50 },
            })
            .unwrap();
            phone.feed(Message::Text(message.into())).await.unwrap();
        }
        phone.flush().await.unwrap();

        let deadline = tokio::time::Instant::now() + TEST_WAIT;
        let mut limited = false;
        while let Some(left) = deadline.checked_duration_since(tokio::time::Instant::now()) {
            let Some(Message::Text(text)) = next(&mut phone, left).await else {
                break;
            };
            let message: ServerMessage = serde_json::from_str(&text).unwrap();
            if matches!(&message, ServerMessage::Rejected { code, .. } if code == "rate_limited") {
                limited = true;
                break;
            }
        }
        assert!(limited, "flooding commands is refused");
    }

    #[tokio::test]
    async fn oversized_frames_close_the_socket() {
        let f = fixture(30).await;
        let (mut phone, _) = open(&f.url, &f.phone, true).await;
        let huge = "x".repeat(2 << 20);
        let _ = phone.send(Message::Text(huge.into())).await;
        let reply = tokio::time::timeout(TEST_WAIT, phone.next()).await.unwrap();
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
        let f = fixture(30).await;
        let (mut phone, mut laptop, phone_id, _) = playing_on_phone(&f).await;
        phone.close(None).await.unwrap();
        let abandoned_epoch = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(epoch) = f.state.connect().grace_epoch(phone_id) {
                    return epoch;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the disconnected device did not enter its grace period");
        let (_phone, welcome) = open(&f.url, &f.phone, true).await;

        let ServerMessage::Welcome { session, .. } = welcome else {
            panic!("expected a welcome");
        };
        assert_eq!(session.active_device, Some(phone_id));
        assert!(matches!(session.playback, Playback::Playing { .. }));
        f.state
            .connect()
            .expire_grace_epoch(phone_id, abandoned_epoch, now_ms());
        command(
            &mut laptop,
            3,
            None,
            SessionCommand::SetVolume { volume: 37 },
        )
        .await;
        let reply = recv(&mut laptop).await;
        assert!(
            matches!(
                &reply,
                ServerMessage::Update { seq: 3, changes }
                    if changes[..] == [SessionChange::Volume { volume: 37 }]
            ),
            "an expired grace period must not pause a device that came back: {reply:?}"
        );
    }

    #[tokio::test]
    async fn revoking_a_device_closes_its_socket_at_once() {
        let h = household().await;
        let (mut phone, welcome) = open(&h.url, &h.alice, true).await;
        let phone_id = welcome_device(&welcome);

        let alice = h.state.auth().authenticate(&h.alice).await.unwrap().user_id;
        let browser = h.state.auth().start_web_sign_in(alice).await.unwrap();
        let revoke = crate::web::tests::post_form(
            &format!("/account/devices/{phone_id}/revoke"),
            "",
            Some(&format!("claveso_web={browser}")),
        );
        let (status, _, _) = crate::web::tests::send(&h.app, revoke).await;
        assert_eq!(status, 303);

        let Some(Message::Close(Some(frame))) = next(&mut phone, TEST_WAIT).await else {
            panic!("expected the revoked device to be closed");
        };
        assert_eq!(frame.code, CloseCode::Policy);
    }

    #[tokio::test]
    async fn a_guest_losing_access_stops_lending_their_queue() {
        let h = household().await;
        let (mut phone, welcome) = open(&h.url, &h.alice, true).await;
        let phone_id = welcome_device(&welcome);
        let (mut laptop, _) = open(&h.url, &h.bob, false).await;
        join_as_contributor(&h, &mut laptop).await;
        let artist: i64 = sqlx::query_scalar("SELECT id FROM artists WHERE name = 'bob'")
            .fetch_one(h.state.db().pool())
            .await
            .unwrap();
        h.state
            .artwork()
            .store_remote(
                crate::catalog::ArtworkOwner::Artist(artist),
                crate::testing::jpeg(4, 4),
            )
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO artist_artwork (artist_id, path, fetched_at) VALUES (?, 'remote', 1)",
        )
        .bind(artist)
        .execute(h.state.db().pool())
        .await
        .unwrap();
        let image = format!("/api/v1/artists/{artist}/image");
        assert_eq!(rest(&h, "GET", &image, &h.alice, None).await.0, 404);
        command(
            &mut phone,
            1,
            None,
            SessionCommand::TransferTo {
                device_id: phone_id,
            },
        )
        .await;
        let play = SessionCommand::PlayQueue {
            tracks: vec![h.alice_track],
            start_index: 0,
        };
        command(&mut phone, 2, None, play).await;
        accepted(&mut phone, 2).await;
        let enqueue = SessionCommand::Enqueue {
            tracks: vec![h.bob_track],
        };
        command(&mut laptop, 3, None, enqueue).await;
        accepted(&mut laptop, 3).await;

        let track = format!("/api/v1/tracks/{}", h.bob_track);
        assert_eq!(rest(&h, "GET", &track, &h.alice, None).await.0, 200);
        assert_eq!(rest(&h, "GET", &image, &h.alice, None).await.0, 200);

        let library: i64 = sqlx::query_scalar("SELECT id FROM libraries WHERE name = 'bob'")
            .fetch_one(h.state.db().pool())
            .await
            .unwrap();
        h.state.libraries().set_access(library, &[]).await.unwrap();
        assert_eq!(
            rest(&h, "GET", &track, &h.alice, None).await.0,
            404,
            "the queue no longer lends a track its queuer cannot reach"
        );
        assert_eq!(rest(&h, "GET", &image, &h.alice, None).await.0, 404);
    }

    #[tokio::test]
    async fn shutdown_closes_sockets_as_going_away() {
        let f = fixture(30).await;
        let (mut phone, _) = open(&f.url, &f.phone, true).await;
        let connect = f.state.connect().clone();
        let shutdown = tokio::spawn(async move { connect.shutdown().await });

        let Some(Message::Close(Some(frame))) = next(&mut phone, TEST_WAIT).await else {
            panic!("expected a close frame");
        };
        assert_eq!(frame.code, CloseCode::Away);
        tokio::time::timeout(TEST_WAIT, shutdown)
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
        let Some(Message::Close(Some(frame))) = next(&mut phone, TEST_WAIT).await else {
            panic!("expected a close frame");
        };
        assert_eq!(frame.code, CloseCode::Policy);
    }

    struct Household {
        _dir: TempDir,
        state: AppState,
        app: axum::Router,
        url: String,
        alice: String,
        bob: String,
        speaker: String,
        speaker_id: Id,
        alice_track: Id,
        bob_track: Id,
    }

    async fn household() -> Household {
        let dir = TempDir::new();
        let mut config = Config::default();
        config.storage.data_dir = dir.join("data");
        let state = AppState::new(
            config,
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        let mut tracks = Vec::new();
        for (user, title) in [("alice", "Alice song"), ("bob", "Bob song")] {
            let id = state
                .auth()
                .create_user(user, "password", false)
                .await
                .unwrap();
            let root = dir.child(user);
            put(
                std::path::Path::new(&root),
                "1.flac",
                "silence.flac",
                &[
                    (ItemKey::TrackTitle, title),
                    (ItemKey::TrackArtist, user),
                    (ItemKey::AlbumTitle, title),
                ],
            );
            std::fs::write(
                dir.join(&format!("{user}/cover.jpg")),
                crate::testing::jpeg(4, 4),
            )
            .unwrap();
            let library = state.libraries().create(user, &root, None).await.unwrap();
            state.libraries().set_access(library, &[id]).await.unwrap();
            scan(state.db(), &state.libraries().get(library).await.unwrap()).await;
            let track: i64 = sqlx::query_scalar("SELECT id FROM tracks WHERE title = ?")
                .bind(title)
                .fetch_one(state.db().pool())
                .await
                .unwrap();
            tracks.push(Id::from(track));
        }
        let sign_in = |user, device| state.auth().sign_in(user, "password", device);
        let (alice, _) = sign_in("alice", "phone").await.unwrap();
        let (bob, _) = sign_in("bob", "laptop").await.unwrap();
        let (speaker, speaker_user) = sign_in("alice", "living room").await.unwrap();
        assert!(
            state
                .auth()
                .set_shared(speaker_user.user_id, speaker_user.device_id, true)
                .await
                .unwrap()
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws/v1/connect", listener.local_addr().unwrap());
        let app = build_router(state.clone()).unwrap();
        let served = app
            .clone()
            .into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, served).await });
        Household {
            _dir: dir,
            state,
            app,
            url,
            alice,
            bob,
            speaker,
            speaker_id: Id::from(speaker_user.device_id),
            alice_track: tracks[0],
            bob_track: tracks[1],
        }
    }

    async fn rest(
        h: &Household,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<serde_json::Value>,
    ) -> (u16, serde_json::Value) {
        use http_body_util::BodyExt as _;
        use tower::ServiceExt as _;

        let request = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                body.map_or_default(|body| body.to_string()),
            ))
            .unwrap();
        let response = h.app.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    async fn until(ws: &mut Ws, wanted: impl Fn(&ServerMessage) -> bool) -> ServerMessage {
        loop {
            let message = recv_any(ws).await;
            if wanted(&message) {
                return message;
            }
        }
    }

    fn played(track: Id) -> serde_json::Value {
        serde_json::json!({ "entries": [{
            "client_id": uuid::Uuid::new_v4().to_string(),
            "track_id": track,
            "kind": "play",
            "started_at": now_ms(),
            "listened_ms": 1000,
        }]})
    }

    fn welcomed(message: &ServerMessage) -> bool {
        matches!(message, ServerMessage::Welcome { .. })
    }

    fn status_of(message: &ServerMessage, device: Id) -> Option<DeviceStatus> {
        let (ServerMessage::Welcome { devices, .. } | ServerMessage::Devices { devices }) = message
        else {
            return None;
        };
        devices
            .iter()
            .find(|d| d.id == device)
            .map(|d| d.status.clone())
    }

    fn members(message: &ServerMessage) -> Vec<(String, MemberRole)> {
        let ServerMessage::Welcome { session, .. } = message else {
            panic!("expected a welcome, got {message:?}");
        };
        session
            .members
            .iter()
            .map(|m| (m.username.clone(), m.role))
            .collect()
    }

    async fn rejected(ws: &mut Ws, id: u64) -> String {
        match until(ws, |m| {
            matches!(m, ServerMessage::Rejected { id: Some(got), .. } | ServerMessage::Accepted { id: got, .. } if *got == id)
        })
        .await
        {
            ServerMessage::Rejected { code, .. } => code,
            other => panic!("expected command {id} to be rejected, got {other:?}"),
        }
    }

    async fn accepted(ws: &mut Ws, id: u64) {
        let reply = until(ws, |m| {
            matches!(m, ServerMessage::Rejected { id: Some(got), .. } | ServerMessage::Accepted { id: got, .. } if *got == id)
        })
        .await;
        assert!(
            matches!(reply, ServerMessage::Accepted { .. }),
            "command {id}: {reply:?}"
        );
    }

    #[tokio::test]
    async fn anyone_claims_a_shared_device_which_plays_only_its_sessions_queue() {
        let h = household().await;
        let (mut speaker, welcome) = open(&h.url, &h.speaker, true).await;
        assert!(members(&welcome).is_empty(), "waits unclaimed");
        let (mut phone, welcome) = open(&h.url, &h.alice, true).await;
        let phone_id = welcome_device(&welcome);
        assert_eq!(
            status_of(&welcome, h.speaker_id),
            Some(DeviceStatus::Available)
        );
        let (mut laptop, _) = open(&h.url, &h.bob, false).await;
        let stream = |track: Id| format!("/api/v1/tracks/{track}/stream");

        let transfer = |device_id| SessionCommand::TransferTo { device_id };
        command(&mut laptop, 1, None, transfer(h.speaker_id)).await;
        accepted(&mut laptop, 1).await;
        let moved = until(&mut speaker, welcomed).await;
        assert_eq!(members(&moved), [("bob".to_owned(), MemberRole::Owner)]);
        let seen = until(&mut phone, |m| status_of(m, h.speaker_id).is_some()).await;
        assert_eq!(
            status_of(&seen, h.speaker_id),
            Some(DeviceStatus::InUse {
                by: "bob".to_owned()
            })
        );
        let play = SessionCommand::PlayQueue {
            tracks: vec![h.bob_track],
            start_index: 0,
        };
        command(&mut laptop, 2, None, play).await;
        accepted(&mut laptop, 2).await;
        assert_eq!(
            rest(&h, "GET", &stream(h.bob_track), &h.speaker, None)
                .await
                .0,
            200,
            "the speaker plays the queue of the session that claimed it"
        );
        assert_eq!(
            rest(&h, "GET", &stream(h.bob_track), &h.alice, None)
                .await
                .0,
            404
        );
        let (_, receipt) = rest(
            &h,
            "POST",
            "/api/v1/history",
            &h.speaker,
            Some(played(h.bob_track)),
        )
        .await;
        assert_eq!(receipt["data"]["recorded"], 1);
        let (_, history) = rest(&h, "GET", "/api/v1/history", &h.bob, None).await;
        assert_eq!(
            history["data"]["total"], 1,
            "what the speaker plays counts for whoever claimed it"
        );

        command(&mut phone, 3, None, transfer(h.speaker_id)).await;
        accepted(&mut phone, 3).await;
        let taken = SessionChange::ActiveDevice { device_id: None };
        let ServerMessage::Update { changes, .. } = until(
            &mut laptop,
            |m| matches!(m, ServerMessage::Update { changes, .. } if changes.contains(&taken)),
        )
        .await
        else {
            unreachable!();
        };
        assert!(
            changes.iter().any(|change| matches!(
                change,
                SessionChange::Playback {
                    playback: Playback::Paused { .. }
                }
            )),
            "the session it was taken from pauses: {changes:?}"
        );
        let moved = until(&mut speaker, welcomed).await;
        assert_eq!(members(&moved), [("alice".to_owned(), MemberRole::Owner)]);
        assert_eq!(
            rest(&h, "GET", &stream(h.bob_track), &h.speaker, None)
                .await
                .0,
            404
        );

        command(&mut phone, 4, None, transfer(phone_id)).await;
        accepted(&mut phone, 4).await;
        let back = until(&mut speaker, welcomed).await;
        assert!(
            members(&back).is_empty(),
            "released when playback moves away"
        );
        let seen = until(&mut laptop, |m| {
            status_of(m, h.speaker_id) == Some(DeviceStatus::Available)
        })
        .await;
        assert!(matches!(seen, ServerMessage::Devices { .. }));
    }

    #[tokio::test]
    async fn invitations_do_not_reveal_usernames_and_are_rate_limited() {
        let h = household().await;
        let invitations = "/api/v1/session/invitations";
        let invite = async |username: &str| {
            let body = serde_json::json!({ "username": username, "role": "controller" });
            rest(&h, "POST", invitations, &h.alice, Some(body)).await
        };
        for username in ["BOB", "Nobody", "nobody"] {
            let (status, body) = invite(username).await;
            assert_eq!(status, 201, "{body}");
            assert_eq!(body["data"]["to"], username);
        }
        let (_, body) = rest(&h, "GET", invitations, &h.alice, None).await;
        let sent = body["data"]["sent"].as_array().unwrap();
        assert_eq!(sent.len(), 2, "a repeated name replaces its invitation");

        let results = futures_util::future::join_all((0..10).map(|_| invite("bob"))).await;
        let statuses: Vec<_> = results.into_iter().map(|(status, _)| status).collect();
        assert!(statuses.contains(&429), "{statuses:?}");
        let body = serde_json::json!({ "username": "alice", "role": "controller" });
        let (status, _) = rest(&h, "POST", invitations, &h.bob, Some(body)).await;
        assert_eq!(status, 201, "each user has their own quota");
    }

    /// Bob joins Alice's session after the invitation's error cases.
    async fn join_as_contributor(h: &Household, laptop: &mut Ws) -> ServerMessage {
        let invite = |username: &str, role: &str| {
            Some(serde_json::json!({ "username": username, "role": role }))
        };
        let invitations = "/api/v1/session/invitations";

        for (body, status) in [
            (invite("alice", "controller"), 422),
            (invite("bob", "owner"), 422),
            (invite(" ", "controller"), 404),
        ] {
            assert_eq!(rest(h, "POST", invitations, &h.alice, body).await.0, status);
        }
        let (status, body) = rest(
            h,
            "POST",
            invitations,
            &h.alice,
            invite("bob", "contributor"),
        )
        .await;
        assert_eq!(status, 201, "{body}");
        let id = body["data"]["id"].as_str().unwrap().to_owned();
        let ServerMessage::Invitations {
            invitations: pending,
        } = until(laptop, |m| matches!(m, ServerMessage::Invitations { .. })).await
        else {
            unreachable!();
        };
        assert_eq!(pending.received[0].from, "alice");
        assert_eq!(
            rest(
                h,
                "POST",
                "/api/v1/session/invitations/42/accept",
                &h.bob,
                None
            )
            .await
            .0,
            404
        );
        let accept = format!("{invitations}/{id}/accept");
        assert_eq!(rest(h, "POST", &accept, &h.bob, None).await.0, 204);
        let joined = until(laptop, welcomed).await;
        let ServerMessage::Welcome { invitations, .. } = &joined else {
            unreachable!();
        };
        assert!(
            invitations.received.is_empty(),
            "joining the Jam drops the invitation before the guest sees its new session"
        );
        assert_eq!(
            members(&joined),
            [
                ("alice".to_owned(), MemberRole::Owner),
                ("bob".to_owned(), MemberRole::Contributor)
            ]
        );

        joined
    }

    #[tokio::test]
    async fn guests_join_by_invitation_act_by_role_and_go_home() {
        let h = household().await;
        let (mut phone, welcome) = open(&h.url, &h.alice, true).await;
        let phone_id = welcome_device(&welcome);
        let (mut laptop, _) = open(&h.url, &h.bob, false).await;
        let joined = join_as_contributor(&h, &mut laptop).await;
        let invite = |username: &str, role: &str| {
            Some(serde_json::json!({ "username": username, "role": role }))
        };
        let invitations = "/api/v1/session/invitations";

        command(
            &mut phone,
            1,
            None,
            SessionCommand::TransferTo {
                device_id: phone_id,
            },
        )
        .await;
        let play = SessionCommand::PlayQueue {
            tracks: vec![h.alice_track],
            start_index: 0,
        };
        command(&mut phone, 2, None, play).await;
        accepted(&mut phone, 2).await;
        command(&mut laptop, 3, None, SessionCommand::Pause).await;
        assert_eq!(rejected(&mut laptop, 3).await, "forbidden");
        let enqueue = SessionCommand::Enqueue {
            tracks: vec![h.bob_track],
        };
        command(&mut laptop, 4, None, enqueue).await;
        accepted(&mut laptop, 4).await;
        let track = format!("/api/v1/tracks/{}", h.bob_track);
        let (status, body) = rest(&h, "GET", &track, &h.alice, None).await;
        assert_eq!(
            (status, body["data"]["title"].as_str()),
            (200, Some("Bob song")),
            "members see what is queued"
        );
        let cover = format!(
            "/api/v1/albums/{}/cover",
            body["data"]["album"]["id"].as_str().unwrap()
        );
        assert_eq!(rest(&h, "GET", &cover, &h.alice, None).await.0, 200);
        let (_, receipt) = rest(
            &h,
            "POST",
            "/api/v1/history",
            &h.alice,
            Some(played(h.bob_track)),
        )
        .await;
        assert_eq!(receipt["data"]["recorded"], 1);
        assert_eq!(
            rest(
                &h,
                "POST",
                invitations,
                &h.bob,
                invite("alice", "controller")
            )
            .await
            .0,
            403,
            "only the owner invites"
        );

        let role = format!("/api/v1/session/members/{}/role", body_user(&joined, "bob"));
        let controller = Some(serde_json::json!({ "role": "controller" }));
        assert_eq!(
            rest(&h, "PUT", &role, &h.bob, controller.clone()).await.0,
            403
        );
        assert_eq!(rest(&h, "PUT", &role, &h.alice, controller).await.0, 204);
        command(&mut laptop, 5, None, SessionCommand::Pause).await;
        accepted(&mut laptop, 5).await;

        assert_eq!(
            rest(&h, "POST", "/api/v1/session/leave", &h.alice, None)
                .await
                .0,
            409
        );
        assert_eq!(
            rest(&h, "POST", "/api/v1/session/leave", &h.bob, None)
                .await
                .0,
            204
        );
        let home = until(&mut laptop, welcomed).await;
        assert_eq!(members(&home), [("bob".to_owned(), MemberRole::Owner)]);
        assert_eq!(
            rest(&h, "GET", &track, &h.alice, None).await.0,
            404,
            "the queue grants nothing once the Jam is over"
        );
        assert_eq!(rest(&h, "GET", &cover, &h.alice, None).await.0, 404);
        let (_, body) = rest(&h, "GET", invitations, &h.alice, None).await;
        assert_eq!(body["data"]["sent"], serde_json::json!([]));
    }

    fn body_user(welcome: &ServerMessage, username: &str) -> Id {
        let ServerMessage::Welcome { session, .. } = welcome else {
            panic!("expected a welcome");
        };
        session
            .members
            .iter()
            .find(|m| m.username == username)
            .map(|m| m.user_id)
            .unwrap()
    }

    #[tokio::test]
    async fn ending_a_jam_sends_every_guest_home_and_dropped_invitations_vanish() {
        let h = household().await;
        let (_phone, _) = open(&h.url, &h.alice, true).await;
        let (mut laptop, _) = open(&h.url, &h.bob, false).await;
        let invitations = "/api/v1/session/invitations";
        let body = Some(serde_json::json!({ "username": "bob", "role": "controller" }));
        let (_, sent) = rest(&h, "POST", invitations, &h.alice, body.clone()).await;
        let dismiss = format!("{invitations}/{}", sent["data"]["id"].as_str().unwrap());
        assert_eq!(rest(&h, "DELETE", &dismiss, &h.bob, None).await.0, 204);
        let (_, listed) = rest(&h, "GET", invitations, &h.bob, None).await;
        assert_eq!(listed["data"]["received"], serde_json::json!([]));

        let (_, sent) = rest(&h, "POST", invitations, &h.alice, body).await;
        let accept = format!(
            "{invitations}/{}/accept",
            sent["data"]["id"].as_str().unwrap()
        );
        assert_eq!(rest(&h, "POST", &accept, &h.bob, None).await.0, 204);
        until(&mut laptop, welcomed).await;
        assert_eq!(
            rest(&h, "DELETE", "/api/v1/session/members", &h.bob, None)
                .await
                .0,
            403
        );
        assert_eq!(
            rest(&h, "DELETE", "/api/v1/session/members", &h.alice, None)
                .await
                .0,
            204
        );
        let home = until(&mut laptop, welcomed).await;
        assert_eq!(members(&home), [("bob".to_owned(), MemberRole::Owner)]);
        let _ = &h.state;
    }
}
