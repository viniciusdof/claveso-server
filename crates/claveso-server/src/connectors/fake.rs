//! Offline connector used by tests; it never touches the network unless asked.

use claveso_connector::{
    Account, AccountKind, AccountLinker, AlbumMetadata, AlbumQuery, ArtistArtworkSource,
    ArtistLookup, ArtistMetadata, ArtistQuery, ArtworkCandidate, ArtworkQuery, ArtworkSource,
    CONNECTOR_API_VERSION, Capability, ConfigField, ConfigFieldKind, ConfigOption, ConfigSchema,
    Connector, ExternalId, Host, HttpRequest, LinkedAccount, Listen, ListenReport, ListenSink,
    Lyrics, LyricsCandidate, LyricsQuery, LyricsSource, Manifest, MetadataSource, NetworkPolicy,
    NowPlaying, Outcome, RelatedTrack, SimilarArtist, SimilaritySource, TrackRef, async_trait,
};

/// Scripted, offline connector.
pub struct FakeConnector {
    manifest: Manifest,
}

impl Default for FakeConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeConnector {
    /// Builds the connector.
    #[must_use]
    #[allow(
        clippy::too_many_lines,
        reason = "one test connector covers every capability"
    )]
    pub fn new() -> Self {
        Self {
            manifest: Manifest {
                id: "fake".to_owned(),
                name: "Fake connector".to_owned(),
                version: "0.1.0".to_owned(),
                api_version: CONNECTOR_API_VERSION,
                description: "Offline connector used by tests.".to_owned(),
                homepage: None,
                capabilities: vec![
                    Capability::Listens,
                    Capability::Lyrics,
                    Capability::ArtistMetadata,
                    Capability::AlbumMetadata,
                    Capability::Artwork,
                    Capability::ArtistArtwork,
                    Capability::Similarity,
                ],
                network: NetworkPolicy {
                    allowed_hosts: vec!["example.invalid".to_owned()],
                    min_interval_ms: claveso_connector::MIN_REQUEST_INTERVAL_MS,
                },
                server_config: ConfigSchema {
                    fields: vec![
                        field(
                            "greeting",
                            "Greeting",
                            ConfigFieldKind::Text,
                            Some(serde_json::json!("hello")),
                        ),
                        field("token", "Server token", ConfigFieldKind::Secret, None),
                        field(
                            "enabled",
                            "Enabled flag",
                            ConfigFieldKind::Bool,
                            Some(serde_json::json!(true)),
                        ),
                        field(
                            "limit",
                            "Limit",
                            ConfigFieldKind::Integer {
                                min: Some(0),
                                max: Some(100),
                            },
                            Some(serde_json::json!(10)),
                        ),
                        field(
                            "mode",
                            "Mode",
                            ConfigFieldKind::Select {
                                options: vec![
                                    ConfigOption {
                                        value: "a".to_owned(),
                                        label: "Mode A".to_owned(),
                                    },
                                    ConfigOption {
                                        value: "b".to_owned(),
                                        label: "Mode B".to_owned(),
                                    },
                                ],
                            },
                            Some(serde_json::json!("a")),
                        ),
                        field("endpoint", "Endpoint", ConfigFieldKind::Url, None),
                        field(
                            "listen_outcome",
                            "Listen outcome",
                            ConfigFieldKind::Select {
                                options: vec![
                                    option("accepted", "Accepted"),
                                    option("retry", "Retry later"),
                                    option("unauthorized", "Unauthorized"),
                                    option("failed", "Failed"),
                                    option("not_found", "Not found"),
                                ],
                            },
                            Some(serde_json::json!("accepted")),
                        ),
                        field(
                            "now_playing",
                            "Now playing outcome",
                            ConfigFieldKind::Select {
                                options: vec![
                                    option("found", "Found"),
                                    option("unauthorized", "Unauthorized"),
                                ],
                            },
                            Some(serde_json::json!("found")),
                        ),
                        field(
                            "lyrics",
                            "Lyrics",
                            ConfigFieldKind::Select {
                                options: vec![
                                    option("not_found", "Not found"),
                                    option("found", "Found"),
                                    option("low_score", "Low score"),
                                    option("hostile", "Hostile body"),
                                    option("retry", "Retry later"),
                                    option("failed", "Failed"),
                                ],
                            },
                            Some(serde_json::json!("not_found")),
                        ),
                        field(
                            "artist_meta",
                            "Artist metadata",
                            ConfigFieldKind::Select {
                                options: vec![
                                    option("found", "Found"),
                                    option("not_found", "Not found"),
                                    option("retry", "Retry later"),
                                ],
                            },
                            Some(serde_json::json!("found")),
                        ),
                        field(
                            "album_meta",
                            "Album metadata",
                            ConfigFieldKind::Select {
                                options: vec![
                                    option("found", "Found"),
                                    option("not_found", "Not found"),
                                    option("retry", "Retry later"),
                                ],
                            },
                            Some(serde_json::json!("found")),
                        ),
                        field(
                            "artwork",
                            "Artwork",
                            ConfigFieldKind::Select {
                                options: vec![
                                    option("not_found", "Not found"),
                                    option("found", "Found"),
                                    option("retry", "Retry later"),
                                ],
                            },
                            Some(serde_json::json!("not_found")),
                        ),
                        field(
                            "artist_artwork",
                            "Artist images",
                            ConfigFieldKind::Select {
                                options: vec![
                                    option("not_found", "Not found"),
                                    option("found", "Found"),
                                    option("retry", "Retry later"),
                                ],
                            },
                            Some(serde_json::json!("not_found")),
                        ),
                        field(
                            "similarity",
                            "Similar artists and tracks",
                            ConfigFieldKind::Select {
                                options: vec![
                                    option("not_found", "Not found"),
                                    option("found", "Found"),
                                    option("retry", "Retry later"),
                                ],
                            },
                            Some(serde_json::json!("not_found")),
                        ),
                    ],
                },
                user_config: ConfigSchema {
                    fields: vec![field(
                        "tag_uploads",
                        "Tag uploads",
                        ConfigFieldKind::Bool,
                        Some(serde_json::json!(true)),
                    )],
                },
                account: AccountKind::Token {
                    help: "Paste any token, or `offline` to skip the network.".to_owned(),
                },
            },
        }
    }
}

