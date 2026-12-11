use std::collections::{HashMap, HashSet};
use std::time::Duration;

use claveso_protocol::{HistoryEntry, HistoryKind, Id, Page, Track};
use sqlx_otel::QueryAnnotateExt as _;
use thiserror::Error;
use uuid::Uuid;

use crate::catalog::{CatalogService, PageRequest};
use crate::db::{ClockMovedBack, Database, now_ms};
use crate::listens::{ListensError, ListensService, is_listen};

#[derive(Debug, Error)]
pub enum HistoryError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error(transparent)]
    Clock(#[from] ClockMovedBack),

    #[error(transparent)]
    Listens(#[from] ListensError),
}

const DELETE_BATCH: i64 = 1_000;
const LISTENED_SLACK_MS: i64 = 5_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewEntry {
    pub client_id: Uuid,
    pub track_id: i64,
    pub kind: HistoryKind,
    pub started_at: i64,
    pub listened_ms: i64,
}

#[derive(Debug, Clone)]
pub struct HistoryService {
    db: Database,
    catalog: CatalogService,
    listens: ListensService,
}

impl HistoryService {
    #[must_use]
    pub fn new(db: Database, catalog: CatalogService, listens: ListensService) -> Self {
        Self {
            db,
            catalog,
            listens,
        }
    }

    async fn durations(&self, entries: &[NewEntry]) -> Result<HashMap<i64, i64>, sqlx::Error> {
        let ids: Vec<i64> = entries.iter().map(|entry| entry.track_id).collect();
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let ids = serde_json::Value::from(ids).to_string();
        Ok(sqlx::query!(
            "SELECT id, duration_ms FROM tracks WHERE id IN (SELECT value FROM json_each(?))",
            ids,
        )
        .with_operation("SELECT", "tracks")
        .fetch_all(self.db.pool())
        .await?
        .into_iter()
        .map(|row| (row.id, row.duration_ms))
        .collect())
    }

    /// Returns how many were new; repeats and tracks neither in `granted` nor the user's libraries are left out.
    #[tracing::instrument(skip(self, granted, entries), fields(entries = entries.len()), err(level = "info"))]
    pub async fn record(
        &self,
        user_id: i64,
        device_id: i64,
        granted: &[i64],
        entries: &[NewEntry],
    ) -> Result<usize, HistoryError> {
        let now = now_ms();
        let granted = serde_json::Value::from(granted.to_vec()).to_string();
        let rule = self.listens.effective_rule(user_id).await?;
        let listen_ids = serde_json::Value::from(self.listens.listen_ids()).to_string();
        let durations = self.durations(entries).await?;
        let mut tx = self.db.begin_write().await?;
        let mut recorded = 0;
        for playback in entries {
            let id = self.db.new_id()?;
            let client_id = playback.client_id.as_bytes().as_slice();
            let kind = match playback.kind {
                HistoryKind::Play => "play",
                HistoryKind::Skip => "skip",
            };
            let duration = durations.get(&playback.track_id).copied().unwrap_or(0);
            let listened_ms = playback
                .listened_ms
                .min(duration.saturating_add(LISTENED_SLACK_MS));
            let inserted = sqlx::query!(
                "INSERT INTO history_entries
                   (id, client_id, user_id, track_id, device_id, kind, started_at, listened_ms, created_at)
                 SELECT ?1, ?2, ?3, t.id, ?4, ?5, ?6, ?7, ?8 FROM tracks t
                 WHERE t.id = ?9
                   AND (t.id IN (SELECT value FROM json_each(?10))
                        OR EXISTS (SELECT 1 FROM library_permissions p
                                   WHERE p.library_id = t.library_id AND p.user_id = ?3))
                 ON CONFLICT (user_id, client_id) DO NOTHING",
                id,
                client_id,
                user_id,
                device_id,
                kind,
                playback.started_at,
                listened_ms,
                now,
                playback.track_id,
                granted,
            )
            .with_operation("INSERT", "history_entries")
            .execute(&mut tx)
            .await?;
            let inserted = usize::try_from(inserted.rows_affected()).unwrap_or(0);
            recorded += inserted;
            if inserted == 1
                && playback.kind == HistoryKind::Play
                && is_listen(playback.kind, listened_ms, duration, &rule)
            {
                sqlx::query!(
                    "INSERT INTO listen_outbox
                           (history_entry_id, connector_id, user_id, next_attempt_at, created_at)
                         SELECT ?1, a.connector_id, a.user_id, ?2, ?2
                         FROM connector_accounts a
                         WHERE a.user_id = ?3 AND a.send_listens = 1 AND a.status = 'linked'
                           AND a.connector_id IN (SELECT value FROM json_each(?4))
                         ON CONFLICT (history_entry_id, connector_id) DO NOTHING",
                    id,
                    now,
                    user_id,
                    listen_ids,
                )
                .with_operation("INSERT", "listen_outbox")
                .execute(&mut tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(recorded)
    }

    /// Returns how many were deleted.
    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn delete_older_than(&self, retention: Duration) -> Result<u64, HistoryError> {
        let cutoff =
            now_ms().saturating_sub(i64::try_from(retention.as_millis()).unwrap_or(i64::MAX));
        let mut total = 0;
        loop {
            let deleted = sqlx::query!(
                "DELETE FROM history_entries
                 WHERE id IN (SELECT id FROM history_entries WHERE started_at < ? LIMIT ?)",
                cutoff,
                DELETE_BATCH,
            )
            .with_operation("DELETE", "history_entries")
            .execute(self.db.pool())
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

    /// Everything with no `before`; returns how many were deleted.
    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn delete_own(&self, user_id: i64, before: Option<i64>) -> Result<u64, HistoryError> {
        let mut total = 0;
        loop {
            let deleted = sqlx::query!(
                "DELETE FROM history_entries
                 WHERE id IN (SELECT id FROM history_entries
                              WHERE user_id = ?1 AND (?2 IS NULL OR started_at < ?2)
                              LIMIT ?3)",
                user_id,
                before,
                DELETE_BATCH,
            )
            .with_operation("DELETE", "history_entries")
            .execute(self.db.pool())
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

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn count_own(&self, user_id: i64) -> Result<i64, HistoryError> {
        Ok(sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "n!: i64" FROM history_entries WHERE user_id = ?"#,
            user_id,
        )
        .with_operation("SELECT", "history_entries")
        .fetch_one(self.db.pool())
        .await?)
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn last_played(&self) -> Result<std::collections::HashMap<i64, i64>, HistoryError> {
        Ok(sqlx::query!(
            r#"SELECT user_id AS "user_id!", MAX(started_at) AS "at!: i64" FROM history_entries GROUP BY user_id"#
        )
        .with_operation("SELECT", "history_entries")
        .fetch_all(self.db.pool())
        .await?
        .into_iter()
        .map(|row| (row.user_id, row.at))
        .collect())
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn list(
        &self,
        user_id: i64,
        page: PageRequest,
    ) -> Result<Page<HistoryEntry>, HistoryError> {
        let total = self.count_own(user_id).await?;
        let rows = sqlx::query!(
            r#"SELECT track_id, device_id, kind, started_at, listened_ms
               FROM history_entries WHERE user_id = ?
               ORDER BY started_at DESC, id DESC LIMIT ? OFFSET ?"#,
            user_id,
            page.limit,
            page.offset,
        )
        .with_operation("SELECT", "history_entries")
        .fetch_all(self.db.pool())
        .await?;
        let ids: Vec<i64> = rows
            .iter()
            .filter_map(|row| row.track_id)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let tracks: HashMap<Id, Track> = if ids.is_empty() {
            HashMap::new()
        } else {
            self.catalog
                .tracks_by_id(Some(user_id), &[], &ids)
                .await?
                .into_iter()
                .map(|track| (track.id, track))
                .collect()
        };
        let entries = rows
            .into_iter()
            .map(|row| {
                let track_id = row.track_id.map(Id::from);
                let track = track_id.and_then(|id| tracks.get(&id).cloned());
                HistoryEntry {
                    track_id,
                    track,
                    device_id: row.device_id.map(Id::from),
                    kind: if row.kind == "skip" {
                        HistoryKind::Skip
                    } else {
                        HistoryKind::Play
                    },
                    started_at: row.started_at,
                    listened_ms: u64::try_from(row.listened_ms).unwrap_or(0),
                }
            })
            .collect();
        Ok(page.page(entries, total))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service(db: &Database) -> HistoryService {
        let metrics = crate::metrics::Metrics::new();
        let settings = crate::settings::SettingsService::new(
            db.clone(),
            metrics.clone(),
            crate::settings::Settings::default(),
        );
        let connectors = crate::connectors::ConnectorsService::new(
            &crate::config::Config::default(),
            db.clone(),
            metrics.clone(),
        );
        HistoryService::new(
            db.clone(),
            CatalogService::new(db.clone()),
            ListensService::new(db.clone(), connectors, settings, metrics),
        )
    }

    #[tokio::test]
    async fn retention_deletes_only_older_entries() {
        let db = Database::open_in_memory().await.unwrap();
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, created_at, updated_at)
             VALUES (1, 'alice', 'hash', 0, 0)",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let day = 24 * 3_600_000;
        for (id, days_ago) in [(1_i64, 40), (2, 20), (3, 0)] {
            sqlx::query(
                "INSERT INTO history_entries
                   (id, client_id, user_id, kind, started_at, listened_ms, created_at)
                 VALUES (?1, randomblob(16), 1, 'play', ?2, 1000, ?2)",
            )
            .bind(id)
            .bind(now_ms() - days_ago * day)
            .execute(db.pool())
            .await
            .unwrap();
        }
        let history = service(&db);

        let thirty_days = Duration::from_hours(30 * 24);
        assert_eq!(history.delete_older_than(thirty_days).await.unwrap(), 1);
        assert_eq!(history.delete_older_than(thirty_days).await.unwrap(), 0);
        let page = PageRequest {
            offset: 0,
            limit: 10,
        };
        assert_eq!(history.list(1, page).await.unwrap().total, 2);
    }

    async fn insert_old_entries(db: &Database, count: i64) {
        sqlx::query(
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < ?1)
             INSERT INTO history_entries
               (client_id, user_id, kind, started_at, listened_ms, created_at)
             SELECT CAST(printf('c%015d', x) AS BLOB), 1, 'play', x, 1000, x FROM n",
        )
        .bind(count)
        .execute(db.pool())
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn deletions_span_more_rows_than_one_batch() {
        let db = Database::open_in_memory().await.unwrap();
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, created_at, updated_at)
             VALUES (1, 'alice', 'hash', 0, 0)",
        )
        .execute(db.pool())
        .await
        .unwrap();
        insert_old_entries(&db, 1200).await;
        let history = service(&db);

        assert_eq!(history.delete_own(1, None).await.unwrap(), 1200);
        insert_old_entries(&db, 1200).await;
        assert_eq!(
            history
                .delete_older_than(Duration::from_hours(24))
                .await
                .unwrap(),
            1200
        );
        let page = PageRequest {
            offset: 0,
            limit: 10,
        };
        assert_eq!(history.list(1, page).await.unwrap().total, 0);
    }

    #[tokio::test]
    async fn users_delete_their_own_history_all_or_before_a_date() {
        let db = Database::open_in_memory().await.unwrap();
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, created_at, updated_at)
             VALUES (1, 'alice', 'hash', 0, 0), (2, 'bob', 'hash', 0, 0)",
        )
        .execute(db.pool())
        .await
        .unwrap();
        for (id, user, started_at) in [(1_i64, 1_i64, 100_i64), (2, 1, 300), (3, 2, 100)] {
            sqlx::query(
                "INSERT INTO history_entries
                   (id, client_id, user_id, kind, started_at, listened_ms, created_at)
                 VALUES (?1, randomblob(16), ?2, 'play', ?3, 1000, ?3)",
            )
            .bind(id)
            .bind(user)
            .bind(started_at)
            .execute(db.pool())
            .await
            .unwrap();
        }
        let history = service(&db);
        let page = PageRequest {
            offset: 0,
            limit: 10,
        };

        assert_eq!(history.delete_own(1, Some(200)).await.unwrap(), 1);
        assert_eq!(history.list(1, page).await.unwrap().total, 1);
        assert_eq!(history.delete_own(1, None).await.unwrap(), 1);
        assert_eq!(history.list(1, page).await.unwrap().total, 0);
        assert_eq!(
            history.list(2, page).await.unwrap().total,
            1,
            "other users keep theirs"
        );
    }
}
