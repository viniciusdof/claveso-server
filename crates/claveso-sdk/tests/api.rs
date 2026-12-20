mod common;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use claveso_sdk::protocol::Id;
use claveso_sdk::protocol::{
    AlbumSort, ArtistListQuery, AutoplayRequest, AutoplaySeed, Condition, Favorite, FavoriteKind,
    HistoryKind, ListQuery, ListenRule, NewHistoryEntry, NumberMatch, PageQuery, RelatedQuery,
    Rule, ScanStatus, SearchQuery, SmartRules, TrackListQuery,
};
use claveso_sdk::{Client, PlaybackOptions, SdkError};
use common::{server, testdata};

#[tokio::test]
async fn albums_sort_and_track_lists_and_genres_are_served() {
    let server = server("lists").await.unwrap();
    let mut client = Client::builder(&server.url).build().unwrap();
    client.sign_in("alice", "password", "phone").await.unwrap();

    let albums = client
        .albums(&ListQuery {
            sort: Some(AlbumSort::Artist),
            ..ListQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(albums.items[0].title, "Pablo Honey");

    let all = client
        .list_tracks(&TrackListQuery::default())
        .await
        .unwrap();
    assert_eq!(all.total, 1);
    assert_eq!(all.items[0].title, "Creep");
    let rock = client
        .list_tracks(&TrackListQuery {
            genre: Some("Rock".to_owned()),
            ..TrackListQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(rock.total, 0);
    assert_eq!(client.genres().await.unwrap(), Vec::<String>::new());
}

#[tokio::test]
async fn favorites_round_trip_and_filter() {
    let server = server("favorites").await.unwrap();
    let mut client = Client::builder(&server.url).build().unwrap();
    client.sign_in("alice", "password", "phone").await.unwrap();

    let albums = client.albums(&ListQuery::default()).await.unwrap();
    let album = albums.items[0].id;
    let detail = client.album(album).await.unwrap();
    let track = detail.tracks[0].id;
    let artists = client.artists(&ArtistListQuery::default()).await.unwrap();
    let artist = artists.items[0].id;

    client
        .set_favorite(FavoriteKind::Track, track)
        .await
        .unwrap();
    client
        .set_favorite(FavoriteKind::Album, album)
        .await
        .unwrap();
    client
        .set_favorite(FavoriteKind::Artist, artist)
        .await
        .unwrap();
    client
        .set_favorite(FavoriteKind::Album, album)
        .await
        .unwrap();

    let page = client.favorites(&PageQuery::default()).await.unwrap();
    assert_eq!(page.total, 3);
    let mut kinds: Vec<&str> = page
        .items
        .iter()
        .map(|favorite| match favorite {
            Favorite::Track { .. } => "track",
            Favorite::Album { .. } => "album",
            Favorite::Artist { .. } => "artist",
        })
        .collect();
    kinds.sort_unstable();
    assert_eq!(kinds, ["album", "artist", "track"]);
    assert!(client.album(album).await.unwrap().album.favorite);
    assert!(client.track(track).await.unwrap().favorite);
    assert!(client.artist(artist).await.unwrap().artist.favorite);

    let favorites_only = client
        .albums(&ListQuery {
            favorite: Some(true),
            ..ListQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(favorites_only.total, 1);
    assert!(favorites_only.items[0].favorite);
    let others = client
        .albums(&ListQuery {
            favorite: Some(false),
            ..ListQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(others.total, 0);
    let favorite_artists = client
        .artists(&ArtistListQuery {
            favorite: Some(true),
            ..ArtistListQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(favorite_artists.total, 1);
    assert!(favorite_artists.items[0].favorite);

    client
        .remove_favorite(FavoriteKind::Album, album)
        .await
        .unwrap();
    assert_eq!(
        client.favorites(&PageQuery::default()).await.unwrap().total,
        2
    );
    assert!(
        matches!(
            client.set_favorite(FavoriteKind::Track, Id::from(1)).await,
            Err(SdkError::NotFound(_))
        ),
        "an id outside the user's libraries is refused"
    );
}

#[tokio::test]
async fn reads_and_sets_the_listen_rule() {
    let server = server("listen-rule").await.unwrap();
    let mut client = Client::builder(&server.url).build().unwrap();
    client.sign_in("alice", "password", "phone").await.unwrap();

    let inherited = client.listen_rule().await.unwrap();
    assert_eq!(inherited.rule, inherited.server);
    assert!(!inherited.custom);

    let custom = ListenRule {
        min_track_ms: 45_000,
        percent: 80,
        max_ms: 60_000,
    };
    let set = client.set_listen_rule(Some(custom)).await.unwrap();
    assert_eq!(set.rule, custom);
    assert!(set.custom);
    assert_eq!(client.listen_rule().await.unwrap().rule, custom);

    let impossible = client
        .set_listen_rule(Some(ListenRule {
            percent: 0,
            ..custom
        }))
        .await;
    assert!(
        matches!(impossible, Err(SdkError::Validation(_))),
        "{impossible:?}"
    );

    let cleared = client.set_listen_rule(None).await.unwrap();
    assert_eq!(cleared.rule, cleared.server);
    assert!(!cleared.custom);
}

#[tokio::test]
async fn autoplay_returns_no_tracks_without_other_matches_and_rejects_unknown_seeds() {
    let server = server("autoplay").await.unwrap();
    let mut client = Client::builder(&server.url).build().unwrap();
    client.sign_in("alice", "password", "phone").await.unwrap();
    let albums = client.albums(&ListQuery::default()).await.unwrap();
    let track = client.album(albums.items[0].id).await.unwrap().tracks[0].id;
    let request = AutoplayRequest {
        seed: AutoplaySeed::Track { id: track },
        limit: Some(5),
    };
    assert_eq!(client.autoplay(&request).await.unwrap().tracks, Vec::new());
    let unknown = AutoplayRequest {
        seed: AutoplaySeed::Artist {
            id: Id::from(999_999),
        },
        limit: None,
    };
    assert!(matches!(
        client.autoplay(&unknown).await,
        Err(SdkError::NotFound(_))
    ));
}

#[tokio::test]
async fn negotiated_playback_can_stream_the_original_file() {
    let server = server("negotiate").await.unwrap();
    let mut client = Client::builder(&server.url).build().unwrap();
    client.sign_in("alice", "password", "phone").await.unwrap();
    let albums = client.albums(&ListQuery::default()).await.unwrap();
    let track = client.album(albums.items[0].id).await.unwrap().tracks[0].id;
    let options = PlaybackOptions {
        accept: vec!["flac".to_owned()],
        ..PlaybackOptions::default()
    };
    let mut stream = client.play_stream(track, &options).await.unwrap();
    assert_eq!(stream.content_type(), Some("audio/flac"));
    assert_eq!(stream.playback_mode(), Some("direct"));
    assert_eq!(stream.profile(), None);
    let mut total = 0;
    while let Some(chunk) = stream.chunk().await.unwrap() {
        total += chunk.len();
    }
    assert!(total > 0);
}

#[tokio::test]
async fn logs_in_browses_and_streams() {
    let server = server("browse").await.unwrap();
    let mut client = Client::builder(&server.url).build().unwrap();

    assert_eq!(client.info().await.unwrap().api_version, "v1");
    assert!(matches!(client.me().await, Err(SdkError::Unauthorized(_))));
    assert!(matches!(
        client.sign_in("alice", "wrong", "phone").await,
        Err(SdkError::Unauthorized(_))
    ));
    let sign_in = client.sign_in("alice", "password", "phone").await.unwrap();
    assert_eq!(client.token(), Some(sign_in.token.as_str()));
    assert_eq!(client.me().await.unwrap().username, "alice");
    assert_eq!(client.libraries().await.unwrap().len(), 1);

    let albums = client.albums(&ListQuery::default()).await.unwrap();
    assert_eq!(albums.total, 1);
    let album = client.album(albums.items[0].id).await.unwrap();
    assert_eq!(album.album.title, "Pablo Honey");
    let track = &album.tracks[0];
    assert!(track.album.as_ref().unwrap().has_cover);
    assert_eq!(client.track(track.id).await.unwrap().title, "Creep");
    assert_eq!(client.tracks(&[]).await.unwrap(), Vec::new());
    let batch = client.tracks(&[Id::from(1), track.id]).await.unwrap();
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].id, track.id);

    let artists = client.artists(&ArtistListQuery::default()).await.unwrap();
    let artist = client.artist(artists.items[0].id).await.unwrap();
    assert_eq!(artist.artist.name, "Radiohead");
    assert!(!artist.artist.has_image);
    assert!(matches!(
        client.artist_image(artist.artist.id, Some(256), None).await,
        Err(SdkError::NotFound(_))
    ));
    let query = RelatedQuery { limit: Some(5) };
    let similar = client.similar_artists(artist.artist.id, &query).await;
    assert_eq!(similar.unwrap().items, Vec::new());
    let top = client.top_tracks(artist.artist.id, &query).await.unwrap();
    assert!(top.items.is_empty() && !top.pending, "no source is enabled");
    let similar = client.similar_tracks(track.id, &query).await.unwrap();
    assert!(similar.items.is_empty() && similar.sources.is_empty());
    let found = client
        .search(&SearchQuery {
            q: "creep".to_owned(),
            ..SearchQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(found.tracks[0].id, track.id);
    let invalid = client
        .albums(&ListQuery {
            limit: Some(0),
            ..ListQuery::default()
        })
        .await;
    assert!(
        matches!(&invalid, Err(SdkError::Validation(error)) if error.details[0].field == "limit"),
        "{invalid:?}"
    );

    let cover = client
        .album_cover(album.album.id, None, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cover.content_type, "image/png");
    assert_eq!(cover.bytes, std::fs::read(testdata("cover.png")).unwrap());
    let etag = cover.etag.clone().expect("the server sends an ETag");
    assert!(
        client
            .album_cover(album.album.id, None, Some(&etag))
            .await
            .unwrap()
            .is_none(),
        "304 when the cover has not changed"
    );
    let thumbnail = client
        .album_cover(album.album.id, Some(256), None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(thumbnail.content_type, "image/jpeg");

    let original = std::fs::read(testdata("creep.flac")).unwrap();
    let mut stream = client.stream(track.id, 100).await.unwrap();
    assert_eq!(stream.content_type(), Some("audio/flac"));
    assert_eq!(stream.content_length(), Some(original.len() as u64 - 100));
    let mut received = Vec::new();
    while let Some(chunk) = stream.chunk().await.unwrap() {
        received.extend_from_slice(&chunk);
    }
    assert_eq!(received, original[100..]);
    assert!(matches!(
        client.stream(track.id, original.len() as u64).await,
        Err(SdkError::Api { status: 416, .. })
    ));
    assert!(matches!(
        client.track(claveso_sdk::protocol::Id::from(1)).await,
        Err(SdkError::NotFound(_))
    ));
    assert!(matches!(
        client.waveform(track.id).await,
        Err(SdkError::NotFound(_))
    ));
}

#[tokio::test]
async fn edits_playlists() {
    let server = server("playlists").await.unwrap();
    let mut client = Client::builder(&server.url).build().unwrap();
    client.sign_in("alice", "password", "phone").await.unwrap();
    let album = client.albums(&ListQuery::default()).await.unwrap().items[0].id;
    let track = client.album(album).await.unwrap().tracks[0].id;

    let created = client.create_playlist("Mix", &[track]).await.unwrap();
    let id = created.playlist.id;
    client
        .rename_playlist(id, created.playlist.revision, "Road trip")
        .await
        .unwrap();
    let grown = client
        .add_to_playlist(id, created.playlist.revision + 1, &[track, track])
        .await
        .unwrap();
    assert_eq!(grown.playlist.revision, 2);
    assert_eq!(grown.entries.len(), 3);
    let moved = client.move_in_playlist(id, 2, 0, 2).await.unwrap();
    assert_eq!(
        moved.playlist.revision, 2,
        "a move that changes nothing is no edit"
    );
    let shrunk = client.remove_from_playlist(id, 2, 0).await.unwrap();
    assert_eq!(
        (shrunk.playlist.name.as_str(), shrunk.entries.len()),
        ("Road trip", 2)
    );
    assert!(matches!(
        client.remove_from_playlist(id, 2, 0).await,
        Err(SdkError::Api { status: 409, .. })
    ));
    assert_eq!(
        client.playlists(&PageQuery::default()).await.unwrap().total,
        1
    );
    assert_eq!(client.playlist(id).await.unwrap().entries.len(), 2);

    let exported = client.export_playlist(id).await.unwrap();
    assert!(
        exported.starts_with("#EXTM3U\n#PLAYLIST:Road trip\n"),
        "{exported}"
    );
    let imported = client
        .import_playlist(Some("Copy"), &exported)
        .await
        .unwrap();
    assert_eq!(
        (imported.playlist.name.as_str(), imported.entries.len()),
        ("Copy", 2)
    );
    assert_eq!(
        client.playlist_export_url(id),
        format!("{}/api/v1/playlists/{id}/export", server.url)
    );

    client.delete_playlist(id).await.unwrap();
    assert!(matches!(
        client.playlist(id).await,
        Err(SdkError::NotFound(_))
    ));
}

#[tokio::test]
async fn keeps_smart_playlists_in_sync_with_their_rules() {
    let server = server("smart").await.unwrap();
    let mut client = Client::builder(&server.url).build().unwrap();
    client.sign_in("alice", "password", "phone").await.unwrap();
    let rules = |op| SmartRules {
        matches: Rule::Where(Condition::DurationMs(op)),
        sort: vec![],
        limit: None,
    };

    let none = client
        .create_smart_playlist("Long", &rules(NumberMatch::GreaterThan { value: i64::MAX }))
        .await
        .unwrap();
    assert_eq!(none.entries.len(), 0);
    let all = client
        .set_playlist_rules(
            none.playlist.id,
            none.playlist.revision,
            &rules(NumberMatch::GreaterThan { value: -1 }),
        )
        .await
        .unwrap();
    assert_ne!(all.entries.len(), 0);
    assert_eq!(all.playlist.revision, 1);
    assert!(matches!(
        client
            .add_to_playlist(
                all.playlist.id,
                all.playlist.revision,
                &[all.entries[0].track_id],
            )
            .await,
        Err(SdkError::Validation(error)) if error.code == "invalid_edit"
    ));
}

#[tokio::test]
async fn signing_out_revokes_only_this_device() {
    let server = server("account").await.unwrap();
    let mut phone = Client::builder(&server.url).build().unwrap();
    let mut laptop = Client::builder(&server.url).build().unwrap();
    phone.sign_in("alice", "password", "phone").await.unwrap();
    laptop.sign_in("alice", "password", "laptop").await.unwrap();
    let mut revoked = phone.clone();

    phone.sign_out().await.unwrap();
    assert_eq!(phone.token(), None);
    assert!(matches!(phone.me().await, Err(SdkError::Unauthorized(_))));
    assert!(matches!(
        revoked.sign_out().await,
        Err(SdkError::Unauthorized(_))
    ));
    assert_eq!(
        revoked.token(),
        None,
        "a failed sign_out still forgets the token"
    );
    assert_eq!(laptop.me().await.unwrap().username, "alice");
}

#[tokio::test]
async fn records_history_and_lets_admins_scan() {
    let server = server("history").await.unwrap();
    let mut alice = Client::builder(&server.url).build().unwrap();
    alice.sign_in("alice", "password", "phone").await.unwrap();
    let library = alice.libraries().await.unwrap()[0].id;
    let albums = alice.albums(&ListQuery::default()).await.unwrap();
    let track = alice.album(albums.items[0].id).await.unwrap().tracks[0].id;

    let started_at = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let entry = NewHistoryEntry {
        client_id: "0b7f6e9c-1d2a-4c3b-8e4f-5a6b7c8d9e0f".to_owned(),
        track_id: track,
        kind: HistoryKind::Skip,
        started_at,
        listened_ms: 12_000,
    };
    let receipt = alice
        .record_history(std::slice::from_ref(&entry))
        .await
        .unwrap();
    assert_eq!((receipt.recorded, receipt.skipped), (1, 0));
    let again = alice.record_history(&[entry]).await.unwrap();
    assert_eq!((again.recorded, again.skipped), (0, 1));
    let history = alice.history(&PageQuery::default()).await.unwrap();
    assert_eq!(history.total, 1);
    assert_eq!(history.items[0].kind, HistoryKind::Skip);
    assert_eq!(history.items[0].track_id, Some(track));
    assert_eq!(
        history.items[0].track.as_ref().map(|t| t.title.as_str()),
        Some("Creep")
    );

    assert!(matches!(
        alice.start_scan(library).await,
        Err(SdkError::Api { status: 403, .. })
    ));
    let mut root = Client::builder(&server.url).build().unwrap();
    root.sign_in("root", "password", "laptop").await.unwrap();
    assert!(matches!(
        root.library_scan(library).await.unwrap(),
        Some(ScanStatus::Finished { .. })
    ));
    assert!(root.start_scan(library).await.unwrap().is_some());
}

async fn hanging_server() -> std::io::Result<String> {
    use tokio::io::AsyncReadExt as _;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut request = [0u8; 1024];
        let _ = socket.read(&mut request).await;
        let mut closed = [0u8; 1];
        let _ = socket.read(&mut closed).await;
    });
    Ok(url)
}

async fn gated_stream_server(
    first: &'static str,
) -> std::io::Result<(String, tokio::sync::oneshot::Sender<()>)> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let (release, released) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut request = [0u8; 1024];
        let _ = socket.read(&mut request).await;
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: audio/flac\r\nContent-Length: {}\r\n\r\n",
            first.len() + 2
        );
        let _ = socket.write_all(head.as_bytes()).await;
        let _ = socket.write_all(first.as_bytes()).await;
        let _ = released.await;
        let _ = socket.write_all(b"cd").await;
    });
    Ok((url, release))
}

#[tokio::test]
async fn api_calls_time_out_but_audio_streams_do_not() {
    let timeout = Duration::from_millis(100);

    let url = hanging_server().await.unwrap();
    let client = Client::builder(url)
        .request_timeout(timeout)
        .build()
        .unwrap();
    let err = client.info().await.unwrap_err();
    assert!(
        matches!(&err, SdkError::Transport(err) if err.is_timeout()),
        "{err:?}"
    );

    let (url, release) = gated_stream_server("ab").await.unwrap();
    let client = Client::builder(url)
        .request_timeout(timeout)
        .build()
        .unwrap();
    let mut stream = client.stream(Id::from(1), 0).await.unwrap();
    let first = stream.chunk().await.unwrap().unwrap();
    assert_eq!(&first[..], b"ab");
    tokio::time::sleep(timeout * 3).await;
    release.send(()).unwrap();
    let mut audio = first.to_vec();
    while let Some(chunk) = stream.chunk().await.unwrap() {
        audio.extend_from_slice(&chunk);
    }
    assert_eq!(audio, b"abcd");
}
