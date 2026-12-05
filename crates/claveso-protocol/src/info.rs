//! Server info and health probe DTOs.

use serde::{Deserialize, Serialize};

use crate::connector::EnabledConnector;

/// Health probe status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    /// Healthy or ready.
    Ok,
    /// Not ready or shutting down.
    Unavailable,
}

/// Health probe response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HealthResponse {
    /// Probe status.
    pub status: HealthStatus,
}

/// Supported audio transcode profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct TranscodeProfile {
    /// Profile identifier.
    pub id: String,
    /// Target audio codec.
    pub codec: String,
    /// Target container format.
    pub container: String,
    /// Target bitrate in kbps.
    pub bitrate_kbps: u32,
}

/// Advertised server feature flags.
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent capabilities that clients check one by one"
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ServerFeatures {
    /// Connect WebSocket support.
    pub connect: bool,
    /// On-demand `FFmpeg` transcoding.
    pub transcoding: bool,
    /// Interactive `OpenAPI` docs.
    pub openapi: bool,
    /// Background loudness and waveform analysis.
    pub analysis: bool,
    /// Shared devices any user can claim with `transfer_to`.
    pub shared_devices: bool,
    /// Sessions with invited members.
    pub jam: bool,
}

/// Server metadata and capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ServerInfo {
    /// Server name.
    pub name: String,
    /// Server version.
    pub version: String,
    /// HTTP API version segment.
    pub api_version: String,
    /// Connect protocol version.
    pub connect_protocol_version: u32,
    /// Supported transcode profiles.
    pub transcode_profiles: Vec<TranscodeProfile>,
    /// Cover sizes the server renders, in pixels of the longest side.
    pub cover_sizes: Vec<u32>,
    /// Enabled connectors and their capabilities.
    pub connectors: Vec<EnabledConnector>,
    /// Enabled features.
    pub features: ServerFeatures,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_info_roundtrips_as_json() {
        let info = ServerInfo {
            name: "claveso".to_owned(),
            version: "0.1.0".to_owned(),
            api_version: crate::API_VERSION.to_owned(),
            connect_protocol_version: crate::CONNECT_PROTOCOL_VERSION,
            transcode_profiles: vec![TranscodeProfile {
                id: "opus-128".to_owned(),
                codec: "opus".to_owned(),
                container: "ogg".to_owned(),
                bitrate_kbps: 128,
            }],
            cover_sizes: crate::limits::COVER_SIZES.to_vec(),
            connectors: Vec::new(),
            features: ServerFeatures {
                connect: true,
                transcoding: false,
                openapi: true,
                analysis: false,
                shared_devices: true,
                jam: true,
            },
        };

        let json = serde_json::to_string(&info).unwrap();
        let decoded: ServerInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, info);
    }

    #[test]
    fn health_status_serializes_as_snake_case() {
        let resp = HealthResponse {
            status: HealthStatus::Ok,
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert_eq!(json, r#"{"status":"ok"}"#);
    }
}
