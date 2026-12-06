use std::collections::BTreeMap;
use std::path::Path;

use sha2::{Digest as _, Sha256};

use super::tags::{TrackTags, hex};

pub const VARIOUS_ARTISTS: &str = "Various Artists";
pub const VARIOUS_ARTISTS_MBID: &str = "89ad4ac3-39f7-470e-963a-56509c546377";

#[must_use]
pub fn pid(tags: &TrackTags, relative_path: &str) -> Option<String> {
    let title = tags.album.as_deref()?;
    if let Some(id) = &tags.mb_release_id {
        return Some(format!("mb:{id}"));
    }
    let key = format!(
        "{}\u{1f}{}\u{1f}{}\u{1f}{}",
        plain(&tags.album_artists.join("\u{1e}")),
        plain(title),
        tags.release_date.as_deref().unwrap_or_default(),
        folder(relative_path),
    );
    Some(format!(
        "tag:{}",
        hex(&Sha256::digest(key.as_bytes())[..16])
    ))
}

/// Typographic quotes and dashes match their ASCII forms, so `Don’t` and `Don't` are one album.
fn plain(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '‘' | '’' | '‛' | '′' => '\'',
            '“' | '”' | '‟' | '″' | '‶' | '＂' | '〃' | 'ˮ' | '˶' | 'ʺ' | '˝' => {
                '"'
            }
            '‐' | '–' | '—' | '−' | '―' => '-',
            other => other,
        })
        .collect::<String>()
        .to_lowercase()
}

/// Disc folders (`CD1`, `Disc 2`) count as the album folder above them.
fn folder(relative_path: &str) -> String {
    let parent = Path::new(relative_path).parent().unwrap_or(Path::new(""));
    let album = match parent.file_name().and_then(|name| name.to_str()) {
        Some(name) if is_disc_folder(name) => parent.parent().unwrap_or(Path::new("")),
        _ => parent,
    };
    album.to_string_lossy().into_owned()
}

