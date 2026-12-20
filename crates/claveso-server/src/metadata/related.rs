use std::collections::HashMap;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use claveso_connector::{ArtistLookup, Capability, Outcome, TrackRef};
use claveso_connectors::fold;
use serde::{Deserialize, Serialize};
use sqlx::types::Json;
use sqlx_otel::QueryAnnotateExt as _;

use super::{BATCH, MetadataService, QUERY_ISRCS, TTL_MS, advance};
use crate::catalog::VARIOUS_ARTISTS_MBID;
use crate::catalog::matching::title_key;
use crate::connectors::{ConnectorsError, Lookup, TrackSeed, lookup_all, outcome_label};
use crate::db::now_ms;

const MAX_TRACK_LOOKUPS: usize = 64;
const FAILURE_COOLDOWN_MS: i64 = 60 * 1000;
const RANK_OFFSET: f64 = 60.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelatedIds {
    pub ids: Vec<i64>,
    pub sources: Vec<String>,
    pub pending: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    SimilarArtists,
    TopTracks,
}

impl Kind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::SimilarArtists => "similar_artists",
            Self::TopTracks => "top_tracks",
        }
    }
}

#[derive(Deserialize)]
struct Due {
    source: String,
    kind: Kind,
}

struct DueArtist {
    id: i64,
    name: String,
    musicbrainz_id: Option<String>,
    isrcs: Json<Vec<String>>,
    due: Json<Vec<Due>>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Item {
    key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mbid: Option<String>,
}

#[derive(Serialize)]
struct Candidate {
    source: i64,
    rank: i64,
    #[serde(flatten)]
    item: Item,
}

#[derive(Debug, Clone, Copy)]
struct Match {
    source: i64,
    rank: i64,
    id: i64,
}

struct Cached {
    connector_id: String,
    items: Json<Vec<Item>>,
    fetched_at: i64,
}
fn merge(matches: &[Match]) -> Vec<i64> {
    let mut scores: HashMap<i64, f64> = HashMap::new();
    let mut order = Vec::new();
    let mut counted = std::collections::HashSet::new();
    let mut previous = None;
    for found in matches {
        let place = (found.source, found.rank);
        if previous == Some(place) {
            continue;
        }
        previous = Some(place);
        if !counted.insert((found.source, found.id)) {
            continue;
        }
        let rank = f64::from(i32::try_from(found.rank).unwrap_or(i32::MAX));
        let score = scores.entry(found.id).or_insert_with(|| {
            order.push(found.id);
            0.0
        });
        *score += 1.0 / (RANK_OFFSET + rank);
    }
    order.sort_by(|left, right| scores[right].total_cmp(&scores[left]));
    order
}

impl MetadataService {
    pub(super) async fn related_to_artists(&self) -> bool {
        let sources = self.0.connectors.metadata_sources(Capability::Similarity);
        if sources.is_empty() {
            return false;
        }
        let rows = match self.artists_due(&sources).await {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(error = %err, "cannot list artists without related items");
                return false;
            }
        };
        let full = advance(
            &self.0.related_cursor,
            rows.len(),
            rows.last().map(|row| row.id),
        );
        lookup_all(rows, |row| self.related_to_artist(row)).await && full
    }

    async fn artists_due(&self, sources: &[String]) -> Result<Vec<DueArtist>, sqlx::Error> {
        let cutoff = now_ms().saturating_sub(TTL_MS);
        let cursor = self.0.related_cursor.load(Ordering::Relaxed);
        sqlx::query_as!(
            DueArtist,
            r#"SELECT id AS "id!", name AS "name!", musicbrainz_id,
                      isrcs AS "isrcs!: Json<Vec<String>>", due AS "due!: Json<Vec<Due>>"
               FROM (SELECT ar.id, ar.name, ar.musicbrainz_id,
                            (SELECT json_group_array(isrc)
                             FROM (SELECT DISTINCT t.isrc FROM track_artists ta
                                   JOIN tracks t ON t.id = ta.track_id
                                   WHERE ta.artist_id = ar.id AND ta.role = 'artist'
                                     AND t.isrc IS NOT NULL AND t.missing_at IS NULL
                                   LIMIT ?5)) AS isrcs,
                            (SELECT json_group_array(json_object('source', s.value, 'kind', k.value))
                             FROM json_each(?6) s
                             JOIN json_each('["similar_artists","top_tracks"]') k
                             WHERE NOT EXISTS (SELECT 1 FROM artist_related r
                                               WHERE r.artist_id = ar.id AND r.kind = k.value
                                                 AND r.connector_id = s.value
                                                 AND r.fetched_at >= ?2)) AS due
                     FROM artists ar
                     WHERE ar.id > ?1 AND ar.musicbrainz_id IS NOT ?4
                       AND EXISTS (SELECT 1 FROM library_artists la WHERE la.artist_id = ar.id
                                     AND la.role IN ('artist', 'album_artist')))
               WHERE due <> '[]'
               ORDER BY id LIMIT ?3"#,
            cursor,
            cutoff,
            BATCH,
            VARIOUS_ARTISTS_MBID,
            QUERY_ISRCS,
            Json(sources),
        )
        .with_operation("SELECT", "artists")
        .fetch_all(self.0.db.pool())
        .await
    }

