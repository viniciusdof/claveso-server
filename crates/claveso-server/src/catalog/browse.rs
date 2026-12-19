use super::{CatalogService, search};
use crate::analysis::measure::{gain_db, gain_from_energy};
use claveso_protocol::limits::MAX_SEARCH_CANDIDATES;
use claveso_protocol::{
    Album, AlbumDetail, AlbumRef, AlbumSort, Artist, ArtistDetail, ArtistRef, Credit, Page,
    ReplayGain, Role, SearchResults, Track,
};
use sqlx::types::Json;
use sqlx::{QueryBuilder, Sqlite};
use sqlx_otel::QueryAnnotateExt as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageRequest {
    pub offset: i64,
    pub limit: i64,
}

impl PageRequest {
    pub(crate) fn page<T>(self, items: Vec<T>, total: i64) -> Page<T> {
        Page {
            items,
            total,
            offset: self.offset,
            limit: self.limit,
        }
    }
}

/// Filters and order of an album list.
#[derive(Debug, Clone, Default)]
pub struct AlbumFilter {
    pub library_id: Option<i64>,
    pub favorite: Option<bool>,
    pub genre: Option<String>,
    pub year: Option<u16>,
    pub compilation: Option<bool>,
    pub sort: AlbumSort,
}

/// Filters of a track list.
#[derive(Debug, Clone, Default)]
pub struct TrackFilter {
    pub library_id: Option<i64>,
    pub favorite: Option<bool>,
    pub genre: Option<String>,
    pub year: Option<u16>,
    pub compilation: Option<bool>,
}

