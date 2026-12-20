use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use claveso_protocol::{Role, ScanReport};
use ignore::WalkBuilder;
use ignore::gitignore::GitignoreBuilder;
use sqlx_otel::QueryAnnotateExt as _;
use thiserror::Error;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::album::{self, AlbumArtists, AlbumTrack};
use super::search;
use super::tags::{self, TrackTags};
use crate::catalog::matching::title_key;
use crate::db::{Database, Tx, now_ms};
use crate::library::Library;
use crate::lyrics;
use crate::settings::TagRules;
use claveso_connectors::fold;

/// Files read in parallel and written in one transaction.
const BATCH: usize = 32;
const IGNORE_FILE: &str = ".clavesoignore";
const NO_MEDIA_FILE: &str = ".nomedia";
/// An unchanged folder's cached listing is trusted for this long, then deep-checked again.
const FOLDER_DEEP_INTERVAL_MS: i64 = 24 * 60 * 60 * 1000;
const FOLDER_BATCH: usize = 500;
const SYNC_BATCH: i64 = 1_000;
const ALBUM_SYNC_BATCH: i64 = 200;

#[derive(Debug, Error)]
pub enum ScanError {
    #[error("cannot read library folder {path}: {source}")]
    Unreadable {
        path: String,

        #[source]
        source: std::io::Error,
    },

    #[error("scan cancelled")]
    Cancelled,

    #[error("stopped before marking {missing} of {present} tracks missing at once")]
    TooManyMissing { missing: u64, present: u64 },

    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error(transparent)]
    Clock(#[from] crate::db::ClockMovedBack),

    #[error("scan task failed: {0}")]
    Task(#[from] tokio::task::JoinError),

    #[error(transparent)]
    Playlist(#[from] crate::playlists::PlaylistError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FoundFile {
    relative_path: String,
    absolute: PathBuf,
    size: i64,
    modified_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Existing {
    id: i64,
    relative_path: String,
    size: i64,
    modified_ms: i64,
    pid: String,
    album_id: Option<i64>,
    missing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct FolderRow {
    mtime_ns: i64,
    deep_at: i64,
    cover: Option<(usize, String)>,
    sidecars: Vec<String>,
    playlists: Vec<String>,
    present_tracks: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FolderEntry {
    row: FolderRow,
    skipped: bool,
}

#[derive(Debug, Default)]
struct WalkSummary {
    files: u64,
    folders: HashMap<String, FolderEntry>,
    unreadable: Vec<PathBuf>,
}

enum WalkEvent {
    File(FoundFile),
}

struct Walked {
    covers: HashMap<PathBuf, (usize, String)>,
    sidecars_by_stem: HashMap<String, String>,
    playlists: Vec<String>,
    unreadable: Vec<PathBuf>,
}

#[cfg(test)]
pub async fn scan_library(
    db: &Database,
    library: &Library,
    rules: &TagRules,
    missing_guard: Option<u32>,
    cancel: &CancellationToken,
    progress: impl Fn(ScanReport),
    deep: bool,
) -> Result<ScanReport, ScanError> {
    scan_library_with_hints(
        db,
        library,
        rules,
        missing_guard,
        cancel,
        progress,
        deep,
        &HashSet::new(),
    )
    .await
}

#[allow(
    clippy::too_many_lines,
    reason = "one scan flow: stream the walk, apply batches, then reconcile"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "the scan entry point mirrors the walk and report parameters"
)]
#[tracing::instrument(skip_all, fields(library_id = %library.id), err(level = "info"))]
pub(crate) async fn scan_library_with_hints(
    db: &Database,
    library: &Library,
    rules: &TagRules,
    missing_guard: Option<u32>,
    cancel: &CancellationToken,
    progress: impl Fn(ScanReport),
    deep: bool,
    forced_folders: &HashSet<String>,
) -> Result<ScanReport, ScanError> {
    let fingerprint = tags::fingerprint(rules);
    let reread_all = stored_fingerprint(db, library.id).await? != Some(fingerprint.clone());
    let rules = Arc::new(rules.clone());
    let root = PathBuf::from(&library.root_path);
    let present: i64 = sqlx::query_scalar!(
        "SELECT COUNT(*) FROM tracks WHERE library_id = ? AND missing_at IS NULL",
        library.id
    )
    .with_operation("SELECT", "tracks")
    .fetch_one(db.pool())
    .await?;
    let present = u64::try_from(present).unwrap_or(u64::MAX);
    clear_scan_seen(db, library.id).await?;
    let cached = load_folders(db, library.id).await?;
    let (tx, mut rx) = mpsc::channel::<WalkEvent>(64);
    let walk_root = root.clone();
    let walk_cancel = cancel.clone();
    let forced = forced_folders.clone();
    let walk_span = tracing::info_span!("scan.walk", files = tracing::field::Empty);
    let span_in_walk = walk_span.clone();
    let walker = tokio::task::spawn_blocking(move || {
        span_in_walk.in_scope(|| {
            let mut emit = |event| tx.blocking_send(event).is_ok();
            let result = walk_sync(
                &walk_root,
                &cached,
                deep,
                reread_all,
                &forced,
                &walk_cancel,
                &mut emit,
            );
            if let Ok(summary) = &result {
                tracing::Span::current().record("files", summary.files);
            }
            result
        })
    });

    let mut report = ScanReport::default();
    let mut failures = Vec::new();
    let mut cache = Cache {
        db: db.clone(),
        artists: HashMap::new(),
        albums: HashMap::new(),
        genres: HashMap::new(),
        touched_albums: HashSet::new(),
        touched_artists: HashSet::new(),
    };
    let mut batch = Vec::with_capacity(BATCH);
    let mut aborted: Option<ScanError> = None;
    while let Some(event) = rx.recv().await {
        match event {
            WalkEvent::File(file) => batch.push(file),
        }
        if batch.len() >= BATCH {
            if let Err(err) = process_batch(
                db,
                library.id,
                &root,
                &rules,
                reread_all,
                cancel,
                &mut std::mem::take(&mut batch),
                &mut cache,
                &mut report,
                &mut failures,
            )
            .await
            {
                aborted = Some(err);
                break;
            }
            progress(report);
        }
    }
    if let Some(err) = aborted {
        drop(rx);
        let _ = walker.await;
        return Err(err);
    }
    if !batch.is_empty()
        && let Err(err) = process_batch(
            db,
            library.id,
            &root,
            &rules,
            reread_all,
            cancel,
            &mut batch,
            &mut cache,
            &mut report,
            &mut failures,
        )
        .await
    {
        let _ = walker.await;
        return Err(err);
    }
    let summary = walker.await??;
    if cancel.is_cancelled() {
        return Err(ScanError::Cancelled);
    }
    report.unreadable_dirs = u64::try_from(summary.unreadable.len()).unwrap_or(u64::MAX);

    let mut skipped = Vec::new();
    let mut skipped_unchanged = 0_u64;
    for (folder, entry) in &summary.folders {
        if entry.skipped {
            skipped.push(folder.clone());
            skipped_unchanged += u64::try_from(entry.row.present_tracks).unwrap_or(0);
        }
    }
    for dir in &summary.unreadable {
        mark_unreadable_seen(db, library.id, dir).await?;
    }
    report.found = summary.files + skipped_unchanged;
    report.unchanged += skipped_unchanged;
    let skipped_json = id_list_str(&skipped);

    let missing_row = sqlx::query!(
        r#"SELECT COUNT(*) AS "missing!" FROM tracks t
           WHERE t.library_id = ?1 AND t.missing_at IS NULL
             AND t.folder NOT IN (SELECT value FROM json_each(?2))
             AND NOT EXISTS (SELECT 1 FROM scan_seen s
                             WHERE s.library_id = t.library_id AND s.track_id = t.id)"#,
        library.id,
        skipped_json,
    )
    .with_operation("SELECT", "tracks")
    .fetch_one(db.pool())
    .await?;
    let missing = u64::try_from(missing_row.missing).unwrap_or(u64::MAX);
    if missing_guard.is_some_and(|percent| too_many_missing(missing, present, percent)) {
        clear_scan_seen(db, library.id).await?;
        return Err(ScanError::TooManyMissing { missing, present });
    }

    let view = Walked::from_folders(&summary);
    unfiltered_restores(db, library.id, &mut cache, &mut report).await?;
    mark_vanished(
        db,
        library.id,
        now_ms(),
        &skipped_json,
        &mut cache,
        &mut report,
    )
    .await?;
    reconcile(&mut cache, library.id, &root, &view, &failures).await?;
    save_folders(db, library.id, &summary.folders).await?;
    clear_scan_seen(db, library.id).await?;
    save_fingerprint(db, library.id, &fingerprint).await?;

    progress(report);
    Ok(report)
}

fn too_many_missing(missing: u64, present: u64, percent: u32) -> bool {
    missing.saturating_mul(100) > present.saturating_mul(u64::from(percent))
}

async fn clear_scan_seen(db: &Database, library_id: i64) -> Result<(), sqlx::Error> {
    sqlx::query!("DELETE FROM scan_seen WHERE library_id = ?", library_id)
        .with_operation("DELETE", "scan_seen")
        .execute(db.pool())
        .await?;
    Ok(())
}

async fn load_folders(
    db: &Database,
    library_id: i64,
) -> Result<HashMap<String, FolderRow>, sqlx::Error> {
    let rows = sqlx::query!(
        "SELECT relative_path, mtime_ns, deep_at, cover, cover_rank, sidecars, playlists,
                present_tracks
         FROM scan_folders WHERE library_id = ?",
        library_id
    )
    .with_operation("SELECT", "scan_folders")
    .fetch_all(db.pool())
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            (
                row.relative_path,
                FolderRow {
                    mtime_ns: row.mtime_ns,
                    deep_at: row.deep_at,
                    cover: row
                        .cover
                        .zip(row.cover_rank)
                        .map(|(path, rank)| (usize::try_from(rank).unwrap_or(usize::MAX), path)),
                    sidecars: serde_json::from_str(&row.sidecars).unwrap_or_default(),
                    playlists: serde_json::from_str(&row.playlists).unwrap_or_default(),
                    present_tracks: row.present_tracks,
                },
            )
        })
        .collect())
}

async fn save_folders(
    db: &Database,
    library_id: i64,
    folders: &HashMap<String, FolderEntry>,
) -> Result<(), sqlx::Error> {
    let visited = id_list_str(&folders.keys().cloned().collect::<Vec<_>>());
    sqlx::query!(
        "DELETE FROM scan_folders WHERE library_id = ?1
           AND relative_path NOT IN (SELECT value FROM json_each(?2))",
        library_id,
        visited,
    )
    .with_operation("DELETE", "scan_folders")
    .execute(db.pool())
    .await?;
    let changed: Vec<(&String, &FolderEntry)> =
        folders.iter().filter(|(_, entry)| !entry.skipped).collect();
    if changed.is_empty() {
        return Ok(());
    }
    let changed_json = id_list_str(
        &changed
            .iter()
            .map(|(folder, _)| (*folder).clone())
            .collect::<Vec<_>>(),
    );
    let counts: HashMap<String, i64> = sqlx::query!(
        r#"SELECT folder, COUNT(*) AS "count!" FROM tracks
           WHERE library_id = ?1 AND missing_at IS NULL
             AND folder IN (SELECT value FROM json_each(?2))
           GROUP BY folder"#,
        library_id,
        changed_json,
    )
    .with_operation("SELECT", "tracks")
    .fetch_all(db.pool())
    .await?
    .into_iter()
    .map(|row| (row.folder, row.count))
    .collect();
    for chunk in changed.chunks(FOLDER_BATCH) {
        let mut tx = db.begin_write().await?;
        for (folder, entry) in chunk {
            let row = &entry.row;
            let (cover, rank) = match &row.cover {
                Some((rank, path)) => (
                    Some(path.as_str()),
                    i64::try_from(*rank).ok().or(Some(i64::MAX)),
                ),
                None => (None, None),
            };
            let sidecars = serde_json::to_string(&row.sidecars).unwrap_or_else(|_| "[]".to_owned());
            let playlists =
                serde_json::to_string(&row.playlists).unwrap_or_else(|_| "[]".to_owned());
            let present = counts.get(*folder).copied().unwrap_or(0);
            sqlx::query!(
                "INSERT INTO scan_folders
                   (library_id, relative_path, mtime_ns, deep_at, cover, cover_rank, sidecars,
                    playlists, present_tracks)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT (library_id, relative_path) DO UPDATE SET
                   mtime_ns = excluded.mtime_ns, deep_at = excluded.deep_at,
                   cover = excluded.cover, cover_rank = excluded.cover_rank,
                   sidecars = excluded.sidecars, playlists = excluded.playlists,
                   present_tracks = excluded.present_tracks",
                library_id,
                folder,
                row.mtime_ns,
                row.deep_at,
                cover,
                rank,
                sidecars,
                playlists,
                present,
            )
            .with_operation("INSERT", "scan_folders")
            .execute(&mut tx)
            .await?;
        }
        tx.commit().await?;
        tokio::task::yield_now().await;
    }
    Ok(())
}

fn id_list_str(values: &[String]) -> String {
    serde_json::Value::from(values.to_vec()).to_string()
}

async fn mark_unreadable_seen(
    db: &Database,
    library_id: i64,
    dir: &Path,
) -> Result<(), sqlx::Error> {
    let Some(relative) = dir.to_str() else {
        return Ok(());
    };
    let lower = format!("{relative}/");
    let mut upper = lower.clone();
    upper.pop();
    upper.push('0');
    sqlx::query!(
        "INSERT OR IGNORE INTO scan_seen (library_id, track_id)
         SELECT library_id, id FROM tracks
         WHERE library_id = ?1 AND missing_at IS NULL
           AND relative_path >= ?2 AND relative_path < ?3",
        library_id,
        lower,
        upper,
    )
    .with_operation("INSERT", "scan_seen")
    .execute(db.pool())
    .await?;
    Ok(())
}

