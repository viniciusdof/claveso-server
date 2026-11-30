//! API error DTOs.

use serde::{Deserialize, Serialize};

/// Field-level validation error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FieldError {
    /// Field path.
    pub field: String,
    /// Error message.
    pub message: String,
    /// Machine-readable code.
    pub code: String,
}

/// API error payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ApiError {
    /// Machine-readable error code.
    pub code: String,
    /// Human-readable message.
    pub message: String,
    /// Field validation details.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<FieldError>,
}

/// JSON error envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ApiErrorResponse {
    /// Error payload.
    pub error: ApiError,
}

impl ApiErrorResponse {
    /// Creates an error response.
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error: ApiError {
                code: code.into(),
                message: message.into(),
                details: Vec::new(),
            },
        }
    }

    /// Creates a validation error response.
    #[must_use]
    pub fn validation(message: impl Into<String>, details: Vec<FieldError>) -> Self {
        Self {
            error: ApiError {
                code: "validation_error".to_owned(),
                message: message.into(),
                details,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omits_empty_details_when_serializing() {
        let err = ApiErrorResponse::new("not_found", "Resource not found");
        let json = serde_json::to_string(&err).unwrap();
        assert_eq!(
            json,
            r#"{"error":{"code":"not_found","message":"Resource not found"}}"#
        );
    }

    #[test]
    fn serializes_validation_details() {
        let err = ApiErrorResponse::validation(
            "Request validation failed",
            vec![FieldError {
                field: "username".to_owned(),
                message: "Must not be empty".to_owned(),
                code: "required".to_owned(),
            }],
        );
        let json = serde_json::to_string(&err).unwrap();
        let decoded: ApiErrorResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, err);
    }
}
