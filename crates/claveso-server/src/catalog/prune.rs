use sqlx_otel::QueryAnnotateExt as _;

use crate::db::{Database, now_ms};
use crate::metrics::Metrics;

const PRUNE_BATCH: i64 = 500;
const SORT_NAME_BATCH: usize = 500;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub tracks: u64,
    pub albums: u64,
    pub artists: u64,
    pub genres: u64,
}

impl PruneReport {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tracks + self.albums + self.artists + self.genres == 0
    }
}

async fn purge_tracks(db: &Database, library_id: i64, before: i64) -> Result<u64, sqlx::Error> {
    let mut purged = 0;
    loop {
        let ids: Vec<i64> = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM tracks
               WHERE library_id = ?1 AND missing_at IS NOT NULL AND missing_at < ?2
               LIMIT ?3"#,
            library_id,
            before,
            PRUNE_BATCH,
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(db.pool())
        .await?;
        if ids.is_empty() {
            return Ok(purged);
        }
        let ids = super::scan::id_list(ids.iter().copied());
        let mut tx = db.begin_write().await?;
        crate::playlists::bump_removed_tracks(&mut tx, &ids, now_ms()).await?;
        let deleted = sqlx::query!(
            "DELETE FROM tracks WHERE id IN (SELECT value FROM json_each(?1))",
            ids,
        )
        .with_operation("DELETE", "tracks")
        .execute(&mut tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        purged += deleted;
        tokio::task::yield_now().await;
    }
}

pub async fn prune_and_record(db: &Database, metrics: &Metrics, purge: Option<(i64, i64)>) {
    match prune_catalog(db, purge).await {
        Ok(report) if !report.is_empty() => {
            tracing::info!(
                tracks = report.tracks,
                albums = report.albums,
                artists = report.artists,
                genres = report.genres,
                "catalog rows pruned"
            );
            metrics.pruned(&report);
        }
        Ok(_) => {}
        Err(err) => tracing::warn!(error = %err, "cannot prune the catalog"),
    }
}

#[tracing::instrument(name = "catalog.prune", skip(db), err(level = "info"))]
pub async fn prune_catalog(
    db: &Database,
    purge: Option<(i64, i64)>,
) -> Result<PruneReport, sqlx::Error> {
    let mut report = PruneReport::default();
    if let Some((library_id, before)) = purge {
        report.tracks = purge_tracks(db, library_id, before).await?;
    }

    loop {
        let deleted = sqlx::query!(
            "DELETE FROM albums
             WHERE id IN (SELECT al.id FROM albums al
                          WHERE NOT EXISTS (SELECT 1 FROM tracks t WHERE t.album_id = al.id)
                          LIMIT ?)",
            PRUNE_BATCH,
        )
        .with_operation("DELETE", "albums")
        .execute(db.pool())
        .await?
        .rows_affected();
        report.albums += deleted;
        if deleted == 0 {
            break;
        }
        tokio::task::yield_now().await;
    }

    loop {
        let deleted = sqlx::query!(
            r#"DELETE FROM artists
               WHERE id IN (SELECT ar.id FROM artists ar
                            WHERE NOT EXISTS (SELECT 1 FROM track_artists ta
                                              WHERE ta.artist_id = ar.id)
                              AND NOT EXISTS (SELECT 1 FROM album_artists aa
                                              WHERE aa.artist_id = ar.id)
                              AND NOT EXISTS (SELECT 1 FROM library_artists la
                                              WHERE la.artist_id = ar.id)
                            LIMIT ?)"#,
            PRUNE_BATCH,
        )
        .with_operation("DELETE", "artists")
        .execute(db.pool())
        .await?
        .rows_affected();
        report.artists += deleted;
        if deleted == 0 {
            break;
        }
        tokio::task::yield_now().await;
    }

    let stale = sqlx::query_scalar!(
        r#"SELECT ar.id AS "id!" FROM artists ar
           WHERE ar.sort_name IS NOT NULL
             AND NOT EXISTS (SELECT 1 FROM artist_sort_names s
                             WHERE s.artist_id = ar.id AND s.sort_name = ar.sort_name)"#
    )
    .with_operation("SELECT", "artists")
    .fetch_all(db.pool())
    .await?;
    for chunk in stale.chunks(SORT_NAME_BATCH) {
        let mut tx = db.begin_write().await?;
        super::scan::sync_artist_sort_names(&mut tx, super::scan::id_list(chunk.iter().copied()))
            .await?;
        tx.commit().await?;
        tokio::task::yield_now().await;
    }

    loop {
        let deleted = sqlx::query!(
            "DELETE FROM genres
             WHERE id IN (SELECT g.id FROM genres g
                          WHERE NOT EXISTS (SELECT 1 FROM track_genres tg
                                            WHERE tg.genre_id = g.id)
                          LIMIT ?)",
            PRUNE_BATCH,
        )
        .with_operation("DELETE", "genres")
        .execute(db.pool())
        .await?
        .rows_affected();
        report.genres += deleted;
        if deleted == 0 {
            break;
        }
        tokio::task::yield_now().await;
    }

    sqlx::query(
        "DELETE FROM favorites
         WHERE NOT EXISTS (SELECT 1 FROM tracks t WHERE kind = 'track' AND t.id = target_id)
           AND NOT EXISTS (SELECT 1 FROM albums al WHERE kind = 'album' AND al.id = target_id)
           AND NOT EXISTS (SELECT 1 FROM artists ar WHERE kind = 'artist' AND ar.id = target_id)",
    )
    .with_operation("DELETE", "favorites")
    .execute(db.pool())
    .await?;

    Ok(report)
}

#[cfg(test)]
mod tests {
    use lofty::prelude::ItemKey;

    use super::*;
    use crate::db::now_ms;
    use crate::library::LibraryService;
    use crate::testing::{TempDir, put, scan};

    fn tagged(album: &'static str) -> Vec<(ItemKey, &'static str)> {
        vec![
            (ItemKey::TrackArtist, "Ann"),
            (ItemKey::AlbumTitle, album),
            (ItemKey::Genre, "Rock"),
        ]
    }

    async fn count(db: &Database, table: &'static str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
            .fetch_one(db.pool())
            .await
            .unwrap()
    }

    async fn only_id(db: &Database, table: &'static str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT id FROM {table}")))
            .fetch_one(db.pool())
            .await
            .unwrap()
    }

    async fn library_with_metadata() -> (Database, LibraryService, i64, TempDir) {
        let dir = TempDir::new();
        let root = std::path::Path::new(dir.path());
        put(root, "a/1.flac", "silence.flac", &tagged("Record"));
        let db = Database::open_in_memory().await.unwrap();
        let libraries = LibraryService::new(db.clone());
        let id = libraries.create("Music", dir.path(), None).await.unwrap();
        let library = libraries.get(id).await.unwrap();
        scan(&db, &library).await;

        let artist = only_id(&db, "artists").await;
        sqlx::query(
            "INSERT INTO external_ids (entity_kind, entity_id, namespace, value)
             VALUES ('artist', ?, 'musicbrainz', 'artist-mbid')",
        )
        .bind(artist)
        .execute(db.pool())
        .await
        .unwrap();
        (db, libraries, id, dir)
    }

    #[tokio::test]
    async fn a_purged_track_takes_its_album_artist_genre_and_metadata() {
        let (db, libraries, id, dir) = library_with_metadata().await;
        std::fs::remove_file(dir.join("a/1.flac")).unwrap();
        let library = libraries.get(id).await.unwrap();
        scan(&db, &library).await;
        assert_eq!(count(&db, "tracks").await, 1, "missing tracks are kept");
        sqlx::query("UPDATE tracks SET missing_at = 1")
            .execute(db.pool())
            .await
            .unwrap();
        let alice = crate::testing::user(&db, "alice").await;
        for (kind, table) in [
            ("track", "tracks"),
            ("album", "albums"),
            ("artist", "artists"),
        ] {
            let target = only_id(&db, table).await;
            sqlx::query(
                "INSERT INTO favorites (user_id, kind, target_id, created_at)
                 VALUES (?, ?, ?, ?)",
            )
            .bind(alice)
            .bind(kind)
            .bind(target)
            .bind(now_ms())
            .execute(db.pool())
            .await
            .unwrap();
        }

        let report = prune_catalog(&db, Some((id, now_ms()))).await.unwrap();

        assert_eq!(
            report,
            PruneReport {
                tracks: 1,
                albums: 1,
                artists: 1,
                genres: 1,
            }
        );
        for table in [
            "tracks",
            "albums",
            "artists",
            "genres",
            "track_artists",
            "album_artists",
            "track_genres",
            "external_ids",
            "artists_fts",
            "favorites",
        ] {
            assert_eq!(count(&db, table).await, 0, "{table}");
        }
    }

    #[tokio::test]
    async fn recently_missing_tracks_survive_the_purge_cutoff() {
        let (db, _, id, dir) = library_with_metadata().await;
        std::fs::remove_file(dir.join("a/1.flac")).unwrap();
        let library = LibraryService::new(db.clone()).get(id).await.unwrap();
        scan(&db, &library).await;
        let cutoff = now_ms() - 86_400_000;

        let report = prune_catalog(&db, Some((id, cutoff))).await.unwrap();

        assert!(report.is_empty(), "{report:?}");
        assert_eq!(count(&db, "tracks").await, 1);
        assert_eq!(count(&db, "albums").await, 1);
    }

    #[tokio::test]
    async fn the_purge_only_touches_the_scanned_library() {
        let first = TempDir::new();
        let second = TempDir::new();
        put(
            std::path::Path::new(first.path()),
            "a.flac",
            "silence.flac",
            &tagged("First"),
        );
        put(
            std::path::Path::new(second.path()),
            "b.flac",
            "silence.flac",
            &tagged("Second"),
        );
        let db = Database::open_in_memory().await.unwrap();
        let libraries = LibraryService::new(db.clone());
        let a = libraries.create("A", first.path(), None).await.unwrap();
        let b = libraries.create("B", second.path(), None).await.unwrap();
        for id in [a, b] {
            let library = libraries.get(id).await.unwrap();
            scan(&db, &library).await;
        }
        std::fs::remove_file(first.join("a.flac")).unwrap();
        std::fs::remove_file(second.join("b.flac")).unwrap();
        for id in [a, b] {
            let library = libraries.get(id).await.unwrap();
            scan(&db, &library).await;
        }
        sqlx::query("UPDATE tracks SET missing_at = 1")
            .execute(db.pool())
            .await
            .unwrap();

        let report = prune_catalog(&db, Some((a, now_ms()))).await.unwrap();

        assert_eq!(report.tracks, 1, "{report:?}");
        let remaining: Vec<i64> = sqlx::query_scalar("SELECT library_id FROM tracks")
            .fetch_all(db.pool())
            .await
            .unwrap();
        assert_eq!(remaining, [b], "library B keeps its missing track");
        assert_eq!(count(&db, "albums").await, 1);
    }

    #[tokio::test]
    async fn purging_a_track_bumps_the_revision_of_the_playlists_holding_it() {
        let (db, libraries, id, dir) = library_with_metadata().await;
        let user = crate::testing::user(&db, "ann").await;
        let track = only_id(&db, "tracks").await;
        for playlist in [1, 2] {
            sqlx::query(
                "INSERT INTO playlists (id, user_id, name, revision, created_at, updated_at)
                 VALUES (?, ?, ?, 0, 0, 0)",
            )
            .bind(playlist)
            .bind(user)
            .bind(format!("lists {playlist}"))
            .execute(db.pool())
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO playlist_tracks (playlist_id, position, track_id) VALUES (1, 0, ?)",
        )
        .bind(track)
        .execute(db.pool())
        .await
        .unwrap();
        std::fs::remove_file(dir.join("a/1.flac")).unwrap();
        let library = libraries.get(id).await.unwrap();
        scan(&db, &library).await;
        sqlx::query("UPDATE tracks SET missing_at = 1")
            .execute(db.pool())
            .await
            .unwrap();

        prune_catalog(&db, Some((id, now_ms()))).await.unwrap();

        let revisions: Vec<i64> = sqlx::query_scalar("SELECT revision FROM playlists ORDER BY id")
            .fetch_all(db.pool())
            .await
            .unwrap();
        assert_eq!(revisions, [1, 0], "only the list that lost a track changes");
        let updated: Vec<i64> = sqlx::query_scalar("SELECT updated_at FROM playlists ORDER BY id")
            .fetch_all(db.pool())
            .await
            .unwrap();
        assert!(
            updated[0] > 0,
            "the list that lost a track counts as updated"
        );
        assert_eq!(updated[1], 0, "the other list is untouched");
        assert_eq!(count(&db, "playlist_tracks").await, 0);
    }

    #[tokio::test]
    async fn deleting_a_library_leaves_no_orphaned_artists_genres_or_index_rows() {
        let (db, libraries, id, _dir) = library_with_metadata().await;

        libraries.delete(id).await.unwrap();
        let report = prune_catalog(&db, None).await.unwrap();

        assert_eq!(report.artists, 1, "{report:?}");
        assert_eq!(report.genres, 1, "{report:?}");
        for table in ["artists", "genres", "external_ids", "artists_fts"] {
            assert_eq!(count(&db, table).await, 0, "{table}");
        }
    }

    #[tokio::test]
    async fn a_library_still_on_disk_is_untouched() {
        let (db, _, id, _dir) = library_with_metadata().await;

        let report = prune_catalog(&db, Some((id, now_ms() - 86_400_000)))
            .await
            .unwrap();

        assert!(report.is_empty(), "{report:?}");
        assert_eq!(count(&db, "tracks").await, 1);
        assert_eq!(count(&db, "artists").await, 1);
    }

    #[tokio::test]
    async fn a_sort_name_left_only_in_a_deleted_library_is_cleared() {
        let dir = TempDir::new();
        let db = Database::open_in_memory().await.unwrap();
        let libraries = LibraryService::new(db.clone());
        let mut ids = Vec::new();
        for (folder, sort) in [("sorted", "Ann, The"), ("plain", "")] {
            let root = std::path::PathBuf::from(dir.child(folder));
            let items = [
                (ItemKey::TrackArtist, "The Ann"),
                (ItemKey::TrackArtistSortOrder, sort),
            ];
            put(&root, "1.flac", "silence.flac", &items);
            let id = libraries
                .create(folder, root.to_str().unwrap(), None)
                .await
                .unwrap();
            scan(&db, &libraries.get(id).await.unwrap()).await;
            ids.push(id);
        }
        let sort_name = || async {
            sqlx::query_scalar::<_, Option<String>>("SELECT sort_name FROM artists")
                .fetch_one(db.pool())
                .await
                .unwrap()
        };
        assert_eq!(sort_name().await.as_deref(), Some("Ann, The"));

        libraries.delete(ids[0]).await.unwrap();
        prune_catalog(&db, None).await.unwrap();
        assert_eq!(sort_name().await, None);
    }
}
