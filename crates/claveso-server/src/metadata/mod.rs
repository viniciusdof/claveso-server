use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use claveso_connector::{
    AlbumMetadata, AlbumQuery, ArtistLookup, ArtistMetadata, ArtistQuery, ArtworkCandidate,
    ArtworkQuery, Capability, Outcome,
};
use sqlx::types::Json;
use sqlx_otel::QueryAnnotateExt as _;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::catalog::{ArtworkError, ArtworkOwner, ArtworkService, VARIOUS_ARTISTS_MBID};
use crate::connectors::{ConnectorsService, Lookup, lookup_all};
use crate::db::{Database, now_ms};
use crate::metrics::Metrics;

mod related;

const INTERVAL: Duration = Duration::from_mins(10);
const BATCH: i64 = 100;
const TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const RETRY_MS: i64 = 60 * 60 * 1000;
const MAX_CANDIDATES: usize = 5;
const QUERY_ISRCS: i64 = 3;
const SHUTDOWN_WAIT: Duration = Duration::from_secs(3);

/// The remote artist fields the pipeline may fill.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtistFields {
    /// `MusicBrainz` artist id.
    pub musicbrainz_id: Option<String>,
    /// Short biography.
    pub bio: Option<String>,
    /// Canonical page.
    pub url: Option<String>,
}

/// The remote album fields the pipeline may fill.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AlbumFields {
    /// `MusicBrainz` release id.
    pub musicbrainz_release_id: Option<String>,
    /// `MusicBrainz` release group id.
    pub musicbrainz_release_group_id: Option<String>,
    /// Short description.
    pub description: Option<String>,
    /// Canonical page.
    pub url: Option<String>,
}

/// Keeps the first provider's value for each artist field.
pub fn fill_artist(fields: &mut ArtistFields, incoming: &ArtistMetadata) {
    if fields.musicbrainz_id.is_none() {
        fields.musicbrainz_id.clone_from(&incoming.musicbrainz_id);
    }
    if fields.bio.is_none() {
        fields.bio.clone_from(&incoming.bio);
    }
    if fields.url.is_none() {
        fields.url.clone_from(&incoming.url);
    }
}

/// Keeps the first provider's value for each album field.
pub fn fill_album(fields: &mut AlbumFields, incoming: &AlbumMetadata) {
    if fields.musicbrainz_release_id.is_none() {
        fields
            .musicbrainz_release_id
            .clone_from(&incoming.musicbrainz_release_id);
    }
    if fields.musicbrainz_release_group_id.is_none() {
        fields
            .musicbrainz_release_group_id
            .clone_from(&incoming.musicbrainz_release_group_id);
    }
    if fields.description.is_none() {
        fields.description.clone_from(&incoming.description);
    }
    if fields.url.is_none() {
        fields.url.clone_from(&incoming.url);
    }
}

/// Stamps a row so a transient failure is retried in an hour, not after the full TTL.
fn freshness(transient: bool) -> i64 {
    if transient {
        now_ms().saturating_sub(TTL_MS).saturating_add(RETRY_MS)
    } else {
        now_ms()
    }
}

#[derive(Clone)]
pub struct MetadataService(Arc<Inner>);

struct Inner {
    db: Database,
    connectors: ConnectorsService,
    artwork: ArtworkService,
    metrics: Metrics,
    cancel: CancellationToken,
    tasks: TaskTracker,
    artist_cursor: AtomicI64,
    album_cursor: AtomicI64,
    artwork_cursor: AtomicI64,
    image_cursor: AtomicI64,
    related_cursor: AtomicI64,
    track_lookups: Mutex<HashSet<i64>>,
    track_failures: Mutex<HashMap<i64, i64>>,
}

impl std::fmt::Debug for MetadataService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetadataService").finish_non_exhaustive()
    }
}

impl MetadataService {
    #[must_use]
    pub fn new(
        db: Database,
        connectors: ConnectorsService,
        artwork: ArtworkService,
        metrics: Metrics,
    ) -> Self {
        Self(Arc::new(Inner {
            db,
            connectors,
            artwork,
            metrics,
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
            artist_cursor: AtomicI64::new(0),
            album_cursor: AtomicI64::new(0),
            artwork_cursor: AtomicI64::new(0),
            image_cursor: AtomicI64::new(0),
            related_cursor: AtomicI64::new(0),
            track_lookups: Mutex::default(),
            track_failures: Mutex::default(),
        }))
    }