impl CatalogService {
    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn artists(
        &self,
        user_id: i64,
        library_id: Option<i64>,
        role: Option<Role>,
        favorite: Option<bool>,
        page: PageRequest,
    ) -> Result<Page<Artist>, sqlx::Error> {
        let role = role.map(Role::as_str);
        let total = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "n!: i64" FROM artists ar
               WHERE EXISTS (SELECT 1 FROM library_artists la
                             JOIN library_permissions p ON p.library_id = la.library_id
                             WHERE la.artist_id = ar.id AND p.user_id = ?1
                               AND (?2 IS NULL OR la.library_id = ?2)
                               AND (la.role = ?3
                                    OR ?3 IS NULL AND la.role IN ('artist', 'album_artist')))
                  AND (?4 IS NULL OR EXISTS (SELECT 1 FROM favorites f
                                              WHERE f.user_id = ?1 AND f.kind = 'artist'
                                                AND f.target_id = ar.id) = ?4)"#,
            user_id,
            library_id,
            role,
            favorite,
        )
        .with_operation("SELECT", "artists")
        .fetch_one(self.db.pool())
        .await?;
        let items = sqlx::query_as!(
            Artist,
            r#"SELECT ar.id AS "id!", ar.name, ar.sort_name, ar.musicbrainz_id,
                      EXISTS (SELECT 1 FROM artist_artwork aw
                               WHERE aw.artist_id = ar.id AND aw.path IS NOT NULL)
                        AS "has_image!: bool",
                      EXISTS (SELECT 1 FROM favorites f
                               WHERE f.user_id = ?1 AND f.kind = 'artist'
                                 AND f.target_id = ar.id) AS "favorite!: bool"
               FROM artists ar
               WHERE EXISTS (SELECT 1 FROM library_artists la
                             JOIN library_permissions p ON p.library_id = la.library_id
                             WHERE la.artist_id = ar.id AND p.user_id = ?1
                               AND (?2 IS NULL OR la.library_id = ?2)
                               AND (la.role = ?5
                                    OR ?5 IS NULL AND la.role IN ('artist', 'album_artist')))
                 AND (?6 IS NULL OR EXISTS (SELECT 1 FROM favorites f
                                             WHERE f.user_id = ?1 AND f.kind = 'artist'
                                               AND f.target_id = ar.id) = ?6)
               ORDER BY COALESCE(ar.sort_name, ar.name) COLLATE NOCASE, ar.id
               LIMIT ?3 OFFSET ?4"#,
            user_id,
            library_id,
            page.limit,
            page.offset,
            role,
            favorite,
        )
        .with_operation("SELECT", "artists")
        .fetch_all(self.db.pool())
        .await?;
        Ok(page.page(items, total))
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn artist(
        &self,
        user_id: i64,
        artist_id: i64,
    ) -> Result<Option<ArtistDetail>, sqlx::Error> {
        let artist = sqlx::query_as!(
            Artist,
            r#"SELECT ar.id AS "id!", ar.name, ar.sort_name, ar.musicbrainz_id,
                      EXISTS (SELECT 1 FROM artist_artwork aw
                               WHERE aw.artist_id = ar.id AND aw.path IS NOT NULL)
                        AS "has_image!: bool",
                      EXISTS (SELECT 1 FROM favorites f
                               WHERE f.user_id = ?2 AND f.kind = 'artist'
                                 AND f.target_id = ar.id) AS "favorite!: bool"
               FROM artists ar
               WHERE ar.id = ?1
                 AND EXISTS (SELECT 1 FROM library_artists la
                             JOIN library_permissions p ON p.library_id = la.library_id
                             WHERE la.artist_id = ar.id AND p.user_id = ?2)"#,
            artist_id,
            user_id,
        )
        .with_operation("SELECT", "artists")
        .fetch_optional(self.db.pool())
        .await?;
        let Some(artist) = artist else {
            return Ok(None);
        };
        let album_ids = sqlx::query_scalar!(
            r#"SELECT al.id AS "id!" FROM albums al
               WHERE al.id IN (SELECT album_id FROM album_artists WHERE artist_id = ?1
                               UNION
                               SELECT t.album_id FROM track_artists ta
                               JOIN tracks t ON t.id = ta.track_id
                               WHERE ta.artist_id = ?1 AND t.missing_at IS NULL)
               ORDER BY al.release_date DESC NULLS LAST, al.title COLLATE NOCASE"#,
            artist_id,
        )
        .with_operation("SELECT", "albums")
        .fetch_all(self.db.pool())
        .await?;
        let albums = self.albums_by_id(user_id, &album_ids).await?;
        let info = sqlx::query!(
            "SELECT bio, url FROM artist_info WHERE artist_id = ?1",
            artist_id,
        )
        .with_operation("SELECT", "artist_info")
        .fetch_optional(self.db.pool())
        .await?;
        let (bio, url) = info.map_or((None, None), |info| (info.bio, info.url));
        Ok(Some(ArtistDetail {
            artist,
            albums,
            bio,
            url,
        }))
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn albums(
        &self,
        user_id: i64,
        filter: AlbumFilter,
        page: PageRequest,
    ) -> Result<Page<Album>, sqlx::Error> {
        let mut total = QueryBuilder::new("SELECT COUNT(*) FROM albums al");
        push_album_filters(&mut total, &filter, user_id);
        let total: i64 = total
            .build_query_scalar()
            .with_operation("SELECT", "albums")
            .fetch_one(self.db.pool())
            .await?;
        let mut ids = QueryBuilder::new("SELECT al.id FROM albums al");
        push_album_filters(&mut ids, &filter, user_id);
        push_album_order(&mut ids, filter.sort);
        ids.push(" LIMIT ")
            .push_bind(page.limit)
            .push(" OFFSET ")
            .push_bind(page.offset);
        let ids: Vec<i64> = ids
            .build_query_scalar()
            .with_operation("SELECT", "albums")
            .fetch_all(self.db.pool())
            .await?;
        Ok(page.page(self.albums_by_id(user_id, &ids).await?, total))
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn tracks_list(
        &self,
        user_id: i64,
        filter: TrackFilter,
        page: PageRequest,
    ) -> Result<Page<Track>, sqlx::Error> {
        let mut total = QueryBuilder::new("SELECT COUNT(*) FROM tracks t");
        push_track_filters(&mut total, &filter, user_id);
        let total: i64 = total
            .build_query_scalar()
            .with_operation("SELECT", "tracks")
            .fetch_one(self.db.pool())
            .await?;
        let mut ids = QueryBuilder::new("SELECT t.id FROM tracks t");
        push_track_filters(&mut ids, &filter, user_id);
        ids.push(" ORDER BY t.title COLLATE NOCASE, t.id LIMIT ")
            .push_bind(page.limit)
            .push(" OFFSET ")
            .push_bind(page.offset);
        let ids: Vec<i64> = ids
            .build_query_scalar()
            .with_operation("SELECT", "tracks")
            .fetch_all(self.db.pool())
            .await?;
        Ok(page.page(self.tracks_by_id(Some(user_id), &[], &ids).await?, total))
    }

    /// Genres of the available tracks the user can access, by name.
    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn genres(&self, user_id: i64) -> Result<Vec<String>, sqlx::Error> {
        sqlx::query_scalar!(
            r#"SELECT DISTINCT g.name AS "name!" FROM genres g
               JOIN track_genres tg ON tg.genre_id = g.id
               JOIN tracks t ON t.id = tg.track_id
               WHERE t.missing_at IS NULL
                 AND EXISTS (SELECT 1 FROM library_permissions p
                             WHERE p.library_id = t.library_id AND p.user_id = ?1)
               ORDER BY g.name COLLATE NOCASE"#,
            user_id,
        )
        .with_operation("SELECT", "genres")
        .fetch_all(self.db.pool())
        .await
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn album(
        &self,
        user_id: i64,
        album_id: i64,
    ) -> Result<Option<AlbumDetail>, sqlx::Error> {
        let Some(album) = self.albums_by_id(user_id, &[album_id]).await?.pop() else {
            return Ok(None);
        };
        let track_ids = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM tracks
               WHERE album_id = ? AND missing_at IS NULL
               ORDER BY disc_number, track_number, title COLLATE NOCASE"#,
            album_id,
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(self.db.pool())
        .await?;
        let tracks = self.tracks_by_id(Some(user_id), &[], &track_ids).await?;
        let info = sqlx::query!(
            "SELECT description, url FROM album_info WHERE album_id = ?1",
            album_id,
        )
        .with_operation("SELECT", "album_info")
        .fetch_optional(self.db.pool())
        .await?;
        let (description, url) = info.map_or((None, None), |info| (info.description, info.url));
        Ok(Some(AlbumDetail {
            album,
            tracks,
            description,
            url,
        }))
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn track(
        &self,
        viewer: Option<i64>,
        track_id: i64,
    ) -> Result<Option<Track>, sqlx::Error> {
        Ok(self.tracks_by_id(viewer, &[], &[track_id]).await?.pop())
    }

    #[tracing::instrument(skip(self, granted, ids), fields(ids = ids.len()), err(level = "info"))]
    pub async fn tracks(
        &self,
        user_id: i64,
        granted: &[i64],
        ids: &[i64],
    ) -> Result<Vec<Track>, sqlx::Error> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.tracks_by_id(Some(user_id), granted, ids).await
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn search(
        &self,
        user_id: i64,
        library_id: Option<i64>,
        query: &str,
        page: PageRequest,
    ) -> Result<SearchResults, sqlx::Error> {
        let Some(expression) = search::match_expression(query) else {
            return Ok(SearchResults::default());
        };
        let artists = sqlx::query_as!(
            Artist,
            r#"SELECT ar.id AS "id!", ar.name AS "name!", ar.sort_name, ar.musicbrainz_id,
                      EXISTS (SELECT 1 FROM artist_artwork aw
                               WHERE aw.artist_id = ar.id AND aw.path IS NOT NULL)
                        AS "has_image!: bool",
                      EXISTS (SELECT 1 FROM favorites f
                               WHERE f.user_id = ?2 AND f.kind = 'artist'
                                 AND f.target_id = ar.id) AS "favorite!: bool"
               FROM (SELECT artists_fts.rowid AS id, artists_fts.rank AS rank
                     FROM artists_fts
                     WHERE artists_fts MATCH ?1
                       AND EXISTS (SELECT 1 FROM library_artists la
                                   JOIN library_permissions p ON p.library_id = la.library_id
                                   WHERE la.artist_id = artists_fts.rowid AND p.user_id = ?2
                                     AND (?3 IS NULL OR la.library_id = ?3))
                     ORDER BY artists_fts.rowid DESC LIMIT ?4) c
               JOIN artists ar ON ar.id = c.id
               ORDER BY c.rank, c.id LIMIT ?5 OFFSET ?6"#,
            expression,
            user_id,
            library_id,
            MAX_SEARCH_CANDIDATES,
            page.limit,
            page.offset,
        )
        .with_operation("SELECT", "artists_fts")
        .fetch_all(self.db.pool())
        .await?;
        let album_ids = sqlx::query_scalar!(
            r#"SELECT c.id AS "id!"
               FROM (SELECT al.id AS id, albums_fts.rank AS rank
                     FROM albums_fts JOIN albums al ON al.id = albums_fts.rowid
                     JOIN library_permissions p
                       ON p.library_id = al.library_id AND p.user_id = ?2
                     WHERE albums_fts MATCH ?1 AND al.missing_at IS NULL
                       AND (?3 IS NULL OR al.library_id = ?3)
                     ORDER BY albums_fts.rowid DESC LIMIT ?4) c
               ORDER BY c.rank, c.id LIMIT ?5 OFFSET ?6"#,
            expression,
            user_id,
            library_id,
            MAX_SEARCH_CANDIDATES,
            page.limit,
            page.offset,
        )
        .with_operation("SELECT", "albums_fts")
        .fetch_all(self.db.pool())
        .await?;
        let track_ids = sqlx::query_scalar!(
            r#"SELECT c.id AS "id!"
               FROM (SELECT t.id AS id, tracks_fts.rank AS rank
                     FROM tracks_fts JOIN tracks t ON t.id = tracks_fts.rowid
                     JOIN library_permissions p
                       ON p.library_id = t.library_id AND p.user_id = ?2
                     WHERE tracks_fts MATCH ?1 AND t.missing_at IS NULL
                       AND (?3 IS NULL OR t.library_id = ?3)
                     ORDER BY tracks_fts.rowid DESC LIMIT ?4) c
               ORDER BY c.rank, c.id LIMIT ?5 OFFSET ?6"#,
            expression,
            user_id,
            library_id,
            MAX_SEARCH_CANDIDATES,
            page.limit,
            page.offset,
        )
        .with_operation("SELECT", "tracks_fts")
        .fetch_all(self.db.pool())
        .await?;
        Ok(SearchResults {
            artists,
            albums: self.albums_by_id(user_id, &album_ids).await?,
            tracks: self.tracks_by_id(Some(user_id), &[], &track_ids).await?,
        })
    }

    /// Keeps the order of `ids`; drops what the user cannot see.
    pub(super) async fn albums_by_id(
        &self,
        user_id: i64,
        ids: &[i64],
    ) -> Result<Vec<Album>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT al.id AS "id!", al.library_id AS "library_id!", al.title AS "title!",
                      al.sort_title, al.release_date,
                      al.is_compilation AS "is_compilation!: bool",
                      (al.cover_path IS NOT NULL OR EXISTS (
                         SELECT 1 FROM album_artwork aw
                          WHERE aw.album_id = al.id AND aw.path IS NOT NULL
                      )) AS "has_cover!: bool",
                      al.musicbrainz_release_id, al.musicbrainz_release_group_id,
                      (SELECT json_group_array(json_object('id', CAST(ar.id AS TEXT), 'name', ar.name)
                                               ORDER BY aa.position)
                       FROM album_artists aa JOIN artists ar ON ar.id = aa.artist_id
                       WHERE aa.album_id = al.id) AS "artists!: Json<Vec<ArtistRef>>",
                      (SELECT COUNT(*) FROM tracks t
                       WHERE t.album_id = al.id AND t.missing_at IS NULL) AS "track_count!: i64",
                      (SELECT COALESCE(SUM(t.duration_ms), 0) FROM tracks t
                       WHERE t.album_id = al.id AND t.missing_at IS NULL) AS "duration_ms!: i64",
                      EXISTS (SELECT 1 FROM favorites f
                               WHERE f.user_id = ?2 AND f.kind = 'album'
                                 AND f.target_id = al.id) AS "favorite!: bool"
               FROM json_each(?1) ids
               JOIN albums al ON al.id = ids.value
               JOIN library_permissions p ON p.library_id = al.library_id AND p.user_id = ?2
               WHERE al.missing_at IS NULL
               ORDER BY ids.key"#,
            Json(ids),
            user_id,
        )
        .with_operation("SELECT", "albums")
        .fetch_all(self.db.pool())
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| Album {
                id: row.id.into(),
                library_id: row.library_id.into(),
                title: row.title,
                sort_title: row.sort_title,
                artists: row.artists.0,
                release_date: row.release_date,
                is_compilation: row.is_compilation,
                has_cover: row.has_cover,
                track_count: row.track_count,
                duration_ms: row.duration_ms,
                musicbrainz_release_id: row.musicbrainz_release_id,
                musicbrainz_release_group_id: row.musicbrainz_release_group_id,
                favorite: row.favorite,
            })
            .collect())
    }

