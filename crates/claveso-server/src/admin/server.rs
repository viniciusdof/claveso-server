use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::analysis::Progress;
use crate::config::LogFormat;
use crate::http::error::HttpError;
use crate::state::AppState;
use crate::web::i18n::I18n;

pub(super) struct ServerView {
    pub warnings: Vec<String>,
    pub rows: Vec<(String, String)>,
    pub start_notes: Vec<(String, String)>,
}

fn list(i18n: I18n, items: impl IntoIterator<Item = String>) -> String {
    let items: Vec<String> = items.into_iter().collect();
    if items.is_empty() {
        i18n.t("admin.server.none").into()
    } else {
        items.join(", ")
    }
}

#[must_use]
pub(super) fn uptime(i18n: I18n, elapsed: Duration) -> String {
    let minutes = elapsed.as_secs() / 60;
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    let text = match (days, hours) {
        (0, 0) => i18n.t("admin.server.uptime_minutes"),
        (0, _) => i18n.t("admin.server.uptime_hours"),
        _ => i18n.t("admin.server.uptime_days"),
    };
    text.arg("days", days)
        .arg("hours", hours)
        .arg("minutes", minutes)
        .into()
}

pub(super) fn megabytes(i18n: I18n, bytes: u64) -> String {
    let tenths = bytes.saturating_mul(10) / (1024 * 1024);
    i18n.t("admin.server.mebibytes")
        .arg("whole", tenths / 10)
        .arg("tenths", tenths % 10)
        .into()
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
pub(super) fn warnings(state: &AppState, i18n: I18n) -> Vec<String> {
    let server = &state.config().server;
    let mut warnings = Vec::new();
    if !server.trusted_proxies.is_empty() && server.public_url.is_none() {
        warnings.push(i18n.t("admin.server.warning_secure_cookies").into());
    }
    warnings
}

fn analysis(i18n: I18n, progress: Progress, ffmpeg: bool, workers: u32) -> String {
    let Progress {
        tracks,
        analyzed,
        failed,
    } = progress;
    let text = match (ffmpeg, workers) {
        (false, _) => i18n.t("admin.server.analysis_no_ffmpeg"),
        (true, 0) => i18n.t("admin.server.analysis_off"),
        (true, _) if analyzed + failed < tracks => i18n.t("admin.server.analysis_running"),
        (true, _) => i18n.t("admin.server.analysis_done"),
    };
    let text = text.arg("analyzed", analyzed).arg("tracks", tracks);
    if failed > 0 {
        format!(
            "{text}{}",
            i18n.t("admin.server.analysis_failed").arg("failed", failed)
        )
    } else {
        text.into()
    }
}

pub(super) async fn view(state: &AppState, i18n: I18n) -> Result<ServerView, HttpError> {
    let config = state.config();
    let progress = state
        .analysis()
        .progress()
        .await
        .map_err(|err| HttpError::internal(&err))?;
    let storage = &config.storage;
    let (database, covers) = disk_usage(storage.database_path(), storage.covers_dir()).await?;
    let start_notes = vec![
        (
            i18n.t("admin.server.version").into(),
            super::now::version().to_owned(),
        ),
        (
            i18n.t("admin.server.uptime").into(),
            uptime(i18n, state.uptime()),
        ),
    ];
    Ok(ServerView {
        warnings: warnings(state, i18n),
        rows: rows(state, i18n, progress, database, covers),
        start_notes,
    })
}

fn rows(
    state: &AppState,
    i18n: I18n,
    progress: Progress,
    database: u64,
    covers: u64,
) -> Vec<(String, String)> {
    let config = state.config();
    let storage = &config.storage;
    let server = &config.server;
    let display = |path: &Path| path.display().to_string();
    let none = || i18n.t("admin.server.none").to_string();
    let on_off = |on: bool| {
        if on {
            i18n.t("admin.server.on")
        } else {
            i18n.t("admin.server.off")
        }
        .to_string()
    };
    let rows = vec![
        (
            i18n.t("admin.server.config_file"),
            config.file.as_deref().map_or_else(none, display),
        ),
        (
            i18n.t("admin.server.listening_on"),
            server.socket_addr().to_string(),
        ),
        (
            i18n.t("admin.server.public_url"),
            server.public_url.clone().unwrap_or_else(none),
        ),
        (
            i18n.t("admin.server.trusted_proxies"),
            list(i18n, server.trusted_proxies.iter().map(ToString::to_string)),
        ),
        (
            i18n.t("admin.server.cors_origins"),
            list(i18n, server.cors_allowed_origins.iter().cloned()),
        ),
        (
            i18n.t("admin.server.data_folder"),
            display(&storage.data_dir),
        ),
        (
            i18n.t("admin.server.database_size"),
            megabytes(i18n, database),
        ),
        (
            i18n.t("admin.server.cover_cache_size"),
            megabytes(i18n, covers),
        ),
        (
            i18n.t("admin.server.audio_analysis"),
            analysis(
                i18n,
                progress,
                state.server_info().features.transcoding,
                state.settings().current().analysis.workers,
            ),
        ),
        (
            i18n.t("admin.server.api_docs"),
            if config.openapi.enabled {
                i18n.t("admin.server.api_docs_on")
                    .arg("path", "/api/docs")
                    .into()
            } else {
                on_off(false)
            },
        ),
        (
            i18n.t("admin.server.log_filter"),
            config.logging.filter.clone(),
        ),
        (
            i18n.t("admin.server.log_format"),
            match config.logging.format {
                LogFormat::Pretty => "pretty",
                LogFormat::Json => "json",
            }
            .to_owned(),
        ),
        (
            i18n.t("admin.server.otel_export"),
            on_off(state.otel_export()),
        ),
    ];
    rows.into_iter()
        .map(|(name, value)| (name.into(), value))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uptime_reads_naturally() {
        let english = I18n::new("en");
        assert_eq!(uptime(english, Duration::from_secs(59)), "0 min");
        assert_eq!(uptime(english, Duration::from_mins(61)), "1 h 1 min");
        assert_eq!(uptime(english, Duration::from_hours(25)), "1 d 1 h");
        assert_eq!(megabytes(english, 1_572_864), "1.5 MiB");
        assert_eq!(megabytes(I18n::new("pt-BR"), 1_572_864), "1,5 MiB");
    }

    #[test]
    fn analysis_progress_says_why_it_is_not_running() {
        let progress = |analyzed, failed| Progress {
            tracks: 10,
            analyzed,
            failed,
        };
        let english = I18n::new("en");
        assert_eq!(
            analysis(english, progress(4, 0), true, 1),
            "running: 4 of 10 tracks"
        );
        assert_eq!(
            analysis(english, progress(8, 2), true, 2),
            "done: 8 of 10 tracks, 2 failed"
        );
        assert_eq!(
            analysis(english, progress(4, 0), true, 0),
            "off: 4 of 10 tracks"
        );
        assert_eq!(
            analysis(english, progress(0, 0), false, 1),
            "off, FFmpeg is missing: 0 of 10 tracks"
        );
    }
}