    async fn related_to_artist(&self, row: DueArtist) -> Lookup {
        let (mut answered, mut throttled, mut failed) = (false, false, false);
        for Due { source, kind } in &row.due.0 {
            let artist = ArtistLookup {
                name: row.name.clone(),
                musicbrainz_id: row.musicbrainz_id.clone(),
                isrcs: row.isrcs.0.clone(),
            };
            let connectors = &self.0.connectors;
            let outcome = match kind {
                Kind::SimilarArtists => {
                    let similar = connectors.similar_artists(source, artist).await;
                    self.items(kind.as_str(), source, similar, |artist| Item {
                        key: fold(&artist.name),
                        artist: None,
                        mbid: artist.musicbrainz_id,
                    })
                }
                Kind::TopTracks => {
                    let seed = TrackSeed::Artist(artist);
                    let top = connectors.related_tracks(source, seed).await;
                    self.items(kind.as_str(), source, top, track_item)
                }
            };
            match outcome {
                Ok(items) => {
                    answered = true;
                    if let Err(err) = self
                        .store_artist_related(row.id, *kind, source, items)
                        .await
                    {
                        tracing::warn!(error = %err, artist_id = row.id, "cannot store related items");
                    }
                }
                Err(Lookup::Throttled) => throttled = true,
                Err(_) => failed = true,
            }
        }
        Lookup::of(throttled && !answered, failed && !answered)
    }
    fn items<T>(
        &self,
        kind: &'static str,
        source: &str,
        outcome: Result<Outcome<Vec<T>>, ConnectorsError>,
        item: impl Fn(T) -> Item,
    ) -> Result<Vec<Item>, Lookup> {
        let label = outcome.as_ref().map_or("failed", outcome_label);
        self.0.metrics.metadata_lookup(kind, source, label);
        match outcome {
            Ok(Outcome::Found(found)) => Ok(found
                .into_iter()
                .map(item)
                .filter(|item| !item.key.is_empty())
                .collect()),
            Ok(Outcome::NotFound) => Ok(Vec::new()),
            Ok(Outcome::RetryLater { .. } | Outcome::Unauthorized) => Err(Lookup::Throttled),
            Ok(Outcome::Failed { .. }) | Err(_) => Err(Lookup::Failed),
        }
    }

