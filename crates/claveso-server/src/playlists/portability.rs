use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use claveso_connectors::fold;
use claveso_protocol::limits::{MAX_M3U_BYTES, MAX_PLAYLIST_NAME_CHARS};
use sqlx::QueryBuilder;
use sqlx::types::Json;
use sqlx_otel::QueryAnnotateExt as _;
use tokio::io::AsyncReadExt as _;

use super::PlaylistError;
use super::m3u::{self, Entry, OutEntry, Parsed};
use crate::catalog::matching::title_key;
use crate::db::{Database, now_ms};

const DURATION_TOLERANCE_MS: i64 = 3_000;

pub(super) enum Scope {
    User {
        user_id: i64,
        roots: Vec<(i64, String)>,
    },
    Library {
        library_id: i64,
        root: String,
    },
}

impl Scope {
    fn library_id(&self) -> Option<i64> {
        match self {
            Self::User { .. } => None,
            Self::Library { library_id, .. } => Some(*library_id),
        }
    }

    fn user_id(&self) -> Option<i64> {
        match self {
            Self::User { user_id, .. } => Some(*user_id),
            Self::Library { .. } => None,
        }
    }

    fn roots(&self) -> Vec<(i64, &str)> {
        match self {
            Self::User { roots, .. } => roots
                .iter()
                .map(|(id, root)| (*id, root.as_str()))
                .collect(),
            Self::Library { library_id, root } => vec![(*library_id, root.as_str())],
        }
    }
}

struct MetadataTrack {
    id: i64,
    duration_ms: i64,
    artist_tag: Option<String>,
    artists: Vec<String>,
}

pub(super) async fn user_scope(db: &Database, user_id: i64) -> Result<Scope, sqlx::Error> {
    let rows = sqlx::query!(
        r#"SELECT l.id AS "id!", l.root_path FROM libraries l
           JOIN library_permissions p ON p.library_id = l.id
           WHERE p.user_id = ? ORDER BY l.id"#,
        user_id
    )
    .with_operation("SELECT", "libraries")
    .fetch_all(db.pool())
    .await?;
    Ok(Scope::User {
        user_id,
        roots: rows
            .into_iter()
            .map(|row| (row.id, row.root_path))
            .collect(),
    })
}

struct PreparedEntry {
    paths: Vec<(Option<i64>, String)>,
    display: Option<String>,
    duration_ms: Option<i64>,
}

pub(super) async fn resolve_entries(
    db: &Database,
    scope: &Scope,
    base_dir: Option<&str>,
    entries: &[Entry],
) -> Result<Vec<i64>, sqlx::Error> {
    let mut groups = resolve_groups(db, scope, &[(base_dir, entries)]).await?;
    Ok(groups.pop().unwrap_or_default())
}

fn prepare_entries(
    roots: &[(i64, &str)],
    base_dir: Option<&str>,
    entries: &[Entry],
    seen_candidates: &mut HashSet<String>,
    path_candidates: &mut Vec<String>,
) -> Vec<PreparedEntry> {
    let mut group = Vec::with_capacity(entries.len());
    for entry in entries {
        let normalized = m3u::normalize_path(&entry.path);
        let mut paths: Vec<(Option<i64>, String)> = Vec::new();
        if normalized.starts_with('/') {
            for (library_id, root) in roots {
                if let Some(relative) = m3u::relative_under(root, &normalized) {
                    paths.push((Some(*library_id), relative));
                }
            }
        } else {
            if let Some(base) = base_dir
                && let Some(relative) = m3u::relative_from_base(base, &normalized)
            {
                paths.push((None, relative));
            }
            if let Some(relative) = m3u::relative_from_base("", &normalized)
                && !paths.iter().any(|(_, path)| *path == relative)
            {
                paths.push((None, relative));
            }
        }
        for (_, path) in &paths {
            if seen_candidates.insert(path.clone()) {
                path_candidates.push(path.clone());
            }
        }
        group.push(PreparedEntry {
            paths,
            display: entry.display.clone(),
            duration_ms: entry.duration_ms,
        });
    }
    group
}

