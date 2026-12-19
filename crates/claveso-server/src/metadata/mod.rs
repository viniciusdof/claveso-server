use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use claveso_connector::{
    AlbumMetadata, AlbumQuery, ArtistMetadata, ArtistQuery, ArtworkQuery, Capability, Outcome,
};
use sqlx_otel::QueryAnnotateExt as _;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::catalog::{ArtworkService, VARIOUS_ARTISTS_MBID};
use crate::connectors::{ConnectorsService, Lookup, lookup_all};
use crate::db::{Database, now_ms};
use crate::metrics::Metrics;

const INTERVAL: Duration = Duration::from_mins(10);
const BATCH: i64 = 100;
const TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const RETRY_MS: i64 = 60 * 60 * 1000;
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
        let (mut artists, mut albums, mut artwork) = (true, true, true);
        while artists || albums || artwork {
            (artists, albums, artwork) = self.round(artists, albums, artwork).await;
        }
    }

    #[tracing::instrument(name = "metadata.refresh", skip(self))]
    async fn round(&self, artists: bool, albums: bool, artwork: bool) -> (bool, bool, bool) {
        if !self.0.connectors.outbound() {
            return (false, false, false);
        }
        let artists = artists && self.artists().await;
        let albums = albums && self.albums().await;
        let artwork = artwork && self.artwork().await;
        (artists, albums, artwork)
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
                Ok(Outcome::Found(mut candidates)) => {
                    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.score));
                    candidates.truncate(5);
                    for candidate in candidates {
                        let downloaded = self
                            .0
                            .connectors
                            .download_artwork(source, &candidate.url)
                            .await;
                        let response = match downloaded {
                            Ok(Outcome::Found(response)) if response.status == 200 => response,
                            Ok(Outcome::Found(response)) if response.status == 404 => continue,
                            Ok(Outcome::RetryLater { .. } | Outcome::Unauthorized) => {
                                (transient, throttled) = (true, true);
                                continue;
                            }
                            Ok(Outcome::Failed { .. } | Outcome::Found(_)) | Err(_) => {
                                transient = true;
                                continue;
                            }
                            Ok(Outcome::NotFound) => continue,
                        };
                        if let Ok(path) = self.0.artwork.store_remote(row.id, response.body).await {
                            if let Err(err) =
                                self.store_artwork(row.id, Some(&path), now_ms()).await
                            {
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
                    if found {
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

    struct Fixture {
        state: AppState,
        user: i64,
        artist: i64,
        album: i64,
    }

    async fn fixture(artwork: &str) -> (Fixture, TempDir) {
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
            .store_remote(fixture.album, jpeg(300, 300))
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
            .store_remote(fixture.album, jpeg(300, 300))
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
}
