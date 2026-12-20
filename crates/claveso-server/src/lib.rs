#![allow(
    clippy::missing_errors_doc,
    reason = "internal crate; error types are self-describing"
)]

pub mod account;
pub mod admin;
pub mod analysis;
pub mod auth;
pub mod autoplay;
pub mod backup;
pub mod catalog;
pub mod cli;
pub mod config;
pub mod connect;
pub mod connectors;
pub mod db;
pub mod error;
pub mod history;
pub mod http;
pub mod library;
pub mod listens;
pub mod lyrics;
pub mod maintenance;
pub mod metadata;
pub mod metrics;
pub mod playlists;
pub mod settings;
pub mod shutdown;
pub mod state;
pub mod streaming;
pub mod telemetry;
#[cfg(test)]
mod testing;
pub mod web;

rust_i18n::i18n!("locales", fallback = "en");

use std::time::Duration;

use tokio::net::TcpListener;

use crate::config::Config;
use crate::db::Database;
use crate::error::ServerError;
use crate::settings::SettingsService;
use crate::state::AppState;

/// Under Docker's 10 s stop timeout, so the rest of shutdown still runs.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn run(config: Config, otel_export: bool) -> Result<(), ServerError> {
    run_until(config, otel_export, shutdown::signal()).await
}

pub async fn run_until(
    config: Config,
    otel_export: bool,
    stop: impl Future<Output = ()>,
) -> Result<(), ServerError> {
    config.log_summary();
    let addr = config.server.socket_addr();
    let _lock = crate::db::ServerLock::try_acquire(&config.storage.data_dir)?;
    let db = Database::open(&config.storage.database_path()).await?;
    let settings = SettingsService::load(&db)
        .await
        .map_err(ServerError::LoadSettings)?;
    let state = AppState::new(config, settings, db.clone()).with_otel_export(otel_export);
    state
        .connectors()
        .init_secrets(&state.config().storage.data_dir);
    if let Err(err) = state.connectors().reload().await {
        tracing::error!(error = %err, "cannot load connector state");
    }
    if let Err(err) = state.connectors().check_credentials().await {
        tracing::error!(error = %err, "cannot check connector credentials");
    }
    state.listens().start(state.connect().subscribe_started());
    state.lyrics().start();
    state.metadata().start();
    state
        .artwork()
        .start(state.settings().clone(), state.scanner().finished());
    if state.streaming().available().await {
        state.analysis().start(state.scanner().finished());
    } else {
        state.set_transcoding(false);
        tracing::warn!(
            ffmpeg = %state.config().streaming.ffmpeg_path.display(),
            "ffmpeg is not usable: transcoding and audio analysis will not be offered"
        );
    }
    if let Err(err) = state.scanner().restore().await {
        tracing::warn!(error = %err, "cannot load previous scan results");
    }
    state.scanner().schedule();
    state.watcher().start();
    state.maintenance().start();
    let result = serve(addr, state.clone(), stop).await;
    state.streaming().shutdown().await;
    state.analysis().shutdown().await;
    state.artwork().shutdown().await;
    state.connect().shutdown().await;
    state.watcher().shutdown().await;
    state.scanner().shutdown().await;
    state.maintenance().shutdown().await;
    state.listens().shutdown().await;
    state.lyrics().shutdown().await;
    state.metadata().shutdown().await;
    db.close().await;
    result?;

    tracing::info!("claveso-server stopped cleanly");
    Ok(())
}

async fn serve(
    addr: std::net::SocketAddr,
    state: AppState,
    stop: impl Future<Output = ()>,
) -> Result<(), ServerError> {
    let router = http::build_router(state.clone())?;

    let listener = TcpListener::bind(addr).await?;
    tracing::info!(local_addr = %listener.local_addr()?, "claveso-server listening");
    match state.auth().has_users().await {
        Ok(false) => tracing::warn!(
            setup_code = state.auth().setup_code(),
            "no users yet: open /setup and enter this code"
        ),
        Ok(true) => {}
        Err(err) => tracing::error!(error = %err, "failed to check for users"),
    }

    http::serve::serve(
        listener,
        router,
        http::serve::Limits::default(),
        async {
            stop.await;
            shutdown::begin(&state).await;
        },
        DRAIN_TIMEOUT,
    )
    .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::testing::TempDir;

    async fn status(client: &reqwest::Client, url: &str) -> Option<u16> {
        tokio::time::timeout(Duration::from_secs(5), client.get(url).send())
            .await
            .ok()?
            .ok()
            .map(|response| response.status().as_u16())
    }

    struct Booted {
        port: u16,
        stop: tokio::sync::oneshot::Sender<()>,
        server: tokio::task::JoinHandle<Result<(), ServerError>>,
    }

    async fn boot(dir: &TempDir, client: &reqwest::Client) -> Booted {
        for _ in 0..3 {
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let mut config = Config::default();
            config.server.port = port;
            config.storage.data_dir = PathBuf::from(dir.path());
            let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
            let server = tokio::spawn(run_until(config, false, async {
                let _ = stopped.await;
            }));
            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
            while !server.is_finished() {
                if status(client, &format!("http://127.0.0.1:{port}/readyz")).await == Some(200) {
                    return Booted { port, stop, server };
                }
                if tokio::time::Instant::now() >= deadline {
                    server.abort();
                    panic!("the server was not ready after 60 s");
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(
                server.await.unwrap().is_err(),
                "a server that never became ready failed to bind"
            );
        }
        panic!("no free port after three tries");
    }

    #[tokio::test]
    async fn the_server_boots_serves_and_stops_cleanly() {
        let dir = TempDir::new();
        let client = reqwest::Client::new();
        let Booted { port, stop, server } = boot(&dir, &client).await;
        let base = format!("http://127.0.0.1:{port}");
        assert_eq!(status(&client, &format!("{base}/healthz")).await, Some(200));
        assert_eq!(status(&client, &format!("{base}/setup")).await, Some(200));

        stop.send(()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(60), server)
            .await
            .expect("shutdown finished in time")
            .unwrap();
        assert!(result.is_ok(), "{result:?}");

        assert!(dir.join("secret.key").exists());
        let wal = dir.join("claveso.db-wal");
        assert!(
            !wal.exists() || std::fs::metadata(&wal).unwrap().len() == 0,
            "the database was checkpointed and closed"
        );
        assert!(
            std::net::TcpListener::bind(("127.0.0.1", port)).is_ok(),
            "the port was released"
        );
    }

    #[tokio::test]
    async fn a_taken_port_fails_the_boot_instead_of_hanging() {
        let dir = TempDir::new();
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut config = Config::default();
        config.server.port = taken.local_addr().unwrap().port();
        config.storage.data_dir = PathBuf::from(dir.path());
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            run_until(config, false, std::future::pending()),
        )
        .await
        .expect("boot failed in time");
        assert!(result.is_err());
    }
}
