use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

use crate::db::{Database, MIGRATOR, ServerLock, now_ms, utc_parts};
use crate::metrics::Metrics;
use crate::settings::SettingsService;

const PREFIX: &str = "claveso-";
const SUFFIX: &str = ".db";

#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error("cannot use {path}: {source}")]
    Io {
        path: PathBuf,

        #[source]
        source: std::io::Error,
    },

    #[error("database error: {0}")]
    Sql(#[from] sqlx::Error),

    #[error(transparent)]
    Database(#[from] crate::error::DatabaseError),

    #[error(transparent)]
    Lock(#[from] crate::db::ServerLockError),

    #[error("the backup failed its integrity check: {0}")]
    Corrupt(String),

    #[error("the backup was made by another claveso version; restore it with that binary")]
    Migrations,

    #[error("the path {0} is not valid UTF-8")]
    NotUtf8(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupFile {
    pub path: PathBuf,
    pub bytes: u64,
    pub modified: i64,
}

impl BackupFile {
    #[must_use]
    pub fn name(&self) -> String {
        self.path
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
    }
}

fn io(path: &Path, source: std::io::Error) -> BackupError {
    BackupError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn modified(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

fn stamp(ms: i64) -> String {
    let (year, month, day, hour, minute, second) = utc_parts(ms);
    let millis = ms.rem_euclid(1000);
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}-{millis:03}")
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

pub async fn create(db: &Database, dir: &Path) -> Result<BackupFile, BackupError> {
    create_named(db, dir, &stamp(now_ms())).await
}

pub async fn create_at(db: &Database, path: &Path) -> Result<BackupFile, BackupError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|source| io(parent, source))?;
    }
    vacuum(db, path).await
}

async fn create_named(db: &Database, dir: &Path, name: &str) -> Result<BackupFile, BackupError> {
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|source| io(dir, source))?;
    vacuum(db, &dir.join(format!("{PREFIX}{name}{SUFFIX}"))).await
}

async fn vacuum(db: &Database, path: &Path) -> Result<BackupFile, BackupError> {
    let tmp = with_suffix(path, ".tmp");
    let target = tmp
        .to_str()
        .ok_or_else(|| BackupError::NotUtf8(tmp.clone()))?;
    let _ = tokio::fs::remove_file(&tmp).await;
    sqlx::query("VACUUM INTO ?")
        .bind(target)
        .execute(db.pool())
        .await?;
    tokio::fs::rename(&tmp, path)
        .await
        .map_err(|source| io(&tmp, source))?;
    let meta = tokio::fs::metadata(path)
        .await
        .map_err(|source| io(path, source))?;
    Ok(BackupFile {
        path: path.to_path_buf(),
        bytes: meta.len(),
        modified: modified(&meta),
    })
}

pub async fn list(dir: &Path) -> Result<Vec<BackupFile>, BackupError> {
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(io(dir, source)),
    };
    let mut files = Vec::new();
    loop {
        let entry = match entries.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(source) => return Err(io(dir, source)),
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(PREFIX) || !name.ends_with(SUFFIX) {
            continue;
        }
        let path = entry.path();
        let meta = tokio::fs::metadata(&path)
            .await
            .map_err(|source| io(&path, source))?;
        if !meta.is_file() {
            continue;
        }
        files.push(BackupFile {
            path,
            bytes: meta.len(),
            modified: modified(&meta),
        });
    }
    files.sort_by(|left, right| right.path.cmp(&left.path));
    Ok(files)
}

pub async fn prune(dir: &Path, keep: u32) -> Result<u64, BackupError> {
    let keep = usize::try_from(keep).unwrap_or(usize::MAX).max(1);
    let mut removed = 0_u64;
    for file in list(dir).await?.into_iter().skip(keep) {
        tokio::fs::remove_file(&file.path)
            .await
            .map_err(|source| io(&file.path, source))?;
        removed += 1;
    }
    Ok(removed)
}

fn due(last: Option<i64>, now: i64, interval: Duration) -> bool {
    let interval = i64::try_from(interval.as_millis()).unwrap_or(i64::MAX);
    last.is_none_or(|last| now.saturating_sub(last) >= interval)
}

async fn verify(path: &Path) -> Result<(), BackupError> {
    let options = SqliteConnectOptions::new().filename(path).read_only(true);
    let pool: SqlitePool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await?;
    let check: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&pool)
        .await?;
    let rows: Vec<(i64, Vec<u8>)> =
        sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&pool)
            .await?;
    pool.close().await;
    if check != "ok" {
        return Err(BackupError::Corrupt(check));
    }
    let expected: Vec<(i64, Vec<u8>)> = MIGRATOR
        .iter()
        .map(|migration| (migration.version, migration.checksum.to_vec()))
        .collect();
    if rows != expected {
        return Err(BackupError::Migrations);
    }
    Ok(())
}

async fn remove(path: &Path) -> Result<(), BackupError> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(io(path, source)),
    }
}

