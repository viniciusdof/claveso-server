mod lrc;

use std::io::Read as _;
use std::path::{Path, PathBuf};

use claveso_protocol::{Lyrics, LyricsSource, LyricsText};
use sqlx_otel::QueryAnnotateExt as _;
use thiserror::Error;

use crate::catalog::embedded_lyrics;
use crate::db::Database;
use crate::library::resolve_inside;
use crate::metrics::Metrics;

pub use lrc::parse;

const MAX_SIDECAR_BYTES: u64 = 512 * 1024;

#[derive(Debug, Error)]
pub enum LyricsError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("lyrics i/o failed: {0}")]
    Io(#[from] std::io::Error),

    #[error("cannot read embedded lyrics: {0}")]
    Tags(#[from] lofty::error::FileParseError),

    #[error("lyrics task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

#[must_use]
pub fn is_sidecar(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("lrc"))
}

#[derive(Debug, Clone)]
pub struct LyricsService {
    db: Database,
    metrics: Metrics,
}

impl LyricsService {
    #[must_use]
    pub fn new(db: Database, metrics: Metrics) -> Self {
        Self { db, metrics }
    }

    #[tracing::instrument(skip(self), fields(source, synced), err(level = "info"))]
    pub async fn lyrics(
        &self,
        viewer: Option<i64>,
        track_id: i64,
    ) -> Result<Option<Lyrics>, LyricsError> {
        let lyrics = self.find(viewer, track_id).await?;
        let span = tracing::Span::current();
        if let Some(lyrics) = &lyrics {
            let synced = matches!(lyrics.text, LyricsText::Synced { .. });
            span.record("source", lyrics.source.as_str());
            span.record("synced", synced);
        }
        self.metrics.lyrics(lyrics.as_ref());
        Ok(lyrics)
    }

    async fn find(
        &self,
        viewer: Option<i64>,
        track_id: i64,
    ) -> Result<Option<Lyrics>, LyricsError> {
        let row = sqlx::query!(
            r#"SELECT t.lyrics_path AS "lyrics_path!", l.root_path,
                      t.lyrics_path = t.relative_path AS "embedded!: bool"
               FROM tracks t
               JOIN libraries l ON l.id = t.library_id
               WHERE t.id = ?1 AND t.missing_at IS NULL AND t.lyrics_path IS NOT NULL
                 AND (?2 IS NULL OR EXISTS (SELECT 1 FROM library_permissions p
                                            WHERE p.library_id = t.library_id AND p.user_id = ?2))"#,
            track_id,
            viewer,
        )
        .with_operation("SELECT", "tracks")
        .fetch_optional(self.db.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let Some(path) = resolve_inside(Path::new(&row.root_path), &row.lyrics_path).await? else {
            return Ok(None);
        };
        let source = if row.embedded {
            LyricsSource::Embedded
        } else {
            LyricsSource::Sidecar
        };
        let span = tracing::info_span!("lyrics.read", source = source.as_str());
        let text =
            tokio::task::spawn_blocking(move || span.in_scope(|| read(path, source))).await??;
        Ok(text
            .as_deref()
            .and_then(parse)
            .map(|text| Lyrics { source, text }))
    }
}

fn read(path: PathBuf, source: LyricsSource) -> Result<Option<String>, LyricsError> {
    if source == LyricsSource::Embedded {
        return Ok(embedded_lyrics(&path)?);
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_SIDECAR_BYTES)
        .read_to_end(&mut bytes)?;
    Ok(Some(decode(bytes)))
}

/// Files that are not UTF-8 are almost always Latin-1 or Windows-1252.
fn decode(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes)
        .unwrap_or_else(|err| err.into_bytes().into_iter().map(char::from).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecars_are_lrc_files_and_latin1_is_decoded() {
        assert!(is_sidecar(Path::new("a/Song.LRC")) && is_sidecar(Path::new("b.lrc")));
        assert!(!is_sidecar(Path::new("a/song.txt")) && !is_sidecar(Path::new("lrc")));
        assert_eq!(decode("Coração".as_bytes().to_vec()), "Coração");
        assert_eq!(decode(b"Cora\xe7\xe3o".to_vec()), "Coração");
    }
}