    /// Keeps the order of `ids`; drops what `viewer` cannot see unless in `granted`, and nothing when `viewer` is `None`.
    #[allow(clippy::too_many_lines, reason = "one SQL statement kept in one place")]
    pub(crate) async fn tracks_by_id(
        &self,
        viewer: Option<i64>,
        granted: &[i64],
        ids: &[i64],
    ) -> Result<Vec<Track>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT t.id AS "id!", t.library_id AS "library_id!", t.title AS "title!",
                      t.album_id AS "album_id", al.title AS "album_title?",
                      (al.cover_path IS NOT NULL OR EXISTS (
                         SELECT 1 FROM album_artwork aw
                          WHERE aw.album_id = al.id AND aw.path IS NOT NULL
                      )) AS "album_has_cover!: bool",
                      t.track_number, t.track_total, t.disc_number, t.disc_total, t.disc_subtitle,
                      t.duration_ms AS "duration_ms!",
                      t.format AS "format!", t.bitrate_kbps, t.sample_rate_hz, t.bit_depth,
                      t.channels, t.isrc, t.musicbrainz_recording_id, t.musicbrainz_track_id,
                      (t.lyrics_path IS NOT NULL OR EXISTS (
                         SELECT 1 FROM remote_lyrics rl
                          WHERE rl.track_id = t.id AND rl.outcome = 'found' AND rl.body IS NOT NULL
                      )) AS "has_lyrics!: bool",
                      (SELECT json_group_array(json_object('id', CAST(ar.id AS TEXT), 'name', ar.name)
                                               ORDER BY ta.position)
                       FROM track_artists ta JOIN artists ar ON ar.id = ta.artist_id
                       WHERE ta.track_id = t.id AND ta.role = 'artist')
                        AS "artists!: Json<Vec<ArtistRef>>",
                      (SELECT json_group_array(json_object(
                                  'role', ta.role,
                                  'instrument', NULLIF(ta.instrument, ''),
                                  'artist', json_object('id', CAST(ar.id AS TEXT), 'name', ar.name))
                              ORDER BY ta.position)
                       FROM track_artists ta JOIN artists ar ON ar.id = ta.artist_id
                       WHERE ta.track_id = t.id AND ta.role != 'artist')
                        AS "credits!: Json<Vec<Credit>>",
                      (SELECT json_group_array(g.name ORDER BY g.name)
                       FROM track_genres tg JOIN genres g ON g.id = tg.genre_id
                       WHERE tg.track_id = t.id) AS "genres!: Json<Vec<String>>",
                      a.loudness_lufs, a.true_peak, t.tag_track_gain_db, t.tag_track_peak,
                      t.tag_album_gain_db, t.tag_album_peak,
                      EXISTS (SELECT 1 FROM favorites f
                               WHERE f.user_id = ?2 AND f.kind = 'track'
                                 AND f.target_id = t.id) AS "favorite!: bool",
                      (SELECT json_object(
                                  'energy', CASE WHEN COUNT(*) = COUNT(a2.track_id)
                                                 THEN SUM(t2.duration_ms * a2.energy) / SUM(t2.duration_ms)
                                            END,
                                  'peak', CASE WHEN COUNT(*) = COUNT(a2.track_id)
                                               THEN MAX(a2.true_peak)
                                          END,
                                  'tagged', json(CASE WHEN COUNT(*) = COUNT(t2.tag_album_gain_db)
                                                      THEN 'true' ELSE 'false' END))
                       FROM tracks t2
                       LEFT JOIN track_analysis a2 ON a2.track_id = t2.id AND a2.error IS NULL
                                                   AND a2.file_modified_at = t2.file_modified_at
                                                   AND a2.file_size_bytes = t2.file_size_bytes
                       WHERE t2.album_id = t.album_id AND t2.missing_at IS NULL)
                        AS "album_loudness: Json<AlbumLoudness>"
               FROM json_each(?1) ids
               JOIN tracks t ON t.id = ids.value
               LEFT JOIN albums al ON al.id = t.album_id
               LEFT JOIN track_analysis a ON a.track_id = t.id AND a.error IS NULL
                                         AND a.file_modified_at = t.file_modified_at
                                         AND a.file_size_bytes = t.file_size_bytes
               WHERE t.missing_at IS NULL
                 AND (?2 IS NULL
                      OR t.id IN (SELECT value FROM json_each(?3))
                      OR EXISTS (SELECT 1 FROM library_permissions p
                                 WHERE p.library_id = t.library_id AND p.user_id = ?2))
               ORDER BY ids.key"#,
            Json(ids),
            viewer,
            Json(granted),
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(self.db.pool())
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| Track {
                album: row
                    .album_id
                    .zip(row.album_title)
                    .map(|(id, title)| AlbumRef {
                        id: id.into(),
                        title,
                        has_cover: row.album_has_cover,
                    }),
                id: row.id.into(),
                library_id: row.library_id.into(),
                title: row.title,
                artists: row.artists.0,
                credits: row.credits.0,
                track_number: row.track_number,
                track_total: row.track_total,
                disc_number: row.disc_number,
                disc_total: row.disc_total,
                disc_subtitle: row.disc_subtitle,
                duration_ms: row.duration_ms,
                format: row.format,
                bitrate_kbps: row.bitrate_kbps,
                sample_rate_hz: row.sample_rate_hz,
                bit_depth: row.bit_depth,
                channels: row.channels,
                genres: row.genres.0,
                isrc: row.isrc,
                musicbrainz_recording_id: row.musicbrainz_recording_id,
                musicbrainz_track_id: row.musicbrainz_track_id,
                replay_gain: replay_gain(
                    &Tagged {
                        track_gain_db: row.tag_track_gain_db,
                        track_peak: row.tag_track_peak,
                        album_gain_db: row.tag_album_gain_db,
                        album_peak: row.tag_album_peak,
                    },
                    row.loudness_lufs.zip(row.true_peak),
                    row.album_loudness.map(|album| album.0),
                ),
                has_lyrics: row.has_lyrics,
                favorite: row.favorite,
            })
            .collect())
    }
}

