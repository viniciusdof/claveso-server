use std::process::ExitCode;

use claveso_server::config::Config;
use claveso_server::telemetry;

fn main() -> ExitCode {
    let config = match Config::load() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("failed to load configuration: {err}");
            return ExitCode::FAILURE;
        }
    };

    // The OTLP exporter's blocking HTTP client must be built and dropped outside the runtime.
    let telemetry_guard = match telemetry::init(&config.logging) {
        Ok(guard) => guard,
        Err(err) => {
            eprintln!("failed to initialize telemetry: {err}");
            return ExitCode::FAILURE;
        }
    };

    let exit_code = match tokio::runtime::Runtime::new() {
        Ok(runtime) => {
            match runtime.block_on(claveso_server::run(config, telemetry_guard.exporting())) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    tracing::error!(error = %err, "server exited with error");
                    ExitCode::FAILURE
                }
            }
        }
        Err(err) => {
            tracing::error!(error = %err, "failed to start the async runtime");
            ExitCode::FAILURE
        }
    };

    telemetry_guard.shutdown();
    exit_code
}
