//! The result of one capability call.

use serde::{Deserialize, Serialize};

/// The result of one capability call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome<T> {
    /// The service answered with data.
    Found(T),
    /// The service answered and has nothing.
    NotFound,
    /// Throttled or temporarily down; retry after this many seconds.
    RetryLater {
        /// Seconds to wait before trying again.
        after_secs: u64,
    },
    /// The user's credentials are invalid or revoked.
    Unauthorized,
    /// Anything else; the host counts it against the connector's health.
    Failed {
        /// Human-readable reason, never containing credentials.
        reason: String,
    },
}

impl<T> Outcome<T> {
    /// Maps the value of a [`Self::Found`], leaving every other variant unchanged.
    pub fn map<U>(self, map: impl FnOnce(T) -> U) -> Outcome<U> {
        match self {
            Self::Found(value) => Outcome::Found(map(value)),
            Self::NotFound => Outcome::NotFound,
            Self::RetryLater { after_secs } => Outcome::RetryLater { after_secs },
            Self::Unauthorized => Outcome::Unauthorized,
            Self::Failed { reason } => Outcome::Failed { reason },
        }
    }
}
