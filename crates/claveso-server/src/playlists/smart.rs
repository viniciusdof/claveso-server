use claveso_protocol::limits::{
    MAX_PLAYLIST_LEN, MAX_RULE_DAYS, MAX_RULE_DEPTH, MAX_RULE_TEXT_CHARS, MAX_RULES, MAX_SORT_KEYS,
};
use claveso_protocol::{
    Condition, DateMatch, IdMatch, NumberMatch, Rule, SmartLimit, SmartRules, SortBy, TextMatch,
    TextOp,
};
use sqlx::{QueryBuilder, Sqlite};

const DAY_MS: i64 = 86_400_000;

pub(super) fn validate(rules: &SmartRules) -> Result<(), String> {
    let mut count = 0;
    check(&rules.matches, 1, &mut count)?;
    if rules.sort.len() > MAX_SORT_KEYS {
        return Err(format!("at most {MAX_SORT_KEYS} sort keys"));
    }
    match rules.limit {
        Some(SmartLimit::Tracks(tracks))
            if tracks == 0 || usize::try_from(tracks).is_ok_and(|n| n > MAX_PLAYLIST_LEN) =>
        {
            Err(format!("limit.tracks must be 1 to {MAX_PLAYLIST_LEN}"))
        }
        Some(SmartLimit::DurationMs(ms)) if ms <= 0 => {
            Err("limit.duration_ms must be positive".to_owned())
        }
        _ => Ok(()),
    }
}

fn check(rule: &Rule, depth: usize, count: &mut usize) -> Result<(), String> {
    *count += 1;
    if *count > MAX_RULES {
        return Err(format!("at most {MAX_RULES} rules, groups included"));
    }
    if depth > MAX_RULE_DEPTH {
        return Err(format!("rules nest at most {MAX_RULE_DEPTH} deep"));
    }
    match rule {
        Rule::All(rules) | Rule::Any(rules) => rules
            .iter()
            .try_for_each(|rule| check(rule, depth + 1, count)),
        Rule::Not(rule) => check(rule, depth + 1, count),
        Rule::Where(condition) => check_condition(condition),
    }
}

fn check_condition(condition: &Condition) -> Result<(), String> {
    match condition {
        Condition::Title(text)
        | Condition::Artist(text)
        | Condition::Album(text)
        | Condition::Genre(text)
        | Condition::Format(text) => {
            let chars = text.value.chars().count();
            if chars == 0 || chars > MAX_RULE_TEXT_CHARS {
                return Err(format!(
                    "text must be 1 to {MAX_RULE_TEXT_CHARS} characters"
                ));
            }
        }
        Condition::Year(number)
        | Condition::DurationMs(number)
        | Condition::Plays(number)
        | Condition::Skips(number) => {
            if let NumberMatch::Between { from, to } = number
                && from > to
            {
                return Err("between needs from <= to".to_owned());
            }
        }
        Condition::AddedAt(date) | Condition::LastPlayedAt(date) => {
            if let DateMatch::InLast { days } | DateMatch::NotInLast { days } = date
                && !(1..=MAX_RULE_DAYS).contains(days)
            {
                return Err(format!("days must be 1 to {MAX_RULE_DAYS}"));
            }
        }
        Condition::Library(_) | Condition::Favorite => {}
    }
    Ok(())
}