#[derive(Debug, serde::Deserialize)]
struct AlbumLoudness {
    energy: Option<f64>,
    peak: Option<f64>,
    tagged: bool,
}

fn year_pattern(year: u16) -> String {
    format!("{year:04}*")
}

fn push_album_filters(q: &mut QueryBuilder<Sqlite>, filter: &AlbumFilter, user_id: i64) {
    q.push(
        " WHERE al.missing_at IS NULL
            AND EXISTS (SELECT 1 FROM library_permissions p
                        WHERE p.library_id = al.library_id AND p.user_id = ",
    )
    .push_bind(user_id)
    .push(")");
    if let Some(library_id) = filter.library_id {
        q.push(" AND al.library_id = ").push_bind(library_id);
    }
    if let Some(favorite) = filter.favorite {
        q.push(" AND EXISTS (SELECT 1 FROM favorites f WHERE f.user_id = ")
            .push_bind(user_id)
            .push(" AND f.kind = 'album' AND f.target_id = al.id) = ")
            .push_bind(favorite);
    }
    if let Some(compilation) = filter.compilation {
        q.push(" AND al.is_compilation = ").push_bind(compilation);
    }
    if let Some(genre) = &filter.genre {
        q.push(
            " AND EXISTS (SELECT 1 FROM track_genres tg
                          JOIN tracks t ON t.id = tg.track_id
                          JOIN genres g ON g.id = tg.genre_id
                          WHERE t.album_id = al.id AND t.missing_at IS NULL AND g.name = ",
        )
        .push_bind(genre.clone())
        .push(")");
    }
    if let Some(year) = filter.year {
        q.push(" AND al.release_date GLOB ")
            .push_bind(year_pattern(year));
    }
}

fn push_album_order(q: &mut QueryBuilder<Sqlite>, sort: AlbumSort) {
    q.push(match sort {
        AlbumSort::Title => " ORDER BY COALESCE(al.sort_title, al.title) COLLATE NOCASE, al.id",
        AlbumSort::Artist => {
            " ORDER BY (SELECT COALESCE(ar.sort_name, ar.name) COLLATE NOCASE
                       FROM album_artists aa JOIN artists ar ON ar.id = aa.artist_id
                       WHERE aa.album_id = al.id
                       ORDER BY aa.position LIMIT 1),
                      COALESCE(al.sort_title, al.title) COLLATE NOCASE, al.id"
        }
        AlbumSort::ReleaseDate => " ORDER BY al.release_date DESC, al.id DESC",
        AlbumSort::Added => " ORDER BY al.created_at DESC, al.id DESC",
        AlbumSort::Random => " ORDER BY random()",
    });
}