    pub fn start(&self) {
        let service = self.clone();
        self.0.tasks.spawn(async move {
            let mut ticks = tokio::time::interval(INTERVAL);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = ticks.tick() => {
                        let run = service.0.cancel.run_until_cancelled(service.run_once());
                        if run.await.is_none() {
                            return;
                        }
                    }
                    () = service.0.cancel.cancelled() => return,
                }
            }
        });
    }

    pub async fn shutdown(&self) {
        self.0.cancel.cancel();
        self.0.tasks.close();
        let _ = tokio::time::timeout(SHUTDOWN_WAIT, self.0.tasks.wait()).await;
    }

    /// Walks every kind until its pass ends or `lookup_all` stops it.
    pub async fn run_once(&self) {
        let mut pending = [true; 5];
        while pending.contains(&true) {
            pending = self.round(pending).await;
        }
    }

    #[tracing::instrument(name = "metadata.refresh", skip_all)]
    async fn round(&self, [artists, albums, artwork, images, related]: [bool; 5]) -> [bool; 5] {
        if !self.0.connectors.outbound() {
            return [false; 5];
        }
        [
            artists && self.artists().await,
            albums && self.albums().await,
            artwork && self.artwork().await,
            images && self.images().await,
            related && self.related_to_artists().await,
        ]
    }

    async fn artists(&self) -> bool {
        let sources = self
            .0
            .connectors
            .metadata_sources(Capability::ArtistMetadata);
        if sources.is_empty() {
            return false;
        }
        let cutoff = now_ms().saturating_sub(TTL_MS);
        let cursor = self.0.artist_cursor.load(Ordering::Relaxed);
        let rows = sqlx::query!(
            r#"SELECT ar.id AS "id!", ar.name, ar.musicbrainz_id, i.bio, i.url
               FROM artists ar
               LEFT JOIN artist_info i ON i.artist_id = ar.id
               WHERE ar.id > ?1 AND (i.fetched_at IS NULL OR i.fetched_at < ?2)
                 AND ar.musicbrainz_id IS NOT ?4
                 AND EXISTS (SELECT 1 FROM library_artists la WHERE la.artist_id = ar.id)
               ORDER BY ar.id LIMIT ?3"#,
            cursor,
            cutoff,
            BATCH,
            VARIOUS_ARTISTS_MBID,
        )
        .with_operation("SELECT", "artists")
        .fetch_all(self.0.db.pool())
        .await;
        let rows = match rows {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(error = %err, "cannot list artists to enrich");
                return false;
            }
        };
        let rows: Vec<ArtistRow> = rows
            .into_iter()
            .map(|row| ArtistRow {
                id: row.id,
                name: row.name,
                musicbrainz_id: row.musicbrainz_id,
                bio: row.bio,
                url: row.url,
            })
            .collect();
        let full = advance(
            &self.0.artist_cursor,
            rows.len(),
            rows.last().map(|row| row.id),
        );
        lookup_all(rows, |row| self.artist(&sources, row)).await && full
    }

    async fn artist(&self, sources: &[String], row: ArtistRow) -> Lookup {
        let current = ArtistFields {
            musicbrainz_id: row.musicbrainz_id,
            bio: row.bio,
            url: row.url,
        };
        let mut fields = ArtistFields::default();
        let mut external = BTreeMap::new();
        let mut next_mbid = current.musicbrainz_id.clone();
        let mut found = false;
        let mut transient = false;
        let mut throttled = false;
        for source in sources {
            let query = ArtistQuery {
                name: row.name.clone(),
                musicbrainz_id: next_mbid.clone(),
            };
            match self.0.connectors.artist_metadata(source, query).await {
                Ok(Outcome::Found(metadata)) => {
                    found = true;
                    fill_artist(&mut fields, &metadata);
                    for id in metadata.external_ids {
                        external.entry(id.namespace).or_insert(id.value);
                    }
                    if next_mbid.is_none() {
                        next_mbid.clone_from(&fields.musicbrainz_id);
                    }
                    self.0.metrics.metadata_lookup("artist", source, "found");
                }
                Ok(Outcome::NotFound) => {
                    self.0
                        .metrics
                        .metadata_lookup("artist", source, "not_found");
                }
                Ok(Outcome::RetryLater { .. }) => {
                    (transient, throttled) = (true, true);
                    self.0
                        .metrics
                        .metadata_lookup("artist", source, "retry_later");
                }
                Ok(Outcome::Unauthorized) => {
                    (transient, throttled) = (true, true);
                    self.0
                        .metrics
                        .metadata_lookup("artist", source, "unauthorized");
                }
                Ok(Outcome::Failed { .. }) | Err(_) => {
                    transient = true;
                    self.0.metrics.metadata_lookup("artist", source, "failed");
                }
            }
        }
        if !found && transient {
            return Lookup::of(throttled, transient);
        }
        let stored = ArtistFields {
            musicbrainz_id: current.musicbrainz_id.or(fields.musicbrainz_id),
            bio: fields.bio.or(current.bio),
            url: fields.url.or(current.url),
        };
        let fetched_at = freshness(transient);
        if let Err(err) = self
            .store_artist(row.id, &stored, &external, fetched_at)
            .await
        {
            tracing::warn!(error = %err, artist_id = row.id, "cannot store artist metadata");
        }
        Lookup::of(throttled, transient)
    }

    async fn store_artist(
        &self,
        artist_id: i64,
        fields: &ArtistFields,
        external: &BTreeMap<String, String>,
        fetched_at: i64,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.0.db.begin_write().await?;
        sqlx::query!(
            "UPDATE artists SET musicbrainz_id = ?2
              WHERE id = ?1 AND musicbrainz_id IS NULL
                AND NOT EXISTS (SELECT 1 FROM artists WHERE musicbrainz_id = ?2 AND id <> ?1)",
            artist_id,
            fields.musicbrainz_id,
        )
        .with_operation("UPDATE", "artists")
        .execute(&mut tx)
        .await?;
        sqlx::query!(
            "INSERT INTO artist_info (artist_id, bio, url, fetched_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (artist_id) DO UPDATE SET
               bio = excluded.bio, url = excluded.url, fetched_at = excluded.fetched_at",
            artist_id,
            fields.bio,
            fields.url,
            fetched_at,
        )
        .with_operation("UPSERT", "artist_info")
        .execute(&mut tx)
        .await?;
        for (namespace, value) in external {
            sqlx::query!(
                "DELETE FROM external_ids WHERE entity_kind = 'artist' AND entity_id = ?1 AND namespace = ?2",
                artist_id,
                namespace,
            )
            .with_operation("DELETE", "external_ids")
            .execute(&mut tx)
            .await?;
            sqlx::query!(
                "INSERT INTO external_ids (entity_kind, entity_id, namespace, value)
                 VALUES ('artist', ?1, ?2, ?3)",
                artist_id,
                namespace,
                value,
            )
            .with_operation("INSERT", "external_ids")
            .execute(&mut tx)
            .await?;
        }
        tx.commit().await
    }

    async fn albums(&self) -> bool {
        let sources = self
            .0
            .connectors
            .metadata_sources(Capability::AlbumMetadata);
        if sources.is_empty() {
            return false;
        }
        let cutoff = now_ms().saturating_sub(TTL_MS);
        let cursor = self.0.album_cursor.load(Ordering::Relaxed);
        let rows = sqlx::query!(
            r#"SELECT al.id AS "id!", al.title, al.musicbrainz_release_id,
                      al.musicbrainz_release_group_id, i.description, i.url,
                      (SELECT ar.name FROM album_artists aa
                         JOIN artists ar ON ar.id = aa.artist_id
                        WHERE aa.album_id = al.id ORDER BY aa.position LIMIT 1) AS "artist?"
               FROM albums al
               LEFT JOIN album_info i ON i.album_id = al.id
               WHERE al.missing_at IS NULL AND al.id > ?1
                 AND (i.fetched_at IS NULL OR i.fetched_at < ?2)
               ORDER BY al.id LIMIT ?3"#,
            cursor,
            cutoff,
            BATCH,
        )
        .with_operation("SELECT", "albums")
        .fetch_all(self.0.db.pool())
        .await;
        let rows = match rows {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(error = %err, "cannot list albums to enrich");
                return false;
            }
        };
        let rows: Vec<AlbumRow> = rows
            .into_iter()
            .map(|row| AlbumRow {
                id: row.id,
                title: row.title,
                musicbrainz_release_id: row.musicbrainz_release_id,
                musicbrainz_release_group_id: row.musicbrainz_release_group_id,
                description: row.description,
                url: row.url,
                artist: row.artist,
            })
            .collect();
        let full = advance(
            &self.0.album_cursor,
            rows.len(),
            rows.last().map(|row| row.id),
        );
        lookup_all(rows, |row| self.album(&sources, row)).await && full
    }

    async fn album(&self, sources: &[String], row: AlbumRow) -> Lookup {
        let current = AlbumFields {
            musicbrainz_release_id: row.musicbrainz_release_id,
            musicbrainz_release_group_id: row.musicbrainz_release_group_id,
            description: row.description,
            url: row.url,
        };
        let mut fields = AlbumFields::default();
        let mut external = BTreeMap::new();
        let mut next_release = current.musicbrainz_release_id.clone();
        let mut next_group = current.musicbrainz_release_group_id.clone();
        let mut found = false;
        let mut transient = false;
        let mut throttled = false;
        for source in sources {
            let query = AlbumQuery {
                artist: row.artist.clone().unwrap_or_default(),
                title: row.title.clone(),
                musicbrainz_release_id: next_release.clone(),
                musicbrainz_release_group_id: next_group.clone(),
            };
            match self.0.connectors.album_metadata(source, query).await {
                Ok(Outcome::Found(metadata)) => {
                    found = true;
                    fill_album(&mut fields, &metadata);
                    for id in metadata.external_ids {
                        external.entry(id.namespace).or_insert(id.value);
                    }
                    if next_release.is_none() {
                        next_release.clone_from(&fields.musicbrainz_release_id);
                    }
                    if next_group.is_none() {
                        next_group.clone_from(&fields.musicbrainz_release_group_id);
                    }
                    self.0.metrics.metadata_lookup("album", source, "found");
                }
                Ok(Outcome::NotFound) => {
                    self.0.metrics.metadata_lookup("album", source, "not_found");
                }
                Ok(Outcome::RetryLater { .. }) => {
                    (transient, throttled) = (true, true);
                    self.0
                        .metrics
                        .metadata_lookup("album", source, "retry_later");
                }
                Ok(Outcome::Unauthorized) => {
                    (transient, throttled) = (true, true);
                    self.0
                        .metrics
                        .metadata_lookup("album", source, "unauthorized");
                }
                Ok(Outcome::Failed { .. }) | Err(_) => {
                    transient = true;
                    self.0.metrics.metadata_lookup("album", source, "failed");
                }
            }
        }
        if !found && transient {
            return Lookup::of(throttled, transient);
        }
        let stored = AlbumFields {
            musicbrainz_release_id: current
                .musicbrainz_release_id
                .or(fields.musicbrainz_release_id),
            musicbrainz_release_group_id: current
                .musicbrainz_release_group_id
                .or(fields.musicbrainz_release_group_id),
            description: fields.description.or(current.description),
            url: fields.url.or(current.url),
        };
        let fetched_at = freshness(transient);
        if let Err(err) = self
            .store_album(row.id, &stored, &external, fetched_at)
            .await
        {
            tracing::warn!(error = %err, album_id = row.id, "cannot store album metadata");
        }
        Lookup::of(throttled, transient)
    }

    async fn store_album(
        &self,
        album_id: i64,
        fields: &AlbumFields,
        external: &BTreeMap<String, String>,
        fetched_at: i64,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.0.db.begin_write().await?;
        sqlx::query!(
            "UPDATE albums SET
               musicbrainz_release_id = COALESCE(musicbrainz_release_id, ?2),
               musicbrainz_release_group_id = COALESCE(musicbrainz_release_group_id, ?3)
             WHERE id = ?1",
            album_id,
            fields.musicbrainz_release_id,
            fields.musicbrainz_release_group_id,
        )
        .with_operation("UPDATE", "albums")
        .execute(&mut tx)
        .await?;
        sqlx::query!(
            "INSERT INTO album_info (album_id, description, url, fetched_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (album_id) DO UPDATE SET
               description = excluded.description, url = excluded.url,
               fetched_at = excluded.fetched_at",
            album_id,
            fields.description,
            fields.url,
            fetched_at,
        )
        .with_operation("UPSERT", "album_info")
        .execute(&mut tx)
        .await?;
        for (namespace, value) in external {
            sqlx::query!(
                "DELETE FROM external_ids WHERE entity_kind = 'album' AND entity_id = ?1 AND namespace = ?2",
                album_id,
                namespace,
            )
            .with_operation("DELETE", "external_ids")
            .execute(&mut tx)
            .await?;
            sqlx::query!(
                "INSERT INTO external_ids (entity_kind, entity_id, namespace, value)
                 VALUES ('album', ?1, ?2, ?3)",
                album_id,
                namespace,
                value,
            )
            .with_operation("INSERT", "external_ids")
            .execute(&mut tx)
            .await?;
        }
        tx.commit().await
    }

    async fn artwork(&self) -> bool {
        let sources = self.0.connectors.metadata_sources(Capability::Artwork);
        if sources.is_empty() {
            return false;
        }
        let cutoff = now_ms().saturating_sub(TTL_MS);
        let cursor = self.0.artwork_cursor.load(Ordering::Relaxed);
        let rows = sqlx::query!(
            r#"SELECT al.id AS "id!", al.title, al.musicbrainz_release_id,
                      al.musicbrainz_release_group_id,
                      (SELECT ar.name FROM album_artists aa
                         JOIN artists ar ON ar.id = aa.artist_id
                        WHERE aa.album_id = al.id ORDER BY aa.position LIMIT 1) AS "artist?"
               FROM albums al
               LEFT JOIN album_artwork aw ON aw.album_id = al.id
               WHERE al.missing_at IS NULL AND al.cover_path IS NULL AND al.id > ?1
                 AND (aw.fetched_at IS NULL OR aw.fetched_at < ?2)
               ORDER BY al.id LIMIT ?3"#,
            cursor,
            cutoff,
            BATCH,
        )
        .with_operation("SELECT", "albums")
        .fetch_all(self.0.db.pool())
        .await;
        let rows = match rows {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(error = %err, "cannot list albums without artwork");
                return false;
            }
        };
        let rows: Vec<ArtworkRow> = rows
            .into_iter()
            .map(|row| ArtworkRow {
                id: row.id,
                title: row.title,
                musicbrainz_release_id: row.musicbrainz_release_id,
                musicbrainz_release_group_id: row.musicbrainz_release_group_id,
                artist: row.artist,
            })
            .collect();
        let full = advance(
            &self.0.artwork_cursor,
            rows.len(),
            rows.last().map(|row| row.id),
        );
        lookup_all(rows, |row| self.album_artwork(&sources, row)).await && full
    }

    async fn album_artwork(&self, sources: &[String], row: ArtworkRow) -> Lookup {
        let mut found = false;
        let mut transient = false;
        let mut throttled = false;
        for source in sources {
            let query = ArtworkQuery {
                artist: row.artist.clone().unwrap_or_default(),
                title: row.title.clone(),
                musicbrainz_release_id: row.musicbrainz_release_id.clone(),
                musicbrainz_release_group_id: row.musicbrainz_release_group_id.clone(),
            };
            match self.0.connectors.album_artwork(source, query).await {
                Ok(Outcome::Found(candidates)) => {
                    let download = self
                        .download(source, ArtworkOwner::Album(row.id), candidates)
                        .await;
                    transient |= download.transient;
                    throttled |= download.throttled;
                    if let Some(path) = download.path {
                        if let Err(err) = self.store_artwork(row.id, Some(&path), now_ms()).await {
                            tracing::warn!(
                                error = %err,
                                album_id = row.id,
                                "cannot store remote artwork"
                            );
                        }
                        found = true;
                        break;
                    }
                }
                Ok(Outcome::NotFound) => {}
                Ok(Outcome::RetryLater { .. } | Outcome::Unauthorized) => {
                    (transient, throttled) = (true, true);
                }
                Ok(Outcome::Failed { .. }) | Err(_) => {
                    transient = true;
                }
            }
        }
        if !found
            && !transient
            && let Err(err) = self.store_artwork(row.id, None, now_ms()).await
        {
            tracing::warn!(error = %err, album_id = row.id, "cannot store an artwork miss");
        }
        Lookup::of(throttled, transient && !found)
    }

    async fn store_artwork(
        &self,
        album_id: i64,
        path: Option<&str>,
        fetched_at: i64,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            "INSERT INTO album_artwork (album_id, path, fetched_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (album_id) DO UPDATE SET path = excluded.path, fetched_at = excluded.fetched_at",
            album_id,
            path,
            fetched_at,
        )
        .with_operation("UPSERT", "album_artwork")
        .execute(self.0.db.pool())
        .await?;
        Ok(())
    }

    async fn download(
        &self,
        source: &str,
        owner: ArtworkOwner,
        mut candidates: Vec<ArtworkCandidate>,
    ) -> Download {
        let capability = match owner {
            ArtworkOwner::Album(_) => Capability::Artwork,
            ArtworkOwner::Artist(_) => Capability::ArtistArtwork,
        };
        let mut download = Download::default();
        candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.score));
        candidates.truncate(MAX_CANDIDATES);
        for candidate in candidates {
            let downloaded = self
                .0
                .connectors
                .download_artwork(source, capability, &candidate.url)
                .await;
            let response = match downloaded {
                Ok(Outcome::Found(response)) if response.status == 200 => response,
                Ok(Outcome::Found(response)) if response.status == 404 => continue,
                Ok(Outcome::RetryLater { .. } | Outcome::Unauthorized) => {
                    (download.transient, download.throttled) = (true, true);
                    continue;
                }
                Ok(Outcome::Failed { .. } | Outcome::Found(_)) | Err(_) => {
                    download.transient = true;
                    continue;
                }
                Ok(Outcome::NotFound) => continue,
            };
            match self.0.artwork.store_remote(owner, response.body).await {
                Ok(path) => {
                    download.path = Some(path);
                    break;
                }
                Err(ArtworkError::NotAnImage) => {}
                Err(err) => {
                    tracing::warn!(error = %err, ?owner, "cannot save a remote image");
                    download.transient = true;
                }
            }
        }
        download
    }

    async fn image_rows(&self) -> Result<Vec<ImageRow>, sqlx::Error> {
        let cutoff = now_ms().saturating_sub(TTL_MS);
        let cursor = self.0.image_cursor.load(Ordering::Relaxed);
        sqlx::query_as!(
            ImageRow,
            r#"SELECT ar.id AS "id!", ar.name, ar.musicbrainz_id,
                      (SELECT json_group_array(isrc)
                       FROM (SELECT DISTINCT t.isrc FROM track_artists ta
                             JOIN tracks t ON t.id = ta.track_id
                             WHERE ta.artist_id = ar.id AND ta.role = 'artist'
                               AND t.isrc IS NOT NULL AND t.missing_at IS NULL
                             LIMIT ?5)) AS "isrcs!: Json<Vec<String>>"
               FROM artists ar
               LEFT JOIN artist_artwork aw ON aw.artist_id = ar.id
               WHERE ar.id > ?1 AND (aw.fetched_at IS NULL OR aw.fetched_at < ?2)
                 AND ar.musicbrainz_id IS NOT ?4
                 AND EXISTS (SELECT 1 FROM library_artists la WHERE la.artist_id = ar.id
                               AND la.role IN ('artist', 'album_artist'))
               ORDER BY ar.id LIMIT ?3"#,
            cursor,
            cutoff,
            BATCH,
            VARIOUS_ARTISTS_MBID,
            QUERY_ISRCS,
        )
        .with_operation("SELECT", "artists")
        .fetch_all(self.0.db.pool())
        .await
    }

    async fn images(&self) -> bool {
        let sources = self
            .0
            .connectors
            .metadata_sources(Capability::ArtistArtwork);
        if sources.is_empty() {
            return false;
        }
        let rows = match self.image_rows().await {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(error = %err, "cannot list artists without an image");
                return false;
            }
        };
        let full = advance(
            &self.0.image_cursor,
            rows.len(),
            rows.last().map(|row| row.id),
        );
        lookup_all(rows, |row| self.artist_image(&sources, row)).await && full
    }

    async fn artist_image(&self, sources: &[String], row: ImageRow) -> Lookup {
        let metrics = &self.0.metrics;
        let mut path = None;
        let mut transient = false;
        let mut throttled = false;
        for source in sources {
            let query = ArtistLookup {
                name: row.name.clone(),
                musicbrainz_id: row.musicbrainz_id.clone(),
                isrcs: row.isrcs.0.clone(),
            };
            match self.0.connectors.artist_artwork(source, query).await {
                Ok(Outcome::Found(candidates)) => {
                    let download = self
                        .download(source, ArtworkOwner::Artist(row.id), candidates)
                        .await;
                    transient |= download.transient;
                    throttled |= download.throttled;
                    path = download.path;
                    let outcome = if path.is_some() { "found" } else { "failed" };
                    metrics.metadata_lookup("artist_image", source, outcome);
                }
                Ok(Outcome::NotFound) => {
                    metrics.metadata_lookup("artist_image", source, "not_found");
                }
                Ok(Outcome::RetryLater { .. }) => {
                    (transient, throttled) = (true, true);
                    metrics.metadata_lookup("artist_image", source, "retry_later");
                }
                Ok(Outcome::Unauthorized) => {
                    (transient, throttled) = (true, true);
                    metrics.metadata_lookup("artist_image", source, "unauthorized");
                }
                Ok(Outcome::Failed { .. }) | Err(_) => {
                    transient = true;
                    metrics.metadata_lookup("artist_image", source, "failed");
                }
            }
            if path.is_some() {
                break;
            }
        }
        let found = path.is_some();
        if (found || !transient)
            && let Err(err) = self.store_image(row.id, path.as_deref()).await
        {
            tracing::warn!(error = %err, artist_id = row.id, "cannot store an artist image");
        }
        Lookup::of(throttled, transient && !found)
    }

    async fn store_image(&self, artist_id: i64, path: Option<&str>) -> Result<(), sqlx::Error> {
        let fetched_at = now_ms();
        sqlx::query!(
            "INSERT INTO artist_artwork (artist_id, path, fetched_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (artist_id) DO UPDATE SET
               path = COALESCE(excluded.path, path), fetched_at = excluded.fetched_at",
            artist_id,
            path,
            fetched_at,
        )
        .with_operation("UPSERT", "artist_artwork")
        .execute(self.0.db.pool())
        .await?;
        Ok(())
    }
}

