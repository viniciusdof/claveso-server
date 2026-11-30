use std::path::{Path, PathBuf};

use thiserror::Error;
use uuid::Uuid;

use crate::db::{Database, now_ms};
use sqlx_otel::QueryAnnotateExt as _;

const MAX_NAME_CHARS: usize = 100;
const MAX_LISTED_DIRS: usize = 500;

#[derive(Debug, Error)]
pub enum LibraryError {
    #[error("name must not be empty")]
    EmptyName,

    #[error("name must be at most {MAX_NAME_CHARS} characters")]
    NameTooLong,

    #[error("a library named {0:?} already exists")]
    NameTaken(String),

    #[error("path must be absolute")]
    RelativePath,

    #[error("cannot read {path}: {source}")]
    Unreadable {
        path: String,

        #[source]
        source: std::io::Error,
    },

    #[error("{0} is not a directory")]
    NotADirectory(String),

    #[error("path is not valid UTF-8")]
    NonUtf8Path,

    #[error("{path} overlaps library {library:?}")]
    Overlaps { path: String, library: String },

    #[error("library not found")]
    NotFound,

    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Library {
    pub id: String,
    pub name: String,
    pub root_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibrarySummary {
    pub id: String,
    pub name: String,
    pub root_path: String,
    pub user_count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirListing {
    pub path: String,
    pub parent: Option<String>,
    pub subdirs: Vec<String>,
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub struct LibraryService {
    db: Database,
}

impl LibraryService {
    #[must_use]
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    #[tracing::instrument(skip(self))]
    pub async fn list(&self) -> Result<Vec<LibrarySummary>, LibraryError> {
        let rows = sqlx::query!(
            r#"SELECT l.id, l.name, l.root_path, COUNT(p.user_id) AS "user_count!: i64"
               FROM libraries l
               LEFT JOIN library_permissions p ON p.library_id = l.id
               GROUP BY l.id
               ORDER BY l.name"#,
        )
        .with_operation("SELECT", "libraries")
        .fetch_all(self.db.pool())
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| LibrarySummary {
                id: row.id,
                name: row.name,
                root_path: row.root_path,
                user_count: row.user_count,
            })
            .collect())
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn get(&self, id: &str) -> Result<Library, LibraryError> {
        sqlx::query_as!(
            Library,
            "SELECT id, name, root_path FROM libraries WHERE id = ?",
            id
        )
        .with_operation("SELECT", "libraries")
        .fetch_optional(self.db.pool())
        .await?
        .ok_or(LibraryError::NotFound)
    }

    /// Stores the canonical path, so symlinks and `..` cannot dodge the overlap check.
    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn create(&self, name: &str, path: &str) -> Result<String, LibraryError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(LibraryError::EmptyName);
        }
        if name.chars().count() > MAX_NAME_CHARS {
            return Err(LibraryError::NameTooLong);
        }
        let root = canonical_dir(path.trim()).await?;
        let root = root.to_str().ok_or(LibraryError::NonUtf8Path)?;

        let existing = sqlx::query!("SELECT name, root_path FROM libraries")
            .with_operation("SELECT", "libraries")
            .fetch_all(self.db.pool())
            .await?;
        let roots = existing
            .iter()
            .map(|l| (l.name.as_str(), l.root_path.as_str()));
        if let Some(library) = overlapping(Path::new(root), roots) {
            return Err(LibraryError::Overlaps {
                path: root.to_owned(),
                library: library.to_owned(),
            });
        }

        let id = Uuid::now_v7().to_string();
        let now = now_ms();
        let result = sqlx::query!(
            "INSERT INTO libraries (id, name, root_path, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?)",
            id,
            name,
            root,
            now,
            now,
        )
        .with_operation("INSERT", "libraries")
        .execute(self.db.pool())
        .await;
        match result {
            Ok(_) => {
                tracing::info!(library_id = %id, root, "library created");
                Ok(id)
            }
            Err(sqlx::Error::Database(err)) if err.is_unique_violation() => {
                Err(LibraryError::NameTaken(name.to_owned()))
            }
            Err(err) => Err(err.into()),
        }
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn delete(&self, id: &str) -> Result<(), LibraryError> {
        let deleted = sqlx::query!("DELETE FROM libraries WHERE id = ?", id)
            .with_operation("DELETE", "libraries")
            .execute(self.db.pool())
            .await?
            .rows_affected();
        if deleted == 0 {
            return Err(LibraryError::NotFound);
        }
        tracing::info!(library_id = %id, "library deleted");
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    pub async fn granted_user_ids(&self, library_id: &str) -> Result<Vec<String>, LibraryError> {
        Ok(sqlx::query_scalar!(
            "SELECT user_id FROM library_permissions WHERE library_id = ?",
            library_id
        )
        .with_operation("SELECT", "library_permissions")
        .fetch_all(self.db.pool())
        .await?)
    }

    /// Replaces the library's grants with exactly `user_ids`.
    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn set_access(
        &self,
        library_id: &str,
        user_ids: &[String],
    ) -> Result<(), LibraryError> {
        let mut tx = self.db.pool().begin().await?;
        let exists = sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM libraries WHERE id = ?) AS "exists!: bool""#,
            library_id
        )
        .with_operation("SELECT", "libraries")
        .fetch_one(&mut tx)
        .await?;
        if !exists {
            return Err(LibraryError::NotFound);
        }

        sqlx::query!(
            "DELETE FROM library_permissions WHERE library_id = ?",
            library_id
        )
        .with_operation("DELETE", "library_permissions")
        .execute(&mut tx)
        .await?;
        let now = now_ms();
        for user_id in user_ids {
            sqlx::query!(
                "INSERT INTO library_permissions (user_id, library_id, created_at) VALUES (?, ?, ?)",
                user_id,
                library_id,
                now,
            )
            .with_operation("INSERT", "library_permissions")
            .execute(&mut tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    pub async fn accessible(
        &self,
        user_id: &str,
    ) -> Result<Vec<claveso_protocol::Library>, LibraryError> {
        Ok(sqlx::query_as!(
            claveso_protocol::Library,
            "SELECT l.id, l.name
             FROM libraries l
             JOIN library_permissions p ON p.library_id = l.id
             WHERE p.user_id = ?
             ORDER BY l.name",
            user_id
        )
        .with_operation("SELECT", "libraries")
        .fetch_all(self.db.pool())
        .await?)
    }
}

/// Subfolders of `path` for picking a library root: hidden ones are skipped, symlinks followed.
#[tracing::instrument(err(level = "info"))]
pub async fn list_subdirs(path: &str) -> Result<DirListing, LibraryError> {
    let root = canonical_dir(path.trim()).await?;
    let unreadable = |source| LibraryError::Unreadable {
        path: path.to_owned(),
        source,
    };
    let mut entries = tokio::fs::read_dir(&root).await.map_err(unreadable)?;
    let mut subdirs = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(unreadable)? {
        let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
            continue;
        };
        let is_dir = tokio::fs::metadata(entry.path())
            .await
            .is_ok_and(|meta| meta.is_dir());
        if is_dir && !name.starts_with('.') {
            subdirs.push(name);
        }
    }
    subdirs.sort_by_key(|name| name.to_lowercase());
    let truncated = subdirs.len() > MAX_LISTED_DIRS;
    subdirs.truncate(MAX_LISTED_DIRS);

    let to_string = |p: &Path| {
        p.to_str()
            .map(ToOwned::to_owned)
            .ok_or(LibraryError::NonUtf8Path)
    };
    Ok(DirListing {
        path: to_string(&root)?,
        parent: root.parent().map(to_string).transpose()?,
        subdirs,
        truncated,
    })
}

async fn canonical_dir(path: &str) -> Result<PathBuf, LibraryError> {
    if !Path::new(path).is_absolute() {
        return Err(LibraryError::RelativePath);
    }
    let unreadable = |source| LibraryError::Unreadable {
        path: path.to_owned(),
        source,
    };
    let root = tokio::fs::canonicalize(path).await.map_err(unreadable)?;
    if !tokio::fs::metadata(&root)
        .await
        .map_err(unreadable)?
        .is_dir()
    {
        return Err(LibraryError::NotADirectory(path.to_owned()));
    }
    let _readable = tokio::fs::read_dir(&root).await.map_err(unreadable)?;
    Ok(root)
}

/// Name of the first library whose root contains, or lies inside, `root`.
fn overlapping<'a>(
    root: &Path,
    mut existing: impl Iterator<Item = (&'a str, &'a str)>,
) -> Option<&'a str> {
    existing
        .find(|(_, other)| root.starts_with(other) || Path::new(other).starts_with(root))
        .map(|(name, _)| name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh directory under the system temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("claveso-lib-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(std::fs::canonicalize(dir).unwrap())
        }

        fn child(&self, name: &str) -> String {
            let path = self.0.join(name);
            std::fs::create_dir_all(&path).unwrap();
            path.to_str().unwrap().to_owned()
        }

        fn path(&self) -> &str {
            self.0.to_str().unwrap()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn service() -> LibraryService {
        LibraryService::new(Database::open_in_memory().await.unwrap())
    }

    async fn user(service: &LibraryService, id: &str) {
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, created_at, updated_at)
             VALUES (?, ?, 'hash', 0, 0)",
        )
        .bind(id)
        .bind(id)
        .execute(service.db.pool())
        .await
        .unwrap();
    }

    #[test]
    fn overlap_is_detected_in_both_directions_but_not_for_siblings() {
        let existing = [("Music", "/srv/music"), ("Audiobooks", "/srv/books")];
        let check = |root: &str| overlapping(Path::new(root), existing.iter().copied());

        assert_eq!(check("/srv/music"), Some("Music"));
        assert_eq!(check("/srv/music/jazz"), Some("Music"));
        assert_eq!(check("/srv"), Some("Music"));
        assert_eq!(
            check("/srv/musicals"),
            None,
            "component-wise, not a string prefix"
        );
        assert_eq!(check("/data"), None);
    }

    #[tokio::test]
    async fn creates_libraries_with_canonical_paths() {
        let libraries = service().await;
        let dir = TempDir::new();
        let music = dir.child("music");

        let dotted = format!("{}/music/../music/", dir.path());
        let id = libraries.create(" Music ", &dotted).await.unwrap();

        let library = libraries.get(&id).await.unwrap();
        assert_eq!(library.name, "Music");
        assert_eq!(library.root_path, music);
    }

    #[tokio::test]
    async fn rejects_bad_names_and_paths() {
        let libraries = service().await;
        let dir = TempDir::new();
        let music = dir.child("music");
        let file = format!("{}/file.txt", dir.path());
        std::fs::write(&file, b"").unwrap();
        libraries.create("Music", &music).await.unwrap();

        let cases = [
            ("  ", music.clone()),
            (&*"x".repeat(101), dir.child("long")),
            ("music", dir.child("other")),
            ("Relative", "music".to_owned()),
            ("Missing", format!("{}/missing", dir.path())),
            ("File", file),
            ("Inside", dir.child("music/jazz")),
            ("Outside", dir.path().to_owned()),
        ];
        let errors: Vec<String> = create_errors(&libraries, &cases).await;
        let expected = [
            "EmptyName",
            "NameTooLong",
            "NameTaken",
            "RelativePath",
            "Unreadable",
            "NotADirectory",
            "Overlaps",
            "Overlaps",
        ];
        assert_eq!(errors, expected);
        assert_eq!(libraries.list().await.unwrap().len(), 1);
    }

    async fn create_errors(libraries: &LibraryService, cases: &[(&str, String)]) -> Vec<String> {
        let mut errors = Vec::new();
        for (name, path) in cases {
            let err = libraries.create(name, path).await.unwrap_err();
            let debug = format!("{err:?}");
            errors.push(debug.split(['(', ' ', '{']).next().unwrap().to_owned());
        }
        errors
    }

    #[tokio::test]
    async fn lists_visible_subfolders_sorted_with_parent() {
        let dir = TempDir::new();
        for name in ["beta", "Alpha", ".hidden", "gamma/inner"] {
            dir.child(name);
        }
        std::fs::write(dir.0.join("song.flac"), b"").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.0.join("beta"), dir.0.join("linked")).unwrap();

        let listing = list_subdirs(&format!("{}/beta/..", dir.path()))
            .await
            .unwrap();
        assert_eq!(listing.path, dir.path(), "canonical");
        assert_eq!(
            listing.parent.as_deref(),
            dir.0.parent().and_then(Path::to_str)
        );
        #[cfg(unix)]
        assert_eq!(listing.subdirs, ["Alpha", "beta", "gamma", "linked"]);
        assert!(!listing.truncated);

        let root = list_subdirs("/").await.unwrap();
        assert_eq!(root.parent, None);
        assert!(matches!(
            list_subdirs("relative").await,
            Err(LibraryError::RelativePath)
        ));
    }

