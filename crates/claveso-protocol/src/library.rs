//! Library DTOs.

use serde::{Deserialize, Serialize};

/// A music library the user can access.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Library {
    /// Library id (UUID).
    pub id: String,
    /// Display name.
    pub name: String,
}
