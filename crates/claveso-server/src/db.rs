use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ferroid::generator::{AtomicSnowflakeGenerator, Poll};
use ferroid::id::SnowflakeTwitterId;
use ferroid::time::{DirectClock, TWITTER_EPOCH};

use sqlx::migrate::Migrator;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{QueryBuilder, Sqlite, SqlitePool};
use sqlx_otel::QueryAnnotateExt as _;

use crate::error::DatabaseError;

pub type Tx = sqlx_otel::Transaction<'static, Sqlite>;

pub(crate) static MIGRATOR: Migrator = sqlx::migrate!();

const LOCK_FILE: &str = "server.lock";

type IdGenerator = AtomicSnowflakeGenerator<SnowflakeTwitterId, DirectClock>;

#[derive(Debug, thiserror::Error)]
#[error("system clock moved back {0:?}; refusing to generate ids")]
pub struct ClockMovedBack(Duration);

#[derive(Debug, thiserror::Error)]
pub enum ServerLockError {
    #[error("failed to create {path}: {source}")]
    CreateDir {
        path: PathBuf,

        #[source]
        source: std::io::Error,
    },

    #[error("failed to open {path}: {source}")]
    Open {
        path: PathBuf,

        #[source]
        source: std::io::Error,
    },

    #[error("another claveso-server is already using {path}")]
    Busy { path: PathBuf },

    #[error("failed to lock {path}: {source}")]
    Lock {
        path: PathBuf,

        #[source]
        source: std::io::Error,
    },
}

/// Held for the life of the process; `restore` refuses to run while it is held.
pub struct ServerLock {
    _file: File,
}

impl ServerLock {
    #[tracing::instrument(skip_all, fields(path = %data_dir.display()), err(level = "info"))]
    pub fn try_acquire(data_dir: &Path) -> Result<Self, ServerLockError> {
        create_private_dir(data_dir).map_err(|source| ServerLockError::CreateDir {
            path: data_dir.to_path_buf(),
            source,
        })?;
        let path = data_dir.join(LOCK_FILE);
        let mut options = OpenOptions::new();
        options.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let file = options
            .open(&path)
            .map_err(|source| ServerLockError::Open {
                path: path.clone(),
                source,
            })?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(TryLockError::WouldBlock) => Err(ServerLockError::Busy { path }),
            Err(TryLockError::Error(source)) => Err(ServerLockError::Lock { path, source }),
        }
    }
}

const BUDGET_CHECK_OPS: i32 = 1_000;

const SQLITE_INTERRUPT: &str = "9";

#[derive(Debug, thiserror::Error)]
pub enum BudgetError {
    #[error("the query ran past its {0:?} budget")]
    Exceeded(Duration),

    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

#[derive(Clone)]
pub struct Database {
    pool: sqlx_otel::Pool<Sqlite>,
    raw: SqlitePool,
    ids: Arc<IdGenerator>,
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database")
            .field("pool", &self.pool)
            .finish_non_exhaustive()
    }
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
        let raw = pool.clone();
        let pool = sqlx_otel::PoolBuilder::from(pool)
            .with_pool_name("claveso")
            .with_database("claveso")
            .build();
        let ids = IdGenerator::new(0, DirectClock::with_epoch(TWITTER_EPOCH));
        Ok(Self {
            pool,
            raw,
            ids: Arc::new(ids),
        })
    }

    pub fn new_id(&self) -> Result<i64, ClockMovedBack> {
        loop {
            match self.ids.poll_id() {
                Poll::Ready { id } => return Ok(id.to_raw().cast_signed()),
                Poll::Pending { yield_for } if yield_for <= Duration::from_millis(1) => {
                    std::thread::yield_now();
                }
                Poll::Pending { yield_for } => return Err(ClockMovedBack(yield_for)),
            }
        }
    }

    #[must_use]
    pub fn pool(&self) -> &sqlx_otel::Pool<Sqlite> {
        &self.pool
    }

    pub async fn fetch_ids_within(
        &self,
        mut query: QueryBuilder<Sqlite>,
        budget: Duration,
    ) -> Result<Vec<i64>, BudgetError> {
        let raw = self.raw.clone();
        let task = tokio::spawn(async move {
            let mut conn = raw.acquire().await?;
            let deadline = Instant::now() + budget;
            conn.lock_handle()
                .await?
                .set_progress_handler(BUDGET_CHECK_OPS, move || Instant::now() < deadline);
            let result = query
                .build_query_scalar::<i64>()
                .fetch_all(&mut *conn)
                .await;
            conn.lock_handle().await?.remove_progress_handler();
            result
        });
        match task.await.map_err(|_| sqlx::Error::WorkerCrashed)? {
            Err(err)
                if err
                    .as_database_error()
                    .and_then(sqlx::error::DatabaseError::code)
                    .as_deref()
                    == Some(SQLITE_INTERRUPT) =>
            {
                Err(BudgetError::Exceeded(budget))
            }
            result => Ok(result?),
        }
    }

    pub async fn begin_write(&self) -> Result<Tx, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM scan_state WHERE 0")
            .with_operation("DELETE", "scan_state")
            .execute(&mut tx)
            .await?;
        Ok(tx)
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