#[allow(
    clippy::too_many_lines,
    reason = "one batch: classify, read, move rows and commit together"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "splitting the scan pass would only trade one signature for a context struct"
)]
async fn process_batch(
    db: &Database,
    library_id: i64,
    root: &Path,
    rules: &Arc<TagRules>,
    reread_all: bool,
    cancel: &CancellationToken,
    files: &mut Vec<FoundFile>,
    cache: &mut Cache,
    report: &mut ScanReport,
    failures: &mut Vec<(String, String)>,
) -> Result<(), ScanError> {
    if cancel.is_cancelled() {
        return Err(ScanError::Cancelled);
    }
    report.found += u64::try_from(files.len()).unwrap_or(u64::MAX);
    let paths = id_list_str(
        &files
            .iter()
            .map(|file| file.relative_path.clone())
            .collect::<Vec<_>>(),
    );
    let rows = sqlx::query!(
        r#"SELECT id AS "id!", relative_path, file_size_bytes, file_modified_at, pid, album_id,
                  missing_at IS NOT NULL AS "missing!: bool"
           FROM tracks WHERE library_id = ?1
             AND relative_path IN (SELECT value FROM json_each(?2))"#,
        library_id,
        paths,
    )
    .with_operation("SELECT", "tracks")
    .fetch_all(db.pool())
    .await?;
    let mut by_path: HashMap<String, Existing> = rows
        .into_iter()
        .map(|row| {
            (
                row.relative_path.clone(),
                Existing {
                    id: row.id,
                    relative_path: row.relative_path,
                    size: row.file_size_bytes,
                    modified_ms: row.file_modified_at,
                    pid: row.pid,
                    album_id: row.album_id,
                    missing: row.missing,
                },
            )
        })
        .collect();
    let mut unchanged = Vec::new();
    let mut restore = Vec::new();
    let mut to_read = Vec::with_capacity(files.len());
    for file in files.drain(..) {
        match by_path.remove(&file.relative_path) {
            Some(row)
                if !reread_all && row.size == file.size && row.modified_ms == file.modified_ms =>
            {
                if row.missing {
                    cache.touched_albums.extend(row.album_id);
                    restore.push(row.id);
                } else {
                    report.unchanged += 1;
                    unchanged.push(row.id);
                }
            }
            Some(row) => to_read.push((file, Some(row))),
            None => to_read.push((file, None)),
        }
    }
    let span = tracing::info_span!("scan.batch", files = files.len());
    let _guard = span.enter();
    let read = read_batch(&to_read, rules).await?;
    report.pending = u64::try_from(to_read.len()).unwrap_or(u64::MAX);
    let mut tx = db.begin_write().await?;
    mark_seen(&mut tx, library_id, &unchanged, false).await?;
    if !restore.is_empty() {
        mark_seen(&mut tx, library_id, &restore, true).await?;
    }
    let mut written = Vec::new();
    for ((file, same_path), tags) in to_read.iter().zip(read) {
        report.pending = report.pending.saturating_sub(1);
        let tags = match tags {
            Ok(tags) => tags,
            Err(err) => {
                report.failed += 1;
                failures.push((file.relative_path.clone(), err.to_string()));
                if let Some(row) = same_path {
                    written.push(row.id);
                }
                continue;
            }
        };
        let (target, moved) = match same_path {
            Some(row) => {
                cache.touched_albums.extend(row.album_id);
                (Some(row.id), false)
            }
            None => match moved_candidate(&mut tx, library_id, &tags.pid(), root).await? {
                Some((id, album_id)) => {
                    cache.touched_albums.extend(album_id);
                    (Some(id), true)
                }
                None => (None, false),
            },
        };
        let written_id = write_track(&mut tx, cache, library_id, file, &tags, target).await?;
        written.push(written_id);
        if same_path.is_some() {
            report.updated += 1;
        } else if moved {
            report.moved += 1;
        } else {
            report.added += 1;
        }
    }
    mark_seen(&mut tx, library_id, &written, false).await?;
    if !cache.touched_artists.is_empty() {
        let touched = id_list(cache.touched_artists.drain());
        sync_artist_sort_names(&mut tx, touched).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn mark_seen(
    tx: &mut Tx,
    library_id: i64,
    ids: &[i64],
    restore: bool,
) -> Result<(), sqlx::Error> {
    if ids.is_empty() {
        return Ok(());
    }
    let ids = id_list(ids.iter().copied());
    sqlx::query!(
        "INSERT OR IGNORE INTO scan_seen (library_id, track_id, restore)
         SELECT ?1, value, ?3 FROM json_each(?2)",
        library_id,
        ids,
        restore,
    )
    .with_operation("INSERT", "scan_seen")
    .execute(&mut *tx)
    .await?;
    if restore {
        sqlx::query!(
            "UPDATE scan_seen SET restore = 1
             WHERE library_id = ?1 AND track_id IN (SELECT value FROM json_each(?2))",
            library_id,
            ids,
        )
        .with_operation("UPDATE", "scan_seen")
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

async fn moved_candidate(
    tx: &mut Tx,
    library_id: i64,
    pid: &str,
    root: &Path,
) -> Result<Option<(i64, Option<i64>)>, sqlx::Error> {
    let rows = sqlx::query!(
        r#"SELECT t.id AS "id!", t.relative_path, t.album_id
           FROM tracks t
           WHERE t.library_id = ?1 AND t.pid = ?2
             AND NOT EXISTS (SELECT 1 FROM scan_seen s
                             WHERE s.library_id = t.library_id AND s.track_id = t.id)
           ORDER BY t.id"#,
        library_id,
        pid,
    )
    .with_operation("SELECT", "tracks")
    .fetch_all(&mut *tx)
    .await?;
    for row in rows {
        if !tokio::fs::try_exists(root.join(&row.relative_path))
            .await
            .unwrap_or(true)
        {
            return Ok(Some((row.id, row.album_id)));
        }
    }
    Ok(None)
}

async fn unfiltered_restores(
    db: &Database,
    library_id: i64,
    cache: &mut Cache,
    report: &mut ScanReport,
) -> Result<(), ScanError> {
    let mut after = i64::MIN;
    loop {
        let rows = sqlx::query!(
            r#"SELECT t.id AS "id!", t.album_id FROM tracks t
               JOIN scan_seen s ON s.library_id = t.library_id AND s.track_id = t.id
               WHERE t.library_id = ?1 AND s.restore = 1 AND t.id > ?2
               ORDER BY t.id LIMIT 500"#,
            library_id,
            after,
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(db.pool())
        .await?;
        let Some(last) = rows.last() else {
            break;
        };
        after = last.id;
        let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
        for row in &rows {
            cache.touched_albums.extend(row.album_id);
        }
        let now = now_ms();
        let mut tx = db.begin_write().await?;
        sqlx::query!(
            "UPDATE tracks SET missing_at = NULL, updated_at = ?1
             WHERE id IN (SELECT value FROM json_each(?2))",
            now,
            id_list(ids.iter().copied()),
        )
        .with_operation("UPDATE", "tracks")
        .execute(&mut tx)
        .await?;
        sqlx::query!(
            "UPDATE scan_seen SET restore = 0
             WHERE library_id = ?1 AND track_id IN (SELECT value FROM json_each(?2))",
            library_id,
            id_list(ids.iter().copied()),
        )
        .with_operation("UPDATE", "scan_seen")
        .execute(&mut tx)
        .await?;
        tx.commit().await?;
        report.restored += u64::try_from(ids.len()).unwrap_or(u64::MAX);
        tokio::task::yield_now().await;
    }
    Ok(())
}

async fn mark_vanished(
    db: &Database,
    library_id: i64,
    now: i64,
    skipped_json: &str,
    cache: &mut Cache,
    report: &mut ScanReport,
) -> Result<(), ScanError> {
    let mut after = i64::MIN;
    loop {
        let rows = sqlx::query!(
            r#"SELECT t.id AS "id!", t.album_id FROM tracks t
               WHERE t.library_id = ?1 AND t.missing_at IS NULL AND t.id > ?3
                 AND t.folder NOT IN (SELECT value FROM json_each(?2))
                 AND NOT EXISTS (SELECT 1 FROM scan_seen s
                                 WHERE s.library_id = t.library_id AND s.track_id = t.id)
               ORDER BY t.id LIMIT 500"#,
            library_id,
            skipped_json,
            after,
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(db.pool())
        .await?;
        let Some(last) = rows.last() else {
            break;
        };
        after = last.id;
        let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
        for row in &rows {
            cache.touched_albums.extend(row.album_id);
        }
        let mut tx = db.begin_write().await?;
        sqlx::query!(
            "UPDATE tracks SET missing_at = ?1
             WHERE id IN (SELECT value FROM json_each(?2))",
            now,
            id_list(ids.iter().copied()),
        )
        .with_operation("UPDATE", "tracks")
        .execute(&mut tx)
        .await?;
        tx.commit().await?;
        report.missing += u64::try_from(ids.len()).unwrap_or(u64::MAX);
        tokio::task::yield_now().await;
    }
    Ok(())
}

async fn stored_fingerprint(db: &Database, library_id: i64) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar!(
        "SELECT tags_fingerprint FROM scan_state WHERE library_id = ?",
        library_id
    )
    .with_operation("SELECT", "scan_state")
    .fetch_optional(db.pool())
    .await
    .map(Option::flatten)
}

async fn save_fingerprint(
    db: &Database,
    library_id: i64,
    fingerprint: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "INSERT INTO scan_state (library_id, tags_fingerprint) VALUES (?1, ?2)
         ON CONFLICT (library_id) DO UPDATE SET tags_fingerprint = ?2",
        library_id,
        fingerprint,
    )
    .with_operation("INSERT", "scan_state")
    .execute(db.pool())
    .await?;
    Ok(())
}

const ALBUM_BATCH: usize = 200;
const ARTIST_BATCH: i64 = 5_000;

pub(crate) fn id_list(ids: impl IntoIterator<Item = i64>) -> String {
    serde_json::Value::from(ids.into_iter().collect::<Vec<_>>()).to_string()
}

async fn reconcile(
    cache: &mut Cache,
    library_id: i64,
    root: &Path,
    walked: &Walked,
    failures: &[(String, String)],
) -> Result<(), ScanError> {
    let now = now_ms();
    let mut tx = cache.db.begin_write().await?;
    sync_album_presence(&mut tx, library_id, now).await?;
    tx.commit().await?;
    tokio::task::yield_now().await;

    if !cache.touched_albums.is_empty() {
        let touched: Vec<i64> = cache.touched_albums.iter().copied().collect();
        for chunk in touched.chunks(ALBUM_BATCH) {
            let mut tx = cache.db.begin_write().await?;
            sync_album_attributes(&mut tx, chunk, cache, library_id).await?;
            tx.commit().await?;
            tokio::task::yield_now().await;
        }
    }

    sync_library_artists(&cache.db, library_id).await?;
    tokio::task::yield_now().await;

    sync_album_covers(&cache.db, library_id, walked).await?;
    tokio::task::yield_now().await;

    sync_track_lyrics(&cache.db, library_id, walked).await?;
    tokio::task::yield_now().await;

    crate::playlists::sync_library_playlists(
        &cache.db,
        library_id,
        root,
        &walked.playlists,
        &walked.unreadable,
    )
    .await?;
    tokio::task::yield_now().await;

    let mut tx = cache.db.begin_write().await?;
    sync_unreadable_files(&mut tx, library_id, failures).await?;
    tx.commit().await?;
    Ok(())
}

impl Walked {
    fn from_folders(summary: &WalkSummary) -> Self {
        let mut covers = HashMap::new();
        let mut sidecars_by_stem = HashMap::new();
        let mut playlists = Vec::new();
        for (folder, entry) in &summary.folders {
            playlists.extend(entry.row.playlists.iter().cloned());
            if let Some((rank, cover)) = &entry.row.cover {
                covers.insert(PathBuf::from(folder), (*rank, cover.clone()));
            }
            for sidecar in &entry.row.sidecars {
                let stem = without_extension(sidecar);
                let replace = sidecars_by_stem.get(&stem).is_none_or(|current: &String| {
                    (
                        lyrics::sidecar_priority(Path::new(sidecar)),
                        sidecar.as_str(),
                    ) < (
                        lyrics::sidecar_priority(Path::new(current)),
                        current.as_str(),
                    )
                });
                if replace {
                    sidecars_by_stem.insert(stem, sidecar.clone());
                }
            }
        }
        playlists.sort();
        playlists.dedup();
        Self {
            covers,
            sidecars_by_stem,
            playlists,
            unreadable: summary.unreadable.clone(),
        }
    }
}

fn folder_skippable(
    cached: &HashMap<String, FolderRow>,
    folder: &str,
    mtime_ns: i64,
    deep: bool,
    reread_all: bool,
    forced: bool,
    now: i64,
) -> Option<FolderRow> {
    if deep || reread_all || forced {
        return None;
    }
    cached
        .get(folder)
        .filter(|row| {
            row.mtime_ns == mtime_ns && now.saturating_sub(row.deep_at) < FOLDER_DEEP_INTERVAL_MS
        })
        .cloned()
}

#[allow(
    clippy::too_many_lines,
    reason = "one directory traversal with its folder cache decisions"
)]
fn walk_sync(
    root: &Path,
    cached: &HashMap<String, FolderRow>,
    deep: bool,
    reread_all: bool,
    forced_folders: &HashSet<String>,
    cancel: &CancellationToken,
    emit: &mut dyn FnMut(WalkEvent) -> bool,
) -> Result<WalkSummary, ScanError> {
    if let Err(source) = std::fs::read_dir(root) {
        return Err(ScanError::Unreadable {
            path: root.display().to_string(),
            source,
        });
    }
    let now = now_ms();
    let root_meta = match std::fs::metadata(root) {
        Ok(meta) => meta,
        Err(source) => {
            return Err(ScanError::Unreadable {
                path: root.display().to_string(),
                source,
            });
        }
    };
    let mut summary = WalkSummary::default();
    let mut skipped_dirs: HashSet<PathBuf> = HashSet::new();
    let root_mtime = modified_ns(&root_meta);
    if let Some(row) = folder_skippable(
        cached,
        "",
        root_mtime,
        deep,
        reread_all,
        forced_folders.contains(""),
        now,
    ) {
        skipped_dirs.insert(root.to_path_buf());
        summary
            .folders
            .insert(String::new(), FolderEntry { row, skipped: true });
    } else {
        summary.folders.insert(
            String::new(),
            FolderEntry {
                row: FolderRow {
                    mtime_ns: root_mtime,
                    deep_at: now,
                    ..FolderRow::default()
                },
                skipped: false,
            },
        );
    }
    let mut linked_dirs: Vec<PathBuf> = Vec::new();
    let mut linked_files: HashMap<PathBuf, FoundFile> = HashMap::new();
    let link_root = root.to_path_buf();
    let entries = WalkBuilder::new(root)
        .standard_filters(false)
        .hidden(true)
        .follow_links(true)
        .add_custom_ignore_filename(IGNORE_FILE)
        .filter_entry(move |entry| {
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            if is_dir && entry.path_is_symlink() {
                match link_target(&link_root, entry.path()) {
                    None => {
                        tracing::debug!(path = %entry.path().display(), "skipping link outside the library");
                        return false;
                    }
                    Some(target) if walkable_target(&link_root, &target, true) => return false,
                    _ => {}
                }
            }
            !(is_dir && entry.path().join(NO_MEDIA_FILE).exists())
        })
        .build();
    for entry in entries {
        if cancel.is_cancelled() {
            return Err(ScanError::Cancelled);
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                tracing::warn!(error = %err, "skipping unreadable folder");
                if let Some(path) = error_path(&err).filter(|path| path.exists())
                    && let Ok(relative) = path.strip_prefix(root)
                {
                    summary.unreadable.push(relative.to_path_buf());
                }
                continue;
            }
        };
        if let Some(err) = entry.error() {
            tracing::warn!(error = %err, path = %entry.path().display(), "invalid ignore file");
        }
        let path = entry.path();
        while linked_dirs.last().is_some_and(|dir| !path.starts_with(dir)) {
            linked_dirs.pop();
        }
        if entry.file_type().is_some_and(|kind| kind.is_dir()) {
            if entry.path_is_symlink() {
                linked_dirs.push(path.to_path_buf());
            }
            if path == root {
                continue;
            }
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            let folder = relative.to_string_lossy().into_owned();
            let Ok(meta) = std::fs::metadata(path) else {
                continue;
            };
            let mtime_ns = modified_ns(&meta);
            if let Some(row) = folder_skippable(
                cached,
                &folder,
                mtime_ns,
                deep,
                reread_all,
                forced_folders.contains(&folder),
                now,
            ) {
                skipped_dirs.insert(path.to_path_buf());
                summary
                    .folders
                    .insert(folder, FolderEntry { row, skipped: true });
            } else {
                summary.folders.insert(
                    folder,
                    FolderEntry {
                        row: FolderRow {
                            mtime_ns,
                            deep_at: now,
                            ..FolderRow::default()
                        },
                        skipped: false,
                    },
                );
            }
            continue;
        }
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let (Some(parent), Some(folder_key), Some(relative)) = (
            path.parent(),
            path.parent()
                .and_then(|parent| parent.strip_prefix(root).ok())
                .and_then(Path::to_str),
            path.strip_prefix(root).ok().and_then(Path::to_str),
        ) else {
            continue;
        };
        let linked = entry.path_is_symlink() || !linked_dirs.is_empty();
        let linked_target = if linked {
            let Some(target) = link_target(root, path) else {
                tracing::debug!(path = %path.display(), "skipping link outside the library");
                continue;
            };
            if entry.path_is_symlink() && walkable_target(root, &target, false) {
                continue;
            }
            Some(target)
        } else {
            None
        };
        if skipped_dirs.contains(parent) {
            continue;
        }
        let Some(entry_state) = summary.folders.get_mut(folder_key) else {
            continue;
        };
        if let Some(rank) = tags::cover_rank(path) {
            let replace = entry_state
                .row
                .cover
                .as_ref()
                .is_none_or(|(best, _)| rank < *best);
            if replace {
                entry_state.row.cover = Some((rank, relative.to_owned()));
            }
        } else if crate::playlists::is_playlist_path(path) {
            entry_state.row.playlists.push(relative.to_owned());
        } else if lyrics::is_sidecar(path) {
            entry_state.row.sidecars.push(relative.to_owned());
        } else if tags::is_audio(path)
            && let Ok(meta) = entry.metadata()
        {
            let file = found_file(relative, path, &meta);
            if let Some(target) = linked_target {
                let replace = linked_files.get(&target).is_none_or(|current| {
                    (file.relative_path.len(), &file.relative_path)
                        < (current.relative_path.len(), &current.relative_path)
                });
                if replace {
                    linked_files.insert(target, file);
                }
            } else {
                summary.files += 1;
                if !emit(WalkEvent::File(file)) {
                    return Ok(WalkSummary::default());
                }
            }
        }
    }
    let mut aliases: Vec<FoundFile> = linked_files.into_values().collect();
    aliases.sort_unstable_by(|a, b| a.relative_path.cmp(&b.relative_path));
    for file in aliases {
        summary.files += 1;
        if !emit(WalkEvent::File(file)) {
            return Ok(WalkSummary::default());
        }
    }
    Ok(summary)
}

fn walkable_target(root: &Path, target: &Path, is_dir: bool) -> bool {
    let Ok(relative) = target.strip_prefix(root) else {
        return false;
    };
    if relative.as_os_str().is_empty() {
        return true;
    }
    if relative.components().any(|component| match component {
        Component::Normal(name) => name.to_string_lossy().starts_with('.'),
        _ => true,
    }) {
        return false;
    }
    let visible = root
        .join(relative)
        .ancestors()
        .skip(1)
        .take_while(|dir| dir.starts_with(root))
        .all(|dir| !dir.join(NO_MEDIA_FILE).exists());
    visible && !ignored_by_rules(root, target, is_dir)
}

fn ignored_by_rules(root: &Path, target: &Path, is_dir: bool) -> bool {
    let Some(mut dir) = target.parent() else {
        return false;
    };
    loop {
        if dir.starts_with(root) {
            let ignore_file = dir.join(IGNORE_FILE);
            if ignore_file.is_file() {
                let mut builder = GitignoreBuilder::new(dir);
                builder.add(&ignore_file);
                if let Ok(matcher) = builder.build() {
                    match matcher.matched_path_or_any_parents(target, is_dir) {
                        ignore::Match::Ignore(_) => return true,
                        ignore::Match::Whitelist(_) => return false,
                        ignore::Match::None => {}
                    }
                }
            }
        }
        if dir == root {
            return false;
        }
        let Some(parent) = dir.parent() else {
            return false;
        };
        dir = parent;
    }
}

fn modified_ns(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| {
            i64::try_from(since.as_nanos()).unwrap_or(i64::MAX)
        })
}

