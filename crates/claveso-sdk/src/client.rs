//! SDK client and builder.

use claveso_protocol::API_VERSION;

use crate::SdkError;

/// Builder for [`Client`].
#[derive(Debug, Clone)]
pub struct ClientBuilder {
    base_url: String,
    token: Option<String>,
}

impl ClientBuilder {
    /// Creates a builder for `base_url`.
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            token: None,
        }
    }

    /// Sets the Bearer token.
    #[must_use]
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    /// Validates configuration and builds a [`Client`].
    ///
    /// # Errors
    ///
    /// Returns [`SdkError::InvalidBaseUrl`] if `base_url` is invalid.
    pub fn build(self) -> Result<Client, SdkError> {
        let trimmed = self.base_url.trim().trim_end_matches('/');
        let (scheme, rest) = if trimmed
            .as_bytes()
            .get(..8)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"https://"))
        {
            ("https://", &trimmed[8..])
        } else if trimmed
            .as_bytes()
            .get(..7)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"http://"))
        {
            ("http://", &trimmed[7..])
        } else {
            return Err(SdkError::InvalidBaseUrl(self.base_url));
        };

        if rest.is_empty() || rest.starts_with('/') || rest.chars().any(char::is_whitespace) {
            return Err(SdkError::InvalidBaseUrl(self.base_url));
        }

        Ok(Client {
            base_url: format!("{scheme}{rest}"),
            token: self.token,
        })
    }
}

/// Claveso API and Connect client.
#[derive(Debug, Clone)]
pub struct Client {
    base_url: String,
    token: Option<String>,
}

impl Client {
    /// Returns a [`ClientBuilder`] for `base_url`.
    #[must_use]
    pub fn builder(base_url: impl Into<String>) -> ClientBuilder {
        ClientBuilder::new(base_url)
    }

    /// Normalized server base URL.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Returns `true` if a token is set.
    #[must_use]
    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }

    /// Returns the `/api/v1/info` URL.
    #[must_use]
    pub fn info_url(&self) -> String {
        format!("{}/api/{API_VERSION}/info", self.base_url)
    }

    /// Returns the `/ws/v1/connect` URL.
    #[must_use]
    pub fn connect_ws_url(&self) -> String {
        let ws_base = if let Some(rest) = self.base_url.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = self.base_url.strip_prefix("http://") {
            format!("ws://{rest}")
        } else {
            self.base_url.clone()
        };
        format!("{ws_base}/ws/{API_VERSION}/connect")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_normalizes_urls() {
        let client = Client::builder("https://music.example.com/")
            .with_token("secret-token")
            .build()
            .unwrap();

        assert_eq!(client.base_url(), "https://music.example.com");
        assert!(client.has_token());
        assert_eq!(client.info_url(), "https://music.example.com/api/v1/info");
        assert_eq!(
            client.connect_ws_url(),
            "wss://music.example.com/ws/v1/connect"
        );
    }

    #[test]
    fn converts_http_to_ws_for_connect() {
        let client = Client::builder("http://localhost:8080").build().unwrap();
        assert!(!client.has_token());
        assert_eq!(client.connect_ws_url(), "ws://localhost:8080/ws/v1/connect");
    }

    #[test]
    fn rejects_invalid_base_urls() {
        assert!(matches!(
            Client::builder("ftp://example.com").build(),
            Err(SdkError::InvalidBaseUrl(_))
        ));
        assert!(matches!(
            Client::builder("https://").build(),
            Err(SdkError::InvalidBaseUrl(_))
        ));
        assert!(matches!(
            Client::builder("https://music example.com").build(),
            Err(SdkError::InvalidBaseUrl(_))
        ));
    }

    #[test]
    fn normalizes_uppercase_scheme() {
        let client = Client::builder("HTTPS://music.example.com/")
            .build()
            .unwrap();
        assert_eq!(client.base_url(), "https://music.example.com");
        assert_eq!(
            client.connect_ws_url(),
            "wss://music.example.com/ws/v1/connect"
        );
    }
}