async fn resolve_groups(
    db: &Database,
    scope: &Scope,
    groups: &[(Option<&str>, &[Entry])],
) -> Result<Vec<Vec<i64>>, sqlx::Error> {
    let roots = scope.roots();
    let mut seen_candidates = HashSet::new();
    let mut path_candidates = Vec::new();
    let prepared: Vec<Vec<PreparedEntry>> = groups
        .iter()
        .map(|(base_dir, entries)| {
            prepare_entries(
                &roots,
                *base_dir,
                entries,
                &mut seen_candidates,
                &mut path_candidates,
            )
        })
        .collect();
    let path_map = if path_candidates.is_empty() {
        HashMap::new()
    } else {
        load_path_map(db, scope, &path_candidates).await?
    };
    let mut resolved: Vec<Vec<Option<i64>>> = prepared
        .iter()
        .map(|group| vec![None; group.len()])
        .collect();
    for (group_index, group) in prepared.iter().enumerate() {
        for (index, entry) in group.iter().enumerate() {
            let mut ids = HashSet::new();
            for (library_id, path) in &entry.paths {
                if let Some(found) = path_map.get(path) {
                    for (row_library, id) in found {
                        if library_id.is_none_or(|wanted| wanted == *row_library) {
                            ids.insert(*id);
                        }
                    }
                }
            }
            if ids.len() == 1 {
                resolved[group_index][index] = ids.into_iter().next();
            }
        }
    }

    let mut keys = Vec::new();
    let mut seen_keys = HashSet::new();
    for (group_index, group) in prepared.iter().enumerate() {
        for (index, entry) in group.iter().enumerate() {
            if resolved[group_index][index].is_some() {
                continue;
            }
            if let Some(display) = &entry.display {
                for (_, title) in metadata_pairs(display) {
                    let key = title_key(title);
                    if !key.is_empty() && seen_keys.insert(key.clone()) {
                        keys.push(key);
                    }
                }
            }
        }
    }
    if !keys.is_empty() {
        let metadata = load_metadata_map(db, scope, &keys).await?;
        for (group_index, group) in prepared.iter().enumerate() {
            for (index, entry) in group.iter().enumerate() {
                if resolved[group_index][index].is_some() {
                    continue;
                }
                if let Some(display) = &entry.display
                    && let Some(id) = match_metadata(&metadata, display, entry.duration_ms)
                {
                    resolved[group_index][index] = Some(id);
                }
            }
        }
    }
    Ok(resolved
        .into_iter()
        .map(|group| group.into_iter().flatten().collect())
        .collect())
}

async fn load_path_map(
    db: &Database,
    scope: &Scope,
    candidates: &[String],
) -> Result<HashMap<String, Vec<(i64, i64)>>, sqlx::Error> {
    let stored_candidates = if std::path::MAIN_SEPARATOR == '/' {
        candidates.to_vec()
    } else {
        let separator = std::path::MAIN_SEPARATOR.to_string();
        candidates
            .iter()
            .map(|candidate| candidate.replace('/', &separator))
            .collect()
    };
    let mut query = QueryBuilder::new(
        "SELECT t.id, t.library_id, t.relative_path
         FROM json_each(",
    );
    query
        .push_bind(Json(stored_candidates))
        .push(") c JOIN tracks t ON t.relative_path = c.value WHERE t.missing_at IS NULL");
    match scope {
        Scope::Library { library_id, .. } => {
            query.push(" AND t.library_id = ").push_bind(*library_id);
        }
        Scope::User { user_id, .. } => {
            query
                .push(" AND t.library_id IN (SELECT lp.library_id FROM library_permissions lp WHERE lp.user_id = ")
                .push_bind(*user_id)
                .push(")");
        }
    }
    query.push(" ORDER BY t.id");
    let rows = query
        .build_query_as::<(i64, i64, String)>()
        .with_operation("SELECT", "tracks")
        .fetch_all(db.pool())
        .await?;
    let mut map: HashMap<String, Vec<(i64, i64)>> = HashMap::new();
    for (id, library_id, relative_path) in rows {
        map.entry(relative_path.replace('\\', "/"))
            .or_default()
            .push((library_id, id));
    }
    Ok(map)
}

async fn load_metadata_map(
    db: &Database,
    scope: &Scope,
    keys: &[String],
) -> Result<HashMap<String, Vec<MetadataTrack>>, sqlx::Error> {
    let rows = sqlx::query!(
        r#"SELECT t.id AS "id!", t.match_key AS "match_key!", t.duration_ms AS "duration_ms!",
                  t.artist_tag,
                  (SELECT json_group_array(ar.name)
                   FROM track_artists ta JOIN artists ar ON ar.id = ta.artist_id
                   WHERE ta.track_id = t.id AND ta.role = 'artist') AS "artists!: Json<Vec<String>>"
           FROM tracks t
           WHERE t.missing_at IS NULL
             AND t.match_key IN (SELECT value FROM json_each(?1))
             AND (?2 IS NULL OR t.library_id = ?2)
             AND (?3 IS NULL OR EXISTS (SELECT 1 FROM library_permissions lp
                                        WHERE lp.library_id = t.library_id AND lp.user_id = ?3))
           ORDER BY t.id"#,
        Json(keys.to_vec()),
        scope.library_id(),
        scope.user_id(),
    )
    .with_operation("SELECT", "tracks")
    .fetch_all(db.pool())
    .await?;
    let mut map: HashMap<String, Vec<MetadataTrack>> = HashMap::new();
    for row in rows {
        map.entry(row.match_key).or_default().push(MetadataTrack {
            id: row.id,
            duration_ms: row.duration_ms,
            artist_tag: row.artist_tag,
            artists: row.artists.0,
        });
    }
    Ok(map)
}

fn metadata_pairs(display: &str) -> Vec<(Option<&str>, &str)> {
    let display = display.trim();
    if display.is_empty() {
        return Vec::new();
    }
    if let Some((artist, title)) = display.split_once(" - ") {
        let artist = artist.trim();
        let title = title.trim();
        if !artist.is_empty() && !title.is_empty() {
            return vec![(Some(artist), title), (None, display)];
        }
    }
    vec![(None, display)]
}

fn match_metadata(
    map: &HashMap<String, Vec<MetadataTrack>>,
    display: &str,
    duration_ms: Option<i64>,
) -> Option<i64> {
    for (artist, title) in metadata_pairs(display) {
        let key = title_key(title);
        let Some(candidates) = map.get(&key) else {
            continue;
        };
        let artist_key = artist.map(fold);
        let mut matched: Vec<&MetadataTrack> = candidates
            .iter()
            .filter(|track| {
                artist_key.as_ref().is_none_or(|wanted| {
                    track.artists.iter().any(|name| fold(name) == *wanted)
                        || track
                            .artist_tag
                            .as_deref()
                            .is_some_and(|tag| fold(tag) == *wanted)
                })
            })
            .collect();
        if matched.is_empty() {
            continue;
        }
        if matched.len() > 1
            && let Some(wanted) = duration_ms.filter(|ms| *ms > 0)
        {
            let distance =
                |track: &MetadataTrack| (i128::from(track.duration_ms) - i128::from(wanted)).abs();
            let within: Vec<&MetadataTrack> = matched
                .iter()
                .copied()
                .filter(|track| distance(track) <= i128::from(DURATION_TOLERANCE_MS))
                .collect();
            if !within.is_empty() {
                matched = within;
            } else if let Some(closest) = matched.iter().map(|track| distance(track)).min() {
                matched.retain(|track| distance(track) == closest);
            }
        }
        if matched.len() == 1 {
            return Some(matched[0].id);
        }
    }
    None
}

pub(super) async fn export_paths(
    db: &Database,
    user_id: i64,
    ids: &[i64],
) -> Result<HashMap<i64, String>, sqlx::Error> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query!(
        r#"SELECT t.id AS "id!", t.relative_path AS "relative_path!"
           FROM json_each(?1) ids
           JOIN tracks t ON t.id = ids.value AND t.missing_at IS NULL
           WHERE EXISTS (SELECT 1 FROM library_permissions p
                         WHERE p.library_id = t.library_id AND p.user_id = ?2)"#,
        Json(ids.to_vec()),
        user_id,
    )
    .with_operation("SELECT", "tracks")
    .fetch_all(db.pool())
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.id, row.relative_path.replace('\\', "/")))
        .collect())
}