fn field(
    key: &str,
    label: &str,
    kind: ConfigFieldKind,
    default: Option<serde_json::Value>,
) -> ConfigField {
    ConfigField {
        key: key.to_owned(),
        label: label.to_owned(),
        help: None,
        kind,
        required: false,
        default,
    }
}

fn option(value: &str, label: &str) -> ConfigOption {
    ConfigOption {
        value: value.to_owned(),
        label: label.to_owned(),
    }
}

impl Connector for FakeConnector {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn listens(&self) -> Option<&dyn ListenSink> {
        Some(self)
    }

    fn lyrics(&self) -> Option<&dyn LyricsSource> {
        Some(self)
    }

    fn metadata(&self) -> Option<&dyn MetadataSource> {
        Some(self)
    }

    fn artwork(&self) -> Option<&dyn ArtworkSource> {
        Some(self)
    }

    fn artist_artwork(&self) -> Option<&dyn ArtistArtworkSource> {
        Some(self)
    }

    fn similarity(&self) -> Option<&dyn SimilaritySource> {
        Some(self)
    }

    fn account(&self) -> Option<&dyn AccountLinker> {
        Some(self)
    }
}

fn similarity<T>(cx: &dyn Host, found: impl FnOnce() -> Vec<T>) -> Outcome<Vec<T>> {
    match cx.server_config()["similarity"].as_str() {
        Some("retry") => Outcome::RetryLater { after_secs: 30 },
        Some("found") => Outcome::Found(found()),
        _ => Outcome::NotFound,
    }
}

fn related_tracks() -> Vec<RelatedTrack> {
    ["Not Owned", "Déjà Vu (feat. Guest)", "Second"]
        .map(|title| RelatedTrack {
            title: title.to_owned(),
            artist: "OTHER ARTIST".to_owned(),
            musicbrainz_recording_id: None,
        })
        .into()
}

#[async_trait]
impl SimilaritySource for FakeConnector {
    async fn similar_artists(
        &self,
        cx: &dyn Host,
        _artist: ArtistLookup,
    ) -> Outcome<Vec<SimilarArtist>> {
        similarity(cx, || {
            ["Not Owned", "Other-Artist"]
                .map(|name| SimilarArtist {
                    name: name.to_owned(),
                    musicbrainz_id: None,
                })
                .into()
        })
    }

    async fn top_tracks(&self, cx: &dyn Host, _artist: ArtistLookup) -> Outcome<Vec<RelatedTrack>> {
        similarity(cx, related_tracks)
    }

