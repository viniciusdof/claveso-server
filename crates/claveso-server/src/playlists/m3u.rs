use std::path::Path;

use claveso_protocol::limits::{MAX_M3U_BYTES, MAX_PLAYLIST_LEN};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Parsed {
    pub name: Option<String>,
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    pub path: String,
    pub duration_ms: Option<i64>,
    pub display: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OutEntry<'a> {
    pub path: &'a str,
    pub title: &'a str,
    pub artist: Option<&'a str>,
    pub duration_ms: i64,
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub(super) enum M3uError {
    #[error("the playlist file is larger than {MAX_M3U_BYTES} bytes")]
    TooLarge,

    #[error("a playlist holds at most {MAX_PLAYLIST_LEN} entries")]
    TooManyEntries,
}

#[derive(Default)]
struct Extinf {
    duration_ms: Option<i64>,
    display: Option<String>,
}

pub(super) fn parse(text: &str) -> Result<Parsed, M3uError> {
    if text.len() > MAX_M3U_BYTES {
        return Err(M3uError::TooLarge);
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut parsed = Parsed::default();
    let mut pending = Extinf::default();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            if let Some(value) = directive(line, "#PLAYLIST:") {
                let value = value.trim();
                if !value.is_empty() && parsed.name.is_none() {
                    parsed.name = Some(value.to_owned());
                }
            } else if let Some(value) = directive(line, "#EXTINF:") {
                pending = parse_extinf(value);
            }
            continue;
        }
        if parsed.entries.len() >= MAX_PLAYLIST_LEN {
            return Err(M3uError::TooManyEntries);
        }
        let meta = std::mem::take(&mut pending);
        parsed.entries.push(Entry {
            path: line.to_owned(),
            duration_ms: meta.duration_ms,
            display: meta.display,
        });
    }
    Ok(parsed)
}

fn directive<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    line.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &line[prefix.len()..])
}

fn parse_extinf(value: &str) -> Extinf {
    let (meta, display) = value
        .split_once(',')
        .map_or((value, ""), |(meta, display)| (meta, display.trim()));
    let duration_ms = meta
        .split_whitespace()
        .next()
        .and_then(|token| token.parse::<i64>().ok())
        .filter(|seconds| *seconds > 0)
        .and_then(|seconds| seconds.checked_mul(1_000));
    Extinf {
        duration_ms,
        display: (!display.is_empty()).then(|| display.to_owned()),
    }
}

pub(super) fn write(name: &str, entries: &[OutEntry<'_>]) -> String {
    let mut out = String::from("#EXTM3U\n#PLAYLIST:");
    out.push_str(&single_line(name));
    out.push('\n');
    for entry in entries {
        if entry.path.is_empty() || entry.path.chars().any(|c| matches!(c, '\r' | '\n')) {
            continue;
        }
        out.push_str("#EXTINF:");
        let seconds = if entry.duration_ms < 0 {
            -1
        } else {
            entry.duration_ms / 1_000
        };
        out.push_str(&seconds.to_string());
        out.push(',');
        if let Some(artist) = entry.artist.filter(|artist| !artist.trim().is_empty()) {
            out.push_str(&single_line(artist));
            out.push_str(" - ");
        }
        out.push_str(&single_line(entry.title));
        out.push('\n');
        out.push_str(entry.path);
        out.push('\n');
    }
    out
}

pub(super) fn single_line(value: &str) -> String {
    value
        .chars()
        .map(|c| if matches!(c, '\r' | '\n') { ' ' } else { c })
        .collect()
}

pub(crate) fn is_playlist_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("m3u") || ext.eq_ignore_ascii_case("m3u8"))
}

pub(super) fn decode(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes)
        .unwrap_or_else(|err| err.into_bytes().into_iter().map(char::from).collect())
}

pub(super) fn normalize_path(raw: &str) -> String {
    let raw = raw.trim();
    let decoded = raw
        .strip_prefix("file://")
        .map_or_else(|| raw.to_owned(), percent_decode);
    decoded.replace('\\', "/")
}

