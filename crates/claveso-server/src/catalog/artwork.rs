use std::collections::HashMap;
use std::io::{Cursor, Read as _};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use claveso_protocol::limits::COVER_SIZES;
use image::codecs::jpeg::JpegEncoder;
use image::{ImageError, ImageReader, Limits};
use sha2::{Digest as _, Sha256};
use sqlx_otel::QueryAnnotateExt as _;
use thiserror::Error;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, Semaphore, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use super::tags;
use crate::db::Database;
use crate::library::resolve_inside;
use crate::metrics::{ArtworkOutcome, Metrics};
use crate::settings::SettingsService;

const MAX_DECODE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_COVER_BYTES: u64 = 32 * 1024 * 1024;
const MAX_DECODES: usize = 4;
const REMOTE_FILE: &str = "remote";
const ARTIST_DIR_PREFIX: &str = "artist-";
const TEMPORARY_PREFIX: &str = "tmp-";
const STALE_TEMPORARY: Duration = Duration::from_hours(1);
const THUMBNAIL_VERSION: u32 = 1;
const JPEG_QUALITY: u8 = 85;

type Flights = StdMutex<HashMap<PathBuf, Arc<AsyncMutex<()>>>>;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtworkOwner {
    Album(i64),
    Artist(i64),
}

impl ArtworkOwner {
    fn dir_name(self) -> String {
        match self {
            Self::Album(id) => id.to_string(),
            Self::Artist(id) => format!("{ARTIST_DIR_PREFIX}{id}"),
        }
    }

    fn from_dir_name(name: &str) -> Option<Self> {
        match name.strip_prefix(ARTIST_DIR_PREFIX) {
            Some(id) => id.parse().ok().map(Self::Artist),
            None => name.parse().ok().map(Self::Album),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverSource {
    owner: ArtworkOwner,
    path: PathBuf,
    size: Option<u32>,
    pub etag: String,
}

#[derive(Debug)]
pub struct Image {
    pub body: ImageBody,
    pub len: u64,
    pub content_type: &'static str,
}

#[derive(Debug)]
pub enum ImageBody {
    Memory(Vec<u8>),
    File(tokio::fs::File),
}

#[derive(Debug, Clone)]
pub struct ArtworkService {
    db: Database,
    cache_dir: PathBuf,
    metrics: Metrics,
    decode_permits: Arc<Semaphore>,
    flights: Arc<Flights>,
    cancel: CancellationToken,
    tasks: TaskTracker,
}

impl ArtworkService {
    #[must_use]
    pub fn new(db: Database, cache_dir: PathBuf, metrics: Metrics) -> Self {
        let permits = std::thread::available_parallelism()
            .map_or(1, NonZeroUsize::get)
            .min(MAX_DECODES);
        Self {
            db,
            cache_dir,
            metrics,
            decode_permits: Arc::new(Semaphore::new(permits)),
            flights: Arc::default(),
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
        }
    }

    pub fn start(&self, settings: SettingsService, mut scans: watch::Receiver<u64>) {
        let service = self.clone();
        self.tasks.spawn(async move {
            loop {
                scans.borrow_and_update();
                let max_bytes = settings.current().storage.cover_cache_max_bytes();
                tokio::select! {
                    () = service.cancel.cancelled() => return,
                    warmed = service.warm(max_bytes) => if let Err(err) = warmed {
                        tracing::warn!(error = %err, "cannot render covers ahead of time");
                    },
                }
                tokio::select! {
                    () = service.cancel.cancelled() => return,
                    changed = scans.changed() => if changed.is_err() { return },
                }
            }
        });
    }

    pub async fn shutdown(&self) {
        self.cancel.cancel();
        self.tasks.close();
        self.tasks.wait().await;
    }

    #[tracing::instrument(
        name = "artwork.warm",
        skip(self),
        fields(rendered),
        err(level = "info")
    )]
    pub async fn warm(&self, max_bytes: Option<u64>) -> Result<u64, ArtworkError> {
        let albums = sqlx::query_scalar!(
            r#"SELECT al.id AS "id!" FROM albums al
               WHERE al.missing_at IS NULL
                 AND (al.cover_path IS NOT NULL
                      OR EXISTS (SELECT 1 FROM album_artwork aw
                                 WHERE aw.album_id = al.id AND aw.path IS NOT NULL))
               ORDER BY al.id DESC"#
        )
        .with_operation("SELECT", "albums")
        .fetch_all(self.db.pool())
        .await?;
        let dir = self.cache_dir.clone();
        let (mut used, _) = tokio::task::spawn_blocking(move || trim(&dir, None)).await??;
        let budget = max_bytes.map_or(u64::MAX, |max| max / 10 * 8);
        let mut rendered = 0;
        'albums: for album_id in albums {
            for size in COVER_SIZES {
                if used >= budget {
                    break 'albums;
                }
                match self.warm_album(album_id, size).await {
                    Ok(Some(bytes)) => {
                        used += bytes;
                        rendered += 1;
                    }
                    Ok(None) => {}
                    Err(ArtworkError::Database(err)) => return Err(err.into()),
                    Err(err) => {
                        tracing::info!(error = %err, album_id, "cannot render a cover ahead of time");
                    }
                }
            }
        }
        tracing::Span::current().record("rendered", rendered);
        Ok(rendered)
    }