#[must_use]
pub fn is_disc_folder(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let number = ["disc", "disk", "cd"]
        .iter()
        .find_map(|prefix| name.strip_prefix(prefix))
        .map(|rest| rest.trim_start_matches([' ', '-', '_', '.']));
    number.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AlbumTrack {
    pub title: Option<String>,
    pub sort_title: Option<String>,
    pub release_date: Option<String>,
    pub is_compilation: bool,
    pub album_artists: Vec<i64>,
    pub artists: Vec<i64>,
    pub release_group_id: Option<String>,
    pub modified_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlbumArtists {
    Ids(Vec<i64>),
    Various,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumAttributes {
    pub title: Option<String>,
    pub sort_title: Option<String>,
    pub release_date: Option<String>,
    pub is_compilation: bool,
    pub artists: AlbumArtists,
    pub release_group_id: Option<String>,
}

/// Album attributes from all its present tracks, the same whatever order they were written in.
#[must_use]
pub fn aggregate(tracks: &[AlbumTrack]) -> AlbumAttributes {
    let is_compilation = most_common(tracks, |track| Some(track.is_compilation)).unwrap_or(false);
    let tagged = most_common(tracks, |track| {
        (!track.album_artists.is_empty()).then(|| track.album_artists.clone())
    });
    let artists = match tagged {
        Some(ids) => AlbumArtists::Ids(ids),
        None if is_compilation => AlbumArtists::Various,
        None => shared_artists(tracks),
    };
    AlbumAttributes {
        title: most_common(tracks, |track| track.title.clone()),
        sort_title: most_common(tracks, |track| track.sort_title.clone()),
        release_date: most_common(tracks, |track| track.release_date.clone()),
        is_compilation,
        artists,
        release_group_id: most_common(tracks, |track| track.release_group_id.clone()),
    }
}

/// Artists credited on every track, in the first track's order; guests on some tracks drop out.
fn shared_artists(tracks: &[AlbumTrack]) -> AlbumArtists {
    let credited: Vec<&Vec<i64>> = tracks
        .iter()
        .map(|track| &track.artists)
        .filter(|artists| !artists.is_empty())
        .collect();
    let Some((first, rest)) = credited.split_first() else {
        return AlbumArtists::Ids(Vec::new());
    };
    let shared: Vec<i64> = first
        .iter()
        .copied()
        .filter(|id| rest.iter().all(|other| other.contains(id)))
        .collect();
    if shared.is_empty() {
        AlbumArtists::Various
    } else {
        AlbumArtists::Ids(shared)
    }
}

/// A tie goes to the most recently edited file (usually the fix), then to the smallest value.
fn most_common<T: Ord>(
    tracks: &[AlbumTrack],
    value: impl Fn(&AlbumTrack) -> Option<T>,
) -> Option<T> {
    let mut tally: BTreeMap<T, (usize, i64)> = BTreeMap::new();
    for track in tracks {
        if let Some(value) = value(track) {
            let (count, newest) = tally.entry(value).or_insert((0, i64::MIN));
            *count += 1;
            *newest = (*newest).max(track.modified_ms);
        }
    }
    let mut best: Option<(T, (usize, i64))> = None;
    for (value, score) in tally {
        if best.as_ref().is_none_or(|(_, top)| score > *top) {
            best = Some((value, score));
        }
    }
    best.map(|(value, _)| value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(album: &str) -> TrackTags {
        TrackTags {
            album: Some(album.to_owned()),
            ..TrackTags::default()
        }
    }

    #[test]
    fn a_release_id_wins_over_everything_else() {
        let mut tagged = tags("Abbey Road");
        tagged.mb_release_id = Some("rel-1".to_owned());
        assert_eq!(pid(&tagged, "a/1.flac").as_deref(), Some("mb:rel-1"));
        assert_eq!(pid(&tagged, "b/2.flac").as_deref(), Some("mb:rel-1"));
        assert_eq!(pid(&TrackTags::default(), "a/1.flac"), None);
    }

    #[test]
    fn artists_title_date_and_folder_each_tell_albums_apart() {
        let base = tags("Weezer");
        let same = pid(&base, "weezer/1.flac");
        assert_eq!(
            same,
            pid(&tags("WEEZER"), "weezer/2.flac"),
            "title case does not matter"
        );

        let mut dated = base.clone();
        dated.release_date = Some("2001".to_owned());
        let mut credited = base.clone();
        credited.album_artists = vec!["Weezer".to_owned()];
        for different in [
            pid(&dated, "weezer/1.flac"),
            pid(&credited, "weezer/1.flac"),
            pid(&base, "other/1.flac"),
        ] {
            assert_ne!(same, different);
        }
    }

    #[test]
    fn typographic_quotes_and_dashes_do_not_split_an_album() {
        let mut curly = tags("Don’t Stop – Live");
        curly.album_artists = vec!["Guns N’ Roses".to_owned()];
        let mut straight = tags("don't stop - live");
        straight.album_artists = vec!["Guns N' Roses".to_owned()];
        assert_eq!(pid(&curly, "a/1.flac"), pid(&straight, "a/2.flac"));
        assert_ne!(
            pid(&curly, "a/1.flac"),
            pid(&tags("Dont Stop Live"), "a/1.flac")
        );
    }

    #[test]
    fn disc_folders_belong_to_their_album_folder() {
        let album = tags("Double");
        let first = pid(&album, "Artist/Double/CD1/01.flac");
        assert_eq!(first, pid(&album, "Artist/Double/Disc 2/01.flac"));
        assert_eq!(first, pid(&album, "Artist/Double/01.flac"));
        assert_ne!(first, pid(&album, "Artist/Bonus/01.flac"));
        assert!(is_disc_folder("cd 3") && is_disc_folder("Disk_12") && !is_disc_folder("cdr"));
    }

    fn track(date: Option<&str>, album_artists: &[i64], artists: &[i64]) -> AlbumTrack {
        AlbumTrack {
            title: Some("Album".to_owned()),
            release_date: date.map(str::to_owned),
            album_artists: album_artists.to_vec(),
            artists: artists.to_vec(),
            ..AlbumTrack::default()
        }
    }

    fn edited(mut track: AlbumTrack, modified_ms: i64) -> AlbumTrack {
        track.modified_ms = modified_ms;
        track
    }

    #[test]
    fn attributes_follow_the_majority_whatever_the_order() {
        let mut tracks = vec![
            track(Some("1999"), &[], &[1]),
            track(Some("2001"), &[], &[1]),
            track(Some("2001"), &[], &[1]),
            track(None, &[], &[1]),
        ];
        let first = aggregate(&tracks);
        tracks.reverse();
        assert_eq!(aggregate(&tracks), first);
        assert_eq!(first.release_date.as_deref(), Some("2001"));

        let fix = |old: i64, new: i64| {
            let typo = edited(track(None, &[], &[1]), old);
            let fixed = edited(track(None, &[], &[1]), new);
            let mut tracks = [typo, fixed];
            tracks[0].title = Some("Abbey Raod".to_owned());
            tracks[1].title = Some("Abbey Road".to_owned());
            aggregate(&tracks).title
        };
        assert_eq!(
            fix(1, 2).as_deref(),
            Some("Abbey Road"),
            "a tie goes to the newest edit"
        );
        assert_eq!(fix(2, 1).as_deref(), Some("Abbey Raod"));
        assert_eq!(
            fix(1, 1).as_deref(),
            Some("Abbey Raod"),
            "then to the smallest value"
        );
    }

    #[test]
    fn album_artists_come_from_tags_then_shared_credits_then_various() {
        let tagged = aggregate(&[track(None, &[7], &[1]), track(None, &[], &[2])]);
        assert_eq!(tagged.artists, AlbumArtists::Ids(vec![7]));

        let guests = aggregate(&[track(None, &[], &[1]), track(None, &[], &[1, 2])]);
        assert_eq!(guests.artists, AlbumArtists::Ids(vec![1]));

        let soundtrack = aggregate(&[track(None, &[], &[1]), track(None, &[], &[2])]);
        assert_eq!(soundtrack.artists, AlbumArtists::Various);

        let mut flagged = track(None, &[], &[1]);
        flagged.is_compilation = true;
        let compilation = aggregate(&[flagged.clone(), flagged.clone(), track(None, &[], &[1])]);
        assert!(compilation.is_compilation);
        assert_eq!(compilation.artists, AlbumArtists::Various);
        let stray = aggregate(&[flagged, track(None, &[], &[1]), track(None, &[], &[1])]);
        assert!(
            !stray.is_compilation,
            "one stray flag does not make a compilation"
        );

        let uncredited = aggregate(&[track(None, &[], &[])]);
        assert_eq!(uncredited.artists, AlbumArtists::Ids(Vec::new()));
    }
}
