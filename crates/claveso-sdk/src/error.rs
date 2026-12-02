//! SDK error types.

use std::time::Duration;

use claveso_protocol::{ApiError, ApiErrorResponse};
use reqwest::{Response, StatusCode, header};
use thiserror::Error;

/// SDK error.
#[derive(Debug, Error)]
pub enum SdkError {
    /// Invalid server base URL.
    #[error("invalid server base URL: {0}")]
    InvalidBaseUrl(String),

    /// The request did not complete or the response could not be decoded.
    #[error("request failed: {0}")]
    Transport(#[from] reqwest::Error),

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
        let status = response.status();
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok()?.parse().ok())
            .map(Duration::from_secs);
        let error = match response.json::<ApiErrorResponse>().await {
            Ok(body) => body.error,
            Err(_) => ApiError {
                code: "http_error".to_owned(),
                message: status.canonical_reason().unwrap_or("error").to_owned(),
                details: Vec::new(),
            },
        };
        match status {
            StatusCode::UNAUTHORIZED => Self::Unauthorized(error),
            StatusCode::NOT_FOUND => Self::NotFound(error),
            StatusCode::UNPROCESSABLE_ENTITY => Self::Validation(error),
            StatusCode::TOO_MANY_REQUESTS => Self::RateLimited { error, retry_after },
            _ => Self::Api {
                status: status.as_u16(),
                error,
            },
        }
    }
}
