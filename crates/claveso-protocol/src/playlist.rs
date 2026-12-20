//! Playlist DTOs.

use crate::{Id, Track};
use serde::{Deserialize, Serialize};

/// A user's playlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Playlist {
    /// Playlist id.
    pub id: Id,
    /// Display name, 1 to 100 characters.
    pub name: String,
    /// Library whose playlist file this playlist is kept in sync from; `null` for a user's own playlist.
    pub library_id: Option<Id>,
    /// File path inside that library, relative to its root; `null` for a user's own playlist.
    pub source_path: Option<String>,
    /// Number of entries, available or not; `null` for a smart playlist in a list.
    pub track_count: Option<i64>,
    /// Total duration of the available entries, in milliseconds; `null` for a smart playlist in a list.
    pub duration_ms: Option<i64>,
    /// Bumped by every change; an edit applies only if it carries this revision.
    pub revision: i64,
    /// Creation time, in Unix milliseconds.
    pub created_at: i64,
    /// Last change, in Unix milliseconds.
    pub updated_at: i64,
    /// Rules of a smart playlist, whose entries are computed on every read; `null` for a plain one.
    pub rules: Option<SmartRules>,
}

/// What a smart playlist holds, in which order, and how much of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SmartRules {
    /// Which tracks match; at most 30 rules, groups included, nested at most 8 deep.
    #[serde(rename = "match")]
    pub matches: Rule,
    /// Sort keys, first one first, at most 9; album order when empty.
    #[serde(default)]
    pub sort: Vec<SortKey>,
    /// Cap on the entries; never more than 10000 tracks.
    #[serde(default)]
    pub limit: Option<SmartLimit>,
}

/// A tree of conditions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum Rule {
    /// Every rule matches; an empty list matches every track.
    #[cfg_attr(feature = "openapi", schema(no_recursion))]
    All(Vec<Rule>),
    /// At least one rule matches; an empty list matches nothing.
    #[cfg_attr(feature = "openapi", schema(no_recursion))]
    Any(Vec<Rule>),
    /// The rule does not match.
    #[cfg_attr(feature = "openapi", schema(no_recursion))]
    Not(Box<Rule>),
    /// One condition on a track field.
    Where(Condition),
}

/// A condition on one track field; text compares ignore ASCII case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "field", rename_all = "snake_case")]
pub enum Condition {
    /// Track title.
    Title(TextMatch),
    /// Any of the track's artists; negated operators match when none does.
    Artist(TextMatch),
    /// Album title; tracks without an album never match.
    Album(TextMatch),
    /// Any of the track's genres; negated operators match when none does.
    Genre(TextMatch),
    /// Container format, such as `flac` or `mp3`.
    Format(TextMatch),
    /// The library holding the track.
    Library(IdMatch),
    /// Release year of the album.
    Year(NumberMatch),
    /// Track length, in milliseconds.
    DurationMs(NumberMatch),
    /// How often the user played the track.
    Plays(NumberMatch),
    /// How often the user skipped the track.
    Skips(NumberMatch),
    /// When the track was first scanned.
    AddedAt(DateMatch),
    /// When the user last played the track; never played counts as not recently.
    LastPlayedAt(DateMatch),
    /// The track is one of the user's favorites.
    Favorite,
}

/// A text comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct TextMatch {
    /// Comparison.
    pub op: TextOp,
    /// Text to compare with, 1 to 200 characters.
    pub value: String,
}

/// Text comparisons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum TextOp {
    /// Equal.
    Is,
    /// Not equal.
    IsNot,
    /// Contains the value.
    Contains,
    /// Does not contain the value.
    NotContains,
    /// Starts with the value.
    StartsWith,
    /// Ends with the value.
    EndsWith,
}

/// An id comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum IdMatch {
    /// Equal.
    Is {
        /// Id to compare with.
        value: Id,
    },
    /// Not equal.
    IsNot {
        /// Id to compare with.
        value: Id,
    },
}

