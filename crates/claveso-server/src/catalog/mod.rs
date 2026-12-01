mod artwork;
mod browse;
pub(crate) mod scan;
mod scanner;
mod search;
mod tags;

pub use artwork::{ArtworkError, ArtworkService, CoverSource, Image};
pub use browse::PageRequest;
pub use scan::{ScanError, ScanReport};
pub use scanner::{ScanStatus, Scanner};

use crate::db::Database;
use sqlx_otel::QueryAnnotateExt as _;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LibraryStats {
    pub tracks: i64,
    pub albums: i64,
    pub missing: i64,
}

#[derive(Debug, Clone)]
pub struct CatalogService {
    db: Database,
}

impl CatalogService {
    #[must_use]
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    #[tracing::instrument(skip(self))]
    pub async fn library_stats(&self, library_id: i64) -> Result<LibraryStats, sqlx::Error> {
        let row = sqlx::query!(
            r#"SELECT
                 (SELECT COUNT(*) FROM tracks WHERE library_id = ?1 AND missing_at IS NULL)
                   AS "tracks!: i64",
                 (SELECT COUNT(*) FROM albums WHERE library_id = ?1 AND missing_at IS NULL)
                   AS "albums!: i64",
                 (SELECT COUNT(*) FROM tracks WHERE library_id = ?1 AND missing_at IS NOT NULL)
                   AS "missing!: i64""#,
            library_id
        )
        .with_operation("SELECT", "tracks")
        .fetch_one(self.db.pool())
        .await?;
        Ok(LibraryStats {
            tracks: row.tracks,
            albums: row.albums,
            missing: row.missing,
        })
    }
}
