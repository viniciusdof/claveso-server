mod common;

use claveso_sdk::protocol::{ArtistListQuery, ListQuery, SearchQuery};
use claveso_sdk::{Client, SdkError};
use common::{server, testdata};

#[tokio::test]
async fn logs_in_browses_and_streams() {
    let server = server("browse").await.unwrap();
    let mut client = Client::builder(&server.url).build().unwrap();

    assert_eq!(client.info().await.unwrap().api_version, "v1");
    assert!(matches!(client.me().await, Err(SdkError::Unauthorized(_))));
    assert!(matches!(
        client.login("alice", "wrong", "phone").await,
        Err(SdkError::Unauthorized(_))
    ));
    let login = client.login("alice", "password", "phone").await.unwrap();
    assert_eq!(client.token(), Some(login.token.as_str()));
    assert_eq!(client.me().await.unwrap().username, "alice");
    assert_eq!(client.libraries().await.unwrap().len(), 1);

    let albums = client.albums(&ListQuery::default()).await.unwrap();
    assert_eq!(albums.total, 1);
    let album = client.album(albums.items[0].id).await.unwrap();
    assert_eq!(album.album.title, "Pablo Honey");
    let track = &album.tracks[0];
    assert_eq!(client.track(track.id).await.unwrap().title, "Creep");

    let artists = client.artists(&ArtistListQuery::default()).await.unwrap();
    let artist = client.artist(artists.items[0].id).await.unwrap();
    assert_eq!(artist.artist.name, "Radiohead");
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

    let cover = client.album_cover(album.album.id, None).await.unwrap();
    assert_eq!(cover.content_type, "image/png");
    assert_eq!(cover.bytes, std::fs::read(testdata("cover.png")).unwrap());
    let thumbnail = client.album_cover(album.album.id, Some(256)).await.unwrap();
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
}

#[tokio::test]
async fn manages_the_account_and_devices() {
    let server = server("account").await.unwrap();
    let mut phone = Client::builder(&server.url).build().unwrap();
    let mut laptop = Client::builder(&server.url).build().unwrap();
    phone.login("alice", "password", "phone").await.unwrap();
    let laptop_login = laptop.login("alice", "password", "laptop").await.unwrap();

    let devices = phone.devices().await.unwrap();
    assert_eq!(devices.len(), 2);
    phone.revoke_device(laptop_login.device_id).await.unwrap();
    assert!(matches!(laptop.me().await, Err(SdkError::Unauthorized(_))));

    assert_eq!(
        phone.update_profile("alicia").await.unwrap().username,
        "alicia"
    );
    phone
        .change_password("password", "a-new-password")
        .await
        .unwrap();
    assert_eq!(phone.me().await.unwrap().username, "alicia");

    phone.logout().await.unwrap();
    assert_eq!(phone.token(), None);
    assert!(matches!(phone.me().await, Err(SdkError::Unauthorized(_))));
    assert!(
        matches!(laptop.logout().await, Err(SdkError::Unauthorized(_))),
        "the laptop was revoked"
    );
    assert_eq!(
        laptop.token(),
        None,
        "a failed logout still forgets the token"
    );
    laptop
        .login("alicia", "a-new-password", "laptop")
        .await
        .unwrap();
}
