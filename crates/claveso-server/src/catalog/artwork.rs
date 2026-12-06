use std::io::Cursor;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use image::codecs::jpeg::JpegEncoder;
use image::{ImageError, ImageReader, Limits};
use sha2::{Digest as _, Sha256};
use sqlx_otel::QueryAnnotateExt as _;
use thiserror::Error;
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::tags;
use crate::db::Database;
use crate::library::resolve_inside;
use crate::metrics::{ArtworkOutcome, Metrics};

const MAX_DECODE_BYTES: u64 = 128 * 1024 * 1024;
const JPEG_QUALITY: u8 = 85;

#[derive(Debug, Error)]
pub enum ArtworkError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("artwork i/o failed: {0}")]
    Io(#[from] std::io::Error),

    #[error("cannot read embedded picture: {0}")]
    Tags(#[from] lofty::error::FileParseError),

    #[error("cannot decode or encode image: {0}")]
    Image(#[from] image::ImageError),

    #[error("artwork task failed: {0}")]
    Task(#[from] tokio::task::JoinError),

    #[error("artwork limiter closed")]
    Closed(#[from] tokio::sync::AcquireError),

    #[error("artwork is not a supported image")]
    NotAnImage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverSource {
    album_id: i64,
    path: PathBuf,
    size: Option<u32>,
    pub etag: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub bytes: Vec<u8>,
    pub content_type: &'static str,
}

#[derive(Debug, Clone)]
pub struct ArtworkService {
    db: Database,
    cache_dir: PathBuf,
    metrics: Metrics,
    decode_permits: Arc<Semaphore>,
}

impl ArtworkService {
    #[must_use]
    pub fn new(db: Database, cache_dir: PathBuf, metrics: Metrics) -> Self {
        let permits = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
        Self {
            db,
            cache_dir,
            metrics,
            decode_permits: Arc::new(Semaphore::new(permits)),
        }
    }

    /// `viewer` limits to libraries that user can open; `None` is an admin, who sees all.
    #[tracing::instrument(skip(self, size), fields(size), err(level = "info"))]
    pub async fn album_cover(
        &self,
        viewer: Option<i64>,
        album_id: i64,
        size: Option<u32>,
    ) -> Result<Option<CoverSource>, ArtworkError> {
        if let Some(size) = size {
            tracing::Span::current().record("size", size);
        }
        let row = sqlx::query!(
            r#"SELECT al.cover_path, l.root_path, aw.path AS "remote?"
               FROM albums al
               JOIN libraries l ON l.id = al.library_id
               LEFT JOIN album_artwork aw ON aw.album_id = al.id AND aw.path IS NOT NULL
               WHERE al.id = ?1 AND al.missing_at IS NULL
                 AND (al.cover_path IS NOT NULL OR aw.path IS NOT NULL)
                 AND (?2 IS NULL OR EXISTS (SELECT 1 FROM library_permissions p
                                            WHERE p.library_id = al.library_id AND p.user_id = ?2))"#,
            album_id,
            viewer,
        )
        .with_operation("SELECT", "albums")
        .fetch_optional(self.db.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let (path, label, remote) = match row.cover_path {
            Some(cover_path) => match resolve_inside(Path::new(&row.root_path), &cover_path).await?
            {
                Some(path) => (path, cover_path, false),
                None => match row.remote {
                    Some(remote) => (
                        self.cache_dir.join(album_id.to_string()).join(&remote),
                        remote,
                        true,
                    ),
                    None => return Ok(None),
                },
            },
            None => match row.remote {
                Some(remote) => (
                    self.cache_dir.join(album_id.to_string()).join(&remote),
                    remote,
                    true,
                ),
                None => return Ok(None),
            },
        };
        let meta = match tokio::fs::metadata(&path).await {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if remote {
                    self.forget_remote(album_id).await?;
                }
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        };
        let modified_ms = meta
            .modified()?
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis());
        let key = format!(
            "{album_id}\u{1f}{label}\u{1f}{}\u{1f}{modified_ms}\u{1f}{size:?}",
            meta.len()
        );
        let digest = Sha256::digest(key.as_bytes());
        let etag = tags::hex(&digest[..12]);
        Ok(Some(CoverSource {
            album_id,
            path,
            size,
            etag,
        }))
    }

    #[tracing::instrument(skip_all, fields(album_id = source.album_id, size = source.size), err(level = "info"))]
    pub async fn render(&self, source: &CoverSource) -> Result<Option<Image>, ArtworkError> {
        let Some(size) = source.size else {
            self.metrics.artwork(ArtworkOutcome::Original);
            let Some(bytes) = read_source(source.path.clone()).await? else {
                return Ok(None);
            };
            let content_type = image::guess_format(&bytes)
                .map_or("application/octet-stream", |format| format.to_mime_type());
            return Ok(Some(Image {
                bytes,
                content_type,
            }));
        };

        let dir = self.cache_dir.join(source.album_id.to_string());
        let name = format!("{size}-{}.jpg", source.etag);
        let cached = dir.join(&name);
        match tokio::fs::read(&cached).await {
            Ok(bytes) => {
                self.metrics.artwork(ArtworkOutcome::CacheHit);
                return Ok(Some(jpeg(bytes)));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }

        let Some(bytes) = read_source(source.path.clone()).await? else {
            return Ok(None);
        };
        let thumbnail = match self.resize(bytes, size).await {
            Err(ArtworkError::Image(
                err
                @ (ImageError::Decoding(_) | ImageError::Unsupported(_) | ImageError::Limits(_)),
            )) => {
                tracing::info!(error = %err, path = %source.path.display(), "unusable cover");
                return Ok(None);
            }
            result => result?,
        };
        tokio::fs::create_dir_all(&dir).await?;
        let temporary = dir.join(format!("tmp-{}", Uuid::new_v4().simple()));
        tokio::fs::write(&temporary, &thumbnail).await?;
        tokio::fs::rename(&temporary, &cached).await?;
        remove_stale(&dir, &format!("{size}-"), &name).await?;
        self.metrics.artwork(ArtworkOutcome::Rendered);
        Ok(Some(jpeg(thumbnail)))
    }

    /// Drops a remote-cover row whose file the cache trim removed, so the worker fetches it again.
    async fn forget_remote(&self, album_id: i64) -> Result<(), sqlx::Error> {
        sqlx::query!("DELETE FROM album_artwork WHERE album_id = ?1", album_id)
            .with_operation("DELETE", "album_artwork")
            .execute(self.db.pool())
            .await?;
        Ok(())
    }

    /// Stores a downloaded remote cover for an album and returns its cache-relative name.
    #[tracing::instrument(skip(self, bytes), fields(album_id, bytes = bytes.len()), err(level = "info"))]
    pub async fn store_remote(
        &self,
        album_id: i64,
        bytes: Vec<u8>,
    ) -> Result<String, ArtworkError> {
        let supported = image::guess_format(&bytes).is_ok_and(|format| {
            matches!(
                format,
                image::ImageFormat::Jpeg | image::ImageFormat::Png | image::ImageFormat::WebP
            )
        });
        if !supported {
            return Err(ArtworkError::NotAnImage);
        }
        let dir = self.cache_dir.join(album_id.to_string());
        tokio::fs::create_dir_all(&dir).await?;
        let name = "remote".to_owned();
        let temporary = dir.join(format!("tmp-{}", Uuid::new_v4().simple()));
        tokio::fs::write(&temporary, &bytes).await?;
        tokio::fs::rename(&temporary, dir.join(&name)).await?;
        Ok(name)
    }

    /// Returns how many albums' thumbnails were removed.
    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn remove_orphans(&self) -> Result<u64, ArtworkError> {
        let albums: std::collections::HashSet<i64> = sqlx::query_scalar!("SELECT id FROM albums")
            .with_operation("SELECT", "albums")
            .fetch_all(self.db.pool())
            .await?
            .into_iter()
            .collect();
        let mut entries = match tokio::fs::read_dir(&self.cache_dir).await {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err.into()),
        };
        let mut removed = 0;
        while let Some(entry) = entries.next_entry().await? {
            let orphan = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<i64>().ok())
                .is_some_and(|id| !albums.contains(&id));
            if orphan {
                tokio::fs::remove_dir_all(entry.path()).await?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Removes the oldest thumbnails until the cache is under 90% of `max_bytes`.
    #[tracing::instrument(skip(self), fields(cache_bytes), err(level = "info"))]
    pub async fn trim_cache(&self, max_bytes: u64) -> Result<u64, ArtworkError> {
        let dir = self.cache_dir.clone();
        let span = tracing::Span::current();
        let (total, removed) =
            tokio::task::spawn_blocking(move || span.in_scope(|| trim(&dir, max_bytes))).await??;
        tracing::Span::current().record("cache_bytes", total);
        self.metrics.artwork_cache_size(total);
        Ok(removed)
    }

    #[tracing::instrument(name = "artwork.resize", skip(self, bytes), fields(queue_wait_ms))]
    async fn resize(&self, bytes: Vec<u8>, size: u32) -> Result<Vec<u8>, ArtworkError> {
        let queued = std::time::Instant::now();
        let permit = Arc::clone(&self.decode_permits).acquire_owned().await?;
        let span = tracing::Span::current();
        span.record(
            "queue_wait_ms",
            u64::try_from(queued.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            span.in_scope(|| thumbnail(&bytes, size))
        })
        .await?
    }
}

/// Returns the cache size left and how many files were removed.
fn trim(dir: &Path, max_bytes: u64) -> std::io::Result<(u64, u64)> {
    let mut files = Vec::new();
    let albums = match std::fs::read_dir(dir) {
        Ok(albums) => albums,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(err) => return Err(err),
    };
    for album in albums.filter_map(Result::ok) {
        let Ok(entries) = std::fs::read_dir(album.path()) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            if entry.file_name().to_string_lossy().starts_with("tmp-") {
                continue;
            }
            if let Ok(meta) = entry.metadata()
                && meta.is_file()
            {
                let written = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                files.push((written, meta.len(), entry.path()));
            }
        }
    }
    let mut total: u64 = files.iter().map(|(_, len, _)| len).sum();
    let mut removed = 0;
    if total > max_bytes {
        let target = max_bytes / 10 * 9;
        files.sort_by_key(|(written, _, _)| *written);
        for (_, len, path) in files {
            if total <= target {
                break;
            }
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    total -= len;
                    removed += 1;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
    }
    Ok((total, removed))
}

fn jpeg(bytes: Vec<u8>) -> Image {
    Image {
        bytes,
        content_type: "image/jpeg",
    }
}

async fn read_source(path: PathBuf) -> Result<Option<Vec<u8>>, ArtworkError> {
    if tags::is_audio(&path) {
        return Ok(tokio::task::spawn_blocking(move || tags::embedded_cover(&path)).await??);
    }
    Ok(Some(tokio::fs::read(path).await?))
}

fn thumbnail(bytes: &[u8], size: u32) -> Result<Vec<u8>, ArtworkError> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits);
    let mut image = reader.decode()?;
    if image.width() > size || image.height() > size {
        image = image.thumbnail(size, size);
    }
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY).encode_image(&image.to_rgb8())?;
    Ok(out)
}

async fn remove_stale(dir: &Path, prefix: &str, keep: &str) -> Result<(), ArtworkError> {
    let mut entries = tokio::fs::read_dir(dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(prefix) && name != keep {
            match tokio::fs::remove_file(entry.path()).await {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
                _ => {}
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::testing::TempDir;

    #[test]
    fn trimming_drops_the_oldest_thumbnails() {
        let dir = TempDir::new();
        let cache = Path::new(dir.path());
        let put = |album: &str, name: &str, age_secs: u64| {
            let folder = cache.join(album);
            std::fs::create_dir_all(&folder).unwrap();
            let path = folder.join(name);
            std::fs::write(&path, [0u8; 100]).unwrap();
            let used = SystemTime::now() - Duration::from_secs(age_secs);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(used)
                .unwrap();
            path
        };
        let oldest = put("1", "256-a.jpg", 300);
        let older = put("2", "256-b.jpg", 200);
        let newer = put("2", "512-b.jpg", 100);
        let newest = put("3", "256-c.jpg", 0);
        let in_progress = put("3", "tmp-x", 400);

        assert_eq!(trim(cache, 1_000).unwrap(), (400, 0), "under the limit");
        assert_eq!(trim(cache, 300).unwrap(), (200, 2));
        assert!(!oldest.exists() && !older.exists());
        assert!(newer.exists() && newest.exists() && in_progress.exists());

        assert_eq!(trim(&cache.join("missing"), 1).unwrap(), (0, 0));
    }
}
