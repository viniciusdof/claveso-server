use std::collections::HashSet;
use std::path::Path;
use std::str::FromStr as _;

use claveso_protocol::Role;
use lofty::config::ParseOptions;
use lofty::file::FileType;
use lofty::picture::{Picture, PictureType};
use lofty::prelude::*;
use lofty::probe::Probe;
use lofty::tag::Tag;
use lofty::tag::items::Timestamp;
use sha2::{Digest as _, Sha256};

use crate::analysis::measure::round_db;
use crate::settings::TagRules;

const AUDIO_TYPES: [(&str, &str); 15] = [
    ("aac", "audio/aac"),
    ("aif", "audio/aiff"),
    ("aiff", "audio/aiff"),
    ("ape", "audio/x-ape"),
    ("flac", "audio/flac"),
    ("m4a", "audio/mp4"),
    ("m4b", "audio/mp4"),
    ("mp3", "audio/mpeg"),
    ("mp4", "audio/mp4"),
    ("mpc", "audio/x-musepack"),
    ("ogg", "audio/ogg"),
    ("opus", "audio/ogg"),
    ("spx", "audio/ogg"),
    ("wav", "audio/wav"),
    ("wv", "audio/x-wavpack"),
];

#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts read from a file's tags"
)]
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrackTags {
    pub title: String,
    /// The single artist tag as written, before splitting.
    pub artist_tag: Option<String>,
    pub artists: Vec<String>,
    pub artist_mbids: Vec<String>,
    pub artist_sorts: Vec<String>,
    pub album: Option<String>,
    pub sort_album: Option<String>,
    pub album_artists: Vec<String>,
    pub album_artist_mbids: Vec<String>,
    pub album_artist_sorts: Vec<String>,
    pub track_number: Option<u32>,
    pub track_total: Option<u32>,
    pub disc_number: Option<u32>,
    pub disc_total: Option<u32>,
    pub disc_subtitle: Option<String>,
    pub release_date: Option<String>,
    pub is_compilation: bool,
    pub genres: Vec<String>,
    pub isrc: Option<String>,
    pub mb_recording_id: Option<String>,
    pub mb_track_id: Option<String>,
    pub mb_release_id: Option<String>,
    pub mb_release_group_id: Option<String>,
    pub format: &'static str,
    pub duration_ms: i64,
    pub bitrate_kbps: Option<u32>,
    pub sample_rate_hz: Option<u32>,
    pub bit_depth: Option<u8>,
    pub channels: Option<u8>,
    pub has_cover: bool,
    pub has_lyrics: bool,
    pub credits: Vec<TagCredit>,
    pub track_gain_db: Option<f64>,
    pub track_peak: Option<f64>,
    pub album_gain_db: Option<f64>,
    pub album_peak: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagCredit {
    pub role: Role,
    pub name: String,
    pub instrument: Option<String>,
}

const MAX_TAG_VALUES: usize = 64;
const MAX_TAG_CHARS: usize = 512;
const MAX_SPLIT_CHARS: usize = 16 * 1024;

const ROLE_KEYS: [(Role, ItemKey); 12] = [
    (Role::Composer, ItemKey::Composer),
    (Role::Composer, ItemKey::Writer),
    (Role::Lyricist, ItemKey::Lyricist),
    (Role::Conductor, ItemKey::Conductor),
    (Role::Arranger, ItemKey::Arranger),
    (Role::Producer, ItemKey::Producer),
    (Role::Engineer, ItemKey::Engineer),
    (Role::Mixer, ItemKey::MixEngineer),
    (Role::DjMixer, ItemKey::MixDj),
    (Role::Remixer, ItemKey::Remixer),
    (Role::Director, ItemKey::Director),
    (Role::Performer, ItemKey::Performer),
];

#[must_use]
pub fn fingerprint(rules: &TagRules) -> String {
    hex(&Sha256::digest(format!("{rules:?}").as_bytes())[..16])
}

impl TrackTags {
    /// Survives renames and moves, so a moved file keeps its track id.
    #[must_use]
    pub fn pid(&self) -> String {
        if let Some(id) = &self.mb_track_id {
            return format!("mbt:{id}");
        }
        // Duration keeps same-named untagged files (`Track 01.mp3`) from sharing a pid.
        let key = format!(
            "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
            self.album.as_deref().unwrap_or_default().to_lowercase(),
            self.album_artists.join("\u{1e}").to_lowercase(),
            self.disc_number.unwrap_or(0),
            self.track_number.unwrap_or(0),
            self.title.to_lowercase(),
            self.duration_ms,
        );
        let digest = Sha256::digest(key.as_bytes());
        format!("tag:{}", hex(&digest[..16]))
    }
}

#[must_use]
pub fn audio_content_type(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    AUDIO_TYPES
        .iter()
        .find(|(known, _)| *known == ext)
        .map(|(_, content_type)| *content_type)
}

#[must_use]
pub fn is_audio(path: &Path) -> bool {
    audio_content_type(path).is_some()
}

pub fn read(path: &Path, rules: &TagRules) -> Result<TrackTags, lofty::error::FileParseError> {
    let file = lofty::read_from_path(path)?;
    let stem = path
        .file_stem()
        .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
    let mut tags = from_tag(
        file.primary_tag().or_else(|| file.first_tag()),
        &stem,
        rules,
    );

    let properties = file.properties();
    tags.format = format_name(file.file_type());
    tags.duration_ms = i64::try_from(properties.duration().as_millis()).unwrap_or(i64::MAX);
    tags.bitrate_kbps = properties.audio_bitrate().or(properties.overall_bitrate());
    tags.sample_rate_hz = properties.sample_rate();
    tags.bit_depth = properties.bit_depth();
    tags.channels = properties.channels();
    tags.has_cover = file.tags().iter().any(|tag| !tag.pictures().is_empty());
    read_gains(&mut tags, file.tags());
    tags.has_lyrics = lyrics_of(file.tags())
        .and_then(crate::lyrics::parse)
        .is_some();
    Ok(tags)
}

pub fn embedded_lyrics(path: &Path) -> Result<Option<String>, lofty::error::FileParseError> {
    let options = ParseOptions::new()
        .read_cover_art(false)
        .read_properties(false);
    let file = Probe::open(path)?.options(options).read()?;
    Ok(lyrics_of(file.tags()).map(ToOwned::to_owned))
}

fn lyrics_of(tags: &[Tag]) -> Option<&str> {
    tags.iter()
        .flat_map(|tag| {
            [ItemKey::Lyrics, ItemKey::UnsyncLyrics]
                .into_iter()
                .flat_map(move |key| tag.get_strings(key))
        })
        .find(|text| !text.trim().is_empty())
}

pub fn embedded_cover(path: &Path) -> Result<Option<Vec<u8>>, lofty::error::FileParseError> {
    let file = lofty::read_from_path(path)?;
    let pictures: Vec<&Picture> = file.tags().iter().flat_map(Tag::pictures).collect();
    Ok(pictures
        .iter()
        .find(|picture| picture.pic_type() == PictureType::CoverFront)
        .or_else(|| pictures.first())
        .map(|picture| picture.data().to_vec()))
}

#[must_use]
pub fn cover_rank(path: &Path) -> Option<usize> {
    const NAMES: [&str; 4] = ["cover", "folder", "front", "album"];
    const EXTENSIONS: [&str; 4] = ["jpg", "jpeg", "png", "webp"];
    let stem = path.file_stem()?.to_str()?.to_ascii_lowercase();
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    let name = NAMES.iter().position(|name| *name == stem)?;
    let extension = EXTENSIONS.iter().position(|ext| *ext == extension)?;
    Some(name * EXTENSIONS.len() + extension)
}

fn from_tag(tag: Option<&Tag>, file_stem: &str, rules: &TagRules) -> TrackTags {
    let Some(tag) = tag else {
        return TrackTags {
            title: file_stem.to_owned(),
            ..TrackTags::default()
        };
    };
    let text = |key: ItemKey| {
        tag.get_string(key)
            .map(|value| clip(value.trim(), MAX_TAG_CHARS))
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    };

    let split = |key: ItemKey, separators: &[String]| {
        split_values(tag.get_strings(key), separators, &rules.split_exceptions)
    };
    let artists_of = |multi: ItemKey, single: ItemKey| {
        let multi = split(multi, &[]);
        if multi.is_empty() {
            split(single, &rules.artist_separators)
        } else {
            multi
        }
    };
    let ids = |key: ItemKey| split(key, &[";".to_owned()]);

    let artists = artists_of(ItemKey::TrackArtists, ItemKey::TrackArtist);
    let artist_tag = if tag.get_strings(ItemKey::TrackArtists).next().is_none() {
        let mut single = tag.get_strings(ItemKey::TrackArtist);
        match (single.next(), single.next()) {
            (Some(value), None) if !value.trim().is_empty() => {
                Some(clip(value.trim(), MAX_TAG_CHARS).to_owned())
            }
            _ => None,
        }
    } else {
        None
    };
    let is_compilation = text(ItemKey::FlagCompilation).is_some_and(|flag| flag == "1");
    let artist_mbids = ids(ItemKey::MusicBrainzArtistId);
    let album_artists = artists_of(ItemKey::AlbumArtists, ItemKey::AlbumArtist);
    let album_artist_mbids = ids(ItemKey::MusicBrainzReleaseArtistId);
    let release_date = [
        ItemKey::ReleaseDate,
        ItemKey::RecordingDate,
        ItemKey::Year,
        ItemKey::OriginalReleaseDate,
    ]
    .into_iter()
    .find_map(|key| text(key).as_deref().and_then(release_date));

    TrackTags {
        title: tag
            .title()
            .map(|title| clip(title.trim(), MAX_TAG_CHARS).to_owned())
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| file_stem.to_owned()),
        artist_tag,
        artists,
        artist_mbids,
        artist_sorts: split(ItemKey::TrackArtistSortOrder, &[]),
        album: tag
            .album()
            .map(|album| clip(album.trim(), MAX_TAG_CHARS).to_owned())
            .filter(|album| !album.is_empty()),
        sort_album: text(ItemKey::AlbumTitleSortOrder),
        album_artists,
        album_artist_mbids,
        album_artist_sorts: split(ItemKey::AlbumArtistSortOrder, &[]),
        track_number: tag.track(),
        track_total: tag.track_total().filter(|total| *total > 0),
        disc_number: tag.disk(),
        disc_total: tag.disk_total().filter(|total| *total > 0),
        disc_subtitle: text(ItemKey::SetSubtitle),
        release_date,
        is_compilation,
        genres: split_values(
            tag.get_strings(ItemKey::Genre),
            &rules.genre_separators,
            &[],
        ),
        credits: credits(tag, rules),
        isrc: text(ItemKey::Isrc),
        mb_recording_id: text(ItemKey::MusicBrainzRecordingId),
        mb_track_id: text(ItemKey::MusicBrainzTrackId),
        mb_release_id: text(ItemKey::MusicBrainzReleaseId),
        mb_release_group_id: text(ItemKey::MusicBrainzReleaseGroupId),
        ..TrackTags::default()
    }
}

