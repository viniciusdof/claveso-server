use std::path::{Path, PathBuf};
use std::time::Duration;

use askama::Template;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::{AdminSession, render};
use crate::config::LogFormat;
use crate::http::error::HttpError;
use crate::state::AppState;

#[derive(Template)]
#[template(path = "admin/system.html")]
struct SystemPage {
    version: &'static str,
    uptime: String,
    warnings: Vec<&'static str>,
    rows: Vec<(&'static str, String)>,
}

fn list(items: impl IntoIterator<Item = String>) -> String {
    let items: Vec<String> = items.into_iter().collect();
    if items.is_empty() {
        "none".to_owned()
    } else {
        items.join(", ")
    }
}

fn uptime(elapsed: Duration) -> String {
    let minutes = elapsed.as_secs() / 60;
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    match (days, hours) {
        (0, 0) => format!("{minutes} min"),
        (0, _) => format!("{hours} h {minutes} min"),
        _ => format!("{days} d {hours} h"),
    }
}

fn megabytes(bytes: u64) -> String {
    let tenths = bytes.saturating_mul(10) / (1024 * 1024);
    format!("{}.{} MiB", tenths / 10, tenths % 10)
}

fn size_of(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    std::fs::read_dir(path).map_or(0, |entries| {
        entries
            .filter_map(Result::ok)
            .map(|entry| size_of(&entry.path()))
            .sum()
    })
}

#[tracing::instrument(name = "admin.disk_usage", skip_all)]
async fn disk_usage(database: PathBuf, covers: PathBuf) -> Result<(u64, u64), HttpError> {
    let span = tracing::Span::current();
    tokio::task::spawn_blocking(move || {
        span.in_scope(|| {
            let mut wal = database.clone().into_os_string();
            wal.push("-wal");
            (
                size_of(&database) + size_of(Path::new(&wal)),
                size_of(&covers),
            )
        })
    })
    .await
    .map_err(|err| HttpError::internal(&err))
}

pub(super) async fn page(State(state): State<AppState>, _: AdminSession) -> Response {
    let config = state.config();
    let storage = &config.storage;
    let (database, covers) = match disk_usage(storage.database_path(), storage.covers_dir()).await {
        Ok(sizes) => sizes,
        Err(err) => return err.into_response(),
    };
    let server = &config.server;

    let mut warnings = Vec::new();
    if !server.trusted_proxies.is_empty() && server.public_url.is_none() {
        warnings.push(
            "Trusted proxies are set but server.public_url is not: admin cookies are only \
             marked Secure when the proxy reports HTTPS.",
        );
    }

    let display = |path: &Path| path.display().to_string();
    let rows = vec![
        (
            "Config file",
            config
                .file
                .as_deref()
                .map_or_else(|| "none".to_owned(), display),
        ),
        ("Listening on", server.socket_addr().to_string()),
        (
            "Public URL",
            server
                .public_url
                .clone()
                .unwrap_or_else(|| "none".to_owned()),
        ),
        (
            "Trusted proxies",
            list(server.trusted_proxies.iter().map(ToString::to_string)),
        ),
        (
            "CORS allowed origins",
            list(server.cors_allowed_origins.iter().cloned()),
        ),
        ("Data folder", display(&storage.data_dir)),
        ("Database size", megabytes(database)),
        ("Cover cache size", megabytes(covers)),
        (
            "API docs",
            if config.openapi.enabled {
                "on, at /api/docs"
            } else {
                "off"
            }
            .to_owned(),
        ),
        ("Log filter", config.logging.filter.clone()),
        (
            "Log format",
            match config.logging.format {
                LogFormat::Pretty => "pretty",
                LogFormat::Json => "json",
            }
            .to_owned(),
        ),
        (
            "OpenTelemetry export",
            if state.otel_export() { "on" } else { "off" }.to_owned(),
        ),
    ];

    render(
        StatusCode::OK,
        &SystemPage {
            version: env!("CARGO_PKG_VERSION"),
            uptime: uptime(state.uptime()),
            warnings,
            rows,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::tests::{get_with, location, send, signed_in};
    use crate::config::Config;

    async fn page_for(config: Config) -> String {
        let (app, _, session) = signed_in(config).await;
        let (status, _, html) = send(&app, get_with("/admin/system", Some(&session))).await;
        assert_eq!(status, StatusCode::OK);

        let (_, headers, _) = send(&app, get_with("/admin/system", None)).await;
        assert_eq!(location(&headers), "/admin/login");
        html
    }

    #[test]
    fn uptime_reads_naturally() {
        assert_eq!(uptime(Duration::from_secs(59)), "0 min");
        assert_eq!(uptime(Duration::from_mins(61)), "1 h 1 min");
        assert_eq!(uptime(Duration::from_hours(25)), "1 d 1 h");
        assert_eq!(megabytes(1_572_864), "1.5 MiB");
    }

    #[tokio::test]
    async fn shows_the_effective_configuration_and_warnings() {
        let html = page_for(Config::default()).await;
        assert!(html.contains(env!("CARGO_PKG_VERSION")));
        assert!(html.contains("127.0.0.1:3000"));
        assert!(!html.contains("server.public_url is not"));

        let mut config = Config::default();
        config.server.trusted_proxies = vec!["10.0.0.0/8".parse().unwrap()];
        let html = page_for(config).await;
        assert!(html.contains("10.0.0.0/8"));
        assert!(html.contains("server.public_url is not"));
    }
}
