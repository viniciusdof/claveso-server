use std::path::{Path, PathBuf};

use crate::catalog::scan::id_list;
use crate::db::{Database, now_ms};
use sqlx_otel::QueryAnnotateExt as _;
use thiserror::Error;

pub(crate) const MAX_NAME_CHARS: usize = 100;
pub const MAX_LISTED_DIRS: usize = 500;
const DELETE_BATCH: i64 = 500;

#[derive(Debug, Error)]
pub enum LibraryError {
    #[error("name must not be empty")]
    EmptyName,

    #[error("name must be at most {MAX_NAME_CHARS} characters")]
    NameTooLong,

    #[error("a library named {0:?} already exists")]
    NameTaken(String),

    #[error("path must be absolute")]
    RelativePath,

    #[error("cannot read {path}: {source}")]
    Unreadable {
        path: String,

        #[source]
        source: std::io::Error,
    },

    #[error("{0} is not a directory")]
    NotADirectory(String),

    #[error("path is not valid UTF-8")]
    NonUtf8Path,

    #[error("{path} overlaps library {library:?}")]
    Overlaps { path: String, library: String },

    #[error("library not found")]
    NotFound,

    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error(transparent)]
    Clock(#[from] crate::db::ClockMovedBack),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Library {
    pub id: i64,
    pub name: String,
    pub root_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibrarySummary {
    pub id: i64,
    pub name: String,
    pub root_path: String,
    pub user_count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirListing {
    pub path: String,
    pub parent: Option<String>,
    pub subdirs: Vec<String>,
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub struct LibraryService {
    db: Database,
    changes: tokio::sync::watch::Sender<u64>,
}

impl LibraryService {
    #[must_use]
    pub fn new(db: Database) -> Self {
        Self {
            db,
            changes: tokio::sync::watch::channel(0).0,
        }
    }

    #[must_use]
    pub fn subscribe_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }

    #[tracing::instrument(skip(self))]
    pub async fn list(&self) -> Result<Vec<LibrarySummary>, LibraryError> {
        let rows = sqlx::query!(
            r#"SELECT l.id AS "id", l.name, l.root_path, COUNT(p.user_id) AS "user_count!: i64"
               FROM libraries l
               LEFT JOIN library_permissions p ON p.library_id = l.id
               GROUP BY l.id
               ORDER BY l.name"#,
        )
        .with_operation("SELECT", "libraries")
        .fetch_all(self.db.pool())
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| LibrarySummary {
                id: row.id,
                name: row.name,
                root_path: row.root_path,
                user_count: row.user_count,
            })
            .collect())
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn get(&self, id: i64) -> Result<Library, LibraryError> {
        sqlx::query_as!(
            Library,
            r#"SELECT id AS "id", name, root_path FROM libraries WHERE id = ?"#,
            id
        )
        .with_operation("SELECT", "libraries")
        .fetch_optional(self.db.pool())
        .await?
        .ok_or(LibraryError::NotFound)
    }

    /// Stores the canonical path, so symlinks and `..` cannot dodge the overlap check; `listener` gets access in the same transaction.
    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn create(
        &self,
        name: &str,
        path: &str,
        listener: Option<i64>,
    ) -> Result<i64, LibraryError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(LibraryError::EmptyName);
        }
        if name.chars().count() > MAX_NAME_CHARS {
            return Err(LibraryError::NameTooLong);
        }
        let root = canonical_dir(path.trim()).await?;
        let root = root.to_str().ok_or(LibraryError::NonUtf8Path)?;

        let existing = sqlx::query!("SELECT name, root_path FROM libraries")
            .with_operation("SELECT", "libraries")
            .fetch_all(self.db.pool())
            .await?;
        let roots = existing
            .iter()
            .map(|l| (l.name.as_str(), l.root_path.as_str()));
        if let Some(library) = overlapping(Path::new(root), roots) {
            return Err(LibraryError::Overlaps {
                path: root.to_owned(),
                library: library.to_owned(),
            });
        }

        let id = self.db.new_id()?;
        let now = now_ms();
        let mut tx = self.db.begin_write().await?;
        let result = sqlx::query!(
            "INSERT INTO libraries (id, name, root_path, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?)",
            id,
            name,
            root,
            now,
            now,
        )
        .with_operation("INSERT", "libraries")
        .execute(&mut tx)
        .await;
        match result {
            Err(sqlx::Error::Database(err)) if err.is_unique_violation() => {
                return Err(LibraryError::NameTaken(name.to_owned()));
            }
            result => result?,
        };
        if let Some(user_id) = listener {
            sqlx::query!(
                "INSERT INTO library_permissions (user_id, library_id, created_at) VALUES (?, ?, ?)",
                user_id,
                id,
                now,
            )
            .with_operation("INSERT", "library_permissions")
            .execute(&mut tx)
            .await?;
        }
        tx.commit().await?;
        self.changes
            .send_modify(|changes| *changes = changes.wrapping_add(1));
        tracing::info!(library_id = %id, root, "library created");
        Ok(id)
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn delete(&self, id: i64) -> Result<(), LibraryError> {
        let now = now_ms();
        loop {
            let ids: Vec<i64> = sqlx::query_scalar!(
                "SELECT id FROM tracks WHERE library_id = ? LIMIT ?",
                id,
                DELETE_BATCH,
            )
            .with_operation("SELECT", "tracks")
            .fetch_all(self.db.pool())
            .await?;
            if ids.is_empty() {
                break;
            }
            let ids = id_list(ids);
            let mut tx = self.db.begin_write().await?;
            crate::playlists::bump_removed_tracks(&mut tx, &ids, now).await?;
            sqlx::query!(
                "DELETE FROM tracks WHERE id IN (SELECT value FROM json_each(?1))",
                ids,
            )
            .with_operation("DELETE", "tracks")
            .execute(&mut tx)
            .await?;
            tx.commit().await?;
            tokio::task::yield_now().await;
        }
        loop {
            let deleted = sqlx::query!(
                "DELETE FROM albums
                 WHERE id IN (SELECT id FROM albums WHERE library_id = ? LIMIT ?)",
                id,
                DELETE_BATCH,
            )
            .with_operation("DELETE", "albums")
            .execute(self.db.pool())
            .await?
            .rows_affected();
            if deleted == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        let deleted = sqlx::query!("DELETE FROM libraries WHERE id = ?", id)
            .with_operation("DELETE", "libraries")
            .execute(self.db.pool())
            .await?
            .rows_affected();
        if deleted == 0 {
            return Err(LibraryError::NotFound);
        }
        self.changes
            .send_modify(|changes| *changes = changes.wrapping_add(1));
        tracing::info!(library_id = %id, "library deleted");
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    pub async fn granted_user_ids(&self, library_id: i64) -> Result<Vec<i64>, LibraryError> {
        Ok(sqlx::query_scalar!(
            r#"SELECT user_id AS "user_id!" FROM library_permissions WHERE library_id = ?"#,
            library_id
        )
        .with_operation("SELECT", "library_permissions")
        .fetch_all(self.db.pool())
        .await?)
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn set_access(&self, library_id: i64, user_ids: &[i64]) -> Result<(), LibraryError> {
        let mut tx = self.db.begin_write().await?;
        let exists = sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM libraries WHERE id = ?) AS "exists!: bool""#,
            library_id
        )
        .with_operation("SELECT", "libraries")
        .fetch_one(&mut tx)
        .await?;
        if !exists {
            return Err(LibraryError::NotFound);
        }

        sqlx::query!(
            "DELETE FROM library_permissions WHERE library_id = ?",
            library_id
        )
        .with_operation("DELETE", "library_permissions")
        .execute(&mut tx)
        .await?;
        let now = now_ms();
        for user_id in user_ids {
            sqlx::query!(
                "INSERT INTO library_permissions (user_id, library_id, created_at) VALUES (?, ?, ?)",
                user_id,
                library_id,
                now,
            )
            .with_operation("INSERT", "library_permissions")
            .execute(&mut tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn set_one_access(
        &self,
        library_id: i64,
        user_id: i64,
        granted: bool,
    ) -> Result<(), LibraryError> {
        let mut tx = self.db.begin_write().await?;
        let exists = sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM libraries WHERE id = ?1)
                  AND EXISTS (SELECT 1 FROM users WHERE id = ?2) AS "exists!: bool""#,
            library_id,
            user_id,
        )
        .with_operation("SELECT", "libraries")
        .fetch_one(&mut tx)
        .await?;
        if !exists {
            return Err(LibraryError::NotFound);
        }
        if granted {
            let now = now_ms();
            sqlx::query!(
                "INSERT OR IGNORE INTO library_permissions (user_id, library_id, created_at)
                 VALUES (?, ?, ?)",
                user_id,
                library_id,
                now,
            )
            .with_operation("INSERT", "library_permissions")
            .execute(&mut tx)
            .await?;
        } else {
            sqlx::query!(
                "DELETE FROM library_permissions WHERE user_id = ? AND library_id = ?",
                user_id,
                library_id,
            )
            .with_operation("DELETE", "library_permissions")
            .execute(&mut tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Unknown library ids are ignored.
    #[tracing::instrument(skip(self, library_ids), err(level = "info"))]
    pub async fn set_user_access(
        &self,
        user_id: i64,
        library_ids: &[i64],
    ) -> Result<(), LibraryError> {
        let mut tx = self.db.begin_write().await?;
        sqlx::query!("DELETE FROM library_permissions WHERE user_id = ?", user_id)
            .with_operation("DELETE", "library_permissions")
            .execute(&mut tx)
            .await?;
        let now = now_ms();
        for library_id in library_ids {
            sqlx::query!(
                "INSERT OR IGNORE INTO library_permissions (user_id, library_id, created_at)
                 SELECT ?, id, ? FROM libraries WHERE id = ?",
                user_id,
                now,
                library_id,
            )
            .with_operation("INSERT", "library_permissions")
            .execute(&mut tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    pub async fn all_grants(&self) -> Result<Vec<(i64, i64)>, LibraryError> {
        Ok(sqlx::query!(
            r#"SELECT user_id AS "user_id!", library_id AS "library_id!" FROM library_permissions"#
        )
        .with_operation("SELECT", "library_permissions")
        .fetch_all(self.db.pool())
        .await?
        .into_iter()
        .map(|row| (row.user_id, row.library_id))
        .collect())
    }

    #[tracing::instrument(skip(self))]
    pub async fn accessible(
        &self,
        user_id: i64,
    ) -> Result<Vec<claveso_protocol::Library>, LibraryError> {
        Ok(sqlx::query_as!(
            claveso_protocol::Library,
            r#"SELECT l.id AS "id", l.name
             FROM libraries l
             JOIN library_permissions p ON p.library_id = l.id
             WHERE p.user_id = ?
             ORDER BY l.name"#,
            user_id
        )
        .with_operation("SELECT", "libraries")
        .fetch_all(self.db.pool())
        .await?)
    }
}

/// Subfolders of `path` for picking a library root: hidden ones are skipped, symlinks followed.
#[tracing::instrument(err(level = "info"))]
pub async fn list_subdirs(path: &str) -> Result<DirListing, LibraryError> {
    let root = canonical_dir(path.trim()).await?;
    let unreadable = |source| LibraryError::Unreadable {
        path: path.to_owned(),
        source,
    };
    let mut entries = tokio::fs::read_dir(&root).await.map_err(unreadable)?;
    let mut subdirs = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(unreadable)? {
        let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
            continue;
        };
        let is_dir = tokio::fs::metadata(entry.path())
            .await
            .is_ok_and(|meta| meta.is_dir());
        if is_dir && !name.starts_with('.') {
            subdirs.push(name);
        }
    }
    subdirs.sort_by_key(|name| name.to_lowercase());
    let truncated = subdirs.len() > MAX_LISTED_DIRS;
    subdirs.truncate(MAX_LISTED_DIRS);

    let to_string = |p: &Path| {
        p.to_str()
            .map(ToOwned::to_owned)
            .ok_or(LibraryError::NonUtf8Path)
    };
    Ok(DirListing {
        path: to_string(&root)?,
        parent: root.parent().map(to_string).transpose()?,
        subdirs,
        truncated,
    })
}

const AUDIO_PROBE_ENTRIES: usize = 20_000;
const AUDIO_PROBE_TIME: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether each folder holds an audio file anywhere below it; `None` when the probe gave up.
#[tracing::instrument(name = "library.probe_audio", skip_all, fields(dirs = dirs.len()))]
pub async fn probe_audio(dirs: Vec<PathBuf>) -> Vec<Option<bool>> {
    let span = tracing::Span::current();
    let count = dirs.len();
    tokio::task::spawn_blocking(move || {
        span.in_scope(|| {
            let deadline = std::time::Instant::now() + AUDIO_PROBE_TIME;
            let mut budget = AUDIO_PROBE_ENTRIES;
            dirs.iter()
                .map(|dir| holds_audio(dir, &mut budget, deadline))
                .collect()
        })
    })
    .await
    .unwrap_or_else(|_| vec![None; count])
}

fn holds_audio(root: &Path, budget: &mut usize, deadline: std::time::Instant) -> Option<bool> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) if dir == root => return None,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            if *budget == 0 || std::time::Instant::now() > deadline {
                return None;
            }
            *budget -= 1;
            let path = entry.path();
            let hidden = entry.file_name().to_string_lossy().starts_with('.');
            match std::fs::metadata(&path) {
                Ok(meta) if meta.is_dir() && !hidden => pending.push(path),
                Ok(meta) if meta.is_file() && crate::catalog::is_audio(&path) => return Some(true),
                _ => {}
            }
        }
    }
    Some(false)
}

async fn canonical_dir(path: &str) -> Result<PathBuf, LibraryError> {
    if !Path::new(path).is_absolute() {
        return Err(LibraryError::RelativePath);
    }
    let unreadable = |source| LibraryError::Unreadable {
        path: path.to_owned(),
        source,
    };
    let root = tokio::fs::canonicalize(path).await.map_err(unreadable)?;
    if !tokio::fs::metadata(&root)
        .await
        .map_err(unreadable)?
        .is_dir()
    {
        return Err(LibraryError::NotADirectory(path.to_owned()));
    }
    let _readable = tokio::fs::read_dir(&root).await.map_err(unreadable)?;
    Ok(root)
}

pub async fn resolve_inside(root: &Path, relative: &str) -> std::io::Result<Option<PathBuf>> {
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

fn overlapping<'a>(
    root: &Path,
    mut existing: impl Iterator<Item = (&'a str, &'a str)>,
) -> Option<&'a str> {
    existing
        .find(|(_, other)| root.starts_with(other) || Path::new(other).starts_with(root))
        .map(|(name, _)| name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TempDir, user};

    async fn service() -> LibraryService {
        LibraryService::new(Database::open_in_memory().await.unwrap())
    }

    #[tokio::test]
    async fn other_writers_get_in_while_a_large_library_is_deleted() {
        const TRACKS: i64 = 20_000;
        let dir = TempDir::new();
        let db = Database::open(&dir.join("claveso.db")).await.unwrap();
        let libraries = LibraryService::new(db.clone());
        sqlx::query(
            "INSERT INTO libraries (id, name, root_path, created_at, updated_at)
             VALUES (1, 'Music', '/music', 0, 0)",
        )
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < ?1)
             INSERT INTO tracks (library_id, relative_path, title, duration_ms, format,
                                 file_size_bytes, file_modified_at, pid, created_at, updated_at)
             SELECT 1, 't' || x || '.flac', 'Track ' || x, 1000, 'FLAC', 1, 0, 'p' || x, 0, 0
             FROM n",
        )
        .bind(TRACKS)
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query("CREATE TABLE probe (x INTEGER)")
            .execute(db.pool())
            .await
            .unwrap();

        let deleting = tokio::spawn(async move { libraries.delete(1).await });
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
                    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tracks")
                        .fetch_one(db.pool())
                        .await?;
                    if left == 0 {
                        return Ok::<_, sqlx::Error>(writes);
                    }
                }
            }
        });
        let mut seen_midway = false;
        while !deleting.is_finished() {
            let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tracks")
                .fetch_one(db.pool())
                .await
                .unwrap();
            seen_midway |= left > 0 && left < TRACKS;
            tokio::task::yield_now().await;
        }
        deleting.await.unwrap().unwrap();
        let writes = writing
            .await
            .unwrap()
            .expect("no write failed while the deletion ran");
        assert!(writes > 0);
        assert!(seen_midway, "the deletion commits in batches");
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tracks")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(left, 0);
    }

    #[tokio::test]
    async fn deletion_spans_more_rows_than_one_batch() {
        let service = service().await;
        sqlx::query(
            "INSERT INTO libraries (id, name, root_path, created_at, updated_at)
             VALUES (1, 'Music', '/music', 0, 0)",
        )
        .execute(service.db.pool())
        .await
        .unwrap();
        sqlx::query(
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 600)
             INSERT INTO albums (id, library_id, title, pid, created_at, updated_at)
             SELECT x, 1, 'Album ' || x, 'p' || x, 0, 0 FROM n",
        )
        .execute(service.db.pool())
        .await
        .unwrap();
        sqlx::query(
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 700)
             INSERT INTO tracks
               (id, library_id, album_id, relative_path, title, duration_ms, format,
                file_size_bytes, file_modified_at, pid, created_at, updated_at)
             SELECT x, 1, NULL, 'f' || x, 'Track ' || x, 1000, 'flac', 1, 0, 'p' || x, 0, 0
             FROM n",
        )
        .execute(service.db.pool())
        .await
        .unwrap();

        let alice = user(&service.db, "alice").await;
        sqlx::query(
            "INSERT INTO playlists (id, user_id, name, revision, created_at, updated_at)
             VALUES (1, ?, 'Mix', 0, 0, 0)",
        )
        .bind(alice)
        .execute(service.db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO playlist_tracks (playlist_id, position, track_id) VALUES (1, 0, 700)",
        )
        .execute(service.db.pool())
        .await
        .unwrap();

        service.delete(1).await.unwrap();

        for (table, rows) in [
            (
                "tracks",
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM tracks")
                    .fetch_one(service.db.pool())
                    .await
                    .unwrap(),
            ),
            (
                "albums",
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM albums")
                    .fetch_one(service.db.pool())
                    .await
                    .unwrap(),
            ),
            (
                "libraries",
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM libraries")
                    .fetch_one(service.db.pool())
                    .await
                    .unwrap(),
            ),
        ] {
            assert_eq!(rows, 0, "{table}");
        }
        let entries: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM playlist_tracks")
            .fetch_one(service.db.pool())
            .await
            .unwrap();
        assert_eq!(entries, 0, "every batched removal drops its entries");
        let (revision, updated_at): (i64, i64) =
            sqlx::query_as("SELECT revision, updated_at FROM playlists WHERE id = 1")
                .fetch_one(service.db.pool())
                .await
                .unwrap();
        assert!(
            revision >= 1,
            "a batched removal invalidates older revisions"
        );
        assert!(updated_at > 0, "a batched removal counts as an update");
        assert!(matches!(
            service.delete(1).await,
            Err(LibraryError::NotFound)
        ));
    }

    #[tokio::test]
    async fn the_audio_probe_tells_audio_none_and_unknown_apart() {
        let dir = TempDir::new();
        std::fs::create_dir_all(dir.join("music/deep")).unwrap();
        std::fs::copy(
            crate::testing::fixture("silence.flac"),
            dir.join("music/deep/a.flac"),
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("photos")).unwrap();
        let found = probe_audio(vec![
            dir.join("music"),
            dir.join("photos"),
            dir.join("gone"),
        ])
        .await;
        assert_eq!(found, [Some(true), Some(false), None]);
    }

    #[test]
    fn overlap_is_detected_in_both_directions_but_not_for_siblings() {
        let existing = [("Music", "/srv/music"), ("Audiobooks", "/srv/books")];
        let check = |root: &str| overlapping(Path::new(root), existing.iter().copied());

        assert_eq!(check("/srv/music"), Some("Music"));
        assert_eq!(check("/srv/music/jazz"), Some("Music"));
        assert_eq!(check("/srv"), Some("Music"));
        assert_eq!(
            check("/srv/musicals"),
            None,
            "component-wise, not a string prefix"
        );
        assert_eq!(check("/data"), None);
    }

    #[tokio::test]
    async fn creates_libraries_with_canonical_paths() {
        let libraries = service().await;
        let dir = TempDir::new();
        let music = dir.child("music");

        let dotted = format!("{}/music/../music/", dir.path());
        let id = libraries.create(" Music ", &dotted, None).await.unwrap();

        let library = libraries.get(id).await.unwrap();
        assert_eq!(library.name, "Music");
        assert_eq!(library.root_path, music);
    }

    #[tokio::test]
    async fn rejects_bad_names_and_paths() {
        let libraries = service().await;
        let dir = TempDir::new();
        let music = dir.child("music");
        let file = format!("{}/file.txt", dir.path());
        std::fs::write(&file, b"").unwrap();
        libraries.create("Music", &music, None).await.unwrap();

        let cases = [
            ("  ", music.clone()),
            (&*"x".repeat(101), dir.child("long")),
            ("music", dir.child("other")),
            ("Relative", "music".to_owned()),
            ("Missing", format!("{}/missing", dir.path())),
            ("File", file),
            ("Inside", dir.child("music/jazz")),
            ("Outside", dir.path().to_owned()),
        ];
        let errors: Vec<String> = create_errors(&libraries, &cases).await;
        let expected = [
            "EmptyName",
            "NameTooLong",
            "NameTaken",
            "RelativePath",
            "Unreadable",
            "NotADirectory",
            "Overlaps",
            "Overlaps",
        ];
        assert_eq!(errors, expected);
        assert_eq!(libraries.list().await.unwrap().len(), 1);
    }

    async fn create_errors(libraries: &LibraryService, cases: &[(&str, String)]) -> Vec<String> {
        let mut errors = Vec::new();
        for (name, path) in cases {
            let err = libraries.create(name, path, None).await.unwrap_err();
            let debug = format!("{err:?}");
            errors.push(debug.split(['(', ' ', '{']).next().unwrap().to_owned());
        }
        errors
    }

    #[tokio::test]
    async fn lists_visible_subfolders_sorted_with_parent() {
        let dir = TempDir::new();
        for name in ["beta", "Alpha", ".hidden", "gamma/inner"] {
            dir.child(name);
        }
        std::fs::write(dir.join("song.flac"), b"").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("beta"), dir.join("linked")).unwrap();

        let listing = list_subdirs(&format!("{}/beta/..", dir.path()))
            .await
            .unwrap();
        assert_eq!(listing.path, dir.path(), "canonical");
        assert_eq!(
            listing.parent.as_deref(),
            Path::new(dir.path()).parent().and_then(Path::to_str)
        );
        #[cfg(unix)]
        assert_eq!(listing.subdirs, ["Alpha", "beta", "gamma", "linked"]);
        assert!(!listing.truncated);

        let root = list_subdirs("/").await.unwrap();
        assert_eq!(root.parent, None);
        assert!(matches!(
            list_subdirs("relative").await,
            Err(LibraryError::RelativePath)
        ));
    }

    #[tokio::test]
    async fn access_is_replaced_and_only_granted_libraries_are_listed() {
        let libraries = service().await;
        let dir = TempDir::new();
        let music = libraries
            .create("Music", &dir.child("music"), None)
            .await
            .unwrap();
        let books = libraries
            .create("Books", &dir.child("books"), None)
            .await
            .unwrap();
        let alice = user(&libraries.db, "alice").await;
        let bob = user(&libraries.db, "bob").await;

        libraries.set_access(music, &[alice, bob]).await.unwrap();
        libraries.set_access(books, &[alice]).await.unwrap();
        libraries.set_access(music, &[alice]).await.unwrap();

        let names = |libs: Vec<claveso_protocol::Library>| {
            libs.into_iter().map(|l| l.name).collect::<Vec<_>>()
        };
        assert_eq!(
            names(libraries.accessible(alice).await.unwrap()),
            ["Books", "Music"]
        );
        assert_eq!(libraries.accessible(bob).await.unwrap(), Vec::new());
        assert_eq!(libraries.granted_user_ids(music).await.unwrap(), [alice]);

        let counts: Vec<_> = libraries
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|l| (l.name, l.user_count))
            .collect();
        assert_eq!(counts, [("Books".to_owned(), 1), ("Music".to_owned(), 1)]);
    }

    #[tokio::test]
    async fn deleting_a_library_removes_its_grants() {
        let libraries = service().await;
        let dir = TempDir::new();
        let music = libraries
            .create("Music", &dir.child("music"), None)
            .await
            .unwrap();
        let alice = user(&libraries.db, "alice").await;
        libraries.set_access(music, &[alice]).await.unwrap();

        libraries.delete(music).await.unwrap();
        assert_eq!(libraries.accessible(alice).await.unwrap(), Vec::new());
        assert!(matches!(
            libraries.delete(music).await,
            Err(LibraryError::NotFound)
        ));
        assert!(matches!(
            libraries.set_access(music, &[]).await,
            Err(LibraryError::NotFound)
        ));
    }
}