const MAX_TAG_GAIN_DB: f64 = 64.0;
const MAX_TAG_PEAK: f64 = 16.0;

/// mp3gain writes `ReplayGain` to an `APEv2` tag beside the `ID3v2` one, so every tag is searched.
fn read_gains(tags: &mut TrackTags, found: &[Tag]) {
    let first = |key: ItemKey, parse: fn(&str) -> Option<f64>| {
        found
            .iter()
            .flat_map(|tag| tag.get_strings(key))
            .find_map(|value| parse(clip(value, MAX_TAG_CHARS)))
    };
    tags.track_gain_db = first(ItemKey::ReplayGainTrackGain, replay_gain_db)
        .or_else(|| first(ItemKey::R128TrackGain, r128_db));
    tags.track_peak = first(ItemKey::ReplayGainTrackPeak, peak);
    tags.album_gain_db = first(ItemKey::ReplayGainAlbumGain, replay_gain_db)
        .or_else(|| first(ItemKey::R128AlbumGain, r128_db));
    tags.album_peak = first(ItemKey::ReplayGainAlbumPeak, peak);
}

fn replay_gain_db(raw: &str) -> Option<f64> {
    let lower = raw.trim().to_ascii_lowercase();
    let db: f64 = lower
        .strip_suffix("db")
        .unwrap_or(&lower)
        .trim()
        .parse()
        .ok()?;
    (db.abs() <= MAX_TAG_GAIN_DB).then(|| round_db(db))
}

