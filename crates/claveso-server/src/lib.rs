#![allow(
    clippy::missing_errors_doc,
    reason = "internal crate; error types are self-describing"
)]

pub mod admin;
pub mod auth;
pub mod catalog;
pub mod config;
pub mod connect;
pub mod db;
pub mod error;
pub mod history;
pub mod http;
pub mod library;
pub mod metrics;
pub mod shutdown;
pub mod state;
pub mod streaming;
pub mod telemetry;
#[cfg(test)]
mod testing;

use tokio::net::TcpListener;

use crate::config::Config;
use crate::db::Database;
use crate::error::ServerError;
use crate::state::AppState;

pub async fn run(config: Config) -> Result<(), ServerError> {
    let addr = config.server.socket_addr();
    let db = Database::open(&config.storage.database_path()).await?;
    let scan_interval = config.scan.interval();
    let state = AppState::new(config, db.clone());
    if let Some(interval) = scan_interval {
        state.scanner().schedule(interval);
    }
    let result = serve(addr, state.clone()).await;
    state.connect().shutdown().await;
    state.scanner().shutdown().await;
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
            "no users yet: open /admin/setup and enter this code"
        ),
        Ok(true) => {}
        Err(err) => tracing::error!(error = %err, "failed to check for users"),
    }

    // For the login rate limiter.
    let app = router.into_make_service_with_connect_info::<std::net::SocketAddr>();
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown::shutdown_signal(state))
        .await?;
    Ok(())
}
