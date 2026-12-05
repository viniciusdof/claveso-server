//! Offline connector used by tests; it never touches the network unless asked.

use claveso_connector::{
    Account, AccountKind, AccountLinker, CONNECTOR_API_VERSION, Capability, ConfigField,
    ConfigFieldKind, ConfigOption, ConfigSchema, Connector, Host, HttpRequest, LinkedAccount,
    Listen, ListenReport, ListenSink, Lyrics, LyricsCandidate, LyricsQuery, LyricsSource, Manifest,
    NetworkPolicy, NowPlaying, Outcome, async_trait,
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
    pub fn new() -> Self {
        Self {
            manifest: Manifest {
                id: "fake".to_owned(),
                name: "Fake connector".to_owned(),
                version: "0.1.0".to_owned(),
                api_version: CONNECTOR_API_VERSION,
                description: "Offline connector used by tests.".to_owned(),
                homepage: None,
                capabilities: vec![Capability::Listens, Capability::Lyrics],
                network: NetworkPolicy {
                    allowed_hosts: vec!["example.invalid".to_owned()],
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

    fn account(&self) -> Option<&dyn AccountLinker> {
        Some(self)
    }
}

#[async_trait]
impl ListenSink for FakeConnector {
    async fn now_playing(
        &self,
        _cx: &dyn Host,
        _account: &Account,
        _now_playing: NowPlaying,
    ) -> Outcome<()> {
        Outcome::Found(())
    }

    async fn submit(
        &self,
        _cx: &dyn Host,
        _account: &Account,
        listens: &[Listen],
    ) -> Outcome<ListenReport> {
        Outcome::Found(ListenReport {
            accepted: listens.len(),
            rejected: 0,
        })
    }
}

#[async_trait]
impl LyricsSource for FakeConnector {
    async fn search(&self, _cx: &dyn Host, _query: LyricsQuery) -> Outcome<Vec<LyricsCandidate>> {
        Outcome::NotFound
    }

    async fn fetch(&self, _cx: &dyn Host, _remote_id: &str) -> Outcome<Lyrics> {
        Outcome::NotFound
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

    fn authorize_url(&self, state: &str, callback: &str) -> Outcome<String> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_is_well_formed() {
        let connector = FakeConnector::new();
        connector.manifest().validate().unwrap();
        assert!(connector.manifest().supports(Capability::Listens));
        assert!(connector.manifest().supports(Capability::Lyrics));
    }
}
