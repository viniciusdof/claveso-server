use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use claveso_protocol::limits::{MAX_PLAYLIST_LEN, MAX_PLAYLIST_NAME_CHARS, MAX_PLAYLIST_OPS};
use claveso_protocol::{
    Id, Page, Playlist, PlaylistDetail, PlaylistEntry, PlaylistOp, PlaylistPatch, SmartRules,
};
use sqlx::types::Json;
use sqlx_otel::QueryAnnotateExt as _;
use thiserror::Error;

use crate::catalog::{CatalogService, PageRequest};
use crate::db::{BudgetError, ClockMovedBack, Database, Tx, now_ms};
use crate::metrics::Metrics;

mod cache;
mod m3u;
mod portability;
mod smart;

pub(crate) use m3u::is_playlist_path;
pub(crate) use portability::sync_library_playlists;

const SMART_BUDGET: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub enum PlaylistError {
    #[error("playlist not found")]
    NotFound,

    #[error("this playlist is kept in sync from a library file and is read-only")]
    ReadOnly,

    #[error("the playlist changed; reload it and try again")]
    Conflict,

    #[error("{0}")]
    InvalidEdit(String),

    #[error("{0}")]
    InvalidM3u(String),

    #[error("playlist task failed: {0}")]
    Task(#[from] tokio::task::JoinError),

    #[error("name must be 1 to {MAX_PLAYLIST_NAME_CHARS} characters")]
    InvalidName,

    #[error("a playlist holds at most {MAX_PLAYLIST_LEN} tracks")]
    TooLong,

    #[error("a track does not exist or is not accessible")]
    UnknownTrack,

    #[error("{0}")]
    InvalidRules(String),

    #[error("the rules took longer than {0:?} to evaluate; narrow them")]
    TooSlow(Duration),

    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error(transparent)]
    Clock(#[from] ClockMovedBack),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Editable {
    name: String,
    tracks: Option<Vec<Id>>,
    rules: Option<SmartRules>,
}

struct Stored {
    user_id: Option<i64>,
    library_id: Option<i64>,
    source_path: Option<String>,
    name: String,
    rules: Option<Json<SmartRules>>,
    revision: i64,
    created_at: i64,
    updated_at: i64,
}

impl From<BudgetError> for PlaylistError {
    fn from(err: BudgetError) -> Self {
        match err {
            BudgetError::Exceeded(budget) => Self::TooSlow(budget),
            BudgetError::Database(err) => Self::Database(err),
        }
    }
}

#[derive(Clone)]
pub struct PlaylistService {
    db: Database,
    catalog: CatalogService,
    metrics: Metrics,
    cache: Arc<Mutex<cache::SmartCache>>,
    budget: Duration,
}

impl std::fmt::Debug for PlaylistService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlaylistService")
            .field("db", &self.db)
            .finish_non_exhaustive()
    }
}

impl PlaylistService {
    #[must_use]
    pub fn new(db: Database, catalog: CatalogService, metrics: Metrics) -> Self {
        Self {
            db,
            catalog,
            metrics,
            cache: Arc::default(),
            budget: SMART_BUDGET,
        }
    }

    #[cfg(test)]
    fn with_budget(mut self, budget: Duration) -> Self {
        self.budget = budget;
        self
    }

