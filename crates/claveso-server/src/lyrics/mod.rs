mod formats;
mod lrc;

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use claveso_connector::{LyricsQuery, Outcome};
use claveso_protocol::{Lyrics, LyricsCandidate, LyricsText};
use sqlx_otel::QueryAnnotateExt as _;
use thiserror::Error;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::Instrument as _;

use crate::catalog::embedded_lyrics;
use crate::connectors::{ConnectorsService, Lookup, LyricsClaims, SecretsError, lookup_all};
use crate::db::{Database, now_ms};
use crate::library::resolve_inside;
use crate::metrics::Metrics;
use crate::settings::SettingsService;

pub use formats::parse;

const REMOTE_INTERVAL: Duration = Duration::from_mins(10);
const REMOTE_BATCH: i64 = 20;
const SHUTDOWN_WAIT: Duration = Duration::from_secs(3);
/// Below this match score a remote result is treated as not found.
const MIN_MATCH_SCORE: u8 = 70;
/// How long a picked candidate can be stored after its search.
const CANDIDATE_TTL: Duration = Duration::from_mins(10);

#[derive(Debug, Error)]
pub enum LyricsError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("lyrics i/o failed: {0}")]
    Io(#[from] std::io::Error),

    #[error("cannot read embedded lyrics: {0}")]
    Tags(#[from] lofty::error::FileParseError),

    #[error("lyrics task failed: {0}")]
    Task(#[from] tokio::task::JoinError),

    #[error("cannot sign a lyrics choice: {0}")]
    Token(#[from] SecretsError),

    #[error("{0}")]
    Rejected(String),
}

#[must_use]
pub fn is_sidecar(path: &Path) -> bool {
    sidecar_priority(path) != u8::MAX
}

#[must_use]
pub(crate) fn sidecar_priority(path: &Path) -> u8 {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("lrc") => 0,
        Some(ext) if ext.eq_ignore_ascii_case("ttml") => 1,
        Some(ext) if ext.eq_ignore_ascii_case("srt") => 2,
        Some(ext) if ext.eq_ignore_ascii_case("txt") => 3,
        _ => u8::MAX,
    }
}

#[derive(Clone)]
pub struct LyricsService(Arc<Inner>);

struct Inner {
    db: Database,
    connectors: ConnectorsService,
    settings: SettingsService,
    metrics: Metrics,
    cancel: CancellationToken,
    tasks: TaskTracker,
    /// Round-robin position, so one failing track cannot starve the rest.
    cursor: AtomicI64,
}

impl std::fmt::Debug for LyricsService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LyricsService").finish_non_exhaustive()
    }
}

impl LyricsService {
    #[must_use]
    pub fn new(
        db: Database,
        connectors: ConnectorsService,
        settings: SettingsService,
        metrics: Metrics,
    ) -> Self {
        Self(Arc::new(Inner {
            db,
            connectors,
            settings,
            metrics,
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
            cursor: AtomicI64::new(0),
        }))
    }