/// A number comparison; bounds are inclusive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum NumberMatch {
    /// Equal.
    Is {
        /// Number to compare with.
        value: i64,
    },
    /// Not equal.
    IsNot {
        /// Number to compare with.
        value: i64,
    },
    /// Strictly less.
    LessThan {
        /// Number to compare with.
        value: i64,
    },
    /// Strictly greater.
    GreaterThan {
        /// Number to compare with.
        value: i64,
    },
    /// Within `from..=to`.
    Between {
        /// Lowest match.
        from: i64,
        /// Highest match, at least `from`.
        to: i64,
    },
}

/// A time comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum DateMatch {
    /// Within the last `days` days.
    InLast {
        /// 1 to 36500.
        days: u32,
    },
    /// Not within the last `days` days.
    NotInLast {
        /// 1 to 36500.
        days: u32,
    },
    /// Strictly before a moment.
    Before {
        /// Unix milliseconds.
        at: i64,
    },
    /// Strictly after a moment.
    After {
        /// Unix milliseconds.
        at: i64,
    },
}

/// One sort key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SortKey {
    /// What to sort by.
    pub by: SortBy,
    /// Largest, latest or last first.
    #[serde(default)]
    pub desc: bool,
}

/// Sortable track fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum SortBy {
    /// Track title.
    Title,
    /// Artist as tagged.
    Artist,
    /// Album, then disc and track number.
    Album,
    /// Release year of the album.
    Year,
    /// Track length.
    DurationMs,
    /// The user's play count.
    Plays,
    /// First scan time.
    AddedAt,
    /// The user's last play.
    LastPlayedAt,
    /// A new shuffle on every read.
    Random,
}

/// A cap on a smart playlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum SmartLimit {
    /// At most this many tracks, 1 to 10000.
    Tracks(u32),
    /// The leading tracks whose total length fits, in milliseconds.
    DurationMs(i64),
}

/// A playlist with its entries in order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PlaylistDetail {
    /// The playlist.
    pub playlist: Playlist,
    /// Entries in play order.
    pub entries: Vec<PlaylistEntry>,
}

/// One entry of a playlist.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PlaylistEntry {
    /// Index in the playlist, the `index` of a [`PlaylistOp`].
    pub position: usize,
    /// Track id, kept even when the track is unavailable.
    pub track_id: Id,
    /// The track; `null` when its file is gone or its library is not accessible.
    pub track: Option<Track>,
}

/// A new playlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CreatePlaylistRequest {
    /// Display name, 1 to 100 characters.
    pub name: String,
    /// First tracks, at most 10000; empty when omitted.
    #[serde(default)]
    pub tracks: Vec<Id>,
    /// Makes it a smart playlist; `tracks` must then be empty.
    #[serde(default)]
    pub rules: Option<SmartRules>,
}

/// A playlist imported from M3U/M3U8 text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ImportPlaylistRequest {
    /// Playlist name; derived from `#PLAYLIST`, or `Imported playlist` when omitted.
    #[serde(default)]
    pub name: Option<String>,
    /// M3U/M3U8 contents, up to 2 MiB.
    pub content: String,
}

/// An edit to a playlist, applied only if it is still at `revision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PlaylistPatch {
    /// The revision the client last saw; a mismatch changes nothing.
    pub revision: i64,
    /// Edits applied in order; at most 1000, and all of them validated before any applies.
    pub ops: Vec<PlaylistOp>,
}