/// Q7.8 fixed point relative to -23 LUFS (RFC 7845), moved to the -18 LUFS `ReplayGain` reference.
fn r128_db(raw: &str) -> Option<f64> {
    let q78: i16 = raw.trim().parse().ok()?;
    Some(round_db(f64::from(q78) / 256.0 + 5.0))
}

fn peak(raw: &str) -> Option<f64> {
    let peak: f64 = raw.trim().parse().ok()?;
    (0.0..=MAX_TAG_PEAK).contains(&peak).then_some(peak)
}

fn credits(tag: &Tag, rules: &TagRules) -> Vec<TagCredit> {
    let mut credits: Vec<TagCredit> = Vec::new();
    for (role, key) in ROLE_KEYS {
        let names = split_values(
            tag.get_strings(key),
            &rules.role_separators,
            &rules.split_exceptions,
        );
        for value in names {
            let (name, instrument) = match role {
                Role::Performer => performer(&value),
                _ => (value.as_str(), None),
            };
            let credit = TagCredit {
                role,
                name: name.to_owned(),
                instrument: instrument.map(ToOwned::to_owned),
            };
            let duplicate = credits.iter().any(|seen| {
                seen.role == credit.role
                    && seen.instrument == credit.instrument
                    && seen.name.eq_ignore_ascii_case(&credit.name)
            });
            if !duplicate {
                credits.push(credit);
            }
        }
    }
    credits
}

