use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use claveso_protocol::{
    API_VERSION, CONNECT_PROTOCOL_VERSION, ServerFeatures, ServerInfo, TranscodeProfile,
};

use crate::auth::AuthService;
use crate::catalog::{ArtworkService, CatalogService, Scanner};
use crate::config::Config;
use crate::db::Database;
use crate::http::auth::LoginLimiter;
use crate::library::LibraryService;
use crate::metrics::Metrics;
use crate::streaming::StreamingService;

#[derive(Debug, Clone)]
pub struct AppState {
    config: Arc<Config>,
    db: Database,
    auth: AuthService,
    libraries: LibraryService,
    catalog: CatalogService,
    artwork: ArtworkService,
    streaming: StreamingService,
    scanner: Scanner,
    login_limiter: LoginLimiter,
    metrics: Metrics,
    ready: Arc<AtomicBool>,
}

impl AppState {
    #[must_use]
    pub fn new(config: Config, db: Database) -> Self {
        let libraries = LibraryService::new(db.clone());
        let metrics = Metrics::new();
        Self {
            login_limiter: LoginLimiter::new(config.auth.login_attempts_per_minute),
            auth: AuthService::new(db.clone(), &config.auth),
            scanner: Scanner::new(
                db.clone(),
                libraries.clone(),
                config.tags.clone(),
                metrics.clone(),
            ),
            catalog: CatalogService::new(db.clone()),
            artwork: ArtworkService::new(db.clone(), config.storage.covers_dir(), metrics.clone()),
            streaming: StreamingService::new(db.clone()),
            libraries,
            config: Arc::new(config),
            db,
            metrics,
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
    pub fn auth(&self) -> &AuthService {
        &self.auth
    }

    #[must_use]
    pub fn libraries(&self) -> &LibraryService {
        &self.libraries
    }

    #[must_use]
    pub fn catalog(&self) -> &CatalogService {
        &self.catalog
    }

    #[must_use]
    pub fn artwork(&self) -> &ArtworkService {
        &self.artwork
    }

    #[must_use]
    pub fn streaming(&self) -> &StreamingService {
        &self.streaming
    }

    #[must_use]
    pub fn scanner(&self) -> &Scanner {
        &self.scanner
    }

    #[must_use]
    pub fn metrics(&self) -> &Metrics {
        &self.metrics
    }

    #[must_use]
    pub fn login_limiter(&self) -> &LoginLimiter {
        &self.login_limiter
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