fn percent_decode(text: &str) -> String {
    if !text.contains('%') {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2]))
        {
            out.push(high * 16 + low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub(super) fn relative_from_base(base_dir: &str, entry: &str) -> Option<String> {
    let normalized = normalize_path(entry);
    if normalized.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    let base = base_dir.replace('\\', "/");
    for segment in base
        .split('/')
        .filter(|part| !part.is_empty())
        .chain(normalized.split('/'))
    {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(segment),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

pub(super) fn relative_under(root: &str, absolute: &str) -> Option<String> {
    let root = root.replace('\\', "/");
    let root = root.trim_end_matches('/');
    let absolute = absolute.replace('\\', "/");
    let rest = if root.is_empty() {
        absolute.strip_prefix('/')?
    } else {
        absolute.strip_prefix(root)?.strip_prefix('/')?
    };
    (!rest.is_empty()).then(|| rest.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_directives_extinf_and_paths() {
        let parsed = parse(
            "\u{feff}#EXTM3U\n#PLAYLIST: Road trip \n\
             #EXTINF:-1,Ann - One\nfile:///music/Ann%20One.flac\n\
             #EXTINF:125 tvg-id=\"x\",Untitled\nC:\\music\\Two.mp3\n\
             plain.flac\n#EXTINF:4,Ignored because nothing follows\n",
        )
        .unwrap();
        assert_eq!(parsed.name.as_deref(), Some("Road trip"));
        assert_eq!(parsed.entries.len(), 3);
        assert_eq!(parsed.entries[0].path, "file:///music/Ann%20One.flac");
        assert_eq!(parsed.entries[0].display.as_deref(), Some("Ann - One"));
        assert_eq!(parsed.entries[0].duration_ms, None);
        assert_eq!(parsed.entries[1].duration_ms, Some(125_000));
        assert_eq!(parsed.entries[2].duration_ms, None);
        let upper = parse("#playlist:Name\n#extinf:3,A - B\nx.flac\n").unwrap();
        assert_eq!(upper.name.as_deref(), Some("Name"));
        assert_eq!(upper.entries[0].display.as_deref(), Some("A - B"));
    }

    #[test]
    fn rejects_oversized_or_endless_lists() {
        assert_eq!(
            parse(&"a".repeat(MAX_M3U_BYTES + 1)),
            Err(M3uError::TooLarge)
        );
        let many = "x\n".repeat(MAX_PLAYLIST_LEN + 1);
        assert_eq!(parse(&many), Err(M3uError::TooManyEntries));
    }

    #[test]
    fn writes_an_extended_header_and_round_trips() {
        let written = write(
            "Mix\nName",
            &[
                OutEntry {
                    path: "/music/One.flac",
                    title: "One\nLine",
                    artist: Some("Ann"),
                    duration_ms: 125_700,
                },
                OutEntry {
                    path: "/music/Two.flac",
                    title: "Two",
                    artist: None,
                    duration_ms: -1,
                },
                OutEntry {
                    path: "/music/bad\npath.flac",
                    title: "Skipped",
                    artist: None,
                    duration_ms: 0,
                },
            ],
        );
        assert_eq!(
            written,
            "#EXTM3U\n#PLAYLIST:Mix Name\n#EXTINF:125,Ann - One Line\n/music/One.flac\n\
             #EXTINF:-1,Two\n/music/Two.flac\n"
        );
        let parsed = parse(&written).unwrap();
        assert_eq!(parsed.name.as_deref(), Some("Mix Name"));
        assert_eq!(parsed.entries.len(), 2);
        assert_eq!(parsed.entries[0].duration_ms, Some(125_000));
    }

    #[test]
    fn normalizes_paths_and_resolves_relative_entries() {
        assert_eq!(
            normalize_path("file:///music/Ann%20One.flac"),
            "/music/Ann One.flac"
        );
        assert_eq!(normalize_path("C:\\music\\Two.mp3"), "C:/music/Two.mp3");
        assert_eq!(
            relative_from_base("playlists", "../music/one.flac").as_deref(),
            Some("music/one.flac")
        );
        assert_eq!(
            relative_from_base("", "./a/./b.flac").as_deref(),
            Some("a/b.flac")
        );
        assert_eq!(relative_from_base("", "../outside.flac"), None);
        assert_eq!(relative_from_base("a", "/absolute.flac"), None);
        assert_eq!(
            relative_under("/music", "/music/a/b.flac").as_deref(),
            Some("a/b.flac")
        );
        assert_eq!(relative_under("/music", "/musical/a.flac"), None);
        assert_eq!(relative_under("/", "/a.flac").as_deref(), Some("a.flac"));
        assert!(is_playlist_path(Path::new("a/B.M3U8")));
        assert!(!is_playlist_path(Path::new("a/B.M3U.bak")));
    }
}