    async fn store_artist_related(
        &self,
        artist_id: i64,
        kind: Kind,
        source: &str,
        items: Vec<Item>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            "INSERT INTO artist_related (artist_id, kind, connector_id, items, fetched_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (artist_id, kind, connector_id) DO UPDATE SET
               items = excluded.items, fetched_at = excluded.fetched_at",
            artist_id,
            kind.as_str(),
            source,
            Json(items),
            now_ms(),
        )
        .with_operation("UPSERT", "artist_related")
        .execute(self.0.db.pool())
        .await?;
        Ok(())
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn forget_related_misses(&self, connector_id: &str) -> Result<(), sqlx::Error> {
        sqlx::query!(
            "DELETE FROM artist_related WHERE connector_id = ?1 AND items = '[]'",
            connector_id,
        )
        .with_operation("DELETE", "artist_related")
        .execute(self.0.db.pool())
        .await?;
        Ok(())
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn similar_artists(
        &self,
        user_id: i64,
        artist_id: i64,
        limit: usize,
    ) -> Result<Option<RelatedIds>, sqlx::Error> {
        if !self.artist_visible(user_id, artist_id).await? {
            return Ok(None);
        }
        let cached = self.artist_cache(artist_id, Kind::SimilarArtists).await?;
        let (sources, pending, candidates) = self.candidates(cached);
        let matches = sqlx::query_as!(
            Match,
            r#"WITH found AS (
                 SELECT c.value ->> 'source' AS source, c.value ->> 'rank' AS rank, ar.id,
                        0 AS by_name
                 FROM json_each(?1) c
                 CROSS JOIN artists ar ON ar.musicbrainz_id = c.value ->> 'mbid'
                 UNION ALL
                 SELECT c.value ->> 'source', c.value ->> 'rank', ar.id, 1
                 FROM json_each(?1) c
                 CROSS JOIN artists ar ON ar.match_key = c.value ->> 'key'
               )
               SELECT source AS "source!: i64", rank AS "rank!: i64", id AS "id!: i64"
               FROM found
               WHERE id <> ?3
                 AND EXISTS (SELECT 1 FROM library_artists la
                             JOIN library_permissions p ON p.library_id = la.library_id
                             WHERE la.artist_id = found.id AND p.user_id = ?2
                               AND la.role IN ('artist', 'album_artist'))
               ORDER BY source, rank, by_name, id"#,
            Json(&candidates),
            user_id,
            artist_id,
        )
        .with_operation("SELECT", "artists")
        .fetch_all(self.0.db.pool())
        .await?;
        Ok(Some(related(&matches, &sources, pending, limit)))
    }
    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn top_tracks(
        &self,
        user_id: i64,
        artist_id: i64,
        limit: usize,
    ) -> Result<Option<RelatedIds>, sqlx::Error> {
        if !self.artist_visible(user_id, artist_id).await? {
            return Ok(None);
        }
        let cached = self.artist_cache(artist_id, Kind::TopTracks).await?;
        let (sources, pending, candidates) = self.candidates(cached);
        let matches = self.match_tracks(user_id, None, &candidates).await?;
        Ok(Some(related(&matches, &sources, pending, limit)))
    }
    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn similar_tracks(
        &self,
        user_id: i64,
        track_id: i64,
        limit: usize,
    ) -> Result<Option<RelatedIds>, sqlx::Error> {
        let seed = sqlx::query!(
            r#"SELECT t.title, t.duration_ms, t.musicbrainz_recording_id, t.isrc,
                      (SELECT ar.name FROM track_artists ta
                         JOIN artists ar ON ar.id = ta.artist_id
                        WHERE ta.track_id = t.id AND ta.role = 'artist'
                        ORDER BY ta.position LIMIT 1) AS "artist?"
               FROM tracks t
               JOIN library_permissions p ON p.library_id = t.library_id AND p.user_id = ?2
               WHERE t.id = ?1 AND t.missing_at IS NULL"#,
            track_id,
            user_id,
        )
        .with_operation("SELECT", "tracks")
        .fetch_optional(self.0.db.pool())
        .await?;
        let Some(seed) = seed else {
            return Ok(None);
        };
        let cached = sqlx::query_as!(
            Cached,
            r#"SELECT connector_id, items AS "items!: Json<Vec<Item>>", fetched_at
               FROM track_related WHERE track_id = ?1 ORDER BY connector_id"#,
            track_id,
        )
        .with_operation("SELECT", "track_related")
        .fetch_all(self.0.db.pool())
        .await?;
        let with_artist = seed.artist.is_some();
        if let Some(artist) = seed.artist {
            let track = TrackRef {
                title: seed.title,
                artist,
                album: None,
                duration_ms: seed.duration_ms,
                musicbrainz_recording_id: seed.musicbrainz_recording_id,
                isrc: seed.isrc,
                track_number: None,
            };
            self.refresh_track(track_id, &track, &cached);
        }
        let (sources, pending, candidates) = self.candidates(cached);
        let pending = pending && with_artist;
        let matches = self
            .match_tracks(user_id, Some(track_id), &candidates)
            .await?;
        Ok(Some(related(&matches, &sources, pending, limit)))
    }