/// Selects the ids of the matching tracks the user can play, in playlist order.
pub(super) fn query(rules: &SmartRules, user_id: i64, now: i64) -> QueryBuilder<Sqlite> {
    let budget = match rules.limit {
        Some(SmartLimit::DurationMs(ms)) => Some(ms),
        _ => None,
    };
    let mut q = QueryBuilder::new(
        "WITH stats AS (
            SELECT track_id, SUM(kind = 'play') AS plays, SUM(kind = 'skip') AS skips,
                   MAX(CASE WHEN kind = 'play' THEN started_at END) AS last_played
            FROM history_entries WHERE track_id IS NOT NULL AND user_id = ",
    );
    q.push_bind(user_id);
    q.push(if budget.is_some() {
        // Materialized so random() is drawn once per track for both window functions.
        " GROUP BY track_id), candidates AS MATERIALIZED ("
    } else {
        " GROUP BY track_id), candidates AS ("
    });
    q.push(
        "SELECT t.id, t.duration_ms, t.title, t.artist_tag AS artist,
                   COALESCE(al.sort_title, al.title) AS album, t.album_id,
                   t.disc_number AS disc, t.track_number AS track_no,
                   CAST(substr(al.release_date, 1, 4) AS INTEGER) AS year,
                   COALESCE(s.plays, 0) AS plays, t.created_at AS added_at,
                   s.last_played, random() AS shuffle,
                   EXISTS (SELECT 1 FROM favorites f
                            WHERE f.user_id = ",
    );
    q.push_bind(user_id);
    q.push(
        " AND f.kind = 'track' AND f.target_id = t.id) AS favorite
            FROM tracks t
            JOIN library_permissions p ON p.library_id = t.library_id AND p.user_id = ",
    );
    q.push_bind(user_id);
    q.push(
        " LEFT JOIN albums al ON al.id = t.album_id
            LEFT JOIN stats s ON s.track_id = t.id
            WHERE t.missing_at IS NULL AND ",
    );
    push_rule(&mut q, &rules.matches, now);
    let cap = match rules.limit {
        Some(SmartLimit::Tracks(tracks)) => i64::from(tracks),
        _ => i64::MAX,
    }
    .min(i64::try_from(MAX_PLAYLIST_LEN).unwrap_or(i64::MAX));
    let Some(ms) = budget else {
        q.push(") SELECT id FROM candidates ORDER BY ");
        push_order(&mut q, rules);
        q.push(" LIMIT ").push_bind(cap);
        return q;
    };
    q.push(
        "),
        ranked AS (
            SELECT id, duration_ms, ROW_NUMBER() OVER w AS n, SUM(duration_ms) OVER w AS running
            FROM candidates WINDOW w AS (ORDER BY ",
    );
    push_order(&mut q, rules);
    q.push(")) SELECT id FROM ranked WHERE n <= ");
    q.push_bind(cap);
    q.push(" AND running <= ").push_bind(ms);
    q.push(" ORDER BY n");
    q
}

pub(super) fn time_dependent(rules: &SmartRules) -> bool {
    rules.sort.iter().any(|key| key.by == SortBy::Random) || relative(&rules.matches)
}

fn relative(rule: &Rule) -> bool {
    match rule {
        Rule::All(rules) | Rule::Any(rules) => rules.iter().any(relative),
        Rule::Not(rule) => relative(rule),
        Rule::Where(Condition::AddedAt(date) | Condition::LastPlayedAt(date)) => {
            matches!(date, DateMatch::InLast { .. } | DateMatch::NotInLast { .. })
        }
        Rule::Where(_) => false,
    }
}

fn push_order(q: &mut QueryBuilder<Sqlite>, rules: &SmartRules) {
    let album = ["album COLLATE NOCASE", "album_id", "disc", "track_no"];
    let default = [(&album[..], false), (&["title COLLATE NOCASE"][..], false)];
    let keys: Vec<(&[&str], bool)> = if rules.sort.is_empty() {
        default.to_vec()
    } else {
        rules
            .sort
            .iter()
            .map(|key| {
                let columns: &[&str] = match key.by {
                    SortBy::Title => &["title COLLATE NOCASE"],
                    SortBy::Artist => &["artist COLLATE NOCASE"],
                    SortBy::Album => &album,
                    SortBy::Year => &["year"],
                    SortBy::DurationMs => &["duration_ms"],
                    SortBy::Plays => &["plays"],
                    SortBy::AddedAt => &["added_at"],
                    SortBy::LastPlayedAt => &["last_played"],
                    SortBy::Random => &["shuffle"],
                };
                (columns, key.desc)
            })
            .collect()
    };
    for (columns, desc) in keys {
        for column in columns {
            q.push(column);
            q.push(if desc {
                " DESC NULLS LAST, "
            } else {
                " ASC NULLS LAST, "
            });
        }
    }
    q.push("id");
}

fn push_rule(q: &mut QueryBuilder<Sqlite>, rule: &Rule, now: i64) {
    match rule {
        Rule::All(rules) => push_group(q, rules, " AND ", "1", now),
        Rule::Any(rules) => push_group(q, rules, " OR ", "0", now),
        Rule::Not(rule) => {
            q.push("NOT (");
            push_rule(q, rule, now);
            q.push(")");
        }
        Rule::Where(condition) => {
            // Two-valued logic, so `not` of an unknown album or year matches.
            q.push("IFNULL((");
            push_condition(q, condition, now);
            q.push("), 0)");
        }
    }
}

fn push_group(q: &mut QueryBuilder<Sqlite>, rules: &[Rule], join: &str, empty: &str, now: i64) {
    if rules.is_empty() {
        q.push(empty);
        return;
    }
    q.push("(");
    for (i, rule) in rules.iter().enumerate() {
        if i > 0 {
            q.push(join);
        }
        push_rule(q, rule, now);
    }
    q.push(")");
}

fn push_condition(q: &mut QueryBuilder<Sqlite>, condition: &Condition, now: i64) {
    match condition {
        Condition::Title(text) => push_text(q, "t.title", text),
        Condition::Album(text) => push_text(q, "al.title", text),
        Condition::Format(text) => push_text(q, "t.format", text),
        Condition::Artist(text) => push_any_text(
            q,
            "SELECT 1 FROM track_artists ta JOIN artists ar ON ar.id = ta.artist_id
             WHERE ta.track_id = t.id AND ta.role = 'artist' AND ar.name",
            text,
        ),
        Condition::Genre(text) => push_any_text(
            q,
            "SELECT 1 FROM track_genres tg JOIN genres g ON g.id = tg.genre_id
             WHERE tg.track_id = t.id AND g.name",
            text,
        ),
        Condition::Library(IdMatch::Is { value }) => {
            q.push("t.library_id = ").push_bind(value.get());
        }
        Condition::Library(IdMatch::IsNot { value }) => {
            q.push("t.library_id != ").push_bind(value.get());
        }
        Condition::Year(number) => {
            push_number(q, "CAST(substr(al.release_date, 1, 4) AS INTEGER)", number);
        }
        Condition::DurationMs(number) => push_number(q, "t.duration_ms", number),
        Condition::Plays(number) => push_number(q, "COALESCE(s.plays, 0)", number),
        Condition::Skips(number) => push_number(q, "COALESCE(s.skips, 0)", number),
        Condition::AddedAt(date) => push_date(q, "t.created_at", date, now),
        Condition::LastPlayedAt(date) => push_date(q, "s.last_played", date, now),
        Condition::Favorite => {
            q.push("favorite");
        }
    }
}

const fn negated(op: TextOp) -> bool {
    matches!(op, TextOp::IsNot | TextOp::NotContains)
}

fn push_text(q: &mut QueryBuilder<Sqlite>, column: &str, text: &TextMatch) {
    if negated(text.op) {
        q.push("NOT ");
    }
    q.push("(").push(column);
    push_compare(q, text);
    q.push(")");
}

fn push_any_text(q: &mut QueryBuilder<Sqlite>, subquery: &str, text: &TextMatch) {
    q.push(if negated(text.op) {
        "NOT EXISTS ("
    } else {
        "EXISTS ("
    });
    q.push(subquery);
    push_compare(q, text);
    q.push(")");
}

fn push_compare(q: &mut QueryBuilder<Sqlite>, text: &TextMatch) {
    let escaped = || {
        text.value
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    };
    let pattern = match text.op {
        TextOp::Is | TextOp::IsNot => {
            q.push(" = ")
                .push_bind(text.value.clone())
                .push(" COLLATE NOCASE");
            return;
        }
        TextOp::Contains | TextOp::NotContains => format!("%{}%", escaped()),
        TextOp::StartsWith => format!("{}%", escaped()),
        TextOp::EndsWith => format!("%{}", escaped()),
    };
    q.push(" LIKE ").push_bind(pattern).push(" ESCAPE '\\'");
}

fn push_number(q: &mut QueryBuilder<Sqlite>, column: &str, number: &NumberMatch) {
    q.push(column);
    match *number {
        NumberMatch::Is { value } => q.push(" = ").push_bind(value),
        NumberMatch::IsNot { value } => q.push(" != ").push_bind(value),
        NumberMatch::LessThan { value } => q.push(" < ").push_bind(value),
        NumberMatch::GreaterThan { value } => q.push(" > ").push_bind(value),
        NumberMatch::Between { from, to } => q
            .push(" BETWEEN ")
            .push_bind(from)
            .push(" AND ")
            .push_bind(to),
    };
}

fn push_date(q: &mut QueryBuilder<Sqlite>, column: &str, date: &DateMatch, now: i64) {
    let cutoff = |days: u32| now.saturating_sub(i64::from(days) * DAY_MS);
    match *date {
        DateMatch::InLast { days } => {
            q.push(column).push(" >= ").push_bind(cutoff(days));
        }
        DateMatch::NotInLast { days } => {
            q.push(column)
                .push(" IS NULL OR ")
                .push(column)
                .push(" < ")
                .push_bind(cutoff(days));
        }
        DateMatch::Before { at } => {
            q.push(column).push(" < ").push_bind(at);
        }
        DateMatch::After { at } => {
            q.push(column).push(" > ").push_bind(at);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    use claveso_protocol::{Id, Playlist};
    use lofty::prelude::ItemKey;
    use serde_json::json;

    use super::*;
    use crate::catalog::{CatalogService, PageRequest};
    use crate::db::{Database, now_ms};
    use crate::library::LibraryService;
    use crate::playlists::{PlaylistError, PlaylistPatch, PlaylistService};
    use crate::testing::{TempDir, put, scan, user};
    use claveso_protocol::PlaylistOp;

    fn rules(json: &str) -> SmartRules {
        serde_json::from_str(json).unwrap()
    }

    struct Fixture {
        _dir: TempDir,
        db: Database,
        service: PlaylistService,
        alice: i64,
        hidden_library: i64,
    }

    async fn fixture() -> Fixture {
        let dir = TempDir::new();
        let db = Database::open_in_memory().await.unwrap();
        let libraries = LibraryService::new(db.clone());
        let alice = user(&db, "alice").await;
        let bob = user(&db, "bob").await;

        let music = dir.child("music");
        let tagged =
            |title, artist, album: Option<&'static str>, genre, date: Option<&'static str>| {
                let mut items = vec![
                    (ItemKey::TrackTitle, title),
                    (ItemKey::TrackArtist, artist),
                    (ItemKey::Genre, genre),
                ];
                items.extend(album.map(|album| (ItemKey::AlbumTitle, album)));
                items.extend(date.map(|date| (ItemKey::ReleaseDate, date)));
                items
            };
        let root = Path::new(&music);
        put(
            root,
            "a.flac",
            "silence.flac",
            &tagged(
                "Blue Train",
                "John Coltrane",
                Some("Blue Train"),
                "Jazz",
                Some("1957"),
            ),
        );
        put(
            root,
            "b.flac",
            "silence.flac",
            &tagged(
                "So What",
                "Miles Davis",
                Some("Kind of Blue"),
                "Jazz",
                Some("1959"),
            ),
        );
        put(
            root,
            "c.flac",
            "silence.flac",
            &tagged("50%_off", "Ann", None, "Rock", None),
        );
        put(
            root,
            "d.flac",
            "silence.flac",
            &tagged(
                "Paranoid",
                "Black Sabbath",
                Some("Paranoid"),
                "Rock",
                Some("1970"),
            ),
        );
        let other = dir.child("other");
        put(
            Path::new(&other),
            "e.flac",
            "silence.flac",
            &tagged("Hidden", "Ann", Some("Secret"), "Jazz", Some("1958")),
        );

        let music = libraries.create("Music", &music, None).await.unwrap();
        libraries.set_access(music, &[alice, bob]).await.unwrap();
        let hidden_library = libraries.create("Other", &other, None).await.unwrap();
        libraries.set_access(hidden_library, &[bob]).await.unwrap();
        for id in [music, hidden_library] {
            scan(&db, &libraries.get(id).await.unwrap()).await;
        }

        record_plays(&db, alice, bob).await;
        let service = PlaylistService::new(
            db.clone(),
            CatalogService::new(db.clone()),
            crate::metrics::Metrics::new(),
        );
        Fixture {
            _dir: dir,
            db,
            service,
            alice,
            hidden_library,
        }
    }

    async fn record_plays(db: &Database, alice: i64, bob: i64) {
        let now = now_ms();
        let days_ago = |days: i64| now - days * 86_400_000;
        for (who, title, kind, at) in [
            (alice, "So What", "play", days_ago(1)),
            (alice, "So What", "play", days_ago(2)),
            (alice, "So What", "play", days_ago(3)),
            (alice, "Blue Train", "play", days_ago(200)),
            (alice, "Paranoid", "skip", days_ago(1)),
            (alice, "Paranoid", "skip", days_ago(1)),
            (bob, "50%_off", "play", days_ago(1)),
        ] {
            sqlx::query(
                "INSERT INTO history_entries
               (id, client_id, user_id, track_id, kind, started_at, listened_ms, created_at)
             SELECT ?, randomblob(16), ?, id, ?, ?, 1000, ? FROM tracks WHERE title = ?",
            )
            .bind(db.new_id().unwrap())
            .bind(who)
            .bind(kind)
            .bind(at)
            .bind(now)
            .bind(title)
            .execute(db.pool())
            .await
            .unwrap();
        }
    }

    impl Fixture {
        async fn titles(&self, rules: serde_json::Value) -> Vec<String> {
            let rules: SmartRules = serde_json::from_value(rules).unwrap();
            let detail = self
                .service
                .create(self.alice, "Smart", &[], Some(&rules))
                .await
                .unwrap();
            detail
                .entries
                .into_iter()
                .map(|entry| entry.track.unwrap().title)
                .collect()
        }
    }

    fn cond(condition: &serde_json::Value) -> serde_json::Value {
        json!({ "match": { "where": condition } })
    }

    #[tokio::test]
    async fn the_favorite_condition_follows_the_user() {
        let f = fixture().await;
        let track: i64 = sqlx::query_scalar("SELECT id FROM tracks WHERE title = 'Blue Train'")
            .fetch_one(f.db.pool())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO favorites (user_id, kind, target_id, created_at)
             VALUES (?, 'track', ?, ?)",
        )
        .bind(f.alice)
        .bind(track)
        .bind(now_ms())
        .execute(f.db.pool())
        .await
        .unwrap();

        assert_eq!(
            f.titles(cond(&json!({"field": "favorite"}))).await,
            ["Blue Train"]
        );
        assert_eq!(
            f.titles(json!({"match": {"not": {"where": {"field": "favorite"}}}}))
                .await,
            ["So What", "Paranoid", "50%_off"]
        );
    }

    #[tokio::test]
    async fn conditions_match_on_every_field_kind() {
        let f = fixture().await;
        let cases = [
            (
                cond(&json!({"field": "genre", "op": "is", "value": "jazz"})),
                vec!["Blue Train", "So What"],
            ),
            (
                json!({"match": {"not": {"where": {"field": "genre", "op": "is", "value": "Jazz"}}}}),
                vec!["Paranoid", "50%_off"],
            ),
            (
                cond(&json!({"field": "artist", "op": "is_not", "value": "MILES DAVIS"})),
                vec!["Blue Train", "Paranoid", "50%_off"],
            ),
            (
                cond(&json!({"field": "album", "op": "starts_with", "value": "kind"})),
                vec!["So What"],
            ),
            (
                cond(&json!({"field": "title", "op": "contains", "value": "%_"})),
                vec!["50%_off"],
            ),
            (
                cond(&json!({"field": "title", "op": "ends_with", "value": "_"})),
                vec![],
            ),
            (
                cond(&json!({"field": "year", "op": "between", "from": 1950, "to": 1960})),
                vec!["Blue Train", "So What"],
            ),
            (
                json!({"match": {"not": {"where": {"field": "year", "op": "less_than", "value": 1960}}}}),
                vec!["Paranoid", "50%_off"],
            ),
            (
                cond(&json!({"field": "skips", "op": "is", "value": 2})),
                vec!["Paranoid"],
            ),
            (
                cond(&json!({"field": "last_played_at", "op": "not_in_last", "days": 30})),
                vec!["Blue Train", "Paranoid", "50%_off"],
            ),
            (
                cond(&json!({"field": "last_played_at", "op": "in_last", "days": 30})),
                vec!["So What"],
            ),
            (
                cond(&json!({"field": "added_at", "op": "before", "at": 0})),
                vec![],
            ),
            (
                cond(&json!({"field": "format", "op": "is", "value": "FLAC"})),
                vec!["Blue Train", "So What", "Paranoid", "50%_off"],
            ),
            (
                cond(&json!({"field": "album", "op": "is_not", "value": "Paranoid"})),
                vec!["Blue Train", "So What"],
            ),
            (
                cond(&json!({"field": "genre", "op": "not_contains", "value": "AZ"})),
                vec!["Paranoid", "50%_off"],
            ),
            (json!({"match": {"any": []}}), vec![]),
        ];
        for (rules, expected) in cases {
            assert_eq!(f.titles(rules.clone()).await, expected, "{rules}");
        }
    }

    #[tokio::test]
    async fn only_accessible_tracks_and_own_history_count() {
        let f = fixture().await;
        let hidden = Id::from(f.hidden_library).to_string();
        assert_eq!(
            f.titles(cond(
                &json!({"field": "library", "op": "is", "value": hidden})
            ))
            .await,
            Vec::<String>::new()
        );
        assert_eq!(
            f.titles(json!({
                "match": {"where": {"field": "plays", "op": "greater_than", "value": 0}},
                "sort": [{"by": "plays", "desc": true}]
            }))
            .await,
            ["So What", "Blue Train"],
            "bob's play of 50%_off is not alice's"
        );
    }

    #[tokio::test]
    async fn sort_and_limits_shape_the_result() {
        let f = fixture().await;
        let all = json!({"all": []});
        assert_eq!(
            f.titles(json!({"match": all, "sort": [{"by": "title", "desc": true}], "limit": {"tracks": 2}}))
                .await,
            ["So What", "Paranoid"]
        );
        assert_eq!(
            f.titles(json!({"match": all, "sort": [{"by": "year"}]}))
                .await,
            ["Blue Train", "So What", "Paranoid", "50%_off"],
            "unknown years sort last"
        );
        let shuffled: BTreeSet<String> = f
            .titles(json!({"match": all, "sort": [{"by": "random"}]}))
            .await
            .into_iter()
            .collect();
        assert_eq!(shuffled.len(), 4);

        let duration: i64 = sqlx::query_scalar("SELECT duration_ms FROM tracks LIMIT 1")
            .fetch_one(f.db.pool())
            .await
            .unwrap();
        for (budget, expected) in [(2 * duration - 1, 1), (2 * duration, 2)] {
            let titles = f
                .titles(json!({"match": all, "limit": {"duration_ms": budget}}))
                .await;
            assert_eq!(titles.len(), expected, "budget {budget}");
        }
    }

    #[tokio::test]
    async fn smart_playlists_are_edited_through_their_rules() {
        let f = fixture().await;
        let jazz =
            rules(r#"{"match": {"where": {"field": "genre", "op": "is", "value": "Jazz"}}}"#);
        let created = f
            .service
            .create(f.alice, "Jazz", &[], Some(&jazz))
            .await
            .unwrap();
        let id = created.playlist.id.get();
        assert_eq!(created.playlist.rules.as_ref(), Some(&jazz));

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
        let summary = Playlist {
            track_count: None,
            duration_ms: None,
            ..created.playlist.clone()
        };
        assert_eq!(listed.items, [summary], "a list does not run the rules");
        assert_eq!(created.playlist.track_count, Some(2));

        let rock =
            rules(r#"{"match": {"where": {"field": "genre", "op": "is", "value": "Rock"}}}"#);
        let edited = f
            .service
            .patch(
                f.alice,
                id,
                &PlaylistPatch {
                    revision: 0,
                    ops: vec![PlaylistOp::SetRules { rules: rock }],
                },
            )
            .await
            .unwrap();
        assert_eq!(edited.playlist.revision, 1);
        assert_eq!(edited.entries.len(), 2);

        let deeper =
            rules(r#"{"match": {"where": {"field": "genre", "op": "is", "value": "Jazz"}}}"#);
        let edited = f
            .service
            .patch(
                f.alice,
                id,
                &PlaylistPatch {
                    revision: 1,
                    ops: vec![PlaylistOp::SetRules { rules: deeper }],
                },
            )
            .await
            .unwrap();
        assert_eq!(
            edited.entries[0].track.as_ref().unwrap().title,
            "Blue Train"
        );

        let some_track = Id::from(1);
        assert!(matches!(
            f.service
                .create(f.alice, "Both", &[some_track], Some(&jazz))
                .await,
            Err(PlaylistError::InvalidRules(_))
        ));
    }

    #[tokio::test]
    async fn smart_and_plain_playlists_cannot_switch() {
        let f = fixture().await;
        let jazz =
            rules(r#"{"match": {"where": {"field": "genre", "op": "is", "value": "Jazz"}}}"#);
        let id = f
            .service
            .create(f.alice, "Jazz", &[], Some(&jazz))
            .await
            .unwrap()
            .playlist
            .id
            .get();
        let plain = f
            .service
            .create(f.alice, "Plain", &[], None)
            .await
            .unwrap()
            .playlist;
        for (target, revision, op) in [
            (
                id,
                0,
                PlaylistOp::Append {
                    tracks: vec![Id::from(1)],
                },
            ),
            (
                plain.id.get(),
                plain.revision,
                PlaylistOp::SetRules {
                    rules: rules(r#"{"match": {"all": []}}"#),
                },
            ),
        ] {
            assert!(
                matches!(
                    f.service
                        .patch(
                            f.alice,
                            target,
                            &PlaylistPatch {
                                revision,
                                ops: vec![op.clone()],
                            },
                        )
                        .await,
                    Err(PlaylistError::InvalidEdit(_))
                ),
                "{op:?}"
            );
        }
        let empty = PlaylistOp::SetRules {
            rules: rules(r#"{"match": {"where": {"field": "title", "op": "is", "value": ""}}}"#),
        };
        assert!(matches!(
            f.service
                .patch(
                    f.alice,
                    id,
                    &PlaylistPatch {
                        revision: 0,
                        ops: vec![empty],
                    },
                )
                .await,
            Err(PlaylistError::InvalidRules(_))
        ));
    }

    async fn exec(db: &Database, sql: &'static str, binds: &[i64]) {
        let mut query = sqlx::query(sql);
        for bind in binds {
            query = query.bind(bind);
        }
        query.execute(db.pool()).await.unwrap();
    }

    #[tokio::test]
    async fn cached_results_follow_every_change_that_can_alter_them() {
        let f = fixture().await;
        let rules = json!({"match": {"any": [
            {"where": {"field": "favorite"}},
            {"where": {"field": "title", "op": "starts_with", "value": "Renamed"}},
            {"where": {"field": "plays", "op": "greater_than", "value": 0}}
        ]}});
        let id = f
            .service
            .create(
                f.alice,
                "Smart",
                &[],
                Some(&serde_json::from_value(rules).unwrap()),
            )
            .await
            .unwrap()
            .playlist
            .id
            .get();
        let titles = || async {
            let mut titles: Vec<String> = f
                .service
                .get(f.alice, id)
                .await
                .unwrap()
                .unwrap()
                .entries
                .into_iter()
                .map(|entry| entry.track.unwrap().title)
                .collect();
            titles.sort();
            titles
        };
        assert_eq!(titles().await, ["Blue Train", "So What"]);

        exec(
            &f.db,
            "INSERT INTO favorites (user_id, kind, target_id, created_at)
             SELECT ?, 'track', id, 0 FROM tracks WHERE title = 'Paranoid'",
            &[f.alice],
        )
        .await;
        assert_eq!(titles().await, ["Blue Train", "Paranoid", "So What"]);

        exec(
            &f.db,
            "UPDATE tracks SET title = 'Renamed' WHERE title = '50%_off'",
            &[],
        )
        .await;
        assert_eq!(
            titles().await,
            ["Blue Train", "Paranoid", "Renamed", "So What"]
        );

        exec(
            &f.db,
            "DELETE FROM history_entries WHERE user_id = ?",
            &[f.alice],
        )
        .await;
        assert_eq!(titles().await, ["Paranoid", "Renamed"]);

        exec(
            &f.db,
            "DELETE FROM library_permissions WHERE user_id = ?",
            &[f.alice],
        )
        .await;
        assert_eq!(titles().await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn tag_and_delete_changes_invalidate_cached_results() {
        let f = fixture().await;
        let cases = [
            (
                json!({ "where": {"field": "album", "op": "is", "value": "Kind of Blue"} }),
                "UPDATE albums SET title = 'Kind' WHERE title = 'Kind of Blue'",
                vec!["So What"],
                Vec::<&str>::new(),
            ),
            (
                json!({ "where": {"field": "artist", "op": "is", "value": "Black Sabbath"} }),
                "UPDATE artists SET name = 'Sabbath' WHERE name = 'Black Sabbath'",
                vec!["Paranoid"],
                Vec::<&str>::new(),
            ),
            (
                json!({ "where": {"field": "genre", "op": "is", "value": "Rock"} }),
                "DELETE FROM track_genres
                 WHERE genre_id = (SELECT id FROM genres WHERE name = 'Rock')",
                vec!["Paranoid", "50%_off"],
                Vec::<&str>::new(),
            ),
            (
                json!({ "all": [] }),
                "DELETE FROM tracks WHERE title = '50%_off'",
                vec!["Blue Train", "So What", "Paranoid", "50%_off"],
                vec!["Blue Train", "So What", "Paranoid"],
            ),
        ];
        for (matches, change, before, after) in cases {
            let rules = json!({ "match": matches });
            let id = f
                .service
                .create(
                    f.alice,
                    "Smart",
                    &[],
                    Some(&serde_json::from_value(rules).unwrap()),
                )
                .await
                .unwrap()
                .playlist
                .id
                .get();
            let titles = || async {
                f.service
                    .get(f.alice, id)
                    .await
                    .unwrap()
                    .unwrap()
                    .entries
                    .into_iter()
                    .map(|entry| entry.track.unwrap().title)
                    .collect::<Vec<_>>()
            };
            assert_eq!(titles().await, before, "{change}");
            exec(&f.db, change, &[]).await;
            assert_eq!(titles().await, after, "{change}");
        }
    }

    #[tokio::test]
    async fn an_unchanged_catalog_is_served_from_the_cache() {
        let f = fixture().await;
        let jazz = json!({"match": {"where": {"field": "title", "op": "is", "value": "So What"}}});
        let id = f
            .service
            .create(
                f.alice,
                "Smart",
                &[],
                Some(&serde_json::from_value(jazz).unwrap()),
            )
            .await
            .unwrap()
            .playlist
            .id
            .get();
        exec(&f.db, "DROP TRIGGER tracks_generation_update", &[]).await;
        exec(
            &f.db,
            "UPDATE tracks SET title = 'Unseen' WHERE title = 'So What'",
            &[],
        )
        .await;
        let detail = f.service.get(f.alice, id).await.unwrap().unwrap();
        assert_eq!(
            detail.entries.len(),
            1,
            "without a generation bump the cached ids stand"
        );
    }

    #[tokio::test]
    async fn rules_past_the_time_budget_fail_instead_of_running_on() {
        let f = fixture().await;
        exec(
            &f.db,
            "WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5000)
             INSERT INTO history_entries
                 (id, client_id, user_id, track_id, kind, started_at, listened_ms, created_at)
             SELECT i, randomblob(16), ?, (SELECT MIN(id) FROM tracks), 'play', 0, 1, 0 FROM n",
            &[f.alice],
        )
        .await;
        let service = f.service.clone().with_budget(std::time::Duration::ZERO);
        let all: SmartRules = serde_json::from_value(json!({"match": {"all": []}})).unwrap();
        assert!(matches!(
            service.create(f.alice, "Slow", &[], Some(&all)).await,
            Err(PlaylistError::TooSlow(_))
        ));
        assert_eq!(
            f.titles(json!({"match": {"all": []}})).await.len(),
            4,
            "the interrupted connection serves the next query normally"
        );
    }

    #[tokio::test]
    async fn play_counts_read_the_covering_history_index() {
        let db = Database::open_in_memory().await.unwrap();
        for rules in [
            json!({"match": {"all": []}}),
            json!({"match": {"all": []}, "limit": {"duration_ms": 1000}}),
        ] {
            let query = super::query(&serde_json::from_value(rules).unwrap(), 1, 0);
            let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "EXPLAIN QUERY PLAN {}",
                query.sql().as_str()
            )))
            .fetch_all(db.pool())
            .await
            .unwrap();
            assert!(
                plan.iter().any(|(_, _, _, detail)| detail
                    .contains("USING COVERING INDEX history_entries_user_track_idx")),
                "{plan:#?}"
            );
        }
    }

    #[test]
    fn only_clock_bound_rules_expire() {
        for (json, expected) in [
            (r#"{"match": {"all": []}}"#, false),
            (
                r#"{"match": {"all": []}, "sort": [{"by": "random"}]}"#,
                true,
            ),
            (
                r#"{"match": {"not": {"where": {"field": "added_at", "op": "in_last", "days": 3}}}}"#,
                true,
            ),
            (
                r#"{"match": {"any": [{"where": {"field": "last_played_at", "op": "not_in_last", "days": 3}}]}}"#,
                true,
            ),
            (
                r#"{"match": {"where": {"field": "added_at", "op": "before", "at": 0}}}"#,
                false,
            ),
        ] {
            assert_eq!(time_dependent(&rules(json)), expected, "{json}");
        }
    }

    #[test]
    fn rules_within_the_limits_are_valid() {
        assert!(validate(&rules(r#"{"match": {"all": []}}"#)).is_ok());
        assert!(
            validate(&rules(
                r#"{"match": {"where": {"field": "year", "op": "between", "from": 1990, "to": 1990}},
                    "limit": {"tracks": 10000}}"#
            ))
            .is_ok()
        );
    }

    #[test]
    fn out_of_range_values_are_rejected() {
        for json in [
            r#"{"match": {"where": {"field": "title", "op": "is", "value": ""}}}"#,
            r#"{"match": {"where": {"field": "year", "op": "between", "from": 2000, "to": 1990}}}"#,
            r#"{"match": {"where": {"field": "added_at", "op": "in_last", "days": 0}}}"#,
            r#"{"match": {"where": {"field": "added_at", "op": "in_last", "days": 36501}}}"#,
            r#"{"match": {"all": []}, "limit": {"tracks": 0}}"#,
            r#"{"match": {"all": []}, "limit": {"tracks": 10001}}"#,
            r#"{"match": {"all": []}, "limit": {"duration_ms": 0}}"#,
        ] {
            assert!(validate(&rules(json)).is_err(), "{json}");
        }
        let long = format!(
            r#"{{"match": {{"where": {{"field": "title", "op": "contains", "value": "{}"}}}}}}"#,
            "a".repeat(MAX_RULE_TEXT_CHARS + 1)
        );
        assert!(validate(&rules(&long)).is_err());
    }

    #[test]
    fn rule_trees_are_bounded_in_size_and_depth() {
        let mut deep = Rule::All(vec![]);
        for _ in 1..MAX_RULE_DEPTH {
            deep = Rule::Not(Box::new(deep));
        }
        let at = |matches: Rule| SmartRules {
            matches,
            sort: vec![],
            limit: None,
        };
        assert!(validate(&at(deep.clone())).is_ok());
        assert!(validate(&at(Rule::Not(Box::new(deep)))).is_err());

        let wide = |n| Rule::Any(vec![Rule::All(vec![]); n]);
        assert!(validate(&at(wide(MAX_RULES - 1))).is_ok());
        assert!(validate(&at(wide(MAX_RULES))).is_err());
    }
}
