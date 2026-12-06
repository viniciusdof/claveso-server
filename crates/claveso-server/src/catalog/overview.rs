use std::collections::HashMap;

use sqlx_otel::QueryAnnotateExt as _;

use super::CatalogService;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LibraryTotals {
    pub tracks: i64,
    pub albums: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumCard {
    pub id: i64,
    pub library_id: i64,
    pub title: String,
    pub artists: String,
    pub has_cover: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackCard {
    pub id: i64,
    pub title: String,
    pub artists: String,
    pub album_id: Option<i64>,
    pub album_title: Option<String>,
    pub has_cover: bool,
    pub duration_ms: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProblemCounts {
    pub coverless: i64,
    pub unreadable: i64,
    pub missing: i64,
}

impl CatalogService {
    #[tracing::instrument(skip(self))]
    pub async fn totals(&self) -> Result<LibraryTotals, sqlx::Error> {
        let row = sqlx::query!(
            r#"SELECT
                 (SELECT COUNT(*) FROM tracks WHERE missing_at IS NULL) AS "tracks!: i64",
                 (SELECT COUNT(*) FROM albums WHERE missing_at IS NULL) AS "albums!: i64""#
        )
        .with_operation("SELECT", "tracks")
        .fetch_one(self.db.pool())
        .await?;
        Ok(LibraryTotals {
            tracks: row.tracks,
            albums: row.albums,
        })
    }

    /// Newest first; `library_id` narrows to one library.
    #[tracing::instrument(skip(self))]
    pub async fn recent_albums(
        &self,
        library_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<AlbumCard>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT al.id, al.library_id, al.title,
                      (al.cover_path IS NOT NULL OR EXISTS (
                         SELECT 1 FROM album_artwork aw
                          WHERE aw.album_id = al.id AND aw.path IS NOT NULL
                      )) AS "has_cover!: bool",
                      COALESCE((SELECT group_concat(ar.name, ', ' ORDER BY aa.position)
                                FROM album_artists aa JOIN artists ar ON ar.id = aa.artist_id
                                WHERE aa.album_id = al.id), '') AS "artists!: String"
               FROM albums al
               WHERE al.missing_at IS NULL AND (?1 IS NULL OR al.library_id = ?1)
               ORDER BY al.created_at DESC, al.id DESC LIMIT ?2"#,
            library_id,
            limit,
        )
        .with_operation("SELECT", "albums")
        .fetch_all(self.db.pool())
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| AlbumCard {
                id: row.id,
                library_id: row.library_id,
                title: row.title,
                artists: row.artists,
                has_cover: row.has_cover,
            })
            .collect())
    }

    /// Up to `per_library` recent album ids with a cover, per library.
    #[tracing::instrument(skip(self))]
    pub async fn library_covers(
        &self,
        per_library: i64,
    ) -> Result<HashMap<i64, Vec<i64>>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT library_id AS "library_id!", id AS "id!" FROM (
                 SELECT al.library_id, al.id, ROW_NUMBER() OVER (
                   PARTITION BY al.library_id ORDER BY al.created_at DESC, al.id DESC) AS n
                 FROM albums al
                 WHERE al.missing_at IS NULL
                   AND (al.cover_path IS NOT NULL OR EXISTS (
                          SELECT 1 FROM album_artwork aw
                           WHERE aw.album_id = al.id AND aw.path IS NOT NULL)))
               WHERE n <= ?"#,
            per_library,
        )
        .with_operation("SELECT", "albums")
        .fetch_all(self.db.pool())
        .await?;
        let mut covers: HashMap<i64, Vec<i64>> = HashMap::new();
        for row in rows {
            covers.entry(row.library_id).or_default().push(row.id);
        }
        Ok(covers)
    }

    #[tracing::instrument(skip(self))]
    pub async fn library_totals(&self) -> Result<HashMap<i64, LibraryTotals>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT l.id AS "id!",
                 (SELECT COUNT(*) FROM tracks t WHERE t.library_id = l.id AND t.missing_at IS NULL)
                   AS "tracks!: i64",
                 (SELECT COUNT(*) FROM albums a WHERE a.library_id = l.id AND a.missing_at IS NULL)
                   AS "albums!: i64"
               FROM libraries l"#
        )
        .with_operation("SELECT", "libraries")
        .fetch_all(self.db.pool())
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                (
                    row.id,
                    LibraryTotals {
                        tracks: row.tracks,
                        albums: row.albums,
                    },
                )
            })
            .collect())
    }

    #[tracing::instrument(skip(self))]
    pub async fn problem_counts(&self) -> Result<HashMap<i64, ProblemCounts>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT l.id AS "id!",
                 (SELECT COUNT(*) FROM albums a WHERE a.library_id = l.id
                    AND a.missing_at IS NULL AND a.cover_path IS NULL) AS "coverless!: i64",
                 (SELECT COUNT(*) FROM unreadable_files u WHERE u.library_id = l.id)
                    AS "unreadable!: i64",
                 (SELECT COUNT(*) FROM tracks t WHERE t.library_id = l.id
                    AND t.missing_at IS NOT NULL) AS "missing!: i64"
               FROM libraries l"#
        )
        .with_operation("SELECT", "albums")
        .fetch_all(self.db.pool())
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                (
                    row.id,
                    ProblemCounts {
                        coverless: row.coverless,
                        unreadable: row.unreadable,
                        missing: row.missing,
                    },
                )
            })
            .collect())
    }

    #[tracing::instrument(skip(self, ids), fields(tracks = ids.len()))]
    pub async fn track_cards(&self, ids: &[i64]) -> Result<HashMap<i64, TrackCard>, sqlx::Error> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let ids = serde_json::Value::from(ids.to_vec()).to_string();
        let rows = sqlx::query!(
            r#"SELECT t.id, t.title, t.duration_ms, t.album_id, al.title AS "album_title?",
                      COALESCE(al.cover_path IS NOT NULL OR EXISTS (
                         SELECT 1 FROM album_artwork aw
                          WHERE aw.album_id = al.id AND aw.path IS NOT NULL
                      ), 0) AS "has_cover!: bool",
                      COALESCE((SELECT group_concat(ar.name, ', ' ORDER BY ta.position)
                                FROM track_artists ta JOIN artists ar ON ar.id = ta.artist_id
                                WHERE ta.track_id = t.id AND ta.role = 'artist'), '')
                        AS "artists!: String"
               FROM tracks t LEFT JOIN albums al ON al.id = t.album_id
               WHERE t.id IN (SELECT value FROM json_each(?))"#,
            ids,
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(self.db.pool())
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                (
                    row.id,
                    TrackCard {
                        id: row.id,
                        title: row.title,
                        artists: row.artists,
                        album_id: row.album_id,
                        album_title: row.album_title,
                        has_cover: row.has_cover,
                        duration_ms: row.duration_ms,
                    },
                )
            })
            .collect())
    }

    /// Distinct single artist tags that may hold several names, and how many tags exist in all.
    #[tracing::instrument(skip(self))]
    pub async fn artist_tag_samples(&self, limit: i64) -> Result<(Vec<String>, i64), sqlx::Error> {
        let total = sqlx::query_scalar!(
            r#"SELECT COUNT(DISTINCT artist_tag) AS "n!: i64" FROM tracks
               WHERE artist_tag IS NOT NULL AND missing_at IS NULL"#
        )
        .with_operation("SELECT", "tracks")
        .fetch_one(self.db.pool())
        .await?;
        let samples = sqlx::query_scalar!(
            r#"SELECT DISTINCT artist_tag AS "artist_tag!" FROM tracks
               WHERE artist_tag IS NOT NULL AND missing_at IS NULL
                 AND (artist_tag GLOB '*[^A-Za-z0-9 ]*'
                      OR lower(artist_tag) GLOB '* feat*' OR lower(artist_tag) GLOB '* ft*'
                      OR lower(artist_tag) GLOB '* with *' OR lower(artist_tag) GLOB '* and *'
                      OR lower(artist_tag) GLOB '* vs*' OR lower(artist_tag) GLOB '* x *')
               ORDER BY artist_tag COLLATE NOCASE LIMIT ?"#,
            limit,
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(self.db.pool())
        .await?;
        Ok((samples, total))
    }
}
