use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use claveso_protocol::limits::COVER_SIZES;
use claveso_protocol::{API_VERSION, CONNECT_PROTOCOL_VERSION, ServerFeatures, ServerInfo};

use crate::analysis::AnalysisService;
use crate::auth::AuthService;
use crate::autoplay::AutoplayService;
use crate::backup::BackupService;
use crate::catalog::{ArtworkService, CatalogService, Scanner, WatcherService};
use crate::config::Config;
use crate::connect::ConnectService;
use crate::connectors::ConnectorsService;
use crate::db::Database;
use crate::history::HistoryService;
use crate::http::auth::AuthLimiters;
use crate::library::LibraryService;
use crate::listens::ListensService;
use crate::lyrics::LyricsService;
use crate::maintenance::Maintenance;
use crate::metadata::MetadataService;
use crate::metrics::Metrics;
use crate::playlists::PlaylistService;
use crate::settings::{Settings, SettingsService};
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
    analysis: AnalysisService,
    lyrics: LyricsService,
    connect: ConnectService,
    connectors: ConnectorsService,
    listens: ListensService,
    metadata: MetadataService,
    autoplay: AutoplayService,
    history: HistoryService,
    playlists: PlaylistService,
    scanner: Scanner,
    watcher: WatcherService,
    sign_in_limiter: AuthLimiters,
    maintenance: Maintenance,
    backup: BackupService,
    settings: SettingsService,
    metrics: Metrics,
    ready: Arc<AtomicBool>,
    transcoding: Arc<AtomicBool>,
    started_at: Instant,
    otel_export: bool,
}

