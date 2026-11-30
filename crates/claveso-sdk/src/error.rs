//! SDK error types.

use thiserror::Error;

/// SDK error.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum SdkError {
    /// Invalid server base URL.
    #[error("invalid server base URL: {0}")]
    InvalidBaseUrl(String),
}
