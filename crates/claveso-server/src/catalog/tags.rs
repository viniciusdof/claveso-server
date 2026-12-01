use std::path::Path;
use std::str::FromStr as _;

use lofty::file::FileType;
use lofty::picture::{Picture, PictureType};
use lofty::prelude::*;
use lofty::tag::Tag;
use lofty::tag::items::Timestamp;
use sha2::{Digest as _, Sha256};

pub const AUDIO_EXTENSIONS: [&str; 15] = [
    "aac", "aif", "aiff", "ape", "flac", "m4a", "m4b", "mp3", "mp4", "mpc", "ogg", "opus", "spx",
    "wav", "wv",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackTags {
    pub title: String,
    pub sort_title: Option<String>,
    pub artists: Vec<String>,
    pub artist_mbids: Vec<String>,
    pub album: Option<String>,
    pub sort_album: Option<String>,
    pub album_artists: Vec<String>,
    pub album_artist_mbids: Vec<String>,
    pub track_number: Option<u32>,
    pub disc_number: Option<u32>,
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
pub fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| AUDIO_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

pub fn read(path: &Path) -> Result<TrackTags, lofty::error::FileParseError> {
    let file = lofty::read_from_path(path)?;
    let stem = path
        .file_stem()
        .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
    let mut tags = from_tag(file.primary_tag().or_else(|| file.first_tag()), &stem);

    let properties = file.properties();
    tags.format = format_name(file.file_type());
    tags.duration_ms = i64::try_from(properties.duration().as_millis()).unwrap_or(i64::MAX);
    tags.bitrate_kbps = properties.audio_bitrate().or(properties.overall_bitrate());
    tags.sample_rate_hz = properties.sample_rate();
    tags.bit_depth = properties.bit_depth();
    tags.channels = properties.channels();
    tags.has_cover = file.tags().iter().any(|tag| !tag.pictures().is_empty());
    Ok(tags)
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

fn from_tag(tag: Option<&Tag>, file_stem: &str) -> TrackTags {
    let Some(tag) = tag else {
        return TrackTags {
            title: file_stem.to_owned(),
            ..TrackTags::default()
        };
    };
    let text = |key: ItemKey| {
        tag.get_string(key)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    };

    let mut artists = values(tag, ItemKey::TrackArtists);
    if artists.is_empty() {
        artists = values(tag, ItemKey::TrackArtist);
    }
    let mut album_artists = values(tag, ItemKey::AlbumArtist);
    if album_artists.is_empty() {
        album_artists.clone_from(&artists);
    }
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
            .map(|title| title.trim().to_owned())
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| file_stem.to_owned()),
        sort_title: text(ItemKey::TrackTitleSortOrder),
        artists,
        artist_mbids: values(tag, ItemKey::MusicBrainzArtistId),
        album: tag
            .album()
            .map(|album| album.trim().to_owned())
            .filter(|album| !album.is_empty()),
        sort_album: text(ItemKey::AlbumTitleSortOrder),
        album_artists,
        album_artist_mbids: values(tag, ItemKey::MusicBrainzReleaseArtistId),
        track_number: tag.track(),
        disc_number: tag.disk(),
        release_date,
        is_compilation: text(ItemKey::FlagCompilation).is_some_and(|flag| flag == "1"),
        genres: values(tag, ItemKey::Genre),
        isrc: text(ItemKey::Isrc),
        mb_recording_id: text(ItemKey::MusicBrainzRecordingId),
        mb_track_id: text(ItemKey::MusicBrainzTrackId),
        mb_release_id: text(ItemKey::MusicBrainzReleaseId),
        mb_release_group_id: text(ItemKey::MusicBrainzReleaseGroupId),
        ..TrackTags::default()
    }
}

/// All values of a multi-value item, also splitting `;`-joined single values.
fn values(tag: &Tag, key: ItemKey) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for value in tag.get_strings(key).flat_map(|value| value.split(';')) {
        let value = value.trim();
        if !value.is_empty() && !found.iter().any(|seen| seen.eq_ignore_ascii_case(value)) {
            found.push(value.to_owned());
        }
    }
    found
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
        let tags = from_tag(Some(&tag), "file");

        assert_eq!(tags.title, "Song");
        assert_eq!(
            tags.artists,
            ["Alice", "Bob"],
            "deduplicated case-insensitively"
        );
        assert_eq!(
            tags.album_artists, tags.artists,
            "fall back to track artists"
        );
        assert_eq!(tags.genres, ["Rock", "Jazz"]);
        assert_eq!((tags.track_number, tags.disc_number), (Some(3), Some(2)));
        assert_eq!(tags.release_date.as_deref(), Some("2001-09-11"));
        assert_eq!(tags.isrc.as_deref(), Some("USRC17607839"));
        assert!(tags.is_compilation);
        assert_eq!(tags.pid(), "mbt:mb-track");
    }

    #[test]
    fn untagged_files_use_the_file_name() {
        let tags = from_tag(None, "01 - Intro");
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
    fn reads_real_files() {
        for (file, format) in [("silence.flac", "flac"), ("silence.mp3", "mp3")] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("testdata")
                .join(file);
            let tags = read(&path).unwrap();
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
    }
}