fn modified_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

fn found_file(relative: &str, path: &Path, meta: &std::fs::Metadata) -> FoundFile {
    FoundFile {
        relative_path: relative.to_owned(),
        size: i64::try_from(meta.len()).unwrap_or(i64::MAX),
        modified_ms: modified_ms(meta),
        absolute: path.to_path_buf(),
    }
}

fn link_target(root: &Path, path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path)
        .ok()
        .filter(|real| real.starts_with(root))
}

fn error_path(err: &ignore::Error) -> Option<&Path> {
    match err {
        ignore::Error::WithPath { path, .. } => Some(path),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            error_path(err)
        }
        _ => None,
    }
}

fn folder_of(relative_path: &str) -> &str {
    relative_path
        .rfind(std::path::MAIN_SEPARATOR)
        .map_or("", |separator| &relative_path[..separator])
}

async fn read_batch(
    batch: &[(FoundFile, Option<Existing>)],
    rules: &Arc<TagRules>,
) -> Result<Vec<Result<TrackTags, lofty::error::FileParseError>>, ScanError> {
    let mut set = JoinSet::new();
    for (index, (file, _)) in batch.iter().enumerate() {
        let path = file.absolute.clone();
        let rules = Arc::clone(rules);
        set.spawn_blocking(move || (index, tags::read(&path, &rules)));
    }
    let mut results = Vec::with_capacity(batch.len());
    while let Some(joined) = set.join_next().await {
        results.push(joined?);
    }
    results.sort_by_key(|(index, _)| *index);
    Ok(results.into_iter().map(|(_, tags)| tags).collect())
}

struct Cache {
    db: Database,
    artists: HashMap<String, i64>,
    albums: HashMap<String, i64>,
    genres: HashMap<String, i64>,
    /// Albums whose tracks changed this scan; only these are aggregated again.
    touched_albums: HashSet<i64>,
    touched_artists: HashSet<i64>,
}

async fn write_track(
    tx: &mut Tx,
    cache: &mut Cache,
    library_id: i64,
    file: &FoundFile,
    tags: &TrackTags,
    existing_id: Option<i64>,
) -> Result<i64, ScanError> {
    let mut album_artist_ids = Vec::with_capacity(tags.album_artists.len());
    let mut sorts = Vec::new();
    for name in &tags.album_artists {
        let mbid = aligned(&tags.album_artist_mbids, &tags.album_artists, name);
        let artist_id = resolve_artist(tx, cache, name, mbid).await?;
        album_artist_ids.push(artist_id);
        sorts.extend(
            aligned(&tags.album_artist_sorts, &tags.album_artists, name)
                .map(|sort| (artist_id, sort)),
        );
    }
    let album_id = match album::pid(tags, &file.relative_path) {
        Some(pid) => Some(resolve_album(tx, cache, library_id, &pid, tags).await?),
        None => None,
    };
    cache.touched_albums.extend(album_id);
    let row = TrackRow {
        library_id,
        album_id,
        album_artist_ids: serde_json::Value::from(album_artist_ids).to_string(),
        existing_id,
    };
    let track_id = save_track_row(tx, &cache.db, &row, file, tags).await?;
    let replace = existing_id.is_some();
    link_artists(tx, cache, track_id, tags, replace, &mut sorts).await?;
    save_sort_names(tx, cache, track_id, &sorts, replace).await?;
    link_genres(tx, cache, track_id, tags, replace).await?;
    search::index_track(tx, track_id).await?;
    Ok(track_id)
}

struct TrackRow {
    library_id: i64,
    album_id: Option<i64>,
    album_artist_ids: String,
    existing_id: Option<i64>,
}

async fn save_track_row(
    tx: &mut Tx,
    db: &Database,
    row: &TrackRow,
    file: &FoundFile,
    tags: &TrackTags,
) -> Result<i64, ScanError> {
    let TrackRow {
        library_id,
        album_id,
        ref album_artist_ids,
        existing_id,
    } = *row;
    let now = now_ms();
    let pid = tags.pid();
    let match_key = title_key(&tags.title);
    // Sidecars are added once the scan reconciles; a stale path must not outlive a move.
    let lyrics_path = tags.has_lyrics.then_some(file.relative_path.as_str());
    let id = match existing_id {
        Some(id) => id,
        None => db.new_id()?,
    };
    sqlx::query!(
        "INSERT INTO tracks (id, library_id, album_id, relative_path, folder, title, match_key, artist_tag,
                    track_number, track_total, disc_number, disc_total, disc_subtitle, duration_ms, format, bitrate_kbps, sample_rate_hz,
                    bit_depth, channels, file_size_bytes, file_modified_at, isrc,
                    musicbrainz_recording_id, musicbrainz_track_id, has_cover, has_embedded_lyrics,
                    lyrics_path, pid, album_title, album_sort_title, album_artist_ids, release_date,
                    is_compilation, musicbrainz_release_group_id, tag_track_gain_db, tag_track_peak,
                    tag_album_gain_db, tag_album_peak, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                 ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (id) DO UPDATE SET
            album_id = excluded.album_id, relative_path = excluded.relative_path,
            folder = excluded.folder,
            title = excluded.title, match_key = excluded.match_key, artist_tag = excluded.artist_tag,
            track_number = excluded.track_number, track_total = excluded.track_total,
            disc_number = excluded.disc_number, disc_total = excluded.disc_total,
            disc_subtitle = excluded.disc_subtitle,
            duration_ms = excluded.duration_ms, format = excluded.format,
            bitrate_kbps = excluded.bitrate_kbps, sample_rate_hz = excluded.sample_rate_hz,
            bit_depth = excluded.bit_depth, channels = excluded.channels,
            file_size_bytes = excluded.file_size_bytes,
            file_modified_at = excluded.file_modified_at, isrc = excluded.isrc,
            musicbrainz_recording_id = excluded.musicbrainz_recording_id,
            musicbrainz_track_id = excluded.musicbrainz_track_id, has_cover = excluded.has_cover,
            has_embedded_lyrics = excluded.has_embedded_lyrics,
            lyrics_path = excluded.lyrics_path, pid = excluded.pid,
            album_title = excluded.album_title, album_sort_title = excluded.album_sort_title,
            album_artist_ids = excluded.album_artist_ids, release_date = excluded.release_date,
            is_compilation = excluded.is_compilation,
            musicbrainz_release_group_id = excluded.musicbrainz_release_group_id,
            tag_track_gain_db = excluded.tag_track_gain_db,
            tag_track_peak = excluded.tag_track_peak,
            tag_album_gain_db = excluded.tag_album_gain_db,
            tag_album_peak = excluded.tag_album_peak,
            missing_at = NULL, updated_at = excluded.updated_at",
        id,
        library_id,
        album_id,
        file.relative_path,
        folder_of(&file.relative_path),
        tags.title,
        match_key,
        tags.artist_tag,
        tags.track_number,
        tags.track_total,
        tags.disc_number,
        tags.disc_total,
        tags.disc_subtitle,
        tags.duration_ms,
        tags.format,
        tags.bitrate_kbps,
        tags.sample_rate_hz,
        tags.bit_depth,
        tags.channels,
        file.size,
        file.modified_ms,
        tags.isrc,
        tags.mb_recording_id,
        tags.mb_track_id,
        tags.has_cover,
        tags.has_lyrics,
        lyrics_path,
        pid,
        tags.album,
        tags.sort_album,
        album_artist_ids,
        tags.release_date,
        tags.is_compilation,
        tags.mb_release_group_id,
        tags.track_gain_db,
        tags.track_peak,
        tags.album_gain_db,
        tags.album_peak,
        now,
        now,
    )
    .with_operation("INSERT", "tracks")
    .execute(&mut *tx)
    .await?;
    Ok(id)
}

