use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file {path}: {source}")]
    ReadFile {
        path: PathBuf,

        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse TOML configuration: {0}")]
    ParseToml(#[from] toml::de::Error),

    #[error("invalid environment variable {key}={value:?}: {reason}")]
    InvalidEnv {
        key: &'static str,

        value: String,

        reason: String,
    },
}

#[derive(Debug, Error)]
pub enum TelemetryError {
    #[error("invalid log filter directive: {0}")]
    InvalidFilter(String),

    #[error("failed to install tracing subscriber: {0}")]
    InitSubscriber(String),

    #[cfg(feature = "otel")]
    #[error("failed to initialize OpenTelemetry exporter: {0}")]
    OtelExporter(String),
}

#[derive(Debug, Error)]
pub enum ServerError {
    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    Telemetry(#[from] TelemetryError),

    #[error("invalid CORS origin {origin:?}: {reason}")]
    InvalidCorsOrigin { origin: String, reason: String },

    #[error("HTTP server I/O error: {0}")]
    Io(#[from] std::io::Error),
}