/// Replaces the database with `backup`, leaving a copy of the current one; the lock proves no server is running.
#[tracing::instrument(skip_all, fields(backup = %backup.display()), err(level = "info"))]
pub async fn restore(
    backup: &Path,
    data_dir: &Path,
    backups_dir: &Path,
    database: &Path,
) -> Result<PathBuf, BackupError> {
    let _lock = ServerLock::try_acquire(data_dir)?;
    verify(backup).await?;
    let db = Database::open(database).await?;
    let safety = create(&db, backups_dir).await?;
    db.close().await;
    remove(&with_suffix(database, "-wal")).await?;
    remove(&with_suffix(database, "-shm")).await?;

    let tmp = with_suffix(database, ".restore");
    tokio::fs::copy(backup, &tmp)
        .await
        .map_err(|source| io(&tmp, source))?;
    tokio::fs::OpenOptions::new()
        .write(true)
        .open(&tmp)
        .await
        .map_err(|source| io(&tmp, source))?
        .sync_all()
        .await
        .map_err(|source| io(&tmp, source))?;
    tokio::fs::rename(&tmp, database)
        .await
        .map_err(|source| io(&tmp, source))?;
    tracing::info!(backup = %backup.display(), safety = %safety.path.display(), "database restored");
    Ok(safety.path)
}

#[derive(Clone)]
pub struct BackupService(Arc<Inner>);

struct Inner {
    db: Database,
    settings: SettingsService,
    dir: PathBuf,
    metrics: Metrics,
    creating: Arc<tokio::sync::Mutex<()>>,
}

impl std::fmt::Debug for BackupService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackupService").finish_non_exhaustive()
    }
}

impl BackupService {
    #[must_use]
    pub fn new(db: Database, settings: SettingsService, dir: PathBuf, metrics: Metrics) -> Self {
        Self(Arc::new(Inner {
            db,
            settings,
            dir,
            metrics,
            creating: Arc::new(tokio::sync::Mutex::new(())),
        }))
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.0.dir
    }

    /// Spawns a backup off the request; `false` while one is already running.
    #[must_use]
    pub fn start(&self) -> bool {
        let Ok(guard) = Arc::clone(&self.0.creating).try_lock_owned() else {
            return false;
        };
        let service = self.clone();
        tokio::spawn(async move {
            let _guard = guard;
            if let Err(err) = service.create_locked().await {
                tracing::warn!(error = %err, "backup failed");
            }
        });
        true
    }

    pub async fn create(&self) -> Result<BackupFile, BackupError> {
        let _guard = Arc::clone(&self.0.creating).lock_owned().await;
        self.create_locked().await
    }

    #[tracing::instrument(name = "backup.create", skip_all, err(level = "info"))]
    async fn create_locked(&self) -> Result<BackupFile, BackupError> {
        let started = Instant::now();
        let result = create(&self.0.db, &self.0.dir).await;
        self.0.metrics.backup(result.is_ok(), started.elapsed());
        result
    }

    #[tracing::instrument(name = "backup.list", skip_all, err(level = "info"))]
    pub async fn list(&self) -> Result<Vec<BackupFile>, BackupError> {
        list(&self.0.dir).await
    }