    async fn similar_tracks(&self, cx: &dyn Host, _track: TrackRef) -> Outcome<Vec<RelatedTrack>> {
        similarity(cx, related_tracks)
    }
}

#[async_trait]
impl ListenSink for FakeConnector {
    async fn now_playing(
        &self,
        cx: &dyn Host,
        _account: &Account,
        _now_playing: NowPlaying,
    ) -> Outcome<()> {
        match cx.server_config()["now_playing"].as_str() {
            Some("unauthorized") => Outcome::Unauthorized,
            _ => Outcome::Found(()),
        }
    }

    async fn submit(
        &self,
        cx: &dyn Host,
        _account: &Account,
        listens: &[Listen],
    ) -> Outcome<ListenReport> {
        match cx.server_config()["listen_outcome"].as_str() {
            Some("retry") => Outcome::RetryLater { after_secs: 30 },
            Some("unauthorized") => Outcome::Unauthorized,
            Some("failed") => Outcome::Failed {
                reason: "scripted failure".to_owned(),
            },
            Some("not_found") => Outcome::NotFound,
            _ => Outcome::Found(ListenReport {
                accepted: listens.len(),
                rejected: 0,
            }),
        }
    }
}

#[async_trait]
impl LyricsSource for FakeConnector {
    async fn search(&self, cx: &dyn Host, query: LyricsQuery) -> Outcome<Vec<LyricsCandidate>> {
        match cx.server_config()["lyrics"].as_str() {
            Some("retry") => Outcome::RetryLater { after_secs: 30 },
            Some("failed") => Outcome::Failed {
                reason: "scripted failure".to_owned(),
            },
            Some("found" | "hostile") => Outcome::Found(vec![LyricsCandidate {
                remote_id: "fake-1".to_owned(),
                title: query.title,
                artist: query.artist,
                synced: true,
                score: 100,
            }]),
            Some("low_score") => Outcome::Found(vec![LyricsCandidate {
                remote_id: "fake-low".to_owned(),
                title: query.title,
                artist: query.artist,
                synced: true,
                score: 10,
            }]),
            _ => Outcome::NotFound,
        }
    }

    async fn fetch(&self, cx: &dyn Host, _remote_id: &str) -> Outcome<Lyrics> {
        match cx.server_config()["lyrics"].as_str() {
            Some("retry") => Outcome::RetryLater { after_secs: 30 },
            Some("failed") => Outcome::Failed {
                reason: "scripted failure".to_owned(),
            },
            Some("found") => Outcome::Found(Lyrics {
                body: "[00:01.00]Fake line\n[00:04.00]Second line\n".to_owned(),
                synced: true,
            }),
            Some("hostile") => Outcome::Found(Lyrics {
                body: format!("{}{}\n", "[00:01.00]".repeat(50), "x".repeat(100_000)),
                synced: true,
            }),
            _ => Outcome::NotFound,
        }
    }
}

#[async_trait]
impl AccountLinker for FakeConnector {
    async fn validate_token(&self, cx: &dyn Host, token: &str) -> Outcome<LinkedAccount> {
        if token == "offline" {
            return linked(token);
        }
        match cx
            .http(HttpRequest::get("https://example.invalid/validate"))
            .await
        {
            Outcome::Found(response) if response.status == 200 => linked(token),
            Outcome::Found(response) if response.status == 401 => Outcome::Unauthorized,
            Outcome::Found(response) => Outcome::Failed {
                reason: format!("validation answered {}", response.status),
            },
            Outcome::NotFound => Outcome::NotFound,
            Outcome::RetryLater { after_secs } => Outcome::RetryLater { after_secs },
            Outcome::Unauthorized => Outcome::Unauthorized,
            Outcome::Failed { reason } => Outcome::Failed { reason },
        }
    }

    fn authorize_url(&self, _cx: &dyn Host, state: &str, callback: &str) -> Outcome<String> {
        Outcome::Found(format!(
            "https://example.invalid/authorize?state={state}&callback={callback}"
        ))
    }

    async fn complete_oauth(&self, _cx: &dyn Host, code: &str) -> Outcome<LinkedAccount> {
        linked(&format!("oauth:{code}"))
    }
}

fn linked(credentials: &str) -> Outcome<LinkedAccount> {
    Outcome::Found(LinkedAccount {
        external_name: Some("fake".to_owned()),
        credentials: credentials.to_owned(),
    })
}

/// OAuth-only connector used to test linking without a network.
pub struct OAuthFakeConnector {
    manifest: Manifest,
}