/// `(year, month, day, hour, minute, second)` in UTC.
#[must_use]
pub fn utc_parts(ms: i64) -> (i64, i64, i64, i64, i64, i64) {
    let secs = ms.div_euclid(1000);
    let (days, time) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's days-to-civil algorithm.
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day, time / 3600, time % 3600 / 60, time % 60)
}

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
    use std::os::unix::fs::OpenOptionsExt as _;

    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    const NOW: i64 = 1_764_460_800_000;

    async fn insert_user(db: &Database, id: i64, username: &str) -> Result<(), sqlx::Error> {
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

    async fn insert_library(db: &Database, id: i64, root: &str) {
        sqlx::query(
            "INSERT INTO libraries (id, name, root_path, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(id.to_string())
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
        let dir = TempDir::new();
        let path = dir.join("nested/claveso.db");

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

        Database::open(&path).await.unwrap().close().await;
    }

    #[tokio::test]
    async fn a_write_transaction_that_reads_first_survives_other_writers() {
        let dir = TempDir::new();
        let db = Database::open(&dir.join("claveso.db")).await.unwrap();

        let mut tx = db.begin_write().await.unwrap();
        count_in(&mut tx).await;
        let mut other = db.pool().acquire().await.unwrap();
        sqlx::query("PRAGMA busy_timeout = 0")
            .execute(&mut other)
            .await
            .unwrap();
        let insert_other = || {
            sqlx::query(
                "INSERT INTO users (id, username, password_hash, created_at, updated_at)
                 VALUES (1, 'meanwhile', 'hash', 0, 0)",
            )
        };
        let refused = insert_other().execute(&mut other).await.unwrap_err();
        assert_eq!(
            refused
                .as_database_error()
                .and_then(sqlx::error::DatabaseError::code)
                .as_deref(),
            Some("5"),
            "{refused}"
        );
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, created_at, updated_at)
             VALUES (2, 'after read', 'hash', 0, 0)",
        )
        .execute(&mut tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        insert_other().execute(&mut other).await.unwrap();
        drop(other);
        assert_eq!(count(&db, "users").await, 2);
    }

    async fn count_in(tx: &mut Tx) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM users")
            .fetch_one(&mut *tx)
            .await
            .unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn database_files_are_private_even_in_an_existing_open_dir() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = dir.join("claveso.db");

        let db = Database::open(&path).await.unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        for file in ["claveso.db", "claveso.db-wal", "claveso.db-shm"] {
            assert_eq!(mode(&dir.join(file)), 0o600, "{file}");
        }
        db.close().await;
    }

    #[tokio::test]
    async fn fts5_is_available() {
        let db = Database::open_in_memory().await.unwrap();
        sqlx::query("CREATE VIRTUAL TABLE fts_probe USING fts5(body)")
            .execute(db.pool())
            .await
            .unwrap();
    }

    #[test]
    fn the_server_lock_is_exclusive_until_it_is_dropped() {
        let dir = TempDir::new();
        let data = PathBuf::from(dir.path());

        let first = ServerLock::try_acquire(&data).unwrap();
        assert!(matches!(
            ServerLock::try_acquire(&data),
            Err(ServerLockError::Busy { .. })
        ));
        drop(first);
        assert!(ServerLock::try_acquire(&data).is_ok());
    }

    #[tokio::test]
    async fn album_release_dates_keep_partial_iso_precision_only() {
        let db = Database::open_in_memory().await.unwrap();
        insert_library(&db, 17, "/music").await;

        let insert_album = |id: i64, release_date: &'static str| {
            sqlx::query(
                "INSERT INTO albums (id, library_id, title, release_date, pid, created_at, updated_at)
                 VALUES (?, 17, 'Album', ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(release_date)
            .bind(format!("pid-{id}"))
            .bind(NOW)
            .bind(NOW)
            .execute(db.pool())
        };

        for (id, date) in [(49, "2024"), (50, "2024-05"), (51, "2024-05-03")] {
            insert_album(id, date).await.unwrap();
        }
        for (id, date) in [
            (65, "24"),
            (66, "2024/05/03"),
            (67, "2024-5"),
            (68, "2024-05-03T00:00"),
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
        insert_user(&db, 1, "Alice").await.unwrap();
        assert!(insert_user(&db, 2, "alice").await.is_err());
    }

    #[tokio::test]
    async fn deleting_a_user_cascades_to_credentials_and_permissions() {
        let db = Database::open_in_memory().await.unwrap();
        insert_user(&db, 1, "alice").await.unwrap();
        insert_library(&db, 17, "/music").await;

        sqlx::query(
            "INSERT INTO devices (id, user_id, name, token_hash, created_at)
             VALUES (33, 1, 'phone', zeroblob(32), ?)",
        )
        .bind(NOW)
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO library_permissions (user_id, library_id, created_at)
             VALUES (1, 17, ?)",
        )
        .bind(NOW)
        .execute(db.pool())
        .await
        .unwrap();

        sqlx::query("DELETE FROM users WHERE id = 1")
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
        insert_user(&db, 1, "alice").await.unwrap();

        let result = sqlx::query(
            "INSERT INTO devices (id, user_id, name, token_hash, created_at)
             VALUES (33, 1, 'phone', zeroblob(16), ?)",
        )
        .bind(NOW)
        .execute(db.pool())
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn track_paths_are_unique_per_library_and_history_survives_track_removal() {
        let db = Database::open_in_memory().await.unwrap();
        insert_user(&db, 1, "alice").await.unwrap();
        insert_library(&db, 17, "/music/a").await;
        insert_library(&db, 18, "/music/b").await;

        let insert_track = |id: i64, library_id: i64| {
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
        insert_track(81, 17).await.unwrap();
        insert_track(82, 18).await.unwrap();
        assert!(insert_track(83, 17).await.is_err());

        sqlx::query(
            "INSERT INTO history_entries
                 (id, client_id, user_id, track_id, kind, started_at, listened_ms, created_at)
             VALUES (97, zeroblob(16), 1, 81, 'play', ?, 1000, ?)",
        )
        .bind(NOW)
        .bind(NOW)
        .execute(db.pool())
        .await
        .unwrap();

        sqlx::query("DELETE FROM libraries WHERE id = 17")
            .execute(db.pool())
            .await
            .unwrap();

        assert_eq!(count(&db, "tracks").await, 1);
        let track_id: Option<i64> =
            sqlx::query_scalar("SELECT track_id FROM history_entries WHERE id = 97")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(track_id, None);
    }
}