fn performer(value: &str) -> (&str, Option<&str>) {
    value
        .strip_suffix(')')
        .and_then(|rest| rest.rsplit_once(" ("))
        .map_or((value, None), |(name, instrument)| {
            (name.trim(), Some(instrument.trim()))
        })
}

fn split_values<'a>(
    values: impl Iterator<Item = &'a str>,
    separators: &[String],
    exceptions: &[String],
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for value in
        values.flat_map(|value| split_value(clip(value, MAX_SPLIT_CHARS), separators, exceptions))
    {
        if found.len() == MAX_TAG_VALUES {
            break;
        }
        let value = clip(&value, MAX_TAG_CHARS).trim_end();
        if seen.insert(value.to_ascii_lowercase()) {
            found.push(value.to_owned());
        }
    }
    found
}

fn clip(value: &str, max_chars: usize) -> &str {
    value
        .char_indices()
        .nth(max_chars)
        .map_or(value, |(at, _)| &value[..at])
}

/// Spaces around a separator never matter; one with letters only cuts whole words ("Defeated" stays).
fn split_value(value: &str, separators: &[String], exceptions: &[String]) -> Vec<String> {
    let lower = value.to_ascii_lowercase();
    let protected: Vec<std::ops::Range<usize>> = exceptions
        .iter()
        .map(|exception| exception.trim().to_ascii_lowercase())
        .filter(|exception| !exception.is_empty())
        .flat_map(|exception| {
            lower
                .match_indices(&exception)
                .map(|(start, matched)| start..start + matched.len())
                .filter(|range| standalone(value, range.clone()))
                .collect::<Vec<_>>()
        })
        .collect();
    let mut separators: Vec<String> = separators
        .iter()
        .map(|separator| separator.trim().to_ascii_lowercase())
        .filter(|separator| !separator.is_empty())
        .collect();
    separators.sort_by_key(|separator| std::cmp::Reverse(separator.len()));

    let mut parts = Vec::new();
    let mut start = 0;
    let mut chars = lower.char_indices();
    while let Some((at, _)) = chars.next() {
        let separator = separators.iter().find(|separator| {
            let range = at..at + separator.len();
            lower[at..].starts_with(separator.as_str())
                && standalone(value, range.clone())
                && !protected
                    .iter()
                    .any(|kept| kept.start < range.end && range.start < kept.end)
        });
        if let Some(separator) = separator {
            parts.push(&value[start..at]);
            start = at + separator.len();
            while chars.clone().next().is_some_and(|(next, _)| next < start) {
                chars.next();
            }
        }
    }
    parts.push(&value[start..]);
    parts
        .into_iter()
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// A match may not continue a word: an edge that is a letter or digit needs a non-word neighbour.
fn standalone(value: &str, range: std::ops::Range<usize>) -> bool {
    let wordy = |c: char| c.is_alphanumeric();
    let matched = &value[range.clone()];
    let starts_word = matched.chars().next().is_some_and(wordy);
    let ends_word = matched.chars().next_back().is_some_and(wordy);
    let joins_before = starts_word && value[..range.start].chars().next_back().is_some_and(wordy);
    let joins_after = ends_word && value[range.end..].chars().next().is_some_and(wordy);
    !(joins_before || joins_after)
}

/// Keeps the tag's precision: `2024`, `2024-05` or `2024-05-03`.
fn release_date(raw: &str) -> Option<String> {
    let date = Timestamp::from_str(raw.trim()).ok()?;
    if !(1..=9999).contains(&date.year) {
        return None;
    }
    Some(match (date.month, date.day) {
        (Some(month), Some(day)) if (1..=12).contains(&month) && (1..=31).contains(&day) => {
            format!("{:04}-{month:02}-{day:02}", date.year)
        }
        (Some(month), _) if (1..=12).contains(&month) => format!("{:04}-{month:02}", date.year),
        _ => format!("{:04}", date.year),
    })
}

fn format_name(file_type: FileType) -> &'static str {
    match file_type {
        FileType::Aac => "aac",
        FileType::Aiff => "aiff",
        FileType::Ape => "ape",
        FileType::Flac => "flac",
        FileType::Mpeg => "mp3",
        FileType::Mp4 => "mp4",
        FileType::Mpc => "mpc",
        FileType::Opus => "opus",
        FileType::Vorbis => "vorbis",
        FileType::Speex => "speex",
        FileType::Wav => "wav",
        FileType::WavPack => "wavpack",
        _ => "unknown",
    }
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

#[cfg(test)]
mod tests {
    use lofty::tag::TagType;

    use super::*;

    #[test]
    fn ranks_folder_cover_names_and_ignores_others() {
        let rank = |name: &str| cover_rank(Path::new(name));
        assert!(rank("cover.jpg") < rank("Folder.PNG"));
        assert!(rank("folder.png") < rank("front.jpg"));
        assert!(rank("cover.jpg") < rank("cover.webp"));
        assert_eq!(rank("back.jpg"), None);
        assert_eq!(rank("cover.gif"), None);
        assert_eq!(rank("cover"), None);
    }

    fn tag(items: &[(ItemKey, &str)]) -> Tag {
        let mut tag = Tag::new(TagType::VorbisComments);
        for (key, value) in items {
            tag.push(lofty::tag::TagItem::new(
                *key,
                lofty::tag::ItemValue::Text((*value).to_owned()),
            ));
        }
        tag
    }

    #[test]
    fn hostile_tags_are_bounded_in_count_size_and_time() {
        let many = (0..200_000)
            .map(|index| format!("name {index}"))
            .collect::<Vec<_>>()
            .join("; ");
        let long = "x".repeat(4 * 1024 * 1024);
        let tag = tag(&[
            (ItemKey::TrackTitle, &long),
            (ItemKey::AlbumTitle, &long),
            (ItemKey::TrackArtist, &many),
            (ItemKey::AlbumArtist, &many),
            (ItemKey::Genre, &many),
            (ItemKey::Composer, &many),
            (ItemKey::Performer, &many),
            (ItemKey::MusicBrainzArtistId, &many),
            (ItemKey::Isrc, &long),
        ]);
        let tags = from_tag(Some(&tag), "stem", &TagRules::default());

        for values in [
            &tags.artists,
            &tags.album_artists,
            &tags.genres,
            &tags.artist_mbids,
        ] {
            assert_eq!(values.len(), MAX_TAG_VALUES);
        }
        assert!(tags.credits.len() <= MAX_TAG_VALUES * ROLE_KEYS.len());
        let texts = [
            &tags.title,
            tags.album.as_ref().unwrap(),
            tags.isrc.as_ref().unwrap(),
        ];
        for text in texts.into_iter().chain(&tags.artists).chain(&tags.genres) {
            assert!(text.chars().count() <= MAX_TAG_CHARS, "{}", text.len());
        }
        assert_eq!(tags.artists[0], "name 0");
    }

    #[test]
    fn a_long_tag_is_cut_on_a_character_boundary() {
        let value = "é".repeat(MAX_TAG_CHARS + 10);
        let tag = tag(&[(ItemKey::TrackTitle, &value)]);
        let title = from_tag(Some(&tag), "stem", &TagRules::default()).title;
        assert_eq!(title.chars().count(), MAX_TAG_CHARS);
        assert!(title.chars().all(|c| c == 'é'));
    }

    #[test]
    fn release_dates_keep_only_known_precision() {
        assert_eq!(release_date("2024").as_deref(), Some("2024"));
        assert_eq!(release_date("2024-05").as_deref(), Some("2024-05"));
        assert_eq!(release_date("2024-05-03").as_deref(), Some("2024-05-03"));
        assert_eq!(
            release_date("2024-05-03T10:00:00").as_deref(),
            Some("2024-05-03")
        );
        assert_eq!(release_date(" 1999 ").as_deref(), Some("1999"));
        assert_eq!(release_date("unknown"), None);
        assert_eq!(release_date(""), None);
    }

    #[test]
    fn maps_multi_value_artists_genres_and_ids() {
        let tag = tag(&[
            (ItemKey::TrackTitle, " Song "),
            (ItemKey::TrackArtist, "Alice"),
            (ItemKey::TrackArtist, "Bob; alice"),
            (ItemKey::AlbumTitle, "Album"),
            (ItemKey::Genre, "Rock;Jazz"),
            (ItemKey::TrackNumber, "3"),
            (ItemKey::DiscNumber, "2"),
            (ItemKey::RecordingDate, "2001-09-11"),
            (ItemKey::Isrc, "USRC17607839"),
            (ItemKey::MusicBrainzTrackId, "mb-track"),
            (ItemKey::FlagCompilation, "1"),
        ]);
        let tags = from_tag(Some(&tag), "file", &TagRules::default());

        assert_eq!(tags.title, "Song");
        assert_eq!(
            tags.artists,
            ["Alice", "Bob"],
            "deduplicated case-insensitively"
        );
        assert!(
            tags.album_artists.is_empty(),
            "album artists come only from album artist tags"
        );
        assert_eq!(tags.genres, ["Rock", "Jazz"]);
        assert_eq!((tags.track_number, tags.disc_number), (Some(3), Some(2)));
        assert_eq!(tags.release_date.as_deref(), Some("2001-09-11"));
        assert_eq!(tags.isrc.as_deref(), Some("USRC17607839"));
        assert!(tags.is_compilation);
        assert_eq!(tags.pid(), "mbt:mb-track");
    }

    #[test]
    fn splitting_matches_the_shared_cases() {
        #[derive(serde::Deserialize)]
        struct Case {
            name: String,
            value: String,
            separators: Vec<String>,
            exceptions: Vec<String>,
            expected: Vec<String>,
        }

        let cases: Vec<Case> =
            serde_json::from_str(include_str!("../../testdata/split_cases.json")).unwrap();
        assert!(!cases.is_empty());
        for case in cases {
            assert_eq!(
                split_values(
                    std::iter::once(case.value.as_str()),
                    &case.separators,
                    &case.exceptions,
                ),
                case.expected,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn single_artist_tags_are_split_but_multi_valued_ones_are_not() {
        let rules = TagRules::default();
        let single = tag(&[(ItemKey::TrackArtist, "Alice feat. Bob")]);
        assert_eq!(
            from_tag(Some(&single), "f", &rules).artists,
            ["Alice", "Bob"]
        );
        let multi = tag(&[
            (ItemKey::TrackArtists, "Alice feat. Bob"),
            (ItemKey::TrackArtist, "ignored"),
        ]);
        assert_eq!(
            from_tag(Some(&multi), "f", &rules).artists,
            ["Alice feat. Bob"]
        );

        let none = TagRules {
            artist_separators: Vec::new(),
            ..rules
        };
        assert_eq!(
            from_tag(Some(&single), "f", &none).artists,
            ["Alice feat. Bob"]
        );
    }

    #[test]
    fn maps_participant_roles_and_performer_instruments() {
        let tags = from_tag(
            Some(&tag(&[
                (ItemKey::Composer, "Bach/Vivaldi"),
                (ItemKey::Writer, "bach"),
                (ItemKey::Producer, "Rick"),
                (ItemKey::Performer, "Yo-Yo Ma (cello)"),
                (ItemKey::Performer, "Choir"),
                (ItemKey::Genre, "Baroque, Classical"),
            ])),
            "f",
            &TagRules::default(),
        );
        let credits: Vec<_> = tags
            .credits
            .iter()
            .map(|c| (c.role, c.name.as_str(), c.instrument.as_deref()))
            .collect();
        assert_eq!(
            credits,
            [
                (Role::Composer, "Bach", None),
                (Role::Composer, "Vivaldi", None),
                (Role::Producer, "Rick", None),
                (Role::Performer, "Yo-Yo Ma", Some("cello")),
                (Role::Performer, "Choir", None),
            ],
            "writer duplicates of a composer are dropped"
        );
        assert_eq!(tags.genres, ["Baroque", "Classical"]);
    }

    #[test]
    fn never_split_names_apply_to_people_not_genres() {
        let rules = TagRules {
            split_exceptions: vec!["AC/DC".to_owned()],
            ..TagRules::default()
        };
        let tags = from_tag(
            Some(&tag(&[
                (ItemKey::Composer, "AC/DC/Angus Young"),
                (ItemKey::Genre, "AC/DC"),
            ])),
            "f",
            &rules,
        );
        let composers: Vec<_> = tags.credits.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(composers, ["AC/DC", "Angus Young"]);
        assert_eq!(tags.genres, ["AC", "DC"]);
    }

    #[test]
    fn fingerprint_changes_with_the_rules() {
        let rules = TagRules::default();
        let other = TagRules {
            genre_separators: Vec::new(),
            ..rules.clone()
        };
        assert_eq!(fingerprint(&rules), fingerprint(&rules.clone()));
        assert_ne!(fingerprint(&rules), fingerprint(&other));
    }

    #[test]
    fn untagged_files_use_the_file_name() {
        let tags = from_tag(None, "01 - Intro", &TagRules::default());
        assert_eq!(tags.title, "01 - Intro");
        assert!(tags.artists.is_empty() && tags.album.is_none());
    }

    #[test]
    fn pid_ignores_case_and_path_but_not_track_identity() {
        let base = TrackTags {
            title: "Song".to_owned(),
            album: Some("Album".to_owned()),
            album_artists: vec!["Alice".to_owned()],
            track_number: Some(1),
            ..TrackTags::default()
        };
        let shouting = TrackTags {
            title: "SONG".to_owned(),
            ..base.clone()
        };
        let other = TrackTags {
            track_number: Some(2),
            ..base.clone()
        };
        let longer = TrackTags {
            duration_ms: 180_000,
            ..base.clone()
        };
        assert!(base.pid().starts_with("tag:"));
        assert_eq!(base.pid(), shouting.pid());
        assert_ne!(base.pid(), other.pid());
        assert_ne!(base.pid(), longer.pid(), "same name, different recording");
    }

    #[test]
    fn embedded_lyrics_are_found_in_vorbis_comments_and_id3() {
        let dir = crate::testing::TempDir::new();
        let root = Path::new(dir.path());
        for (file, key) in [
            ("a.flac", ItemKey::Lyrics),
            ("b.mp3", ItemKey::UnsyncLyrics),
        ] {
            let source = format!("silence.{}", &file[2..]);
            crate::testing::put(root, file, &source, &[(key, "[00:01.00]Hi")]);
            let path = root.join(file);
            assert!(
                read(&path, &TagRules::default()).unwrap().has_lyrics,
                "{file}"
            );
            assert_eq!(
                embedded_lyrics(&path).unwrap().as_deref(),
                Some("[00:01.00]Hi")
            );
        }
        let bare = root.join("bare.flac");
        crate::testing::put(root, "bare.flac", "silence.flac", &[]);
        assert_eq!(embedded_lyrics(&bare).unwrap(), None);
        let headers = [(ItemKey::Lyrics, "[ar:X]\n[ti:Y]")];
        crate::testing::put(root, "headers.flac", "silence.flac", &headers);
        let tags = read(&root.join("headers.flac"), &TagRules::default()).unwrap();
        assert!(!tags.has_lyrics, "LRC headers alone are not lyrics");
    }

    #[test]
    fn gain_tags_parse_or_are_dropped() {
        for (raw, expected) in [
            ("-6.50 dB", Some(-6.5)),
            ("+3.2 DB", Some(3.2)),
            ("-6.504", Some(-6.5)),
            ("2.1", Some(2.1)),
            ("-64.5 dB", None),
            ("NaN dB", None),
            ("inf", None),
            ("loud", None),
        ] {
            assert_eq!(replay_gain_db(raw), expected, "{raw}");
        }
        for (raw, expected) in [
            ("0", Some(5.0)),
            ("-1280", Some(0.0)),
            ("-2560", Some(-5.0)),
            ("99999", None),
            ("1.5", None),
        ] {
            assert_eq!(r128_db(raw), expected, "{raw}");
        }
        for (raw, expected) in [
            ("0.988", Some(0.988)),
            ("1.2", Some(1.2)),
            ("-0.1", None),
            ("1e9", None),
            ("NaN", None),
        ] {
            assert_eq!(peak(raw), expected, "{raw}");
        }
    }

    #[test]
    fn gains_are_read_from_replay_gain_and_r128_tags() {
        let dir = crate::testing::TempDir::new();
        let root = Path::new(dir.path());
        let replay_gain = [
            (ItemKey::ReplayGainTrackGain, "-6.50 dB"),
            (ItemKey::ReplayGainTrackPeak, "0.988"),
            (ItemKey::ReplayGainAlbumGain, "-7.25 dB"),
            (ItemKey::ReplayGainAlbumPeak, "1.000"),
            (ItemKey::R128TrackGain, "0"),
        ];
        for file in ["rg.flac", "rg.mp3"] {
            let source = format!("silence.{}", &file[3..]);
            crate::testing::put(root, file, &source, &replay_gain);
            let tags = read(&root.join(file), &TagRules::default()).unwrap();
            assert_eq!(
                (
                    tags.track_gain_db,
                    tags.track_peak,
                    tags.album_gain_db,
                    tags.album_peak
                ),
                (Some(-6.5), Some(0.988), Some(-7.25), Some(1.0)),
                "{file}: ReplayGain wins over R128"
            );
        }
        let r128 = [
            (ItemKey::R128TrackGain, "-1280"),
            (ItemKey::R128AlbumGain, "256"),
        ];
        crate::testing::put(root, "r128.flac", "silence.flac", &r128);
        let tags = read(&root.join("r128.flac"), &TagRules::default()).unwrap();
        assert_eq!(
            (
                tags.track_gain_db,
                tags.track_peak,
                tags.album_gain_db,
                tags.album_peak
            ),
            (Some(0.0), None, Some(6.0), None)
        );

        let mp3gain = root.join("mp3gain.mp3");
        crate::testing::put(
            root,
            "mp3gain.mp3",
            "silence.mp3",
            &[(ItemKey::TrackTitle, "Id3")],
        );
        let mut file = lofty::read_from_path(&mp3gain).unwrap();
        let mut ape = Tag::new(TagType::Ape);
        ape.insert_text(ItemKey::ReplayGainTrackGain, "-4.00 dB".to_owned());
        ape.insert_text(ItemKey::ReplayGainTrackPeak, "0.5".to_owned());
        file.insert_tag(ape);
        file.save_to_path(&mp3gain, lofty::config::WriteOptions::default())
            .unwrap();
        let tags = read(&mp3gain, &TagRules::default()).unwrap();
        assert_eq!(
            (tags.title.as_str(), tags.track_gain_db, tags.track_peak),
            ("Id3", Some(-4.0), Some(0.5)),
            "ID3v2 stays primary, APEv2 supplies the gain"
        );
    }

    #[test]
    fn disc_subtitles_and_totals_are_read() {
        let dir = crate::testing::TempDir::new();
        let root = Path::new(dir.path());
        let items = [
            (ItemKey::TrackNumber, "3"),
            (ItemKey::TrackTotal, "12"),
            (ItemKey::DiscNumber, "2"),
            (ItemKey::DiscTotal, "3"),
            (ItemKey::SetSubtitle, "Live at Leeds"),
        ];
        for file in ["a.flac", "a.mp3"] {
            let source = format!("silence.{}", &file[2..]);
            crate::testing::put(root, file, &source, &items);
            let tags = read(&root.join(file), &TagRules::default()).unwrap();
            assert_eq!(
                (
                    tags.track_number,
                    tags.track_total,
                    tags.disc_number,
                    tags.disc_total,
                    tags.disc_subtitle.as_deref()
                ),
                (Some(3), Some(12), Some(2), Some(3), Some("Live at Leeds")),
                "{file}"
            );
        }
        let zero = [(ItemKey::TrackTotal, "0"), (ItemKey::DiscTotal, "0")];
        crate::testing::put(root, "zero.flac", "silence.flac", &zero);
        let tags = read(&root.join("zero.flac"), &TagRules::default()).unwrap();
        assert_eq!((tags.track_total, tags.disc_total), (None, None));
    }

    #[test]
    fn reads_real_files() {
        for (file, format) in [("silence.flac", "flac"), ("silence.mp3", "mp3")] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("testdata")
                .join(file);
            let tags = read(&path, &TagRules::default()).unwrap();
            assert_eq!(tags.format, format);
            assert_eq!(tags.title, "silence");
            // Short MP3s get a bitrate-based estimate, so allow slack.
            assert!(
                (200..=600).contains(&tags.duration_ms),
                "{}",
                tags.duration_ms
            );
        }
        assert!(is_audio(Path::new("a/B.FLAC")) && !is_audio(Path::new("cover.jpg")));
        assert_eq!(audio_content_type(Path::new("a/b.M4A")), Some("audio/mp4"));
        assert_eq!(audio_content_type(Path::new("a/b")), None);
    }
}