#[derive(Default)]
struct Download {
    path: Option<String>,
    transient: bool,
    throttled: bool,
}

/// Whether the batch was full, so the pass goes on.
fn advance(cursor: &AtomicI64, rows: usize, last: Option<i64>) -> bool {
    if i64::try_from(rows).unwrap_or(i64::MAX) < BATCH {
        cursor.store(0, Ordering::Relaxed);
        return false;
    }
    if let Some(id) = last {
        cursor.store(id, Ordering::Relaxed);
    }
    true
}

struct ImageRow {
    id: i64,
    name: String,
    musicbrainz_id: Option<String>,
    isrcs: Json<Vec<String>>,
}

struct ArtistRow {
    id: i64,
    name: String,
    musicbrainz_id: Option<String>,
    bio: Option<String>,
    url: Option<String>,
}

struct AlbumRow {
    id: i64,
    title: String,
    musicbrainz_release_id: Option<String>,
    musicbrainz_release_group_id: Option<String>,
    description: Option<String>,
    url: Option<String>,
    artist: Option<String>,
}

struct ArtworkRow {
    id: i64,
    title: String,
    musicbrainz_release_id: Option<String>,
    musicbrainz_release_group_id: Option<String>,
    artist: Option<String>,
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use claveso_connector::HttpResponse;
    use lofty::prelude::ItemKey;