async fn link_artists<'a>(
    tx: &mut Tx,
    cache: &mut Cache,
    track_id: i64,
    tags: &'a TrackTags,
    replace: bool,
    sorts: &mut Vec<(i64, &'a str)>,
) -> Result<(), ScanError> {
    if replace {
        sqlx::query!("DELETE FROM track_artists WHERE track_id = ?", track_id)
            .with_operation("DELETE", "track_artists")
            .execute(&mut *tx)
            .await?;
    }
    let artists = tags.artists.iter().map(|name| {
        let mbid = aligned(&tags.artist_mbids, &tags.artists, name);
        let sort = aligned(&tags.artist_sorts, &tags.artists, name);
        (Role::Artist, name.as_str(), "", mbid, sort)
    });
    let credits = tags.credits.iter().map(|credit| {
        let instrument = credit.instrument.as_deref().unwrap_or_default();
        (credit.role, credit.name.as_str(), instrument, None, None)
    });
    for (position, (role, name, instrument, mbid, sort)) in (0_i64..).zip(artists.chain(credits)) {
        let artist_id = resolve_artist(tx, cache, name, mbid).await?;
        sorts.extend(sort.map(|sort| (artist_id, sort)));
        let role = role.as_str();
        sqlx::query!(
            "INSERT OR IGNORE INTO track_artists (track_id, artist_id, role, instrument, position)
             VALUES (?, ?, ?, ?, ?)",
            track_id,
            artist_id,
            role,
            instrument,
            position,
        )
        .with_operation("INSERT", "track_artists")
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

async fn link_genres(
    tx: &mut Tx,
    cache: &mut Cache,
    track_id: i64,
    tags: &TrackTags,
    replace: bool,
) -> Result<(), sqlx::Error> {
    if replace {
        sqlx::query!("DELETE FROM track_genres WHERE track_id = ?", track_id)
            .with_operation("DELETE", "track_genres")
            .execute(&mut *tx)
            .await?;
    }
    for genre in &tags.genres {
        let genre_id = resolve_genre(tx, cache, genre).await?;
        sqlx::query!(
            "INSERT OR IGNORE INTO track_genres (track_id, genre_id) VALUES (?, ?)",
            track_id,
            genre_id,
        )
        .with_operation("INSERT", "track_genres")
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

async fn save_sort_names(
    tx: &mut Tx,
    cache: &mut Cache,
    track_id: i64,
    sorts: &[(i64, &str)],
    replace: bool,
) -> Result<(), sqlx::Error> {
    if replace {
        let previous = sqlx::query_scalar!(
            "DELETE FROM artist_sort_names WHERE track_id = ? RETURNING artist_id",
            track_id
        )
        .with_operation("DELETE", "artist_sort_names")
        .fetch_all(&mut *tx)
        .await?;
        cache.touched_artists.extend(previous);
    }
    for &(artist_id, sort) in sorts {
        sqlx::query!(
            "INSERT OR IGNORE INTO artist_sort_names (track_id, artist_id, sort_name)
             VALUES (?, ?, ?)",
            track_id,
            artist_id,
            sort,
        )
        .with_operation("INSERT", "artist_sort_names")
        .execute(&mut *tx)
        .await?;
        cache.touched_artists.insert(artist_id);
    }
    Ok(())
}

/// Per-artist values (`MusicBrainz` ids, sort names) only line up with names when both lists have the same length.
fn aligned<'a>(values: &'a [String], names: &[String], name: &String) -> Option<&'a str> {
    if values.len() != names.len() {
        return None;
    }
    let index = names.iter().position(|candidate| candidate == name)?;
    values.get(index).map(String::as_str)
}

async fn resolve_artist(
    tx: &mut Tx,
    cache: &mut Cache,
    name: &str,
    mbid: Option<&str>,
) -> Result<i64, ScanError> {
    let key = mbid.map_or_else(
        || format!("name:{}", name.to_ascii_lowercase()),
        |id| format!("mb:{id}"),
    );
    if let Some(id) = cache.artists.get(&key) {
        return Ok(*id);
    }
    let found = match mbid {
        Some(mbid) => {
            let row = sqlx::query!(
                r#"SELECT id AS "id!", name FROM artists WHERE musicbrainz_id = ?"#,
                mbid
            )
            .with_operation("SELECT", "artists")
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(row) = &row
                && row.name != name
            {
                rename_artist(tx, row.id, name).await?;
            }
            row.map(|row| row.id)
        }
        None => sqlx::query_scalar!(
            r#"SELECT id AS "id" FROM artists WHERE name = ? COLLATE NOCASE ORDER BY created_at LIMIT 1"#,
            name
        )
        .with_operation("SELECT", "artists")
        .fetch_optional(&mut *tx)
        .await?,
    };
    let id = if let Some(id) = found {
        id
    } else {
        let id = cache.db.new_id()?;
        let now = now_ms();
        let match_key = fold(name);
        sqlx::query!(
            "INSERT INTO artists (id, name, musicbrainz_id, match_key, created_at, updated_at)
                 VALUES (?, ?, ?, ?, ?, ?)",
            id,
            name,
            mbid,
            match_key,
            now,
            now,
        )
        .with_operation("INSERT", "artists")
        .execute(&mut *tx)
        .await?;
        search::index_artist(tx, id, name).await?;
        id
    };
    cache.artists.insert(key, id);
    Ok(id)
}

async fn rename_artist(tx: &mut Tx, id: i64, name: &str) -> Result<(), sqlx::Error> {
    let now = now_ms();
    let match_key = fold(name);
    sqlx::query!(
        "UPDATE artists SET name = ?, match_key = ?, updated_at = ? WHERE id = ?",
        name,
        match_key,
        now,
        id
    )
    .with_operation("UPDATE", "artists")
    .execute(&mut *tx)
    .await?;
    search::index_artist(tx, id, name).await?;
    let albums = sqlx::query_scalar!(
        r#"SELECT album_id AS "album_id!" FROM album_artists WHERE artist_id = ?"#,
        id
    )
    .with_operation("SELECT", "album_artists")
    .fetch_all(&mut *tx)
    .await?;
    for album in albums {
        search::index_album(tx, album).await?;
    }
    let tracks = sqlx::query_scalar!(
        r#"SELECT DISTINCT track_id AS "track_id!" FROM track_artists WHERE artist_id = ?"#,
        id
    )
    .with_operation("SELECT", "track_artists")
    .fetch_all(&mut *tx)
    .await?;
    for track in tracks {
        search::index_track(tx, track).await?;
    }
    Ok(())
}

/// Attributes are set when the scan reconciles, from all of the album's tracks.
async fn resolve_album(
    tx: &mut Tx,
    cache: &mut Cache,
    library_id: i64,
    pid: &str,
    tags: &TrackTags,
) -> Result<i64, ScanError> {
    if let Some(id) = cache.albums.get(pid) {
        return Ok(*id);
    }
    let found = sqlx::query_scalar!(
        "SELECT id FROM albums WHERE library_id = ? AND pid = ?",
        library_id,
        pid
    )
    .with_operation("SELECT", "albums")
    .fetch_optional(&mut *tx)
    .await?;
    let id = if let Some(id) = found {
        id
    } else {
        let id = cache.db.new_id()?;
        let now = now_ms();
        sqlx::query!(
            "INSERT INTO albums (id, library_id, title, sort_title, release_date, is_compilation,
                    musicbrainz_release_id, musicbrainz_release_group_id, pid, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            id,
            library_id,
            tags.album,
            tags.sort_album,
            tags.release_date,
            tags.is_compilation,
            tags.mb_release_id,
            tags.mb_release_group_id,
            pid,
            now,
            now,
        )
        .with_operation("INSERT", "albums")
        .execute(&mut *tx)
        .await?;
        search::index_album(tx, id).await?;
        id
    };
    cache.albums.insert(pid.to_owned(), id);
    Ok(id)
}

async fn link_album_artists(
    tx: &mut Tx,
    album_id: i64,
    artist_ids: &[i64],
    replace: bool,
) -> Result<(), sqlx::Error> {
    if replace {
        sqlx::query!("DELETE FROM album_artists WHERE album_id = ?", album_id)
            .with_operation("DELETE", "album_artists")
            .execute(&mut *tx)
            .await?;
    }
    for (position, artist_id) in (0_i64..).zip(artist_ids) {
        sqlx::query!(
            "INSERT OR IGNORE INTO album_artists (album_id, artist_id, position)
             VALUES (?, ?, ?)",
            album_id,
            artist_id,
            position,
        )
        .with_operation("INSERT", "album_artists")
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

async fn resolve_genre(tx: &mut Tx, cache: &mut Cache, name: &str) -> Result<i64, sqlx::Error> {
    let key = name.to_ascii_lowercase();
    if let Some(id) = cache.genres.get(&key) {
        return Ok(*id);
    }
    sqlx::query!(
        "INSERT INTO genres (name) VALUES (?) ON CONFLICT (name) DO NOTHING",
        name
    )
    .with_operation("INSERT", "genres")
    .execute(&mut *tx)
    .await?;
    let id = sqlx::query_scalar!(r#"SELECT id AS "id!" FROM genres WHERE name = ?"#, name)
        .with_operation("SELECT", "genres")
        .fetch_one(&mut *tx)
        .await?;
    cache.genres.insert(key, id);
    Ok(id)
}

async fn sync_album_presence(tx: &mut Tx, library_id: i64, now: i64) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "UPDATE albums SET missing_at = ?1
         WHERE library_id = ?2 AND missing_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM tracks t
                           WHERE t.album_id = albums.id AND t.missing_at IS NULL)",
        now,
        library_id,
    )
    .with_operation("UPDATE", "albums")
    .execute(&mut *tx)
    .await?;
    sqlx::query!(
        "UPDATE albums SET missing_at = NULL
         WHERE library_id = ? AND missing_at IS NOT NULL
           AND EXISTS (SELECT 1 FROM tracks t
                       WHERE t.album_id = albums.id AND t.missing_at IS NULL)",
        library_id,
    )
    .with_operation("UPDATE", "albums")
    .execute(&mut *tx)
    .await?;
    Ok(())
}

async fn sync_album_attributes(
    tx: &mut Tx,
    albums: &[i64],
    cache: &mut Cache,
    library_id: i64,
) -> Result<(), ScanError> {
    let touched = id_list(albums.iter().copied());
    let tracks = sqlx::query!(
        r#"SELECT t.album_id AS "album_id!", t.album_title, t.album_sort_title, t.release_date,
                  t.is_compilation AS "is_compilation: bool", t.album_artist_ids,
                  t.musicbrainz_release_group_id, t.file_modified_at,
                  (SELECT json_group_array(artist_id) FROM
                     (SELECT ta.artist_id FROM track_artists ta
                       WHERE ta.track_id = t.id AND ta.role = 'artist' ORDER BY ta.position))
                    AS "artist_ids!: String"
           FROM tracks t
           WHERE t.library_id = ?1 AND t.missing_at IS NULL
             AND t.album_id IN (SELECT value FROM json_each(?2))
           ORDER BY t.album_id, t.disc_number, t.track_number, t.relative_path"#,
        library_id,
        touched,
    )
    .with_operation("SELECT", "tracks")
    .fetch_all(&mut *tx)
    .await?;
    let stored: HashMap<i64, _> = sqlx::query!(
        r#"SELECT al.id AS "id!", al.title, al.sort_title, al.release_date,
                  al.is_compilation AS "is_compilation: bool", al.musicbrainz_release_group_id,
                  (SELECT json_group_array(artist_id) FROM
                     (SELECT aa.artist_id FROM album_artists aa
                       WHERE aa.album_id = al.id ORDER BY aa.position))
                    AS "artist_ids!: String"
           FROM albums al
           WHERE al.library_id = ?1 AND al.missing_at IS NULL
             AND al.id IN (SELECT value FROM json_each(?2))"#,
        library_id,
        touched,
    )
    .with_operation("SELECT", "albums")
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(|row| (row.id, row))
    .collect();
    let ids = |json: &str| serde_json::from_str::<Vec<i64>>(json).unwrap_or_default();
    let mut various = None;
    for group in tracks.chunk_by(|a, b| a.album_id == b.album_id) {
        let album_id = group[0].album_id;
        let Some(current) = stored.get(&album_id) else {
            continue;
        };
        let members: Vec<AlbumTrack> = group
            .iter()
            .map(|row| AlbumTrack {
                title: row.album_title.clone(),
                sort_title: row.album_sort_title.clone(),
                release_date: row.release_date.clone(),
                is_compilation: row.is_compilation,
                album_artists: ids(&row.album_artist_ids),
                artists: ids(&row.artist_ids),
                release_group_id: row.musicbrainz_release_group_id.clone(),
                modified_ms: row.file_modified_at,
            })
            .collect();
        let mut attributes = album::aggregate(&members);
        // The metadata job fills it in when no file is tagged with one.
        attributes.release_group_id = attributes
            .release_group_id
            .take()
            .or_else(|| current.musicbrainz_release_group_id.clone());
        let artist_ids = match &attributes.artists {
            AlbumArtists::Ids(ids) => ids.clone(),
            AlbumArtists::Various => {
                let id = match various {
                    Some(id) => id,
                    None => various_artists(tx, cache).await?,
                };
                various = Some(id);
                vec![id]
            }
        };
        let title = attributes
            .title
            .clone()
            .unwrap_or_else(|| current.title.clone());
        if title == current.title
            && attributes.sort_title == current.sort_title
            && attributes.release_date == current.release_date
            && attributes.is_compilation == current.is_compilation
            && attributes.release_group_id == current.musicbrainz_release_group_id
            && artist_ids == ids(&current.artist_ids)
        {
            continue;
        }
        let retitled = title != current.title;
        let saved = SavedAlbum {
            id: album_id,
            title,
            attributes,
            artist_ids,
        };
        save_album(tx, &saved, retitled).await?;
    }
    Ok(())
}

/// Reuses a "Various Artists" made from tags, giving it the official id, so there is only one.
async fn various_artists(tx: &mut Tx, cache: &mut Cache) -> Result<i64, ScanError> {
    sqlx::query!(
        "UPDATE artists SET musicbrainz_id = ?1
          WHERE id = (SELECT id FROM artists
                       WHERE musicbrainz_id IS NULL AND name = ?2 COLLATE NOCASE
                       ORDER BY created_at LIMIT 1)
            AND NOT EXISTS (SELECT 1 FROM artists WHERE musicbrainz_id = ?1)",
        album::VARIOUS_ARTISTS_MBID,
        album::VARIOUS_ARTISTS,
    )
    .with_operation("UPDATE", "artists")
    .execute(&mut *tx)
    .await?;
    resolve_artist(
        tx,
        cache,
        album::VARIOUS_ARTISTS,
        Some(album::VARIOUS_ARTISTS_MBID),
    )
    .await
}

struct SavedAlbum {
    id: i64,
    title: String,
    attributes: album::AlbumAttributes,
    artist_ids: Vec<i64>,
}

async fn save_album(tx: &mut Tx, saved: &SavedAlbum, retitled: bool) -> Result<(), sqlx::Error> {
    let now = now_ms();
    sqlx::query!(
        "UPDATE albums SET title = ?, sort_title = ?, release_date = ?, is_compilation = ?,
                musicbrainz_release_group_id = ?, updated_at = ?
         WHERE id = ?",
        saved.title,
        saved.attributes.sort_title,
        saved.attributes.release_date,
        saved.attributes.is_compilation,
        saved.attributes.release_group_id,
        now,
        saved.id,
    )
    .with_operation("UPDATE", "albums")
    .execute(&mut *tx)
    .await?;
    link_album_artists(tx, saved.id, &saved.artist_ids, true).await?;
    search::index_album(tx, saved.id).await?;
    if retitled {
        let tracks = sqlx::query_scalar!("SELECT id FROM tracks WHERE album_id = ?", saved.id)
            .with_operation("SELECT", "tracks")
            .fetch_all(&mut *tx)
            .await?;
        for track in tracks {
            search::index_track(tx, track).await?;
        }
    }
    Ok(())
}

async fn sync_library_artists(db: &Database, library_id: i64) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "DELETE FROM library_artists WHERE library_id = ?",
        library_id
    )
    .with_operation("DELETE", "library_artists")
    .execute(db.pool())
    .await?;
    tokio::task::yield_now().await;

    let mut after = i64::MIN;
    loop {
        // Without the hint the keyset query sorts the whole library per chunk.
        let ids: Vec<i64> = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM tracks NOT INDEXED
               WHERE library_id = ?1 AND missing_at IS NULL AND id > ?2
               ORDER BY id LIMIT ?3"#,
            library_id,
            after,
            ARTIST_BATCH,
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(db.pool())
        .await?;
        let Some(end) = ids.last().copied() else {
            break;
        };
        let mut tx = db.begin_write().await?;
        sqlx::query!(
            "INSERT INTO library_artists (library_id, artist_id, role)
             SELECT ?1, ta.artist_id, ta.role FROM track_artists ta
             WHERE ta.track_id IN (SELECT value FROM json_each(?2))
             ON CONFLICT DO NOTHING",
            library_id,
            id_list(ids),
        )
        .with_operation("INSERT", "library_artists")
        .execute(&mut tx)
        .await?;
        tx.commit().await?;
        after = end;
        tokio::task::yield_now().await;
    }

    let mut after = i64::MIN;
    loop {
        let ids: Vec<i64> = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM albums NOT INDEXED
               WHERE library_id = ?1 AND missing_at IS NULL AND id > ?2
               ORDER BY id LIMIT ?3"#,
            library_id,
            after,
            ARTIST_BATCH,
        )
        .with_operation("SELECT", "albums")
        .fetch_all(db.pool())
        .await?;
        let Some(end) = ids.last().copied() else {
            break;
        };
        let mut tx = db.begin_write().await?;
        sqlx::query!(
            "INSERT INTO library_artists (library_id, artist_id, role)
             SELECT ?1, aa.artist_id, 'album_artist' FROM album_artists aa
             WHERE aa.album_id IN (SELECT value FROM json_each(?2))
             ON CONFLICT DO NOTHING",
            library_id,
            id_list(ids),
        )
        .with_operation("INSERT", "library_artists")
        .execute(&mut tx)
        .await?;
        tx.commit().await?;
        after = end;
        tokio::task::yield_now().await;
    }
    Ok(())
}

