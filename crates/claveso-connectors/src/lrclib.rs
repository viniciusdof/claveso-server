//! LRCLIB: community lyrics, synced or plain.

use claveso_connector::{
    CONNECTOR_API_VERSION, Capability, ConfigSchema, Connector, Host, HttpRequest, Lyrics,
    LyricsCandidate, LyricsQuery, LyricsSource, Manifest, NetworkPolicy, Outcome, async_trait,
};
use serde::{Deserialize, Serialize};

const API: &str = "https://lrclib.net";
const CACHE_TTL_SECS: u64 = 3600;

/// Fetches lyrics from LRCLIB.
pub struct LrclibConnector {
    manifest: Manifest,
}

impl Default for LrclibConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl LrclibConnector {
    /// Builds the connector.
    #[must_use]
    pub fn new() -> Self {
        Self {
            manifest: Manifest {
                id: "lrclib".to_owned(),
                name: "LRCLIB".to_owned(),
                version: "0.1.0".to_owned(),
                api_version: CONNECTOR_API_VERSION,
                description: "Community lyrics, synced or plain.".to_owned(),
                homepage: Some("https://lrclib.net".to_owned()),
                capabilities: vec![Capability::Lyrics],
                network: NetworkPolicy {
                    allowed_hosts: vec!["lrclib.net".to_owned()],
                },
                server_config: ConfigSchema { fields: Vec::new() },
                user_config: ConfigSchema { fields: Vec::new() },
                account: claveso_connector::AccountKind::None,
            },
        }
    }
}

impl Connector for LrclibConnector {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn lyrics(&self) -> Option<&dyn LyricsSource> {
        Some(self)
    }
}

#[derive(Deserialize)]
struct Record {
    id: Option<i64>,
    #[serde(rename = "trackName")]
    track_name: String,
    #[serde(rename = "artistName")]
    artist_name: String,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(rename = "syncedLyrics", default)]
    synced_lyrics: Option<String>,
    #[serde(rename = "plainLyrics", default)]
    plain_lyrics: Option<String>,
}

impl Record {
    fn into_candidate(self, wanted_ms: i64) -> Option<LyricsCandidate> {
        let id = self.id?;
        let synced = self
            .synced_lyrics
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty());
        Some(LyricsCandidate {
            remote_id: id.to_string(),
            title: self.track_name,
            artist: self.artist_name,
            synced,
            score: score(self.duration, wanted_ms, synced),
        })
    }
}

/// Synced lines first, else plain lines.
fn preferred(record: &Record) -> Option<(String, bool)> {
    if let Some(body) = record
        .synced_lyrics
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        return Some((body.to_owned(), true));
    }
    record
        .plain_lyrics
        .as_deref()
        .filter(|text| !text.trim().is_empty())
        .map(|body| (body.to_owned(), false))
}

#[derive(Serialize, Deserialize)]
struct CachedLyrics {
    body: String,
    synced: bool,
}

fn cache_key(remote_id: &str) -> String {
    format!("lyrics:{remote_id}")
}

#[allow(
    clippy::cast_precision_loss,
    reason = "a track duration in milliseconds is exact in an f64"
)]
fn score(duration: Option<f64>, wanted_ms: i64, synced: bool) -> u8 {
    let base = match duration {
        Some(seconds) if (seconds * 1000.0 - wanted_ms as f64).abs() <= 2500.0 => 90,
        Some(seconds) if (seconds * 1000.0 - wanted_ms as f64).abs() <= 5000.0 => 70,
        _ => 50,
    };
    base + if synced { 10 } else { 0 }
}

