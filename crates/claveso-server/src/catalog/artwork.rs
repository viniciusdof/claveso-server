use std::io::Cursor;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use image::codecs::jpeg::JpegEncoder;
use image::{ImageError, ImageReader, Limits};
use sha2::{Digest as _, Sha256};
use sqlx_otel::QueryAnnotateExt as _;
use thiserror::Error;
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::tags;
use crate::db::Database;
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

    #[tracing::instrument(skip(self, size), fields(size), err(level = "info"))]
    pub async fn album_cover(
        &self,
        user_id: i64,
        album_id: i64,
        size: Option<u32>,
    ) -> Result<Option<CoverSource>, ArtworkError> {
        if let Some(size) = size {
            tracing::Span::current().record("size", size);
        }
        let row = sqlx::query!(
            r#"SELECT al.cover_path AS "cover_path!", l.root_path
               FROM albums al
               JOIN libraries l ON l.id = al.library_id
               JOIN library_permissions p ON p.library_id = al.library_id AND p.user_id = ?2
               WHERE al.id = ?1 AND al.missing_at IS NULL AND al.cover_path IS NOT NULL"#,
            album_id,
            user_id,
        )
        .with_operation("SELECT", "albums")
        .fetch_optional(self.db.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let Some(path) = inside_root(Path::new(&row.root_path), &row.cover_path).await? else {
            return Ok(None);
        };
        let meta = tokio::fs::metadata(&path).await?;
        let modified_ms = meta
            .modified()?
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis());
        let key = format!(
            "{album_id}\u{1f}{}\u{1f}{}\u{1f}{modified_ms}\u{1f}{size:?}",
            row.cover_path,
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

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn remove_orphans(&self) -> Result<(), ArtworkError> {
        let albums: std::collections::HashSet<i64> = sqlx::query_scalar!("SELECT id FROM albums")
            .with_operation("SELECT", "albums")
            .fetch_all(self.db.pool())
            .await?
            .into_iter()
            .collect();
        let mut entries = match tokio::fs::read_dir(&self.cache_dir).await {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };
        while let Some(entry) = entries.next_entry().await? {
            let orphan = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<i64>().ok())
                .is_some_and(|id| !albums.contains(&id));
            if orphan {
                tokio::fs::remove_dir_all(entry.path()).await?;
            }
        }
        Ok(())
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

fn jpeg(bytes: Vec<u8>) -> Image {
    Image {
        bytes,
        content_type: "image/jpeg",
    }
}

async fn inside_root(root: &Path, relative: &str) -> Result<Option<PathBuf>, ArtworkError> {
    let canonical = |path: PathBuf| async move {
        match tokio::fs::canonicalize(path).await {
            Ok(path) => Ok(Some(path)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    };
    let (Some(root), Some(path)) = (
        canonical(root.to_path_buf()).await?,
        canonical(root.join(relative)).await?,
    ) else {
        return Ok(None);
    };
    Ok(path.starts_with(&root).then_some(path))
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
