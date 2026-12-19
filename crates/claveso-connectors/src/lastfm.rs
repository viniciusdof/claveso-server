//! `Last.fm`: scrobbles, now playing, metadata, similar artists and tracks.

use std::collections::BTreeMap;

use claveso_connector::{
    Account, AccountKind, AccountLinker, AlbumMetadata, AlbumQuery, ArtistLookup, ArtistMetadata,
    ArtistQuery, ArtworkCandidate, ArtworkQuery, ArtworkSource, CONNECTOR_API_VERSION, Capability,
    ConfigField, ConfigFieldKind, ConfigSchema, Connector, ExternalId, Host, HttpRequest,
    LinkedAccount, Listen, ListenReport, ListenSink, LogLevel, Manifest, MetadataSource,
    NetworkPolicy, NowPlaying, Outcome, RelatedTrack, SimilarArtist, SimilaritySource, TrackRef,
    async_trait,
};
use md5::{Digest, Md5};

use crate::util::percent_encode;

const API: &str = "https://ws.audioscrobbler.com/2.0/";
const AUTH: &str = "https://www.last.fm/api/auth/";
const MAX_SCROBBLES: usize = 50;
const SERVER_KEY_RETRY_SECS: u64 = 3600;
const SIMILAR_LIMIT: u8 = 100;
const TOP_LIMIT: u8 = 50;

/// Sends scrobbles and now playing to `Last.fm`.
pub struct LastFmConnector {
    manifest: Manifest,
}

impl Default for LastFmConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl LastFmConnector {
    /// Builds the connector.
    #[must_use]
    pub fn new() -> Self {
        Self {
            manifest: Manifest {
                id: "lastfm".to_owned(),
                name: "Last.fm".to_owned(),
                version: "0.1.0".to_owned(),
                api_version: CONNECTOR_API_VERSION,
                description: "Sends your scrobbles and now playing to Last.fm; finds metadata, similar artists and similar tracks.".to_owned(),
                homepage: Some("https://www.last.fm".to_owned()),
                capabilities: vec![
                    Capability::Listens,
                    Capability::ArtistMetadata,
                    Capability::AlbumMetadata,
                    Capability::Artwork,
                    Capability::Similarity,
                ],
                network: NetworkPolicy {
                    allowed_hosts: vec![
                        "ws.audioscrobbler.com".to_owned(),
                        "www.last.fm".to_owned(),
                        "lastfm-img.freetls.fastly.net".to_owned(),
                    ],
                    min_interval_ms: 200,
                },
                server_config: ConfigSchema {
                    fields: vec![
                        ConfigField {
                            key: "api_key".to_owned(),
                            label: "API key".to_owned(),
                            help: Some(
                                "Create an API account at https://www.last.fm/api/account/create."
                                    .to_owned(),
                            ),
                            kind: ConfigFieldKind::Text,
                            required: true,
                            default: None,
                        },
                        ConfigField {
                            key: "api_secret".to_owned(),
                            label: "API secret".to_owned(),
                            help: None,
                            kind: ConfigFieldKind::Secret,
                            required: true,
                            default: None,
                        },
                    ],
                },
                user_config: ConfigSchema { fields: Vec::new() },
                account: AccountKind::OAuth,
            },
        }
    }
}

impl Connector for LastFmConnector {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn listens(&self) -> Option<&dyn ListenSink> {
        Some(self)
    }

    fn account(&self) -> Option<&dyn AccountLinker> {
        Some(self)
    }

    fn metadata(&self) -> Option<&dyn MetadataSource> {
        Some(self)
    }

    fn artwork(&self) -> Option<&dyn ArtworkSource> {
        Some(self)
    }

    fn similarity(&self) -> Option<&dyn SimilaritySource> {
        Some(self)
    }
}

fn api_key(cx: &dyn Host) -> Option<String> {
    cx.server_config()["api_key"]
        .as_str()
        .filter(|key| !key.is_empty())
        .map(ToOwned::to_owned)
}

fn message<T>(reason: impl Into<String>) -> Outcome<T> {
    Outcome::Failed {
        reason: reason.into(),
    }
}

