#![allow(
    clippy::missing_errors_doc,
    reason = "internal crate; error types are self-describing"
)]

pub mod account;
pub mod admin;
pub mod analysis;
pub mod auth;
pub mod catalog;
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

use std::future::IntoFuture as _;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::db::Database;
use crate::error::ServerError;
use crate::settings::SettingsService;
use crate::state::AppState;

/// Under Docker's 10 s stop timeout, so the rest of shutdown still runs.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn run(config: Config, otel_export: bool) -> Result<(), ServerError> {
    config.log_summary();
    let addr = config.server.socket_addr();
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
    state.listens().start(state.connect().subscribe_started());
    state.lyrics().start();
    state.metadata().start();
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
    state.maintenance().start();
    let result = serve(addr, state.clone()).await;
    state.streaming().shutdown().await;
    state.analysis().shutdown().await;
    state.connect().shutdown().await;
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

async fn serve(addr: std::net::SocketAddr, state: AppState) -> Result<(), ServerError> {
    let router = http::build_router(state.clone())?;

    let listener = TcpListener::bind(addr).await?;
    let local_addr = listener.local_addr()?;
    tracing::info!(%local_addr, "claveso-server listening");
    match state.auth().has_users().await {
        Ok(false) => tracing::warn!(
            setup_code = state.auth().setup_code(),
            "no users yet: open /setup and enter this code"
        ),
        Ok(true) => {}
        Err(err) => tracing::error!(error = %err, "failed to check for users"),
    }

    // For the sign_in rate limiter.
    let app = router.into_make_service_with_connect_info::<std::net::SocketAddr>();
    let signalled = CancellationToken::new();
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown::shutdown_signal(state, signalled.clone()))
        .into_future();
    let deadline = async {
        signalled.cancelled().await;
        tokio::time::sleep(DRAIN_TIMEOUT).await;
    };
    tokio::select! {
        result = server => result?,
        () = deadline => tracing::warn!("connections still open after the drain timeout; closing them"),
    }
    Ok(())
}