    use super::*;
    use crate::config::Config;
    use crate::settings::Settings;
    use crate::state::AppState;
    use crate::testing::{TempDir, jpeg, put, scan};

    fn artist(mbid: Option<&str>, bio: Option<&str>, url: Option<&str>) -> ArtistMetadata {
        ArtistMetadata {
            musicbrainz_id: mbid.map(ToOwned::to_owned),
            bio: bio.map(ToOwned::to_owned),
            url: url.map(ToOwned::to_owned),
            external_ids: Vec::new(),
        }
    }

    #[test]
    fn a_transient_failure_is_retried_after_an_hour() {
        let before = now_ms();
        let retry_at = freshness(true).saturating_add(TTL_MS);
        let after = now_ms();
        assert!((before + RETRY_MS..=after + RETRY_MS).contains(&retry_at));
    }

    #[test]
    fn the_first_provider_fills_each_artist_field() {
        let mut fields = ArtistFields::default();
        fill_artist(&mut fields, &artist(Some("first"), Some("one"), None));
        fill_artist(
            &mut fields,
            &artist(Some("second"), Some("two"), Some("url")),
        );
        assert_eq!(fields.musicbrainz_id.as_deref(), Some("first"));
        assert_eq!(fields.bio.as_deref(), Some("one"));
        assert_eq!(fields.url.as_deref(), Some("url"));
    }