    async fn warm_album(&self, album_id: i64, size: u32) -> Result<Option<u64>, ArtworkError> {
        let Some(source) = self.album_cover(None, album_id, Some(size)).await? else {
            return Ok(None);
        };
        let cached = self
            .cache_dir
            .join(source.owner.dir_name())
            .join(thumbnail_name(size, &source.etag));
        if tokio::fs::try_exists(cached).await? {
            return Ok(None);
        }
        Ok(self.render(&source).await?.map(|image| image.len))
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
        let local = match row.cover_path {
            Some(cover_path) => resolve_inside(Path::new(&row.root_path), &cover_path)
                .await?
                .map(|path| (path, cover_path)),
            None => None,
        };
        let owner = ArtworkOwner::Album(album_id);
        match (local, row.remote) {
            (Some((path, label)), _) => self.source(owner, path, &label, size).await,
            (None, Some(_)) => self.remote_source(owner, size).await,
            (None, None) => Ok(None),
        }
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn artist_image(
        &self,
        viewer: Option<i64>,
        artist_id: i64,
        size: Option<u32>,
    ) -> Result<Option<CoverSource>, ArtworkError> {
        let visible = sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM artist_artwork aw
                 WHERE aw.artist_id = ?1 AND aw.path IS NOT NULL
                   AND (?2 IS NULL OR EXISTS (SELECT 1 FROM library_artists la
                                              JOIN library_permissions p
                                                ON p.library_id = la.library_id
                                              WHERE la.artist_id = ?1 AND p.user_id = ?2)))
               AS "visible!: bool""#,
            artist_id,
            viewer,
        )
        .with_operation("SELECT", "artist_artwork")
        .fetch_one(self.db.pool())
        .await?;
        if !visible {
            return Ok(None);
        }
        self.remote_source(ArtworkOwner::Artist(artist_id), size)
            .await
    }

    async fn remote_source(
        &self,
        owner: ArtworkOwner,
        size: Option<u32>,
    ) -> Result<Option<CoverSource>, ArtworkError> {
        let source = self
            .source(owner, self.remote_path(owner), REMOTE_FILE, size)
            .await?;
        if source.is_none() {
            self.forget_remote(owner).await?;
        }
        Ok(source)
    }

    async fn source(
        &self,
        owner: ArtworkOwner,
        path: PathBuf,
        label: &str,
        size: Option<u32>,
    ) -> Result<Option<CoverSource>, ArtworkError> {
        let meta = match tokio::fs::metadata(&path).await {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let modified_ms = meta
            .modified()?
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis());
        let file = format!(
            "{}\u{1f}{label}\u{1f}{}\u{1f}{modified_ms}",
            owner.dir_name(),
            meta.len()
        );
        let etag = cover_etag(&file, size);
        Ok(Some(CoverSource {
            owner,
            path,
            size,
            etag,
        }))
    }

    #[tracing::instrument(skip_all, fields(owner = ?source.owner, size = source.size), err(level = "info"))]
    pub async fn render(&self, source: &CoverSource) -> Result<Option<Image>, ArtworkError> {
        let Some(size) = source.size else {
            self.metrics.artwork(ArtworkOutcome::Original);
            return original(source.path.clone()).await;
        };

        let dir = self.cache_dir.join(source.owner.dir_name());
        let name = thumbnail_name(size, &source.etag);
        let cached = dir.join(&name);
        if let Some(image) = self.cached(&cached).await? {
            return Ok(Some(image));
        }
        let _flight = enter(&self.flights, cached.clone()).await;
        if let Some(image) = self.cached(&cached).await? {
            return Ok(Some(image));
        }

        let thumbnail = match self.resize(source.path.clone(), size).await {
            Err(ArtworkError::Image(
                err
                @ (ImageError::Decoding(_) | ImageError::Unsupported(_) | ImageError::Limits(_)),
            )) => {
                tracing::info!(error = %err, path = %source.path.display(), "unusable cover");
                return Ok(None);
            }
            result => match result? {
                Some(thumbnail) => thumbnail,
                None => return Ok(None),
            },
        };
        tokio::fs::create_dir_all(&dir).await?;
        let temporary = dir.join(format!("{TEMPORARY_PREFIX}{}", Uuid::new_v4().simple()));
        tokio::fs::write(&temporary, &thumbnail).await?;
        tokio::fs::rename(&temporary, &cached).await?;
        remove_stale(&dir, &format!("{size}-"), &name).await?;
        self.metrics.artwork(ArtworkOutcome::Rendered);
        Ok(Some(jpeg(thumbnail)))
    }

    async fn cached(&self, path: &Path) -> Result<Option<Image>, ArtworkError> {
        match tokio::fs::read(path).await {
            Ok(bytes) => {
                self.metrics.artwork(ArtworkOutcome::CacheHit);
                Ok(Some(jpeg(bytes)))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    /// Drops the row of a remote image whose file is gone, so the worker fetches it again.
    async fn forget_remote(&self, owner: ArtworkOwner) -> Result<(), sqlx::Error> {
        match owner {
            ArtworkOwner::Album(id) => {
                sqlx::query!("DELETE FROM album_artwork WHERE album_id = ?1", id)
                    .with_operation("DELETE", "album_artwork")
                    .execute(self.db.pool())
                    .await?;
            }
            ArtworkOwner::Artist(id) => {
                sqlx::query!("DELETE FROM artist_artwork WHERE artist_id = ?1", id)
                    .with_operation("DELETE", "artist_artwork")
                    .execute(self.db.pool())
                    .await?;
            }
        }
        Ok(())
    }

    /// Stores a downloaded remote image and returns its cache-relative name.
    #[tracing::instrument(skip(self, bytes), fields(bytes = bytes.len()), err(level = "info"))]
    pub async fn store_remote(
        &self,
        owner: ArtworkOwner,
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
        let dir = self.cache_dir.join(owner.dir_name());
        tokio::fs::create_dir_all(&dir).await?;
        let temporary = dir.join(format!("{TEMPORARY_PREFIX}{}", Uuid::new_v4().simple()));
        tokio::fs::write(&temporary, &bytes).await?;
        tokio::fs::rename(&temporary, self.remote_path(owner)).await?;
        Ok(REMOTE_FILE.to_owned())
    }

    fn remote_path(&self, owner: ArtworkOwner) -> PathBuf {
        self.cache_dir.join(owner.dir_name()).join(REMOTE_FILE)
    }

    /// Returns how many albums' and artists' cached files were removed.
    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn remove_orphans(&self) -> Result<u64, ArtworkError> {
        let replaced = sqlx::query_scalar!(
            r#"SELECT al.id AS "id!" FROM albums al
               JOIN album_artwork aw ON aw.album_id = al.id
               WHERE al.cover_path IS NOT NULL AND aw.path IS NOT NULL"#
        )
        .with_operation("SELECT", "albums")
        .fetch_all(self.db.pool())
        .await?;
        let mut removed = 0;
        for album_id in replaced {
            let owner = ArtworkOwner::Album(album_id);
            match tokio::fs::remove_file(self.remote_path(owner)).await {
                Ok(()) => removed += 1,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
            self.forget_remote(owner).await?;
        }
        let albums: std::collections::HashSet<i64> = sqlx::query_scalar!("SELECT id FROM albums")
            .with_operation("SELECT", "albums")
            .fetch_all(self.db.pool())
            .await?
            .into_iter()
            .collect();
        let artists: std::collections::HashSet<i64> = sqlx::query_scalar!("SELECT id FROM artists")
            .with_operation("SELECT", "artists")
            .fetch_all(self.db.pool())
            .await?
            .into_iter()
            .collect();
        let mut entries = match tokio::fs::read_dir(&self.cache_dir).await {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(removed),
            Err(err) => return Err(err.into()),
        };
        while let Some(entry) = entries.next_entry().await? {
            let orphan = entry
                .file_name()
                .to_str()
                .and_then(ArtworkOwner::from_dir_name)
                .is_some_and(|owner| match owner {
                    ArtworkOwner::Album(id) => !albums.contains(&id),
                    ArtworkOwner::Artist(id) => !artists.contains(&id),
                });
            if orphan {
                tokio::fs::remove_dir_all(entry.path()).await?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Removes the oldest thumbnails until the cache is under 90% of `max_bytes`.
    #[tracing::instrument(skip(self), fields(cache_bytes), err(level = "info"))]
    pub async fn trim_cache(&self, max_bytes: Option<u64>) -> Result<u64, ArtworkError> {
        let dir = self.cache_dir.clone();
        let span = tracing::Span::current();
        let (total, removed) =
            tokio::task::spawn_blocking(move || span.in_scope(|| trim(&dir, max_bytes))).await??;
        tracing::Span::current().record("cache_bytes", total);
        self.metrics.artwork_cache_size(total);
        Ok(removed)
    }

    #[tracing::instrument(name = "artwork.resize", skip(self, path), fields(queue_wait_ms))]
    async fn resize(&self, path: PathBuf, size: u32) -> Result<Option<Vec<u8>>, ArtworkError> {
        let queued = std::time::Instant::now();
        let permit = Arc::clone(&self.decode_permits).acquire_owned().await?;
        let span = tracing::Span::current();
        span.record(
            "queue_wait_ms",
            u64::try_from(queued.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            span.in_scope(|| match read_source(&path)? {
                Some(bytes) => thumbnail(&bytes, size).map(Some),
                None => Ok(None),
            })
        })
        .await?
    }
}

struct Flight {
    flights: Arc<Flights>,
    key: PathBuf,
    _turn: OwnedMutexGuard<()>,
}

impl Drop for Flight {
    fn drop(&mut self) {
        let mut flights = self.flights.lock().unwrap_or_else(PoisonError::into_inner);
        if flights
            .get(&self.key)
            .is_some_and(|lock| Arc::strong_count(lock) <= 2)
        {
            flights.remove(&self.key);
        }
    }
}

async fn enter(flights: &Arc<Flights>, key: PathBuf) -> Flight {
    let lock = Arc::clone(
        flights
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(key.clone())
            .or_default(),
    );
    Flight {
        flights: Arc::clone(flights),
        key,
        _turn: lock.lock_owned().await,
    }
}

fn cover_etag(file: &str, size: Option<u32>) -> String {
    let key = match size {
        None => format!("{file}\u{1f}original"),
        Some(size) => format!("{file}\u{1f}{size}\u{1f}{THUMBNAIL_VERSION}\u{1f}{JPEG_QUALITY}"),
    };
    tags::hex(&Sha256::digest(key.as_bytes())[..12])
}

fn thumbnail_name(size: u32, etag: &str) -> String {
    format!("{size}-{etag}.jpg")
}

/// Returns the cache size left and how many files were removed.
fn trim(dir: &Path, max_bytes: Option<u64>) -> std::io::Result<(u64, u64)> {
    let mut files = Vec::new();
    let mut removed = 0;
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
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let written = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == REMOTE_FILE {
                continue;
            }
            if name.starts_with(TEMPORARY_PREFIX) {
                let stale = written.elapsed().is_ok_and(|age| age >= STALE_TEMPORARY);
                if stale && remove(&entry.path())? {
                    removed += 1;
                }
                continue;
            }
            files.push((written, meta.len(), entry.path()));
        }
    }
    let mut total: u64 = files.iter().map(|(_, len, _)| len).sum();
    if let Some(max_bytes) = max_bytes
        && total > max_bytes
    {
        let target = max_bytes / 10 * 9;
        files.sort_by_key(|(written, _, _)| *written);
        for (_, len, path) in files {
            if total <= target {
                break;
            }
            if remove(&path)? {
                total -= len;
                removed += 1;
            }
        }
    }
    Ok((total, removed))
}

fn remove(path: &Path) -> std::io::Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn jpeg(bytes: Vec<u8>) -> Image {
    Image {
        len: bytes.len() as u64,
        body: ImageBody::Memory(bytes),
        content_type: "image/jpeg",
    }
}

fn content_type(head: &[u8]) -> &'static str {
    image::guess_format(head).map_or("application/octet-stream", |format| format.to_mime_type())
}

async fn original(path: PathBuf) -> Result<Option<Image>, ArtworkError> {
    if tags::is_audio(&path) {
        let Some(bytes) = tokio::task::spawn_blocking(move || read_source(&path)).await?? else {
            return Ok(None);
        };
        return Ok(Some(Image {
            len: bytes.len() as u64,
            content_type: content_type(&bytes),
            body: ImageBody::Memory(bytes),
        }));
    }
    let mut file = tokio::fs::File::open(&path).await?;
    let len = file.metadata().await?.len();
    if too_large(&path, len) {
        return Ok(None);
    }
    let mut head = Vec::new();
    (&mut file).take(64).read_to_end(&mut head).await?;
    file.rewind().await?;
    Ok(Some(Image {
        body: ImageBody::File(file),
        len,
        content_type: content_type(&head),
    }))
}

fn read_source(path: &Path) -> Result<Option<Vec<u8>>, ArtworkError> {
    let bytes = if tags::is_audio(path) {
        tags::embedded_cover(path)?
    } else {
        let file = std::fs::File::open(path)?;
        if too_large(path, file.metadata()?.len()) {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        file.take(MAX_COVER_BYTES + 1).read_to_end(&mut bytes)?;
        Some(bytes)
    };
    Ok(bytes.filter(|bytes| !too_large(path, bytes.len() as u64)))
}

fn too_large(path: &Path, len: u64) -> bool {
    let too_large = len > MAX_COVER_BYTES;
    if too_large {
        tracing::info!(path = %path.display(), bytes = len, "cover too large");
    }
    too_large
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
        let abandoned = put("3", "tmp-y", 2 * 60 * 60);
        let remote = put("1", REMOTE_FILE, 1_000);

        assert_eq!(
            trim(cache, None).unwrap(),
            (400, 1),
            "without a limit, only the abandoned temporary goes"
        );
        assert!(!abandoned.exists() && in_progress.exists());
        assert_eq!(
            trim(cache, Some(1_000)).unwrap(),
            (400, 0),
            "under the limit"
        );
        assert_eq!(trim(cache, Some(300)).unwrap(), (200, 2));
        assert!(!oldest.exists() && !older.exists());
        assert!(newer.exists() && newest.exists() && in_progress.exists());
        assert!(
            remote.exists(),
            "downloaded covers cannot be rendered again"
        );

        assert_eq!(trim(&cache.join("missing"), Some(1)).unwrap(), (0, 0));
    }

    #[test]
    fn each_cover_variant_has_its_own_etag() {
        let file = "1\u{1f}cover.jpg\u{1f}100\u{1f}5";
        let original = cover_etag(file, None);
        let small = cover_etag(file, Some(256));
        assert_ne!(original, small);
        assert_ne!(small, cover_etag(file, Some(512)));
        assert_ne!(
            small,
            cover_etag("1\u{1f}cover.jpg\u{1f}100\u{1f}6", Some(256))
        );
    }

    #[tokio::test]
    async fn a_waiting_render_serves_the_thumbnail_rendered_before_it() {
        let dir = TempDir::new();
        let cover = dir.join("cover.jpg");
        std::fs::write(&cover, crate::testing::jpeg(800, 400)).unwrap();
        let service = ArtworkService::new(
            Database::open_in_memory().await.unwrap(),
            dir.join("covers"),
            Metrics::new(),
        );
        let source = CoverSource {
            owner: ArtworkOwner::Album(1),
            path: cover,
            size: Some(256),
            etag: "e".to_owned(),
        };
        let cached = dir.join("covers/1/256-e.jpg");

        let first = enter(&service.flights, cached.clone()).await;
        let waiting = tokio::spawn({
            let service = service.clone();
            let source = source.clone();
            async move { service.render(&source).await }
        });
        tokio::time::timeout(Duration::from_secs(30), async {
            while Arc::strong_count(&service.flights.lock().unwrap()[&cached]) < 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the waiting render never registered");
        std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
        std::fs::write(&cached, b"rendered by the first request").unwrap();
        drop(first);

        let image = waiting.await.unwrap().unwrap().unwrap();
        let ImageBody::Memory(bytes) = image.body else {
            panic!("a thumbnail is served from memory");
        };
        assert_eq!(bytes, b"rendered by the first request");
        assert!(service.flights.lock().unwrap().is_empty());
    }
}
