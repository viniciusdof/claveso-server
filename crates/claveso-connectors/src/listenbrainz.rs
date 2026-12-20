//! `ListenBrainz`: listens, now playing, artist links, similar artists and tracks, top tracks.

use claveso_connector::{
    Account, AccountKind, AccountLinker, AlbumMetadata, AlbumQuery, ArtistLookup, ArtistMetadata,
    ArtistQuery, CONNECTOR_API_VERSION, Capability, ConfigField, ConfigFieldKind, ConfigSchema,
    Connector, Host, HttpRequest, LinkedAccount, Listen, ListenReport, ListenSink, Manifest,
    MetadataSource, NetworkPolicy, NowPlaying, Outcome, RelatedTrack, SimilarArtist,
    SimilaritySource, TrackRef, async_trait,
};
use std::collections::HashSet;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::util::percent_encode;

const API: &str = "https://api.listenbrainz.org";
const LABS: &str = "https://labs.api.listenbrainz.org";
const ALGORITHM: &str =
    "session_based_days_9000_session_300_contribution_5_threshold_15_limit_50_skip_30";
const TOKEN: &str = "token";
const SIMILAR_LIMIT: usize = 100;
const TOP_LIMIT: usize = 50;
const UNEXPECTED_DATA: &str = "ListenBrainz returned data where none was expected";

/// Sends listens and now playing to `ListenBrainz` and looks up related music and artist links.
pub struct ListenBrainzConnector {
    manifest: Manifest,
}

impl Default for ListenBrainzConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl ListenBrainzConnector {
    /// Builds the connector.
    #[must_use]
    pub fn new() -> Self {
        Self {
            manifest: Manifest {
                id: "listenbrainz".to_owned(),
                name: "ListenBrainz".to_owned(),
                version: "0.1.0".to_owned(),
                api_version: CONNECTOR_API_VERSION,
                description: "Sends your listens and now playing to ListenBrainz and finds related music and artist links.".to_owned(),
                homepage: Some("https://listenbrainz.org".to_owned()),
                capabilities: vec![
                    Capability::Listens,
                    Capability::ArtistMetadata,
                    Capability::Similarity,
                ],
                network: NetworkPolicy {
                    allowed_hosts: vec![
                        "api.listenbrainz.org".to_owned(),
                        "labs.api.listenbrainz.org".to_owned(),
                    ],
                    min_interval_ms: 200,
                },
                server_config: ConfigSchema {
                    fields: vec![ConfigField {
                        key: TOKEN.to_owned(),
                        label: "User token".to_owned(),
                        help: Some(
                            "Needed for top tracks only. Create one at https://listenbrainz.org/settings/."
                                .to_owned(),
                        ),
                        kind: ConfigFieldKind::Secret,
                        required: false,
                        default: None,
                    }],
                },
                user_config: ConfigSchema { fields: Vec::new() },
                account: AccountKind::Token {
                    help: "Create a token at https://listenbrainz.org/settings/.".to_owned(),
                },
            },
        }
    }
}

impl Connector for ListenBrainzConnector {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn listens(&self) -> Option<&dyn ListenSink> {
        Some(self)
    }

    fn metadata(&self) -> Option<&dyn MetadataSource> {
        Some(self)
    }

    fn similarity(&self) -> Option<&dyn SimilaritySource> {
        Some(self)
    }

    fn account(&self) -> Option<&dyn AccountLinker> {
        Some(self)
    }
}

#[derive(Serialize)]
struct SubmitBody {
    listen_type: &'static str,
    payload: Vec<ListenEntry>,
}

#[derive(Serialize)]
struct ListenEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    listened_at: Option<i64>,
    track_metadata: TrackMetadata,
}

#[derive(Serialize)]
struct TrackMetadata {
    artist_name: String,
    track_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    release_name: Option<String>,
    additional_info: AdditionalInfo,
}

#[derive(Serialize)]
struct AdditionalInfo {
    duration_ms: i64,
    #[serde(rename = "tracknumber", skip_serializing_if = "Option::is_none")]
    track_number: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recording_mbid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    isrc: Option<String>,
}