    #[tracing::instrument(skip(self, content), fields(bytes = content.len()), err(level = "info"))]
    pub async fn import_m3u(
        &self,
        user_id: i64,
        name: Option<&str>,
        content: &str,
    ) -> Result<PlaylistDetail, PlaylistError> {
        let text = content.to_owned();
        let parsed = tokio::task::spawn_blocking(move || m3u::parse(&text))
            .await
            .map_err(PlaylistError::Task)?
            .map_err(|err| PlaylistError::InvalidM3u(err.to_string()))?;
        let name = match name {
            Some(name) => valid_name(name)?.to_owned(),
            None => portability::import_name(parsed.name.as_deref()),
        };
        let scope = portability::user_scope(&self.db, user_id).await?;
        let ids = portability::resolve_entries(&self.db, &scope, None, &parsed.entries).await?;
        let tracks: Vec<Id> = ids.into_iter().map(Id::from).collect();
        self.create(user_id, &name, &tracks, None).await
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn export_m3u(
        &self,
        user_id: i64,
        playlist_id: i64,
    ) -> Result<String, PlaylistError> {
        let detail = self
            .get(user_id, playlist_id)
            .await?
            .ok_or(PlaylistError::NotFound)?;
        let ids: Vec<i64> = detail
            .entries
            .iter()
            .filter(|entry| entry.track.is_some())
            .map(|entry| entry.track_id.get())
            .collect();
        let paths = portability::export_paths(&self.db, user_id, &ids).await?;
        Ok(portability::format_export(
            &detail.playlist.name,
            &detail.entries,
            &paths,
        ))
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn list(
        &self,
        user_id: i64,
        page: PageRequest,
    ) -> Result<Page<Playlist>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT p.id AS "id!", p.name, p.library_id AS "library_id", p.source_path,
                      p.rules AS "rules: Json<SmartRules>",
                      p.revision, p.created_at, p.updated_at,
                      (SELECT COUNT(*) FROM playlist_tracks pt WHERE pt.playlist_id = p.id)
                        AS "track_count!: i64",
                      (SELECT COALESCE(SUM(t.duration_ms), 0) FROM playlist_tracks pt
                       JOIN tracks t ON t.id = pt.track_id AND t.missing_at IS NULL
                       JOIN library_permissions lp ON lp.library_id = t.library_id
                                                  AND lp.user_id = ?1
                       WHERE pt.playlist_id = p.id) AS "duration_ms!: i64",
                      COUNT(*) OVER () AS "total!: i64"
               FROM playlists p
               WHERE p.user_id = ?1
                  OR (p.library_id IS NOT NULL AND EXISTS (
                        SELECT 1 FROM library_permissions lp
                        WHERE lp.library_id = p.library_id AND lp.user_id = ?1))
               ORDER BY p.updated_at DESC, p.id DESC LIMIT ?2 OFFSET ?3"#,
            user_id,
            page.limit,
            page.offset,
        )
        .with_operation("SELECT", "playlists")
        .fetch_all(self.db.pool())
        .await?;
        let total = rows.first().map_or(0, |row| row.total);
        let items = rows
            .into_iter()
            .map(|row| {
                let plain = row.rules.is_none();
                Playlist {
                    id: row.id.into(),
                    name: row.name,
                    library_id: row.library_id.map(Id::from),
                    source_path: row.source_path,
                    track_count: plain.then_some(row.track_count),
                    duration_ms: plain.then_some(row.duration_ms),
                    revision: row.revision,
                    created_at: row.created_at,
                    updated_at: row.updated_at,
                    rules: row.rules.map(|rules| rules.0),
                }
            })
            .collect();
        Ok(page.page(items, total))
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn get(
        &self,
        user_id: i64,
        playlist_id: i64,
    ) -> Result<Option<PlaylistDetail>, PlaylistError> {
        let Some((row, mut ids)) = self.fetch(user_id, playlist_id).await? else {
            return Ok(None);
        };
        if let Some(rules) = &row.rules {
            ids = self.evaluate(user_id, &rules.0).await?.to_vec();
        }
        let available: HashMap<Id, claveso_protocol::Track> = self
            .catalog
            .tracks_by_id(Some(user_id), &[], &ids)
            .await?
            .into_iter()
            .map(|track| (track.id, track))
            .collect();
        let entries: Vec<PlaylistEntry> = ids
            .into_iter()
            .enumerate()
            .map(|(position, id)| PlaylistEntry {
                position,
                track_id: id.into(),
                track: available.get(&Id::from(id)).cloned(),
            })
            .collect();
        let duration_ms = entries
            .iter()
            .filter_map(|entry| entry.track.as_ref())
            .map(|track| track.duration_ms)
            .sum();
        Ok(Some(PlaylistDetail {
            playlist: Playlist {
                id: playlist_id.into(),
                name: row.name,
                library_id: row.library_id.map(Id::from),
                source_path: row.source_path,
                track_count: Some(i64::try_from(entries.len()).unwrap_or(i64::MAX)),
                duration_ms: Some(duration_ms),
                revision: row.revision,
                created_at: row.created_at,
                updated_at: row.updated_at,
                rules: row.rules.map(|rules| rules.0),
            },
            entries,
        }))
    }

    #[tracing::instrument(
        skip(self, name, tracks, rules),
        fields(tracks = tracks.len(), smart = rules.is_some()),
        err(level = "info")
    )]
    pub async fn create(
        &self,
        user_id: i64,
        name: &str,
        tracks: &[Id],
        rules: Option<&SmartRules>,
    ) -> Result<PlaylistDetail, PlaylistError> {
        let name = valid_name(name)?;
        if let Some(rules) = rules {
            if !tracks.is_empty() {
                return Err(PlaylistError::InvalidRules(
                    "a smart playlist takes rules, not tracks".to_owned(),
                ));
            }
            smart::validate(rules).map_err(PlaylistError::InvalidRules)?;
        }
        if tracks.len() > MAX_PLAYLIST_LEN {
            return Err(PlaylistError::TooLong);
        }
        let ids: Vec<i64> = tracks.iter().map(|id| id.get()).collect();
        if !ids.is_empty() && !self.catalog.can_play_all(user_id, &ids).await? {
            return Err(PlaylistError::UnknownTrack);
        }
        let id = self.db.new_id()?;
        let now = now_ms();
        let mut tx = self.db.begin_write().await?;
        sqlx::query!(
            "INSERT INTO playlists (id, user_id, name, rules, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?)",
            id,
            user_id,
            name,
            rules.map(Json),
            now,
            now
        )
        .with_operation("INSERT", "playlists")
        .execute(&mut tx)
        .await?;
        if rules.is_none() {
            write_tracks(&mut tx, id, &ids).await?;
        }
        tx.commit().await?;
        self.get(user_id, id).await?.ok_or(PlaylistError::NotFound)
    }

    #[tracing::instrument(skip(self, patch), fields(ops = patch.ops.len()), err(level = "info"))]
    pub async fn patch(
        &self,
        user_id: i64,
        playlist_id: i64,
        patch: &PlaylistPatch,
    ) -> Result<PlaylistDetail, PlaylistError> {
        self.apply_once(user_id, playlist_id, patch).await?;
        self.get(user_id, playlist_id)
            .await?
            .ok_or(PlaylistError::NotFound)
    }

    async fn apply_once(
        &self,
        user_id: i64,
        playlist_id: i64,
        patch: &PlaylistPatch,
    ) -> Result<(), PlaylistError> {
        let (stored, tracks) = self
            .fetch(user_id, playlist_id)
            .await?
            .ok_or(PlaylistError::NotFound)?;
        if stored.user_id != Some(user_id) {
            return Err(PlaylistError::ReadOnly);
        }
        if stored.revision != patch.revision {
            return Err(PlaylistError::Conflict);
        }
        let smart = stored.rules.is_some();
        let before = Editable {
            name: stored.name,
            tracks: (!smart).then(|| tracks.into_iter().map(Id::from).collect()),
            rules: stored.rules.map(|rules| rules.0),
        };
        let after = apply(&before, &patch.ops)?;
        let added: Vec<i64> = new_tracks(&before, &after).map(Id::get).collect();
        if !added.is_empty() && !self.catalog.can_play_all(user_id, &added).await? {
            return Err(PlaylistError::UnknownTrack);
        }
        if after == before {
            return Ok(());
        }
        let now = now_ms();
        let mut tx = self.db.begin_write().await?;
        // The revision check replaces locking around the reads and access check above.
        let updated = sqlx::query!(
            "UPDATE playlists SET name = ?, rules = ?, revision = revision + 1, updated_at = ?
             WHERE id = ? AND revision = ? AND user_id = ?",
            after.name,
            after.rules.as_ref().map(Json),
            now,
            playlist_id,
            patch.revision,
            user_id
        )
        .with_operation("UPDATE", "playlists")
        .execute(&mut tx)
        .await?;
        if updated.rows_affected() == 0 {
            return Err(PlaylistError::Conflict);
        }
        if let Some(tracks) = after
            .tracks
            .as_ref()
            .filter(|_| after.tracks != before.tracks)
        {
            let ids: Vec<i64> = tracks.iter().map(|id| id.get()).collect();
            write_tracks(&mut tx, playlist_id, &ids).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn fetch(
        &self,
        user_id: i64,
        playlist_id: i64,
    ) -> Result<Option<(Stored, Vec<i64>)>, sqlx::Error> {
        let Some(stored) = sqlx::query_as!(
            Stored,
            r#"SELECT p.user_id, p.library_id, p.source_path, p.name,
                      p.rules AS "rules: Json<SmartRules>",
                      p.revision, p.created_at, p.updated_at
               FROM playlists p
               WHERE p.id = ?1
                 AND (p.user_id = ?2
                      OR (p.library_id IS NOT NULL AND EXISTS (
                            SELECT 1 FROM library_permissions lp
                            WHERE lp.library_id = p.library_id AND lp.user_id = ?2)))"#,
            playlist_id,
            user_id
        )
        .with_operation("SELECT", "playlists")
        .fetch_optional(self.db.pool())
        .await?
        else {
            return Ok(None);
        };
        if stored.rules.is_some() {
            return Ok(Some((stored, Vec::new())));
        }
        let tracks = sqlx::query_scalar!(
            "SELECT track_id FROM playlist_tracks WHERE playlist_id = ? ORDER BY position",
            playlist_id
        )
        .with_operation("SELECT", "playlist_tracks")
        .fetch_all(self.db.pool())
        .await?;
        Ok(Some((stored, tracks)))
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn delete(&self, user_id: i64, playlist_id: i64) -> Result<bool, PlaylistError> {
        let owner = sqlx::query_scalar!(
            r#"SELECT p.user_id FROM playlists p
               WHERE p.id = ?1
                 AND (p.user_id = ?2
                      OR (p.library_id IS NOT NULL AND EXISTS (
                            SELECT 1 FROM library_permissions lp
                            WHERE lp.library_id = p.library_id AND lp.user_id = ?2)))"#,
            playlist_id,
            user_id
        )
        .with_operation("SELECT", "playlists")
        .fetch_optional(self.db.pool())
        .await?;
        let Some(owner) = owner else {
            return Ok(false);
        };
        if owner != Some(user_id) {
            return Err(PlaylistError::ReadOnly);
        }
        let deleted = sqlx::query!(
            "DELETE FROM playlists WHERE id = ? AND user_id = ?",
            playlist_id,
            user_id
        )
        .with_operation("DELETE", "playlists")
        .execute(self.db.pool())
        .await?;
        Ok(deleted.rows_affected() > 0)
    }

    #[tracing::instrument(skip(self, rules), fields(matched, cache), err(level = "info"))]
    async fn evaluate(
        &self,
        user_id: i64,
        rules: &SmartRules,
    ) -> Result<Arc<[i64]>, PlaylistError> {
        let stamp = self.stamp(user_id).await?;
        let key = serde_json::to_string(rules)
            .ok()
            .map(|rules| cache::Key { user_id, rules });
        let span = tracing::Span::current();
        let cached = key.as_ref().and_then(|key| {
            self.cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(key, stamp, Instant::now())
        });
        if let Some(ids) = cached {
            span.record("cache", "hit");
            span.record("matched", ids.len());
            self.metrics.smart_playlist("hit");
            return Ok(ids);
        }
        span.record("cache", "miss");
        let query = smart::query(rules, user_id, now_ms());
        let ids: Arc<[i64]> = match self.db.fetch_ids_within(query, self.budget).await {
            Ok(ids) => ids.into(),
            Err(err) => {
                if matches!(err, BudgetError::Exceeded(_)) {
                    self.metrics.smart_playlist("too_slow");
                }
                return Err(err.into());
            }
        };
        span.record("matched", ids.len());
        self.metrics.smart_playlist("miss");
        if let Some(key) = key {
            self.cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .put(
                    key,
                    stamp,
                    smart::time_dependent(rules),
                    Arc::clone(&ids),
                    Instant::now(),
                );
        }
        Ok(ids)
    }

    async fn stamp(&self, user_id: i64) -> Result<cache::Stamp, sqlx::Error> {
        let row = sqlx::query!(
            r#"SELECT (SELECT value FROM generations WHERE scope = 0) AS "catalog!: i64",
                      COALESCE((SELECT value FROM generations WHERE scope = ?), 0) AS "user!: i64""#,
            user_id
        )
        .with_operation("SELECT", "generations")
        .fetch_one(self.db.pool())
        .await?;
        Ok(cache::Stamp {
            catalog: row.catalog,
            user: row.user,
        })
    }
}

pub(super) async fn write_tracks(
    tx: &mut Tx,
    playlist_id: i64,
    ids: &[i64],
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "DELETE FROM playlist_tracks WHERE playlist_id = ?",
        playlist_id
    )
    .with_operation("DELETE", "playlist_tracks")
    .execute(&mut *tx)
    .await?;
    sqlx::query!(
        "INSERT INTO playlist_tracks (playlist_id, position, track_id)
         SELECT ?1, key, value FROM json_each(?2)",
        playlist_id,
        Json(ids)
    )
    .with_operation("INSERT", "playlist_tracks")
    .execute(&mut *tx)
    .await?;
    Ok(())
}

pub(crate) async fn bump_removed_tracks(
    tx: &mut Tx,
    ids: &str,
    now: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "UPDATE playlists SET revision = revision + 1, updated_at = ?1
         WHERE id IN (SELECT DISTINCT playlist_id FROM playlist_tracks
                      WHERE track_id IN (SELECT value FROM json_each(?2)))",
        now,
        ids,
    )
    .with_operation("UPDATE", "playlists")
    .execute(&mut *tx)
    .await?;
    Ok(())
}

