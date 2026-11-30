use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sqlx::migrate::Migrator;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Sqlite, SqlitePool};
use sqlx_otel::QueryAnnotateExt as _;

use crate::error::DatabaseError;

static MIGRATOR: Migrator = sqlx::migrate!();

#[derive(Debug, Clone)]
pub struct Database {
    pool: sqlx_otel::Pool<Sqlite>,
}

impl Database {
    #[tracing::instrument(skip_all, fields(path = %path.display()))]
    pub async fn open(path: &Path) -> Result<Self, DatabaseError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            create_private_dir(parent).map_err(|source| DatabaseError::CreateDir {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        #[cfg(unix)]
        create_private_db_files(path).map_err(|source| DatabaseError::CreateFile {
            path: path.to_path_buf(),
            source,
        })?;

        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));

        let pool = SqlitePoolOptions::new()
            .connect_with(options)
            .await
            .map_err(DatabaseError::Connect)?;

        Self::migrate(pool).await
    }

    #[cfg(test)]
    pub async fn open_in_memory() -> Result<Self, DatabaseError> {
        use std::str::FromStr as _;

        let options = SqliteConnectOptions::from_str("sqlite::memory:")
            .map_err(DatabaseError::Connect)?
            .foreign_keys(true);

        // Each `:memory:` connection is a separate database.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(options)
            .await
            .map_err(DatabaseError::Connect)?;

        Self::migrate(pool).await
    }

    async fn migrate(pool: SqlitePool) -> Result<Self, DatabaseError> {
        MIGRATOR.run(&pool).await?;
        let pool = sqlx_otel::PoolBuilder::from(pool)
            .with_pool_name("claveso")
            .with_database("claveso")
            .build();
        Ok(Self { pool })
    }

    #[must_use]
    pub fn pool(&self) -> &sqlx_otel::Pool<Sqlite> {
        &self.pool
    }

    #[tracing::instrument(skip_all)]
    pub async fn close(&self) {
        if let Err(err) = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .with_operation("PRAGMA", "wal_checkpoint")
            .execute(&self.pool)
            .await
        {
            tracing::warn!(error = %err, "failed to checkpoint SQLite WAL");
        }
        self.pool.close().await;
    }
}

#[must_use]
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Holds password hashes.
#[cfg(unix)]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)
}

