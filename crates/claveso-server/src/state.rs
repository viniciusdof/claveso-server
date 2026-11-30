use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use claveso_protocol::{
    API_VERSION, CONNECT_PROTOCOL_VERSION, ServerFeatures, ServerInfo, TranscodeProfile,
};

use crate::config::Config;
use crate::db::Database;

#[derive(Debug, Clone)]
pub struct AppState {
    config: Arc<Config>,
    db: Database,
    ready: Arc<AtomicBool>,
}

impl AppState {
    /// Starts as ready.
    #[must_use]
    pub fn new(config: Config, db: Database) -> Self {
        Self {
            config: Arc::new(config),
            db,
            ready: Arc::new(AtomicBool::new(true)),
        }
    }

    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    #[must_use]
    pub fn db(&self) -> &Database {
        &self.db
    }

    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub fn set_ready(&self, ready: bool) {
        self.ready.store(ready, Ordering::Release);
    }

    #[must_use]
    pub fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: "claveso".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            api_version: API_VERSION.to_owned(),
            connect_protocol_version: CONNECT_PROTOCOL_VERSION,
            transcode_profiles: Vec::<TranscodeProfile>::new(),
            features: ServerFeatures {
                connect: false,
                transcoding: false,
                openapi: self.config.openapi.enabled,
            },
        }
    }
}