fn push_track_filters(q: &mut QueryBuilder<Sqlite>, filter: &TrackFilter, user_id: i64) {
    q.push(
        " WHERE t.missing_at IS NULL
            AND EXISTS (SELECT 1 FROM library_permissions p
                        WHERE p.library_id = t.library_id AND p.user_id = ",
    )
    .push_bind(user_id)
    .push(")");
    if let Some(library_id) = filter.library_id {
        q.push(" AND t.library_id = ").push_bind(library_id);
    }
    if let Some(favorite) = filter.favorite {
        q.push(" AND EXISTS (SELECT 1 FROM favorites f WHERE f.user_id = ")
            .push_bind(user_id)
            .push(" AND f.kind = 'track' AND f.target_id = t.id) = ")
            .push_bind(favorite);
    }
    if let Some(compilation) = filter.compilation {
        q.push(" AND t.is_compilation = ").push_bind(compilation);
    }
    if let Some(genre) = &filter.genre {
        q.push(
            " AND EXISTS (SELECT 1 FROM track_genres tg
                          JOIN genres g ON g.id = tg.genre_id
                          WHERE tg.track_id = t.id AND g.name = ",
        )
        .push_bind(genre.clone())
        .push(")");
    }
    if let Some(year) = filter.year {
        q.push(" AND t.release_date GLOB ")
            .push_bind(year_pattern(year));
    }
}

#[derive(Debug, Default)]
struct Tagged {
    track_gain_db: Option<f64>,
    track_peak: Option<f64>,
    album_gain_db: Option<f64>,
    album_peak: Option<f64>,
}

fn replay_gain(
    tagged: &Tagged,
    track: Option<(f64, f64)>,
    album: Option<AlbumLoudness>,
) -> Option<ReplayGain> {
    let tagged_album = album.as_ref().is_none_or(|album| album.tagged);
    let album = album.and_then(|album| Some((gain_from_energy(album.energy?)?, album.peak?)));
    let (tag_album_gain, tag_album_peak) = if tagged_album {
        (tagged.album_gain_db, tagged.album_peak)
    } else {
        (None, None)
    };
    Some(ReplayGain {
        track_gain_db: tagged
            .track_gain_db
            .or_else(|| track.map(|(lufs, _)| gain_db(lufs)))?,
        track_peak: tagged.track_peak.or(track.map(|(_, peak)| peak)),
        album_gain_db: tag_album_gain.or(album.map(|(gain, _)| gain)),
        album_peak: tag_album_peak.or(album.map(|(_, peak)| peak)),
    })
}

#[cfg(test)]
mod tests {
    use lofty::prelude::ItemKey;

    use super::*;
    use crate::db::Database;
    use crate::library::LibraryService;
    use crate::testing::{TempDir, put, scan, user};

    struct Fixture {
        catalog: CatalogService,
        db: Database,
        libraries: LibraryService,
        music: i64,
        books: i64,
        alice: i64,
        bob: i64,
        dir: TempDir,
    }

    const ALL: PageRequest = PageRequest {
        offset: 0,
        limit: 50,
    };

    fn tags<'a>(
        title: &'a str,
        artist: &'a str,
        album: &'a str,
        number: &'a str,
    ) -> Vec<(ItemKey, &'a str)> {
        vec![
            (ItemKey::TrackTitle, title),
            (ItemKey::TrackArtist, artist),
            (ItemKey::AlbumTitle, album),
            (ItemKey::TrackNumber, number),
            (ItemKey::Genre, "Rock"),
        ]
    }

    /// Alice can read "Music", Bob can read "Books".
    async fn fixture() -> Fixture {
        let dir = TempDir::new();
        let music = std::path::PathBuf::from(dir.child("music"));
        let books = std::path::PathBuf::from(dir.child("books"));
        put(
            &music,
            "ph/02.flac",
            "silence.flac",
            &tags("Creep", "Radiohead", "Pablo Honey", "2"),
        );
        put(
            &music,
            "ph/01.flac",
            "silence.flac",
            &tags("You", "Radiohead", "Pablo Honey", "1"),
        );
        put(
            &music,
            "b/halo.mp3",
            "silence.mp3",
            &tags("Halo", "Beyoncé", "I Am", "1"),
        );
        put(
            &books,
            "s/1.flac",
            "silence.flac",
            &tags("Creepy Tale", "Narrator", "Stories", "1"),
        );

        let db = Database::open_in_memory().await.unwrap();
        let alice = user(&db, "alice").await;
        let bob = user(&db, "bob").await;
        let libraries = LibraryService::new(db.clone());
        let mut ids = Vec::new();
        for (name, root, user) in [("Music", &music, alice), ("Books", &books, bob)] {
            let id = libraries
                .create(name, root.to_str().unwrap(), None)
                .await
                .unwrap();
            libraries.set_access(id, &[user]).await.unwrap();
            let library = libraries.get(id).await.unwrap();
            scan(&db, &library).await;
            ids.push(id);
        }
        let [music, books] = ids.try_into().unwrap();
        Fixture {
            catalog: CatalogService::new(db.clone()),
            db,
            libraries,
            music,
            books,
            alice,
            bob,
            dir,
        }
    }

    const NONE: [&str; 0] = [];

    fn titles(tracks: &[Track]) -> Vec<&str> {
        tracks.iter().map(|track| track.title.as_str()).collect()
    }

    #[tokio::test]
    async fn search_matches_prefixes_accents_and_columns_within_granted_libraries() {
        let f = fixture().await;
        let search = |user: i64, query: &'static str| {
            let catalog = f.catalog.clone();
            async move { catalog.search(user, None, query, ALL).await.unwrap() }
        };

        assert_eq!(titles(&search(f.alice, "creep").await.tracks), ["Creep"]);
        assert_eq!(
            titles(&search(f.bob, "creep").await.tracks),
            ["Creepy Tale"]
        );

        let beyonce = search(f.alice, "BEYONCE").await;
        assert_eq!(beyonce.artists[0].name, "Beyoncé");
        assert_eq!(titles(&beyonce.tracks), ["Halo"]);

        let pablo = search(f.alice, "radiohead pab").await;
        assert_eq!(pablo.albums.len(), 1);
        assert_eq!(pablo.albums[0].track_count, 2);
        assert_eq!(pablo.tracks.len(), 2);
        assert_eq!(search(f.bob, "radio").await.artists, Vec::<Artist>::new());
        assert_eq!(titles(&search(f.alice, r#"" * -"#).await.tracks), NONE);

        let only_books = f
            .catalog
            .search(f.alice, Some(f.books), "creep", ALL)
            .await
            .unwrap();
        assert_eq!(titles(&only_books.tracks), NONE);
    }

    #[tokio::test]
    async fn search_pages_and_ranks_a_bounded_number_of_candidates() {
        let f = fixture().await;
        let page = |offset, limit| PageRequest { offset, limit };
        let first = f
            .catalog
            .search(f.alice, None, "radiohead", page(0, 1))
            .await
            .unwrap();
        let second = f
            .catalog
            .search(f.alice, None, "radiohead", page(1, 1))
            .await
            .unwrap();
        assert_eq!((first.tracks.len(), second.tracks.len()), (1, 1));
        assert_ne!(first.tracks[0].id, second.tracks[0].id);

        sqlx::query(
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < ?2)
             INSERT INTO tracks (library_id, relative_path, title, duration_ms, format,
                                 file_size_bytes, file_modified_at, pid, created_at, updated_at)
             SELECT ?1, 'many/' || x || '.flac', 'Common ' || x, 1000, 'FLAC', 1, 0, 'c' || x, 0, 0
             FROM n",
        )
        .bind(f.music)
        .bind(MAX_SEARCH_CANDIDATES + 10)
        .execute(f.db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO tracks (library_id, relative_path, title, duration_ms, format,
                                 file_size_bytes, file_modified_at, pid, created_at, updated_at)
             VALUES (?1, 'new.flac', 'Common', 1000, 'FLAC', 1, 0, 'new', 0, 0)",
        )
        .bind(f.music)
        .execute(f.db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO tracks_fts (rowid, title, artists, album)
             SELECT id, title, '', '' FROM tracks
             WHERE relative_path LIKE 'many/%' OR relative_path = 'new.flac'",
        )
        .execute(f.db.pool())
        .await
        .unwrap();
        let common = |offset| {
            let catalog = f.catalog.clone();
            async move {
                catalog
                    .search(f.alice, None, "common", page(offset, 100))
                    .await
                    .unwrap()
                    .tracks
            }
        };
        assert_eq!(titles(&common(0).await)[0], "Common", "newest exact match");
        assert_eq!(common(MAX_SEARCH_CANDIDATES - 3).await.len(), 3);
        assert_eq!(common(MAX_SEARCH_CANDIDATES).await.len(), 0);
    }

    #[tokio::test]
    async fn lists_and_details_only_cover_granted_libraries() {
        let f = fixture().await;
        let artists = f
            .catalog
            .artists(f.alice, None, None, None, ALL)
            .await
            .unwrap();
        let names: Vec<_> = artists.items.iter().map(|a| a.name.as_str()).collect();
        assert_eq!((names, artists.total), (vec!["Beyoncé", "Radiohead"], 2));

        let second = PageRequest {
            offset: 1,
            limit: 1,
        };
        let albums = f
            .catalog
            .albums(f.alice, AlbumFilter::default(), second)
            .await
            .unwrap();
        assert_eq!((albums.total, albums.items.len()), (2, 1));
        assert_eq!(albums.items[0].title, "Pablo Honey");
        let filtered = f
            .catalog
            .albums(
                f.alice,
                AlbumFilter {
                    library_id: Some(f.books),
                    ..AlbumFilter::default()
                },
                ALL,
            )
            .await
            .unwrap();
        assert_eq!(filtered.total, 0);

        let album = f
            .catalog
            .album(f.alice, albums.items[0].id.get())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(titles(&album.tracks), ["You", "Creep"]);
        let creep = &album.tracks[1];
        assert_eq!(creep.artists[0].name, "Radiohead");
        assert_eq!(creep.genres, ["Rock"]);
        assert_eq!(creep.album.as_ref().unwrap().title, "Pablo Honey");

        let radiohead = &creep.artists[0].id;
        let detail = f
            .catalog
            .artist(f.alice, radiohead.get())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(detail.albums[0].title, "Pablo Honey");

        assert!(
            f.catalog
                .artist(f.bob, radiohead.get())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            f.catalog
                .album(f.bob, album.album.id.get())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            f.catalog
                .track(Some(f.bob), creep.id.get())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            f.catalog
                .track(Some(f.alice), creep.id.get())
                .await
                .unwrap()
                .is_some()
        );
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "test fixture describing one album"
    )]
    fn album(
        root: &std::path::Path,
        folder: &str,
        title: &str,
        artist: &str,
        year: Option<&str>,
        genre: Option<&str>,
        compilation: bool,
        track: &str,
    ) {
        let mut tags = vec![
            (ItemKey::TrackTitle, track),
            (ItemKey::TrackArtist, artist),
            (ItemKey::AlbumTitle, title),
            (ItemKey::AlbumArtist, artist),
        ];
        if let Some(year) = year {
            tags.push((ItemKey::Year, year));
        }
        if let Some(genre) = genre {
            tags.push((ItemKey::Genre, genre));
        }
        if compilation {
            tags.push((ItemKey::FlagCompilation, "1"));
        }
        put(root, &format!("{folder}/1.flac"), "silence.flac", &tags);
    }

    async fn listing_fixture() -> (CatalogService, i64) {
        let dir = TempDir::new();
        let root = std::path::PathBuf::from(dir.child("music"));
        album(
            &root,
            "a",
            "Alpha",
            "Yann",
            Some("1999"),
            Some("Jazz"),
            false,
            "a1",
        );
        album(
            &root,
            "b",
            "Beta",
            "Zoe",
            Some("2001"),
            Some("Rock"),
            false,
            "b1",
        );
        album(&root, "c", "Delta", "Xavier", None, None, false, "d1");
        album(
            &root,
            "d",
            "Gamma",
            "Xavier",
            Some("2009"),
            Some("Rock"),
            true,
            "g1",
        );
        let db = Database::open_in_memory().await.unwrap();
        let alice = user(&db, "alice").await;
        let libraries = LibraryService::new(db.clone());
        let id = libraries
            .create("Music", root.to_str().unwrap(), None)
            .await
            .unwrap();
        libraries.set_access(id, &[alice]).await.unwrap();
        let library = libraries.get(id).await.unwrap();
        scan(&db, &library).await;
        (CatalogService::new(db), alice)
    }

    fn album_titles(page: &Page<Album>) -> Vec<&str> {
        page.items
            .iter()
            .map(|album| album.title.as_str())
            .collect()
    }

    #[tokio::test]
    async fn album_lists_sort_by_every_key() {
        let (catalog, alice) = listing_fixture().await;
        let list = |sort: AlbumSort| {
            let catalog = catalog.clone();
            async move {
                catalog
                    .albums(
                        alice,
                        AlbumFilter {
                            sort,
                            ..AlbumFilter::default()
                        },
                        ALL,
                    )
                    .await
                    .unwrap()
            }
        };

        assert_eq!(
            album_titles(&list(AlbumSort::Title).await),
            ["Alpha", "Beta", "Delta", "Gamma"]
        );
        assert_eq!(
            album_titles(&list(AlbumSort::Artist).await),
            ["Delta", "Gamma", "Alpha", "Beta"]
        );
        assert_eq!(
            album_titles(&list(AlbumSort::ReleaseDate).await),
            ["Gamma", "Beta", "Alpha", "Delta"]
        );
        let random = list(AlbumSort::Random).await;
        assert_eq!((random.total, random.items.len()), (4, 4));
    }

    #[tokio::test]
    async fn album_lists_filter_and_page_by_every_key() {
        let (catalog, alice) = listing_fixture().await;
        let list = |filter: AlbumFilter, page: PageRequest| {
            let catalog = catalog.clone();
            async move { catalog.albums(alice, filter, page).await.unwrap() }
        };
        let one_page = |filter: AlbumFilter| {
            let catalog = catalog.clone();
            async move { catalog.albums(alice, filter, ALL).await.unwrap() }
        };

        assert_eq!(
            album_titles(
                &one_page(AlbumFilter {
                    genre: Some("jazz".to_owned()),
                    ..Default::default()
                })
                .await
            ),
            ["Alpha"],
            "genre match ignores case"
        );
        assert_eq!(
            album_titles(
                &one_page(AlbumFilter {
                    year: Some(2009),
                    ..Default::default()
                })
                .await
            ),
            ["Gamma"]
        );
        assert_eq!(
            album_titles(
                &one_page(AlbumFilter {
                    compilation: Some(true),
                    ..Default::default()
                })
                .await
            ),
            ["Gamma"]
        );
        assert_eq!(
            album_titles(
                &one_page(AlbumFilter {
                    compilation: Some(false),
                    ..Default::default()
                })
                .await
            ),
            ["Alpha", "Beta", "Delta"]
        );

        let second = PageRequest {
            offset: 1,
            limit: 2,
        };
        let page = list(
            AlbumFilter {
                sort: AlbumSort::ReleaseDate,
                ..Default::default()
            },
            second,
        )
        .await;
        assert_eq!(
            (page.total, album_titles(&page)),
            (4, vec!["Beta", "Alpha"])
        );
    }

    #[tokio::test]
    async fn track_lists_filter_and_page_and_genres_are_listed() {
        let (catalog, alice) = listing_fixture().await;
        let list = |filter: TrackFilter, page: PageRequest| {
            let catalog = catalog.clone();
            async move { catalog.tracks_list(alice, filter, page).await.unwrap() }
        };

        let all = list(TrackFilter::default(), ALL).await;
        assert_eq!(
            (all.total, titles(&all.items)),
            (4, vec!["a1", "b1", "d1", "g1"])
        );
        let rock = list(
            TrackFilter {
                genre: Some("Rock".to_owned()),
                ..Default::default()
            },
            ALL,
        )
        .await;
        assert_eq!((rock.total, titles(&rock.items)), (2, vec!["b1", "g1"]));
        let year = list(
            TrackFilter {
                year: Some(1999),
                ..Default::default()
            },
            ALL,
        )
        .await;
        assert_eq!(titles(&year.items), ["a1"]);
        let plain = list(
            TrackFilter {
                compilation: Some(false),
                ..Default::default()
            },
            ALL,
        )
        .await;
        assert_eq!(titles(&plain.items), ["a1", "b1", "d1"]);

        let second = PageRequest {
            offset: 1,
            limit: 2,
        };
        let page = list(TrackFilter::default(), second).await;
        assert_eq!((page.total, titles(&page.items)), (4, vec!["b1", "d1"]));

        assert_eq!(catalog.genres(alice).await.unwrap(), ["Jazz", "Rock"]);
    }

    #[tokio::test]
    async fn missing_tracks_disappear_from_lists_search_and_details() {
        let f = fixture().await;
        let halo = f
            .catalog
            .search(f.alice, None, "halo", ALL)
            .await
            .unwrap()
            .tracks;
        std::fs::remove_file(f.dir.join("music/b/halo.mp3")).unwrap();
        let library = f.libraries.get(f.music).await.unwrap();
        scan(&f.db, &library).await;

        let after = f.catalog.search(f.alice, None, "halo", ALL).await.unwrap();
        assert_eq!(titles(&after.tracks), NONE);
        assert!(
            f.catalog
                .track(Some(f.alice), halo[0].id.get())
                .await
                .unwrap()
                .is_none()
        );
        let artists = f
            .catalog
            .artists(f.alice, None, None, None, ALL)
            .await
            .unwrap();
        assert_eq!(artists.total, 1, "Beyoncé has nothing left");
        assert_eq!(
            f.catalog
                .albums(f.alice, AlbumFilter::default(), ALL)
                .await
                .unwrap()
                .total,
            1
        );
    }

    #[tokio::test]
    async fn credits_are_listed_filtered_by_role_and_searchable() {
        let dir = TempDir::new();
        let root = std::path::PathBuf::from(dir.child("music"));
        put(
            &root,
            "a/1.flac",
            "silence.flac",
            &[
                (ItemKey::TrackTitle, "Air"),
                (ItemKey::TrackArtist, "Orchestra"),
                (ItemKey::Composer, "Bach"),
                (ItemKey::Performer, "Yo-Yo Ma (cello)"),
            ],
        );
        let db = Database::open_in_memory().await.unwrap();
        let alice = user(&db, "alice").await;
        let libraries = LibraryService::new(db.clone());
        let id = libraries
            .create("Music", root.to_str().unwrap(), None)
            .await
            .unwrap();
        libraries.set_access(id, &[alice]).await.unwrap();
        let library = libraries.get(id).await.unwrap();
        scan(&db, &library).await;
        let catalog = CatalogService::new(db);
        let names = |page: Page<Artist>| page.items.into_iter().map(|a| a.name).collect::<Vec<_>>();

        assert_eq!(
            names(catalog.artists(alice, None, None, None, ALL).await.unwrap()),
            ["Orchestra"]
        );
        let composers = catalog
            .artists(alice, None, Some(Role::Composer), None, ALL)
            .await
            .unwrap();
        assert_eq!(names(composers), ["Bach"]);

        let found = catalog.search(alice, None, "bach", ALL).await.unwrap();
        assert_eq!(titles(&found.tracks), ["Air"], "composers are searchable");
        let credits: Vec<_> = found.tracks[0]
            .credits
            .iter()
            .map(|c| (c.role, c.artist.name.as_str(), c.instrument.as_deref()))
            .collect();
        assert_eq!(
            credits,
            [
                (Role::Composer, "Bach", None),
                (Role::Performer, "Yo-Yo Ma", Some("cello"))
            ]
        );
        assert_eq!(found.tracks[0].artists[0].name, "Orchestra");
        let bach = catalog
            .artist(alice, found.artists[0].id.get())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bach.artist.name, "Bach");
    }

    #[test]
    fn tagged_gains_win_and_analysis_fills_the_rest() {
        let measured = Some((-20.0, 0.5));
        let album = |tagged| {
            Some(AlbumLoudness {
                energy: Some(0.01),
                peak: Some(0.9),
                tagged,
            })
        };
        let gain = |tagged: &Tagged, track, album| {
            replay_gain(tagged, track, album).map(|gain| {
                (
                    gain.track_gain_db,
                    gain.track_peak,
                    gain.album_gain_db,
                    gain.album_peak,
                )
            })
        };
        let r128 = Tagged {
            track_gain_db: Some(-3.0),
            ..Tagged::default()
        };
        let full = Tagged {
            track_gain_db: Some(-3.0),
            track_peak: Some(0.7),
            album_gain_db: Some(-4.0),
            album_peak: Some(0.8),
        };

        assert_eq!(gain(&Tagged::default(), None, None), None);
        assert_eq!(
            gain(&Tagged::default(), measured, album(false)),
            Some((2.0, Some(0.5), Some(2.0), Some(0.9)))
        );
        assert_eq!(gain(&r128, None, None), Some((-3.0, None, None, None)));
        assert_eq!(
            gain(&r128, measured, album(false)),
            Some((-3.0, Some(0.5), Some(2.0), Some(0.9)))
        );
        assert_eq!(
            gain(&full, measured, album(true)),
            Some((-3.0, Some(0.7), Some(-4.0), Some(0.8)))
        );
        assert_eq!(
            gain(&full, measured, album(false)),
            Some((-3.0, Some(0.7), Some(2.0), Some(0.9))),
            "an album tagged on some tracks only uses the measured gain on all"
        );
    }

    #[tokio::test]
    async fn disc_subtitles_and_totals_reach_tracks() {
        let dir = TempDir::new();
        let root = std::path::PathBuf::from(dir.child("music"));
        put(
            &root,
            "a.flac",
            "silence.flac",
            &[
                (ItemKey::TrackTitle, "Totals"),
                (ItemKey::TrackNumber, "3"),
                (ItemKey::TrackTotal, "12"),
                (ItemKey::DiscNumber, "2"),
                (ItemKey::DiscTotal, "4"),
                (ItemKey::SetSubtitle, "Encore"),
            ],
        );
        let db = Database::open_in_memory().await.unwrap();
        let alice = user(&db, "alice").await;
        let libraries = LibraryService::new(db.clone());
        let id = libraries
            .create("Music", root.to_str().unwrap(), None)
            .await
            .unwrap();
        libraries.set_access(id, &[alice]).await.unwrap();
        scan(&db, &libraries.get(id).await.unwrap()).await;
        let found = CatalogService::new(db)
            .search(alice, None, "totals", ALL)
            .await
            .unwrap();
        let track = &found.tracks[0];

        assert_eq!(
            (
                track.track_number,
                track.track_total,
                track.disc_number,
                track.disc_total,
                track.disc_subtitle.as_deref()
            ),
            (Some(3), Some(12), Some(2), Some(4), Some("Encore"))
        );
    }

    #[tokio::test]
    async fn tagged_gains_reach_tracks_without_analysis() {
        let dir = TempDir::new();
        let root = std::path::PathBuf::from(dir.child("music"));
        put(
            &root,
            "a.flac",
            "silence.flac",
            &[
                (ItemKey::TrackTitle, "Tagged"),
                (ItemKey::ReplayGainTrackGain, "-6.50 dB"),
                (ItemKey::ReplayGainTrackPeak, "0.988"),
                (ItemKey::R128AlbumGain, "-1280"),
            ],
        );
        for (file, title, album_gain) in [
            ("m/1.flac", "Mixed one", "-7.00 dB"),
            ("m/2.flac", "Mixed two", ""),
        ] {
            put(
                &root,
                file,
                "silence.flac",
                &[
                    (ItemKey::TrackTitle, title),
                    (ItemKey::AlbumTitle, "Mixed"),
                    (ItemKey::AlbumArtist, "Band"),
                    (ItemKey::ReplayGainTrackGain, "-1.00 dB"),
                    (ItemKey::ReplayGainAlbumGain, album_gain),
                ],
            );
        }
        let db = Database::open_in_memory().await.unwrap();
        let alice = user(&db, "alice").await;
        let libraries = LibraryService::new(db.clone());
        let id = libraries
            .create("Music", root.to_str().unwrap(), None)
            .await
            .unwrap();
        libraries.set_access(id, &[alice]).await.unwrap();
        scan(&db, &libraries.get(id).await.unwrap()).await;
        let catalog = CatalogService::new(db);
        let found = catalog.search(alice, None, "tagged", ALL).await.unwrap();

        assert_eq!(
            found.tracks[0].replay_gain,
            Some(ReplayGain {
                track_gain_db: -6.5,
                track_peak: Some(0.988),
                album_gain_db: Some(0.0),
                album_peak: None,
            })
        );
        let mixed = catalog.search(alice, None, "mixed", ALL).await.unwrap();
        let album_gains: Vec<_> = mixed
            .tracks
            .iter()
            .map(|track| track.replay_gain.and_then(|gain| gain.album_gain_db))
            .collect();
        assert_eq!(
            album_gains,
            [None, None],
            "half-tagged album, nothing measured"
        );
    }
}