    #[test]
    fn the_first_provider_fills_each_album_field() {
        let mut fields = AlbumFields::default();
        fill_album(
            &mut fields,
            &AlbumMetadata {
                musicbrainz_release_id: Some("release".to_owned()),
                musicbrainz_release_group_id: None,
                description: Some("one".to_owned()),
                url: Some("url".to_owned()),
                external_ids: Vec::new(),
            },
        );
        fill_album(
            &mut fields,
            &AlbumMetadata {
                musicbrainz_release_id: Some("other".to_owned()),
                musicbrainz_release_group_id: Some("group".to_owned()),
                description: Some("two".to_owned()),
                url: None,
                external_ids: Vec::new(),
            },
        );
        assert_eq!(fields.musicbrainz_release_id.as_deref(), Some("release"));
        assert_eq!(
            fields.musicbrainz_release_group_id.as_deref(),
            Some("group")
        );
        assert_eq!(fields.description.as_deref(), Some("one"));
        assert_eq!(fields.url.as_deref(), Some("url"));
    }

    pub(super) struct Fixture {
        pub(super) state: AppState,
        pub(super) user: i64,
        pub(super) artist: i64,
        album: i64,
    }

    pub(super) async fn fixture(artwork: &str) -> (Fixture, TempDir) {
        let dir = TempDir::new();
        let mut config = Config::default();
        config.storage.data_dir = PathBuf::from(dir.path()).join("data");
        config.connectors.outbound = true;
        let state = AppState::new(
            config,
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        state.connectors().init_secrets(Path::new(dir.path()));
        state.connectors().reload().await.unwrap();
        state.connectors().set_enabled("fake", true).await.unwrap();
        let mut metadata = serde_json::Map::new();
        metadata.insert("artist_meta".to_owned(), serde_json::json!("found"));
        metadata.insert("album_meta".to_owned(), serde_json::json!("found"));
        metadata.insert("artwork".to_owned(), serde_json::json!(artwork));
        metadata.insert("artist_artwork".to_owned(), serde_json::json!("not_found"));
        state
            .connectors()
            .set_server_config("fake", &metadata)
            .await
            .unwrap();
        let user = state
            .auth()
            .create_user("alice", "password1", false)
            .await
            .unwrap();
        let root = dir.child("music");
        put(
            Path::new(&root),
            "a.flac",
            "silence.flac",
            &[
                (ItemKey::TrackTitle, "Song"),
                (ItemKey::TrackArtist, "Artist"),
                (ItemKey::AlbumTitle, "Album"),
            ],
        );
        let library = state
            .libraries()
            .create("Music", &root, None)
            .await
            .unwrap();
        state
            .libraries()
            .set_access(library, &[user])
            .await
            .unwrap();
        scan(state.db(), &state.libraries().get(library).await.unwrap()).await;
        let artist = sqlx::query_scalar("SELECT id FROM artists")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        let album = sqlx::query_scalar("SELECT id FROM albums")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        (
            Fixture {
                state,
                user,
                artist,
                album,
            },
            dir,
        )
    }

    #[tokio::test]
    async fn metadata_is_merged_and_exposed_on_the_catalog() {
        let (fixture, _dir) = fixture("not_found").await;
        fixture.state.metadata().run_once().await;

        let info: (Option<String>, Option<String>) =
            sqlx::query_as("SELECT bio, url FROM artist_info WHERE artist_id = ?")
                .bind(fixture.artist)
                .fetch_one(fixture.state.db().pool())
                .await
                .unwrap();
        assert_eq!(info.0.as_deref(), Some("Fake bio"));
        let mbid: Option<String> = sqlx::query_scalar("SELECT musicbrainz_id FROM artists")
            .fetch_one(fixture.state.db().pool())
            .await
            .unwrap();
        assert_eq!(mbid.as_deref(), Some("artist-mbid"));
        let album_info: Option<String> =
            sqlx::query_scalar("SELECT description FROM album_info WHERE album_id = ?")
                .bind(fixture.album)
                .fetch_one(fixture.state.db().pool())
                .await
                .unwrap();
        assert_eq!(album_info.as_deref(), Some("Fake description"));
        let external: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM external_ids")
            .fetch_one(fixture.state.db().pool())
            .await
            .unwrap();
        assert_eq!(external, 2);
        let artwork: Option<String> =
            sqlx::query_scalar("SELECT path FROM album_artwork WHERE album_id = ?")
                .bind(fixture.album)
                .fetch_one(fixture.state.db().pool())
                .await
                .unwrap();
        assert_eq!(artwork, None, "a source miss is cached without artwork");

        let artist = fixture
            .state
            .catalog()
            .artist(fixture.user, fixture.artist)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(artist.bio.as_deref(), Some("Fake bio"));
        assert_eq!(
            artist.url.as_deref(),
            Some("https://example.invalid/artist")
        );
        let album = fixture
            .state
            .catalog()
            .album(fixture.user, fixture.album)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(album.description.as_deref(), Some("Fake description"));
        assert_eq!(album.url.as_deref(), Some("https://example.invalid/album"));
    }

    async fn add_artists(state: &AppState, count: i64) {
        let pool = state.db().pool();
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
             INSERT INTO artists (id, name, created_at, updated_at)
             SELECT 1000 + i, 'Extra ' || i, 0, 0 FROM n",
        )
        .bind(count)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO library_artists (library_id, artist_id, role)
             SELECT (SELECT id FROM libraries), id, 'artist' FROM artists
             WHERE id BETWEEN 1001 AND 1000 + ?1",
        )
        .bind(count)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn set_artist_meta(state: &AppState, outcome: &str) {
        let mut config = serde_json::Map::new();
        config.insert("artist_meta".to_owned(), serde_json::json!(outcome));
        config.insert("album_meta".to_owned(), serde_json::json!("found"));
        config.insert("artwork".to_owned(), serde_json::json!("not_found"));
        state
            .connectors()
            .set_server_config("fake", &config)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_run_walks_every_batch_of_a_pass() {
        let (fixture, _dir) = fixture("not_found").await;
        add_artists(&fixture.state, BATCH + 10).await;
        fixture.state.metadata().run_once().await;

        let fetched: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM artist_info")
            .fetch_one(fixture.state.db().pool())
            .await
            .unwrap();
        assert_eq!(fetched, BATCH + 11);
        let metadata = fixture.state.metadata();
        assert_eq!(metadata.0.artist_cursor.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_lookup_that_is_not_clean_ends_the_run() {
        let (fixture, _dir) = fixture("not_found").await;
        add_artists(&fixture.state, BATCH + 10).await;
        set_artist_meta(&fixture.state, "retry").await;
        fixture.state.metadata().run_once().await;

        let metadata = fixture.state.metadata();
        assert_eq!(
            metadata.0.artist_cursor.load(Ordering::Relaxed),
            1000 + BATCH,
            "stopped after the first batch"
        );
        let album: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM album_info")
            .fetch_one(fixture.state.db().pool())
            .await
            .unwrap();
        assert_eq!(album, 1, "other kinds keep going");
    }

    #[tokio::test]
    async fn various_artists_is_never_looked_up() {
        let (fixture, _dir) = fixture("not_found").await;
        let pool = fixture.state.db().pool();
        sqlx::query(
            "INSERT INTO artists (id, name, musicbrainz_id, created_at, updated_at)
             VALUES (99, 'Various Artists', ?, 0, 0)",
        )
        .bind(VARIOUS_ARTISTS_MBID)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO library_artists (library_id, artist_id, role)
             SELECT id, 99, 'album_artist' FROM libraries",
        )
        .execute(pool)
        .await
        .unwrap();
        fixture.state.metadata().run_once().await;

        let fetched: Vec<i64> = sqlx::query_scalar("SELECT artist_id FROM artist_info")
            .fetch_all(pool)
            .await
            .unwrap();
        assert_eq!(fetched, [fixture.artist]);
    }

    #[tokio::test]
    async fn a_remote_cover_is_served_from_the_cache() {
        let (fixture, dir) = fixture("not_found").await;
        let path = fixture
            .state
            .artwork()
            .store_remote(ArtworkOwner::Album(fixture.album), jpeg(300, 300))
            .await
            .unwrap();
        sqlx::query("INSERT INTO album_artwork (album_id, path, fetched_at) VALUES (?, ?, 1)")
            .bind(fixture.album)
            .bind(path)
            .execute(fixture.state.db().pool())
            .await
            .unwrap();

        let source = fixture
            .state
            .artwork()
            .album_cover(Some(fixture.user), fixture.album, Some(64))
            .await
            .unwrap()
            .unwrap();
        let image = fixture
            .state
            .artwork()
            .render(&source)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(image.len, 0);
        assert_eq!(image.content_type, "image/jpeg");
        let album = fixture
            .state
            .catalog()
            .album(fixture.user, fixture.album)
            .await
            .unwrap()
            .unwrap();
        assert!(album.album.has_cover);

        std::fs::remove_file(
            PathBuf::from(dir.path())
                .join("data")
                .join("cache")
                .join("covers")
                .join(fixture.album.to_string())
                .join("remote"),
        )
        .unwrap();
        assert!(
            fixture
                .state
                .artwork()
                .album_cover(Some(fixture.user), fixture.album, Some(64))
                .await
                .unwrap()
                .is_none()
        );
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM album_artwork WHERE album_id = ?")
            .bind(fixture.album)
            .fetch_one(fixture.state.db().pool())
            .await
            .unwrap();
        assert_eq!(rows, 0, "a trimmed remote cover is forgotten for refetch");
    }

    #[tokio::test]
    async fn a_remote_cover_replaced_by_a_local_one_is_removed() {
        let (fixture, dir) = fixture("not_found").await;
        let artwork = fixture.state.artwork();
        let path = artwork
            .store_remote(ArtworkOwner::Album(fixture.album), jpeg(300, 300))
            .await
            .unwrap();
        let pool = fixture.state.db().pool();
        sqlx::query("INSERT INTO album_artwork (album_id, path, fetched_at) VALUES (?, ?, 1)")
            .bind(fixture.album)
            .bind(path)
            .execute(pool)
            .await
            .unwrap();
        let remote = PathBuf::from(dir.path())
            .join("data/cache/covers")
            .join(fixture.album.to_string())
            .join("remote");

        artwork.remove_orphans().await.unwrap();
        assert!(remote.exists(), "still the album's only cover");

        sqlx::query("UPDATE albums SET cover_path = 'a/cover.jpg' WHERE id = ?")
            .bind(fixture.album)
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(artwork.remove_orphans().await.unwrap(), 1);
        assert!(!remote.exists());
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM album_artwork WHERE album_id = ?")
            .bind(fixture.album)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(rows, 0, "fetched again if the local cover goes away");
    }

    #[tokio::test]
    async fn a_stored_remote_path_never_leaves_the_cache() {
        let (fixture, dir) = fixture("not_found").await;
        let outside = PathBuf::from(dir.path()).join("outside.jpg");
        std::fs::write(&outside, jpeg(300, 300)).unwrap();
        sqlx::query("INSERT INTO album_artwork (album_id, path, fetched_at) VALUES (?, ?, 1)")
            .bind(fixture.album)
            .bind(outside.to_str().unwrap())
            .execute(fixture.state.db().pool())
            .await
            .unwrap();

        let source = fixture
            .state
            .artwork()
            .album_cover(Some(fixture.user), fixture.album, None)
            .await
            .unwrap();
        assert!(source.is_none(), "only the cached remote file is served");
    }

    #[tokio::test]
    async fn a_downloaded_cover_is_stored() {
        let (fixture, _dir) = fixture("found").await;
        fixture
            .state
            .connectors()
            .script_network(vec![Outcome::Found(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: jpeg(300, 300),
            })]);
        fixture.state.metadata().run_once().await;
        let path: Option<String> =
            sqlx::query_scalar("SELECT path FROM album_artwork WHERE album_id = ?")
                .bind(fixture.album)
                .fetch_one(fixture.state.db().pool())
                .await
                .unwrap();
        assert_eq!(path.as_deref(), Some("remote"));
    }

    async fn set_artist_artwork(state: &AppState, outcome: &str) {
        let mut config = serde_json::Map::new();
        config.insert("artist_artwork".to_owned(), serde_json::json!(outcome));
        state
            .connectors()
            .set_server_config("fake", &config)
            .await
            .unwrap();
    }

    async fn refresh_image(fixture: &Fixture, status: u16, body: Vec<u8>) {
        sqlx::query("UPDATE artist_artwork SET fetched_at = 1")
            .execute(fixture.state.db().pool())
            .await
            .unwrap();
        fixture
            .state
            .connectors()
            .script_network(vec![Outcome::Found(HttpResponse {
                status,
                headers: Vec::new(),
                body,
            })]);
        fixture.state.metadata().images().await;
    }

    async fn image_row(fixture: &Fixture) -> Option<(Option<String>, i64)> {
        sqlx::query_as("SELECT path, fetched_at FROM artist_artwork WHERE artist_id = ?")
            .bind(fixture.artist)
            .fetch_optional(fixture.state.db().pool())
            .await
            .unwrap()
    }

    async fn has_image(fixture: &Fixture) -> bool {
        let catalog = fixture.state.catalog();
        let detail = catalog.artist(fixture.user, fixture.artist).await;
        detail.unwrap().unwrap().artist.has_image
    }

    #[tokio::test]
    async fn an_artist_image_survives_every_failed_refresh() {
        let (fixture, dir) = fixture("not_found").await;
        let file = dir
            .join("data/cache/covers")
            .join(format!("artist-{}", fixture.artist))
            .join("remote");
        fixture.state.metadata().images().await;
        assert_eq!(image_row(&fixture).await.unwrap().0, None, "a cached miss");
        assert!(!has_image(&fixture).await);

        set_artist_artwork(&fixture.state, "found").await;
        refresh_image(&fixture, 200, jpeg(300, 300)).await;
        let (path, fetched_at) = image_row(&fixture).await.unwrap();
        assert_eq!(path.as_deref(), Some("remote"));
        assert!(fetched_at > 1);
        assert!(has_image(&fixture).await);
        assert_eq!(std::fs::read(&file).unwrap(), jpeg(300, 300));

        refresh_image(&fixture, 500, Vec::new()).await;
        let row = image_row(&fixture).await.unwrap();
        assert_eq!(row, (Some("remote".to_owned()), 1), "retried next pass");

        refresh_image(&fixture, 200, b"<html>".to_vec()).await;
        let (path, fetched_at) = image_row(&fixture).await.unwrap();
        assert_eq!(path.as_deref(), Some("remote"));
        assert!(fetched_at > 1, "not an image is a miss, not a failure");

        set_artist_artwork(&fixture.state, "not_found").await;
        refresh_image(&fixture, 200, Vec::new()).await;
        assert!(has_image(&fixture).await);
        assert_eq!(std::fs::read(&file).unwrap(), jpeg(300, 300));
    }

    #[tokio::test]
    async fn an_image_that_cannot_be_saved_is_retried() {
        let (fixture, dir) = fixture("found").await;
        let covers = dir.join("data/cache/covers");
        std::fs::create_dir_all(&covers).unwrap();
        for folder in [
            format!("artist-{}", fixture.artist),
            fixture.album.to_string(),
        ] {
            std::fs::write(covers.join(folder), "in the way").unwrap();
        }
        let pool = fixture.state.db().pool();
        sqlx::query(
            "INSERT INTO album_artwork (album_id, path, fetched_at) VALUES (?, 'remote', 1)",
        )
        .bind(fixture.album)
        .execute(pool)
        .await
        .unwrap();

        fixture
            .state
            .connectors()
            .script_network(vec![Outcome::Found(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: jpeg(300, 300),
            })]);
        fixture.state.metadata().artwork().await;
        let album: (Option<String>, i64) =
            sqlx::query_as("SELECT path, fetched_at FROM album_artwork")
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(album, (Some("remote".to_owned()), 1), "the cover stays");

        set_artist_artwork(&fixture.state, "found").await;
        refresh_image(&fixture, 200, jpeg(300, 300)).await;
        assert_eq!(image_row(&fixture).await, None, "not a cached miss");
    }