fn encode(value: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

fn unexpected(status: u16) -> Outcome<Lyrics> {
    Outcome::Failed {
        reason: format!("LRCLIB answered {status}"),
    }
}

#[async_trait]
impl LyricsSource for LrclibConnector {
    async fn search(&self, cx: &dyn Host, query: LyricsQuery) -> Outcome<Vec<LyricsCandidate>> {
        let mut url = format!(
            "{API}/api/search?track_name={}&artist_name={}",
            encode(&query.title),
            encode(&query.artist)
        );
        if let Some(album) = &query.album {
            url.push_str("&album_name=");
            url.push_str(&encode(album));
        }
        let outcome = cx.http(HttpRequest::get(url)).await;
        let records: Vec<Record> = match outcome {
            Outcome::Found(response) if response.status == 200 => {
                match response
                    .text()
                    .and_then(|body| serde_json::from_str::<Vec<Record>>(body).ok())
                {
                    Some(records) => records,
                    None => {
                        return Outcome::Failed {
                            reason: "LRCLIB returned unreadable lyrics".to_owned(),
                        };
                    }
                }
            }
            Outcome::Found(response) => {
                return match response.status {
                    401 | 403 => Outcome::Unauthorized,
                    404 => Outcome::NotFound,
                    status => Outcome::Failed {
                        reason: format!("LRCLIB answered {status}"),
                    },
                };
            }
            Outcome::NotFound => return Outcome::NotFound,
            Outcome::RetryLater { after_secs } => return Outcome::RetryLater { after_secs },
            Outcome::Unauthorized => return Outcome::Unauthorized,
            Outcome::Failed { reason } => return Outcome::Failed { reason },
        };
        let candidates: Vec<LyricsCandidate> = {
            let mut candidates = Vec::new();
            for record in records {
                if let Some(id) = record.id
                    && let Some((body, synced)) = preferred(&record)
                    && let Ok(bytes) = serde_json::to_vec(&CachedLyrics { body, synced })
                {
                    cx.cache_put(&cache_key(&id.to_string()), bytes, CACHE_TTL_SECS)
                        .await;
                }
                if let Some(candidate) = record.into_candidate(query.duration_ms) {
                    candidates.push(candidate);
                }
            }
            candidates
        };
        if candidates.is_empty() {
            Outcome::NotFound
        } else {
            Outcome::Found(candidates)
        }
    }

    async fn fetch(&self, cx: &dyn Host, remote_id: &str) -> Outcome<Lyrics> {
        if let Some(bytes) = cx.cache_get(&cache_key(remote_id)).await
            && let Ok(cached) = serde_json::from_slice::<CachedLyrics>(&bytes)
        {
            return Outcome::Found(Lyrics {
                body: cached.body,
                synced: cached.synced,
            });
        }
        let url = format!("{API}/api/get/{}", encode(remote_id));
        match cx.http(HttpRequest::get(url)).await {
            Outcome::Found(response) if response.status == 200 => {
                let record: Record = match response
                    .text()
                    .and_then(|body| serde_json::from_str::<Record>(body).ok())
                {
                    Some(record) => record,
                    None => {
                        return Outcome::Failed {
                            reason: "LRCLIB returned unreadable lyrics".to_owned(),
                        };
                    }
                };
                if let Some((body, synced)) = preferred(&record) {
                    return Outcome::Found(Lyrics { body, synced });
                }
                Outcome::NotFound
            }
            Outcome::Found(response) => match response.status {
                401 | 403 => Outcome::Unauthorized,
                404 => Outcome::NotFound,
                status => unexpected(status),
            },
            Outcome::NotFound => Outcome::NotFound,
            Outcome::RetryLater { after_secs } => Outcome::RetryLater { after_secs },
            Outcome::Unauthorized => Outcome::Unauthorized,
            Outcome::Failed { reason } => Outcome::Failed { reason },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{ScriptedHost, json};

    #[test]
    fn manifest_is_well_formed() {
        let connector = LrclibConnector::new();
        connector.manifest().validate().unwrap();
        assert!(connector.manifest().supports(Capability::Lyrics));
    }

    #[tokio::test]
    async fn search_maps_records_and_encodes_the_query() {
        let host = ScriptedHost::new(vec![json(
            200,
            r#"[{"id":7,"trackName":"My Song","artistName":"The Artist",
                 "duration":200.0,"syncedLyrics":"[00:01.00]x","plainLyrics":"x"},
                {"id":8,"trackName":"My Song","artistName":"The Artist",
                 "duration":400.0,"plainLyrics":"y"}]"#,
        )]);
        let outcome = LrclibConnector::new()
            .search(
                &host,
                LyricsQuery {
                    title: "My Song".to_owned(),
                    artist: "The Artist".to_owned(),
                    album: Some("The Album".to_owned()),
                    duration_ms: 200_000,
                },
            )
            .await;
        let Outcome::Found(candidates) = outcome else {
            panic!("expected candidates");
        };
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].remote_id, "7");
        assert!(candidates[0].synced);
        assert_eq!(candidates[0].score, 100);
        assert_eq!(candidates[1].remote_id, "8");
        assert!(!candidates[1].synced);
        assert_eq!(candidates[1].score, 50);

        let requests = host.take_requests();
        assert_eq!(
            requests[0].url,
            format!(
                "{API}/api/search?track_name=My%20Song&artist_name=The%20Artist&album_name=The%20Album"
            )
        );
    }

    #[tokio::test]
    async fn fetch_prefers_synced_lines() {
        let host = ScriptedHost::new(vec![json(
            200,
            r#"{"id":7,"trackName":"Song","artistName":"Artist",
                 "syncedLyrics":"[00:01.00]Synced","plainLyrics":"Plain"}"#,
        )]);
        assert_eq!(
            LrclibConnector::new().fetch(&host, "7").await,
            Outcome::Found(Lyrics {
                body: "[00:01.00]Synced".to_owned(),
                synced: true,
            })
        );
        assert_eq!(host.take_requests()[0].url, format!("{API}/api/get/7"));
    }

    #[tokio::test]
    async fn fetch_falls_back_to_plain_and_then_not_found() {
        let host = ScriptedHost::new(vec![json(
            200,
            r#"{"id":7,"trackName":"Song","artistName":"Artist",
                 "syncedLyrics":null,"plainLyrics":"Plain"}"#,
        )]);
        assert_eq!(
            LrclibConnector::new().fetch(&host, "7").await,
            Outcome::Found(Lyrics {
                body: "Plain".to_owned(),
                synced: false,
            })
        );

        let missing = ScriptedHost::new(vec![json(404, "")]);
        assert_eq!(
            LrclibConnector::new().fetch(&missing, "7").await,
            Outcome::NotFound
        );
    }

    #[tokio::test]
    async fn an_empty_search_is_not_found() {
        let host = ScriptedHost::new(vec![json(200, "[]")]);
        assert_eq!(
            LrclibConnector::new()
                .search(
                    &host,
                    LyricsQuery {
                        title: "Song".to_owned(),
                        artist: "Artist".to_owned(),
                        album: None,
                        duration_ms: 200_000,
                    },
                )
                .await,
            Outcome::NotFound
        );
    }

    #[tokio::test]
    async fn fetch_reuses_the_lyrics_from_search() {
        let host = ScriptedHost::new(vec![json(
            200,
            r#"[{"id":7,"trackName":"Song","artistName":"Artist",
                 "duration":200.0,"syncedLyrics":"[00:01.00]Cached","plainLyrics":null}]"#,
        )]);
        let connector = LrclibConnector::new();
        connector
            .search(
                &host,
                LyricsQuery {
                    title: "Song".to_owned(),
                    artist: "Artist".to_owned(),
                    album: None,
                    duration_ms: 200_000,
                },
            )
            .await;
        assert_eq!(
            connector.fetch(&host, "7").await,
            Outcome::Found(Lyrics {
                body: "[00:01.00]Cached".to_owned(),
                synced: true,
            })
        );
        assert_eq!(
            host.take_requests().len(),
            1,
            "fetch did not call the service again"
        );
    }
}
