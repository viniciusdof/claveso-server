use claveso_protocol::{LyricsText, SyncedLine};

const ID_TAGS: [&str; 11] = [
    "ar", "al", "ti", "au", "by", "re", "ve", "tool", "length", "offset", "#",
];

/// Timed lines make the lyrics synced; untimed ones are then dropped.
#[must_use]
pub fn parse(text: &str) -> Option<LyricsText> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut offset_ms = 0_i64;
    let mut timed: Vec<(i64, String)> = Vec::new();
    let mut plain: Vec<&str> = Vec::new();
    for line in text.lines().map(str::trim) {
        let (stamps, words) = timestamps(line);
        if !stamps.is_empty() {
            let words = without_word_times(words);
            timed.extend(stamps.into_iter().map(|at| (at, words.clone())));
        } else if let Some((key, value)) = id_tag(line) {
            if key.eq_ignore_ascii_case("offset") {
                offset_ms = value.trim().parse().unwrap_or(0);
            }
        } else {
            plain.push(line);
        }
    }

    if !timed.is_empty() {
        timed.sort_by_key(|(at, _)| *at);
        let lines = timed
            .into_iter()
            .map(|(at, text)| SyncedLine {
                // A positive offset shows lyrics earlier.
                start_ms: u64::try_from(at.saturating_sub(offset_ms)).unwrap_or(0),
                text,
            })
            .collect();
        return Some(LyricsText::Synced { lines });
    }
    let first = plain.iter().position(|line| !line.is_empty())?;
    let last = plain.iter().rposition(|line| !line.is_empty())?;
    Some(LyricsText::Plain {
        lines: plain[first..=last]
            .iter()
            .map(|line| (*line).to_owned())
            .collect(),
    })
}

fn timestamps(mut line: &str) -> (Vec<i64>, &str) {
    let mut times = Vec::new();
    while let Some((inside, rest)) = line.strip_prefix('[').and_then(|rest| rest.split_once(']')) {
        let Some(at) = time_ms(inside) else {
            break;
        };
        times.push(at);
        line = rest;
    }
    (times, line.trim())
}

/// `m:ss`, `mm:ss.x` to `mm:ss.xxx`, or `mm:ss:xx`.
fn time_ms(text: &str) -> Option<i64> {
    let digits = |part: &str, max: usize| {
        (1..=max).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit())
    };
    let (minutes, rest) = text.split_once(':')?;
    let (seconds, fraction) = match rest.split_once(['.', ':']) {
        Some((seconds, fraction)) => (seconds, Some(fraction)),
        None => (rest, None),
    };
    if !digits(minutes, 4) || !digits(seconds, 2) || fraction.is_some_and(|f| !digits(f, 3)) {
        return None;
    }
    let seconds: i64 = seconds.parse().ok()?;
    if seconds >= 60 {
        return None;
    }
    let fraction = match fraction {
        Some(f) => f.parse::<i64>().ok()? * 10_i64.pow(3 - u32::try_from(f.len()).ok()?),
        None => 0,
    };
    Some(minutes.parse::<i64>().ok()? * 60_000 + seconds * 1000 + fraction)
}

fn id_tag(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.strip_prefix('[')?.strip_suffix(']')?.split_once(':')?;
    let key = key.trim();
    ID_TAGS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(key))
        .then_some((key, value))
}

fn without_word_times(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        let (before, tail) = rest.split_at(start);
        out.push_str(before);
        match tail[1..].split_once('>') {
            Some((inside, after)) if time_ms(inside).is_some() => rest = after,
            _ => {
                out.push('<');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synced(text: &str) -> Vec<(u64, String)> {
        match parse(text) {
            Some(LyricsText::Synced { lines }) => lines
                .into_iter()
                .map(|line| (line.start_ms, line.text))
                .collect(),
            other => panic!("{other:?}"),
        }
    }

    fn plain(text: &str) -> Vec<String> {
        match parse(text) {
            Some(LyricsText::Plain { lines }) => lines,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn timed_lines_are_sorted_and_repeated_stamps_expanded() {
        let lines = synced(
            "\u{feff}[ti:Song]\r\n[ar:Someone]\r\n[00:12.00]First\r\n\
             [00:20.5][01:02.345]Chorus\r\n[00:15]\r\nuntimed noise\r\n",
        );
        assert_eq!(
            lines,
            [
                (12_000, "First".to_owned()),
                (15_000, String::new()),
                (20_500, "Chorus".to_owned()),
                (62_345, "Chorus".to_owned()),
            ]
        );
    }

    #[test]
    fn offsets_shift_lines_earlier_without_going_negative() {
        assert_eq!(
            synced("[offset:+500]\n[00:00.20]a\n[00:01.00]b"),
            [(0, "a".to_owned()), (500, "b".to_owned())]
        );
        assert_eq!(
            synced("[offset:-250]\n[00:01.00]b"),
            [(1250, "b".to_owned())]
        );
    }

    #[test]
    fn word_timings_and_odd_stamps_are_handled() {
        assert_eq!(
            synced("[00:01:50]<00:01.50>Hello <00:02.00>world <3"),
            [(1500, "Hello world <3".to_owned())]
        );
        assert_eq!(synced("[100:00.00]late"), [(6_000_000, "late".to_owned())]);
    }

    #[test]
    fn plain_text_keeps_verse_breaks_and_section_labels() {
        assert_eq!(
            plain("\n\n[Verse 1]\nOne\nTwo\n\n[Chorus]\nThree\n\n"),
            ["[Verse 1]", "One", "Two", "", "[Chorus]", "Three"]
        );
        assert_eq!(plain("[00:61.00]not a time"), ["[00:61.00]not a time"]);
    }

    #[test]
    fn blank_or_tag_only_text_has_no_lyrics() {
        assert_eq!(parse(""), None);
        assert_eq!(parse(" \n\t\n"), None);
        assert_eq!(parse("[ar:Someone]\n[ti:Song]\n"), None);
    }
}
