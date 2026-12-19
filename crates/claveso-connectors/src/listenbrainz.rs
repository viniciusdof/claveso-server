//! `ListenBrainz`: listens and now playing.

use claveso_connector::{
    Account, AccountKind, AccountLinker, CONNECTOR_API_VERSION, Capability, ConfigSchema,
    Connector, Host, HttpRequest, LinkedAccount, Listen, ListenReport, ListenSink, Manifest,
    NetworkPolicy, NowPlaying, Outcome, TrackRef, async_trait,
};
use serde::Serialize;

const API: &str = "https://api.listenbrainz.org";
const UNEXPECTED_DATA: &str = "ListenBrainz returned data where none was expected";

/// Sends listens and now playing to `ListenBrainz`.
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
                description: "Sends your listens and now playing to ListenBrainz.".to_owned(),
                homepage: Some("https://listenbrainz.org".to_owned()),
                capabilities: vec![Capability::Listens],
                network: NetworkPolicy {
                    allowed_hosts: vec!["api.listenbrainz.org".to_owned()],
                    min_interval_ms: 200,
                },
                server_config: ConfigSchema { fields: Vec::new() },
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
}