pub(super) fn import_name(parsed: Option<&str>) -> String {
    derived_name(parsed, "Imported playlist").unwrap_or_else(|| "Imported playlist".to_owned())
}

pub(super) fn library_name(parsed: Option<&str>, relative: &str) -> String {
    let fallback = Path::new(relative)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("Playlist");
    derived_name(parsed, fallback).unwrap_or_else(|| "Playlist".to_owned())
}

fn derived_name(parsed: Option<&str>, fallback: &str) -> Option<String> {
    let value = parsed
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(fallback)
        .trim();
    if value.is_empty() {
        return None;
    }
    Some(value.chars().take(MAX_PLAYLIST_NAME_CHARS).collect())
}

fn out_entry<'a>(
    entry: &'a claveso_protocol::PlaylistEntry,
    path: &'a str,
) -> Option<OutEntry<'a>> {
    let track = entry.track.as_ref()?;
    Some(OutEntry {
        path,
        title: &track.title,
        artist: track.artists.first().map(|artist| artist.name.as_str()),
        duration_ms: track.duration_ms,
    })
}

pub(super) fn format_export(
    name: &str,
    entries: &[claveso_protocol::PlaylistEntry],
    paths: &HashMap<i64, String>,
) -> String {
    let out: Vec<OutEntry<'_>> = entries
        .iter()
        .filter_map(|entry| {
            let path = paths.get(&entry.track_id.get())?;
            out_entry(entry, path)
        })
        .collect();
    m3u::write(name, &out)
}

pub(super) async fn read_library_file(root: &Path, relative: &str) -> Result<Parsed, String> {
    let path = root.join(relative);
    let mut file = tokio::fs::File::open(&path)
        .await
        .map_err(|err| err.to_string())?
        .take(u64::try_from(MAX_M3U_BYTES).unwrap_or(u64::MAX) + 1);
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .await
        .map_err(|err| err.to_string())?;
    if bytes.len() > MAX_M3U_BYTES {
        return Err(m3u::M3uError::TooLarge.to_string());
    }
    tokio::task::spawn_blocking(move || {
        let text = m3u::decode(bytes);
        m3u::parse(&text).map_err(|err| err.to_string())
    })
    .await
    .map_err(|err| err.to_string())?
}

