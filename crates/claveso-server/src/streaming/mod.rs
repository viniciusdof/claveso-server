use std::path::{Path, PathBuf};

use sqlx_otel::QueryAnnotateExt as _;
use thiserror::Error;

use crate::catalog::audio_content_type;
use crate::db::Database;
use crate::library::resolve_inside;

#[derive(Debug, Error)]
pub enum StreamingError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("cannot resolve track file: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackFile {
    pub path: PathBuf,
    pub content_type: &'static str,
}

#[derive(Debug, Clone)]
pub struct StreamingService {
    db: Database,
}

impl StreamingService {
    #[must_use]
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn track_file(
        &self,
        user_id: i64,
        track_id: i64,
    ) -> Result<Option<TrackFile>, StreamingError> {
        let row = sqlx::query!(
            r#"SELECT t.relative_path, l.root_path
               FROM tracks t
               JOIN libraries l ON l.id = t.library_id
               JOIN library_permissions p ON p.library_id = t.library_id AND p.user_id = ?2
               WHERE t.id = ?1 AND t.missing_at IS NULL"#,
            track_id,
            user_id,
        )
        .with_operation("SELECT", "tracks")
        .fetch_optional(self.db.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let Some(path) = resolve_inside(Path::new(&row.root_path), &row.relative_path).await?
        else {
            return Ok(None);
        };
        let content_type = audio_content_type(&path).unwrap_or("application/octet-stream");
        Ok(Some(TrackFile { path, content_type }))
    }
}

#[cfg(test)]
mod tests {
    use lofty::prelude::ItemKey;

    use super::*;
    use crate::library::LibraryService;
    use crate::testing::{TempDir, put, scan, user};

    #[tokio::test]
    async fn only_permitted_present_files_inside_the_root_resolve() {
        let dir = TempDir::new();
        let root = dir.child("music");
        put(
            Path::new(&root),
            "a/1.flac",
            "silence.flac",
            &[(ItemKey::TrackTitle, "One")],
        );
        let db = Database::open_in_memory().await.unwrap();
        let alice = user(&db, "alice").await;
        let bob = user(&db, "bob").await;
        let libraries = LibraryService::new(db.clone());
        let id = libraries.create("Music", &root).await.unwrap();
        libraries.set_access(id, &[alice]).await.unwrap();
        scan(&db, &libraries.get(id).await.unwrap()).await;
        let track_id: i64 = sqlx::query_scalar("SELECT id FROM tracks")
            .fetch_one(db.pool())
            .await
            .unwrap();
        let streaming = StreamingService::new(db.clone());

        let file = streaming
            .track_file(alice, track_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(file.content_type, "audio/flac");
        assert!(file.path.ends_with("a/1.flac"));
        assert_eq!(streaming.track_file(bob, track_id).await.unwrap(), None);

        sqlx::query("UPDATE tracks SET relative_path = '../escape.flac'")
            .execute(db.pool())
            .await
            .unwrap();
        std::fs::copy(file.path, dir.join("escape.flac")).unwrap();
        assert_eq!(
            streaming.track_file(alice, track_id).await.unwrap(),
            None,
            "paths outside the library root never resolve"
        );
    }
}
