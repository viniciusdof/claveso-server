use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use lofty::config::WriteOptions;
use lofty::prelude::*;
use lofty::tag::{ItemValue, Tag, TagItem};

use tokio_util::sync::CancellationToken;

use crate::catalog::ScanReport;
use crate::catalog::scan::scan_library;
use crate::db::Database;
use crate::library::Library;
use crate::settings::TagRules;

/// Removed on drop, even if a test panics.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("claveso-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(std::fs::canonicalize(dir).unwrap())
    }

    pub fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }

    pub fn join(&self, relative: &str) -> PathBuf {
        self.0.join(relative)
    }

    pub fn child(&self, relative: &str) -> String {
        let path = self.join(relative);
        std::fs::create_dir_all(&path).unwrap();
        path.to_str().unwrap().to_owned()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(name)
}

pub fn put(root: &Path, relative: &str, source: &str, items: &[(ItemKey, &str)]) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let previous = std::fs::metadata(&path).and_then(|meta| meta.modified());
    std::fs::copy(fixture(source), &path).unwrap();
    if !items.is_empty() {
        retag(&path, items);
    }
    if let Ok(previous) = previous {
        modified_after(&path, previous);
    }
}

pub(crate) fn modified_after(path: &Path, previous: SystemTime) {
    let file = std::fs::File::options()
        .write(true)
        .open(path)
        .or_else(|_| std::fs::File::open(path))
        .unwrap();
    file.set_modified(previous + Duration::from_secs(1))
        .unwrap();
}

pub fn jpeg(width: u32, height: u32) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::RgbImage::new(width, height)
        .write_to(&mut out, image::ImageFormat::Jpeg)
        .unwrap();
    out.into_inner()
}

pub fn embed_cover(path: &Path, bytes: Vec<u8>) {
    use lofty::picture::{MimeType, Picture, PictureType};

    let mut file = lofty::read_from_path(path).unwrap();
    let mut tag = file
        .primary_tag()
        .cloned()
        .unwrap_or_else(|| Tag::new(file.primary_tag_type()));
    tag.push_picture(
        Picture::unchecked(bytes)
            .pic_type(PictureType::CoverFront)
            .mime_type(MimeType::Jpeg)
            .build(),
    );
    file.insert_tag(tag);
    file.save_to_path(path, WriteOptions::default()).unwrap();
}

pub fn retag(path: &Path, items: &[(ItemKey, &str)]) {
    let previous = std::fs::metadata(path).unwrap().modified().unwrap();
    let mut file = lofty::read_from_path(path).unwrap();
    let mut tag = Tag::new(file.primary_tag_type());
    for (key, value) in items {
        tag.push(TagItem::new(*key, ItemValue::Text((*value).to_owned())));
    }
    file.insert_tag(tag);
    file.save_to_path(path, WriteOptions::default()).unwrap();
    modified_after(path, previous);
}

pub async fn user(db: &Database, username: &str) -> i64 {
    let id = db.new_id().unwrap();
    sqlx::query(
        "INSERT INTO users (id, username, password_hash, created_at, updated_at)
         VALUES (?, ?, 'hash', 0, 0)",
    )
    .bind(id)
    .bind(username)
    .execute(db.pool())
    .await
    .unwrap();
    id
}

pub async fn scan(db: &Database, library: &Library) -> ScanReport {
    scan_library(
        db,
        library,
        &TagRules::default(),
        None,
        &CancellationToken::new(),
        |_| {},
        true,
    )
    .await
    .unwrap()
}