    fn refresh_track(&self, track_id: i64, track: &TrackRef, cached: &[Cached]) {
        let cutoff = now_ms().saturating_sub(TTL_MS);
        let mut due = self.similarity_sources();
        due.retain(|source| {
            !cached
                .iter()
                .any(|row| row.connector_id == *source && row.fetched_at >= cutoff)
        });
        if due.is_empty() {
            return;
        }
        {
            let failures = &self.0.track_failures;
            let mut failures = failures.lock().unwrap_or_else(PoisonError::into_inner);
            let now = now_ms();
            failures.retain(|_, until| *until > now);
            if failures.contains_key(&track_id) {
                return;
            }
        }
        {
            let lookups = &self.0.track_lookups;
            let mut lookups = lookups.lock().unwrap_or_else(PoisonError::into_inner);
            if lookups.len() >= MAX_TRACK_LOOKUPS || !lookups.insert(track_id) {
                return;
            }
        }
        let service = self.clone();
        let track = track.clone();
        self.0.tasks.spawn(async move {
            let lookup = service.look_up_track(track_id, &track, &due);
            let completed = service.0.cancel.run_until_cancelled(lookup).await;
            if completed == Some(false) {
                let until = now_ms().saturating_add(FAILURE_COOLDOWN_MS);
                service
                    .0
                    .track_failures
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(track_id, until);
            }
            let lookups = &service.0.track_lookups;
            lookups
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&track_id);
        });
    }

    #[tracing::instrument(name = "metadata.similar_tracks", skip(self, track, sources))]
    async fn look_up_track(&self, track_id: i64, track: &TrackRef, sources: &[String]) -> bool {
        let mut complete = true;
        for source in sources {
            let seed = TrackSeed::Track(track.clone());
            let similar = self.0.connectors.related_tracks(source, seed).await;
            let Ok(items) = self.items("similar_tracks", source, similar, track_item) else {
                complete = false;
                continue;
            };
            let stored = sqlx::query!(
                "INSERT INTO track_related (track_id, connector_id, items, fetched_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (track_id, connector_id) DO UPDATE SET
                   items = excluded.items, fetched_at = excluded.fetched_at",
                track_id,
                source,
                Json(items),
                now_ms(),
            )
            .with_operation("UPSERT", "track_related")
            .execute(self.0.db.pool())
            .await;
            if let Err(err) = stored {
                complete = false;
                tracing::warn!(error = %err, track_id, "cannot store similar tracks");
            }
        }
        complete
    }

    fn similarity_sources(&self) -> Vec<String> {
        if self.0.connectors.outbound() {
            self.0.connectors.metadata_sources(Capability::Similarity)
        } else {
            Vec::new()
        }
    }

    async fn artist_visible(&self, user_id: i64, artist_id: i64) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM library_artists la
                              JOIN library_permissions p ON p.library_id = la.library_id
                              WHERE la.artist_id = ?1 AND p.user_id = ?2) AS "visible!: bool""#,
            artist_id,
            user_id,
        )
        .with_operation("SELECT", "library_artists")
        .fetch_one(self.0.db.pool())
        .await
    }

    async fn artist_cache(&self, artist_id: i64, kind: Kind) -> Result<Vec<Cached>, sqlx::Error> {
        sqlx::query_as!(
            Cached,
            r#"SELECT connector_id, items AS "items!: Json<Vec<Item>>", fetched_at
               FROM artist_related WHERE artist_id = ?1 AND kind = ?2 ORDER BY connector_id"#,
            artist_id,
            kind.as_str(),
        )
        .with_operation("SELECT", "artist_related")
        .fetch_all(self.0.db.pool())
        .await
    }
    fn candidates(&self, mut cached: Vec<Cached>) -> (Vec<String>, bool, Vec<Candidate>) {
        let configured = self.0.connectors.metadata_sources(Capability::Similarity);
        cached.retain(|row| configured.contains(&row.connector_id));
        let enabled = self.similarity_sources();
        let pending = enabled
            .iter()
            .any(|source| !cached.iter().any(|row| row.connector_id == *source));
        cached.sort_by_key(|row| {
            let position = enabled.iter().position(|id| *id == row.connector_id);
            position.unwrap_or(usize::MAX)
        });
        let mut sources = Vec::new();
        let mut candidates = Vec::new();
        for (source, row) in (0..).zip(cached) {
            sources.push(row.connector_id);
            candidates.extend((0..).zip(row.items.0).map(|(rank, item)| Candidate {
                source,
                rank,
                item,
            }));
        }
        (sources, pending, candidates)
    }

    async fn match_tracks(
        &self,
        user_id: i64,
        seed: Option<i64>,
        candidates: &[Candidate],
    ) -> Result<Vec<Match>, sqlx::Error> {
        sqlx::query_as!(
            Match,
            r#"WITH found AS (
                 SELECT c.value ->> 'source' AS source, c.value ->> 'rank' AS rank, t.id,
                        t.library_id, t.missing_at, t.is_compilation, 0 AS by_name
                 FROM json_each(?1) c
                 CROSS JOIN tracks t ON t.musicbrainz_recording_id = c.value ->> 'mbid'
                 UNION ALL
                 SELECT c.value ->> 'source', c.value ->> 'rank', t.id,
                        t.library_id, t.missing_at, t.is_compilation, 1
                 FROM json_each(?1) c
                 CROSS JOIN tracks t ON t.match_key = c.value ->> 'key'
                 WHERE EXISTS (SELECT 1 FROM track_artists ta
                               JOIN artists ar ON ar.id = ta.artist_id
                               WHERE ta.track_id = t.id AND ta.role = 'artist'
                                 AND ar.match_key = c.value ->> 'artist')
               )
               SELECT source AS "source!: i64", rank AS "rank!: i64", id AS "id!: i64"
               FROM found
               WHERE missing_at IS NULL AND id IS NOT ?3
                 AND EXISTS (SELECT 1 FROM library_permissions p
                             WHERE p.library_id = found.library_id AND p.user_id = ?2)
               ORDER BY source, rank, by_name, is_compilation, id"#,
            Json(candidates),
            user_id,
            seed,
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(self.0.db.pool())
        .await
    }
}