    #[tracing::instrument(name = "backup.scheduled", skip_all, err(level = "info"))]
    pub async fn run_due(&self) -> Result<u64, BackupError> {
        let settings = self.0.settings.current();
        let Some(interval) = settings.backup.interval() else {
            return Ok(0);
        };
        let last = self.list().await?.first().map(|backup| backup.modified);
        if !due(last, now_ms(), interval) {
            return Ok(0);
        }
        self.create().await?;
        prune(&self.0.dir, settings.backup.keep).await
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;
    use crate::testing::TempDir;

    async fn database(dir: &TempDir) -> Database {
        Database::open(&dir.join("claveso.db")).await.unwrap()
    }

    async fn insert_user(db: &Database, username: &str) {
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, created_at, updated_at)
             VALUES (?, ?, 'hash', 0, 0)",
        )
        .bind(db.new_id().unwrap())
        .bind(username)
        .execute(db.pool())
        .await
        .unwrap();
    }

    async fn usernames(path: &Path) -> Vec<String> {
        let options = SqliteConnectOptions::new().filename(path).read_only(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        let names = sqlx::query_scalar("SELECT username FROM users ORDER BY username")
            .fetch_all(&pool)
            .await
            .unwrap();
        pool.close().await;
        names
    }

    #[test]
    fn names_sort_chronologically_and_due_follows_the_interval() {
        assert_eq!(stamp(0), "19700101-000000-000");
        assert_eq!(stamp(951_782_400_500), "20000229-000000-500");
        assert_eq!(stamp(-1_000), "19691231-235959-000");

        let hour = Duration::from_hours(1);
        assert!(due(None, 1_000, hour), "the first backup is always due");
        assert!(!due(Some(0), 3_599_999, hour));
        assert!(due(Some(0), 3_600_000, hour));
    }

    #[tokio::test]
    async fn creates_a_complete_backup_and_restores_it() {
        let dir = TempDir::new();
        let db = database(&dir).await;
        insert_user(&db, "alice").await;
        let backup = create(&db, &dir.join("backups")).await.unwrap();
        assert!(backup.bytes > 0);

        insert_user(&db, "bob").await;
        db.close().await;
        assert_eq!(
            usernames(&dir.join("claveso.db")).await,
            ["alice", "bob"],
            "the source kept the new user"
        );

        assert_eq!(usernames(&backup.path).await, ["alice"]);

        let safety = restore(
            &backup.path,
            &dir.join("data"),
            &dir.join("backups"),
            &dir.join("claveso.db"),
        )
        .await
        .unwrap();
        assert!(safety.exists(), "the current database was copied first");
        assert_eq!(usernames(&dir.join("claveso.db")).await, ["alice"]);
        assert!(!dir.join("claveso.db-wal").exists());
    }

    #[tokio::test]
    async fn lists_only_backups_and_prunes_the_oldest() {
        let dir = TempDir::new();
        let backups = dir.join("backups");
        tokio::fs::create_dir_all(&backups).await.unwrap();
        for name in [
            "claveso-20260101-000000.db",
            "claveso-20260102-000000.db",
            "claveso-20260103-000000.db.tmp",
            "other.db",
        ] {
            tokio::fs::write(backups.join(name), b"x").await.unwrap();
        }
        let oldest = backups.join("claveso-20260101-000000.db");
        std::fs::File::options()
            .write(true)
            .open(&oldest)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_hours(1))
            .unwrap();

        let names: Vec<String> = list(&backups)
            .await
            .unwrap()
            .into_iter()
            .map(|backup| backup.name())
            .collect();
        assert_eq!(
            names,
            ["claveso-20260102-000000.db", "claveso-20260101-000000.db"]
        );

        assert_eq!(prune(&backups, 1).await.unwrap(), 1);
        assert_eq!(
            list(&backups).await.unwrap()[0].name(),
            "claveso-20260102-000000.db"
        );
    }

    #[tokio::test]
    async fn refuses_a_foreign_or_changed_backup() {
        let dir = TempDir::new();
        let db = database(&dir).await;
        insert_user(&db, "alice").await;
        let backup = create(&db, &dir.join("backups")).await.unwrap();
        db.close().await;

        let foreign = dir.join("foreign.db");
        tokio::fs::write(&foreign, b"not sqlite").await.unwrap();
        assert!(verify(&foreign).await.is_err());

        let options = SqliteConnectOptions::new().filename(&backup.path);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::query("UPDATE _sqlx_migrations SET checksum = x'00'")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        assert!(matches!(
            verify(&backup.path).await,
            Err(BackupError::Migrations)
        ));
    }

    #[tokio::test]
    async fn only_one_backup_runs_at_a_time() {
        let dir = TempDir::new();
        let db = database(&dir).await;
        let settings = SettingsService::new(
            db.clone(),
            Metrics::new(),
            crate::settings::Settings::default(),
        );
        let backups = dir.join("backups");
        let service = BackupService::new(db.clone(), settings, backups.clone(), Metrics::new());

        assert!(service.start());
        assert!(!service.start(), "a second one waits");
        let count = |wanted: usize| {
            let backups = backups.clone();
            async move {
                loop {
                    if list(&backups).await.unwrap().len() >= wanted {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), count(1))
            .await
            .unwrap();
        let freed = async {
            while !service.start() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), freed)
            .await
            .expect("the slot is free again");
        tokio::time::timeout(Duration::from_secs(10), count(2))
            .await
            .unwrap();
        db.close().await;
    }

    #[tokio::test]
    async fn scheduled_backups_follow_the_interval() {
        let dir = TempDir::new();
        let db = database(&dir).await;
        let settings = SettingsService::new(
            db.clone(),
            Metrics::new(),
            crate::settings::Settings::default(),
        );
        let backups = dir.join("backups");
        let service = BackupService::new(
            db.clone(),
            settings.clone(),
            backups.clone(),
            Metrics::new(),
        );

        assert_eq!(service.run_due().await.unwrap(), 0);
        assert_eq!(list(&backups).await.unwrap().len(), 1);
        assert_eq!(service.run_due().await.unwrap(), 0);
        assert_eq!(list(&backups).await.unwrap().len(), 1, "not due yet");

        let mut disabled = crate::settings::Settings::default();
        disabled.backup.interval_hours = 0;
        settings.replace(disabled);
        assert_eq!(service.run_due().await.unwrap(), 0);
        assert_eq!(list(&backups).await.unwrap().len(), 1, "turned off");
        db.close().await;
    }

    #[tokio::test]
    async fn restore_refuses_while_a_server_holds_the_lock() {
        let dir = TempDir::new();
        let db = database(&dir).await;
        insert_user(&db, "alice").await;
        let backup = create(&db, &dir.join("backups")).await.unwrap();
        db.close().await;

        let _lock = ServerLock::try_acquire(&dir.join("data")).unwrap();
        assert!(matches!(
            restore(
                &backup.path,
                &dir.join("data"),
                &dir.join("backups"),
                &dir.join("claveso.db"),
            )
            .await,
            Err(BackupError::Lock(_))
        ));
    }
}