fn valid_name(name: &str) -> Result<&str, PlaylistError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_PLAYLIST_NAME_CHARS {
        return Err(PlaylistError::InvalidName);
    }
    Ok(name)
}

fn apply(before: &Editable, ops: &[PlaylistOp]) -> Result<Editable, PlaylistError> {
    if ops.len() > MAX_PLAYLIST_OPS {
        return Err(PlaylistError::InvalidEdit(format!(
            "an edit holds at most {MAX_PLAYLIST_OPS} operations"
        )));
    }
    let mut after = before.clone();
    for op in ops {
        match op {
            PlaylistOp::Append { tracks } => tracks_mut(&mut after)?.extend(tracks),
            PlaylistOp::Insert { index, tracks } => {
                let list = tracks_mut(&mut after)?;
                if *index > list.len() {
                    return Err(out_of_range(*index, list.len()));
                }
                list.splice(*index..*index, tracks.iter().copied());
            }
            PlaylistOp::Remove { index } => {
                let list = tracks_mut(&mut after)?;
                if *index >= list.len() {
                    return Err(out_of_range(*index, list.len()));
                }
                list.remove(*index);
            }
            PlaylistOp::Move { from, to } => {
                let list = tracks_mut(&mut after)?;
                if let Some(bad) = [*from, *to].into_iter().find(|index| *index >= list.len()) {
                    return Err(out_of_range(bad, list.len()));
                }
                let entry = list.remove(*from);
                list.insert(*to, entry);
            }
            PlaylistOp::Rename { name } => valid_name(name)?.clone_into(&mut after.name),
            PlaylistOp::SetRules { rules } => {
                if after.rules.is_none() {
                    return Err(PlaylistError::InvalidEdit(
                        "only a smart playlist takes rules".to_owned(),
                    ));
                }
                smart::validate(rules).map_err(PlaylistError::InvalidRules)?;
                after.rules = Some(rules.clone());
            }
        }
    }
    if after
        .tracks
        .as_ref()
        .is_some_and(|tracks| tracks.len() > MAX_PLAYLIST_LEN)
    {
        return Err(PlaylistError::TooLong);
    }
    Ok(after)
}

