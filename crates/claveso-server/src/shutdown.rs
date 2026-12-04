use tokio_util::sync::CancellationToken;

use crate::state::AppState;

pub async fn shutdown_signal(state: AppState, signalled: CancellationToken) {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::error!(error = %err, "failed to install Ctrl+C signal handler");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to install SIGTERM signal handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {
            tracing::info!(signal = "SIGINT", "shutdown signal received");
        }
        () = terminate => {
            tracing::info!(signal = "SIGTERM", "shutdown signal received");
        }
    }

    state.set_ready(false);
    state.streaming().shutdown().await;
    state.analysis().shutdown().await;
    signalled.cancel();
}
