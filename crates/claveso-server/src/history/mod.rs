use std::time::Duration;

use claveso_protocol::{HistoryEntry, Id, Page, PlaybackKind};
use sqlx_otel::QueryAnnotateExt as _;
use thiserror::Error;
use uuid::Uuid;

use crate::catalog::PageRequest;
use crate::db::{ClockMovedBack, Database, now_ms};

#[derive(Debug, Error)]
pub enum HistoryError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error(transparent)]
    Clock(#[from] ClockMovedBack),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPlayback {
    pub client_id: Uuid,
    pub track_id: i64,
    pub kind: PlaybackKind,
    pub started_at: i64,
    pub listened_ms: i64,
}

#[derive(Debug, Clone)]
pub struct HistoryService {
    db: Database,
}

impl HistoryService {
    #[must_use]
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    /// Returns how many were new; repeats and tracks the user cannot access are left out.
    #[tracing::instrument(skip(self, playbacks), fields(playbacks = playbacks.len()), err(level = "info"))]
    pub async fn record(
        &self,
        user_id: i64,
        device_id: i64,
        playbacks: &[NewPlayback],
    ) -> Result<usize, HistoryError> {
        let now = now_ms();
        let mut tx = self.db.begin_write().await?;
        let mut recorded = 0;
        for playback in playbacks {
            let id = self.db.new_id()?;
            let client_id = playback.client_id.as_bytes().as_slice();
            let kind = match playback.kind {
                PlaybackKind::Play => "play",
                PlaybackKind::Skip => "skip",
            };
            let inserted = sqlx::query!(
                "INSERT INTO playback_events
                   (id, client_id, user_id, track_id, device_id, kind, started_at, listened_ms, created_at)
                 SELECT ?1, ?2, ?3, t.id, ?4, ?5, ?6, ?7, ?8 FROM tracks t
                 JOIN library_permissions p ON p.library_id = t.library_id AND p.user_id = ?3
                 WHERE t.id = ?9
                 ON CONFLICT (user_id, client_id) DO NOTHING",
                id,
                client_id,
                user_id,
                device_id,
                kind,
                playback.started_at,
                playback.listened_ms,
                now,
                playback.track_id,
            )
            .with_operation("INSERT", "playback_events")
            .execute(&mut tx)
            .await?;
            recorded += usize::try_from(inserted.rows_affected()).unwrap_or(0);
        }
        tx.commit().await?;
        Ok(recorded)
    }

    /// Returns how many were deleted.
    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn delete_older_than(&self, retention: Duration) -> Result<u64, HistoryError> {
        let cutoff =
            now_ms().saturating_sub(i64::try_from(retention.as_millis()).unwrap_or(i64::MAX));
        Ok(
            sqlx::query!("DELETE FROM playback_events WHERE started_at < ?", cutoff)
                .with_operation("DELETE", "playback_events")
                .execute(self.db.pool())
                .await?
                .rows_affected(),
        )
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn last_played(&self) -> Result<std::collections::HashMap<i64, i64>, HistoryError> {
        Ok(sqlx::query!(
            r#"SELECT user_id AS "user_id!", MAX(started_at) AS "at!: i64" FROM playback_events GROUP BY user_id"#
        )
        .with_operation("SELECT", "playback_events")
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
        let total = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "n!: i64" FROM playback_events WHERE user_id = ?"#,
            user_id,
        )
        .with_operation("SELECT", "playback_events")
        .fetch_one(self.db.pool())
        .await?;
        let rows = sqlx::query!(
            r#"SELECT track_id, device_id, kind, started_at, listened_ms
               FROM playback_events WHERE user_id = ?
               ORDER BY started_at DESC, id DESC LIMIT ? OFFSET ?"#,
            user_id,
            page.limit,
            page.offset,
        )
        .with_operation("SELECT", "playback_events")
        .fetch_all(self.db.pool())
        .await?;
        let entries = rows
            .into_iter()
            .map(|row| HistoryEntry {
                track_id: row.track_id.map(Id::from),
                device_id: row.device_id.map(Id::from),
                kind: if row.kind == "skip" {
                    PlaybackKind::Skip
                } else {
                    PlaybackKind::Play
                },
                started_at: row.started_at,
                listened_ms: u64::try_from(row.listened_ms).unwrap_or(0),
            })
            .collect();
        Ok(page.page(entries, total))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn retention_deletes_only_older_playbacks() {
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
                "INSERT INTO playback_events
                   (id, client_id, user_id, kind, started_at, listened_ms, created_at)
                 VALUES (?1, randomblob(16), 1, 'play', ?2, 1000, ?2)",
            )
            .bind(id)
            .bind(now_ms() - days_ago * day)
            .execute(db.pool())
            .await
            .unwrap();
        }
        let history = HistoryService::new(db);

        let thirty_days = Duration::from_hours(30 * 24);
        assert_eq!(history.delete_older_than(thirty_days).await.unwrap(), 1);
        assert_eq!(history.delete_older_than(thirty_days).await.unwrap(), 0);
        let page = PageRequest {
            offset: 0,
            limit: 10,
        };
        assert_eq!(history.list(1, page).await.unwrap().total, 2);
    }
}