    #[tokio::test]
    async fn access_is_replaced_and_only_granted_libraries_are_listed() {
        let libraries = service().await;
        let dir = TempDir::new();
        let music = libraries
            .create("Music", &dir.child("music"))
            .await
            .unwrap();
        let books = libraries
            .create("Books", &dir.child("books"))
            .await
            .unwrap();
        user(&libraries, "alice").await;
        user(&libraries, "bob").await;

        libraries
            .set_access(&music, &["alice".to_owned(), "bob".to_owned()])
            .await
            .unwrap();
        libraries
            .set_access(&books, &["alice".to_owned()])
            .await
            .unwrap();
        libraries
            .set_access(&music, &["alice".to_owned()])
            .await
            .unwrap();

        let names = |libs: Vec<claveso_protocol::Library>| {
            libs.into_iter().map(|l| l.name).collect::<Vec<_>>()
        };
        assert_eq!(
            names(libraries.accessible("alice").await.unwrap()),
            ["Books", "Music"]
        );
        assert_eq!(libraries.accessible("bob").await.unwrap(), Vec::new());
        assert_eq!(libraries.granted_user_ids(&music).await.unwrap(), ["alice"]);

        let counts: Vec<_> = libraries
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|l| (l.name, l.user_count))
            .collect();
        assert_eq!(counts, [("Books".to_owned(), 1), ("Music".to_owned(), 1)]);
    }

    #[tokio::test]
    async fn deleting_a_library_removes_its_grants() {
        let libraries = service().await;
        let dir = TempDir::new();
        let music = libraries
            .create("Music", &dir.child("music"))
            .await
            .unwrap();
        user(&libraries, "alice").await;
        libraries
            .set_access(&music, &["alice".to_owned()])
            .await
            .unwrap();

        libraries.delete(&music).await.unwrap();
        assert_eq!(libraries.accessible("alice").await.unwrap(), Vec::new());
        assert!(matches!(
            libraries.delete(&music).await,
            Err(LibraryError::NotFound)
        ));
        assert!(matches!(
            libraries.set_access(&music, &[]).await,
            Err(LibraryError::NotFound)
        ));
    }
}