impl AppState {
    #[must_use]
    #[allow(
        clippy::too_many_lines,
        reason = "one constructor wires every domain service"
    )]
    pub fn new(config: Config, settings: Settings, db: Database) -> Self {
        let libraries = LibraryService::new(db.clone());
        let metrics = Metrics::new();
        let settings = SettingsService::new(db.clone(), metrics.clone(), settings);
        let backup = BackupService::new(
            db.clone(),
            settings.clone(),
            config.storage.backups_dir(),
            metrics.clone(),
        );
        let catalog = CatalogService::new(db.clone());
        let auth = AuthService::new(db.clone(), settings.clone());
        let connectors = ConnectorsService::new(&config, db.clone(), metrics.clone());
        let listens = ListensService::new(
            db.clone(),
            connectors.clone(),
            settings.clone(),
            metrics.clone(),
        );
        let history = HistoryService::new(db.clone(), catalog.clone(), listens.clone());
        let lyrics = LyricsService::new(
            db.clone(),
            connectors.clone(),
            settings.clone(),
            metrics.clone(),
        );
        let artwork = ArtworkService::new(db.clone(), config.storage.covers_dir(), metrics.clone());
        let metadata = MetadataService::new(
            db.clone(),
            connectors.clone(),
            artwork.clone(),
            metrics.clone(),
        );
        let autoplay = AutoplayService::new(
            db.clone(),
            catalog.clone(),
            metadata.clone(),
            metrics.clone(),
        );
        let streaming = StreamingService::new(
            db.clone(),
            &config.streaming,
            config.storage.transcodes_dir(),
            &settings,
            metrics.clone(),
        );
        let analysis = AnalysisService::new(
            db.clone(),
            config.streaming.ffmpeg_path.clone(),
            settings.clone(),
            metrics.clone(),
        );
        let scanner = Scanner::new(
            db.clone(),
            libraries.clone(),
            settings.clone(),
            metrics.clone(),
        );
        let watcher = WatcherService::new(
            libraries.clone(),
            scanner.clone(),
            settings.clone(),
            metrics.clone(),
        );
        Self {
            sign_in_limiter: AuthLimiters::new(settings.clone()),
            scanner,
            watcher,
            connect: ConnectService::new(
                auth.clone(),
                catalog.clone(),
                metrics.clone(),
                settings.clone(),
            ),
            connectors,
            listens: listens.clone(),
            maintenance: Maintenance::new(
                auth.clone(),
                artwork.clone(),
                history.clone(),
                listens,
                streaming.clone(),
                settings.clone(),
                metrics.clone(),
                backup.clone(),
            ),
            playlists: PlaylistService::new(db.clone(), catalog.clone(), metrics.clone()),
            lyrics,
            metadata,
            autoplay,
            catalog,
            auth,
            artwork,
            streaming,
            analysis,
            history,
            backup,
            settings,
            libraries,
            config: Arc::new(config),
            db,
            metrics,
            ready: Arc::new(AtomicBool::new(true)),
            transcoding: Arc::new(AtomicBool::new(true)),
            started_at: Instant::now(),
            otel_export: false,
        }
    }

    #[must_use]
    pub fn with_otel_export(mut self, exporting: bool) -> Self {
        self.otel_export = exporting;
        self
    }

    #[must_use]
    pub fn otel_export(&self) -> bool {
        self.otel_export
    }

    #[must_use]
    pub fn uptime(&self) -> Duration {
        self.started_at.elapsed()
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
    pub fn playlists(&self) -> &PlaylistService {
        &self.playlists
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
    pub fn analysis(&self) -> &AnalysisService {
        &self.analysis
    }

    #[must_use]
    pub fn lyrics(&self) -> &LyricsService {
        &self.lyrics
    }

    #[must_use]
    pub fn metadata(&self) -> &MetadataService {
        &self.metadata
    }

    #[must_use]
    pub fn autoplay(&self) -> &AutoplayService {
        &self.autoplay
    }

    #[must_use]
    pub fn connect(&self) -> &ConnectService {
        &self.connect
    }

    #[must_use]
    pub fn connectors(&self) -> &ConnectorsService {
        &self.connectors
    }

    #[must_use]
    pub fn history(&self) -> &HistoryService {
        &self.history
    }

    #[must_use]
    pub fn listens(&self) -> &ListensService {
        &self.listens
    }

    #[must_use]
    pub fn scanner(&self) -> &Scanner {
        &self.scanner
    }

    #[must_use]
    pub fn watcher(&self) -> &WatcherService {
        &self.watcher
    }

    #[must_use]
    pub fn settings(&self) -> &SettingsService {
        &self.settings
    }

    #[must_use]
    pub fn maintenance(&self) -> &Maintenance {
        &self.maintenance
    }

    #[must_use]
    pub fn backup(&self) -> &BackupService {
        &self.backup
    }

    #[must_use]
    pub fn metrics(&self) -> &Metrics {
        &self.metrics
    }

    #[must_use]
    pub fn sign_in_limiter(&self) -> &AuthLimiters {
        &self.sign_in_limiter
    }

    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub fn set_ready(&self, ready: bool) {
        self.ready.store(ready, Ordering::Release);
    }

    pub fn set_transcoding(&self, available: bool) {
        self.transcoding.store(available, Ordering::Release);
    }

    #[must_use]
    pub fn server_info(&self) -> ServerInfo {
        let transcoding = self.transcoding.load(Ordering::Acquire);
        ServerInfo {
            name: "claveso".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            api_version: API_VERSION.to_owned(),
            connect_protocol_version: CONNECT_PROTOCOL_VERSION,
            transcode_profiles: if transcoding {
                self.settings()
                    .current()
                    .streaming
                    .profiles
                    .iter()
                    .map(crate::streaming::Profile::dto)
                    .collect()
            } else {
                Vec::new()
            },
            cover_sizes: COVER_SIZES.to_vec(),
            connectors: self.connectors.enabled_info(),
            features: ServerFeatures {
                connect: true,
                transcoding,
                openapi: self.config.openapi.enabled,
                analysis: transcoding && self.settings.current().analysis.workers > 0,
                shared_devices: true,
                jam: true,
            },
        }
    }
}
