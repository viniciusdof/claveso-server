#![allow(
    clippy::too_many_lines,
    reason = "the drain loop reads as one transaction through the outbox states"
)]

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use claveso_connector::{Account, Listen, NowPlaying, Outcome, TrackRef};
use claveso_protocol::{HistoryKind, ListenRule, UserListenRule};
use sqlx_otel::QueryAnnotateExt as _;
use thiserror::Error;
use tokio::sync::{Notify, broadcast};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::Instrument as _;

use crate::connect::StartedTrack;
use crate::connectors::ConnectorsService;
use crate::db::{Database, now_ms};
use crate::metrics::Metrics;
use crate::settings::SettingsService;

const DRAIN_INTERVAL: Duration = Duration::from_secs(10);
const BATCH: i64 = 50;
const MAX_ATTEMPTS: i64 = 8;
const STALE_AFTER_MS: i64 = 30 * 24 * 60 * 60 * 1_000;
const EXPIRE_BATCH: i64 = 1_000;
const SHUTDOWN_WAIT: Duration = Duration::from_secs(3);

#[derive(Debug, Error)]
pub enum ListensError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("{0}")]
    Invalid(&'static str),
}

/// Whether a play counts as a listen under `rule`.
#[must_use]
pub fn is_listen(kind: HistoryKind, listened_ms: i64, duration_ms: i64, rule: &ListenRule) -> bool {
    if kind == HistoryKind::Skip || duration_ms < i64::from(rule.min_track_ms) {
        return false;
    }
    let cap = if rule.max_ms == 0 {
        duration_ms
    } else {
        duration_ms.min(i64::from(rule.max_ms))
    };
    let needed = duration_ms.saturating_mul(i64::from(rule.percent)) / 100;
    listened_ms >= needed.min(cap)
}

/// Exponential backoff with jitter, capped at one hour.
fn has_artist_and_title(track: &TrackRef) -> bool {
    !track.artist.trim().is_empty() && !track.title.trim().is_empty()
}

fn backoff_ms(attempts: u32, jitter: u64) -> i64 {
    let base = 30_000_u64
        .saturating_mul(1_u64 << attempts.min(7))
        .min(3_600_000);
    let delay = base + jitter % (base / 2 + 1);
    i64::try_from(delay).unwrap_or(i64::MAX)
}

#[derive(Clone)]
pub struct ListensService(Arc<Inner>);

struct Inner {
    db: Database,
    connectors: ConnectorsService,
    settings: SettingsService,
    metrics: Metrics,
    cancel: CancellationToken,
    tasks: TaskTracker,
    wake: Notify,
    playing: Mutex<HashMap<i64, Playing>>,
    playing_wake: Notify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Playing {
    track_id: i64,
    started_at_ms: i64,
}

impl std::fmt::Debug for ListensService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListensService").finish_non_exhaustive()
    }
}

struct Pending {
    id: i64,
    attempts: i64,
    listen: Listen,
}