/// The most common tagged sort name wins; ties go to the first in order.
pub(super) async fn sync_artist_sort_names(tx: &mut Tx, ids: String) -> Result<(), sqlx::Error> {
    let now = now_ms();
    sqlx::query!(
        "UPDATE artists SET sort_name = best.sort_name, updated_at = ?1
         FROM (SELECT ids.value AS id,
                      (SELECT s.sort_name FROM artist_sort_names s
                       WHERE s.artist_id = ids.value
                       GROUP BY s.sort_name ORDER BY COUNT(*) DESC, s.sort_name LIMIT 1) AS sort_name
               FROM json_each(?2) ids) best
         WHERE artists.id = best.id AND artists.sort_name IS NOT best.sort_name",
        now,
        ids,
    )
    .with_operation("UPDATE", "artists")
    .execute(&mut *tx)
    .await?;
    Ok(())
}

async fn sync_album_covers(
    db: &Database,
    library_id: i64,
    walked: &Walked,
) -> Result<(), sqlx::Error> {
    let mut after = i64::MIN;
    loop {
        let album_ids: Vec<i64> = sqlx::query_scalar!(
            r#"SELECT DISTINCT t.album_id AS "album_id!"
               FROM tracks t JOIN albums al ON al.id = t.album_id
               WHERE t.library_id = ?1 AND t.missing_at IS NULL
                 AND t.album_id IS NOT NULL AND t.album_id > ?2
               ORDER BY t.album_id LIMIT ?3"#,
            library_id,
            after,
            ALBUM_SYNC_BATCH,
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(db.pool())
        .await?;
        let Some(&last) = album_ids.last() else {
            break;
        };
        after = last;
        let rows = sqlx::query!(
            r#"SELECT t.album_id AS "album_id!", t.relative_path,
                      t.has_cover AS "has_cover: bool", al.cover_path
               FROM tracks t JOIN albums al ON al.id = t.album_id
               WHERE t.library_id = ?1 AND t.missing_at IS NULL
                 AND t.album_id IN (SELECT value FROM json_each(?2))
               ORDER BY t.album_id, t.disc_number, t.track_number, t.relative_path"#,
            library_id,
            id_list(album_ids.iter().copied()),
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(db.pool())
        .await?;
        let mut changes: Vec<(i64, Option<String>)> = Vec::new();
        for album in rows.chunk_by(|a, b| a.album_id == b.album_id) {
            let tracks: Vec<(&str, bool)> = album
                .iter()
                .map(|row| (row.relative_path.as_str(), row.has_cover))
                .collect();
            let unreadable = tracks.iter().any(|(path, _)| {
                walked
                    .unreadable
                    .iter()
                    .any(|dir| Path::new(path).starts_with(dir))
            });
            let cover = pick_cover(&tracks, &walked.covers);
            if unreadable || cover.as_deref() == album[0].cover_path.as_deref() {
                continue;
            }
            changes.push((album[0].album_id, cover));
        }
        if !changes.is_empty() {
            let mut tx = db.begin_write().await?;
            for (album_id, cover) in &changes {
                sqlx::query!(
                    "UPDATE albums SET cover_path = ? WHERE id = ?",
                    cover,
                    album_id,
                )
                .with_operation("UPDATE", "albums")
                .execute(&mut tx)
                .await?;
            }
            tx.commit().await?;
        }
        tokio::task::yield_now().await;
    }
    Ok(())
}

async fn sync_track_lyrics(
    db: &Database,
    library_id: i64,
    walked: &Walked,
) -> Result<(), sqlx::Error> {
    let mut after = i64::MIN;
    loop {
        let rows = sqlx::query!(
            r#"SELECT id AS "id!", relative_path, lyrics_path,
                      has_embedded_lyrics AS "embedded: bool"
               FROM tracks WHERE library_id = ?1 AND missing_at IS NULL AND id > ?2
               ORDER BY id LIMIT ?3"#,
            library_id,
            after,
            SYNC_BATCH,
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(db.pool())
        .await?;
        let Some(last) = rows.last() else {
            break;
        };
        after = last.id;
        let mut changes: Vec<(i64, Option<String>)> = Vec::new();
        for row in &rows {
            let path = Path::new(&row.relative_path);
            if walked.unreadable.iter().any(|dir| path.starts_with(dir)) {
                continue;
            }
            let lyrics = pick_lyrics(&row.relative_path, row.embedded, &walked.sidecars_by_stem);
            if lyrics.as_deref() == row.lyrics_path.as_deref() {
                continue;
            }
            changes.push((row.id, lyrics));
        }
        if !changes.is_empty() {
            let mut tx = db.begin_write().await?;
            for (track_id, lyrics) in &changes {
                sqlx::query!(
                    "UPDATE tracks SET lyrics_path = ? WHERE id = ?",
                    lyrics,
                    track_id,
                )
                .with_operation("UPDATE", "tracks")
                .execute(&mut tx)
                .await?;
            }
            tx.commit().await?;
        }
        tokio::task::yield_now().await;
    }
    Ok(())
}

fn pick_lyrics(
    relative_path: &str,
    embedded: bool,
    sidecars: &HashMap<String, String>,
) -> Option<String> {
    sidecars
        .get(&without_extension(relative_path))
        .cloned()
        .or_else(|| embedded.then(|| relative_path.to_owned()))
}

fn without_extension(relative_path: &str) -> String {
    let path = Path::new(relative_path);
    match path.extension().and_then(|ext| ext.to_str()) {
        Some(ext) => relative_path[..relative_path.len() - ext.len() - 1].to_owned(),
        None => relative_path.to_owned(),
    }
}

async fn sync_unreadable_files(
    tx: &mut Tx,
    library_id: i64,
    failures: &[(String, String)],
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "DELETE FROM unreadable_files WHERE library_id = ?",
        library_id
    )
    .with_operation("DELETE", "unreadable_files")
    .execute(&mut *tx)
    .await?;
    for (path, error) in failures {
        sqlx::query!(
            "INSERT INTO unreadable_files (library_id, relative_path, error) VALUES (?, ?, ?)",
            library_id,
            path,
            error,
        )
        .with_operation("INSERT", "unreadable_files")
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

fn pick_cover(
    tracks: &[(&str, bool)],
    covers: &HashMap<PathBuf, (usize, String)>,
) -> Option<String> {
    let folder_cover = |path: &str| {
        let folder = Path::new(path).parent()?;
        covers.get(folder).or_else(|| {
            let name = folder.file_name()?.to_str()?;
            album::is_disc_folder(name)
                .then(|| covers.get(folder.parent()?))
                .flatten()
        })
    };
    tracks
        .iter()
        .find_map(|(path, _)| folder_cover(path))
        .map(|(_, cover)| cover.clone())
        .or_else(|| {
            tracks
                .iter()
                .find(|(_, has_cover)| *has_cover)
                .map(|(path, _)| (*path).to_owned())
        })
}

#[cfg(test)]
mod tests {
    use lofty::prelude::*;

    use super::*;
    use crate::library::LibraryService;
    use crate::testing::{TempDir, embed_cover, jpeg, put, retag, scan};

    async fn library(root: &Path) -> (Database, Library) {
        let db = Database::open_in_memory().await.unwrap();
        let libraries = LibraryService::new(db.clone());
        let id = libraries
            .create("Music", root.to_str().unwrap(), None)
            .await
            .unwrap();
        (db, libraries.get(id).await.unwrap())
    }

    async fn count(db: &Database, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(db.pool()).await.unwrap()
    }

    fn collect_walk(root: &Path) -> (Vec<FoundFile>, WalkSummary) {
        let mut files = Vec::new();
        let summary = walk_sync(
            root,
            &HashMap::new(),
            true,
            false,
            &HashSet::new(),
            &CancellationToken::new(),
            &mut |event| {
                let WalkEvent::File(file) = event;
                files.push(file);
                true
            },
        )
        .unwrap();
        (files, summary)
    }

    async fn track_id(db: &Database, relative_path: &str) -> i64 {
        sqlx::query_scalar("SELECT id FROM tracks WHERE relative_path = ?")
            .bind(relative_path)
            .fetch_one(db.pool())
            .await
            .unwrap()
    }

    const ONE: &[(ItemKey, &str)] = &[
        (ItemKey::TrackTitle, "One"),
        (ItemKey::TrackArtist, "Alice"),
        (ItemKey::AlbumArtist, "Alice"),
        (ItemKey::AlbumTitle, "Album X"),
        (ItemKey::TrackNumber, "1"),
        (ItemKey::Genre, "Rock"),
        (ItemKey::RecordingDate, "2020"),
    ];
    const TWO: &[(ItemKey, &str)] = &[
        (ItemKey::TrackTitle, "Two"),
        (ItemKey::TrackArtist, "Alice; Bob"),
        (ItemKey::AlbumArtist, "Alice"),
        (ItemKey::AlbumTitle, "Album X"),
        (ItemKey::TrackNumber, "2"),
        (ItemKey::RecordingDate, "2020"),
    ];

    #[tokio::test]
    async fn scan_lifecycle_adds_skips_updates_moves_misses_and_restores() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        put(&root, "a/01.flac", "silence.flac", ONE);
        put(&root, "a/02.mp3", "silence.mp3", TWO);
        put(&root, "b/untagged.flac", "silence.flac", &[]);
        put(&root, ".hidden/x.flac", "silence.flac", &[]);
        std::fs::write(root.join("notes.txt"), b"not audio").unwrap();
        let (db, library) = library(&root).await;

        let first = scan(&db, &library).await;
        assert_eq!(
            (first.found, first.added, first.failed),
            (3, 3, 0),
            "{first:?}"
        );
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM artists").await,
            2,
            "Alice and Bob"
        );
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM albums").await,
            1,
            "both on Album X"
        );
        assert_eq!(count(&db, "SELECT COUNT(*) FROM track_artists").await, 3);
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM albums WHERE release_date = '2020'"
            )
            .await,
            1
        );
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM genres WHERE name = 'Rock'").await,
            1
        );

        let again = scan(&db, &library).await;
        assert_eq!(
            (again.unchanged, again.added, again.updated),
            (3, 0, 0),
            "{again:?}"
        );

        retag(
            &root.join("a/01.flac"),
            &[(ItemKey::TrackTitle, "One, remastered")],
        );
        let edited = scan(&db, &library).await;
        assert_eq!((edited.updated, edited.unchanged), (1, 2), "{edited:?}");

        let two = track_id(&db, "a/02.mp3").await;
        std::fs::create_dir_all(root.join("c")).unwrap();
        std::fs::rename(root.join("a/02.mp3"), root.join("c/02.mp3")).unwrap();
        let moved = scan(&db, &library).await;
        assert_eq!(
            (moved.moved, moved.added, moved.missing),
            (1, 0, 0),
            "{moved:?}"
        );
        assert_eq!(
            track_id(&db, "c/02.mp3").await,
            two,
            "history keeps pointing at it"
        );

        let outside = dir.join("outside.flac");
        std::fs::rename(root.join("b/untagged.flac"), &outside).unwrap();
        let gone = scan(&db, &library).await;
        assert_eq!(gone.missing, 1, "{gone:?}");
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM tracks WHERE missing_at IS NOT NULL"
            )
            .await,
            1
        );

        std::fs::rename(&outside, root.join("b/untagged.flac")).unwrap();
        let back = scan(&db, &library).await;
        assert_eq!((back.restored, back.missing), (1, 0), "{back:?}");
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM tracks WHERE missing_at IS NOT NULL"
            )
            .await,
            0
        );
    }

    #[tokio::test]
    async fn albums_go_missing_with_their_last_track() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        put(&root, "a/01.flac", "silence.flac", ONE);
        let (db, library) = library(&root).await;
        scan(&db, &library).await;

        std::fs::remove_file(root.join("a/01.flac")).unwrap();
        scan(&db, &library).await;
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM albums WHERE missing_at IS NOT NULL"
            )
            .await,
            1
        );
    }

    #[tokio::test]
    async fn unreadable_files_count_as_failed() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        std::fs::write(root.join("broken.mp3"), b"definitely not audio").unwrap();
        put(&root, "ok.flac", "silence.flac", &[]);
        let (db, library) = library(&root).await;

        let report = scan(&db, &library).await;
        assert_eq!((report.added, report.failed), (1, 1), "{report:?}");
    }

    #[tokio::test]
    async fn an_unreadable_root_fails_instead_of_marking_everything_missing() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        put(&root, "a/01.flac", "silence.flac", ONE);
        let (db, library) = library(&root).await;
        scan(&db, &library).await;

        std::fs::remove_dir_all(&root).unwrap();
        let err = scan_library(
            &db,
            &library,
            &TagRules::default(),
            None,
            &CancellationToken::new(),
            |_| {},
            true,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ScanError::Unreadable { .. }), "{err}");
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM tracks WHERE missing_at IS NULL").await,
            1
        );
    }

    async fn guarded(
        db: &Database,
        library: &Library,
        percent: u32,
    ) -> Result<ScanReport, ScanError> {
        scan_library(
            db,
            library,
            &TagRules::default(),
            Some(percent),
            &CancellationToken::new(),
            |_| {},
            true,
        )
        .await
    }

    #[tokio::test]
    async fn an_empty_mount_stops_the_scan_before_anything_goes_missing() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        for path in ["a/01.flac", "a/02.flac", "b/01.flac"] {
            put(&root, path, "silence.flac", &[(ItemKey::TrackTitle, path)]);
        }
        let (db, library) = library(&root).await;
        scan(&db, &library).await;

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::create_dir(&root).unwrap();
        let err = guarded(&db, &library, 50).await.unwrap_err();
        assert!(
            matches!(
                err,
                ScanError::TooManyMissing {
                    missing: 3,
                    present: 3
                }
            ),
            "{err}"
        );
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM tracks WHERE missing_at IS NULL").await,
            3,
            "an unmounted share is a readable empty folder"
        );

        let report = scan(&db, &library).await;
        assert_eq!(report.missing, 3, "an unguarded scan marks them missing");
    }

    #[tokio::test]
    async fn the_guard_counts_only_tracks_that_would_really_go_missing() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        for path in ["a/01.flac", "a/02.flac", "a/03.flac", "b/01.flac"] {
            put(&root, path, "silence.flac", &[(ItemKey::TrackTitle, path)]);
        }
        let (db, library) = library(&root).await;
        scan(&db, &library).await;

        std::fs::rename(root.join("a"), root.join("moved")).unwrap();
        let report = guarded(&db, &library, 50).await.unwrap();
        assert_eq!((report.moved, report.missing), (3, 0), "{report:?}");

        std::fs::remove_file(root.join("b/01.flac")).unwrap();
        std::fs::remove_file(root.join("moved/01.flac")).unwrap();
        let report = guarded(&db, &library, 50).await.unwrap();
        assert_eq!(report.missing, 2, "exactly half is not more than half");

        std::fs::remove_file(root.join("moved/02.flac")).unwrap();
        let report = guarded(&db, &library, 50).await.unwrap();
        assert_eq!(
            report.missing, 1,
            "already missing tracks do not count again"
        );
    }

    #[test]
    fn the_guard_trips_only_above_the_share() {
        assert!(!too_many_missing(0, 0, 1));
        assert!(!too_many_missing(5, 10, 50));
        assert!(too_many_missing(6, 10, 50));
        assert!(!too_many_missing(10, 10, 100));
        assert!(
            !too_many_missing(u64::MAX, u64::MAX, 99),
            "saturates instead of wrapping"
        );
    }

    #[tokio::test]
    async fn other_writers_get_in_while_a_scan_reconciles_a_large_library() {
        const TRACKS: i64 = 20_000;
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        put(&root, "a.flac", "silence.flac", ONE);
        let db = Database::open(&dir.join("claveso.db")).await.unwrap();
        let libraries = LibraryService::new(db.clone());
        let id = libraries
            .create("Music", root.to_str().unwrap(), None)
            .await
            .unwrap();
        let library = libraries.get(id).await.unwrap();
        sqlx::query(
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < ?2)
             INSERT INTO tracks (library_id, relative_path, title, duration_ms, format,
                                 file_size_bytes, file_modified_at, pid, created_at, updated_at)
             SELECT ?1, 'gone/' || x || '.flac', 'Track ' || x, 1000, 'FLAC', 1, 0, 'p' || x, 0, 0
             FROM n",
        )
        .bind(id)
        .bind(TRACKS)
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query("CREATE TABLE probe (x INTEGER)")
            .execute(db.pool())
            .await
            .unwrap();

        let scanning = tokio::spawn({
            let db = db.clone();
            async move { scan(&db, &library).await }
        });
        let writing = tokio::spawn({
            let db = db.clone();
            async move {
                let mut writes = 0_u32;
                loop {
                    let mut tx = db.begin_write().await?;
                    sqlx::query("INSERT INTO probe VALUES (1)")
                        .execute(&mut tx)
                        .await?;
                    tx.commit().await?;
                    writes += 1;
                    let missing: i64 = sqlx::query_scalar(
                        "SELECT COUNT(*) FROM tracks WHERE missing_at IS NOT NULL",
                    )
                    .fetch_one(db.pool())
                    .await?;
                    if missing == TRACKS {
                        return Ok::<_, sqlx::Error>(writes);
                    }
                }
            }
        });
        let mut seen_midway = false;
        while !scanning.is_finished() {
            let missing = count(
                &db,
                "SELECT COUNT(*) FROM tracks WHERE missing_at IS NOT NULL",
            )
            .await;
            seen_midway |= missing > 0 && missing < TRACKS;
            tokio::task::yield_now().await;
        }
        scanning.await.unwrap();
        let writes = writing
            .await
            .unwrap()
            .expect("no write failed while the scan reconciled");
        assert!(writes > 0);
        assert!(seen_midway, "the reconcile commits in batches");
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM tracks WHERE missing_at IS NOT NULL"
            )
            .await,
            TRACKS
        );
    }

    #[tokio::test]
    async fn a_large_synthetic_library_scans_and_rescans_whole() {
        const ALBUMS: u64 = 50;
        const TRACKS_PER_ALBUM: u64 = 20;
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        for album in 0..ALBUMS {
            for track in 1..=TRACKS_PER_ALBUM {
                let tags = [
                    (ItemKey::TrackTitle, format!("Track {track}")),
                    (ItemKey::TrackArtist, format!("Artist {album}")),
                    (ItemKey::AlbumArtist, format!("Artist {album}")),
                    (ItemKey::AlbumTitle, format!("Album {album}")),
                    (ItemKey::TrackNumber, track.to_string()),
                ];
                let tags: Vec<(ItemKey, &str)> = tags
                    .iter()
                    .map(|(key, value)| (*key, value.as_str()))
                    .collect();
                put(
                    &root,
                    &format!("album {album}/{track:02}.flac"),
                    "silence.flac",
                    &tags,
                );
            }
        }
        let (db, library) = library(&root).await;

        let first = scan(&db, &library).await;
        assert_eq!(first.found, ALBUMS * TRACKS_PER_ALBUM);
        assert_eq!(first.added, ALBUMS * TRACKS_PER_ALBUM);
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM albums").await,
            i64::try_from(ALBUMS).unwrap()
        );
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM artists").await,
            i64::try_from(ALBUMS).unwrap()
        );

        let again = scan(&db, &library).await;
        assert_eq!(again.unchanged, ALBUMS * TRACKS_PER_ALBUM);
        assert_eq!(
            (again.added, again.updated, again.moved, again.missing),
            (0, 0, 0, 0)
        );
    }

    async fn scan_mode(db: &Database, library: &Library, deep: bool) -> ScanReport {
        scan_library(
            db,
            library,
            &TagRules::default(),
            None,
            &CancellationToken::new(),
            |_| {},
            deep,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn unchanged_folders_are_skipped_until_their_mtime_or_deep_check_changes() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        put(&root, "a/01.flac", "silence.flac", ONE);
        std::fs::write(root.join("a/cover.jpg"), jpeg(4, 4)).unwrap();
        std::fs::write(root.join("a/01.lrc"), "[00:01.00]Line").unwrap();
        std::fs::write(root.join("a/mix.m3u"), "#EXTM3U\n01.flac\n").unwrap();
        let (db, library) = library(&root).await;
        let title = || async {
            sqlx::query_scalar::<_, String>(
                "SELECT title FROM tracks WHERE relative_path = 'a/01.flac'",
            )
            .fetch_one(db.pool())
            .await
            .unwrap()
        };
        scan_mode(&db, &library, true).await;

        retag(&root.join("a/01.flac"), &[(ItemKey::TrackTitle, "Edited")]);
        let skipped = scan_mode(&db, &library, false).await;
        assert_eq!(
            (skipped.found, skipped.unchanged, skipped.updated),
            (1, 1, 0),
            "{skipped:?}: an unchanged listing is trusted"
        );
        assert_eq!(title().await, "One");
        let cover: Option<String> = sqlx::query_scalar("SELECT cover_path FROM albums")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(
            cover.as_deref(),
            Some("a/cover.jpg"),
            "cached covers survive"
        );
        let lyrics: Option<String> =
            sqlx::query_scalar("SELECT lyrics_path FROM tracks WHERE relative_path = 'a/01.flac'")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(
            lyrics.as_deref(),
            Some("a/01.lrc"),
            "cached sidecars survive"
        );
        let playlist_tracks: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM playlist_tracks pt
             JOIN playlists p ON p.id = pt.playlist_id
             WHERE p.source_path = 'a/mix.m3u'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(playlist_tracks, 1, "cached playlist files survive");

        let forced = scan_library_with_hints(
            &db,
            &library,
            &TagRules::default(),
            None,
            &CancellationToken::new(),
            |_| {},
            false,
            &HashSet::from(["a".to_owned()]),
        )
        .await
        .unwrap();
        assert_eq!(
            (forced.unchanged, forced.updated),
            (0, 1),
            "{forced:?}: a forced folder re-checks its files"
        );
        assert_eq!(title().await, "Edited");

        retag(
            &root.join("a/01.flac"),
            &[(ItemKey::TrackTitle, "Edited again")],
        );
        sqlx::query("UPDATE scan_folders SET deep_at = 0 WHERE relative_path = 'a'")
            .execute(db.pool())
            .await
            .unwrap();
        let deep = scan_mode(&db, &library, false).await;
        assert_eq!((deep.updated, deep.unchanged), (1, 0), "{deep:?}");
        assert_eq!(title().await, "Edited again");

        retag(
            &root.join("a/01.flac"),
            &[(ItemKey::TrackTitle, "Edited third")],
        );
        let previous = std::fs::metadata(&root).unwrap().modified().unwrap();
        put(&root, "b/02.flac", "silence.flac", TWO);
        crate::testing::modified_after(&root, previous);
        let changed = scan_mode(&db, &library, false).await;
        assert_eq!(
            (changed.added, changed.unchanged, changed.updated),
            (1, 1, 0),
            "{changed:?}: only the folder whose listing changed is read"
        );
        assert_eq!(title().await, "Edited again");
    }

    #[tokio::test]
    async fn cancelled_scans_stop() {
        let dir = TempDir::new();
        put(
            &PathBuf::from(dir.child("music")),
            "a.flac",
            "silence.flac",
            &[],
        );
        let (db, library) = library(&PathBuf::from(dir.child("music"))).await;
        let cancel = CancellationToken::new();
        cancel.cancel();

        let err = scan_library(
            &db,
            &library,
            &TagRules::default(),
            None,
            &cancel,
            |_| {},
            true,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ScanError::Cancelled), "{err}");
    }

    #[tokio::test]
    async fn album_cover_prefers_the_folder_image_then_an_embedded_picture() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        put(&root, "a/01.flac", "silence.flac", ONE);
        std::fs::write(root.join("a/folder.png"), jpeg(4, 4)).unwrap();
        std::fs::write(root.join("a/cover.jpg"), jpeg(4, 4)).unwrap();
        let (db, library) = library(&root).await;
        let cover = || async {
            sqlx::query_scalar::<_, Option<String>>("SELECT cover_path FROM albums")
                .fetch_one(db.pool())
                .await
                .unwrap()
        };

        scan(&db, &library).await;
        assert_eq!(cover().await.as_deref(), Some("a/cover.jpg"));

        embed_cover(&root.join("a/01.flac"), jpeg(4, 4));
        std::fs::remove_file(root.join("a/cover.jpg")).unwrap();
        std::fs::remove_file(root.join("a/folder.png")).unwrap();
        scan(&db, &library).await;
        assert_eq!(cover().await.as_deref(), Some("a/01.flac"));

        put(&root, "a/01.flac", "silence.flac", ONE);
        scan(&db, &library).await;
        assert_eq!(cover().await, None);
    }

    #[tokio::test]
    async fn lyrics_prefer_a_sidecar_over_tags_and_follow_file_changes() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        put(&root, "a/01.flac", "silence.flac", ONE);
        put(
            &root,
            "a/02.flac",
            "silence.flac",
            &[(ItemKey::TrackTitle, "Two"), (ItemKey::Lyrics, "La la")],
        );
        put(&root, "a/03.flac", "silence.flac", &[]);
        std::fs::write(root.join("a/01.lrc"), "[00:01.00]Hi").unwrap();
        let (db, library) = library(&root).await;
        let lyrics = || async {
            sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT relative_path, lyrics_path FROM tracks ORDER BY relative_path",
            )
            .fetch_all(db.pool())
            .await
            .unwrap()
        };
        let row = |track: &str, lyrics: Option<&str>| (track.to_owned(), lyrics.map(str::to_owned));

        scan(&db, &library).await;
        assert_eq!(
            lyrics().await,
            [
                row("a/01.flac", Some("a/01.lrc")),
                row("a/02.flac", Some("a/02.flac")),
                row("a/03.flac", None),
            ]
        );

        std::fs::remove_file(root.join("a/01.lrc")).unwrap();
        std::fs::write(root.join("a/02.LRC"), "[00:01.00]La").unwrap();
        retag(&root.join("a/03.flac"), &[(ItemKey::UnsyncLyrics, "Oh")]);
        scan(&db, &library).await;
        assert_eq!(
            lyrics().await,
            [
                row("a/01.flac", None),
                row("a/02.flac", Some("a/02.LRC")),
                row("a/03.flac", Some("a/03.flac")),
            ]
        );
    }

    #[tokio::test]
    async fn rewritten_rows_point_at_their_own_lyrics_before_the_scan_reconciles() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        put(
            &root,
            "a/1.flac",
            "silence.flac",
            &[(ItemKey::Lyrics, "La")],
        );
        let (db, library) = library(&root).await;
        scan(&db, &library).await;
        let id = track_id(&db, "a/1.flac").await;
        let library_id = library.id;

        std::fs::create_dir_all(root.join("b")).unwrap();
        std::fs::rename(root.join("a/1.flac"), root.join("b/1.flac")).unwrap();
        put(
            &root,
            "a/1.flac",
            "silence.flac",
            &[(ItemKey::TrackTitle, "Other")],
        );
        let save = |relative: &'static str, existing: Option<i64>| {
            let (db, root) = (db.clone(), root.clone());
            async move {
                let path = root.join(relative);
                let meta = std::fs::metadata(&path).unwrap();
                let file = found_file(relative, &path, &meta);
                let tags = tags::read(&path, &TagRules::default()).unwrap();
                let mut tx = db.begin_write().await.unwrap();
                let row = TrackRow {
                    library_id,
                    album_id: None,
                    album_artist_ids: "[]".to_owned(),
                    existing_id: existing,
                };
                let id = save_track_row(&mut tx, &db, &row, &file, &tags)
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
                sqlx::query_scalar::<_, Option<String>>(
                    "SELECT lyrics_path FROM tracks WHERE id = ?",
                )
                .bind(id)
                .fetch_one(db.pool())
                .await
                .unwrap()
            }
        };
        assert_eq!(
            save("b/1.flac", Some(id)).await.as_deref(),
            Some("b/1.flac")
        );
        assert_eq!(
            save("a/1.flac", None).await,
            None,
            "the new file has no lyrics"
        );
    }

    #[test]
    fn sidecars_match_the_whole_path_but_the_extension() {
        let sidecars =
            HashMap::from([(without_extension("a/b.c/1.LRC"), "a/b.c/1.LRC".to_owned())]);
        assert_eq!(
            pick_lyrics("a/b.c/1.flac", true, &sidecars).as_deref(),
            Some("a/b.c/1.LRC")
        );
        assert_eq!(
            pick_lyrics("a/1.flac", true, &sidecars).as_deref(),
            Some("a/1.flac")
        );
        assert_eq!(pick_lyrics("a/b.c/10.flac", false, &sidecars), None);
        assert_eq!(without_extension("a.b/noext"), "a.b/noext");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tracks_in_unreadable_folders_are_not_marked_missing() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        put(&root, "open/a.flac", "silence.flac", ONE);
        put(&root, "locked/b.flac", "silence.flac", TWO);
        let (db, library) = library(&root).await;
        scan(&db, &library).await;

        let locked = root.join("locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&locked).is_ok() {
            // Running as root: permissions do not apply.
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let report = scan(&db, &library).await;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(
            (report.unreadable_dirs, report.missing),
            (1, 0),
            "{report:?}"
        );
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM tracks WHERE missing_at IS NULL").await,
            2
        );
    }

    #[tokio::test]
    async fn changing_tag_rules_rereads_unchanged_files() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        put(
            &root,
            "a.flac",
            "silence.flac",
            &[(ItemKey::TrackArtist, "Alice feat. Bob")],
        );
        let (db, library) = library(&root).await;
        let artists = || async {
            count(
                &db,
                "SELECT COUNT(*) FROM track_artists WHERE role = 'artist'",
            )
            .await
        };
        let run = |rules: TagRules| {
            let (db, library) = (db.clone(), library.clone());
            async move {
                scan_library(
                    &db,
                    &library,
                    &rules,
                    None,
                    &CancellationToken::new(),
                    |_| {},
                    true,
                )
                .await
                .unwrap()
            }
        };

        run(TagRules::default()).await;
        assert_eq!(artists().await, 2);
        assert_eq!(run(TagRules::default()).await.unchanged, 1);

        let unsplit = TagRules {
            artist_separators: Vec::new(),
            ..TagRules::default()
        };
        let report = run(unsplit.clone()).await;
        assert_eq!((report.unchanged, report.updated), (0, 1), "{report:?}");
        assert_eq!(artists().await, 1);
        assert_eq!(run(unsplit).await.unchanged, 1);
    }

    #[tokio::test]
    async fn ignore_files_and_nomedia_folders_are_respected() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        for path in [
            "keep.flac",
            "skip.mp3",
            "live/a.flac",
            "a/draft.flac",
            "a/song.flac",
            "a/b/draft.flac",
            "a/b/wanted.mp3",
            "podcasts/ep.flac",
        ] {
            put(
                &root,
                path,
                if path.ends_with("mp3") {
                    "silence.mp3"
                } else {
                    "silence.flac"
                },
                &[],
            );
        }
        std::fs::write(
            root.join(IGNORE_FILE),
            "# no live recordings\n*.mp3\nlive/\n",
        )
        .unwrap();
        std::fs::write(
            root.join("a").join(IGNORE_FILE),
            "/draft.flac\n!wanted.mp3\n",
        )
        .unwrap();
        std::fs::write(root.join("podcasts").join(NO_MEDIA_FILE), "").unwrap();

        let (files, _summary) = collect_walk(&root);
        let mut found: Vec<_> = files.iter().map(|f| f.relative_path.as_str()).collect();
        found.sort_unstable();
        assert_eq!(
            found,
            [
                "a/b/draft.flac",
                "a/b/wanted.mp3",
                "a/song.flac",
                "keep.flac"
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinks_inside_the_library_are_followed_once() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        put(&root, "real/a.flac", "silence.flac", &[]);
        put(&root, ".stash/c.flac", "silence.flac", &[]);
        put(
            Path::new(dir.path()),
            "elsewhere/b.flac",
            "silence.flac",
            &[],
        );
        symlink(root.join("real"), root.join("alias")).unwrap();
        symlink(root.join(".stash/c.flac"), root.join("c.flac")).unwrap();
        symlink(dir.join("elsewhere"), root.join("outside")).unwrap();
        symlink(dir.join("elsewhere/b.flac"), root.join("b.flac")).unwrap();
        symlink(root.join("nowhere.flac"), root.join("broken.flac")).unwrap();
        symlink(&root, root.join("real/loop")).unwrap();

        let (files, summary) = collect_walk(&root);
        let mut found: Vec<_> = files.iter().map(|f| f.relative_path.as_str()).collect();
        found.sort_unstable();
        assert_eq!(found, ["c.flac", "real/a.flac"]);
        assert!(summary.unreadable.is_empty(), "{:?}", summary.unreadable);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlink_to_an_ignored_folder_is_still_walked() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        put(&root, "ignored/a.flac", "silence.flac", &[]);
        std::fs::write(root.join(IGNORE_FILE), "ignored/\n").unwrap();
        symlink(root.join("ignored"), root.join("alias")).unwrap();

        let (files, _summary) = collect_walk(&root);
        let found: Vec<_> = files.iter().map(|f| f.relative_path.as_str()).collect();
        assert_eq!(found, ["alias/a.flac"]);
    }

    #[tokio::test]
    async fn tag_corrections_reach_known_albums_artists_and_search() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        let tags = |title: &'static str, album: &'static str, artist: &'static str| {
            [
                (ItemKey::TrackTitle, title),
                (ItemKey::TrackArtist, artist),
                (ItemKey::MusicBrainzArtistId, "art-1"),
                (ItemKey::AlbumTitle, album),
                (ItemKey::MusicBrainzReleaseId, "rel-1"),
            ]
        };
        put(
            &root,
            "a/1.flac",
            "silence.flac",
            &tags("One", "Abbey Raod", "Queen B"),
        );
        put(
            &root,
            "a/2.flac",
            "silence.flac",
            &tags("Two", "Abbey Raod", "Queen B"),
        );
        let (db, library) = library(&root).await;
        scan(&db, &library).await;

        retag(
            &root.join("a/1.flac"),
            &tags("One", "Abbey Road", "Beyoncé"),
        );
        scan(&db, &library).await;

        let album: String = sqlx::query_scalar("SELECT title FROM albums")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(album, "Abbey Road");
        let artists: Vec<(String, String)> = sqlx::query_as("SELECT name, match_key FROM artists")
            .fetch_all(db.pool())
            .await
            .unwrap();
        assert_eq!(artists, [("Beyoncé".to_owned(), "beyonce".to_owned())]);
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM albums_fts WHERE albums_fts MATCH 'road'"
            )
            .await,
            1
        );
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM tracks_fts WHERE tracks_fts MATCH 'album:road'"
            )
            .await,
            2,
            "the untouched track follows its album's new title"
        );
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM tracks_fts WHERE tracks_fts MATCH 'artists:beyonce'"
            )
            .await,
            2,
            "the untouched track follows its artist's new name"
        );
    }

    #[tokio::test]
    async fn artist_sort_names_follow_the_most_common_tag() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        let sorted = |artist: &'static str, sort: &'static str| {
            [
                (ItemKey::TrackArtist, artist),
                (ItemKey::TrackArtistSortOrder, sort),
                (ItemKey::AlbumArtist, "The Band"),
                (ItemKey::AlbumArtistSortOrder, "Band, The"),
            ]
        };
        put(
            &root,
            "1.flac",
            "silence.flac",
            &sorted("The Who", "Who, The"),
        );
        put(
            &root,
            "2.flac",
            "silence.flac",
            &sorted("The Who", "Who, The"),
        );
        put(
            &root,
            "3.flac",
            "silence.flac",
            &sorted("The Who", "Who The"),
        );
        put(
            &root,
            "4.flac",
            "silence.flac",
            &[
                (ItemKey::TrackArtist, "A; B"),
                (ItemKey::TrackArtistSortOrder, "A & B"),
                (ItemKey::AlbumArtist, "Same"),
                (ItemKey::AlbumArtistSortOrder, "Same"),
            ],
        );
        for (file, sort) in [
            ("q1.flac", "Queen"),
            ("q2.flac", "Queen"),
            ("q3.flac", "Queen"),
            ("q4.flac", "Queen, The"),
        ] {
            let items = [
                (ItemKey::TrackArtist, "Queen"),
                (ItemKey::TrackArtistSortOrder, sort),
            ];
            put(&root, file, "silence.flac", &items);
        }
        let (db, library) = library(&root).await;
        let sort_names = || async {
            sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT name, sort_name FROM artists ORDER BY name",
            )
            .fetch_all(db.pool())
            .await
            .unwrap()
        };
        let owned = |pairs: &[(&str, Option<&str>)]| -> Vec<(String, Option<String>)> {
            pairs
                .iter()
                .map(|(name, sort)| ((*name).to_owned(), sort.map(ToOwned::to_owned)))
                .collect()
        };
        scan(&db, &library).await;
        assert_eq!(
            sort_names().await,
            owned(&[
                ("A", None),
                ("B", None),
                ("Queen", Some("Queen")),
                ("Same", Some("Same")),
                ("The Band", Some("Band, The")),
                ("The Who", Some("Who, The")),
            ]),
            "unaligned sort tags are ignored and ones equal to the name still vote"
        );

        retag(&root.join("1.flac"), &sorted("The Who", "Who The"));
        scan(&db, &library).await;
        assert_eq!(sort_names().await[5].1.as_deref(), Some("Who The"));

        for file in ["1.flac", "2.flac", "3.flac"] {
            retag(
                &root.join(file),
                &[
                    (ItemKey::TrackArtist, "The Who"),
                    (ItemKey::AlbumArtist, "The Band"),
                    (ItemKey::AlbumArtistSortOrder, "Band, The"),
                ],
            );
        }
        scan(&db, &library).await;
        let after = sort_names().await;
        assert_eq!(after[4].1.as_deref(), Some("Band, The"));
        assert_eq!(
            after[5],
            ("The Who".to_owned(), None),
            "removing the tags clears the sort name"
        );
    }

    #[tokio::test]
    async fn sort_names_land_with_their_batch_when_a_scan_is_cancelled() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        let items = [
            (ItemKey::TrackArtist, "The Who"),
            (ItemKey::TrackArtistSortOrder, "Who, The"),
        ];
        for index in 0..=BATCH {
            put(&root, &format!("{index}.flac"), "silence.flac", &items);
        }
        let (db, library) = library(&root).await;
        let cancel = CancellationToken::new();

        let err = scan_library(
            &db,
            &library,
            &TagRules::default(),
            None,
            &cancel,
            |report| {
                if report.added > 0 {
                    cancel.cancel();
                }
            },
            true,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ScanError::Cancelled), "{err}");
        let sort_name: Option<String> = sqlx::query_scalar("SELECT sort_name FROM artists")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(sort_name.as_deref(), Some("Who, The"));
    }

    #[tokio::test]
    async fn rereading_a_file_without_album_tags_keeps_the_album_tags() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        let bare = |title: &'static str| {
            vec![
                (ItemKey::TrackTitle, title),
                (ItemKey::TrackArtist, "Bob"),
                (ItemKey::AlbumTitle, "Mix"),
                (ItemKey::MusicBrainzReleaseId, "rel-1"),
            ]
        };
        let mut full = bare("One");
        full.extend([
            (ItemKey::AlbumArtist, "Various Artists"),
            (ItemKey::AlbumTitleSortOrder, "Mix, The"),
        ]);
        put(&root, "mix/1.flac", "silence.flac", &full);
        put(&root, "mix/2.flac", "silence.flac", &bare("Two"));
        let (db, library) = library(&root).await;
        scan(&db, &library).await;

        retag(&root.join("mix/2.flac"), &bare("Deux"));
        scan(&db, &library).await;

        let sort: Option<String> = sqlx::query_scalar("SELECT sort_title FROM albums")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(sort.as_deref(), Some("Mix, The"));
        let artists: Vec<String> = sqlx::query_scalar(
            "SELECT ar.name FROM album_artists aa JOIN artists ar ON ar.id = aa.artist_id",
        )
        .fetch_all(db.pool())
        .await
        .unwrap();
        assert_eq!(artists, ["Various Artists"]);
    }

    #[tokio::test]
    async fn compilations_without_album_artists_stay_one_album() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        for (file, artist) in [("1.flac", "Alice"), ("2.flac", "Bob")] {
            put(
                &root,
                &format!("now/{file}"),
                "silence.flac",
                &[
                    (ItemKey::TrackTitle, file),
                    (ItemKey::TrackArtist, artist),
                    (ItemKey::AlbumTitle, "Now 50"),
                    (ItemKey::FlagCompilation, "1"),
                ],
            );
        }
        let (db, library) = library(&root).await;
        scan(&db, &library).await;
        assert_eq!(count(&db, "SELECT COUNT(*) FROM albums").await, 1);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM tracks").await, 2);
    }

    async fn albums(db: &Database) -> Vec<(String, Option<String>, bool, String)> {
        sqlx::query_as(
            "SELECT al.title, al.release_date, al.is_compilation,
                    COALESCE((SELECT group_concat(ar.name, ', ') FROM album_artists aa
                               JOIN artists ar ON ar.id = aa.artist_id
                              WHERE aa.album_id = al.id), '')
             FROM albums al WHERE al.missing_at IS NULL
             ORDER BY al.title, al.release_date",
        )
        .fetch_all(db.pool())
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn self_titled_albums_from_different_years_stay_apart() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        for (file, year) in [("1.flac", "1994"), ("2.flac", "2001")] {
            put(
                &root,
                &format!("weezer/{file}"),
                "silence.flac",
                &[
                    (ItemKey::TrackTitle, file),
                    (ItemKey::TrackArtist, "Weezer"),
                    (ItemKey::AlbumArtist, "Weezer"),
                    (ItemKey::AlbumTitle, "Weezer"),
                    (ItemKey::RecordingDate, year),
                ],
            );
        }
        let (db, library) = library(&root).await;
        scan(&db, &library).await;
        let weezer = |year: &str| {
            (
                "Weezer".to_owned(),
                Some(year.to_owned()),
                false,
                "Weezer".to_owned(),
            )
        };
        assert_eq!(albums(&db).await, [weezer("1994"), weezer("2001")]);
    }

    #[tokio::test]
    async fn same_title_compilations_stay_apart_under_various_artists() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        for folder in ["hits-a", "hits-b"] {
            for (file, artist) in [("1.flac", "Alice"), ("2.flac", "Bob")] {
                put(
                    &root,
                    &format!("{folder}/{file}"),
                    "silence.flac",
                    &[
                        (ItemKey::TrackTitle, file),
                        (ItemKey::TrackArtist, artist),
                        (ItemKey::AlbumTitle, "Greatest Hits"),
                        (ItemKey::FlagCompilation, "1"),
                    ],
                );
            }
        }
        put(
            &root,
            "tagged/1.flac",
            "silence.flac",
            &[
                (ItemKey::TrackTitle, "Tagged"),
                (ItemKey::TrackArtist, "Alice"),
                (ItemKey::AlbumArtist, "Various Artists"),
                (ItemKey::AlbumTitle, "Tagged by hand"),
            ],
        );
        let (db, library) = library(&root).await;
        scan(&db, &library).await;
        let hits = (
            "Greatest Hits".to_owned(),
            None,
            true,
            "Various Artists".to_owned(),
        );
        let by_hand = (
            "Tagged by hand".to_owned(),
            None,
            false,
            "Various Artists".to_owned(),
        );
        assert_eq!(albums(&db).await, [hits.clone(), hits, by_hand]);
        let various: Vec<Option<String>> =
            sqlx::query_scalar("SELECT musicbrainz_id FROM artists WHERE name = 'Various Artists'")
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(
            various,
            [Some(album::VARIOUS_ARTISTS_MBID.to_owned())],
            "one Various Artists, with the official id"
        );
    }

    #[tokio::test]
    async fn albums_without_album_artists_stay_whole_and_credit_shared_artists() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        for (folder, album, artists) in [
            ("record", "Record", ["Alice", "Alice feat. Bob"]),
            ("soundtrack", "Soundtrack", ["Alice", "Carol"]),
        ] {
            for (number, artist) in (1..).zip(artists) {
                put(
                    &root,
                    &format!("{folder}/{number}.flac"),
                    "silence.flac",
                    &[
                        (ItemKey::TrackTitle, &format!("Song {number}")),
                        (ItemKey::TrackArtist, artist),
                        (ItemKey::AlbumTitle, album),
                    ],
                );
            }
        }
        let (db, library) = library(&root).await;
        scan(&db, &library).await;
        assert_eq!(
            albums(&db).await,
            [
                ("Record".to_owned(), None, false, "Alice".to_owned()),
                (
                    "Soundtrack".to_owned(),
                    None,
                    false,
                    "Various Artists".to_owned()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn album_attributes_do_not_follow_the_last_written_track() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        let tags = |title: &'static str, year: &'static str, compilation: &'static str| {
            vec![
                (ItemKey::TrackTitle, title),
                (ItemKey::TrackArtist, "Alice"),
                (ItemKey::AlbumTitle, "Live"),
                (ItemKey::MusicBrainzReleaseId, "rel-live"),
                (ItemKey::RecordingDate, year),
                (ItemKey::FlagCompilation, compilation),
            ]
        };
        put(
            &root,
            "live/1.flac",
            "silence.flac",
            &tags("One", "2001", "1"),
        );
        put(
            &root,
            "live/2.flac",
            "silence.flac",
            &tags("Two", "2001", "1"),
        );
        put(
            &root,
            "live/3.flac",
            "silence.flac",
            &tags("Three", "1999", "0"),
        );
        let (db, library) = library(&root).await;
        scan(&db, &library).await;
        let expected = [(
            "Live".to_owned(),
            Some("2001".to_owned()),
            true,
            "Various Artists".to_owned(),
        )];
        assert_eq!(albums(&db).await, expected);

        retag(&root.join("live/3.flac"), &tags("Three!", "1999", "0"));
        let rescan = scan(&db, &library).await;
        assert_eq!(rescan.updated, 1, "only the odd track is written again");
        assert_eq!(albums(&db).await, expected);
    }

    #[tokio::test]
    async fn the_album_a_track_leaves_is_aggregated_again() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        let tags = |release: &'static str, year: &'static str| {
            vec![
                (ItemKey::TrackArtist, "Alice"),
                (ItemKey::AlbumTitle, "Sessions"),
                (ItemKey::MusicBrainzReleaseId, release),
                (ItemKey::RecordingDate, year),
            ]
        };
        for (file, year) in [
            ("1", "2001"),
            ("2", "2001"),
            ("3", "2001"),
            ("4", "1999"),
            ("5", "1999"),
        ] {
            let mut track = tags("rel-a", year);
            track.push((ItemKey::TrackTitle, file));
            put(&root, &format!("s/{file}.flac"), "silence.flac", &track);
        }
        let (db, library) = library(&root).await;
        scan(&db, &library).await;
        let date = |release: &'static str| {
            let db = db.clone();
            async move {
                sqlx::query_scalar::<_, Option<String>>(
                    "SELECT release_date FROM albums WHERE musicbrainz_release_id = ?",
                )
                .bind(release)
                .fetch_one(db.pool())
                .await
                .unwrap()
            }
        };
        assert_eq!(date("rel-a").await.as_deref(), Some("2001"));

        for file in ["1", "2"] {
            let mut track = tags("rel-b", "2001");
            track.push((ItemKey::TrackTitle, file));
            retag(&root.join(format!("s/{file}.flac")), &track);
        }
        scan(&db, &library).await;
        assert_eq!(
            date("rel-a").await.as_deref(),
            Some("1999"),
            "two 1999s now outvote one 2001"
        );
        assert_eq!(date("rel-b").await.as_deref(), Some("2001"));
    }

    #[tokio::test]
    async fn a_release_group_from_the_metadata_job_survives_a_rescan() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        let tags = |title: &'static str| {
            vec![
                (ItemKey::TrackTitle, title),
                (ItemKey::TrackArtist, "Alice"),
                (ItemKey::AlbumTitle, "Quiet"),
            ]
        };
        put(&root, "quiet/1.flac", "silence.flac", &tags("One"));
        let (db, library) = library(&root).await;
        scan(&db, &library).await;
        sqlx::query("UPDATE albums SET musicbrainz_release_group_id = 'rg-remote'")
            .execute(db.pool())
            .await
            .unwrap();

        put(&root, "quiet/2.flac", "silence.flac", &tags("Two"));
        scan(&db, &library).await;
        let group: Option<String> =
            sqlx::query_scalar("SELECT musicbrainz_release_group_id FROM albums")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(group.as_deref(), Some("rg-remote"));
    }

    #[tokio::test]
    async fn a_double_album_in_disc_folders_is_one_album() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        for disc in ["CD1", "CD2"] {
            put(
                &root,
                &format!("double/{disc}/01.flac"),
                "silence.flac",
                &[
                    (ItemKey::TrackTitle, disc),
                    (ItemKey::TrackArtist, "Alice"),
                    (ItemKey::AlbumTitle, "Double"),
                ],
            );
        }
        let (db, library) = library(&root).await;
        scan(&db, &library).await;
        assert_eq!(count(&db, "SELECT COUNT(*) FROM albums").await, 1);
    }

    #[tokio::test]
    async fn search_index_follows_edits_and_deleted_libraries() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        put(&root, "a/01.flac", "silence.flac", ONE);
        let (db, library) = library(&root).await;
        let hits = |term: &'static str| {
            let db = db.clone();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM tracks_fts WHERE tracks_fts MATCH ?",
                )
                .bind(term)
                .fetch_one(db.pool())
                .await
                .unwrap()
            }
        };

        scan(&db, &library).await;
        assert_eq!((hits("one").await, hits("alice").await), (1, 1));
        assert_eq!(count(&db, "SELECT COUNT(*) FROM albums_fts").await, 1);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM artists_fts").await, 1);

        retag(&root.join("a/01.flac"), &[(ItemKey::TrackTitle, "Uno")]);
        scan(&db, &library).await;
        assert_eq!((hits("one").await, hits("uno").await), (0, 1));
        assert_eq!(count(&db, "SELECT COUNT(*) FROM tracks_fts").await, 1);

        LibraryService::new(db.clone())
            .delete(library.id)
            .await
            .unwrap();
        assert_eq!(count(&db, "SELECT COUNT(*) FROM tracks_fts").await, 0);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM albums_fts").await, 0);
    }

    #[test]
    fn folder_covers_win_over_embedded_pictures() {
        let covers = HashMap::from([(PathBuf::from("b"), (0, "b/cover.jpg".to_owned()))]);
        let pick = |tracks: &[(&str, bool)]| pick_cover(tracks, &covers);
        assert_eq!(
            pick(&[("a/1.flac", true), ("b/2.flac", false)]).as_deref(),
            Some("b/cover.jpg")
        );
        assert_eq!(
            pick(&[("a/1.flac", false), ("a/2.flac", true)]).as_deref(),
            Some("a/2.flac")
        );
        assert_eq!(pick(&[("a/1.flac", false)]), None);

        let parent = HashMap::from([(PathBuf::from("Box"), (0, "Box/cover.jpg".to_owned()))]);
        let pick = |path: &str| pick_cover(&[(path, false)], &parent);
        assert_eq!(pick("Box/CD 2/1.flac").as_deref(), Some("Box/cover.jpg"));
        assert_eq!(pick("Box/Disc-1/1.flac").as_deref(), Some("Box/cover.jpg"));
        assert_eq!(
            pick("Box/Bonus/1.flac"),
            None,
            "only disc folders reach the parent"
        );
    }

    #[test]
    fn aligned_mbids_only_when_lists_match() {
        let names = vec!["A".to_owned(), "B".to_owned()];
        let mbids = vec!["mb-a".to_owned(), "mb-b".to_owned()];
        assert_eq!(aligned(&mbids, &names, &names[1]), Some("mb-b"));
        assert_eq!(aligned(&mbids[..1], &names, &names[0]), None);
    }
}
