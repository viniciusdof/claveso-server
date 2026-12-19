mod album;
mod artwork;
mod browse;
mod favorites;
pub(crate) mod matching;
mod overview;
mod prune;
pub(crate) mod scan;
mod scanner;
mod search;
mod tags;
mod watch;

pub use album::VARIOUS_ARTISTS_MBID;
pub use artwork::{ArtworkError, ArtworkOwner, ArtworkService, CoverSource, Image, ImageBody};
pub use browse::{AlbumFilter, PageRequest, TrackFilter};
pub use claveso_protocol::{ScanReport, ScanStatus};
pub use overview::{AlbumCard, LibraryTotals, ProblemCounts, TrackCard};
pub use prune::{PruneReport, prune_and_record};
pub use scan::ScanError;
pub use scanner::{ScanTrigger, Scanner};
pub use tags::{audio_content_type, embedded_lyrics, is_audio};
pub use watch::WatcherService;

use crate::db::Database;
use sqlx_otel::QueryAnnotateExt as _;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LibraryStats {
    pub tracks: i64,
    pub albums: i64,
    pub missing: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing<T> {
    pub items: Vec<T>,
    pub total: i64,
}

impl<T> Listing<T> {
    fn new(items: Vec<T>, total: Option<i64>) -> Self {
        Self {
            items,
            total: total.unwrap_or(0),
        }
    }

    #[must_use]
    pub fn more(&self) -> i64 {
        self.total - i64::try_from(self.items.len()).unwrap_or(i64::MAX)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverlessAlbum {
    pub title: String,
    pub artists: String,
    pub folder: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryProblems {
    pub missing: Listing<String>,
    pub unreadable: Listing<(String, String)>,
    pub coverless: Listing<CoverlessAlbum>,
}

impl LibraryProblems {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.missing.total + self.unreadable.total + self.coverless.total == 0
    }
}

#[derive(Debug, Clone)]
pub struct CatalogService {
    db: Database,
}

impl CatalogService {
    #[must_use]
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    #[tracing::instrument(skip(self))]
    pub async fn library_stats(&self, library_id: i64) -> Result<LibraryStats, sqlx::Error> {
        let row = sqlx::query!(
            r#"SELECT
                 (SELECT COUNT(*) FROM tracks WHERE library_id = ?1 AND missing_at IS NULL)
                   AS "tracks!: i64",
                 (SELECT COUNT(*) FROM albums WHERE library_id = ?1 AND missing_at IS NULL)
                   AS "albums!: i64",
                 (SELECT COUNT(*) FROM tracks WHERE library_id = ?1 AND missing_at IS NOT NULL)
                   AS "missing!: i64""#,
            library_id
        )
        .with_operation("SELECT", "tracks")
        .fetch_one(self.db.pool())
        .await?;
        Ok(LibraryStats {
            tracks: row.tracks,
            albums: row.albums,
            missing: row.missing,
        })
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn library_problems(
        &self,
        library_id: i64,
        limit: i64,
    ) -> Result<LibraryProblems, sqlx::Error> {
        let missing = sqlx::query!(
            r#"SELECT relative_path, COUNT(*) OVER () AS "total!: i64" FROM tracks
               WHERE library_id = ? AND missing_at IS NOT NULL
               ORDER BY relative_path LIMIT ?"#,
            library_id,
            limit,
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(self.db.pool())
        .await?;
        let unreadable = sqlx::query!(
            r#"SELECT relative_path, error, COUNT(*) OVER () AS "total!: i64"
               FROM unreadable_files WHERE library_id = ?
               ORDER BY relative_path LIMIT ?"#,
            library_id,
            limit,
        )
        .with_operation("SELECT", "unreadable_files")
        .fetch_all(self.db.pool())
        .await?;
        let coverless = sqlx::query!(
            r#"SELECT al.title,
                      COALESCE((SELECT group_concat(ar.name, ', ' ORDER BY aa.position)
                                FROM album_artists aa JOIN artists ar ON ar.id = aa.artist_id
                                WHERE aa.album_id = al.id), '') AS "artists!: String",
                      (SELECT t.relative_path FROM tracks t
                       WHERE t.album_id = al.id AND t.missing_at IS NULL
                       ORDER BY t.relative_path LIMIT 1) AS "track_path?: String",
                      COUNT(*) OVER () AS "total!: i64"
               FROM albums al
               WHERE al.library_id = ? AND al.missing_at IS NULL AND al.cover_path IS NULL
               ORDER BY al.title COLLATE NOCASE LIMIT ?"#,
            library_id,
            limit,
        )
        .with_operation("SELECT", "albums")
        .fetch_all(self.db.pool())
        .await?;
        Ok(LibraryProblems {
            missing: Listing::new(
                missing
                    .iter()
                    .map(|row| row.relative_path.clone())
                    .collect(),
                missing.first().map(|row| row.total),
            ),
            unreadable: Listing::new(
                unreadable
                    .iter()
                    .map(|row| (row.relative_path.clone(), row.error.clone()))
                    .collect(),
                unreadable.first().map(|row| row.total),
            ),
            coverless: Listing::new(
                coverless
                    .iter()
                    .map(|row| CoverlessAlbum {
                        title: row.title.clone(),
                        artists: row.artists.clone(),
                        folder: row.track_path.as_deref().and_then(|path| {
                            std::path::Path::new(path)
                                .parent()
                                .and_then(std::path::Path::to_str)
                                .map(ToOwned::to_owned)
                        }),
                    })
                    .collect(),
                coverless.first().map(|row| row.total),
            ),
        })
    }

    #[tracing::instrument(skip(self, track_ids), fields(tracks = track_ids.len()), err(level = "info"))]
    pub async fn can_play_all(&self, user_id: i64, track_ids: &[i64]) -> Result<bool, sqlx::Error> {
        let distinct: std::collections::BTreeSet<_> = track_ids.iter().collect();
        let ids = serde_json::Value::from(track_ids.to_vec()).to_string();
        let found = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "n!: i64" FROM tracks t
               JOIN library_permissions p ON p.library_id = t.library_id AND p.user_id = ?1
               WHERE t.missing_at IS NULL AND t.id IN (SELECT value FROM json_each(?2))"#,
            user_id,
            ids,
        )
        .with_operation("SELECT", "tracks")
        .fetch_one(self.db.pool())
        .await?;
        Ok(usize::try_from(found).is_ok_and(|found| found == distinct.len()))
    }

    #[tracing::instrument(skip(self, queued), fields(pairs = queued.len()), err(level = "info"))]
    pub async fn playable_tracks(&self, queued: &[(i64, i64)]) -> Result<Vec<i64>, sqlx::Error> {
        if queued.is_empty() {
            return Ok(Vec::new());
        }
        let pairs: Vec<[i64; 2]> = queued.iter().map(|(track, user)| [*user, *track]).collect();
        let pairs = serde_json::Value::from(pairs).to_string();
        sqlx::query_scalar!(
            r#"SELECT DISTINCT CAST(json_extract(entry.value, '$[1]') AS INTEGER) AS "track_id!: i64"
               FROM json_each(?1) entry
               JOIN tracks t ON t.id = CAST(json_extract(entry.value, '$[1]') AS INTEGER)
               JOIN library_permissions p ON p.library_id = t.library_id
                                         AND p.user_id = CAST(json_extract(entry.value, '$[0]') AS INTEGER)
               WHERE t.missing_at IS NULL"#,
            pairs,
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(self.db.pool())
        .await
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn track_duration(&self, track_id: i64) -> Result<Option<u64>, sqlx::Error> {
        let duration = sqlx::query_scalar!(
            r#"SELECT duration_ms AS "duration_ms!" FROM tracks WHERE id = ?"#,
            track_id,
        )
        .with_operation("SELECT", "tracks")
        .fetch_optional(self.db.pool())
        .await?;
        Ok(duration.and_then(|ms| u64::try_from(ms).ok()))
    }

    #[tracing::instrument(skip(self, track_ids), fields(tracks = track_ids.len()), err(level = "info"))]
    pub async fn album_has_any(
        &self,
        album_id: i64,
        track_ids: &[i64],
    ) -> Result<bool, sqlx::Error> {
        if track_ids.is_empty() {
            return Ok(false);
        }
        let ids = serde_json::Value::from(track_ids.to_vec()).to_string();
        sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM tracks
                              WHERE album_id = ?1 AND id IN (SELECT value FROM json_each(?2)))
                 AS "found!: bool""#,
            album_id,
            ids,
        )
        .with_operation("SELECT", "tracks")
        .fetch_one(self.db.pool())
        .await
    }

    #[tracing::instrument(skip(self, track_ids), err(level = "info"))]
    pub async fn artist_has_any(
        &self,
        artist_id: i64,
        track_ids: &[i64],
    ) -> Result<bool, sqlx::Error> {
        if track_ids.is_empty() {
            return Ok(false);
        }
        let ids = serde_json::Value::from(track_ids.to_vec()).to_string();
        sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM track_artists
                              WHERE artist_id = ?1
                                AND track_id IN (SELECT value FROM json_each(?2)))
                 AS "found!: bool""#,
            artist_id,
            ids,
        )
        .with_operation("SELECT", "track_artists")
        .fetch_one(self.db.pool())
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use lofty::prelude::ItemKey;

    use super::*;
    use crate::library::LibraryService;
    use crate::testing::{TempDir, jpeg, put};

    #[tokio::test]
    async fn library_problems_list_missing_unreadable_and_coverless() {
        let dir = TempDir::new();
        let root = PathBuf::from(dir.child("music"));
        let album =
            |title: &'static str| vec![(ItemKey::AlbumTitle, title), (ItemKey::TrackArtist, "Ann")];
        put(&root, "a/1.flac", "silence.flac", &album("Bare"));
        put(&root, "b/1.flac", "silence.flac", &album("Covered"));
        std::fs::write(root.join("b/cover.jpg"), jpeg(4, 4)).unwrap();
        put(&root, "c/1.flac", "silence.flac", &album("Gone"));
        put(&root, "c/2.mp3", "silence.mp3", &album("Gone"));
        std::fs::write(root.join("a/broken.flac"), b"not audio").unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let libraries = LibraryService::new(db.clone());
        let id = libraries
            .create("Music", root.to_str().unwrap(), None)
            .await
            .unwrap();
        let library = libraries.get(id).await.unwrap();
        let scan = || crate::testing::scan(&db, &library);
        let catalog = CatalogService::new(db.clone());

        scan().await;
        std::fs::remove_file(root.join("c/1.flac")).unwrap();
        std::fs::remove_file(root.join("c/2.mp3")).unwrap();
        scan().await;
        let problems = catalog.library_problems(id, 10).await.unwrap();
        assert_eq!(problems.missing.items, ["c/1.flac", "c/2.mp3"]);
        assert_eq!(problems.unreadable.items.len(), 1);
        assert_eq!(problems.unreadable.items[0].0, "a/broken.flac");
        let coverless: Vec<_> = problems
            .coverless
            .items
            .iter()
            .map(|a| (a.title.as_str(), a.artists.as_str(), a.folder.as_deref()))
            .collect();
        assert_eq!(
            coverless,
            [("Bare", "Ann", Some("a"))],
            "a missing album is not listed"
        );

        let capped = catalog.library_problems(id, 1).await.unwrap();
        assert_eq!((capped.missing.total, capped.missing.more()), (2, 1));

        std::fs::remove_file(root.join("a/broken.flac")).unwrap();
        scan().await;
        let problems = catalog.library_problems(id, 10).await.unwrap();
        assert_eq!(problems.unreadable.total, 0, "fixed files leave the list");
        assert!(!problems.is_empty());
    }
}