fn metadata(track: &TrackRef) -> TrackMetadata {
    TrackMetadata {
        artist_name: track.artist.clone(),
        track_name: track.title.clone(),
        release_name: track.album.clone(),
        additional_info: AdditionalInfo {
            duration_ms: track.duration_ms,
            track_number: track.track_number,
            recording_mbid: track.musicbrainz_recording_id.clone(),
            isrc: track.isrc.clone(),
        },
    }
}

fn authorized(request: HttpRequest, token: &str) -> HttpRequest {
    let mut request = request;
    request
        .headers
        .push(("authorization".to_owned(), format!("Token {token}")));
    request
}

fn other<T, U>(outcome: Outcome<T>, unexpected: &str) -> Outcome<U> {
    match outcome {
        Outcome::Found(_) => Outcome::Failed {
            reason: unexpected.to_owned(),
        },
        Outcome::NotFound => Outcome::NotFound,
        Outcome::RetryLater { after_secs } => Outcome::RetryLater { after_secs },
        Outcome::Unauthorized => Outcome::Unauthorized,
        Outcome::Failed { reason } => Outcome::Failed { reason },
    }
}

fn post(token: &str, body: &SubmitBody) -> Option<HttpRequest> {
    let json = serde_json::to_vec(body).ok()?;
    Some(authorized(
        HttpRequest::post(format!("{API}/1/submit-listens"), json, "application/json"),
        token,
    ))
}

#[async_trait]
impl ListenSink for ListenBrainzConnector {
    async fn now_playing(
        &self,
        cx: &dyn Host,
        account: &Account,
        now_playing: NowPlaying,
    ) -> Outcome<()> {
        let body = SubmitBody {
            listen_type: "playing_now",
            payload: vec![ListenEntry {
                listened_at: None,
                track_metadata: metadata(&now_playing.track),
            }],
        };
        let Some(request) = post(&account.credentials, &body) else {
            return Outcome::Failed {
                reason: "cannot encode the now playing report".to_owned(),
            };
        };
        match cx.http(request).await {
            Outcome::Found(response) => match response.status {
                200..=299 => Outcome::Found(()),
                401 | 403 => Outcome::Unauthorized,
                status => Outcome::Failed {
                    reason: format!("ListenBrainz answered {status}"),
                },
            },
            outcome => other(outcome, UNEXPECTED_DATA),
        }
    }

    async fn submit(
        &self,
        cx: &dyn Host,
        account: &Account,
        listens: &[Listen],
    ) -> Outcome<ListenReport> {
        let listens: Vec<&Listen> = listens.iter().collect();
        let mut report = ListenReport::default();
        let mut pending = vec![listens.as_slice()];
        while let Some(batch) = pending.pop() {
            if batch.is_empty() {
                continue;
            }
            match import(cx, account, batch).await {
                Outcome::Found(true) => report.accepted += batch.len(),
                Outcome::Found(false) if batch.len() == 1 => report.rejected += 1,
                Outcome::Found(false) => {
                    let (first, second) = batch.split_at(batch.len() / 2);
                    pending.push(second);
                    pending.push(first);
                }
                outcome => return other(outcome, UNEXPECTED_DATA),
            }
        }
        Outcome::Found(report)
    }
}

async fn import(cx: &dyn Host, account: &Account, listens: &[&Listen]) -> Outcome<bool> {
    let body = SubmitBody {
        listen_type: "import",
        payload: listens
            .iter()
            .map(|listen| ListenEntry {
                listened_at: Some(listen.listened_at_ms / 1000),
                track_metadata: metadata(&listen.track),
            })
            .collect(),
    };
    let Some(request) = post(&account.credentials, &body) else {
        return Outcome::Failed {
            reason: "cannot encode the listens".to_owned(),
        };
    };
    match cx.http(request).await {
        Outcome::Found(response) => match response.status {
            200..=299 => Outcome::Found(true),
            400 | 422 => Outcome::Found(false),
            401 | 403 => Outcome::Unauthorized,
            status => Outcome::Failed {
                reason: format!("ListenBrainz answered {status}"),
            },
        },
        outcome => other(outcome, UNEXPECTED_DATA),
    }
}

