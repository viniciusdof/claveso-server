mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use claveso_sdk::protocol::{Id, ListQuery, MemberRole, Playback, SessionCommand};
use claveso_sdk::{Client, Connect, ConnectState, ConnectStatus, SdkError};
use common::server;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

struct Proxy {
    url: String,
    links: Arc<Mutex<Vec<AbortHandle>>>,
    refusing: Arc<AtomicBool>,
}

impl Proxy {
    async fn start(target: &str) -> TestResult<Self> {
        let target = target.trim_start_matches("http://").to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let links = Arc::new(Mutex::new(Vec::new()));
        let accepted = Arc::clone(&links);
        let refusing = Arc::new(AtomicBool::new(false));
        let refused = Arc::clone(&refusing);
        tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                if refused.load(Ordering::SeqCst) {
                    continue;
                }
                let target = target.clone();
                let link = tokio::spawn(async move {
                    if let Ok(mut upstream) = TcpStream::connect(target).await {
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                    }
                });
                if let Ok(mut links) = accepted.lock() {
                    if refused.load(Ordering::SeqCst) {
                        link.abort();
                    } else {
                        links.push(link.abort_handle());
                    }
                }
            }
        });
        Ok(Self {
            url,
            links,
            refusing,
        })
    }

    fn refuse(&self, refusing: bool) {
        self.refusing.store(refusing, Ordering::SeqCst);
    }

    fn cut(&self) {
        if let Ok(mut links) = self.links.lock() {
            for link in links.drain(..) {
                link.abort();
            }
        }
    }
}

async fn logged_in(url: &str, device: &str) -> TestResult<Client> {
    let mut client = Client::builder(url).build()?;
    client.sign_in("alice", "password", device).await?;
    Ok(client)
}

async fn first_track(client: &Client) -> TestResult<Id> {
    let albums = client.albums(&ListQuery::default()).await?;
    let album = albums.items.first().ok_or("no album")?;
    let detail = client.album(album.id).await?;
    Ok(detail.tracks.first().ok_or("no track")?.id)
}

async fn wait_for(
    connect: &Connect,
    done: impl Fn(&ConnectState) -> bool,
) -> TestResult<ConnectState> {
    let mut state = connect.subscribe();
    let ready = tokio::time::timeout(Duration::from_secs(30), state.wait_for(|s| done(s)));
    Ok(ready.await??.clone())
}

async fn play_on(phone: &Connect, laptop: &Connect, track: Id) -> TestResult<()> {
    let device_id = phone.state().device_id;
    laptop
        .send(SessionCommand::TransferTo { device_id })
        .await?;
    let play = SessionCommand::PlayQueue {
        tracks: vec![track, track],
        start_index: 0,
    };
    laptop.send(play).await?;
    Ok(())
}

#[tokio::test]
async fn devices_share_the_session_through_the_sdk() {
    let server = server("connect-share").await.unwrap();
    let anonymous = Client::builder(&server.url).build().unwrap();
    assert!(matches!(
        anonymous.connect(true).await,
        Err(SdkError::Unauthorized(_))
    ));
    let phone_client = logged_in(&server.url, "phone").await.unwrap();
    let laptop_client = logged_in(&server.url, "laptop").await.unwrap();
    let track = first_track(&laptop_client).await.unwrap();
    let started = Instant::now();
    let phone = phone_client.connect(true).await.unwrap();
    let handshake_ms = i64::try_from(started.elapsed().as_millis()).unwrap();
    let laptop = laptop_client.connect(false).await.unwrap();
    assert_eq!(laptop.state().devices.len(), 2);

    play_on(&phone, &laptop, track).await.unwrap();
    let state = laptop.state();
    assert_eq!(state.session.active_device, Some(phone.state().device_id));
    assert!(
        matches!(state.session.playback, Playback::Playing { index: 0, .. }),
        "send returns once the local state includes the change"
    );
    assert!(state.position_ms().is_some());

    let phone_state = wait_for(&phone, |state| state.session.seq == 2)
        .await
        .unwrap();
    assert_eq!(phone_state.session.queue, vec![track, track]);
    assert!(
        phone_state.clock_offset_ms.abs() <= handshake_ms + 50,
        "offset {} ms after a {handshake_ms} ms handshake",
        phone_state.clock_offset_ms
    );

    let removed = laptop.send(SessionCommand::Remove { index: 5 }).await;
    assert!(
        matches!(&removed, Err(SdkError::Rejected { code, .. }) if code == "invalid_index"),
        "{removed:?}"
    );
    phone.send(SessionCommand::Pause).await.unwrap();
    assert!(matches!(
        phone.state().session.playback,
        Playback::Paused { .. }
    ));
}

