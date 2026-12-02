//! SDK error types.

use std::time::Duration;

use claveso_protocol::{ApiError, ApiErrorResponse};
use reqwest::{Response, header};
use thiserror::Error;
use tokio_tungstenite::tungstenite;

/// SDK error.
#[derive(Debug, Error)]
pub enum SdkError {
    /// Invalid server base URL.
    #[error("invalid server base URL: {0}")]
    InvalidBaseUrl(String),

    /// The request did not complete or the response could not be decoded.
    #[error("request failed: {0}")]
    Transport(#[from] reqwest::Error),

    /// The Connect WebSocket could not be opened.
    #[error("connect failed: {0}")]
    WebSocket(#[from] Box<tungstenite::Error>),

    /// The Connect session is not connected right now.
    #[error("not connected to the session")]
    Disconnected,

    /// The server refused a Connect command.
    #[error("command rejected ({code}): {message}")]
    Rejected {
        /// Machine-readable reason, such as `stale_seq`.
        code: String,
        /// Human-readable reason.
        message: String,
    },

    /// Missing, invalid or revoked token, or wrong credentials.
    #[error("unauthorized: {}", .0.message)]
    Unauthorized(ApiError),

    /// The resource does not exist or the user cannot see it.
    #[error("not found: {}", .0.message)]
    NotFound(ApiError),

    /// The server rejected the input; see `details`.
    #[error("invalid request: {}", .0.message)]
    Validation(ApiError),

    /// Too many attempts; retry after `retry_after`.
    #[error("rate limited: {}", error.message)]
    RateLimited {
        /// Error payload.
        error: ApiError,
        /// Time to wait before retrying.
        retry_after: Option<Duration>,
    },

    /// Any other error response.
    #[error("server returned {status}: {}", error.message)]
    Api {
        /// HTTP status code.
        status: u16,
        /// Error payload.
        error: ApiError,
    },
}

impl SdkError {
    pub(crate) async fn from_response(response: Response) -> Self {
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok()?.parse().ok())
            .map(Duration::from_secs);
        let body = response.bytes().await.unwrap_or_default();
        Self::from_status(status, &body, retry_after)
    }

    pub(crate) fn from_websocket(err: tungstenite::Error) -> Self {
        match err {
            tungstenite::Error::Http(response) => {
                let body = response.body().as_deref().unwrap_or_default();
                Self::from_status(response.status().as_u16(), body, None)
            }
            err => Self::WebSocket(Box::new(err)),
        }
    }

    fn from_status(status: u16, body: &[u8], retry_after: Option<Duration>) -> Self {
        let error = serde_json::from_slice::<ApiErrorResponse>(body).map_or_else(
            |_| ApiError {
                code: "http_error".to_owned(),
                message: format!("HTTP {status}"),
                details: Vec::new(),
            },
            |body| body.error,
        );
        match status {
            401 => Self::Unauthorized(error),
            404 => Self::NotFound(error),
            422 => Self::Validation(error),
            429 => Self::RateLimited { error, retry_after },
            _ => Self::Api { status, error },
        }
    }
}