fn hex_md5(input: &str) -> String {
    use std::fmt::Write as _;

    let digest = Md5::digest(input.as_bytes());
    let mut out = String::with_capacity(32);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn signature(params: &BTreeMap<String, String>, secret: &str) -> String {
    let mut joined = String::new();
    for (key, value) in params {
        joined.push_str(key);
        joined.push_str(value);
    }
    joined.push_str(secret);
    hex_md5(&joined)
}

fn passthrough<T, U>(outcome: Outcome<T>) -> Outcome<U> {
    match outcome {
        Outcome::Found(_) => message("Last.fm returned data where none was expected"),
        Outcome::NotFound => Outcome::NotFound,
        Outcome::RetryLater { after_secs } => Outcome::RetryLater { after_secs },
        Outcome::Unauthorized => Outcome::Unauthorized,
        Outcome::Failed { reason } => Outcome::Failed { reason },
    }
}

fn error_outcome(error: i64, message: &str, missing: bool) -> Outcome<serde_json::Value> {
    if missing && error == 6 {
        return Outcome::NotFound;
    }
    match error {
        9 | 14 | 15 => Outcome::Unauthorized,
        10 | 13 | 26 => Outcome::RetryLater {
            after_secs: SERVER_KEY_RETRY_SECS,
        },
        11 | 16 | 29 => Outcome::RetryLater { after_secs: 60 },
        _ => Outcome::Failed {
            reason: format!("Last.fm error {error}: {message}"),
        },
    }
}

async fn call(
    cx: &dyn Host,
    method: &str,
    params: BTreeMap<String, String>,
) -> Outcome<serde_json::Value> {
    call_with(cx, method, params, false).await
}

async fn call_lookup(
    cx: &dyn Host,
    method: &str,
    params: BTreeMap<String, String>,
) -> Outcome<serde_json::Value> {
    call_with(cx, method, params, true).await
}

async fn call_with(
    cx: &dyn Host,
    method: &str,
    mut params: BTreeMap<String, String>,
    missing: bool,
) -> Outcome<serde_json::Value> {
    let Some(api_key) = api_key(cx) else {
        return message("Last.fm API key is not configured");
    };
    let Some(api_secret) = cx.server_secret("api_secret") else {
        return message("Last.fm API secret is not configured");
    };
    params.insert("api_key".to_owned(), api_key);
    params.insert("method".to_owned(), method.to_owned());
    let signed = signature(&params, &api_secret);
    params.insert("api_sig".to_owned(), signed);
    params.insert("format".to_owned(), "json".to_owned());
    let body = params
        .iter()
        .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    let outcome = cx
        .http(HttpRequest::post(
            API,
            body.into_bytes(),
            "application/x-www-form-urlencoded",
        ))
        .await;
    let response = match outcome {
        Outcome::Found(response) => response,
        other => return passthrough(other),
    };
    if matches!(response.status, 429 | 503) {
        return Outcome::RetryLater { after_secs: 60 };
    }
    let Some(json) = response
        .text()
        .and_then(|body| serde_json::from_str::<serde_json::Value>(body).ok())
    else {
        return message(format!("Last.fm answered {}", response.status));
    };
    if let Some(error) = json["error"].as_i64() {
        let message = json["message"].as_str().unwrap_or_default();
        if matches!(error, 10 | 13 | 26) {
            cx.log(
                LogLevel::Error,
                &format!("Last.fm error {error}: {message}"),
            );
        }
        return error_outcome(error, message, missing);
    }
    if (200..300).contains(&response.status) {
        Outcome::Found(json)
    } else {
        message(format!("Last.fm answered {}", response.status))
    }
}

#[async_trait]
impl AccountLinker for LastFmConnector {
    async fn validate_token(&self, _cx: &dyn Host, _token: &str) -> Outcome<LinkedAccount> {
        message("Last.fm links with OAuth")
    }

    fn authorize_url(&self, cx: &dyn Host, state: &str, callback: &str) -> Outcome<String> {
        let Some(api_key) = api_key(cx) else {
            return message("Last.fm API key is not configured");
        };
        let callback = format!("{callback}/{}", percent_encode(state));
        Outcome::Found(format!(
            "{AUTH}?api_key={}&cb={}",
            percent_encode(&api_key),
            percent_encode(&callback)
        ))
    }

    async fn complete_oauth(&self, cx: &dyn Host, code: &str) -> Outcome<LinkedAccount> {
        let mut params = BTreeMap::new();
        params.insert("token".to_owned(), code.to_owned());
        match call(cx, "auth.getSession", params).await {
            Outcome::Found(json) => {
                let session = &json["session"];
                let Some(key) = session["key"].as_str() else {
                    return message("Last.fm returned no session key");
                };
                Outcome::Found(LinkedAccount {
                    external_name: session["name"].as_str().map(ToOwned::to_owned),
                    credentials: key.to_owned(),
                })
            }
            other => passthrough(other),
        }
    }
}

#[async_trait]
impl ListenSink for LastFmConnector {
    async fn now_playing(
        &self,
        cx: &dyn Host,
        account: &Account,
        now_playing: NowPlaying,
    ) -> Outcome<()> {
        let track = now_playing.track;
        let mut params = BTreeMap::new();
        params.insert("sk".to_owned(), account.credentials.clone());
        params.insert("artist".to_owned(), track.artist);
        params.insert("track".to_owned(), track.title);
        if let Some(album) = track.album {
            params.insert("album".to_owned(), album);
        }
        if track.duration_ms > 0 {
            params.insert(
                "duration".to_owned(),
                (track.duration_ms / 1000).to_string(),
            );
        }
        match call(cx, "track.updateNowPlaying", params).await {
            Outcome::Found(_) => Outcome::Found(()),
            other => passthrough(other),
        }
    }

    async fn submit(
        &self,
        cx: &dyn Host,
        account: &Account,
        listens: &[Listen],
    ) -> Outcome<ListenReport> {
        if listens.is_empty() {
            return Outcome::Found(ListenReport::default());
        }
        let mut accepted_total = 0_u64;
        let mut rejected_total = 0_u64;
        for chunk in listens.chunks(MAX_SCROBBLES) {
            let mut params = BTreeMap::new();
            params.insert("sk".to_owned(), account.credentials.clone());
            for (index, listen) in chunk.iter().enumerate() {
                let mut add = |name: &str, value: String| {
                    params.insert(format!("{name}[{index}]"), value);
                };
                add("artist", listen.track.artist.clone());
                add("track", listen.track.title.clone());
                add("timestamp", (listen.listened_at_ms / 1000).to_string());
                if let Some(album) = &listen.track.album {
                    add("album", album.clone());
                }
                if listen.track.duration_ms > 0 {
                    add("duration", (listen.track.duration_ms / 1000).to_string());
                }
            }
            match call(cx, "track.scrobble", params).await {
                Outcome::Found(json) => {
                    let attr = &json["scrobbles"]["@attr"];
                    let Some(accepted) = attr["accepted"].as_u64() else {
                        return Outcome::Failed {
                            reason: "Last.fm returned no accepted count".to_owned(),
                        };
                    };
                    accepted_total += accepted;
                    rejected_total += attr["ignored"].as_u64().unwrap_or(0);
                }
                other => return passthrough(other),
            }
        }
        Outcome::Found(ListenReport {
            accepted: usize::try_from(accepted_total).unwrap_or(usize::MAX),
            rejected: usize::try_from(rejected_total).unwrap_or(usize::MAX),
        })
    }
}

#[async_trait]
impl MetadataSource for LastFmConnector {
    async fn artist(&self, cx: &dyn Host, query: ArtistQuery) -> Outcome<ArtistMetadata> {
        let mut params = BTreeMap::new();
        if let Some(mbid) = &query.musicbrainz_id {
            params.insert("mbid".to_owned(), mbid.clone());
        } else {
            params.insert("artist".to_owned(), query.name);
        }
        match call_lookup(cx, "artist.getInfo", params).await {
            Outcome::Found(json) => {
                let artist = &json["artist"];
                let url = artist["url"].as_str().map(ToOwned::to_owned);
                Outcome::Found(ArtistMetadata {
                    musicbrainz_id: present(artist["mbid"].as_str()),
                    bio: artist["bio"]["summary"].as_str().map(plain_text),
                    external_ids: url.as_deref().map_or_else(Vec::new, |value| {
                        vec![ExternalId {
                            namespace: "lastfm".to_owned(),
                            value: value.to_owned(),
                        }]
                    }),
                    url,
                })
            }
            other => passthrough(other),
        }
    }

    async fn album(&self, cx: &dyn Host, query: AlbumQuery) -> Outcome<AlbumMetadata> {
        let mut params = BTreeMap::new();
        if let Some(mbid) = &query.musicbrainz_release_id {
            params.insert("mbid".to_owned(), mbid.clone());
        } else {
            params.insert("artist".to_owned(), query.artist);
            params.insert("album".to_owned(), query.title);
        }
        match call_lookup(cx, "album.getInfo", params).await {
            Outcome::Found(json) => {
                let album = &json["album"];
                let url = album["url"].as_str().map(ToOwned::to_owned);
                Outcome::Found(AlbumMetadata {
                    musicbrainz_release_id: present(album["mbid"].as_str()),
                    musicbrainz_release_group_id: None,
                    description: album["wiki"]["summary"].as_str().map(plain_text),
                    external_ids: url.as_deref().map_or_else(Vec::new, |value| {
                        vec![ExternalId {
                            namespace: "lastfm".to_owned(),
                            value: value.to_owned(),
                        }]
                    }),
                    url,
                })
            }
            other => passthrough(other),
        }
    }
}

#[async_trait]
impl ArtworkSource for LastFmConnector {
    async fn album_artwork(
        &self,
        cx: &dyn Host,
        query: ArtworkQuery,
    ) -> Outcome<Vec<ArtworkCandidate>> {
        let mut params = BTreeMap::new();
        if let Some(mbid) = &query.musicbrainz_release_id {
            params.insert("mbid".to_owned(), mbid.clone());
        } else {
            params.insert("artist".to_owned(), query.artist);
            params.insert("album".to_owned(), query.title);
        }
        match call_lookup(cx, "album.getInfo", params).await {
            Outcome::Found(json) => {
                let best = json["album"]["image"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|image| {
                        let url = image["#text"].as_str().filter(|url| !url.is_empty())?;
                        let rank = size_rank(image["size"].as_str().unwrap_or_default());
                        Some((rank, url))
                    })
                    .max_by_key(|(rank, _)| *rank);
                match best {
                    Some((rank, url)) => Outcome::Found(vec![ArtworkCandidate {
                        url: url.to_owned(),
                        score: rank.saturating_mul(20),
                    }]),
                    None => Outcome::NotFound,
                }
            }
            other => passthrough(other),
        }
    }
}

fn lookup_params(limit: u8, fields: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut params = BTreeMap::from([
        ("autocorrect".to_owned(), "1".to_owned()),
        ("limit".to_owned(), limit.to_string()),
    ]);
    for &(key, value) in fields {
        params.insert(key.to_owned(), value.to_owned());
    }
    params
}

fn items<T>(
    outcome: Outcome<serde_json::Value>,
    path: &str,
    item: impl Fn(&serde_json::Value) -> Option<T>,
) -> Outcome<Vec<T>> {
    let json = match outcome {
        Outcome::Found(json) => json,
        other => return passthrough(other),
    };
    let found: Vec<T> = match json.pointer(path) {
        Some(serde_json::Value::Array(values)) => values.iter().filter_map(item).collect(),
        Some(single) => item(single).into_iter().collect(),
        None => return message("Last.fm returned no list"),
    };
    if found.is_empty() {
        Outcome::NotFound
    } else {
        Outcome::Found(found)
    }
}

fn related_track(track: &serde_json::Value) -> Option<RelatedTrack> {
    Some(RelatedTrack {
        title: present(track["name"].as_str())?,
        artist: present(track["artist"]["name"].as_str())?,
        musicbrainz_recording_id: present(track["mbid"].as_str()),
    })
}

#[async_trait]
impl SimilaritySource for LastFmConnector {
    async fn similar_artists(
        &self,
        cx: &dyn Host,
        artist: ArtistLookup,
    ) -> Outcome<Vec<SimilarArtist>> {
        let params = lookup_params(SIMILAR_LIMIT, &[("artist", &artist.name)]);
        let outcome = call_lookup(cx, "artist.getSimilar", params).await;
        items(outcome, "/similarartists/artist", |artist| {
            Some(SimilarArtist {
                name: present(artist["name"].as_str())?,
                musicbrainz_id: present(artist["mbid"].as_str()),
            })
        })
    }

    async fn top_tracks(&self, cx: &dyn Host, artist: ArtistLookup) -> Outcome<Vec<RelatedTrack>> {
        let params = lookup_params(TOP_LIMIT, &[("artist", &artist.name)]);
        let outcome = call_lookup(cx, "artist.getTopTracks", params).await;
        items(outcome, "/toptracks/track", related_track)
    }

    async fn similar_tracks(&self, cx: &dyn Host, track: TrackRef) -> Outcome<Vec<RelatedTrack>> {
        let params = lookup_params(
            SIMILAR_LIMIT,
            &[("artist", &track.artist), ("track", &track.title)],
        );
        let outcome = call_lookup(cx, "track.getSimilar", params).await;
        items(outcome, "/similartracks/track", related_track)
    }
}

fn present(value: Option<&str>) -> Option<String> {
    value
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn plain_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut in_tag = false;
    for character in value.chars() {
        match character {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(character),
            _ => {}
        }
    }
    out.trim().to_owned()
}

fn size_rank(size: &str) -> u8 {
    match size {
        "mega" => 5,
        "extralarge" => 4,
        "large" => 3,
        "medium" => 2,
        "small" => 1,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use claveso_connector::{HttpResponse, TrackRef};

    use super::*;
    use crate::testing::{ScriptedHost, json};

    fn host(responses: Vec<Outcome<HttpResponse>>) -> ScriptedHost {
        ScriptedHost::new(responses)
            .with_config(serde_json::json!({ "api_key": "api-key" }))
            .with_secret("api_secret", "api-secret")
    }

    fn account() -> Account {
        Account {
            external_name: Some("alice".to_owned()),
            credentials: "session-key".to_owned(),
            settings: serde_json::Value::Null,
        }
    }

    fn listen() -> Listen {
        Listen {
            track: TrackRef {
                title: "Song".to_owned(),
                artist: "Artist".to_owned(),
                album: Some("Album".to_owned()),
                duration_ms: 200_000,
                musicbrainz_recording_id: None,
                isrc: None,
                track_number: None,
            },
            listened_at_ms: 1_700_000_000_000,
            listened_ms: 120_000,
        }
    }

    fn body(request: &claveso_connector::HttpRequest) -> String {
        String::from_utf8(request.body.clone().unwrap()).unwrap()
    }

    #[test]
    fn manifest_is_well_formed() {
        let connector = LastFmConnector::new();
        connector.manifest().validate().unwrap();
        assert!(connector.manifest().supports(Capability::Listens));
        assert_eq!(connector.manifest().account, AccountKind::OAuth);
    }

    #[test]
    fn the_authorize_url_carries_the_signed_state() {
        let host = host(Vec::new());
        let outcome = LastFmConnector::new().authorize_url(
            &host,
            "signed-state",
            "https://music.example/account/connections/lastfm/callback",
        );
        let Outcome::Found(url) = outcome else {
            panic!("expected an authorization URL");
        };
        assert!(url.starts_with(AUTH));
        assert!(url.contains("api_key=api-key"));
        assert!(url.contains("signed-state"));
    }

    #[tokio::test]
    async fn a_token_exchange_returns_the_session() {
        let host = host(vec![json(
            200,
            r#"{"session":{"name":"alice","key":"session-key"}}"#,
        )]);
        let outcome = LastFmConnector::new()
            .complete_oauth(&host, "request-token")
            .await;
        let Outcome::Found(linked) = outcome else {
            panic!("expected a linked account");
        };
        assert_eq!(linked.external_name.as_deref(), Some("alice"));
        assert_eq!(linked.credentials, "session-key");

        let request = &host.take_requests()[0];
        assert_eq!(request.url, API);
        let body = body(request);
        assert!(body.contains("method=auth.getSession"));
        assert!(body.contains("token=request-token"));
        assert!(body.contains("api_key=api-key"));
        assert!(body.contains("api_sig=07cd9712e048a584c9e1af25dbdd1701"));
    }

    #[tokio::test]
    async fn scrobbles_are_sent_in_one_batch() {
        let host = host(vec![json(
            200,
            r#"{"scrobbles":{"@attr":{"accepted":1,"ignored":0}}}"#,
        )]);
        let outcome = LastFmConnector::new()
            .submit(&host, &account(), &[listen()])
            .await;
        assert_eq!(
            outcome,
            Outcome::Found(ListenReport {
                accepted: 1,
                rejected: 0,
            })
        );
        let body = body(&host.take_requests()[0]);
        assert!(body.contains("method=track.scrobble"));
        assert!(body.contains("artist%5B0%5D=Artist"));
        assert!(body.contains("track%5B0%5D=Song"));
        assert!(body.contains("timestamp%5B0%5D=1700000000"));
        assert!(body.contains("sk=session-key"));
        assert!(body.contains("format=json"));
    }

    #[tokio::test]
    async fn an_invalid_session_asks_for_a_relink() {
        let host = host(vec![json(
            200,
            r#"{"error":9,"message":"Invalid session key"}"#,
        )]);
        assert_eq!(
            LastFmConnector::new()
                .submit(&host, &account(), &[listen()])
                .await,
            Outcome::Unauthorized
        );
    }

    #[tokio::test]
    async fn a_forbidden_session_error_asks_for_a_relink() {
        let host = host(vec![json(
            403,
            r#"{"error":9,"message":"Invalid session key"}"#,
        )]);
        assert_eq!(
            LastFmConnector::new()
                .submit(&host, &account(), &[listen()])
                .await,
            Outcome::Unauthorized
        );
    }

    #[tokio::test]
    async fn server_key_errors_pause_the_connector_instead_of_asking_for_a_relink() {
        for (error, message) in [
            (10, "Invalid API key"),
            (13, "Invalid method signature supplied"),
            (26, "Suspended API key"),
        ] {
            let host = host(vec![json(
                403,
                &format!(r#"{{"error":{error},"message":"{message}"}}"#),
            )]);
            let outcome = LastFmConnector::new()
                .submit(&host, &account(), &[listen()])
                .await;
            assert_eq!(
                outcome,
                Outcome::RetryLater {
                    after_secs: SERVER_KEY_RETRY_SECS
                }
            );
            assert_eq!(
                host.take_logs(),
                vec![(LogLevel::Error, format!("Last.fm error {error}: {message}"))]
            );
        }
    }

    #[tokio::test]
    async fn an_api_account_without_permission_never_asks_for_a_relink() {
        let host = host(vec![json(
            403,
            r#"{"error":4,"message":"Authentication Failed"}"#,
        )]);
        assert_eq!(
            LastFmConnector::new()
                .submit(&host, &account(), &[listen()])
                .await,
            Outcome::Failed {
                reason: "Last.fm error 4: Authentication Failed".to_owned(),
            }
        );
    }

    #[tokio::test]
    async fn a_forbidden_answer_without_an_error_code_is_a_failure() {
        let host = host(vec![json(403, "forbidden")]);
        assert_eq!(
            LastFmConnector::new()
                .submit(&host, &account(), &[listen()])
                .await,
            Outcome::Failed {
                reason: "Last.fm answered 403".to_owned(),
            }
        );
    }

    #[tokio::test]
    async fn a_rate_limit_is_retried_later() {
        let host = host(vec![json(
            200,
            r#"{"error":29,"message":"Rate limit exceeded"}"#,
        )]);
        assert_eq!(
            LastFmConnector::new()
                .submit(&host, &account(), &[listen()])
                .await,
            Outcome::RetryLater { after_secs: 60 }
        );
    }

    #[tokio::test]
    async fn a_scrobble_response_without_counts_is_retried() {
        let host = host(vec![json(200, r#"{"scrobbles":{}}"#)]);
        assert!(matches!(
            LastFmConnector::new()
                .submit(&host, &account(), &[listen()])
                .await,
            Outcome::Failed { .. }
        ));
    }

    #[tokio::test]
    async fn now_playing_uses_its_own_method() {
        let host = host(vec![json(200, r#"{"nowplaying":{}}"#)]);
        let outcome = LastFmConnector::new()
            .now_playing(
                &host,
                &account(),
                NowPlaying {
                    track: listen().track,
                    started_at_ms: 1_700_000_000_000,
                },
            )
            .await;
        assert_eq!(outcome, Outcome::Found(()));
        let body = body(&host.take_requests()[0]);
        assert!(body.contains("method=track.updateNowPlaying"));
        assert!(body.contains("artist=Artist"));
        assert!(body.contains("track=Song"));
    }

    #[tokio::test]
    async fn more_than_fifty_listens_are_sent_in_chunks() {
        let host = host(vec![
            json(
                200,
                r#"{"scrobbles":{"@attr":{"accepted":50,"ignored":0}}}"#,
            ),
            json(200, r#"{"scrobbles":{"@attr":{"accepted":1,"ignored":0}}}"#),
        ]);
        let listens: Vec<Listen> = (0..51)
            .map(|index| {
                let mut listen = listen();
                listen.track.title = format!("Song {index}");
                listen
            })
            .collect();
        let outcome = LastFmConnector::new()
            .submit(&host, &account(), &listens)
            .await;
        assert_eq!(
            outcome,
            Outcome::Found(ListenReport {
                accepted: 51,
                rejected: 0,
            })
        );
        assert_eq!(host.take_requests().len(), 2);
    }

    #[tokio::test]
    async fn an_artist_lookup_returns_bio_and_ids() {
        let host = host(vec![json(
            200,
            r#"{"artist":{"name":"Artist","mbid":"artist-mbid",
                 "url":"https://www.last.fm/music/Artist",
                 "bio":{"summary":"<a href=\"x\">Fake bio</a>"}}}"#,
        )]);
        let outcome = LastFmConnector::new()
            .artist(
                &host,
                ArtistQuery {
                    name: "Artist".to_owned(),
                    musicbrainz_id: None,
                },
            )
            .await;
        let Outcome::Found(artist) = outcome else {
            panic!("expected artist metadata");
        };
        assert_eq!(artist.musicbrainz_id.as_deref(), Some("artist-mbid"));
        assert_eq!(artist.bio.as_deref(), Some("Fake bio"));
        assert_eq!(
            artist.url.as_deref(),
            Some("https://www.last.fm/music/Artist")
        );
        assert_eq!(artist.external_ids.len(), 1);
        assert_eq!(artist.external_ids[0].namespace, "lastfm");
        let body = body(&host.take_requests()[0]);
        assert!(body.contains("method=artist.getInfo"));
        assert!(body.contains("artist=Artist"));
    }

    #[tokio::test]
    async fn an_album_lookup_returns_description_and_mbid() {
        let host = host(vec![json(
            200,
            r#"{"album":{"name":"Album","mbid":"album-mbid",
                 "url":"https://www.last.fm/music/Artist/Album",
                 "wiki":{"summary":"<p>Fake description</p>"}}}"#,
        )]);
        let outcome = LastFmConnector::new()
            .album(
                &host,
                AlbumQuery {
                    artist: "Artist".to_owned(),
                    title: "Album".to_owned(),
                    musicbrainz_release_id: None,
                    musicbrainz_release_group_id: None,
                },
            )
            .await;
        let Outcome::Found(album) = outcome else {
            panic!("expected album metadata");
        };
        assert_eq!(album.musicbrainz_release_id.as_deref(), Some("album-mbid"));
        assert_eq!(album.description.as_deref(), Some("Fake description"));
        let body = body(&host.take_requests()[0]);
        assert!(body.contains("method=album.getInfo"));
        assert!(body.contains("album=Album"));
    }

    #[tokio::test]
    async fn artwork_uses_the_largest_image() {
        let host = host(vec![json(
            200,
            r##"{"album":{"image":[
                 {"#text":"small.jpg","size":"small"},
                 {"#text":"","size":"extralarge"},
                 {"#text":"mega.jpg","size":"mega"}]}}"##,
        )]);
        let outcome = LastFmConnector::new()
            .album_artwork(
                &host,
                ArtworkQuery {
                    artist: "Artist".to_owned(),
                    title: "Album".to_owned(),
                    musicbrainz_release_id: None,
                    musicbrainz_release_group_id: None,
                },
            )
            .await;
        let Outcome::Found(candidates) = outcome else {
            panic!("expected artwork candidates");
        };
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].url, "mega.jpg");
        assert_eq!(candidates[0].score, 100);
    }

    #[tokio::test]
    async fn an_unknown_artist_is_not_found() {
        let host = host(vec![json(
            200,
            r#"{"error":6,"message":"The artist you supplied could not be found"}"#,
        )]);
        assert_eq!(
            LastFmConnector::new()
                .artist(
                    &host,
                    ArtistQuery {
                        name: "Nobody".to_owned(),
                        musicbrainz_id: None,
                    },
                )
                .await,
            Outcome::NotFound
        );
    }

    #[tokio::test]
    async fn similar_lists_are_read_in_order() {
        let connector = LastFmConnector::new();
        let host = host(vec![
            json(
                200,
                r#"{"similarartists":{"artist":[
                    {"name":"Sonny & Cher","mbid":"3d6e4b6d","match":"1"},
                    {"name":"Madonna","match":"0.4"}]}}"#,
            ),
            json(
                200,
                r#"{"similartracks":{"track":[
                    {"name":"Ray of Light","match":1.0,"mbid":"rec","artist":{"name":"Madonna"}},
                    {"name":"No artist"}]}}"#,
            ),
            json(
                200,
                r#"{"toptracks":{"track":{"name":"Believe","mbid":"","artist":{"name":"Cher"}}}}"#,
            ),
            json(200, r#"{"toptracks":{"track":[]}}"#),
            json(200, r#"{"error":6,"message":"Track not found"}"#),
        ]);
        let cher = ArtistLookup {
            name: "Cher".to_owned(),
            musicbrainz_id: Some("stale".to_owned()),
            isrcs: Vec::new(),
        };
        let Outcome::Found(artists) = connector.similar_artists(&host, cher.clone()).await else {
            panic!("expected similar artists");
        };
        let found: Vec<_> = artists
            .iter()
            .map(|artist| (artist.name.as_str(), artist.musicbrainz_id.as_deref()))
            .collect();
        assert_eq!(
            found,
            [("Sonny & Cher", Some("3d6e4b6d")), ("Madonna", None)]
        );
        let track = |title: &str, artist: &str, mbid: Option<&str>| RelatedTrack {
            title: title.to_owned(),
            artist: artist.to_owned(),
            musicbrainz_recording_id: mbid.map(ToOwned::to_owned),
        };
        assert_eq!(
            connector.similar_tracks(&host, listen().track).await,
            Outcome::Found(vec![track("Ray of Light", "Madonna", Some("rec"))])
        );
        assert_eq!(
            connector.top_tracks(&host, cher.clone()).await,
            Outcome::Found(vec![track("Believe", "Cher", None)])
        );
        assert_eq!(connector.top_tracks(&host, cher).await, Outcome::NotFound);
        assert_eq!(
            connector.similar_tracks(&host, listen().track).await,
            Outcome::NotFound
        );

        let requests = host.take_requests();
        let first = body(&requests[0]);
        assert!(first.contains("artist=Cher") && first.contains("method=artist.getSimilar"));
        assert!(!first.contains("mbid"), "{first}");
        let second = body(&requests[1]);
        assert!(second.contains("artist=Artist") && second.contains("track=Song"));
    }
}