impl Default for OAuthFakeConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl OAuthFakeConnector {
    #[must_use]
    pub fn new() -> Self {
        Self {
            manifest: Manifest {
                id: "oauth-fake".to_owned(),
                name: "OAuth fake".to_owned(),
                version: "0.1.0".to_owned(),
                api_version: CONNECTOR_API_VERSION,
                description: "OAuth connector used by tests.".to_owned(),
                homepage: None,
                capabilities: Vec::new(),
                network: NetworkPolicy {
                    allowed_hosts: Vec::new(),
                    min_interval_ms: claveso_connector::MIN_REQUEST_INTERVAL_MS,
                },
                server_config: ConfigSchema { fields: Vec::new() },
                user_config: ConfigSchema { fields: Vec::new() },
                account: AccountKind::OAuth,
            },
        }
    }
}

impl Connector for OAuthFakeConnector {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn account(&self) -> Option<&dyn AccountLinker> {
        Some(self)
    }
}

#[async_trait]
impl AccountLinker for OAuthFakeConnector {
    async fn validate_token(&self, _cx: &dyn Host, _token: &str) -> Outcome<LinkedAccount> {
        Outcome::Failed {
            reason: "OAuth fake links with OAuth".to_owned(),
        }
    }

    fn authorize_url(&self, _cx: &dyn Host, state: &str, _callback: &str) -> Outcome<String> {
        Outcome::Found(format!("https://example.invalid/authorize/{state}"))
    }

    async fn complete_oauth(&self, _cx: &dyn Host, code: &str) -> Outcome<LinkedAccount> {
        Outcome::Found(LinkedAccount {
            external_name: Some("oauth-fake".to_owned()),
            credentials: format!("oauth:{code}"),
        })
    }
}

#[async_trait]
impl MetadataSource for FakeConnector {
    async fn artist(&self, cx: &dyn Host, query: ArtistQuery) -> Outcome<ArtistMetadata> {
        match cx.server_config()["artist_meta"].as_str() {
            Some("retry") => Outcome::RetryLater { after_secs: 30 },
            Some("not_found") => Outcome::NotFound,
            _ => Outcome::Found(ArtistMetadata {
                musicbrainz_id: Some("artist-mbid".to_owned()),
                bio: Some("Fake bio".to_owned()),
                url: Some("https://example.invalid/artist".to_owned()),
                external_ids: vec![ExternalId {
                    namespace: "fake".to_owned(),
                    value: query.name,
                }],
            }),
        }
    }

    async fn album(&self, cx: &dyn Host, query: AlbumQuery) -> Outcome<AlbumMetadata> {
        match cx.server_config()["album_meta"].as_str() {
            Some("retry") => Outcome::RetryLater { after_secs: 30 },
            Some("not_found") => Outcome::NotFound,
            _ => Outcome::Found(AlbumMetadata {
                musicbrainz_release_id: Some("album-mbid".to_owned()),
                musicbrainz_release_group_id: Some("group-mbid".to_owned()),
                description: Some("Fake description".to_owned()),
                url: Some("https://example.invalid/album".to_owned()),
                external_ids: vec![ExternalId {
                    namespace: "fake".to_owned(),
                    value: format!("{}:{}", query.artist, query.title),
                }],
            }),
        }
    }
}

#[async_trait]
impl ArtworkSource for FakeConnector {
    async fn album_artwork(
        &self,
        cx: &dyn Host,
        _query: ArtworkQuery,
    ) -> Outcome<Vec<ArtworkCandidate>> {
        match cx.server_config()["artwork"].as_str() {
            Some("retry") => Outcome::RetryLater { after_secs: 30 },
            Some("found") => Outcome::Found(vec![ArtworkCandidate {
                url: "https://example.invalid/cover.jpg".to_owned(),
                score: 100,
            }]),
            _ => Outcome::NotFound,
        }
    }
}

#[async_trait]
impl ArtistArtworkSource for FakeConnector {
    async fn artist_images(
        &self,
        cx: &dyn Host,
        _query: ArtistLookup,
    ) -> Outcome<Vec<ArtworkCandidate>> {
        match cx.server_config()["artist_artwork"].as_str() {
            Some("retry") => Outcome::RetryLater { after_secs: 30 },
            Some("found") => Outcome::Found(vec![ArtworkCandidate {
                url: "https://example.invalid/artist.jpg".to_owned(),
                score: 100,
            }]),
            _ => Outcome::NotFound,
        }
    }
}
