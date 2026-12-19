mod selection;

use std::collections::HashSet;

use claveso_protocol::{AutoplaySeed, Track};
use sqlx::types::Json;
use sqlx_otel::QueryAnnotateExt as _;
use thiserror::Error;

use crate::catalog::CatalogService;
use crate::db::{Database, now_ms};
use crate::metadata::MetadataService;
use crate::metrics::Metrics;

const RELATED_LIMIT: usize = 100;
const SIMILAR_ARTISTS_LIMIT: usize = 50;
const TOP_LIMIT: usize = 50;
const SEED_GENRES_LIMIT: i64 = 10;
const ARTIST_TRACKS_LIMIT: i64 = 300;
const GENRE_TRACKS_LIMIT: i64 = 300;
const FAVORITES_LIMIT: i64 = 100;
const PLAYED_LIMIT: i64 = 100;
const PLAYED_WINDOW_MS: i64 = 365 * 24 * 60 * 60 * 1000;
const RECENT_LIMIT: i64 = 100;
const CANDIDATE_LIMIT: usize = 1_000;

#[derive(Debug, Error)]
pub enum AutoplayError {
    #[error("seed track not found")]
    UnknownTrack,

    #[error("seed artist not found")]
    UnknownArtist,

    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
}

#[derive(Clone)]
pub struct AutoplayService {
    db: Database,
    catalog: CatalogService,
    metadata: MetadataService,
    metrics: Metrics,
}

impl std::fmt::Debug for AutoplayService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AutoplayService").finish_non_exhaustive()
    }
}

struct SeedData {
    seed_track: Option<i64>,
    seed_artists: Vec<i64>,
    genres: Vec<String>,
    related: Vec<i64>,
    similar_artists: Vec<i64>,
}

impl AutoplayService {
    #[must_use]
    pub fn new(
        db: Database,
        catalog: CatalogService,
        metadata: MetadataService,
        metrics: Metrics,
    ) -> Self {
        Self {
            db,
            catalog,
            metadata,
            metrics,
        }
    }

    /// Picks up to `limit` playable tracks for `seed`, leaving out `queued` tracks.
    ///
    /// # Errors
    ///
    /// [`AutoplayError`] when the seed is missing or the database fails.
    #[tracing::instrument(name = "autoplay.select", skip_all, fields(user_id, seed = seed.kind(), limit), err(level = "info"))]
    pub async fn select(
        &self,
        user_id: i64,
        queued: &[i64],
        seed: AutoplaySeed,
        limit: usize,
    ) -> Result<Vec<Track>, AutoplayError> {
        let result = self.build(user_id, queued, seed, limit).await;
        let outcome = match &result {
            Ok(_) => "ok",
            Err(AutoplayError::UnknownTrack | AutoplayError::UnknownArtist) => "not_found",
            Err(AutoplayError::Database(_)) => "failed",
        };
        self.metrics.autoplay(seed.kind(), outcome);
        result
    }

