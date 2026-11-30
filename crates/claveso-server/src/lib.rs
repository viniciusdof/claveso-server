#![allow(
    clippy::missing_errors_doc,
    reason = "internal crate; error types are self-describing"
)]

pub mod config;
pub mod error;
pub mod http;
pub mod shutdown;
pub mod state;
pub mod telemetry;

use tokio::net::TcpListener;

use crate::config::Config;
use crate::error::ServerError;
use crate::state::AppState;

/// Serves HTTP until `SIGINT` or `SIGTERM`.
pub async fn run(config: Config) -> Result<(), ServerError> {
    let addr = config.server.socket_addr();
    let state = AppState::new(config);
    let router = http::build_router(state.clone())?;

    let listener = TcpListener::bind(addr).await?;
    let local_addr = listener.local_addr()?;
    tracing::info!(%local_addr, "claveso-server listening");

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown::shutdown_signal(state))
        .await?;

    tracing::info!("claveso-server stopped cleanly");
    Ok(())
}