    #[tokio::test]
    async fn images_are_looked_up_for_performers_by_their_own_isrcs() {
        let (fixture, dir) = fixture("not_found").await;
        let root = dir.child("music");
        for number in 1..=5 {
            put(
                Path::new(&root),
                &format!("{number}.flac"),
                "silence.flac",
                &[
                    (ItemKey::TrackTitle, &format!("Song {number}")),
                    (ItemKey::TrackArtist, "Artist"),
                    (ItemKey::AlbumTitle, "Album"),
                    (ItemKey::Producer, "Producer"),
                    (ItemKey::Isrc, &format!("USRC1760783{number}")),
                ],
            );
        }
        let pool = fixture.state.db().pool();
        let library: i64 = sqlx::query_scalar("SELECT id FROM libraries")
            .fetch_one(pool)
            .await
            .unwrap();
        let libraries = fixture.state.libraries();
        scan(fixture.state.db(), &libraries.get(library).await.unwrap()).await;
        sqlx::query(
            "INSERT INTO artists (id, name, musicbrainz_id, created_at, updated_at)
             VALUES (99, 'Various Artists', ?, 0, 0)",
        )
        .bind(VARIOUS_ARTISTS_MBID)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO library_artists (library_id, artist_id, role) VALUES (?, 99, 'album_artist')")
            .bind(library)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE tracks SET missing_at = 1 WHERE title IN ('Song 1', 'Song 2', 'Song 3')",
        )
        .execute(pool)
        .await
        .unwrap();
        let producers: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM library_artists WHERE role = 'producer'")
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(producers, 1);