async fn get<T: DeserializeOwned>(cx: &dyn Host, request: HttpRequest) -> Outcome<T> {
    match cx.http(request).await {
        Outcome::Found(response) => match response.status {
            200..=299 => match serde_json::from_slice::<T>(&response.body) {
                Ok(value) => Outcome::Found(value),
                Err(_) => Outcome::Failed {
                    reason: "ListenBrainz returned an unreadable answer".to_owned(),
                },
            },
            401 | 403 => Outcome::Unauthorized,
            404 => Outcome::NotFound,
            429 | 503 => Outcome::RetryLater { after_secs: 60 },
            status => Outcome::Failed {
                reason: format!("ListenBrainz answered {status}"),
            },
        },
        outcome => other(outcome, UNEXPECTED_DATA),
    }
}

fn usable_mbid(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

#[derive(serde::Deserialize)]
struct ArtistLink {
    #[serde(default)]
    rels: Option<ArtistRels>,
}

#[derive(serde::Deserialize)]
struct ArtistRels {
    #[serde(rename = "official homepage", default)]
    homepage: Option<String>,
}

#[async_trait]
impl MetadataSource for ListenBrainzConnector {
    async fn artist(&self, cx: &dyn Host, query: ArtistQuery) -> Outcome<ArtistMetadata> {
        let Some(mbid) = usable_mbid(query.musicbrainz_id.as_deref()) else {
            return Outcome::NotFound;
        };
        let url = format!(
            "{API}/1/metadata/artist/?artist_mbids={}",
            percent_encode(mbid)
        );
        let entries = match get::<Vec<ArtistLink>>(cx, HttpRequest::get(url)).await {
            Outcome::Found(entries) => entries,
            outcome => return other(outcome, UNEXPECTED_DATA),
        };
        let homepage = entries
            .into_iter()
            .filter_map(|entry| entry.rels.and_then(|rels| rels.homepage))
            .find(|url| !url.is_empty());
        match homepage {
            Some(url) => Outcome::Found(ArtistMetadata {
                musicbrainz_id: Some(mbid.to_owned()),
                bio: None,
                url: Some(url),
                external_ids: Vec::new(),
            }),
            None => Outcome::NotFound,
        }
    }

    async fn album(&self, _cx: &dyn Host, _query: AlbumQuery) -> Outcome<AlbumMetadata> {
        Outcome::NotFound
    }
}

#[derive(serde::Deserialize)]
struct SimilarArtistEntry {
    #[serde(default)]
    artist_mbid: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    score: i64,
}

#[derive(serde::Deserialize)]
struct TopRecording {
    #[serde(default)]
    recording_name: String,
    #[serde(default)]
    recording_mbid: String,
    #[serde(default)]
    artist_name: String,
}

#[derive(serde::Deserialize)]
struct SimilarRecording {
    #[serde(default)]
    recording_mbid: String,
    #[serde(default)]
    recording_name: String,
    #[serde(default)]
    artist_credit_name: String,
    #[serde(default)]
    score: i64,
}

#[async_trait]
impl SimilaritySource for ListenBrainzConnector {
    async fn similar_artists(
        &self,
        cx: &dyn Host,
        artist: ArtistLookup,
    ) -> Outcome<Vec<SimilarArtist>> {
        let Some(mbid) = usable_mbid(artist.musicbrainz_id.as_deref()) else {
            return Outcome::NotFound;
        };
        let url = format!(
            "{LABS}/similar-artists/json?artist_mbids={}&algorithm={ALGORITHM}",
            percent_encode(mbid)
        );
        let mut entries = match get::<Vec<SimilarArtistEntry>>(cx, HttpRequest::get(url)).await {
            Outcome::Found(entries) => entries,
            outcome => return other(outcome, UNEXPECTED_DATA),
        };
        entries.retain(|entry| !entry.artist_mbid.is_empty() && !entry.name.is_empty());
        entries.sort_by(|left, right| {
            right
                .score
                .cmp(&left.score)
                .then_with(|| left.artist_mbid.cmp(&right.artist_mbid))
        });
        let mut seen = HashSet::new();
        entries.retain(|entry| seen.insert(entry.artist_mbid.clone()));
        let artists: Vec<SimilarArtist> = entries
            .into_iter()
            .take(SIMILAR_LIMIT)
            .map(|entry| SimilarArtist {
                name: entry.name,
                musicbrainz_id: Some(entry.artist_mbid),
            })
            .collect();
        if artists.is_empty() {
            Outcome::NotFound
        } else {
            Outcome::Found(artists)
        }
    }

    async fn top_tracks(&self, cx: &dyn Host, artist: ArtistLookup) -> Outcome<Vec<RelatedTrack>> {
        let Some(mbid) = usable_mbid(artist.musicbrainz_id.as_deref()) else {
            return Outcome::NotFound;
        };
        let Some(token) = cx.server_secret(TOKEN).filter(|token| !token.is_empty()) else {
            return Outcome::NotFound;
        };
        let url = format!(
            "{API}/1/popularity/top-recordings-for-artist/{}",
            percent_encode(mbid)
        );
        let request = authorized(HttpRequest::get(url), &token);
        let entries = match get::<Vec<TopRecording>>(cx, request).await {
            Outcome::Found(entries) => entries,
            Outcome::Unauthorized => {
                return Outcome::Failed {
                    reason: "ListenBrainz rejected the server's user token".to_owned(),
                };
            }
            outcome => return other(outcome, UNEXPECTED_DATA),
        };
        let tracks: Vec<RelatedTrack> = entries
            .into_iter()
            .filter(|entry| !entry.recording_name.is_empty() && !entry.artist_name.is_empty())
            .take(TOP_LIMIT)
            .map(|entry| RelatedTrack {
                title: entry.recording_name,
                artist: entry.artist_name,
                musicbrainz_recording_id: Some(entry.recording_mbid).filter(|id| !id.is_empty()),
            })
            .collect();
        if tracks.is_empty() {
            Outcome::NotFound
        } else {
            Outcome::Found(tracks)
        }
    }

    async fn similar_tracks(&self, cx: &dyn Host, track: TrackRef) -> Outcome<Vec<RelatedTrack>> {
        let Some(mbid) = usable_mbid(track.musicbrainz_recording_id.as_deref()) else {
            return Outcome::NotFound;
        };
        let url = format!(
            "{LABS}/similar-recordings/json?recording_mbids={}&algorithm={ALGORITHM}",
            percent_encode(mbid)
        );
        let mut entries = match get::<Vec<SimilarRecording>>(cx, HttpRequest::get(url)).await {
            Outcome::Found(entries) => entries,
            outcome => return other(outcome, UNEXPECTED_DATA),
        };
        entries.retain(|entry| {
            !entry.recording_mbid.is_empty()
                && !entry.recording_name.is_empty()
                && !entry.artist_credit_name.is_empty()
        });
        entries.sort_by(|left, right| {
            right
                .score
                .cmp(&left.score)
                .then_with(|| left.recording_mbid.cmp(&right.recording_mbid))
        });
        let mut seen = HashSet::new();
        entries.retain(|entry| seen.insert(entry.recording_mbid.clone()));
        let tracks: Vec<RelatedTrack> = entries
            .into_iter()
            .take(SIMILAR_LIMIT)
            .map(|entry| RelatedTrack {
                title: entry.recording_name,
                artist: entry.artist_credit_name,
                musicbrainz_recording_id: Some(entry.recording_mbid),
            })
            .collect();
        if tracks.is_empty() {
            Outcome::NotFound
        } else {
            Outcome::Found(tracks)
        }
    }
}

#[derive(serde::Deserialize)]
struct ValidateResponse {
    valid: bool,
    user_name: Option<String>,
}

#[async_trait]
impl AccountLinker for ListenBrainzConnector {
    async fn validate_token(&self, cx: &dyn Host, token: &str) -> Outcome<LinkedAccount> {
        let request = authorized(HttpRequest::get(format!("{API}/1/validate-token")), token);
        match cx.http(request).await {
            Outcome::Found(response) => match response.status {
                200 => {
                    let valid = response
                        .text()
                        .and_then(|body| serde_json::from_str::<ValidateResponse>(body).ok());
                    match valid {
                        Some(ValidateResponse {
                            valid: true,
                            user_name,
                        }) => Outcome::Found(LinkedAccount {
                            external_name: user_name,
                            credentials: token.to_owned(),
                        }),
                        Some(_) => Outcome::Unauthorized,
                        None => Outcome::Failed {
                            reason: "ListenBrainz returned an unreadable answer".to_owned(),
                        },
                    }
                }
                401 | 403 => Outcome::Unauthorized,
                status => Outcome::Failed {
                    reason: format!("ListenBrainz answered {status}"),
                },
            },
            outcome => other(outcome, UNEXPECTED_DATA),
        }
    }

    fn authorize_url(&self, _cx: &dyn Host, _state: &str, _callback: &str) -> Outcome<String> {
        Outcome::Failed {
            reason: "ListenBrainz links with a token".to_owned(),
        }
    }

    async fn complete_oauth(&self, _cx: &dyn Host, _code: &str) -> Outcome<LinkedAccount> {
        Outcome::Failed {
            reason: "ListenBrainz links with a token".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use claveso_connector::HttpMethod;

    use super::*;
    use crate::testing::{ScriptedHost, json};

    fn account() -> Account {
        Account {
            external_name: Some("alice".to_owned()),
            credentials: "token".to_owned(),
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
                musicbrainz_recording_id: Some("mbid".to_owned()),
                isrc: Some("ISRC123".to_owned()),
                track_number: Some(2),
            },
            listened_at_ms: 1_700_000_000_000,
            listened_ms: 120_000,
        }
    }

    #[test]
    fn manifest_is_well_formed() {
        let connector = ListenBrainzConnector::new();
        connector.manifest().validate().unwrap();
        assert!(connector.manifest().supports(Capability::Listens));
        assert!(connector.manifest().supports(Capability::ArtistMetadata));
        assert!(connector.manifest().supports(Capability::Similarity));
        assert!(!connector.manifest().supports(Capability::AlbumMetadata));
        assert!(
            connector
                .manifest()
                .network
                .allowed_hosts
                .contains(&"labs.api.listenbrainz.org".to_owned())
        );
    }

    #[tokio::test]
    async fn token_validation_returns_the_account_name() {
        let host = ScriptedHost::new(vec![json(200, r#"{"valid":true,"user_name":"alice"}"#)]);
        let linked = ListenBrainzConnector::new()
            .validate_token(&host, "token")
            .await;
        let Outcome::Found(linked) = linked else {
            panic!("expected a linked account");
        };
        assert_eq!(linked.external_name.as_deref(), Some("alice"));
        assert_eq!(linked.credentials, "token");
        let requests = host.take_requests();
        assert_eq!(requests[0].url, format!("{API}/1/validate-token"));
        assert_eq!(
            requests[0].headers,
            [("authorization".to_owned(), "Token token".to_owned())]
        );
    }

    #[tokio::test]
    async fn a_rejected_token_is_unauthorized() {
        let host = ScriptedHost::new(vec![json(401, "")]);
        assert_eq!(
            ListenBrainzConnector::new()
                .validate_token(&host, "token")
                .await,
            Outcome::Unauthorized
        );
    }

    #[tokio::test]
    async fn listens_are_imported_with_metadata() {
        let host = ScriptedHost::new(vec![json(200, r#"{"status":"ok"}"#)]);
        let outcome = ListenBrainzConnector::new()
            .submit(&host, &account(), &[listen()])
            .await;
        assert_eq!(
            outcome,
            Outcome::Found(ListenReport {
                accepted: 1,
                rejected: 0,
            })
        );

        let requests = host.take_requests();
        assert_eq!(requests[0].method, HttpMethod::Post);
        assert_eq!(requests[0].url, format!("{API}/1/submit-listens"));
        let body: serde_json::Value =
            serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(body["listen_type"], "import");
        assert_eq!(body["payload"][0]["listened_at"], 1_700_000_000);
        let metadata = &body["payload"][0]["track_metadata"];
        assert_eq!(metadata["artist_name"], "Artist");
        assert_eq!(metadata["track_name"], "Song");
        assert_eq!(metadata["release_name"], "Album");
        assert_eq!(metadata["additional_info"]["duration_ms"], 200_000);
        assert_eq!(metadata["additional_info"]["tracknumber"], 2);
        assert_eq!(metadata["additional_info"]["recording_mbid"], "mbid");
        assert_eq!(metadata["additional_info"]["isrc"], "ISRC123");
    }

    #[tokio::test]
    async fn now_playing_has_no_timestamp() {
        let host = ScriptedHost::new(vec![json(200, r#"{"status":"ok"}"#)]);
        let outcome = ListenBrainzConnector::new()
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
        let requests = host.take_requests();
        let body: serde_json::Value =
            serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(body["listen_type"], "playing_now");
        assert!(body["payload"][0].get("listened_at").is_none());
    }

    #[tokio::test]
    async fn a_permanent_rejection_does_not_retry_forever() {
        let host = ScriptedHost::new(vec![json(400, "")]);
        assert_eq!(
            ListenBrainzConnector::new()
                .submit(&host, &account(), &[listen()])
                .await,
            Outcome::Found(ListenReport {
                accepted: 0,
                rejected: 1,
            })
        );
    }

    fn titled(title: &str) -> Listen {
        let mut listen = listen();
        listen.track.title = title.to_owned();
        listen
    }

    fn sent_titles(request: &HttpRequest) -> Vec<String> {
        let body: serde_json::Value =
            serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        body["payload"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                entry["track_metadata"]["track_name"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }

    #[tokio::test]
    async fn one_bad_listen_no_longer_drops_its_batch() {
        let host = ScriptedHost::new(vec![
            json(400, ""),
            json(200, "{}"),
            json(400, ""),
            json(400, ""),
            json(200, "{}"),
        ]);
        let outcome = ListenBrainzConnector::new()
            .submit(
                &host,
                &account(),
                &[titled("a"), titled("bad"), titled("c")],
            )
            .await;
        assert_eq!(
            outcome,
            Outcome::Found(ListenReport {
                accepted: 2,
                rejected: 1,
            })
        );
        let sent: Vec<Vec<String>> = host.take_requests().iter().map(sent_titles).collect();
        assert_eq!(
            sent,
            [
                vec!["a", "bad", "c"],
                vec!["a"],
                vec!["bad", "c"],
                vec!["bad"],
                vec!["c"],
            ]
        );
    }

    #[tokio::test]
    async fn a_revoked_token_while_splitting_stops_the_batch() {
        let host = ScriptedHost::new(vec![json(400, ""), json(401, "")]);
        assert_eq!(
            ListenBrainzConnector::new()
                .submit(&host, &account(), &[titled("a"), titled("b")])
                .await,
            Outcome::Unauthorized
        );
        assert_eq!(host.take_requests().len(), 2);
    }

    #[tokio::test]
    async fn a_transient_client_error_is_retried() {
        let host = ScriptedHost::new(vec![json(408, "")]);
        assert!(matches!(
            ListenBrainzConnector::new()
                .submit(&host, &account(), &[listen()])
                .await,
            Outcome::Failed { .. }
        ));
    }

    fn artist_query(mbid: Option<&str>) -> ArtistQuery {
        ArtistQuery {
            name: "Radiohead".to_owned(),
            musicbrainz_id: mbid.map(ToOwned::to_owned),
        }
    }

    fn artist_lookup(mbid: Option<&str>) -> ArtistLookup {
        ArtistLookup {
            name: "Radiohead".to_owned(),
            musicbrainz_id: mbid.map(ToOwned::to_owned),
            isrcs: Vec::new(),
        }
    }

    #[tokio::test]
    async fn artist_links_come_from_the_musicbrainz_metadata() {
        let host = ScriptedHost::new(vec![json(
            200,
            r#"[{"artist_mbid":"artist-mbid","rels":{"official homepage":"https://example.invalid/band","wikidata":"x"}}]"#,
        )]);
        let connector = ListenBrainzConnector::new();
        let outcome = connector
            .metadata()
            .unwrap()
            .artist(&host, artist_query(Some("artist-mbid")))
            .await;
        assert_eq!(
            outcome,
            Outcome::Found(ArtistMetadata {
                musicbrainz_id: Some("artist-mbid".to_owned()),
                bio: None,
                url: Some("https://example.invalid/band".to_owned()),
                external_ids: Vec::new(),
            })
        );
        let requests = host.take_requests();
        assert_eq!(
            requests[0].url,
            "https://api.listenbrainz.org/1/metadata/artist/?artist_mbids=artist-mbid"
        );

        let host = ScriptedHost::new(vec![json(200, r#"[{"rels":{}}]"#)]);
        assert_eq!(
            connector
                .metadata()
                .unwrap()
                .artist(&host, artist_query(Some("artist-mbid")))
                .await,
            Outcome::NotFound
        );
    }

    #[tokio::test]
    async fn lookups_without_an_mbid_use_no_network() {
        let host = ScriptedHost::new(Vec::new());
        let connector = ListenBrainzConnector::new();
        let none = artist_query(None);
        assert_eq!(
            connector.metadata().unwrap().artist(&host, none).await,
            Outcome::NotFound
        );
        let none = Some("  ");
        assert_eq!(
            connector
                .similarity()
                .unwrap()
                .similar_artists(&host, artist_lookup(none))
                .await,
            Outcome::NotFound
        );
        let none = None;
        assert_eq!(
            connector
                .similarity()
                .unwrap()
                .top_tracks(&host, artist_lookup(none))
                .await,
            Outcome::NotFound
        );
        let mut track = listen().track;
        track.musicbrainz_recording_id = None;
        assert_eq!(
            connector
                .similarity()
                .unwrap()
                .similar_tracks(&host, track)
                .await,
            Outcome::NotFound
        );
        assert_eq!(host.take_requests(), Vec::<HttpRequest>::new());
    }

    #[tokio::test]
    async fn similar_lists_are_ranked_on_ties_and_deduplicated() {
        let host = ScriptedHost::new(vec![
            json(
                200,
                r#"[{"artist_mbid":"b","name":"B","score":10},
                    {"artist_mbid":"a","name":"A","score":20},
                    {"artist_mbid":"a","name":"A again","score":20},
                    {"artist_mbid":"c","name":"C","score":15},
                    {"artist_mbid":"a","name":"A lower","score":5},
                    {"artist_mbid":"","name":"No id","score":99},
                    {"artist_mbid":"c","name":"","score":50}]"#,
            ),
            json(
                200,
                r#"[{"recording_name":"Top","recording_mbid":"r1","artist_name":"Artist"},
                    {"recording_name":"","recording_mbid":"r2","artist_name":"Artist"},
                    {"recording_name":"Other","recording_mbid":"r3","artist_name":"Guest"}]"#,
            ),
            json(
                200,
                r#"[{"recording_mbid":"r2","recording_name":"Two","artist_credit_name":"A","score":5},
                    {"recording_mbid":"r1","recording_name":"One","artist_credit_name":"B","score":9},
                    {"recording_mbid":"r1","recording_name":"One","artist_credit_name":"B","score":9},
                    {"recording_mbid":"r3","recording_name":"Three","artist_credit_name":"C","score":9},
                    {"recording_mbid":"r1","recording_name":"One lower","artist_credit_name":"B","score":4},
                    {"recording_mbid":"r4","recording_name":"","artist_credit_name":"C","score":99}]"#,
            ),
            json(200, "[]"),
        ])
        .with_secret(TOKEN, "server-token");
        let connector = ListenBrainzConnector::new();
        let similarity = connector.similarity().unwrap();
        let mbid = Some("artist-mbid");
        let artists = similarity.similar_artists(&host, artist_lookup(mbid)).await;
        let Outcome::Found(artists) = artists else {
            panic!("expected similar artists");
        };
        let names: Vec<(&str, Option<&str>)> = artists
            .iter()
            .map(|artist| (artist.name.as_str(), artist.musicbrainz_id.as_deref()))
            .collect();
        assert_eq!(
            names,
            [("A", Some("a")), ("C", Some("c")), ("B", Some("b"))],
            "ranked by score, ties by id, duplicates and invalid entries dropped"
        );

        let top = similarity.top_tracks(&host, artist_lookup(mbid)).await;
        let Outcome::Found(top) = top else {
            panic!("expected top tracks");
        };
        let titles: Vec<&str> = top.iter().map(|track| track.title.as_str()).collect();
        assert_eq!(titles, ["Top", "Other"]);
        assert_eq!(top[0].musicbrainz_recording_id.as_deref(), Some("r1"));

        let mut track = listen().track;
        track.musicbrainz_recording_id = Some("rec-mbid".to_owned());
        let similar = similarity.similar_tracks(&host, track).await;
        let Outcome::Found(similar) = similar else {
            panic!("expected similar tracks");
        };
        let titles: Vec<(&str, &str, Option<&str>)> = similar
            .iter()
            .map(|track| {
                (
                    track.title.as_str(),
                    track.artist.as_str(),
                    track.musicbrainz_recording_id.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            titles,
            [
                ("One", "B", Some("r1")),
                ("Three", "C", Some("r3")),
                ("Two", "A", Some("r2"))
            ]
        );
        let requests = host.take_requests();
        let tokens: Vec<bool> = requests
            .iter()
            .map(|request| {
                request
                    .headers
                    .contains(&("authorization".to_owned(), "Token server-token".to_owned()))
            })
            .collect();
        assert_eq!(tokens, [false, true, false]);
        let urls: Vec<String> = requests.into_iter().map(|request| request.url).collect();
        assert_eq!(
            urls,
            [
                "https://labs.api.listenbrainz.org/similar-artists/json?artist_mbids=artist-mbid&algorithm=session_based_days_9000_session_300_contribution_5_threshold_15_limit_50_skip_30",
                "https://api.listenbrainz.org/1/popularity/top-recordings-for-artist/artist-mbid",
                "https://labs.api.listenbrainz.org/similar-recordings/json?recording_mbids=rec-mbid&algorithm=session_based_days_9000_session_300_contribution_5_threshold_15_limit_50_skip_30",
            ]
        );

        assert_eq!(
            similarity.similar_artists(&host, artist_lookup(mbid)).await,
            Outcome::NotFound
        );
    }

    #[tokio::test]
    async fn metadata_errors_are_reported_and_unreadable_answers_fail() {
        let host = ScriptedHost::new(vec![json(500, ""), json(200, "not json"), json(404, "{}")])
            .with_secret(TOKEN, "server-token");
        let connector = ListenBrainzConnector::new();
        let mbid = Some("artist-mbid");
        assert!(matches!(
            connector
                .metadata()
                .unwrap()
                .artist(&host, artist_query(mbid))
                .await,
            Outcome::Failed { .. }
        ));
        assert!(matches!(
            connector
                .similarity()
                .unwrap()
                .similar_artists(&host, artist_lookup(mbid))
                .await,
            Outcome::Failed { .. }
        ));
        assert_eq!(
            connector
                .similarity()
                .unwrap()
                .top_tracks(&host, artist_lookup(mbid))
                .await,
            Outcome::NotFound
        );
    }

    #[tokio::test]
    async fn top_tracks_need_a_token_and_report_a_rejected_one() {
        let connector = ListenBrainzConnector::new();
        let artist = || artist_lookup(Some("artist-mbid"));
        let without = ScriptedHost::new(Vec::new());
        assert_eq!(
            connector.top_tracks(&without, artist()).await,
            Outcome::NotFound
        );
        assert_eq!(without.take_requests().len(), 0);

        let rejected = ScriptedHost::new(vec![json(401, "")]).with_secret(TOKEN, "revoked");
        assert!(matches!(
            connector.top_tracks(&rejected, artist()).await,
            Outcome::Failed { reason } if reason.contains("token")
        ));
    }

    #[tokio::test]
    async fn retry_and_unauthorized_answers_are_reported() {
        let host = ScriptedHost::new(vec![json(429, ""), json(403, "")]);
        let connector = ListenBrainzConnector::new();
        let mbid = Some("artist-mbid");
        assert_eq!(
            connector
                .similarity()
                .unwrap()
                .similar_artists(&host, artist_lookup(mbid))
                .await,
            Outcome::RetryLater { after_secs: 60 }
        );
        assert_eq!(
            connector
                .similarity()
                .unwrap()
                .similar_artists(&host, artist_lookup(mbid))
                .await,
            Outcome::Unauthorized
        );
    }
}
