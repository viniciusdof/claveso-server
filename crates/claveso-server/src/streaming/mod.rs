use std::path::{Path, PathBuf};

use sqlx_otel::QueryAnnotateExt as _;
use thiserror::Error;

use crate::catalog::audio_content_type;
use crate::config::StreamingConfig;
use crate::db::Database;
use crate::library::resolve_inside;
use crate::metrics::Metrics;
use crate::settings::SettingsService;

pub mod profile;
pub mod transcode;

pub use profile::{Codec, Decision, NegotiationError, PlaybackRequest, Profile, SourceInfo};
pub use transcode::{Slice, Transcode, Transcoder};

#[derive(Debug, Error)]
pub enum StreamingError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("cannot resolve track file: {0}")]
    Io(#[from] std::io::Error),

    #[error("cannot start ffmpeg: {0}")]
    Ffmpeg(std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackFile {
    pub path: PathBuf,
    pub content_type: &'static str,
    pub container: String,
    pub bitrate_kbps: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct StreamingService {
    db: Database,
    transcoder: Transcoder,
}

fn estimate_bitrate_kbps(bytes: i64, duration_ms: i64) -> Option<u32> {
    let bytes = u64::try_from(bytes).ok().filter(|bytes| *bytes > 0)?;
    let duration_ms = u64::try_from(duration_ms).ok().filter(|ms| *ms > 0)?;
    let kbps = bytes.saturating_mul(8) / duration_ms;
    u32::try_from(kbps).ok().filter(|kbps| *kbps > 0)
}

impl StreamingService {
    #[must_use]
    pub fn new(
        db: Database,
        config: &StreamingConfig,
        cache_dir: PathBuf,
        settings: &SettingsService,
        metrics: Metrics,
    ) -> Self {
        Self {
            db,
            transcoder: Transcoder::new(config, cache_dir, settings, metrics),
        }
    }

    #[cfg(test)]
    pub(crate) fn transcode_listeners_from(&self, start_ms: u32) -> Option<usize> {
        self.transcoder.listeners_from(start_ms)
    }

    /// `viewer` limits to that user's libraries; `None` is a track the caller's session grants.
    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn track_file(
        &self,
        viewer: Option<i64>,
        track_id: i64,
    ) -> Result<Option<TrackFile>, StreamingError> {
        let row = sqlx::query!(
            r#"SELECT t.relative_path, l.root_path, t.format AS "format!",
                      t.bitrate_kbps, t.duration_ms AS "duration_ms!", t.file_size_bytes AS "file_size_bytes!"
               FROM tracks t
               JOIN libraries l ON l.id = t.library_id
               WHERE t.id = ?1 AND t.missing_at IS NULL
                 AND (?2 IS NULL OR EXISTS (SELECT 1 FROM library_permissions p
                                            WHERE p.library_id = t.library_id AND p.user_id = ?2))"#,
            track_id,
            viewer,
        )
        .with_operation("SELECT", "tracks")
        .fetch_optional(self.db.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let Some(path) = resolve_inside(Path::new(&row.root_path), &row.relative_path).await?
        else {
            return Ok(None);
        };
        let content_type = audio_content_type(&path).unwrap_or("application/octet-stream");
        let bitrate_kbps = row
            .bitrate_kbps
            .and_then(|bitrate| u32::try_from(bitrate).ok())
            .filter(|bitrate| *bitrate > 0)
            .or_else(|| estimate_bitrate_kbps(row.file_size_bytes, row.duration_ms));
        Ok(Some(TrackFile {
            path,
            content_type,
            container: profile::source_container(&row.format).to_owned(),
            bitrate_kbps,
        }))
    }

    /// `user_id` is who pays for a new encode against the per-user limit.
    #[tracing::instrument(skip(self), fields(profile = profile.id), err(level = "info"))]
    pub async fn transcode(
        &self,
        user_id: i64,
        viewer: Option<i64>,
        track_id: i64,
        profile: &Profile,
        start_ms: u64,
    ) -> Result<Option<Transcode>, StreamingError> {
        let Some(file) = self.track_file(viewer, track_id).await? else {
            return Ok(None);
        };
        Ok(Some(
            self.transcoder
                .open(user_id, track_id, &file.path, profile, start_ms)
                .await?,
        ))
    }

    pub async fn trim_cache(&self, max_bytes: Option<u64>) -> std::io::Result<u64> {
        self.transcoder.trim_cache(max_bytes).await
    }

    pub async fn available(&self) -> bool {
        self.transcoder.available().await
    }

    /// Cancels running `FFmpeg` processes and waits for them to be reaped.
    pub async fn shutdown(&self) {
        self.transcoder.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use lofty::prelude::ItemKey;

    use super::*;
    use crate::config::StreamingConfig;
    use crate::library::LibraryService;
    use crate::testing::{TempDir, put, scan, user};

    #[tokio::test]
    async fn only_permitted_present_files_inside_the_root_resolve() {
        let dir = TempDir::new();
        let root = dir.child("music");
        put(
            Path::new(&root),
            "a/1.flac",
            "silence.flac",
            &[(ItemKey::TrackTitle, "One")],
        );
        let db = Database::open_in_memory().await.unwrap();
        let alice = user(&db, "alice").await;
        let bob = user(&db, "bob").await;
        let libraries = LibraryService::new(db.clone());
        let id = libraries.create("Music", &root, None).await.unwrap();
        libraries.set_access(id, &[alice]).await.unwrap();
        scan(&db, &libraries.get(id).await.unwrap()).await;
        let track_id: i64 = sqlx::query_scalar("SELECT id FROM tracks")
            .fetch_one(db.pool())
            .await
            .unwrap();
        let streaming = StreamingService::new(
            db.clone(),
            &StreamingConfig::default(),
            std::path::PathBuf::from("/nonexistent"),
            &crate::settings::SettingsService::new(
                db.clone(),
                crate::metrics::Metrics::new(),
                crate::settings::Settings::default(),
            ),
            crate::metrics::Metrics::new(),
        );

        let file = streaming
            .track_file(Some(alice), track_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(file.content_type, "audio/flac");
        assert!(file.path.ends_with("a/1.flac"));
        assert_eq!(
            streaming.track_file(Some(bob), track_id).await.unwrap(),
            None
        );

        sqlx::query("UPDATE tracks SET relative_path = '../escape.flac'")
            .execute(db.pool())
            .await
            .unwrap();
        std::fs::copy(file.path, dir.join("escape.flac")).unwrap();
        assert_eq!(
            streaming.track_file(Some(alice), track_id).await.unwrap(),
            None,
            "paths outside the library root never resolve"
        );
    }
}