    async fn resolve_seed(
        &self,
        user_id: i64,
        seed: AutoplaySeed,
    ) -> Result<SeedData, AutoplayError> {
        match seed {
            AutoplaySeed::Track { id } => {
                let track = self
                    .catalog
                    .tracks(user_id, &[], &[id.get()])
                    .await?
                    .pop()
                    .ok_or(AutoplayError::UnknownTrack)?;
                let artists: Vec<i64> =
                    track.artists.iter().map(|artist| artist.id.get()).collect();
                let related = self
                    .metadata
                    .similar_tracks(user_id, track.id.get(), RELATED_LIMIT)
                    .await?
                    .map_or_else(Vec::new, |found| found.ids);
                let mut similar = Vec::new();
                if let Some(primary) = artists.first().copied() {
                    similar = self
                        .metadata
                        .similar_artists(user_id, primary, SIMILAR_ARTISTS_LIMIT)
                        .await?
                        .map_or_else(Vec::new, |found| found.ids);
                }
                Ok(SeedData {
                    seed_track: Some(track.id.get()),
                    seed_artists: artists,
                    genres: track.genres,
                    related,
                    similar_artists: similar,
                })
            }
            AutoplaySeed::Artist { id } => {
                let artist_id = id.get();
                let visible: bool = sqlx::query_scalar!(
                    r#"SELECT EXISTS (SELECT 1 FROM library_artists la
                                      JOIN library_permissions p ON p.library_id = la.library_id
                                      WHERE la.artist_id = ?1 AND p.user_id = ?2)
                       AS "visible!: bool""#,
                    artist_id,
                    user_id,
                )
                .with_operation("SELECT", "library_artists")
                .fetch_one(self.db.pool())
                .await?;
                if !visible {
                    return Err(AutoplayError::UnknownArtist);
                }
                let genres: Vec<String> = sqlx::query_scalar!(
                    r#"SELECT g.name AS "name!" FROM track_genres tg
                       JOIN genres g ON g.id = tg.genre_id
                       JOIN tracks t ON t.id = tg.track_id
                       JOIN track_artists ta ON ta.track_id = t.id AND ta.role = 'artist'
                       JOIN library_permissions p ON p.library_id = t.library_id AND p.user_id = ?2
                       WHERE ta.artist_id = ?1 AND t.missing_at IS NULL
                       GROUP BY g.id, g.name ORDER BY COUNT(*) DESC, g.name LIMIT ?3"#,
                    artist_id,
                    user_id,
                    SEED_GENRES_LIMIT,
                )
                .with_operation("SELECT", "genres")
                .fetch_all(self.db.pool())
                .await?;
                let related = self
                    .metadata
                    .top_tracks(user_id, artist_id, TOP_LIMIT)
                    .await?
                    .map_or_else(Vec::new, |found| found.ids);
                let similar = self
                    .metadata
                    .similar_artists(user_id, artist_id, SIMILAR_ARTISTS_LIMIT)
                    .await?
                    .map_or_else(Vec::new, |found| found.ids);
                Ok(SeedData {
                    seed_track: None,
                    seed_artists: vec![artist_id],
                    genres,
                    related,
                    similar_artists: similar,
                })
            }
        }
    }

    async fn build(
        &self,
        user_id: i64,
        queued: &[i64],
        seed: AutoplaySeed,
        limit: usize,
    ) -> Result<Vec<Track>, AutoplayError> {
        let SeedData {
            seed_track,
            seed_artists,
            genres,
            related,
            similar_artists,
        } = self.resolve_seed(user_id, seed).await?;

        let mut artist_ids = seed_artists.clone();
        artist_ids.extend(similar_artists.iter().copied());
        artist_ids.sort_unstable();
        artist_ids.dedup();
        let mut pool = Vec::new();
        let mut pool_ids = HashSet::new();
        let mut add = |ids: Vec<i64>| {
            for id in ids {
                if pool.len() >= CANDIDATE_LIMIT {
                    break;
                }
                if pool_ids.insert(id) {
                    pool.push(id);
                }
            }
        };
        add(related.clone());
        add(self.artist_tracks(user_id, &artist_ids).await?);
        add(self.genre_tracks(user_id, &genres).await?);
        add(self.favorite_tracks(user_id).await?);
        add(self.played_tracks(user_id).await?);
        add(self.recent_tracks(user_id).await?);
        if pool.is_empty() {
            return Ok(Vec::new());
        }

        let ids = serde_json::Value::from(pool).to_string();
        let rows = sqlx::query!(
            r#"SELECT t.id AS "id!",
                      (SELECT json_group_array(ta.artist_id) FROM track_artists ta
                       WHERE ta.track_id = t.id AND ta.role = 'artist')
                        AS "artists!: Json<Vec<i64>>",
                      (SELECT json_group_array(g.name)
                       FROM track_genres tg JOIN genres g ON g.id = tg.genre_id
                       WHERE tg.track_id = t.id) AS "genres!: Json<Vec<String>>",
                      EXISTS (SELECT 1 FROM favorites f
                              WHERE f.user_id = ?2 AND f.kind = 'track' AND f.target_id = t.id)
                        AS "favorite!: bool",
                      COALESCE(h.plays, 0) AS "plays!: i64",
                      COALESCE(h.skips, 0) AS "skips!: i64",
                      h.last_played AS "last_played_ms: i64"
               FROM json_each(?1) ids
               JOIN tracks t ON t.id = ids.value
               JOIN library_permissions p ON p.library_id = t.library_id AND p.user_id = ?2
               LEFT JOIN (SELECT track_id, SUM(kind = 'play') AS plays, SUM(kind = 'skip') AS skips,
                                 MAX(CASE WHEN kind = 'play' THEN started_at END) AS last_played
                          FROM history_entries
                          WHERE user_id = ?2
                            AND track_id IN (SELECT value FROM json_each(?1))
                          GROUP BY track_id) h ON h.track_id = t.id
               WHERE t.missing_at IS NULL
               ORDER BY ids.key"#,
            ids,
            user_id,
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(self.db.pool())
        .await?;
        let candidates: Vec<selection::Candidate> = rows
            .into_iter()
            .map(|row| selection::Candidate {
                id: row.id,
                artists: row.artists.0,
                genres: row.genres.0,
                favorite: row.favorite,
                plays: row.plays,
                skips: row.skips,
                last_played_ms: row.last_played_ms,
            })
            .collect();
        let signals = selection::Signals {
            seed_track,
            seed_artists,
            genres,
            related,
            similar_artists,
            excluded: queued.to_vec(),
            now_ms: now_ms(),
        };
        let chosen = selection::select(&signals, &candidates, limit);
        if chosen.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self.catalog.tracks(user_id, &[], &chosen).await?)
    }

    async fn artist_tracks(
        &self,
        user_id: i64,
        artist_ids: &[i64],
    ) -> Result<Vec<i64>, sqlx::Error> {
        if artist_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids = serde_json::Value::from(artist_ids.to_vec()).to_string();
        sqlx::query_scalar!(
            r#"SELECT DISTINCT t.id AS "id!" FROM tracks t
               JOIN track_artists ta ON ta.track_id = t.id AND ta.role = 'artist'
               JOIN library_permissions p ON p.library_id = t.library_id AND p.user_id = ?1
               WHERE t.missing_at IS NULL
                 AND ta.artist_id IN (SELECT value FROM json_each(?2))
               ORDER BY t.id LIMIT ?3"#,
            user_id,
            ids,
            ARTIST_TRACKS_LIMIT,
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(self.db.pool())
        .await
    }

    async fn genre_tracks(&self, user_id: i64, genres: &[String]) -> Result<Vec<i64>, sqlx::Error> {
        if genres.is_empty() {
            return Ok(Vec::new());
        }
        let names = serde_json::Value::from(genres.to_vec()).to_string();
        sqlx::query_scalar!(
            r#"SELECT DISTINCT t.id AS "id!" FROM tracks t
               JOIN track_genres tg ON tg.track_id = t.id
               JOIN genres g ON g.id = tg.genre_id
               JOIN library_permissions p ON p.library_id = t.library_id AND p.user_id = ?1
               WHERE t.missing_at IS NULL AND g.name IN (SELECT value FROM json_each(?2))
               ORDER BY t.id LIMIT ?3"#,
            user_id,
            names,
            GENRE_TRACKS_LIMIT,
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(self.db.pool())
        .await
    }

    async fn favorite_tracks(&self, user_id: i64) -> Result<Vec<i64>, sqlx::Error> {
        sqlx::query_scalar!(
            r#"SELECT f.target_id AS "id!" FROM favorites f
               JOIN tracks t ON t.id = f.target_id AND t.missing_at IS NULL
               JOIN library_permissions p ON p.library_id = t.library_id AND p.user_id = ?1
               WHERE f.user_id = ?1 AND f.kind = 'track'
               ORDER BY f.created_at DESC, f.target_id DESC LIMIT ?2"#,
            user_id,
            FAVORITES_LIMIT,
        )
        .with_operation("SELECT", "favorites")
        .fetch_all(self.db.pool())
        .await
    }

    async fn played_tracks(&self, user_id: i64) -> Result<Vec<i64>, sqlx::Error> {
        let cutoff = now_ms().saturating_sub(PLAYED_WINDOW_MS);
        sqlx::query_scalar!(
            r#"SELECT h.track_id AS "id!" FROM history_entries h
               JOIN tracks t ON t.id = h.track_id AND t.missing_at IS NULL
               JOIN library_permissions p ON p.library_id = t.library_id AND p.user_id = ?1
               WHERE h.user_id = ?1 AND h.kind = 'play' AND h.track_id IS NOT NULL
                 AND h.started_at >= ?3
               GROUP BY h.track_id
               ORDER BY COUNT(*) DESC, MAX(h.started_at) DESC LIMIT ?2"#,
            user_id,
            PLAYED_LIMIT,
            cutoff,
        )
        .with_operation("SELECT", "history_entries")
        .fetch_all(self.db.pool())
        .await
    }

    async fn recent_tracks(&self, user_id: i64) -> Result<Vec<i64>, sqlx::Error> {
        sqlx::query_scalar!(
            r#"SELECT t.id AS "id!" FROM tracks t
               JOIN library_permissions p ON p.library_id = t.library_id AND p.user_id = ?1
               WHERE t.missing_at IS NULL
               ORDER BY t.created_at DESC, t.id DESC LIMIT ?2"#,
            user_id,
            RECENT_LIMIT,
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(self.db.pool())
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path;

    use claveso_protocol::Id;
    use lofty::prelude::ItemKey;

    use super::*;
    use crate::config::Config;
    use crate::db::now_ms;
    use crate::settings::Settings;
    use crate::state::AppState;
    use crate::testing::{TempDir, put, scan};

    struct Fixture {
        _dir: TempDir,
        state: AppState,
        user: i64,
        seed: i64,
        genre: i64,
        extra: i64,
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one fixture builds the music library and its relations"
    )]
    async fn fixture() -> Fixture {
        let dir = TempDir::new();
        let state = AppState::new(
            Config::default(),
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        let user = state
            .auth()
            .create_user("alice", "password", false)
            .await
            .unwrap();
        let root = dir.child("music");
        let tags = |title, artist, genre| {
            [
                (ItemKey::TrackTitle, title),
                (ItemKey::TrackArtist, artist),
                (ItemKey::Genre, genre),
            ]
        };
        for (file, title, artist, genre) in [
            ("1.flac", "Seed", "Alpha", "Rock"),
            ("2.flac", "Top Song", "Alpha", "Jazz"),
            ("3.flac", "Similar Song", "Beta", "Jazz"),
            ("4.flac", "Related Song", "Delta", "Jazz"),
            ("5.flac", "Genre Song", "Gamma", "Rock"),
            ("6.flac", "Extra Song", "Omega", "Pop"),
        ] {
            put(
                Path::new(&root),
                file,
                "silence.flac",
                &tags(title, artist, genre),
            );
        }
        let hidden_root = dir.child("hidden");
        put(
            Path::new(&hidden_root),
            "7.flac",
            "silence.flac",
            &tags("Hidden Song", "Alpha", "Rock"),
        );
        let libraries = state.libraries();
        let library = libraries.create("Music", &root, None).await.unwrap();
        libraries.set_access(library, &[user]).await.unwrap();
        let hidden = libraries
            .create("Hidden", &hidden_root, None)
            .await
            .unwrap();
        libraries.set_access(hidden, &[]).await.unwrap();
        scan(state.db(), &libraries.get(library).await.unwrap()).await;
        scan(state.db(), &libraries.get(hidden).await.unwrap()).await;
        state.connectors().set_enabled("fake", true).await.unwrap();
        let pool = state.db().pool();
        let titles = [
            "Seed",
            "Top Song",
            "Similar Song",
            "Related Song",
            "Genre Song",
            "Extra Song",
        ];
        let mut tracks = HashMap::new();
        for title in titles {
            let id: i64 = sqlx::query_scalar("SELECT id FROM tracks WHERE title = ?")
                .bind(title)
                .fetch_one(pool)
                .await
                .unwrap();
            tracks.insert(title, id);
        }
        let seed = tracks["Seed"];
        let genre = tracks["Genre Song"];
        let extra = tracks["Extra Song"];
        let alpha: i64 = sqlx::query_scalar("SELECT id FROM artists WHERE name = 'Alpha'")
            .fetch_one(pool)
            .await
            .unwrap();
        let now = now_ms();
        sqlx::query("INSERT INTO track_related VALUES (?, 'fake', ?, ?)")
            .bind(seed)
            .bind(r#"[{"key":"relatedsong","artist":"delta"}]"#)
            .bind(now)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO artist_related VALUES (?, 'similar_artists', 'fake', ?, ?)")
            .bind(alpha)
            .bind(r#"[{"key":"beta"}]"#)
            .bind(now)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO artist_related VALUES (?, 'top_tracks', 'fake', ?, ?)")
            .bind(alpha)
            .bind(r#"[{"key":"topsong","artist":"alpha"}]"#)
            .bind(now)
            .execute(pool)
            .await
            .unwrap();
        Fixture {
            _dir: dir,
            state,
            user,
            seed,
            genre,
            extra,
        }
    }

    fn titles(tracks: &[Track]) -> Vec<&str> {
        tracks.iter().map(|track| track.title.as_str()).collect()
    }

    #[tokio::test]
    async fn a_track_seed_prefers_related_artist_and_genre_matches() {
        let f = fixture().await;
        let selected = f
            .state
            .autoplay()
            .select(
                f.user,
                &[f.genre],
                AutoplaySeed::Track {
                    id: Id::from(f.seed),
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(
            titles(&selected),
            ["Related Song", "Similar Song", "Top Song", "Extra Song"]
        );
        assert!(!selected.iter().any(|track| track.id == Id::from(f.seed)));
        assert!(!selected.iter().any(|track| track.title == "Hidden Song"));
    }

    #[tokio::test]
    async fn an_artist_seed_uses_top_tracks_and_similar_artists() {
        let f = fixture().await;
        let alpha: i64 = sqlx::query_scalar("SELECT id FROM artists WHERE name = 'Alpha'")
            .fetch_one(f.state.db().pool())
            .await
            .unwrap();
        let selected = f
            .state
            .autoplay()
            .select(
                f.user,
                &[],
                AutoplaySeed::Artist {
                    id: Id::from(alpha),
                },
                3,
            )
            .await
            .unwrap();
        assert_eq!(titles(&selected), ["Top Song", "Similar Song", "Seed"]);
    }

    #[tokio::test]
    async fn history_and_favorites_feed_the_selection() {
        let f = fixture().await;
        let pool = f.state.db().pool();
        let now = now_ms();
        sqlx::query("INSERT INTO favorites (user_id, kind, target_id, created_at) VALUES (?, 'track', ?, ?)")
            .bind(f.user)
            .bind(f.extra)
            .bind(now)
            .execute(pool)
            .await
            .unwrap();
        for i in 0..10 {
            sqlx::query(
                "INSERT INTO history_entries
                   (id, client_id, user_id, track_id, kind, started_at, listened_ms, created_at)
                 VALUES (?, randomblob(16), ?, ?, 'play', ?, 1000, ?)",
            )
            .bind(now + i + 1)
            .bind(f.user)
            .bind(f.extra)
            .bind(now - 10 * 86_400_000)
            .bind(now)
            .execute(pool)
            .await
            .unwrap();
        }
        let selected = f
            .state
            .autoplay()
            .select(
                f.user,
                &[],
                AutoplaySeed::Track {
                    id: Id::from(f.seed),
                },
                10,
            )
            .await
            .unwrap();
        let listing = titles(&selected);
        let extra = listing
            .iter()
            .position(|title| *title == "Extra Song")
            .unwrap();
        let genre = listing
            .iter()
            .position(|title| *title == "Genre Song")
            .unwrap();
        assert!(extra < genre, "{listing:?}");
        assert_eq!(selected.len(), 5);
    }

    #[tokio::test]
    async fn the_played_pool_uses_only_the_last_year() {
        let f = fixture().await;
        let pool = f.state.db().pool();
        let now = now_ms();
        let year = 365 * 24 * 60 * 60 * 1000_i64;
        for (track, started_at) in [(f.extra, now - year - 1), (f.genre, now - 1)] {
            sqlx::query(
                "INSERT INTO history_entries
                   (id, client_id, user_id, track_id, kind, started_at, listened_ms, created_at)
                 VALUES (?, randomblob(16), ?, ?, 'play', ?, 1000, ?)",
            )
            .bind(started_at)
            .bind(f.user)
            .bind(track)
            .bind(started_at)
            .bind(now)
            .execute(pool)
            .await
            .unwrap();
        }
        assert_eq!(
            f.state.autoplay().played_tracks(f.user).await.unwrap(),
            vec![f.genre]
        );
    }

    #[tokio::test]
    async fn an_unknown_seed_is_not_found() {
        let f = fixture().await;
        assert!(matches!(
            f.state
                .autoplay()
                .select(
                    f.user,
                    &[],
                    AutoplaySeed::Track {
                        id: Id::from(999_999)
                    },
                    5
                )
                .await,
            Err(AutoplayError::UnknownTrack)
        ));
        assert!(matches!(
            f.state
                .autoplay()
                .select(
                    f.user,
                    &[],
                    AutoplaySeed::Artist {
                        id: Id::from(999_999)
                    },
                    5
                )
                .await,
            Err(AutoplayError::UnknownArtist)
        ));
    }
}