    /// Looks up remote lyrics that are missing locally, in the background.
    pub fn start(&self) {
        let service = self.clone();
        self.0.tasks.spawn(async move {
            let mut ticks = tokio::time::interval(REMOTE_INTERVAL);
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

    #[tracing::instrument(skip(self), fields(source, synced), err(level = "info"))]
    pub async fn lyrics(
        &self,
        viewer: Option<i64>,
        track_id: i64,
    ) -> Result<Option<Lyrics>, LyricsError> {
        let lyrics = self.find(viewer, track_id).await?;
        let span = tracing::Span::current();
        if let Some(lyrics) = &lyrics {
            let synced = matches!(lyrics.text, LyricsText::Synced { .. });
            span.record("source", lyrics.source.as_str());
            span.record("synced", synced);
        }
        self.0.metrics.lyrics(lyrics.as_ref());
        Ok(lyrics)
    }

    /// Remote candidates for a track, from every enabled lyrics source.
    #[tracing::instrument(skip(self), fields(track_id), err(level = "info"))]
    pub async fn search(
        &self,
        viewer: Option<i64>,
        track_id: i64,
    ) -> Result<Option<Vec<LyricsCandidate>>, LyricsError> {
        let Some(query) = self.query_for(viewer, track_id).await? else {
            return Ok(None);
        };
        let expires_ms = now_ms() + i64::try_from(CANDIDATE_TTL.as_millis()).unwrap_or(i64::MAX);
        let mut candidates = Vec::new();
        for connector_id in self.0.connectors.lyrics_sources() {
            let span = tracing::info_span!("lyrics.search", connector = connector_id, track_id);
            let outcome = self
                .0
                .connectors
                .search_lyrics(&connector_id, query.clone())
                .instrument(span)
                .await;
            if let Ok(found) = &outcome {
                self.0
                    .metrics
                    .lyrics_remote(&connector_id, outcome_label(found));
            }
            if let Ok(Outcome::Found(found)) = outcome {
                for candidate in found {
                    let token = self.0.connectors.sign_lyrics(&LyricsClaims {
                        track_id,
                        connector_id: connector_id.clone(),
                        remote_id: candidate.remote_id.clone(),
                        expires_ms,
                    })?;
                    candidates.push(LyricsCandidate {
                        connector_id: connector_id.clone(),
                        remote_id: candidate.remote_id,
                        title: candidate.title,
                        artist: candidate.artist,
                        synced: candidate.synced,
                        score: candidate.score,
                        token,
                    });
                }
            }
        }
        Ok(Some(candidates))
    }

    /// Fetches and stores the candidate whose search token the user picked.
    #[tracing::instrument(skip(self, token), fields(track_id), err(level = "info"))]
    pub async fn save_remote(
        &self,
        viewer: Option<i64>,
        track_id: i64,
        token: &str,
    ) -> Result<Option<Lyrics>, LyricsError> {
        let claims = self
            .0
            .connectors
            .verify_lyrics(token, now_ms())
            .map_err(|_| {
                LyricsError::Rejected("Pick a candidate from a fresh search".to_owned())
            })?;
        if claims.track_id != track_id {
            return Err(LyricsError::Rejected(
                "That search belongs to another track".to_owned(),
            ));
        }
        if self.query_for(viewer, track_id).await?.is_none() {
            return Ok(None);
        }
        let outcome = self
            .0
            .connectors
            .fetch_lyrics(&claims.connector_id, &claims.remote_id)
            .await
            .map_err(|err| LyricsError::Rejected(err.to_string()))?;
        match outcome {
            Outcome::Found(lyrics) => {
                let Some(text) = parse_blocking(&lyrics.body).await? else {
                    return Err(LyricsError::Rejected(
                        "the connector returned no usable lyrics".to_owned(),
                    ));
                };
                self.store_found(track_id, &claims.connector_id, &lyrics, viewer)
                    .await;
                Ok(Some(Lyrics {
                    source: claims.connector_id,
                    text,
                }))
            }
            Outcome::NotFound => Ok(None),
            Outcome::Unauthorized => Err(LyricsError::Rejected(
                "the connector rejected its credentials".to_owned(),
            )),
            Outcome::RetryLater { .. } => Err(LyricsError::Rejected(
                "the connector is cooling down; try again later".to_owned(),
            )),
            Outcome::Failed { reason } => Err(LyricsError::Rejected(reason)),
        }
    }

    /// Walks tracks without local lyrics until the pass ends or `lookup_all` stops it.
    pub async fn run_once(&self) {
        while self.batch().await {}
    }

    #[tracing::instrument(name = "lyrics.fetch", skip(self))]
    async fn batch(&self) -> bool {
        if !self.0.connectors.outbound() {
            return false;
        }
        let sources = self.0.connectors.lyrics_sources();
        if sources.is_empty() {
            return false;
        }
        let cutoff = self.0.settings.current().lyrics.miss_cutoff(now_ms());
        let sources_json = serde_json::Value::from(sources.clone()).to_string();
        let count = i64::try_from(sources.len()).unwrap_or(i64::MAX);
        let cursor = self.0.cursor.load(Ordering::Relaxed);
        let rows = sqlx::query!(
            r#"SELECT t.id AS "id!", t.title, t.duration_ms, al.title AS "album?",
                      (SELECT ar.name FROM track_artists ta
                         JOIN artists ar ON ar.id = ta.artist_id
                        WHERE ta.track_id = t.id AND ta.role = 'artist'
                        ORDER BY ta.position LIMIT 1) AS "artist?"
               FROM tracks t
               LEFT JOIN albums al ON al.id = t.album_id
              WHERE t.missing_at IS NULL AND t.lyrics_path IS NULL AND t.id > ?5
                AND NOT EXISTS (SELECT 1 FROM remote_lyrics r
                                 WHERE r.track_id = t.id AND r.outcome = 'found')
                AND (SELECT COUNT(*) FROM remote_lyrics r
                      WHERE r.track_id = t.id
                        AND r.connector_id IN (SELECT value FROM json_each(?1))
                        AND r.fetched_at > ?2) < ?3
              ORDER BY t.id
              LIMIT ?4"#,
            sources_json,
            cutoff,
            count,
            REMOTE_BATCH,
            cursor,
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(self.0.db.pool())
        .await;
        let rows = match rows {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(error = %err, "cannot look up tracks without lyrics");
                return false;
            }
        };
        let full = i64::try_from(rows.len()).unwrap_or(i64::MAX) >= REMOTE_BATCH;
        if !full {
            self.0.cursor.store(0, Ordering::Relaxed);
        } else if let Some(last) = rows.last() {
            self.0.cursor.store(last.id, Ordering::Relaxed);
        }
        let sources = &sources;
        lookup_all(rows, |row| async move {
            let query = LyricsQuery {
                title: row.title,
                artist: row.artist.unwrap_or_default(),
                album: row.album,
                duration_ms: row.duration_ms,
            };
            self.lookup(sources, row.id, &query, cutoff).await
        })
        .await
            && full
    }

    async fn lookup(
        &self,
        sources: &[String],
        track_id: i64,
        query: &LyricsQuery,
        cutoff: i64,
    ) -> Lookup {
        let (mut throttled, mut failed) = (false, false);
        let existing = self.existing(track_id, sources).await;
        for connector_id in sources {
            if existing
                .get(connector_id)
                .is_some_and(|(outcome, at)| outcome == "not_found" && *at > cutoff)
            {
                continue;
            }
            let span = tracing::info_span!("lyrics.fetch", connector = connector_id, track_id);
            let search = self
                .0
                .connectors
                .search_lyrics(connector_id, query.clone())
                .instrument(span.clone())
                .await;
            let candidates = match search {
                Ok(Outcome::Found(candidates)) => candidates,
                Ok(outcome) => {
                    self.0
                        .metrics
                        .lyrics_remote(connector_id, outcome_label(&outcome));
                    match outcome {
                        Outcome::NotFound => self.store_miss(track_id, connector_id).await,
                        Outcome::RetryLater { .. } | Outcome::Unauthorized => throttled = true,
                        _ => failed = true,
                    }
                    continue;
                }
                Err(err) => {
                    tracing::debug!(connector = connector_id, error = %err, "lyrics search failed");
                    self.0.metrics.lyrics_remote(connector_id, "failed");
                    failed = true;
                    continue;
                }
            };
            let Some(candidate) = candidates
                .into_iter()
                .max_by_key(|candidate| (candidate.score, candidate.synced))
            else {
                self.0.metrics.lyrics_remote(connector_id, "not_found");
                self.store_miss(track_id, connector_id).await;
                continue;
            };
            let minimum = if query.duration_ms > 0 {
                MIN_MATCH_SCORE
            } else {
                MIN_MATCH_SCORE.saturating_sub(10)
            };
            if candidate.score < minimum {
                self.0.metrics.lyrics_remote(connector_id, "not_found");
                self.store_miss(track_id, connector_id).await;
                continue;
            }
            let fetched = self
                .0
                .connectors
                .fetch_lyrics(connector_id, &candidate.remote_id)
                .instrument(span)
                .await;
            match fetched {
                Ok(Outcome::Found(lyrics)) => {
                    if parse_blocking(&lyrics.body).await.ok().flatten().is_none() {
                        self.0.metrics.lyrics_remote(connector_id, "not_found");
                        self.store_miss(track_id, connector_id).await;
                        continue;
                    }
                    self.0.metrics.lyrics_remote(connector_id, "found");
                    self.store_found(track_id, connector_id, &lyrics, None)
                        .await;
                    return Lookup::of(throttled, false);
                }
                Ok(outcome) => {
                    self.0
                        .metrics
                        .lyrics_remote(connector_id, outcome_label(&outcome));
                    match outcome {
                        Outcome::NotFound => self.store_miss(track_id, connector_id).await,
                        Outcome::RetryLater { .. } | Outcome::Unauthorized => throttled = true,
                        _ => failed = true,
                    }
                }
                Err(err) => {
                    tracing::debug!(connector = connector_id, error = %err, "lyrics fetch failed");
                    self.0.metrics.lyrics_remote(connector_id, "failed");
                    failed = true;
                }
            }
        }
        Lookup::of(throttled, failed)
    }

    async fn find(
        &self,
        viewer: Option<i64>,
        track_id: i64,
    ) -> Result<Option<Lyrics>, LyricsError> {
        let row = sqlx::query!(
            r#"SELECT t.lyrics_path, t.relative_path, l.root_path,
                      t.has_embedded_lyrics AS "has_embedded: bool"
               FROM tracks t
               JOIN libraries l ON l.id = t.library_id
               WHERE t.id = ?1 AND t.missing_at IS NULL
                 AND (?2 IS NULL OR EXISTS (SELECT 1 FROM library_permissions p
                                            WHERE p.library_id = t.library_id AND p.user_id = ?2))"#,
            track_id,
            viewer,
        )
        .with_operation("SELECT", "tracks")
        .fetch_optional(self.0.db.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let mut local = Vec::new();
        if let Some(lyrics_path) = row.lyrics_path {
            local.push(lyrics_path);
        }
        if row.has_embedded && !local.contains(&row.relative_path) {
            local.push(row.relative_path.clone());
        }
        for relative in local {
            let embedded = relative == row.relative_path;
            let source = if embedded { "embedded" } else { "sidecar" };
            match read_local(&row.root_path, &relative, embedded, source).await {
                Ok(Some(text)) => {
                    return Ok(Some(Lyrics {
                        source: source.to_owned(),
                        text,
                    }));
                }
                Ok(None) => {}
                Err(err @ LyricsError::Task(_)) => return Err(err),
                Err(err) => {
                    tracing::warn!(track_id, source, error = %err, "cannot read local lyrics");
                }
            }
        }
        self.cached(track_id).await
    }

    async fn cached(&self, track_id: i64) -> Result<Option<Lyrics>, LyricsError> {
        let row = sqlx::query!(
            r#"SELECT connector_id, body FROM remote_lyrics
               WHERE track_id = ?1 AND outcome = 'found' AND body IS NOT NULL
               ORDER BY fetched_at DESC LIMIT 1"#,
            track_id,
        )
        .with_operation("SELECT", "remote_lyrics")
        .fetch_optional(self.0.db.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let Some(body) = row.body else {
            return Ok(None);
        };
        Ok(parse_blocking(&body).await?.map(|text| Lyrics {
            source: row.connector_id,
            text,
        }))
    }

    async fn query_for(
        &self,
        viewer: Option<i64>,
        track_id: i64,
    ) -> Result<Option<LyricsQuery>, sqlx::Error> {
        let row = sqlx::query!(
            r#"SELECT t.title, t.duration_ms, al.title AS "album?",
                      (SELECT ar.name FROM track_artists ta
                         JOIN artists ar ON ar.id = ta.artist_id
                        WHERE ta.track_id = t.id AND ta.role = 'artist'
                        ORDER BY ta.position LIMIT 1) AS "artist?"
               FROM tracks t
               JOIN libraries l ON l.id = t.library_id
               LEFT JOIN albums al ON al.id = t.album_id
              WHERE t.id = ?1 AND t.missing_at IS NULL
                AND (?2 IS NULL OR EXISTS (SELECT 1 FROM library_permissions p
                                           WHERE p.library_id = t.library_id AND p.user_id = ?2))"#,
            track_id,
            viewer,
        )
        .with_operation("SELECT", "tracks")
        .fetch_optional(self.0.db.pool())
        .await?;
        Ok(row.map(|row| LyricsQuery {
            title: row.title,
            artist: row.artist.unwrap_or_default(),
            album: row.album,
            duration_ms: row.duration_ms,
        }))
    }

    async fn existing(&self, track_id: i64, sources: &[String]) -> HashMap<String, (String, i64)> {
        let ids = serde_json::Value::from(sources.to_vec()).to_string();
        let rows = sqlx::query!(
            "SELECT connector_id, outcome, fetched_at FROM remote_lyrics
             WHERE track_id = ?1 AND connector_id IN (SELECT value FROM json_each(?2))",
            track_id,
            ids,
        )
        .with_operation("SELECT", "remote_lyrics")
        .fetch_all(self.0.db.pool())
        .await;
        match rows {
            Ok(rows) => rows
                .into_iter()
                .map(|row| (row.connector_id, (row.outcome, row.fetched_at)))
                .collect(),
            Err(err) => {
                tracing::warn!(error = %err, "cannot read cached lyrics");
                HashMap::new()
            }
        }
    }

    async fn store_found(
        &self,
        track_id: i64,
        connector_id: &str,
        lyrics: &claveso_connector::Lyrics,
        saved_by: Option<i64>,
    ) {
        if let Err(err) = sqlx::query!(
            "INSERT INTO remote_lyrics
               (track_id, connector_id, outcome, body, fetched_at, saved_by)
             VALUES (?1, ?2, 'found', ?3, ?4, ?5)
             ON CONFLICT (track_id, connector_id) DO UPDATE SET
               outcome = 'found', body = excluded.body,
               fetched_at = excluded.fetched_at, saved_by = excluded.saved_by",
            track_id,
            connector_id,
            lyrics.body,
            now_ms(),
            saved_by,
        )
        .with_operation("INSERT", "remote_lyrics")
        .execute(self.0.db.pool())
        .await
        {
            tracing::warn!(connector = connector_id, error = %err, "cannot cache remote lyrics");
        }
    }

    /// Forgets every cached remote result for one track, so the next pass searches again.
    pub async fn reset_remote(&self, track_id: i64) -> Result<(), LyricsError> {
        sqlx::query!("DELETE FROM remote_lyrics WHERE track_id = ?", track_id)
            .with_operation("DELETE", "remote_lyrics")
            .execute(self.0.db.pool())
            .await?;
        Ok(())
    }

    async fn store_miss(&self, track_id: i64, connector_id: &str) {
        if let Err(err) = sqlx::query!(
            "INSERT INTO remote_lyrics
               (track_id, connector_id, outcome, body, fetched_at)
             VALUES (?1, ?2, 'not_found', NULL, ?3)
             ON CONFLICT (track_id, connector_id) DO UPDATE SET
               outcome = 'not_found', body = NULL, fetched_at = excluded.fetched_at",
            track_id,
            connector_id,
            now_ms(),
        )
        .with_operation("INSERT", "remote_lyrics")
        .execute(self.0.db.pool())
        .await
        {
            tracing::warn!(connector = connector_id, error = %err, "cannot cache a lyrics miss");
        }
    }
}

fn outcome_label<T>(outcome: &Outcome<T>) -> &'static str {
    match outcome {
        Outcome::Found(_) => "found",
        Outcome::NotFound => "not_found",
        Outcome::RetryLater { .. } => "retry_later",
        Outcome::Unauthorized => "unauthorized",
        Outcome::Failed { .. } => "failed",
    }
}

async fn read_local(
    root: &str,
    relative: &str,
    embedded: bool,
    source: &'static str,
) -> Result<Option<LyricsText>, LyricsError> {
    let Some(path) = resolve_inside(Path::new(root), relative).await? else {
        return Ok(None);
    };
    let span = tracing::info_span!("lyrics.read", source);
    tokio::task::spawn_blocking(move || {
        span.in_scope(|| read(path, embedded).map(|text| text.as_deref().and_then(parse)))
    })
    .await?
}

async fn parse_blocking(body: &str) -> Result<Option<LyricsText>, LyricsError> {
    if body.len() > lrc::MAX_INPUT_BYTES {
        return Ok(None);
    }
    let body = body.to_owned();
    let span = tracing::info_span!("lyrics.parse", bytes = body.len());
    Ok(tokio::task::spawn_blocking(move || span.in_scope(|| parse(&body))).await?)
}

fn read(path: PathBuf, embedded: bool) -> Result<Option<String>, LyricsError> {
    if embedded {
        return Ok(embedded_lyrics(&path)?);
    }
    let mut bytes = Vec::new();
    // One byte past the cap, so an oversized file is rejected instead of cut mid-line.
    std::fs::File::open(path)?
        .take(lrc::MAX_INPUT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(Some(decode(bytes)))
}

/// Files that are not UTF-8 are almost always Latin-1 or Windows-1252.
fn decode(bytes: Vec<u8>) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16(rest, false);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(rest, true);
    }
    String::from_utf8(bytes)
        .unwrap_or_else(|err| err.into_bytes().into_iter().map(char::from).collect())
}

fn decode_utf16(bytes: &[u8], big_endian: bool) -> String {
    let (chunks, rest) = bytes.as_chunks::<2>();
    let units = chunks.iter().map(|&[first, second]| {
        let pair = [first, second];
        if big_endian {
            u16::from_be_bytes(pair)
        } else {
            u16::from_le_bytes(pair)
        }
    });
    let mut out = String::with_capacity(bytes.len());
    out.extend(char::decode_utf16(units).map(|character| character.unwrap_or('\u{FFFD}')));
    if !rest.is_empty() {
        out.push('\u{FFFD}');
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use lofty::prelude::ItemKey;

    use super::*;
    use crate::config::Config;
    use crate::settings::Settings;
    use crate::state::AppState;
    use crate::testing::{TempDir, put, scan};

    #[test]
    fn sidecars_accept_four_formats_in_priority_order_and_latin1_is_decoded() {
        for (file, priority) in [
            ("a/Song.LRC", 0),
            ("b.ttml", 1),
            ("c.SRT", 2),
            ("d.txt", 3),
            ("e.TXT", 3),
        ] {
            let path = Path::new(file);
            assert!(is_sidecar(path), "{file}");
            assert_eq!(sidecar_priority(path), priority, "{file}");
        }
        assert!(!is_sidecar(Path::new("a/song.vtt")) && !is_sidecar(Path::new("lrc")));
        assert_eq!(decode("Coração".as_bytes().to_vec()), "Coração");
        assert_eq!(decode(b"Cora\xe7\xe3o".to_vec()), "Coração");
        let mut little = vec![0xFF, 0xFE];
        little.extend("Coração".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(decode(little), "Coração");
        let mut big = vec![0xFE, 0xFF];
        big.extend("Coração".encode_utf16().flat_map(u16::to_be_bytes));
        assert_eq!(decode(big), "Coração");
    }

    struct Fixture {
        state: AppState,
        user: i64,
        track: i64,
        _dir: TempDir,
    }

    async fn fixture() -> Fixture {
        let dir = TempDir::new();
        let state = AppState::new(
            Config::default(),
            Settings::default(),
            Database::open_in_memory().await.unwrap(),
        );
        state.connectors().init_secrets(Path::new(dir.path()));
        state.connectors().reload().await.unwrap();
        state.connectors().set_enabled("fake", true).await.unwrap();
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
            &[(ItemKey::TrackTitle, "One")],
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
        let track = sqlx::query_scalar("SELECT id FROM tracks")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        Fixture {
            state,
            user,
            track,
            _dir: dir,
        }
    }

    async fn set_lyrics(state: &AppState, outcome: &str) {
        let mut config = serde_json::Map::new();
        config.insert("lyrics".to_owned(), serde_json::json!(outcome));
        state
            .connectors()
            .set_server_config("fake", &config)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_found_result_is_cached_and_served_with_attribution() {
        let fixture = fixture().await;
        set_lyrics(&fixture.state, "found").await;
        fixture.state.lyrics().run_once().await;

        let text = fixture
            .state
            .lyrics()
            .lyrics(Some(fixture.user), fixture.track)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(text.source, "fake");
        assert!(matches!(text.text, LyricsText::Synced { .. }));

        let stored: (String, String) =
            sqlx::query_as("SELECT outcome, connector_id FROM remote_lyrics")
                .fetch_one(fixture.state.db().pool())
                .await
                .unwrap();
        assert_eq!(stored, ("found".to_owned(), "fake".to_owned()));
    }

    #[tokio::test]
    async fn a_miss_is_cached_and_not_retried_before_its_ttl() {
        let fixture = fixture().await;
        set_lyrics(&fixture.state, "not_found").await;
        fixture.state.lyrics().run_once().await;

        let first: (String, i64) = sqlx::query_as("SELECT outcome, fetched_at FROM remote_lyrics")
            .fetch_one(fixture.state.db().pool())
            .await
            .unwrap();
        assert_eq!(first.0, "not_found");

        fixture.state.lyrics().run_once().await;
        let second: i64 = sqlx::query_scalar("SELECT fetched_at FROM remote_lyrics")
            .fetch_one(fixture.state.db().pool())
            .await
            .unwrap();
        assert_eq!(first.1, second, "a fresh miss is not searched again");
    }

    async fn add_tracks(state: &AppState, count: i64) {
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
             INSERT INTO tracks (id, library_id, relative_path, title, duration_ms, format,
                                 file_size_bytes, file_modified_at, pid, created_at, updated_at)
             SELECT 1000000 + i, (SELECT id FROM libraries), 'extra/' || i || '.flac',
                    'Extra ' || i, 200000, 'flac', 1, 0, 'extra-' || i, 0, 0
             FROM n",
        )
        .bind(count)
        .execute(state.db().pool())
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_run_walks_every_batch_of_a_pass() {
        let fixture = fixture().await;
        add_tracks(&fixture.state, 2 * REMOTE_BATCH + 5).await;
        set_lyrics(&fixture.state, "found").await;
        fixture.state.lyrics().run_once().await;

        let found: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM remote_lyrics")
            .fetch_one(fixture.state.db().pool())
            .await
            .unwrap();
        assert_eq!(found, 2 * REMOTE_BATCH + 6);
        assert_eq!(fixture.state.lyrics().0.cursor.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_throttled_or_broken_connector_ends_the_run() {
        for outcome in ["retry", "failed"] {
            let fixture = fixture().await;
            add_tracks(&fixture.state, 2 * REMOTE_BATCH + 5).await;
            set_lyrics(&fixture.state, outcome).await;
            fixture.state.lyrics().run_once().await;

            assert_eq!(
                fixture.state.lyrics().0.cursor.load(Ordering::Relaxed),
                1_000_000 + REMOTE_BATCH,
                "{outcome}: stopped after the first batch"
            );
        }
    }

    #[tokio::test]
    async fn a_retry_later_leaves_no_cache_row() {
        let fixture = fixture().await;
        set_lyrics(&fixture.state, "retry").await;
        fixture.state.lyrics().run_once().await;

        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM remote_lyrics")
            .fetch_one(fixture.state.db().pool())
            .await
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[tokio::test]
    async fn a_manual_search_lists_candidates_and_hides_other_libraries() {
        let fixture = fixture().await;
        set_lyrics(&fixture.state, "found").await;

        let found = fixture
            .state
            .lyrics()
            .search(Some(fixture.user), fixture.track)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].connector_id, "fake");
        assert_eq!(found[0].remote_id, "fake-1");
        assert!(found[0].synced);

        let outsider = fixture
            .state
            .auth()
            .create_user("bob", "password1", false)
            .await
            .unwrap();
        assert!(
            fixture
                .state
                .lyrics()
                .search(Some(outsider), fixture.track)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_far_off_match_is_not_cached() {
        let fixture = fixture().await;
        set_lyrics(&fixture.state, "low_score").await;
        fixture.state.lyrics().run_once().await;

        let row: (String, Option<String>) =
            sqlx::query_as("SELECT outcome, body FROM remote_lyrics")
                .fetch_one(fixture.state.db().pool())
                .await
                .unwrap();
        assert_eq!(row, ("not_found".to_owned(), None));
    }

    async fn first_token(fixture: &Fixture) -> String {
        fixture
            .state
            .lyrics()
            .search(Some(fixture.user), fixture.track)
            .await
            .unwrap()
            .unwrap()[0]
            .token
            .clone()
    }

    #[tokio::test]
    async fn a_hostile_remote_body_is_never_stored() {
        let fixture = fixture().await;
        set_lyrics(&fixture.state, "hostile").await;
        fixture.state.lyrics().run_once().await;

        let row: (String, Option<String>) =
            sqlx::query_as("SELECT outcome, body FROM remote_lyrics")
                .fetch_one(fixture.state.db().pool())
                .await
                .unwrap();
        assert_eq!(row, ("not_found".to_owned(), None));
        let token = first_token(&fixture).await;
        assert!(matches!(
            fixture
                .state
                .lyrics()
                .save_remote(Some(fixture.user), fixture.track, &token)
                .await,
            Err(LyricsError::Rejected(_))
        ));
    }

    #[tokio::test]
    async fn an_oversized_sidecar_is_ignored_and_tags_fill_in() {
        let fixture = fixture().await;
        let sidecar = format!("{}\n", "a".repeat(1000)).repeat(600);
        let root: String = sqlx::query_scalar("SELECT root_path FROM libraries")
            .fetch_one(fixture.state.db().pool())
            .await
            .unwrap();
        std::fs::write(Path::new(&root).join("a.lrc"), sidecar).unwrap();
        let id = fixture.state.libraries().list().await.unwrap()[0].id;
        let library = fixture.state.libraries().get(id).await.unwrap();
        scan(fixture.state.db(), &library).await;

        let path: Option<String> = sqlx::query_scalar("SELECT lyrics_path FROM tracks")
            .fetch_one(fixture.state.db().pool())
            .await
            .unwrap();
        assert_eq!(path.as_deref(), Some("a.lrc"));
        let lyrics = || {
            fixture
                .state
                .lyrics()
                .lyrics(Some(fixture.user), fixture.track)
        };
        assert!(lyrics().await.unwrap().is_none());

        put(
            Path::new(&root),
            "a.flac",
            "silence.flac",
            &[
                (ItemKey::TrackTitle, "One"),
                (ItemKey::Lyrics, "[00:01.00]Embedded"),
            ],
        );
        scan(fixture.state.db(), &library).await;
        let found = lyrics().await.unwrap().unwrap();
        assert_eq!(
            found.source, "embedded",
            "a rejected sidecar falls back to tags"
        );
    }

    #[tokio::test]
    async fn a_file_that_turns_unreadable_has_no_lyrics_instead_of_an_error() {
        let fixture = fixture().await;
        let root: String = sqlx::query_scalar("SELECT root_path FROM libraries")
            .fetch_one(fixture.state.db().pool())
            .await
            .unwrap();
        let file = Path::new(&root).join("a.flac");
        put(
            Path::new(&root),
            "a.flac",
            "silence.flac",
            &[
                (ItemKey::TrackTitle, "One"),
                (ItemKey::Lyrics, "[00:01.00]Embedded"),
            ],
        );
        let id = fixture.state.libraries().list().await.unwrap()[0].id;
        let library = fixture.state.libraries().get(id).await.unwrap();
        scan(fixture.state.db(), &library).await;
        let lyrics = || {
            fixture
                .state
                .lyrics()
                .lyrics(Some(fixture.user), fixture.track)
        };
        assert_eq!(lyrics().await.unwrap().unwrap().source, "embedded");

        std::fs::write(&file, b"not audio").unwrap();
        assert!(lyrics().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_manual_pick_is_stored_and_served_but_not_for_outsiders() {
        let fixture = fixture().await;
        set_lyrics(&fixture.state, "found").await;

        let token = first_token(&fixture).await;
        let saved = fixture
            .state
            .lyrics()
            .save_remote(Some(fixture.user), fixture.track, &token)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.source, "fake");
        let served = fixture
            .state
            .lyrics()
            .lyrics(Some(fixture.user), fixture.track)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(served.source, "fake");

        let outsider = fixture
            .state
            .auth()
            .create_user("bob", "password1", false)
            .await
            .unwrap();
        assert!(
            fixture
                .state
                .lyrics()
                .save_remote(Some(outsider), fixture.track, &token)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_lyrics_choice_only_saves_the_track_it_was_searched_for() {
        let fixture = fixture().await;
        set_lyrics(&fixture.state, "found").await;
        let token = first_token(&fixture).await;

        assert!(matches!(
            fixture
                .state
                .lyrics()
                .save_remote(Some(fixture.user), fixture.track + 1, &token)
                .await,
            Err(LyricsError::Rejected(_))
        ));
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM remote_lyrics")
            .fetch_one(fixture.state.db().pool())
            .await
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[tokio::test]
    async fn a_forged_or_expired_choice_is_refused() {
        let fixture = fixture().await;
        set_lyrics(&fixture.state, "found").await;
        for token in [
            "not.a.token".to_owned(),
            fixture
                .state
                .connectors()
                .sign_lyrics(&LyricsClaims {
                    track_id: fixture.track,
                    connector_id: "fake".to_owned(),
                    remote_id: "fake-1".to_owned(),
                    expires_ms: now_ms() - 1,
                })
                .unwrap(),
        ] {
            assert!(matches!(
                fixture
                    .state
                    .lyrics()
                    .save_remote(Some(fixture.user), fixture.track, &token)
                    .await,
                Err(LyricsError::Rejected(_))
            ));
        }
    }

    #[tokio::test]
    async fn a_manual_pick_records_who_saved_it_and_admins_can_reset_it() {
        let fixture = fixture().await;
        set_lyrics(&fixture.state, "found").await;
        let token = first_token(&fixture).await;
        fixture
            .state
            .lyrics()
            .save_remote(Some(fixture.user), fixture.track, &token)
            .await
            .unwrap()
            .unwrap();

        let saved_by: Option<i64> = sqlx::query_scalar("SELECT saved_by FROM remote_lyrics")
            .fetch_one(fixture.state.db().pool())
            .await
            .unwrap();
        assert_eq!(saved_by, Some(fixture.user));

        fixture
            .state
            .lyrics()
            .reset_remote(fixture.track)
            .await
            .unwrap();
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM remote_lyrics")
            .fetch_one(fixture.state.db().pool())
            .await
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[tokio::test]
    async fn sidecar_formats_are_served_and_lrc_wins_over_the_others() {
        let fixture = fixture().await;
        let root: String = sqlx::query_scalar("SELECT root_path FROM libraries")
            .fetch_one(fixture.state.db().pool())
            .await
            .unwrap();
        let dir = Path::new(&root);
        let id = fixture.state.libraries().list().await.unwrap()[0].id;
        let library = fixture.state.libraries().get(id).await.unwrap();
        let lyrics = || {
            fixture
                .state
                .lyrics()
                .lyrics(Some(fixture.user), fixture.track)
        };

        std::fs::write(dir.join("a.txt"), "From txt\n\nSecond").unwrap();
        scan(fixture.state.db(), &library).await;
        assert_eq!(
            lyrics().await.unwrap().unwrap().text,
            LyricsText::Plain {
                lines: vec!["From txt".to_owned(), String::new(), "Second".to_owned()]
            }
        );

        std::fs::write(
            dir.join("a.srt"),
            "1\n00:00:01,000 --> 00:00:03,000\nFrom srt\n",
        )
        .unwrap();
        scan(fixture.state.db(), &library).await;
        assert_eq!(
            lyrics().await.unwrap().unwrap().text,
            LyricsText::Synced {
                lines: vec![claveso_protocol::SyncedLine {
                    start_ms: 1_000,
                    text: "From srt".to_owned(),
                }]
            }
        );

        std::fs::write(
            dir.join("a.ttml"),
            "<tt><body><p begin=\"00:00:02.000\">From ttml</p></body></tt>",
        )
        .unwrap();
        scan(fixture.state.db(), &library).await;
        assert_eq!(
            lyrics().await.unwrap().unwrap().text,
            LyricsText::Synced {
                lines: vec![claveso_protocol::SyncedLine {
                    start_ms: 2_000,
                    text: "From ttml".to_owned(),
                }]
            }
        );

        std::fs::write(dir.join("a.lrc"), "[00:03.00]From lrc\n").unwrap();
        scan(fixture.state.db(), &library).await;
        assert_eq!(
            lyrics().await.unwrap().unwrap().text,
            LyricsText::Synced {
                lines: vec![claveso_protocol::SyncedLine {
                    start_ms: 3_000,
                    text: "From lrc".to_owned(),
                }]
            }
        );
    }
}