#[tokio::test]
async fn reconnects_after_losing_the_connection() {
    let server = server("connect-reconnect").await.unwrap();
    let proxy = Proxy::start(&server.url).await.unwrap();
    let mut phone_client = Client::builder(&proxy.url)
        .reconnect_backoff(Duration::from_millis(50), Duration::from_millis(200))
        .build()
        .unwrap();
    phone_client
        .sign_in("alice", "password", "phone")
        .await
        .unwrap();
    let laptop_client = logged_in(&server.url, "laptop").await.unwrap();
    let track = first_track(&laptop_client).await.unwrap();
    let phone = phone_client.connect(true).await.unwrap();
    let laptop = laptop_client.connect(false).await.unwrap();
    play_on(&phone, &laptop, track).await.unwrap();
    let phone_id = phone.state().device_id;

    proxy.refuse(true);
    proxy.cut();
    wait_for(&phone, |state| state.status == ConnectStatus::Reconnecting)
        .await
        .unwrap();
    assert!(matches!(
        phone.send(SessionCommand::Pause).await,
        Err(SdkError::Disconnected)
    ));
    proxy.refuse(false);
    let back = wait_for(&phone, |state| state.status == ConnectStatus::Connected)
        .await
        .unwrap();
    assert_eq!(back.device_id, phone_id);
    assert_eq!(back.session.active_device, Some(phone_id));
    assert!(matches!(back.session.playback, Playback::Playing { .. }));
    phone.send(SessionCommand::Pause).await.unwrap();
}

#[tokio::test]
async fn a_revoked_device_stops_for_good() {
    let server = server("connect-revoked").await.unwrap();
    let phone_client = logged_in(&server.url, "phone").await.unwrap();
    let phone = phone_client.connect(true).await.unwrap();
    phone_client.clone().sign_out().await.unwrap();
    wait_for(&phone, |state| state.status == ConnectStatus::Closed)
        .await
        .unwrap();
    assert!(matches!(
        phone.send(SessionCommand::Pause).await,
        Err(SdkError::Disconnected)
    ));
}

#[tokio::test]
async fn a_guest_follows_invitations_into_a_jam_and_back() {
    let server = server("connect-jam").await.unwrap();
    let host_client = logged_in(&server.url, "phone").await.unwrap();
    let mut guest_client = Client::builder(&server.url).build().unwrap();
    guest_client
        .sign_in("root", "password", "laptop")
        .await
        .unwrap();
    let host = host_client.connect(true).await.unwrap();
    let guest = guest_client.connect(false).await.unwrap();
    let own_session = guest.state().session.id;

    let invitation = host_client
        .invite("root", MemberRole::Controller)
        .await
        .unwrap();
    let invited = wait_for(&guest, |state| !state.invitations.received.is_empty())
        .await
        .unwrap();
    assert_eq!(invited.invitations.received[0].id, invitation.id);
    assert_eq!(guest_client.invitations().await.unwrap().received.len(), 1);

    guest_client.accept_invitation(invitation.id).await.unwrap();
    let joined = wait_for(&guest, |state| state.session.id == invitation.session_id)
        .await
        .unwrap();
    assert_eq!(joined.session.members.len(), 2);
    assert_eq!(
        joined.invitations,
        claveso_sdk::protocol::Invitations::default()
    );
    guest
        .send(SessionCommand::SetVolume { volume: 40 })
        .await
        .unwrap();
    wait_for(&host, |state| state.session.volume == 40)
        .await
        .unwrap();

    guest_client.leave_jam().await.unwrap();
    wait_for(&guest, |state| state.session.id == own_session)
        .await
        .unwrap();
    wait_for(&host, |state| state.session.members.len() == 1)
        .await
        .unwrap();
}
