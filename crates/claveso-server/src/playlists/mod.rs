use std::collections::{HashMap, HashSet};

use claveso_protocol::limits::{MAX_PLAYLIST_LEN, MAX_PLAYLIST_NAME_CHARS};
use claveso_protocol::{Id, Page, Playlist, PlaylistDetail, PlaylistEntry, SmartRules};
use json_patch::{PatchErrorKind, PatchOperation};
use serde::{Deserialize, Serialize};
use sqlx::types::Json;
use sqlx_otel::QueryAnnotateExt as _;
use thiserror::Error;

use crate::catalog::{CatalogService, PageRequest};
use crate::db::{ClockMovedBack, Database, Tx, now_ms};

mod smart;

#[derive(Debug, Error)]
pub enum PlaylistError {
    #[error("playlist not found")]
    NotFound,

    #[error("the playlist changed; reload it and try again")]
    Conflict,

    #[error("{0}")]
    InvalidPatch(String),

    #[error("name must be 1 to {MAX_PLAYLIST_NAME_CHARS} characters")]
    InvalidName,

    #[error("a playlist holds at most {MAX_PLAYLIST_LEN} tracks")]
    TooLong,

    #[error("a track does not exist or is not accessible")]
    UnknownTrack,

    #[error("{0}")]
    InvalidRules(String),

    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error(transparent)]
    Clock(#[from] ClockMovedBack),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Editable {
    name: String,
    revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tracks: Option<Vec<Id>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rules: Option<SmartRules>,
}