fn track_item(track: claveso_connector::RelatedTrack) -> Item {
    Item {
        key: title_key(&track.title),
        artist: Some(fold(&track.artist)),
        mbid: track.musicbrainz_recording_id,
    }
}

fn related(matches: &[Match], sources: &[String], pending: bool, limit: usize) -> RelatedIds {
    let mut ids = merge(matches);
    ids.truncate(limit);
    let contributed = (0..).zip(sources).filter(|(index, _)| {
        matches
            .iter()
            .any(|found| found.source == *index && ids.contains(&found.id))
    });
    RelatedIds {
        sources: contributed.map(|(_, source)| source.clone()).collect(),
        ids,
        pending,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt as _;
    use lofty::prelude::ItemKey;
    use tower::ServiceExt as _;

    use super::super::tests::{Fixture, fixture};
    use super::*;
    use crate::testing::{TempDir, put, scan};

    fn found(source: i64, rank: i64, id: i64) -> Match {
        Match { source, rank, id }
    }

    #[test]
    fn items_several_sources_agree_on_come_first() {
        let matches = [
            found(0, 0, 10),
            found(0, 1, 20),
            found(0, 2, 30),
            found(1, 0, 40),
            found(1, 1, 30),
        ];
        assert_eq!(merge(&matches), [30, 10, 40, 20]);
    }

    #[test]
    fn one_remote_item_gives_one_copy_and_one_source_one_vote() {
        let matches = [
            found(0, 0, 10),
            found(0, 0, 11),
            found(0, 1, 20),
            found(0, 2, 10),
            found(0, 3, 10),
        ];
        assert_eq!(merge(&matches), [10, 20]);
        assert_eq!(merge(&[]), Vec::<i64>::new());
    }

    async fn set_similarity(fixture: &Fixture, outcome: &str) {
        let mut config = serde_json::Map::new();
        config.insert("similarity".to_owned(), serde_json::json!(outcome));
        fixture
            .state
            .connectors()
            .set_server_config("fake", &config)
            .await
            .unwrap();
    }

    struct Catalog {
        fixture: Fixture,
        seed: i64,
        other: i64,
        owned: [i64; 2],
        _dir: TempDir,
    }

    async fn catalog() -> Catalog {
        let (fixture, dir) = fixture("not_found").await;
        let root = dir.child("music");
        for (file, title) in [
            ("d.flac", "Deja Vu"),
            ("s.flac", "Second (Remastered 2011)"),
        ] {
            let tags = [
                (ItemKey::TrackTitle, title),
                (ItemKey::TrackArtist, "Other Artist"),
                (ItemKey::AlbumTitle, "Others"),
            ];
            put(Path::new(&root), file, "silence.flac", &tags);
        }
        let tags = [
            (ItemKey::TrackTitle, "Second"),
            (ItemKey::TrackArtist, "Homonym"),
            (ItemKey::AlbumTitle, "Elsewhere"),
        ];
        put(Path::new(&root), "x.flac", "silence.flac", &tags);
        let pool = fixture.state.db().pool();
        let library: i64 = sqlx::query_scalar("SELECT id FROM libraries")
            .fetch_one(pool)
            .await
            .unwrap();
        let libraries = fixture.state.libraries();
        scan(fixture.state.db(), &libraries.get(library).await.unwrap()).await;
        let id = async |sql: &'static str| {
            sqlx::query_scalar::<_, i64>(sql)
                .fetch_one(pool)
                .await
                .unwrap()
        };
        let seed = id("SELECT id FROM tracks WHERE title = 'Song'").await;
        let other = id("SELECT id FROM artists WHERE name = 'Other Artist'").await;
        let owned = [
            id("SELECT id FROM tracks WHERE relative_path = 'd.flac'").await,
            id("SELECT id FROM tracks WHERE relative_path = 's.flac'").await,
        ];
        set_similarity(&fixture, "found").await;
        Catalog {
            fixture,
            seed,
            other,
            owned,
            _dir: dir,
        }
    }

    #[tokio::test]
    async fn the_pass_relates_artists_to_what_is_in_the_library() {
        let catalog = catalog().await;
        let Fixture {
            state,
            user,
            artist,
            ..
        } = &catalog.fixture;
        let metadata = state.metadata();
        let before = metadata.similar_artists(*user, *artist, 50).await.unwrap();
        assert!(before.unwrap().pending);

        metadata.run_once().await;
        let similar = metadata.similar_artists(*user, *artist, 50).await.unwrap();
        let expected = RelatedIds {
            ids: vec![catalog.other],
            sources: vec!["fake".to_owned()],
            pending: false,
        };
        assert_eq!(similar, Some(expected));
        let itself = metadata.similar_artists(*user, catalog.other, 50).await;
        assert_eq!(itself.unwrap().unwrap().ids, Vec::<i64>::new());

        let top = metadata.top_tracks(*user, *artist, 50).await.unwrap();
        assert_eq!(top.unwrap().ids, catalog.owned);
        let top = metadata.top_tracks(*user, *artist, 1).await.unwrap();
        assert_eq!(top.unwrap().ids, catalog.owned[..1]);

        let stranger = state
            .auth()
            .create_user("bob", "password1", false)
            .await
            .unwrap();
        let hidden = metadata.similar_artists(stranger, *artist, 50).await;
        assert_eq!(hidden.unwrap(), None);
        let hidden = metadata.similar_tracks(stranger, catalog.seed, 50).await;
        assert_eq!(hidden.unwrap(), None);
        assert!(metadata.0.track_lookups.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn only_permitted_libraries_supply_matches() {
        let catalog = catalog().await;
        let Fixture {
            state,
            user,
            artist,
            ..
        } = &catalog.fixture;
        state.metadata().run_once().await;
        let pool = state.db().pool();
        for sql in [
            "INSERT INTO libraries (id, name, root_path, created_at, updated_at)
             VALUES (7, 'Private', '/private', 0, 0)",
            "UPDATE tracks SET library_id = 7 WHERE relative_path = 'd.flac'",
            "UPDATE library_artists SET library_id = 7
             WHERE artist_id = (SELECT id FROM artists WHERE name = 'Other Artist')",
        ] {
            sqlx::query(sql).execute(pool).await.unwrap();
        }
        let metadata = state.metadata();
        let top = metadata.top_tracks(*user, *artist, 50).await.unwrap();
        assert_eq!(top.unwrap().ids, catalog.owned[1..]);
        let similar = metadata.similar_artists(*user, *artist, 50).await.unwrap();
        assert_eq!(similar.unwrap().ids, Vec::<i64>::new());
    }

    #[tokio::test]
    async fn a_throttled_source_keeps_its_old_answer_and_stays_due() {
        let catalog = catalog().await;
        let Fixture {
            state,
            user,
            artist,
            ..
        } = &catalog.fixture;
        let metadata = state.metadata();
        metadata.run_once().await;
        let pool = state.db().pool();
        sqlx::query("UPDATE artist_related SET fetched_at = 1")
            .execute(pool)
            .await
            .unwrap();
        set_similarity(&catalog.fixture, "retry").await;
        metadata.run_once().await;
        let stale: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM artist_related WHERE fetched_at = 1")
                .fetch_one(pool)
                .await
                .unwrap();
        assert!(stale > 0);
        let top = metadata.top_tracks(*user, *artist, 50).await.unwrap();
        assert_eq!(top.unwrap().ids, catalog.owned);

        set_similarity(&catalog.fixture, "not_found").await;
        metadata.run_once().await;
        let top = metadata.top_tracks(*user, *artist, 50).await.unwrap();
        let top = top.unwrap();
        assert_eq!((top.ids.len(), top.pending), (0, false), "a cached miss");

        set_similarity(&catalog.fixture, "found").await;
        metadata.forget_related_misses("fake").await.unwrap();
        metadata.run_once().await;
        let top = metadata.top_tracks(*user, *artist, 50).await.unwrap();
        assert_eq!(top.unwrap().ids, catalog.owned, "asked again");
    }

    #[tokio::test]
    async fn a_recording_id_wins_over_the_name_and_another_source_adds_up() {
        let catalog = catalog().await;
        let Fixture {
            state,
            user,
            artist,
            ..
        } = &catalog.fixture;
        let pool = state.db().pool();
        let homonym: i64 =
            sqlx::query_scalar("SELECT id FROM tracks WHERE relative_path = 'x.flac'")
                .fetch_one(pool)
                .await
                .unwrap();
        sqlx::query("UPDATE tracks SET musicbrainz_recording_id = 'rec' WHERE id = ?")
            .bind(homonym)
            .execute(pool)
            .await
            .unwrap();
        set_similarity(&catalog.fixture, "not_found").await;
        state
            .connectors()
            .set_enabled("deezer", true)
            .await
            .unwrap();
        for (connector, items) in [
            (
                "deezer",
                r#"[{"key":"dejavu","artist":"otherartist"},
                    {"key":"second","artist":"otherartist","mbid":"rec"}]"#,
            ),
            ("fake", r#"[{"key":"other","artist":"x","mbid":"rec"}]"#),
        ] {
            sqlx::query("INSERT INTO artist_related VALUES (?, 'top_tracks', ?, ?, 1)")
                .bind(artist)
                .bind(connector)
                .bind(items)
                .execute(pool)
                .await
                .unwrap();
        }
        let top = state.metadata().top_tracks(*user, *artist, 50).await;
        let top = top.unwrap().unwrap();
        assert_eq!(top.ids, [homonym, catalog.owned[0]]);
        assert_eq!(top.sources, ["deezer", "fake"]);
    }

    #[tokio::test]
    async fn similar_tracks_are_looked_up_on_the_first_request() {
        let catalog = catalog().await;
        let state = &catalog.fixture.state;
        let token = state
            .auth()
            .sign_in("alice", "password1", "Phone")
            .await
            .unwrap()
            .0;
        let app = crate::http::build_router(state.clone()).unwrap();
        let get = async |uri: String| {
            let request = Request::get(uri)
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            (status, body)
        };
        let uri = format!("/api/v1/tracks/{}/similar", catalog.seed);
        let (status, body) = get(uri.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["pending"], true);

        let mut body = body;
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while body["data"]["pending"] != false {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                body = get(uri.clone()).await.1;
            }
        })
        .await
        .expect("the background lookup did not finish");
        assert_eq!(body["data"]["pending"], false);
        assert_eq!(body["data"]["sources"], serde_json::json!(["fake"]));
        let titles: Vec<&str> = body["data"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|track| track["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, ["Deja Vu", "Second (Remastered 2011)"]);

        assert_eq!(
            get(format!("{uri}?limit=0")).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        for path in [
            "artists/1/similar",
            "artists/1/top-tracks",
            "tracks/1/similar",
        ] {
            let (status, _) = get(format!("/api/v1/{path}")).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[tokio::test]
    async fn a_track_without_an_artist_is_never_pending() {
        let catalog = catalog().await;
        let Fixture { state, user, .. } = &catalog.fixture;
        let pool = state.db().pool();
        let untagged = 999_999_i64;
        sqlx::query(
            "INSERT INTO tracks (id, library_id, relative_path, title, match_key, duration_ms,
                                 format, file_size_bytes, file_modified_at, pid, created_at, updated_at)
             SELECT ?1, library_id, 'untagged.flac', 'Untagged', 'untagged', 1000, 'FLAC', 1, 0,
                    'untagged', 0, 0
             FROM tracks WHERE id = ?2",
        )
        .bind(untagged)
        .bind(catalog.seed)
        .execute(pool)
        .await
        .unwrap();
        let listed = state
            .metadata()
            .similar_tracks(*user, untagged, 50)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(listed.ids, Vec::<i64>::new());
        assert!(!listed.pending);
        let metadata = state.metadata();
        assert!(metadata.0.track_lookups.lock().unwrap().is_empty());
        assert!(metadata.0.track_failures.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn disabling_a_source_hides_its_cached_items() {
        let catalog = catalog().await;
        let Fixture {
            state,
            user,
            artist,
            ..
        } = &catalog.fixture;
        let metadata = state.metadata();
        metadata.run_once().await;
        let top = metadata.top_tracks(*user, *artist, 50).await.unwrap();
        assert_eq!(top.unwrap().ids, catalog.owned);

        state.connectors().set_enabled("fake", false).await.unwrap();
        let top = metadata.top_tracks(*user, *artist, 50).await.unwrap();
        assert_eq!(
            top.unwrap(),
            RelatedIds {
                ids: Vec::new(),
                sources: Vec::new(),
                pending: false,
            }
        );
        let similar = metadata.similar_artists(*user, *artist, 50).await.unwrap();
        assert_eq!(similar.unwrap().ids, Vec::<i64>::new());
    }

    #[tokio::test]
    async fn name_matches_require_the_same_artist() {
        let catalog = catalog().await;
        let Fixture {
            state,
            user,
            artist,
            ..
        } = &catalog.fixture;
        let pool = state.db().pool();
        let wrong = r#"[{"key":"dejavu","artist":"someoneelse"},
                        {"key":"second","artist":"someoneelse"}]"#;
        sqlx::query("INSERT INTO artist_related VALUES (?, 'top_tracks', 'fake', ?, ?)")
            .bind(artist)
            .bind(wrong)
            .bind(now_ms())
            .execute(pool)
            .await
            .unwrap();
        let top = state.metadata().top_tracks(*user, *artist, 50).await;
        let top = top.unwrap().unwrap();
        assert!(top.ids.is_empty(), "{:?}", top.ids);
        assert!(!top.pending);
    }

    #[tokio::test]
    async fn a_failed_lookup_waits_before_asking_again() {
        let catalog = catalog().await;
        let Fixture { state, user, .. } = &catalog.fixture;
        let metadata = state.metadata();
        let pool = state.db().pool();
        set_similarity(&catalog.fixture, "retry").await;
        let first = metadata.similar_tracks(*user, catalog.seed, 50).await;
        assert!(first.unwrap().unwrap().pending);
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !metadata
                .0
                .track_failures
                .lock()
                .unwrap()
                .contains_key(&catalog.seed)
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the failed lookup was not recorded");
        assert!(
            metadata
                .0
                .track_failures
                .lock()
                .unwrap()
                .contains_key(&catalog.seed)
        );

        set_similarity(&catalog.fixture, "found").await;
        let again = metadata.similar_tracks(*user, catalog.seed, 50).await;
        assert!(again.unwrap().unwrap().pending);
        assert!(
            metadata.0.track_lookups.lock().unwrap().is_empty(),
            "not asked again while cooling down"
        );
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM track_related WHERE track_id = ?")
            .bind(catalog.seed)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(rows, 0);

        metadata
            .0
            .track_failures
            .lock()
            .unwrap()
            .insert(catalog.seed, 0);
        metadata
            .similar_tracks(*user, catalog.seed, 50)
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let rows: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM track_related WHERE track_id = ?")
                        .bind(catalog.seed)
                        .fetch_one(pool)
                        .await
                        .unwrap();
                if rows > 0 {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a lookup resumes after the cooldown");
    }
}