impl ListensService {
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
            wake: Notify::new(),
            playing: Mutex::new(HashMap::new()),
            playing_wake: Notify::new(),
        }))
    }

    pub fn wake(&self) {
        self.0.wake.notify_one();
    }

    /// Enabled connectors that can receive listens, or none when outbound is off.
    #[must_use]
    pub fn listen_ids(&self) -> Vec<String> {
        if !self.0.connectors.outbound() {
            return Vec::new();
        }
        self.0.connectors.listen_connectors()
    }

    fn server_rule(&self) -> ListenRule {
        let settings = self.0.settings.current();
        ListenRule {
            min_track_ms: settings.listens.min_track_ms,
            percent: settings.listens.percent,
            max_ms: settings.listens.max_ms,
        }
    }

    #[tracing::instrument(skip_all, fields(user_id), err(level = "info"))]
    pub async fn rule(&self, user_id: i64) -> Result<UserListenRule, ListensError> {
        let row = sqlx::query!(
            "SELECT listen_min_track_ms, listen_percent, listen_max_ms
             FROM users WHERE id = ?1",
            user_id,
        )
        .with_operation("SELECT", "users")
        .fetch_one(self.0.db.pool())
        .await?;
        let server = self.server_rule();
        let pick = |stored: Option<i64>, default: u32| {
            stored
                .and_then(|value| u32::try_from(value).ok())
                .unwrap_or(default)
        };
        Ok(UserListenRule {
            rule: ListenRule {
                min_track_ms: pick(row.listen_min_track_ms, server.min_track_ms),
                percent: pick(row.listen_percent, server.percent),
                max_ms: pick(row.listen_max_ms, server.max_ms),
            },
            server,
            custom: row.listen_min_track_ms.is_some()
                || row.listen_percent.is_some()
                || row.listen_max_ms.is_some(),
        })
    }

    pub async fn effective_rule(&self, user_id: i64) -> Result<ListenRule, ListensError> {
        Ok(self.rule(user_id).await?.rule)
    }

    #[tracing::instrument(skip_all, fields(user_id), err(level = "info"))]
    pub async fn set_rule(
        &self,
        user_id: i64,
        rule: Option<ListenRule>,
    ) -> Result<UserListenRule, ListensError> {
        if let Some(rule) = rule {
            if !(1..=100).contains(&rule.percent) {
                return Err(ListensError::Invalid("the share must be 1 to 100 percent"));
            }
            if rule.max_ms != 0 && rule.max_ms < rule.min_track_ms {
                return Err(ListensError::Invalid(
                    "the cap must be at least the shortest track, or 0",
                ));
            }
            sqlx::query!(
                "UPDATE users SET listen_min_track_ms = ?2, listen_percent = ?3,
                                  listen_max_ms = ?4, updated_at = ?5
                 WHERE id = ?1",
                user_id,
                i64::from(rule.min_track_ms),
                i64::from(rule.percent),
                i64::from(rule.max_ms),
                now_ms(),
            )
            .with_operation("UPDATE", "users")
            .execute(self.0.db.pool())
            .await?;
        } else {
            sqlx::query!(
                "UPDATE users SET listen_min_track_ms = NULL, listen_percent = NULL,
                                  listen_max_ms = NULL, updated_at = ?2
                 WHERE id = ?1",
                user_id,
                now_ms(),
            )
            .with_operation("UPDATE", "users")
            .execute(self.0.db.pool())
            .await?;
        }
        self.rule(user_id).await
    }

    #[tracing::instrument(skip_all, err(level = "info"))]
    pub async fn queue_depths(&self) -> Result<HashMap<String, i64>, sqlx::Error> {
        Ok(sqlx::query!(
            r#"SELECT connector_id, COUNT(*) AS "count!: i64"
               FROM listen_outbox GROUP BY connector_id"#
        )
        .with_operation("SELECT", "listen_outbox")
        .fetch_all(self.0.db.pool())
        .await?
        .into_iter()
        .map(|row| (row.connector_id, row.count))
        .collect())
    }

    /// Drains due rows, then reports now-playing events, until shutdown.
    pub fn start(&self, started: broadcast::Receiver<StartedTrack>) {
        let worker = self.clone();
        self.0
            .tasks
            .spawn(async move { worker.now_playing().await });
        let service = self.clone();
        self.0.tasks.spawn(async move {
            let mut ticks = tokio::time::interval(DRAIN_INTERVAL);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
            let mut started = started;
            let mut listening = true;
            loop {
                tokio::select! {
                    _ = ticks.tick() => service.drain().await,
                    () = service.0.wake.notified() => service.drain().await,
                    event = started.recv(), if listening => {
                        match event {
                            Ok(event) => service.queue_now_playing(&event),
                            Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(broadcast::error::RecvError::Closed) => listening = false,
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

    #[tracing::instrument(name = "listen_outbox.drain", skip_all)]
    pub async fn drain(&self) {
        if !self.0.connectors.outbound() {
            return;
        }
        let mut tasks = tokio::task::JoinSet::new();
        for connector_id in self.0.connectors.listen_connectors() {
            let service = self.clone();
            tasks.spawn(async move {
                service.drain_connector(&connector_id).await;
                service.record_queued(&connector_id).await;
            });
        }
        while tasks.join_next().await.is_some() {}
    }

    #[tracing::instrument(name = "listen_outbox.expire", skip_all)]
    pub async fn expire_stale(&self) -> Result<u64, ListensError> {
        let cutoff = now_ms().saturating_sub(STALE_AFTER_MS);
        let mut total = 0;
        loop {
            let deleted = sqlx::query!(
                "DELETE FROM listen_outbox
                 WHERE history_entry_id IN (
                   SELECT o.history_entry_id FROM listen_outbox o
                   JOIN history_entries h ON h.id = o.history_entry_id
                   WHERE h.started_at < ? LIMIT ?)",
                cutoff,
                EXPIRE_BATCH,
            )
            .with_operation("DELETE", "listen_outbox")
            .execute(self.0.db.pool())
            .await?
            .rows_affected();
            total += deleted;
            if deleted == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        Ok(total)
    }

    async fn record_queued(&self, connector_id: &str) {
        let queued = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!: i64" FROM listen_outbox WHERE connector_id = ?"#,
            connector_id,
        )
        .with_operation("SELECT", "listen_outbox")
        .fetch_one(self.0.db.pool())
        .await
        .unwrap_or(0);
        self.0
            .metrics
            .listen_queued(connector_id, u64::try_from(queued).unwrap_or(0));
    }

    async fn drain_connector(&self, connector_id: &str) {
        let rows = sqlx::query!(
            r#"SELECT o.history_entry_id AS "history_entry_id!", o.user_id AS "user_id!",
                      o.attempts AS "attempts!", h.started_at AS "started_at!",
                      h.listened_ms AS "listened_ms!", t.title AS "title?",
                      t.duration_ms AS "duration_ms?", t.isrc AS "isrc?",
                      t.musicbrainz_recording_id AS "musicbrainz_recording_id?",
                      t.track_number AS "track_number?", al.title AS "album?",
                      (SELECT ar.name FROM track_artists ta
                         JOIN artists ar ON ar.id = ta.artist_id
                        WHERE ta.track_id = t.id AND ta.role = 'artist'
                        ORDER BY ta.position LIMIT 1) AS "artist?"
               FROM listen_outbox o
               JOIN history_entries h ON h.id = o.history_entry_id
               JOIN connector_accounts a
                 ON a.user_id = o.user_id AND a.connector_id = o.connector_id
               LEFT JOIN tracks t ON t.id = h.track_id
               LEFT JOIN albums al ON al.id = t.album_id
              WHERE o.connector_id = ?1 AND o.next_attempt_at <= ?2
                AND a.status = 'linked' AND a.send_listens = 1
              ORDER BY o.next_attempt_at, o.history_entry_id
              LIMIT ?3"#,
            connector_id,
            now_ms(),
            BATCH,
        )
        .with_operation("SELECT", "listen_outbox")
        .fetch_all(self.0.db.pool())
        .await;
        let rows = match rows {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(connector = connector_id, error = %err, "cannot read the listen outbox");
                return;
            }
        };

        let mut groups: BTreeMap<i64, Vec<Pending>> = BTreeMap::new();
        let mut missing = Vec::new();
        let mut incomplete = Vec::new();
        for row in rows {
            let Some(title) = row.title else {
                missing.push(row.history_entry_id);
                continue;
            };
            let listen = Listen {
                track: TrackRef {
                    title,
                    artist: row.artist.unwrap_or_default(),
                    album: row.album,
                    duration_ms: row.duration_ms.unwrap_or_default(),
                    musicbrainz_recording_id: row.musicbrainz_recording_id,
                    isrc: row.isrc,
                    track_number: row
                        .track_number
                        .and_then(|number| u32::try_from(number).ok()),
                },
                listened_at_ms: row.started_at,
                listened_ms: row.listened_ms,
            };
            if !has_artist_and_title(&listen.track) {
                incomplete.push(row.history_entry_id);
                continue;
            }
            groups.entry(row.user_id).or_default().push(Pending {
                id: row.history_entry_id,
                attempts: row.attempts,
                listen,
            });
        }
        if !missing.is_empty() {
            self.0
                .metrics
                .listen_dropped(connector_id, "track_missing", missing.len() as u64);
            self.delete(connector_id, &missing).await;
        }
        if !incomplete.is_empty() {
            self.0
                .metrics
                .listen_dropped(connector_id, "incomplete", incomplete.len() as u64);
            self.delete(connector_id, &incomplete).await;
        }

        for (user_id, pending) in groups {
            let Some(account) = self.account(user_id, connector_id).await else {
                continue;
            };
            let listens: Vec<Listen> = pending.iter().map(|row| row.listen.clone()).collect();
            let rows = u64::try_from(listens.len()).unwrap_or(u64::MAX);
            match self
                .0
                .connectors
                .submit_listens(connector_id, &account, &listens)
                .await
            {
                Ok(Outcome::Found(report)) => {
                    self.0.metrics.listen_submitted(
                        connector_id,
                        "accepted",
                        u64::try_from(report.accepted).unwrap_or(u64::MAX),
                    );
                    if report.rejected > 0 {
                        self.0.metrics.listen_dropped(
                            connector_id,
                            "rejected",
                            u64::try_from(report.rejected).unwrap_or(u64::MAX),
                        );
                    }
                    let ids: Vec<i64> = pending.iter().map(|row| row.id).collect();
                    self.delete(connector_id, &ids).await;
                }
                Ok(Outcome::RetryLater { after_secs }) => {
                    self.0
                        .metrics
                        .listen_submitted(connector_id, "retry_later", rows);
                    let at = now_ms().saturating_add(
                        i64::try_from(after_secs).unwrap_or(i64::MAX / 1000) * 1000,
                    );
                    self.defer(connector_id, &pending, at).await;
                }
                Ok(Outcome::Unauthorized) => {
                    self.0
                        .metrics
                        .listen_submitted(connector_id, "unauthorized", rows);
                    if let Err(err) = self
                        .0
                        .connectors
                        .mark_needs_relink(
                            user_id,
                            connector_id,
                            "the service rejected the credentials",
                        )
                        .await
                    {
                        tracing::warn!(connector = connector_id, user_id, error = %err, "cannot pause a broken account");
                    }
                }
                Ok(Outcome::Failed { reason }) => {
                    self.0
                        .metrics
                        .listen_submitted(connector_id, "failed", rows);
                    self.retry(connector_id, &pending, &reason).await;
                }
                Ok(Outcome::NotFound) => {
                    self.0
                        .metrics
                        .listen_submitted(connector_id, "not_found", rows);
                    self.retry(connector_id, &pending, "the service has no such account")
                        .await;
                }
                Err(err) => {
                    self.0
                        .metrics
                        .listen_submitted(connector_id, "failed", rows);
                    self.retry(connector_id, &pending, &err.to_string()).await;
                }
            }
        }
    }

    async fn delete(&self, connector_id: &str, ids: &[i64]) {
        if ids.is_empty() {
            return;
        }
        let ids = serde_json::Value::from(ids.to_vec()).to_string();
        if let Err(err) = sqlx::query!(
            "DELETE FROM listen_outbox WHERE connector_id = ?1
               AND history_entry_id IN (SELECT value FROM json_each(?2))",
            connector_id,
            ids,
        )
        .with_operation("DELETE", "listen_outbox")
        .execute(self.0.db.pool())
        .await
        {
            tracing::warn!(connector = connector_id, error = %err, "cannot clear sent listens");
        }
    }

    async fn defer(&self, connector_id: &str, pending: &[Pending], at: i64) {
        let ids: Vec<i64> = pending.iter().map(|row| row.id).collect();
        let ids = serde_json::Value::from(ids).to_string();
        if let Err(err) = sqlx::query!(
            "UPDATE listen_outbox SET next_attempt_at = ?2 WHERE connector_id = ?1
               AND history_entry_id IN (SELECT value FROM json_each(?3))",
            connector_id,
            at,
            ids,
        )
        .with_operation("UPDATE", "listen_outbox")
        .execute(self.0.db.pool())
        .await
        {
            tracing::warn!(connector = connector_id, error = %err, "cannot defer listens");
        }
    }

    async fn retry(&self, connector_id: &str, pending: &[Pending], reason: &str) {
        let now = now_ms();
        let mut dropped = 0_u64;
        for row in pending {
            let attempts = row.attempts.saturating_add(1);
            if attempts >= MAX_ATTEMPTS {
                self.delete(connector_id, &[row.id]).await;
                dropped += 1;
                continue;
            }
            let at = now.saturating_add(backoff_ms(
                u32::try_from(row.attempts).unwrap_or(u32::MAX),
                getrandom::u64().unwrap_or(0),
            ));
            if let Err(err) = sqlx::query!(
                "UPDATE listen_outbox SET attempts = ?3, next_attempt_at = ?4, last_error = ?5
                 WHERE connector_id = ?1 AND history_entry_id = ?2",
                connector_id,
                row.id,
                attempts,
                at,
                reason,
            )
            .with_operation("UPDATE", "listen_outbox")
            .execute(self.0.db.pool())
            .await
            {
                tracing::warn!(connector = connector_id, error = %err, "cannot schedule a retry");
            }
        }
        if dropped > 0 {
            self.0
                .metrics
                .listen_dropped(connector_id, "attempts", dropped);
        }
    }

    fn queue_now_playing(&self, started: &StartedTrack) {
        let mut playing = self
            .0
            .playing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for &user_id in &started.user_ids {
            let slot = Playing {
                track_id: started.track_id,
                started_at_ms: started.started_at_ms,
            };
            if playing
                .get(&user_id)
                .is_none_or(|seen| seen.started_at_ms <= slot.started_at_ms)
            {
                playing.insert(user_id, slot);
            }
        }
        drop(playing);
        self.0.playing_wake.notify_one();
    }

    fn take_now_playing(&self) -> Vec<(i64, Playing)> {
        self.0
            .playing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
            .collect()
    }

    async fn now_playing(&self) {
        loop {
            tokio::select! {
                () = self.0.cancel.cancelled() => return,
                () = self.0.playing_wake.notified() => self.report_now_playing().await,
            }
        }
    }

    #[tracing::instrument(name = "listens.now_playing", skip_all, fields(users = tracing::field::Empty))]
    async fn report_now_playing(&self) {
        let pending = self.take_now_playing();
        if pending.is_empty() {
            return;
        }
        tracing::Span::current().record("users", pending.len());
        let mut tracks: HashMap<i64, Option<TrackRef>> = HashMap::new();
        let mut reports = tokio::task::JoinSet::new();
        for (user_id, started) in pending {
            let cached = tracks.get(&started.track_id).cloned();
            let track = if let Some(cached) = cached {
                cached
            } else {
                let fetched = self.fetch_track(started.track_id).await;
                tracks.insert(started.track_id, fetched.clone());
                fetched
            };
            let Some(track) = track else {
                continue;
            };
            let now_playing = NowPlaying {
                track,
                started_at_ms: started.started_at_ms,
            };
            let service = self.clone();
            reports.spawn(
                async move { service.report_to_connectors(user_id, now_playing).await }
                    .instrument(tracing::Span::current()),
            );
        }
        while reports.join_next().await.is_some() {}
    }

    async fn report_to_connectors(&self, user_id: i64, now_playing: NowPlaying) {
        for connector_id in self.0.connectors.listen_connectors() {
            let Some(account) = self.account(user_id, &connector_id).await else {
                continue;
            };
            match self
                .0
                .connectors
                .now_playing(&connector_id, &account, now_playing.clone())
                .await
            {
                Ok(Outcome::Unauthorized) => {
                    let paused = self
                        .0
                        .connectors
                        .mark_needs_relink(
                            user_id,
                            &connector_id,
                            "the service rejected the credentials",
                        )
                        .await;
                    if let Err(err) = paused {
                        tracing::warn!(connector = connector_id, error = %err, "cannot pause a broken account");
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::debug!(connector = connector_id, error = %err, "now playing not sent");
                }
            }
        }
    }

    async fn fetch_track(&self, track_id: i64) -> Option<TrackRef> {
        let row = sqlx::query!(
            r#"SELECT t.title, t.duration_ms, t.isrc, t.musicbrainz_recording_id,
                      t.track_number, al.title AS "album?",
                      (SELECT ar.name FROM track_artists ta
                         JOIN artists ar ON ar.id = ta.artist_id
                        WHERE ta.track_id = t.id AND ta.role = 'artist'
                        ORDER BY ta.position LIMIT 1) AS "artist?"
               FROM tracks t LEFT JOIN albums al ON al.id = t.album_id
              WHERE t.id = ?"#,
            track_id,
        )
        .with_operation("SELECT", "tracks")
        .fetch_optional(self.0.db.pool())
        .await;
        let Ok(Some(row)) = row else {
            return None;
        };
        Some(TrackRef {
            title: row.title,
            artist: row.artist.unwrap_or_default(),
            album: row.album,
            duration_ms: row.duration_ms,
            musicbrainz_recording_id: row.musicbrainz_recording_id,
            isrc: row.isrc,
            track_number: row
                .track_number
                .and_then(|number| u32::try_from(number).ok()),
        })
        .filter(has_artist_and_title)
    }

    async fn account(&self, user_id: i64, connector_id: &str) -> Option<Account> {
        match self
            .0
            .connectors
            .listen_account(user_id, connector_id)
            .await
        {
            Ok(Some(account)) => Some(account),
            Ok(None) => None,
            Err(err) => {
                tracing::warn!(connector = connector_id, user_id, error = %err, "cannot read a linked account");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use lofty::prelude::ItemKey;

    use super::*;
    use crate::config::{Config, ConnectorsConfig};
    use crate::history::NewEntry;
    use crate::settings::Settings;
    use crate::state::AppState;
    use crate::testing::{TempDir, put, scan};
    use claveso_protocol::ConnectionStatus;

    fn rule(min_track_ms: u32, percent: u32, max_ms: u32) -> ListenRule {
        ListenRule {
            min_track_ms,
            percent,
            max_ms,
        }
    }

    #[test]
    fn the_default_rule_needs_30_seconds_and_half_the_track_up_to_4_minutes() {
        let default = rule(30_000, 50, 240_000);
        assert!(!is_listen(HistoryKind::Play, 99_999, 200_000, &default));
        assert!(is_listen(HistoryKind::Play, 100_000, 200_000, &default));
        assert!(!is_listen(HistoryKind::Play, 29_999, 29_999, &default));
        assert!(!is_listen(HistoryKind::Skip, 200_000, 200_000, &default));
        assert!(!is_listen(HistoryKind::Play, 239_999, 1_000_000, &default));
        assert!(is_listen(HistoryKind::Play, 240_000, 1_000_000, &default));
        let uncapped = rule(30_000, 50, 0);
        assert!(!is_listen(HistoryKind::Play, 499_999, 1_000_000, &uncapped));
        assert!(is_listen(HistoryKind::Play, 500_000, 1_000_000, &uncapped));
    }

    #[test]
    fn backoff_grows_with_attempts_and_stops_at_one_hour() {
        assert_eq!(backoff_ms(0, 0), 30_000);
        assert_eq!(backoff_ms(1, 0), 60_000);
        assert_eq!(backoff_ms(7, 0), 3_600_000);
        assert_eq!(backoff_ms(40, 0), 3_600_000);
        let jittered = backoff_ms(0, u64::MAX);
        assert!((30_000..=45_000).contains(&jittered), "{jittered}");
    }

    #[tokio::test]
    async fn now_playing_bursts_coalesce_to_the_newest_start_per_user() {
        let fixture = fixture().await;
        let service = fixture.state.listens();
        let started = |track_id, started_at_ms| StartedTrack {
            user_ids: vec![fixture.user],
            track_id,
            started_at_ms,
        };

        service.queue_now_playing(&started(1, 10));
        service.queue_now_playing(&started(2, 20));
        service.queue_now_playing(&started(1, 15));

        assert_eq!(
            service.take_now_playing(),
            vec![(
                fixture.user,
                Playing {
                    track_id: 2,
                    started_at_ms: 20
                }
            )]
        );
    }

    #[tokio::test]
    async fn a_started_track_reaches_the_linked_account() {
        let fixture = fixture().await;
        let mut config = serde_json::Map::new();
        config.insert("now_playing".to_owned(), serde_json::json!("unauthorized"));
        fixture
            .state
            .connectors()
            .set_server_config("fake", &config)
            .await
            .unwrap();
        let (events, started) = broadcast::channel(8);
        fixture.state.listens().start(started);
        events
            .send(StartedTrack {
                user_ids: vec![fixture.user],
                track_id: fixture.track,
                started_at_ms: 1,
            })
            .unwrap();

        let reached = async {
            loop {
                let status: String = sqlx::query_scalar(
                    "SELECT status FROM connector_accounts WHERE user_id = ? AND connector_id = 'fake'",
                )
                .bind(fixture.user)
                .fetch_one(fixture.state.db().pool())
                .await
                .unwrap();
                if status == "needs_relink" {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let reached = tokio::time::timeout(Duration::from_secs(30), reached).await;
        fixture.state.listens().shutdown().await;
        assert!(
            reached.is_ok(),
            "the now-playing event did not reach the connector within 30 s"
        );
    }

    struct Fixture {
        state: AppState,
        user: i64,
        device: i64,
        library: i64,
        track: i64,
        _dir: TempDir,
    }

    async fn fixture() -> Fixture {
        fixture_with(Config::default()).await
    }

    async fn fixture_with(config: Config) -> Fixture {
        let dir = TempDir::new();
        let state = AppState::new(
            config,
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
        let (_, device) = state
            .auth()
            .sign_in("alice", "password1", "phone")
            .await
            .unwrap();
        let root = dir.child("music");
        put(
            Path::new(&root),
            "a.flac",
            "silence.flac",
            &[
                (ItemKey::TrackTitle, "One"),
                (ItemKey::TrackArtist, "Artist"),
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
        sqlx::query("UPDATE tracks SET duration_ms = 200000")
            .execute(state.db().pool())
            .await
            .unwrap();
        let track = sqlx::query_scalar("SELECT id FROM tracks")
            .fetch_one(state.db().pool())
            .await
            .unwrap();
        state
            .connectors()
            .link_token(user, "fake", "offline")
            .await
            .unwrap();
        Fixture {
            state,
            user,
            device: device.device_id,
            library,
            track,
            _dir: dir,
        }
    }

    async fn outbox(fixture: &Fixture) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM listen_outbox")
            .fetch_one(fixture.state.db().pool())
            .await
            .unwrap()
    }

    async fn set_outcome(fixture: &Fixture, outcome: &str) {
        let mut config = serde_json::Map::new();
        config.insert("listen_outcome".to_owned(), serde_json::json!(outcome));
        fixture
            .state
            .connectors()
            .set_server_config("fake", &config)
            .await
            .unwrap();
    }

    async fn record(fixture: &Fixture, kind: HistoryKind, listened_ms: i64) {
        fixture
            .state
            .history()
            .record(
                fixture.user,
                fixture.device,
                &[fixture.library],
                &[NewEntry {
                    client_id: uuid::Uuid::new_v4(),
                    track_id: fixture.track,
                    kind,
                    started_at: now_ms(),
                    listened_ms,
                }],
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_full_play_reaches_the_outbox_and_drains() {
        let fixture = fixture().await;
        record(&fixture, HistoryKind::Play, 120_000).await;
        assert_eq!(outbox(&fixture).await, 1);

        fixture.state.listens().drain().await;
        assert_eq!(outbox(&fixture).await, 0, "the fake connector accepted it");
    }

    #[tokio::test]
    async fn listens_without_an_artist_are_dropped_before_any_connector() {
        let fixture = fixture().await;
        set_outcome(&fixture, "unauthorized").await;
        sqlx::query("DELETE FROM track_artists")
            .execute(fixture.state.db().pool())
            .await
            .unwrap();
        record(&fixture, HistoryKind::Play, 120_000).await;
        assert_eq!(outbox(&fixture).await, 1);

        fixture.state.listens().drain().await;
        assert_eq!(outbox(&fixture).await, 0);
        assert_eq!(
            fixture
                .state
                .connectors()
                .connections(fixture.user)
                .await
                .unwrap()[0]
                .status,
            claveso_protocol::ConnectionStatus::Linked,
            "the connector was never called"
        );
    }

    #[tokio::test]
    async fn disabled_connectors_queue_nothing() {
        let fixture = fixture().await;
        fixture
            .state
            .connectors()
            .set_enabled("fake", false)
            .await
            .unwrap();
        record(&fixture, HistoryKind::Play, 120_000).await;
        assert_eq!(
            outbox(&fixture).await,
            0,
            "a disabled connector queues nothing"
        );

        fixture
            .state
            .connectors()
            .set_enabled("fake", true)
            .await
            .unwrap();
        record(&fixture, HistoryKind::Play, 120_000).await;
        assert_eq!(outbox(&fixture).await, 1, "re-enabling queues again");
    }

    #[tokio::test]
    async fn the_outbound_switch_stops_queueing() {
        let fixture = fixture_with(Config {
            connectors: ConnectorsConfig { outbound: false },
            ..Config::default()
        })
        .await;
        record(&fixture, HistoryKind::Play, 120_000).await;
        assert_eq!(outbox(&fixture).await, 0);
    }

    #[tokio::test]
    async fn stale_queued_listens_are_expired() {
        let fixture = fixture().await;
        record(&fixture, HistoryKind::Play, 120_000).await;
        assert_eq!(outbox(&fixture).await, 1);

        let day = 24 * 60 * 60 * 1_000;
        sqlx::query("UPDATE history_entries SET started_at = ?")
            .bind(now_ms() - 31 * day)
            .execute(fixture.state.db().pool())
            .await
            .unwrap();
        assert_eq!(fixture.state.listens().expire_stale().await.unwrap(), 1);
        assert_eq!(outbox(&fixture).await, 0);

        record(&fixture, HistoryKind::Play, 120_000).await;
        assert_eq!(fixture.state.listens().expire_stale().await.unwrap(), 0);
        assert_eq!(outbox(&fixture).await, 1, "recent listens stay queued");
    }

    #[tokio::test]
    async fn short_plays_and_skips_are_never_queued() {
        let fixture = fixture().await;
        record(&fixture, HistoryKind::Play, 10_000).await;
        record(&fixture, HistoryKind::Skip, 200_000).await;
        assert_eq!(outbox(&fixture).await, 0);
    }

    #[tokio::test]
    async fn a_custom_rule_replaces_the_server_default_until_cleared() {
        let fixture = fixture().await;
        let found = fixture.state.listens().rule(fixture.user).await.unwrap();
        assert!(!found.custom);
        assert_eq!(found.rule, found.server);

        let custom = rule(0, 1, 0);
        let found = fixture
            .state
            .listens()
            .set_rule(fixture.user, Some(custom))
            .await
            .unwrap();
        assert!(found.custom);
        assert_eq!(found.rule, custom);
        assert!(
            fixture
                .state
                .listens()
                .set_rule(fixture.user, Some(rule(0, 0, 0)))
                .await
                .is_err()
        );

        record(&fixture, HistoryKind::Play, 10_000).await;
        assert_eq!(outbox(&fixture).await, 1, "1 percent of 200 seconds");

        let found = fixture
            .state
            .listens()
            .set_rule(fixture.user, None)
            .await
            .unwrap();
        assert!(!found.custom);
        assert_eq!(found.rule, found.server);
    }

    #[tokio::test]
    async fn a_throttled_service_defers_without_counting_an_attempt() {
        let fixture = fixture().await;
        set_outcome(&fixture, "retry").await;
        record(&fixture, HistoryKind::Play, 120_000).await;
        let before = now_ms();
        fixture.state.listens().drain().await;

        let (attempts, next): (i64, i64) =
            sqlx::query_as("SELECT attempts, next_attempt_at FROM listen_outbox")
                .fetch_one(fixture.state.db().pool())
                .await
                .unwrap();
        assert_eq!(attempts, 0, "throttling is not a failed attempt");
        assert!(next >= before + 30_000);
        assert_eq!(outbox(&fixture).await, 1);
    }

    #[tokio::test]
    async fn rejected_credentials_pause_the_account_and_keep_the_rows() {
        let fixture = fixture().await;
        set_outcome(&fixture, "unauthorized").await;
        record(&fixture, HistoryKind::Play, 120_000).await;
        fixture.state.listens().drain().await;

        assert_eq!(outbox(&fixture).await, 1);
        let connections = fixture
            .state
            .connectors()
            .connections(fixture.user)
            .await
            .unwrap();
        assert_eq!(connections[0].status, ConnectionStatus::NeedsRelink);

        set_outcome(&fixture, "accepted").await;
        fixture
            .state
            .connectors()
            .link_token(fixture.user, "fake", "offline")
            .await
            .unwrap();
        fixture.state.listens().drain().await;
        assert_eq!(outbox(&fixture).await, 0);
    }

    #[tokio::test]
    async fn failed_rows_back_off_and_drop_after_the_attempt_limit() {
        let fixture = fixture().await;
        set_outcome(&fixture, "failed").await;
        record(&fixture, HistoryKind::Play, 120_000).await;
        fixture.state.listens().drain().await;

        let (attempts, next): (i64, i64) =
            sqlx::query_as("SELECT attempts, next_attempt_at FROM listen_outbox")
                .fetch_one(fixture.state.db().pool())
                .await
                .unwrap();
        assert_eq!(attempts, 1);
        assert!(next > now_ms(), "it backs off before trying again");

        for _ in 0..MAX_ATTEMPTS {
            if outbox(&fixture).await == 0 {
                break;
            }
            sqlx::query("UPDATE listen_outbox SET next_attempt_at = 0")
                .execute(fixture.state.db().pool())
                .await
                .unwrap();
            fixture.state.listens().drain().await;
        }
        assert_eq!(outbox(&fixture).await, 0, "dropped after the limit");
    }
}