        let rows = fixture.state.metadata().image_rows().await.unwrap();
        let names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["Artist"]);
        let mut isrcs = rows[0].isrcs.0.clone();
        isrcs.sort();
        assert_eq!(
            isrcs,
            ["USRC17607834", "USRC17607835"],
            "present tracks only"
        );

        sqlx::query("UPDATE tracks SET missing_at = NULL")
            .execute(pool)
            .await
            .unwrap();
        let rows = fixture.state.metadata().image_rows().await.unwrap();
        assert_eq!(rows[0].isrcs.0.len(), 3);
    }

    #[tokio::test]
    async fn a_throttled_image_lookup_stamps_nothing() {
        let (fixture, _dir) = fixture("not_found").await;
        set_artist_artwork(&fixture.state, "retry").await;
        fixture.state.metadata().images().await;
        assert_eq!(image_row(&fixture).await, None);
    }

    #[tokio::test]
    async fn artist_images_leave_with_the_artist_and_are_fetched_again_when_lost() {
        let (fixture, dir) = fixture("not_found").await;
        set_artist_artwork(&fixture.state, "found").await;
        refresh_image(&fixture, 200, jpeg(300, 300)).await;
        let folder = dir
            .join("data/cache/covers")
            .join(format!("artist-{}", fixture.artist));
        let artwork = fixture.state.artwork();
        assert_eq!(artwork.remove_orphans().await.unwrap(), 0);
        assert!(folder.join("remote").exists());

        let orphan = dir.join("data/cache/covers/artist-42");
        std::fs::create_dir_all(&orphan).unwrap();
        assert_eq!(artwork.remove_orphans().await.unwrap(), 1);
        assert!(!orphan.exists());

        std::fs::remove_dir_all(&folder).unwrap();
        let source = artwork.artist_image(None, fixture.artist, None).await;
        assert!(source.unwrap().is_none());
        assert_eq!(image_row(&fixture).await, None);
    }
}