fn tracks_mut(editable: &mut Editable) -> Result<&mut Vec<Id>, PlaylistError> {
    editable.tracks.as_mut().ok_or_else(|| {
        PlaylistError::InvalidEdit("a smart playlist takes rules, not tracks".to_owned())
    })
}

fn out_of_range(index: usize, len: usize) -> PlaylistError {
    PlaylistError::InvalidEdit(format!("no entry at {index} in a playlist of {len}"))
}

fn new_tracks<'a>(before: &Editable, after: &'a Editable) -> impl Iterator<Item = Id> + 'a {
    let known: HashSet<Id> = before.tracks.iter().flatten().copied().collect();
    after
        .tracks
        .iter()
        .flatten()
        .copied()
        .filter(move |id| !known.contains(id))
}

#[cfg(test)]
mod tests {
    use claveso_protocol::limits::MAX_M3U_BYTES;

    use super::*;
    use crate::library::LibraryService;
    use crate::testing::{TempDir, put, scan, user};
    use lofty::prelude::ItemKey;

    fn ops(json: &str) -> Vec<PlaylistOp> {
        serde_json::from_str(json).unwrap()
    }

    fn patch(revision: i64, json: &str) -> PlaylistPatch {
        PlaylistPatch {
            revision,
            ops: ops(json),
        }
    }