#[tracing::instrument(
    skip_all,
    fields(library_id = %library_id, playlists = playlist_files.len()),
    err(level = "info")
)]
pub(crate) async fn sync_library_playlists(
    db: &Database,
    library_id: i64,
    root: &Path,
    playlist_files: &[String],
    unreadable: &[PathBuf],
) -> Result<(), PlaylistError> {
    let scope = Scope::Library {
        library_id,
        root: root.to_string_lossy().into_owned(),
    };
    let mut files: Vec<&String> = playlist_files.iter().collect();
    files.sort();
    files.dedup();
    let mut active = HashSet::new();
    let mut parsed_files: Vec<(String, Option<String>, String, Parsed)> = Vec::new();
    for relative in files {
        active.insert(relative.clone());
        let parsed = match read_library_file(root, relative).await {
            Ok(parsed) => parsed,
            Err(error) => {
                tracing::warn!(
                    library_id,
                    path = %root.join(relative).display(),
                    %error,
                    "cannot read library playlist"
                );
                continue;
            }
        };
        let base_dir = Path::new(relative)
            .parent()
            .and_then(Path::to_str)
            .map(|path| path.replace('\\', "/"));
        let name = library_name(parsed.name.as_deref(), relative);
        parsed_files.push((relative.clone(), base_dir, name, parsed));
    }
    if !parsed_files.is_empty() {
        let groups: Vec<(Option<&str>, &[Entry])> = parsed_files
            .iter()
            .map(|(_, base_dir, _, parsed)| (base_dir.as_deref(), parsed.entries.as_slice()))
            .collect();
        let resolved = resolve_groups(db, &scope, &groups).await?;
        for ((relative, _, name, _), ids) in parsed_files.into_iter().zip(resolved) {
            upsert_library_playlist(db, library_id, &relative, &name, &ids).await?;
        }
    }
    let existing = sqlx::query!(
        r#"SELECT id AS "id!", source_path AS "source_path!"
           FROM playlists WHERE library_id = ?"#,
        library_id
    )
    .with_operation("SELECT", "playlists")
    .fetch_all(db.pool())
    .await?;
    for row in existing {
        if active.contains(&row.source_path) {
            continue;
        }
        if unreadable
            .iter()
            .any(|dir| Path::new(&row.source_path).starts_with(dir))
        {
            continue;
        }
        sqlx::query!("DELETE FROM playlists WHERE id = ?", row.id)
            .with_operation("DELETE", "playlists")
            .execute(db.pool())
            .await?;
    }
    Ok(())
}

async fn upsert_library_playlist(
    db: &Database,
    library_id: i64,
    source_path: &str,
    name: &str,
    ids: &[i64],
) -> Result<(), PlaylistError> {
    let existing = sqlx::query!(
        r#"SELECT id AS "id!", name FROM playlists
           WHERE library_id = ? AND source_path = ?"#,
        library_id,
        source_path
    )
    .with_operation("SELECT", "playlists")
    .fetch_optional(db.pool())
    .await?;
    let now = now_ms();
    if let Some(row) = existing {
        let current: Vec<i64> = sqlx::query_scalar!(
            "SELECT track_id FROM playlist_tracks WHERE playlist_id = ? ORDER BY position",
            row.id
        )
        .with_operation("SELECT", "playlist_tracks")
        .fetch_all(db.pool())
        .await?;
        if row.name == name && current.as_slice() == ids {
            return Ok(());
        }
        let mut tx = db.begin_write().await?;
        sqlx::query!(
            "UPDATE playlists SET name = ?, revision = revision + 1, updated_at = ?
             WHERE id = ?",
            name,
            now,
            row.id
        )
        .with_operation("UPDATE", "playlists")
        .execute(&mut tx)
        .await?;
        super::write_tracks(&mut tx, row.id, ids).await?;
        tx.commit().await?;
        return Ok(());
    }
    let id = db.new_id()?;
    let mut tx = db.begin_write().await?;
    sqlx::query!(
        "INSERT INTO playlists
           (id, user_id, library_id, source_path, name, rules, created_at, updated_at)
         VALUES (?1, NULL, ?2, ?3, ?4, NULL, ?5, ?6)",
        id,
        library_id,
        source_path,
        name,
        now,
        now
    )
    .with_operation("INSERT", "playlists")
    .execute(&mut tx)
    .await?;
    super::write_tracks(&mut tx, id, ids).await?;
    tx.commit().await?;
    Ok(())
}