struct Stored {
    name: String,
    rules: Option<Json<SmartRules>>,
    revision: i64,
    created_at: i64,
    updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct PlaylistService {
    db: Database,
    catalog: CatalogService,
}

impl PlaylistService {
    #[must_use]
    pub fn new(db: Database, catalog: CatalogService) -> Self {
        Self { db, catalog }
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn list(
        &self,
        user_id: i64,
        page: PageRequest,
    ) -> Result<Page<Playlist>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT p.id AS "id!", p.name, p.rules AS "rules: Json<SmartRules>",
                      p.revision, p.created_at, p.updated_at,
                      (SELECT COUNT(*) FROM playlist_tracks pt WHERE pt.playlist_id = p.id)
                        AS "track_count!: i64",
                      (SELECT COALESCE(SUM(t.duration_ms), 0) FROM playlist_tracks pt
                       JOIN tracks t ON t.id = pt.track_id AND t.missing_at IS NULL
                       JOIN library_permissions lp ON lp.library_id = t.library_id
                                                  AND lp.user_id = p.user_id
                       WHERE pt.playlist_id = p.id) AS "duration_ms!: i64",
                      COUNT(*) OVER () AS "total!: i64"
               FROM playlists p WHERE p.user_id = ?1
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
    ) -> Result<Option<PlaylistDetail>, sqlx::Error> {
        let Some((row, mut ids)) = self.fetch(user_id, playlist_id).await? else {
            return Ok(None);
        };
        if let Some(rules) = &row.rules {
            ids = self.evaluate(user_id, &rules.0).await?;
        }
        let available: HashMap<Id, claveso_protocol::Track> = self
            .catalog
            .tracks_by_id(Some(user_id), &ids)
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

    #[tracing::instrument(skip(self, ops), fields(ops = ops.len()), err(level = "info"))]
    pub async fn patch(
        &self,
        user_id: i64,
        playlist_id: i64,
        ops: &[PatchOperation],
    ) -> Result<PlaylistDetail, PlaylistError> {
        check_ops(ops)?;
        // Without a `test`, nothing depends on position, so a lost race is safe to replay.
        let guarded = ops.iter().any(|op| matches!(op, PatchOperation::Test(_)));
        let mut attempts = if guarded { 1 } else { 3 };
        loop {
            attempts -= 1;
            match self.apply_once(user_id, playlist_id, ops).await {
                Err(PlaylistError::Conflict) if attempts > 0 => {}
                result => break result?,
            }
        }
        self.get(user_id, playlist_id)
            .await?
            .ok_or(PlaylistError::NotFound)
    }

    async fn apply_once(
        &self,
        user_id: i64,
        playlist_id: i64,
        ops: &[PatchOperation],
    ) -> Result<(), PlaylistError> {
        let (stored, tracks) = self
            .fetch(user_id, playlist_id)
            .await?
            .ok_or(PlaylistError::NotFound)?;
        let smart = stored.rules.is_some();
        let before = Editable {
            name: stored.name,
            revision: stored.revision,
            tracks: (!smart).then(|| tracks.into_iter().map(Id::from).collect()),
            rules: stored.rules.map(|rules| rules.0),
        };
        let after = apply(&before, ops)?;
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
             WHERE id = ? AND revision = ?",
            after.name,
            after.rules.as_ref().map(Json),
            now,
            playlist_id,
            before.revision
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
            r#"SELECT name, rules AS "rules: Json<SmartRules>", revision, created_at, updated_at
               FROM playlists WHERE id = ? AND user_id = ?"#,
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
    pub async fn delete(&self, user_id: i64, playlist_id: i64) -> Result<bool, sqlx::Error> {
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

    #[tracing::instrument(skip(self, rules), fields(matched), err(level = "info"))]
    async fn evaluate(&self, user_id: i64, rules: &SmartRules) -> Result<Vec<i64>, sqlx::Error> {
        let mut query = smart::query(rules, user_id, now_ms());
        let matched: Vec<i64> = query
            .build_query_scalar()
            .with_operation("SELECT", "tracks")
            .fetch_all(self.db.pool())
            .await?;
        tracing::Span::current().record("matched", matched.len());
        Ok(matched)
    }
}

async fn write_tracks(tx: &mut Tx, playlist_id: i64, ids: &[i64]) -> Result<(), sqlx::Error> {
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

fn valid_name(name: &str) -> Result<&str, PlaylistError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_PLAYLIST_NAME_CHARS {
        return Err(PlaylistError::InvalidName);
    }
    Ok(name)
}

/// Edits by position need a leading `test` of the revision, so they never hit the wrong entry.
fn check_ops(ops: &[PatchOperation]) -> Result<(), PlaylistError> {
    if ops.len() > MAX_PLAYLIST_LEN {
        return Err(PlaylistError::InvalidPatch(format!(
            "a patch holds at most {MAX_PLAYLIST_LEN} operations"
        )));
    }
    let positional = ops.iter().any(|op| match op {
        PatchOperation::Test(_) => false,
        PatchOperation::Add(add) => add.path.as_str() != "/tracks/-",
        PatchOperation::Replace(replace) => !matches!(replace.path.as_str(), "/name" | "/rules"),
        _ => true,
    });
    let tested = matches!(ops.first(), Some(PatchOperation::Test(test)) if test.path.as_str() == "/revision");
    if positional && !tested {
        return Err(PlaylistError::InvalidPatch(
            "edits by position must start with a test of /revision".to_owned(),
        ));
    }
    Ok(())
}

fn apply(before: &Editable, ops: &[PatchOperation]) -> Result<Editable, PlaylistError> {
    let mut doc =
        serde_json::to_value(before).map_err(|err| PlaylistError::InvalidPatch(err.to_string()))?;
    json_patch::patch(&mut doc, ops).map_err(|err| match err.kind {
        PatchErrorKind::TestFailed => PlaylistError::Conflict,
        _ => PlaylistError::InvalidPatch(err.to_string()),
    })?;
    let mut after: Editable =
        serde_json::from_value(doc).map_err(|err| PlaylistError::InvalidPatch(err.to_string()))?;
    if after.revision != before.revision {
        return Err(PlaylistError::InvalidPatch(
            "the revision cannot be changed".to_owned(),
        ));
    }
    if after.tracks.is_some() != before.tracks.is_some()
        || after.rules.is_some() != before.rules.is_some()
    {
        return Err(PlaylistError::InvalidPatch(
            "a playlist cannot switch between plain and smart".to_owned(),
        ));
    }
    after.name = valid_name(&after.name)?.to_owned();
    if after
        .tracks
        .as_ref()
        .is_some_and(|tracks| tracks.len() > MAX_PLAYLIST_LEN)
    {
        return Err(PlaylistError::TooLong);
    }
    if let Some(rules) = after.rules.as_ref().filter(|_| after.rules != before.rules) {
        smart::validate(rules).map_err(PlaylistError::InvalidRules)?;
    }
    Ok(after)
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
    use super::*;
    use crate::library::LibraryService;
    use crate::testing::{TempDir, put, scan, user};
    use lofty::prelude::ItemKey;

    fn ops(json: &str) -> Vec<PatchOperation> {
        serde_json::from_str(json).unwrap()
    }

    fn editable(tracks: &[i64]) -> Editable {
        Editable {
            name: "Mix".to_owned(),
            revision: 3,
            tracks: Some(tracks.iter().copied().map(Id::from).collect()),
            rules: None,
        }
    }

    #[test]
    fn patches_have_a_size_limit() {
        let append = r#"{"op":"add","path":"/tracks/-","value":"1"}"#;
        let many = format!("[{}]", vec![append; MAX_PLAYLIST_LEN + 1].join(","));
        assert!(matches!(
            check_ops(&ops(&many)),
            Err(PlaylistError::InvalidPatch(_))
        ));
    }

    #[test]
    fn edits_by_position_must_test_the_revision_first() {
        assert!(check_ops(&ops(r#"[{"op":"add","path":"/tracks/-","value":"1"}]"#)).is_ok());
        assert!(check_ops(&ops(r#"[{"op":"replace","path":"/name","value":"x"}]"#)).is_ok());
        for unguarded in [
            r#"[{"op":"remove","path":"/tracks/0"}]"#,
            r#"[{"op":"move","from":"/tracks/0","path":"/tracks/1"}]"#,
            r#"[{"op":"add","path":"/tracks/0","value":"1"}]"#,
            r#"[{"op":"add","path":"/tracks/-","value":"1"},{"op":"test","path":"/revision","value":3},{"op":"remove","path":"/tracks/0"}]"#,
        ] {
            assert!(
                matches!(
                    check_ops(&ops(unguarded)),
                    Err(PlaylistError::InvalidPatch(_))
                ),
                "{unguarded}"
            );
        }
        assert!(
            check_ops(&ops(
                r#"[{"op":"test","path":"/revision","value":3},{"op":"remove","path":"/tracks/0"}]"#
            ))
            .is_ok()
        );
    }

    #[test]
    fn patches_apply_in_order_and_keep_the_document_shape() {
        let before = editable(&[1, 2, 3]);
        let after = apply(
            &before,
            &ops(r#"[{"op":"test","path":"/revision","value":3},
                    {"op":"remove","path":"/tracks/0"},
                    {"op":"move","from":"/tracks/1","path":"/tracks/0"},
                    {"op":"add","path":"/tracks/-","value":"9"},
                    {"op":"replace","path":"/name","value":"  Road trip "}]"#),
        )
        .unwrap();
        assert_eq!(after.tracks, Some([3, 2, 9].map(Id::from).to_vec()));
        assert_eq!(after.name, "Road trip");

        let stale = ops(
            r#"[{"op":"test","path":"/revision","value":2},{"op":"remove","path":"/tracks/0"}]"#,
        );
        assert!(matches!(
            apply(&before, &stale),
            Err(PlaylistError::Conflict)
        ));
        for invalid in [
            r#"[{"op":"replace","path":"/revision","value":4}]"#,
            r#"[{"op":"add","path":"/owner","value":"me"}]"#,
            r#"[{"op":"add","path":"/tracks/-","value":"not an id"}]"#,
            r#"[{"op":"remove","path":"/tracks/7"}]"#,
        ] {
            assert!(
                matches!(
                    apply(&before, &ops(invalid)),
                    Err(PlaylistError::InvalidPatch(_))
                ),
                "{invalid}"
            );
        }
        assert!(matches!(
            apply(
                &before,
                &ops(r#"[{"op":"replace","path":"/name","value":" "}]"#)
            ),
            Err(PlaylistError::InvalidName)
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
                &[(ItemKey::TrackTitle, name)],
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
        let service = PlaylistService::new(db.clone(), CatalogService::new(db.clone()));
        Fixture {
            _dir: dir,
            db,
            service,
            libraries,
            alice,
            bob,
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
                .patch(
                    f.bob,
                    id,
                    &ops(r#"[{"op":"replace","path":"/name","value":"x"}]"#)
                )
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
            .patch(
                f.alice,
                id,
                &ops(r#"[{"op":"test","path":"/revision","value":0},{"op":"move","from":"/tracks/1","path":"/tracks/0"}]"#),
            )
            .await
            .unwrap();
        assert_eq!(
            moved.entries[0].track_id, f.jazz_track,
            "a hidden entry can still be moved"
        );
        assert_eq!(moved.playlist.revision, 1);
        let add_hidden = format!(
            r#"[{{"op":"add","path":"/tracks/-","value":"{}"}}]"#,
            f.jazz_track
        );
        assert!(matches!(
            f.service.patch(f.alice, other, &ops(&add_hidden)).await,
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
        let broken = ops(r#"[{"op":"test","path":"/revision","value":0},
                {"op":"remove","path":"/tracks/0"},
                {"op":"remove","path":"/tracks/0"}]"#);
        assert!(f.service.patch(f.alice, id, &broken).await.is_err());
        let stale = ops(
            r#"[{"op":"test","path":"/revision","value":5},{"op":"remove","path":"/tracks/0"}]"#,
        );
        assert!(matches!(
            f.service.patch(f.alice, id, &stale).await,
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
        f.libraries.delete(f.jazz).await.unwrap();
        let detail = f.service.get(f.alice, id).await.unwrap().unwrap();
        let shown: Vec<(usize, Id)> = detail
            .entries
            .iter()
            .map(|e| (e.position, e.track_id))
            .collect();
        assert_eq!(shown, [(0, f.rock_track)]);
    }
}
