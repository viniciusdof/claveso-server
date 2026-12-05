//! The host services a connector may call.

use crate::http::{HttpRequest, HttpResponse};
use crate::outcome::Outcome;

/// The host context handed to every capability call.
#[async_trait::async_trait]
pub trait Host: Send + Sync {
    /// Sends a request through the network gate.
    async fn http(&self, request: HttpRequest) -> Outcome<HttpResponse>;

    /// The connector's validated server settings.
    fn server_config(&self) -> &serde_json::Value;

    /// A decrypted server-level secret, when one is stored under `key`.
    fn server_secret(&self, key: &str) -> Option<String>;

    /// Reads a cached value for this connector.
    async fn cache_get(&self, key: &str) -> Option<Vec<u8>>;

    /// Stores a value for this connector.
    async fn cache_put(&self, key: &str, value: Vec<u8>, ttl_secs: u64);

    /// Writes one line to the server log.
    fn log(&self, level: LogLevel, message: &str);
}

/// Log severity a connector may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    /// Recoverable problem.
    Warn,
    /// Unexpected problem.
    Error,
    /// Diagnostic detail.
    Debug,
}