    fn editable(tracks: &[i64]) -> Editable {
        Editable {
            name: "Mix".to_owned(),
            tracks: Some(tracks.iter().copied().map(Id::from).collect()),
            rules: None,
        }
    }

    #[test]
    fn an_edit_has_a_size_limit() {
        let many = vec![r#"{"op":"append","tracks":[]}"#; MAX_PLAYLIST_OPS + 1].join(",");
        assert!(matches!(
            apply(&editable(&[1]), &ops(&format!("[{many}]"))),
            Err(PlaylistError::InvalidEdit(_))
        ));
    }

    #[test]
    fn each_operation_moves_entries_as_documented() {
        let before = editable(&[1, 2, 3]);
        let after = apply(
            &before,
            &ops(r#"[{"op":"remove","index":0},
                    {"op":"move","from":1,"to":0},
                    {"op":"append","tracks":["9"]},
                    {"op":"insert","index":0,"tracks":["7","8"]},
                    {"op":"rename","name":"  Road trip "}]"#),
        )
        .unwrap();
        assert_eq!(after.tracks, Some([7, 8, 3, 2, 9].map(Id::from).to_vec()));
        assert_eq!(after.name, "Road trip");

        let moved = apply(
            &editable(&[1, 2, 3]),
            &ops(r#"[{"op":"move","from":0,"to":2}]"#),
        )
        .unwrap();
        assert_eq!(moved.tracks, Some([2, 3, 1].map(Id::from).to_vec()));
        let appended = apply(
            &editable(&[1]),
            &ops(r#"[{"op":"insert","index":1,"tracks":["2"]}]"#),
        )
        .unwrap();
        assert_eq!(appended.tracks, Some([1, 2].map(Id::from).to_vec()));
    }

    #[test]
    fn a_bad_operation_changes_nothing() {
        let before = editable(&[1, 2, 3]);
        for invalid in [
            r#"[{"op":"remove","index":3}]"#,
            r#"[{"op":"insert","index":4,"tracks":["9"]}]"#,
            r#"[{"op":"move","from":3,"to":0}]"#,
            r#"[{"op":"move","from":0,"to":3}]"#,
            r#"[{"op":"remove","index":0},{"op":"remove","index":2}]"#,
            r#"[{"op":"rename","name":" "}]"#,
            r#"[{"op":"set_rules","rules":{"match":{"all":[]}}}]"#,
        ] {
            assert!(
                matches!(
                    apply(&before, &ops(invalid)),
                    Err(PlaylistError::InvalidEdit(_) | PlaylistError::InvalidName)
                ),
                "{invalid}"
            );
        }
        assert_eq!(before, editable(&[1, 2, 3]));
        assert!(matches!(
            apply(&before, &ops(r#"[{"op":"move","from":0,"to":3}]"#)),
            Err(PlaylistError::InvalidEdit(message)) if message == "no entry at 3 in a playlist of 3"
        ));
    }

    #[test]
    fn an_edit_cannot_grow_past_the_limit() {
        let before = editable(&[1, 2]);
        let fits: Vec<Id> = (0..MAX_PLAYLIST_LEN - 2).map(|_| Id::from(9)).collect();
        let full = apply(&before, &[PlaylistOp::Append { tracks: fits }]).unwrap();
        assert_eq!(full.tracks.as_ref().map(Vec::len), Some(MAX_PLAYLIST_LEN));

        let one_too_many = vec![Id::from(9)];
        assert!(matches!(
            apply(
                &full,
                &[PlaylistOp::Append {
                    tracks: one_too_many
                }]
            ),
            Err(PlaylistError::TooLong)
        ));
    }

    #[test]
    fn only_tracks_new_to_the_playlist_need_access() {
        let before = editable(&[1, 2]);
        let after = editable(&[2, 1, 7, 2, 8]);
        assert_eq!(
            new_tracks(&before, &after).collect::<Vec<_>>(),
            [7, 8].map(Id::from)
        );
    }

    struct Fixture {
        _dir: TempDir,
        db: Database,
        service: PlaylistService,
        libraries: LibraryService,
        alice: i64,
        bob: i64,
        rock: i64,
        jazz: i64,
        rock_track: Id,
        jazz_track: Id,
    }

    async fn fixture() -> Fixture {
        let dir = TempDir::new();
        let db = Database::open_in_memory().await.unwrap();
        let libraries = LibraryService::new(db.clone());
        let alice = user(&db, "alice").await;
        let bob = user(&db, "bob").await;
        let mut ids = Vec::new();
        for name in ["rock", "jazz"] {
            let root = dir.child(name);
            put(
                std::path::Path::new(&root),
                "1.flac",
                "silence.flac",
                &[
                    (ItemKey::TrackTitle, name),
                    (ItemKey::TrackArtist, "Artist"),
                ],
            );
            let id = libraries.create(name, &root, None).await.unwrap();
            libraries.set_access(id, &[alice]).await.unwrap();
            scan(&db, &libraries.get(id).await.unwrap()).await;
            let track: i64 = sqlx::query_scalar("SELECT id FROM tracks WHERE library_id = ?")
                .bind(id)
                .fetch_one(db.pool())
                .await
                .unwrap();
            ids.push((id, Id::from(track)));
        }
        let service =
            PlaylistService::new(db.clone(), CatalogService::new(db.clone()), Metrics::new());
        Fixture {
            _dir: dir,
            db,
            service,
            libraries,
            alice,
            bob,
            rock: ids[0].0,
            jazz: ids[1].0,
            rock_track: ids[0].1,
            jazz_track: ids[1].1,
        }
    }

    #[tokio::test]
    async fn playlists_belong_to_their_owner() {
        let f = fixture().await;
        let created = f
            .service
            .create(f.alice, " Mix ", &[f.rock_track], None)
            .await
            .unwrap();
        let id = created.playlist.id.get();
        assert_eq!(created.playlist.name, "Mix");

        assert!(f.service.get(f.bob, id).await.unwrap().is_none());
        assert!(matches!(
            f.service
                .patch(f.bob, id, &patch(0, r#"[{"op":"rename","name":"x"}]"#))
                .await,
            Err(PlaylistError::NotFound)
        ));
        assert!(!f.service.delete(f.bob, id).await.unwrap());
        let page = PageRequest {
            offset: 0,
            limit: 10,
        };
        assert_eq!(f.service.list(f.bob, page).await.unwrap().total, 0);
        assert!(matches!(
            f.service.create(f.bob, "Mine", &[f.rock_track], None).await,
            Err(PlaylistError::UnknownTrack)
        ));

        assert_eq!(f.service.list(f.alice, page).await.unwrap().total, 1);
        assert!(f.service.delete(f.alice, id).await.unwrap());
        sqlx::query("DELETE FROM users WHERE id = ?")
            .bind(f.alice)
            .execute(f.db.pool())
            .await
            .unwrap();
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM playlists")
            .fetch_one(f.db.pool())
            .await
            .unwrap();
        assert_eq!(left, 0);
    }

    #[tokio::test]
    async fn unavailable_tracks_stay_in_place_and_come_back() {
        let f = fixture().await;
        let tracks = [f.rock_track, f.jazz_track, f.rock_track];
        let id = f
            .service
            .create(f.alice, "Mix", &tracks, None)
            .await
            .unwrap()
            .playlist
            .id
            .get();
        let other = f
            .service
            .create(f.alice, "Rock only", &[f.rock_track], None)
            .await
            .unwrap()
            .playlist
            .id
            .get();
        f.libraries.set_access(f.jazz, &[]).await.unwrap();

        let detail = f.service.get(f.alice, id).await.unwrap().unwrap();
        let shown: Vec<(usize, Id, bool)> = detail
            .entries
            .iter()
            .map(|e| (e.position, e.track_id, e.track.is_some()))
            .collect();
        assert_eq!(
            shown,
            [
                (0, f.rock_track, true),
                (1, f.jazz_track, false),
                (2, f.rock_track, true)
            ]
        );
        assert_eq!(detail.playlist.track_count, Some(3));
        let listed = f
            .service
            .list(
                f.alice,
                PageRequest {
                    offset: 0,
                    limit: 10,
                },
            )
            .await
            .unwrap();
        assert!(
            listed.items.contains(&detail.playlist),
            "list and detail agree"
        );

        let moved = f
            .service
            .patch(f.alice, id, &patch(0, r#"[{"op":"move","from":1,"to":0}]"#))
            .await
            .unwrap();
        assert_eq!(
            moved.entries[0].track_id, f.jazz_track,
            "a hidden entry can still be moved"
        );
        assert_eq!(moved.playlist.revision, 1);
        assert!(matches!(
            f.service
                .patch(
                    f.alice,
                    other,
                    &PlaylistPatch {
                        revision: 0,
                        ops: vec![PlaylistOp::Append {
                            tracks: vec![f.jazz_track]
                        }],
                    },
                )
                .await,
            Err(PlaylistError::UnknownTrack)
        ));

        f.libraries.set_access(f.jazz, &[f.alice]).await.unwrap();
        let back = f.service.get(f.alice, id).await.unwrap().unwrap();
        assert!(back.entries.iter().all(|e| e.track.is_some()));
    }

    #[tokio::test]
    async fn a_failing_patch_changes_nothing() {
        let f = fixture().await;
        let id = f
            .service
            .create(f.alice, "Mix", &[f.rock_track], None)
            .await
            .unwrap()
            .playlist
            .id
            .get();
        let broken = ops(r#"[{"op":"remove","index":0},{"op":"remove","index":0}]"#);
        assert!(
            f.service
                .patch(
                    f.alice,
                    id,
                    &PlaylistPatch {
                        revision: 0,
                        ops: broken
                    }
                )
                .await
                .is_err()
        );
        let stale = ops(r#"[{"op":"remove","index":0}]"#);
        assert!(matches!(
            f.service
                .patch(
                    f.alice,
                    id,
                    &PlaylistPatch {
                        revision: 5,
                        ops: stale
                    }
                )
                .await,
            Err(PlaylistError::Conflict)
        ));
        let detail = f.service.get(f.alice, id).await.unwrap().unwrap();
        assert_eq!((detail.playlist.revision, detail.entries.len()), (0, 1));
    }

    #[tokio::test]
    async fn deleting_a_library_drops_its_entries() {
        let f = fixture().await;
        let id = f
            .service
            .create(f.alice, "Mix", &[f.jazz_track, f.rock_track], None)
            .await
            .unwrap()
            .playlist
            .id
            .get();
        sqlx::query("UPDATE playlists SET updated_at = 0 WHERE id = ?")
            .bind(id)
            .execute(f.db.pool())
            .await
            .unwrap();
        f.libraries.delete(f.jazz).await.unwrap();
        let detail = f.service.get(f.alice, id).await.unwrap().unwrap();
        let shown: Vec<(usize, Id)> = detail
            .entries
            .iter()
            .map(|e| (e.position, e.track_id))
            .collect();
        assert_eq!(shown, [(0, f.rock_track)]);
        assert_eq!(
            detail.playlist.revision, 1,
            "a cascaded removal must invalidate older revisions"
        );
        assert!(
            detail.playlist.updated_at > 0,
            "a cascaded removal counts as an update"
        );
        assert!(matches!(
            f.service
                .patch(
                    f.alice,
                    id,
                    &patch(0, r#"[{"op":"rename","name":"Stale"}]"#)
                )
                .await,
            Err(PlaylistError::Conflict)
        ));
    }

    #[tokio::test]
    async fn imports_and_exports_m3u_by_path_and_metadata() {
        let f = fixture().await;
        let created = f
            .service
            .create(f.alice, "Mix", &[f.rock_track, f.jazz_track], None)
            .await
            .unwrap();
        let id = created.playlist.id.get();
        let exported = f.service.export_m3u(f.alice, id).await.unwrap();
        assert!(
            exported.starts_with("#EXTM3U\n#PLAYLIST:Mix\n"),
            "{exported}"
        );
        assert_eq!(exported.matches("\n1.flac\n").count(), 2, "{exported}");
        let root = f.libraries.get(f.rock).await.unwrap().root_path;
        assert!(!exported.contains(&root), "{exported}");
        assert!(exported.contains("#EXTINF:"), "{exported}");
        assert!(exported.contains("Artist - rock"), "{exported}");

        let imported = f
            .service
            .import_m3u(f.alice, None, &exported)
            .await
            .unwrap();
        assert_eq!(imported.playlist.name, "Mix");
        let ids: Vec<Id> = imported
            .entries
            .iter()
            .map(|entry| entry.track_id)
            .collect();
        assert_eq!(ids, [f.rock_track, f.jazz_track]);

        let metadata = "#EXTM3U\n#PLAYLIST:Meta\n#EXTINF:-1,Artist - rock\n/old/rock.flac\n\
                        #EXTINF:-1,Artist - jazz\n/old/jazz.flac\n\
                        #EXTINF:-1,Nobody - Missing\n/missing.flac\n";
        let imported = f.service.import_m3u(f.alice, None, metadata).await.unwrap();
        assert_eq!(imported.playlist.name, "Meta");
        let ids: Vec<Id> = imported
            .entries
            .iter()
            .map(|entry| entry.track_id)
            .collect();
        assert_eq!(ids, [f.rock_track, f.jazz_track]);

        let duplicates = format!(
            "#EXTM3U\n{}\n{}\n",
            std::path::Path::new(&f.libraries.get(f.rock).await.unwrap().root_path)
                .join("1.flac")
                .to_string_lossy(),
            std::path::Path::new(&f.libraries.get(f.rock).await.unwrap().root_path)
                .join("1.flac")
                .to_string_lossy()
        );
        let imported = f
            .service
            .import_m3u(f.alice, Some(" Twice "), &duplicates)
            .await
            .unwrap();
        assert_eq!(imported.playlist.name, "Twice");
        assert_eq!(imported.entries.len(), 2);
        assert!(matches!(
            f.service
                .import_m3u(f.alice, Some("Big"), &"a".repeat(MAX_M3U_BYTES + 1))
                .await,
            Err(PlaylistError::InvalidM3u(_))
        ));
    }

    #[tokio::test]
    async fn library_playlist_files_are_shared_read_only_and_synced_at_scan() {
        let f = fixture().await;
        let root = f.libraries.get(f.rock).await.unwrap().root_path;
        let folder = std::path::Path::new(&root).join("playlists");
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("mix.m3u");
        std::fs::write(&file, "#EXTM3U\n#PLAYLIST:Road\n../1.flac\n").unwrap();
        scan(&f.db, &f.libraries.get(f.rock).await.unwrap()).await;

        let page = PageRequest {
            offset: 0,
            limit: 10,
        };
        let listed = f.service.list(f.alice, page).await.unwrap();
        let shared = listed
            .items
            .iter()
            .find(|playlist| playlist.source_path.as_deref() == Some("playlists/mix.m3u"))
            .expect("the library playlist is listed");
        assert_eq!(shared.name, "Road");
        assert_eq!(shared.library_id, Some(Id::from(f.rock)));
        assert_eq!(shared.track_count, Some(1));
        let id = shared.id.get();
        let detail = f.service.get(f.alice, id).await.unwrap().unwrap();
        assert_eq!(detail.entries[0].track_id, f.rock_track);
        assert!(f.service.get(f.bob, id).await.unwrap().is_none());
        assert!(matches!(
            f.service
                .patch(f.alice, id, &patch(0, r#"[{"op":"rename","name":"Mine"}]"#))
                .await,
            Err(PlaylistError::ReadOnly)
        ));
        assert!(matches!(
            f.service.delete(f.alice, id).await,
            Err(PlaylistError::ReadOnly)
        ));
        let exported = f.service.export_m3u(f.alice, id).await.unwrap();
        assert!(exported.contains("#PLAYLIST:Road"), "{exported}");

        scan(&f.db, &f.libraries.get(f.rock).await.unwrap()).await;
        assert_eq!(
            f.service
                .get(f.alice, id)
                .await
                .unwrap()
                .unwrap()
                .playlist
                .revision,
            0,
            "an unchanged file does not bump the revision"
        );
        std::fs::write(&file, "#EXTM3U\n#PLAYLIST:Changed\n1.flac\n").unwrap();
        scan(&f.db, &f.libraries.get(f.rock).await.unwrap()).await;
        let changed = f.service.get(f.alice, id).await.unwrap().unwrap().playlist;
        assert_eq!((changed.name.as_str(), changed.revision), ("Changed", 1));

        std::fs::remove_file(&file).unwrap();
        scan(&f.db, &f.libraries.get(f.rock).await.unwrap()).await;
        assert!(f.service.get(f.alice, id).await.unwrap().is_none());
    }
}
