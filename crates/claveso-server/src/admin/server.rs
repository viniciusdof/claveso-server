use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::analysis::Progress;
use crate::config::LogFormat;
use crate::http::error::HttpError;
use crate::state::AppState;

pub(super) struct ServerView {
    pub warnings: Vec<&'static str>,
    pub rows: Vec<(&'static str, String)>,
    pub start_notes: Vec<(&'static str, String)>,
}

fn list(items: impl IntoIterator<Item = String>) -> String {
    let items: Vec<String> = items.into_iter().collect();
    if items.is_empty() {
        "none".to_owned()
    } else {
        items.join(", ")
    }
}

#[must_use]
pub(super) fn uptime(elapsed: Duration) -> String {
    let minutes = elapsed.as_secs() / 60;
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    match (days, hours) {
        (0, 0) => format!("{minutes} min"),
        (0, _) => format!("{hours} h {minutes} min"),
        _ => format!("{days} d {hours} h"),
    }
}

pub(super) fn megabytes(bytes: u64) -> String {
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

/// Configuration that only changes with a restart.
#[must_use]
pub(super) fn warnings(state: &AppState) -> Vec<&'static str> {
    let server = &state.config().server;
    let mut warnings = Vec::new();
    if !server.trusted_proxies.is_empty() && server.public_url.is_none() {
        warnings.push(
            "Trusted proxies are set but the public URL is not, so admin cookies are only marked \
             Secure when the proxy reports HTTPS.",
        );
    }
    warnings
}

fn analysis(progress: Progress, ffmpeg: bool, workers: u32) -> String {
    let Progress {
        tracks,
        analyzed,
        failed,
    } = progress;
    let state = match (ffmpeg, workers) {
        (false, _) => "off, FFmpeg is missing",
        (true, 0) => "off",
        (true, _) if analyzed + failed < tracks => "running",
        (true, _) => "done",
    };
    let failed = if failed > 0 {
        format!(", {failed} failed")
    } else {
        String::new()
    };
    format!("{state}: {analyzed} of {tracks} tracks{failed}")
}

pub(super) async fn view(state: &AppState) -> Result<ServerView, HttpError> {
    let config = state.config();
    let progress = state
        .analysis()
        .progress()
        .await
        .map_err(|err| HttpError::internal(&err))?;
    let storage = &config.storage;
    let (database, covers) = disk_usage(storage.database_path(), storage.covers_dir()).await?;
    let server = &config.server;
    let display = |path: &Path| path.display().to_string();
    let warnings = warnings(state);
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
            "Audio analysis",
            analysis(
                progress,
                state.server_info().features.transcoding,
                state.settings().current().analysis.workers,
            ),
        ),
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
    let start_notes = vec![
        ("Version", super::now::version().to_owned()),
        ("Uptime", uptime(state.uptime())),
    ];
    Ok(ServerView {
        warnings,
        rows,
        start_notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uptime_reads_naturally() {
        assert_eq!(uptime(Duration::from_secs(59)), "0 min");
        assert_eq!(uptime(Duration::from_mins(61)), "1 h 1 min");
        assert_eq!(uptime(Duration::from_hours(25)), "1 d 1 h");
        assert_eq!(megabytes(1_572_864), "1.5 MiB");
    }

    #[test]
    fn analysis_progress_says_why_it_is_not_running() {
        let progress = |analyzed, failed| Progress {
            tracks: 10,
            analyzed,
            failed,
        };
        assert_eq!(analysis(progress(4, 0), true, 1), "running: 4 of 10 tracks");
        assert_eq!(
            analysis(progress(8, 2), true, 2),
            "done: 8 of 10 tracks, 2 failed"
        );
        assert_eq!(analysis(progress(4, 0), true, 0), "off: 4 of 10 tracks");
        assert_eq!(
            analysis(progress(0, 0), false, 1),
            "off, FFmpeg is missing: 0 of 10 tracks"
        );
    }
}
