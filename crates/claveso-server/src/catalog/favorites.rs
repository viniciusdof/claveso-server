use std::collections::HashMap;

use claveso_protocol::{Album, Artist, Favorite, FavoriteKind, Page, Track};
use sqlx::types::Json;
use sqlx_otel::QueryAnnotateExt as _;

use super::{CatalogService, PageRequest};
use crate::db::now_ms;

impl CatalogService {
    /// `false` when `target` is not in a library the user can access.
    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn favorite(
        &self,
        user_id: i64,
        kind: FavoriteKind,
        target: i64,
    ) -> Result<bool, sqlx::Error> {
        let mut tx = self.db.begin_write().await?;
        let visible = match kind {
            FavoriteKind::Track => {
                sqlx::query_scalar!(
                    r#"SELECT EXISTS (SELECT 1 FROM tracks t
                                  WHERE t.id = ?2 AND t.missing_at IS NULL
                                    AND EXISTS (SELECT 1 FROM library_permissions p
                                                WHERE p.library_id = t.library_id
                                                  AND p.user_id = ?1)) AS "visible!: bool""#,
                    user_id,
                    target,
                )
                .with_operation("SELECT", "tracks")
                .fetch_one(&mut tx)
                .await?
            }
            FavoriteKind::Album => {
                sqlx::query_scalar!(
                    r#"SELECT EXISTS (SELECT 1 FROM albums al
                                  WHERE al.id = ?2 AND al.missing_at IS NULL
                                    AND EXISTS (SELECT 1 FROM library_permissions p
                                                WHERE p.library_id = al.library_id
                                                  AND p.user_id = ?1)) AS "visible!: bool""#,
                    user_id,
                    target,
                )
                .with_operation("SELECT", "albums")
                .fetch_one(&mut tx)
                .await?
            }
            FavoriteKind::Artist => {
                sqlx::query_scalar!(
                    r#"SELECT EXISTS (SELECT 1 FROM library_artists la
                                  JOIN library_permissions p ON p.library_id = la.library_id
                                  WHERE la.artist_id = ?2 AND p.user_id = ?1) AS "visible!: bool""#,
                    user_id,
                    target,
                )
                .with_operation("SELECT", "library_artists")
                .fetch_one(&mut tx)
                .await?
            }
        };
        if !visible {
            return Ok(false);
        }
        sqlx::query!(
            "INSERT INTO favorites (user_id, kind, target_id, created_at)
             VALUES (?, ?, ?, ?)
             ON CONFLICT (user_id, kind, target_id) DO NOTHING",
            user_id,
            kind.as_str(),
            target,
            now_ms(),
        )
        .with_operation("INSERT", "favorites")
        .execute(&mut tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn unfavorite(
        &self,
        user_id: i64,
        kind: FavoriteKind,
        target: i64,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            "DELETE FROM favorites WHERE user_id = ? AND kind = ? AND target_id = ?",
            user_id,
            kind.as_str(),
            target,
        )
        .with_operation("DELETE", "favorites")
        .execute(self.db.pool())
        .await
        .map(drop)
    }

    /// Newest first; favorites whose target is gone or hidden are left out.
    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn favorites(
        &self,
        user_id: i64,
        page: PageRequest,
    ) -> Result<Page<Favorite>, sqlx::Error> {
        let total = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "n!: i64" FROM favorites f
               WHERE f.user_id = ?1
                 AND ((f.kind = 'track' AND EXISTS (
                        SELECT 1 FROM tracks t WHERE t.id = f.target_id AND t.missing_at IS NULL
                          AND EXISTS (SELECT 1 FROM library_permissions p
                                      WHERE p.library_id = t.library_id AND p.user_id = ?1)))
                   OR (f.kind = 'album' AND EXISTS (
                        SELECT 1 FROM albums al WHERE al.id = f.target_id AND al.missing_at IS NULL
                          AND EXISTS (SELECT 1 FROM library_permissions p
                                      WHERE p.library_id = al.library_id AND p.user_id = ?1)))
                   OR (f.kind = 'artist' AND EXISTS (
                        SELECT 1 FROM library_artists la
                        JOIN library_permissions p ON p.library_id = la.library_id
                        WHERE la.artist_id = f.target_id AND p.user_id = ?1)))"#,
            user_id,
        )
        .with_operation("SELECT", "favorites")
        .fetch_one(self.db.pool())
        .await?;
        let rows = sqlx::query!(
            r#"SELECT f.kind, f.target_id AS "target_id!" FROM favorites f
               WHERE f.user_id = ?1
                 AND ((f.kind = 'track' AND EXISTS (
                        SELECT 1 FROM tracks t WHERE t.id = f.target_id AND t.missing_at IS NULL
                          AND EXISTS (SELECT 1 FROM library_permissions p
                                      WHERE p.library_id = t.library_id AND p.user_id = ?1)))
                   OR (f.kind = 'album' AND EXISTS (
                        SELECT 1 FROM albums al WHERE al.id = f.target_id AND al.missing_at IS NULL
                          AND EXISTS (SELECT 1 FROM library_permissions p
                                      WHERE p.library_id = al.library_id AND p.user_id = ?1)))
                   OR (f.kind = 'artist' AND EXISTS (
                        SELECT 1 FROM library_artists la
                        JOIN library_permissions p ON p.library_id = la.library_id
                        WHERE la.artist_id = f.target_id AND p.user_id = ?1)))
               ORDER BY f.created_at DESC, f.target_id DESC LIMIT ?2 OFFSET ?3"#,
            user_id,
            page.limit,
            page.offset,
        )
        .with_operation("SELECT", "favorites")
        .fetch_all(self.db.pool())
        .await?;

        let ids = |kind: &str| -> Vec<i64> {
            rows.iter()
                .filter(|row| row.kind == kind)
                .map(|row| row.target_id)
                .collect()
        };
        let tracks: HashMap<i64, Track> = self
            .tracks_by_id(Some(user_id), &[], &ids(FavoriteKind::Track.as_str()))
            .await?
            .into_iter()
            .map(|track| (track.id.get(), track))
            .collect();
        let albums: HashMap<i64, Album> = self
            .albums_by_id(user_id, &ids(FavoriteKind::Album.as_str()))
            .await?
            .into_iter()
            .map(|album| (album.id.get(), album))
            .collect();
        let artists: HashMap<i64, Artist> = self
            .artists_by_id(user_id, &ids(FavoriteKind::Artist.as_str()))
            .await?;

        let items = rows
            .into_iter()
            .filter_map(|row| match row.kind.as_str() {
                "track" => tracks
                    .get(&row.target_id)
                    .cloned()
                    .map(|track| Favorite::Track { track }),
                "album" => albums
                    .get(&row.target_id)
                    .cloned()
                    .map(|album| Favorite::Album { album }),
                "artist" => artists
                    .get(&row.target_id)
                    .cloned()
                    .map(|artist| Favorite::Artist { artist }),
                _ => None,
            })
            .collect();
        Ok(page.page(items, total))
    }

    async fn artists_by_id(
        &self,
        user_id: i64,
        ids: &[i64],
    ) -> Result<HashMap<i64, Artist>, sqlx::Error> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let artists = sqlx::query_as!(
            Artist,
            r#"SELECT ar.id AS "id!", ar.name, ar.sort_name, ar.musicbrainz_id,
                      EXISTS (SELECT 1 FROM artist_artwork aw
                               WHERE aw.artist_id = ar.id AND aw.path IS NOT NULL)
                        AS "has_image!: bool",
                      EXISTS (SELECT 1 FROM favorites f
                               WHERE f.user_id = ?2 AND f.kind = 'artist'
                                 AND f.target_id = ar.id) AS "favorite!: bool"
               FROM json_each(?1) ids
               JOIN artists ar ON ar.id = ids.value
               WHERE EXISTS (SELECT 1 FROM library_artists la
                             JOIN library_permissions p ON p.library_id = la.library_id
                             WHERE la.artist_id = ar.id AND p.user_id = ?2)
               ORDER BY ids.key"#,
            Json(ids),
            user_id,
        )
        .with_operation("SELECT", "artists")
        .fetch_all(self.db.pool())
        .await?;
        Ok(artists
            .into_iter()
            .map(|artist| (artist.id.get(), artist))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use lofty::prelude::ItemKey;

    use super::*;
    use crate::db::Database;
    use crate::library::LibraryService;
    use crate::testing::{TempDir, put, scan, user};

    #[tokio::test]
    async fn favorites_hidden_by_a_revoked_library_leave_the_page() {
        let dir = TempDir::new();
        let db = Database::open_in_memory().await.unwrap();
        let libraries = LibraryService::new(db.clone());
        let alice = user(&db, "alice").await;
        put(
            Path::new(dir.path()),
            "a.flac",
            "silence.flac",
            &[(ItemKey::TrackTitle, "A"), (ItemKey::TrackArtist, "Ann")],
        );
        let library = libraries.create("Music", dir.path(), None).await.unwrap();
        libraries.set_access(library, &[alice]).await.unwrap();
        let stored = libraries.get(library).await.unwrap();
        scan(&db, &stored).await;

        let catalog = CatalogService::new(db.clone());
        let track: i64 = sqlx::query_scalar("SELECT id FROM tracks")
            .fetch_one(db.pool())
            .await
            .unwrap();
        let page = PageRequest {
            offset: 0,
            limit: 50,
        };
        assert!(
            catalog
                .favorite(alice, FavoriteKind::Track, track)
                .await
                .unwrap()
        );
        assert_eq!(catalog.favorites(alice, page).await.unwrap().total, 1);

        libraries.set_access(library, &[]).await.unwrap();
        let hidden = catalog.favorites(alice, page).await.unwrap();
        assert_eq!(hidden.total, 0);
        assert_eq!(hidden.items.len(), 0);
    }
}
