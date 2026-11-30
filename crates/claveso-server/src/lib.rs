#![allow(
    clippy::missing_errors_doc,
    reason = "internal crate; error types are self-describing"
)]

pub mod config;
pub mod db;
pub mod error;
pub mod http;
pub mod shutdown;
pub mod state;
pub mod telemetry;

use tokio::net::TcpListener;

use crate::config::Config;
use crate::db::Database;
use crate::error::ServerError;
use crate::state::AppState;

/// Serves HTTP until `SIGINT` or `SIGTERM`.
pub async fn run(config: Config) -> Result<(), ServerError> {
    let addr = config.server.socket_addr();
    let db = Database::open(&config.storage.database_path()).await?;
    let result = serve(addr, AppState::new(config, db.clone())).await;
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

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown::shutdown_signal(state))
        .await?;
    Ok(())
}