#[cfg(unix)]
fn create_private_db_files(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;

    for suffix in ["", "-wal", "-shm"] {
        let mut file = path.as_os_str().to_owned();
        file.push(suffix);
        match std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            result => result?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_764_460_800_000;

    async fn insert_user(db: &Database, id: &str, username: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, created_at, updated_at)
             VALUES (?, ?, 'hash', ?, ?)",
        )
        .bind(id)
        .bind(username)
        .bind(NOW)
        .bind(NOW)
        .execute(db.pool())
        .await
        .map(drop)
    }

    async fn insert_library(db: &Database, id: &str, root: &str) {
        sqlx::query(
            "INSERT INTO libraries (id, name, root_path, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(id)
        .bind(root)
        .bind(NOW)
        .bind(NOW)
        .execute(db.pool())
        .await
        .unwrap();
    }

    async fn count(db: &Database, table: &'static str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
            .fetch_one(db.pool())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn file_database_uses_wal_and_creates_parent_dirs() {
        let dir = std::env::temp_dir().join(format!("claveso-db-test-{}", std::process::id()));
        let path = dir.join("nested").join("claveso.db");

        let db = Database::open(&path).await.unwrap();
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(db.pool())
            .await
            .unwrap();
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(mode, "wal");
        assert_eq!(foreign_keys, 1);
        db.close().await;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }

        // Reopening an already-migrated file is a no-op.
        Database::open(&path).await.unwrap().close().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn database_files_are_private_even_in_an_existing_open_dir() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("claveso-db-perm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = dir.join("claveso.db");
        let stale_wal = dir.join("claveso.db-wal");
        for file in [&path, &stale_wal] {
            std::fs::write(file, b"").unwrap();
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        let db = Database::open(&path).await.unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        for file in ["claveso.db", "claveso.db-wal", "claveso.db-shm"] {
            assert_eq!(mode(&dir.join(file)), 0o600, "{file}");
        }
        db.close().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn fts5_is_available() {
        let db = Database::open_in_memory().await.unwrap();
        sqlx::query("CREATE VIRTUAL TABLE fts_probe USING fts5(body)")
            .execute(db.pool())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn album_release_dates_keep_partial_iso_precision_only() {
        let db = Database::open_in_memory().await.unwrap();
        insert_library(&db, "lib1", "/music").await;

        let insert_album = |id: &'static str, release_date: &'static str| {
            sqlx::query(
                "INSERT INTO albums (id, library_id, title, release_date, created_at, updated_at)
                 VALUES (?, 'lib1', 'Album', ?, ?, ?)",
            )
            .bind(id)
            .bind(release_date)
            .bind(NOW)
            .bind(NOW)
            .execute(db.pool())
        };

        for (id, date) in [("a1", "2024"), ("a2", "2024-05"), ("a3", "2024-05-03")] {
            insert_album(id, date).await.unwrap();
        }
        for (id, date) in [
            ("b1", "24"),
            ("b2", "2024/05/03"),
            ("b3", "2024-5"),
            ("b4", "2024-05-03T00:00"),
        ] {
            assert!(
                insert_album(id, date).await.is_err(),
                "{date} should be rejected"
            );
        }
    }

    #[tokio::test]
    async fn usernames_are_unique_case_insensitively() {
        let db = Database::open_in_memory().await.unwrap();
        insert_user(&db, "u1", "Alice").await.unwrap();
        assert!(insert_user(&db, "u2", "alice").await.is_err());
    }

    #[tokio::test]
    async fn deleting_a_user_cascades_to_credentials_and_permissions() {
        let db = Database::open_in_memory().await.unwrap();
        insert_user(&db, "u1", "alice").await.unwrap();
        insert_library(&db, "lib1", "/music").await;

        sqlx::query(
            "INSERT INTO devices (id, user_id, name, token_hash, created_at)
             VALUES ('d1', 'u1', 'phone', zeroblob(32), ?)",
        )
        .bind(NOW)
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO library_permissions (user_id, library_id, created_at)
             VALUES ('u1', 'lib1', ?)",
        )
        .bind(NOW)
        .execute(db.pool())
        .await
        .unwrap();

        sqlx::query("DELETE FROM users WHERE id = 'u1'")
            .execute(db.pool())
            .await
            .unwrap();

        assert_eq!(count(&db, "devices").await, 0);
        assert_eq!(count(&db, "library_permissions").await, 0);
        assert_eq!(count(&db, "libraries").await, 1);
    }

    #[tokio::test]
    async fn token_hashes_must_be_sha256_sized() {
        let db = Database::open_in_memory().await.unwrap();
        insert_user(&db, "u1", "alice").await.unwrap();

        let result = sqlx::query(
            "INSERT INTO devices (id, user_id, name, token_hash, created_at)
             VALUES ('d1', 'u1', 'phone', zeroblob(16), ?)",
        )
        .bind(NOW)
        .execute(db.pool())
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn track_paths_are_unique_per_library_and_history_survives_track_removal() {
        let db = Database::open_in_memory().await.unwrap();
        insert_user(&db, "u1", "alice").await.unwrap();
        insert_library(&db, "lib1", "/music/a").await;
        insert_library(&db, "lib2", "/music/b").await;

        let insert_track = |id: &'static str, library_id: &'static str| {
            sqlx::query(
                "INSERT INTO tracks (id, library_id, relative_path, title, duration_ms, format,
                                     file_size_bytes, file_modified_at, pid, created_at, updated_at)
                 VALUES (?, ?, 'song.flac', 'Song', 1000, 'flac', 10, ?, 'pid', ?, ?)",
            )
            .bind(id)
            .bind(library_id)
            .bind(NOW)
            .bind(NOW)
            .bind(NOW)
            .execute(db.pool())
        };
        insert_track("t1", "lib1").await.unwrap();
        insert_track("t2", "lib2").await.unwrap();
        assert!(insert_track("t3", "lib1").await.is_err());

        sqlx::query(
            "INSERT INTO playback_events (id, user_id, track_id, kind, started_at, listened_ms, created_at)
             VALUES ('e1', 'u1', 't1', 'play', ?, 1000, ?)",
        )
        .bind(NOW)
        .bind(NOW)
        .execute(db.pool())
        .await
        .unwrap();

        sqlx::query("DELETE FROM libraries WHERE id = 'lib1'")
            .execute(db.pool())
            .await
            .unwrap();

        assert_eq!(count(&db, "tracks").await, 1);
        let track_id: Option<String> =
            sqlx::query_scalar("SELECT track_id FROM playback_events WHERE id = 'e1'")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(track_id, None);
    }
}