/// One playlist edit; the `op` field names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PlaylistOp {
    /// Adds tracks at the end.
    Append {
        /// Tracks to add.
        tracks: Vec<Id>,
    },
    /// Adds tracks before the entry at `index`; `index` may be the entry count.
    Insert {
        /// Where the first added track goes.
        index: usize,
        /// Tracks to add.
        tracks: Vec<Id>,
    },
    /// Removes the entry at `index`.
    Remove {
        /// Position of the entry to remove.
        index: usize,
    },
    /// Moves the entry at `from` to `to`, the index it takes once it is out of the list.
    Move {
        /// Position of the entry to move.
        from: usize,
        /// Position the entry takes.
        to: usize,
    },
    /// Renames the playlist; 1 to 100 characters.
    Rename {
        /// New name.
        name: String,
    },
    /// Replaces the rules of a smart playlist.
    SetRules {
        /// New rules.
        rules: SmartRules,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_edit_names_its_operation() {
        let patch: PlaylistPatch = serde_json::from_str(
            r#"{"revision":2,"ops":[
                {"op":"append","tracks":["1"]},
                {"op":"insert","index":0,"tracks":["2"]},
                {"op":"remove","index":1},
                {"op":"move","from":0,"to":1},
                {"op":"rename","name":"Mix"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(patch.revision, 2);
        assert_eq!(patch.ops.len(), 5);
        assert!(matches!(patch.ops[1], PlaylistOp::Insert { index: 0, .. }));
        assert!(
            serde_json::from_str::<PlaylistPatch>(r#"{"revision":0,"ops":[{"op":"copy"}]}"#)
                .is_err()
        );
        assert!(serde_json::from_str::<PlaylistPatch>(r#"{"revision":0,"ops":[]}"#).is_ok());
        assert!(serde_json::from_str::<PlaylistPatch>(r#"{"revision":0}"#).is_err());
    }

    #[test]
    fn a_new_playlist_may_start_empty() {
        let request: CreatePlaylistRequest =
            serde_json::from_str(r#"{"name":"Road trip"}"#).unwrap();
        assert_eq!(request.tracks, Vec::<Id>::new());
        assert_eq!(request.rules, None);
    }

    #[test]
    fn an_import_needs_only_the_content() {
        let request: ImportPlaylistRequest =
            serde_json::from_str(r##"{"content":"#EXTM3U"}"##).unwrap();
        assert_eq!(request.name, None);
        assert_eq!(request.content, "#EXTM3U");
    }

    #[test]
    fn rules_read_as_flat_json() {
        let json = r#"{
            "match": {"all": [
                {"where": {"field": "genre", "op": "is", "value": "Jazz"}},
                {"not": {"where": {"field": "year", "op": "between", "from": 1960, "to": 1969}}},
                {"any": [
                    {"where": {"field": "library", "op": "is", "value": "7"}},
                    {"where": {"field": "last_played_at", "op": "not_in_last", "days": 90}}
                ]}
            ]},
            "sort": [{"by": "plays", "desc": true}, {"by": "random"}],
            "limit": {"duration_ms": 3600000}
        }"#;
        let rules: SmartRules = serde_json::from_str(json).unwrap();
        let expected = SmartRules {
            matches: Rule::All(vec![
                Rule::Where(Condition::Genre(TextMatch {
                    op: TextOp::Is,
                    value: "Jazz".to_owned(),
                })),
                Rule::Not(Box::new(Rule::Where(Condition::Year(
                    NumberMatch::Between {
                        from: 1960,
                        to: 1969,
                    },
                )))),
                Rule::Any(vec![
                    Rule::Where(Condition::Library(IdMatch::Is { value: Id::from(7) })),
                    Rule::Where(Condition::LastPlayedAt(DateMatch::NotInLast { days: 90 })),
                ]),
            ]),
            sort: vec![
                SortKey {
                    by: SortBy::Plays,
                    desc: true,
                },
                SortKey {
                    by: SortBy::Random,
                    desc: false,
                },
            ],
            limit: Some(SmartLimit::DurationMs(3_600_000)),
        };
        assert_eq!(rules, expected);
        let again: SmartRules =
            serde_json::from_value(serde_json::to_value(&rules).unwrap()).unwrap();
        assert_eq!(again, rules);
    }

    #[test]
    fn rules_reject_misspelled_and_mismatched_parts() {
        for json in [
            r#"{"match": {"where": {"field": "year", "op": "contains", "value": "19"}}}"#,
            r#"{"match": {"where": {"field": "year", "op": "is", "value": 1, "extra": 1}}}"#,
            r#"{"match": {"where": {"field": "rating", "op": "is", "value": 5}}}"#,
            r#"{"match": {"all": []}, "order": []}"#,
        ] {
            assert!(serde_json::from_str::<SmartRules>(json).is_err(), "{json}");
        }
    }
}
