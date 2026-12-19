use claveso_protocol::{LyricsText, SyncedLine};

use super::lrc::{self, MAX_INPUT_BYTES, MAX_LINES, MAX_OUTPUT_BYTES};

#[must_use]
pub fn parse(text: &str) -> Option<LyricsText> {
    if text.len() > MAX_INPUT_BYTES {
        return None;
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if looks_ttml(text) {
        return parse_ttml(text);
    }
    if looks_srt(text) {
        return parse_srt(text);
    }
    lrc::parse(text)
}

fn looks_ttml(text: &str) -> bool {
    xml_root(text).is_some_and(|rest| {
        rest.as_bytes()
            .get(..3)
            .is_some_and(|head| head.eq_ignore_ascii_case(b"<tt"))
    })
}

fn xml_root(mut rest: &str) -> Option<&str> {
    rest = rest.trim_start();
    loop {
        if let Some(after) = rest.strip_prefix("<!--") {
            rest = after.split_once("-->")?.1.trim_start();
        } else if let Some(after) = rest.strip_prefix("<?") {
            rest = after.split_once("?>")?.1.trim_start();
        } else if let Some(after) = rest.strip_prefix("<!") {
            rest = doctype_tail(after)?.trim_start();
        } else {
            return Some(rest);
        }
    }
}

fn doctype_tail(after: &str) -> Option<&str> {
    let mut quote: Option<char> = None;
    let mut brackets = 0_u32;
    for (index, character) in after.char_indices() {
        match character {
            '"' | '\'' if quote.is_none() => quote = Some(character),
            character if Some(character) == quote => quote = None,
            '[' if quote.is_none() => brackets += 1,
            ']' if quote.is_none() => brackets = brackets.saturating_sub(1),
            '>' if quote.is_none() && brackets == 0 => return Some(&after[index + 1..]),
            _ => {}
        }
    }
    None
}

fn looks_srt(text: &str) -> bool {
    text.lines().any(|line| srt_range(line.trim()).is_some())
}

fn srt_range(line: &str) -> Option<(i64, i64)> {
    let (left, right) = line.split_once("-->")?;
    let start = clock_ms(left.trim())?;
    let end_token = right.split_whitespace().next()?;
    let end = clock_ms(end_token)?;
    (end >= start).then_some((start, end))
}

fn clock_ms(text: &str) -> Option<i64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let (clock, fraction) = match text.find([',', '.']) {
        Some(index) => (&text[..index], Some(&text[index + 1..])),
        None => (text, None),
    };
    let parts: Vec<&str> = clock.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let digits = |part: &str, max: usize| {
        (1..=max).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_digit())
    };
    let seconds = *parts.last()?;
    let (minutes, hours) = if parts.len() == 3 {
        let hours = parts[0];
        let minutes = parts[1];
        if !digits(hours, 4) || !digits(minutes, 2) || minutes.parse::<i64>().ok()? >= 60 {
            return None;
        }
        (
            minutes.parse::<i64>().ok()?,
            Some(hours.parse::<i64>().ok()?),
        )
    } else {
        let minutes = parts[0];
        if !digits(minutes, 4) {
            return None;
        }
        (minutes.parse::<i64>().ok()?, None)
    };
    if !digits(seconds, 2) || seconds.parse::<i64>().ok()? >= 60 {
        return None;
    }
    let millis = match fraction {
        Some(value)
            if !value.is_empty()
                && value.len() <= 3
                && value.bytes().all(|b| b.is_ascii_digit()) =>
        {
            let parsed = value.parse::<i64>().ok()?;
            parsed * 10_i64.pow(3 - u32::try_from(value.len()).ok()?)
        }
        Some(_) => return None,
        None => 0,
    };
    let hours = hours.unwrap_or(0);
    hours
        .checked_mul(3_600_000)?
        .checked_add(minutes.checked_mul(60_000)?)?
        .checked_add(seconds.parse::<i64>().ok()?.checked_mul(1_000)?)?
        .checked_add(millis)
}

fn parse_srt(text: &str) -> Option<LyricsText> {
    let mut lines = text.lines().map(str::trim).peekable();
    let mut cues: Vec<(i64, String)> = Vec::new();
    let mut output_bytes = 0_usize;
    while let Some(line) = lines.next() {
        if line.is_empty() {
            continue;
        }
        let timing = if let Some(range) = srt_range(line) {
            Some((line, range))
        } else if let Some(next) = lines.next() {
            srt_range(next).map(|range| (next, range))
        } else {
            None
        };
        let Some((_timing_line, (start, _end))) = timing else {
            continue;
        };
        let mut body = String::new();
        while let Some(next) = lines.peek().copied() {
            if next.is_empty() {
                lines.next();
                break;
            }
            if srt_range(next).is_some() {
                break;
            }
            if !next.is_empty() && next.bytes().all(|byte| byte.is_ascii_digit()) {
                let mut probe = lines.clone();
                probe.next();
                if probe.next().is_some_and(|line| srt_range(line).is_some()) {
                    break;
                }
            }
            lines.next();
            let cleaned = clean_markup(next);
            let cleaned = cleaned.trim();
            if cleaned.is_empty() {
                continue;
            }
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(cleaned);
        }
        if body.is_empty() {
            continue;
        }
        output_bytes = output_bytes.saturating_add(body.len());
        if cues.len() >= MAX_LINES || output_bytes > MAX_OUTPUT_BYTES {
            return None;
        }
        cues.push((start, body));
    }
    if cues.is_empty() {
        return None;
    }
    cues.sort_by_key(|(at, _)| *at);
    Some(LyricsText::Synced {
        lines: cues
            .into_iter()
            .map(|(at, text)| SyncedLine {
                start_ms: u64::try_from(at).unwrap_or(0),
                text,
            })
            .collect(),
    })
}

fn clean_markup(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(index) = rest.find(['<', '{']) {
        out.push_str(&rest[..index]);
        let tail = &rest[index..];
        let close = if tail.starts_with('<') { '>' } else { '}' };
        let Some(end) = tail.find(close) else {
            out.push_str(tail);
            return decode_entities(&out);
        };
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    decode_entities(&out)
}

fn parse_ttml(text: &str) -> Option<LyricsText> {
    let mut pos = 0_usize;
    let mut timed: Vec<(i64, String)> = Vec::new();
    let mut plain: Vec<String> = Vec::new();
    let mut output_bytes = 0_usize;
    let mut in_p = false;
    let mut seen_p = false;
    let mut begin: Option<i64> = None;
    let mut body = String::new();
    let mut push_cue = |begin: Option<i64>, body: &str| -> Option<()> {
        let Some(value) = normalize_ttml(body) else {
            return Some(());
        };
        output_bytes = output_bytes.saturating_add(value.len());
        if output_bytes > MAX_OUTPUT_BYTES {
            return None;
        }
        if let Some(at) = begin.filter(|&at| at >= 0) {
            if timed.len() >= MAX_LINES {
                return None;
            }
            timed.push((at, value));
        } else {
            if plain.len() >= MAX_LINES {
                return None;
            }
            plain.push(value);
        }
        Some(())
    };
    while let Some(relative) = text[pos..].find('<') {
        let open = pos + relative;
        if in_p {
            body.push_str(&text[pos..open]);
        }
        if let Some(after) = text[open..].strip_prefix("<![CDATA[") {
            let Some(end) = after.find("]]>") else {
                break;
            };
            if in_p {
                body.push_str(&after[..end].replace('&', "&amp;"));
            }
            pos = open + 9 + end + 3;
            continue;
        }
        if text[open..].starts_with("<!--") {
            let Some(end) = text[open + 4..].find("-->") else {
                break;
            };
            pos = open + 4 + end + 3;
            continue;
        }
        let Some(end) = tag_end(&text[open + 1..]) else {
            break;
        };
        let tag_end_index = open + 1 + end + 1;
        let tag = &text[open..tag_end_index];
        if in_p {
            if is_close_tag(tag, "p") {
                push_cue(begin.take(), &body)?;
                in_p = false;
                body.clear();
            } else if is_br(tag) {
                body.push('\n');
            }
        } else if is_open_p(tag) {
            seen_p = true;
            in_p = true;
            begin = attribute(tag, "begin").and_then(ttml_time);
            body.clear();
        }
        pos = tag_end_index;
    }
    if in_p {
        push_cue(begin.take(), &body)?;
    }
    if !seen_p {
        return None;
    }
    if !timed.is_empty() {
        timed.sort_by_key(|(at, _)| *at);
        return Some(LyricsText::Synced {
            lines: timed
                .into_iter()
                .map(|(at, text)| SyncedLine {
                    start_ms: u64::try_from(at).unwrap_or(0),
                    text,
                })
                .collect(),
        });
    }
    if plain.is_empty() {
        return None;
    }
    Some(LyricsText::Plain { lines: plain })
}

fn tag_end(inner: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (index, character) in inner.char_indices() {
        match character {
            '"' | '\'' if quote.is_none() => quote = Some(character),
            character if Some(character) == quote => quote = None,
            '>' if quote.is_none() => return Some(index),
            _ => {}
        }
    }
    None
}

fn tag_body(tag: &str) -> &str {
    tag.strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
        .unwrap_or(tag)
}

fn tag_name(tag: &str) -> &str {
    let body = tag_body(tag).trim_start();
    let name = body
        .split(|c: char| c.is_whitespace() || c == '/')
        .next()
        .unwrap_or("");
    name.rsplit_once(':').map_or(name, |(_, local)| local)
}

fn is_open_p(tag: &str) -> bool {
    let body = tag_body(tag);
    if body.starts_with('/') || body.ends_with('/') {
        return false;
    }
    tag_name(tag).eq_ignore_ascii_case("p")
}

fn is_close_tag(tag: &str, name: &str) -> bool {
    let body = tag_body(tag).trim_start();
    let Some(rest) = body.strip_prefix('/') else {
        return false;
    };
    let rest = rest.trim_start();
    let local = rest.split(|c: char| c.is_whitespace()).next().unwrap_or("");
    let local = local.rsplit_once(':').map_or(local, |(_, local)| local);
    local.eq_ignore_ascii_case(name)
}

fn is_br(tag: &str) -> bool {
    let body = tag_body(tag);
    if body.starts_with('/') {
        return false;
    }
    tag_name(tag).eq_ignore_ascii_case("br")
}

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let body = tag_body(tag);
    let mut rest = body;
    while let Some(start) = rest.find(|c: char| !c.is_whitespace()) {
        rest = &rest[start..];
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '=')
            .unwrap_or(rest.len());
        let key = &rest[..end];
        rest = &rest[end..];
        rest = rest.trim_start();
        let value = if let Some(after) = rest.strip_prefix('=') {
            let after = after.trim_start();
            if let Some(quote) = after.chars().next().filter(|c| matches!(c, '"' | '\'')) {
                let after = &after[quote.len_utf8()..];
                let end = after.find(quote)?;
                let value = &after[..end];
                rest = &after[end + quote.len_utf8()..];
                value
            } else {
                let end = after
                    .find(|c: char| c.is_whitespace())
                    .unwrap_or(after.len());
                let value = &after[..end];
                rest = &after[end..];
                value
            }
        } else {
            ""
        };
        if key.eq_ignore_ascii_case(name) {
            return Some(value);
        }
    }
    None
}

fn ttml_time(value: &str) -> Option<i64> {
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    for (suffix, unit_ms) in [("ms", 1_i64), ("s", 1_000), ("m", 60_000), ("h", 3_600_000)] {
        if let Some(number) = lower.strip_suffix(suffix) {
            return scaled_ms(number, unit_ms);
        }
    }
    clock_ms(value)
}

fn scaled_ms(value: &str, unit_ms: i64) -> Option<i64> {
    let (whole, fraction) = match value.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (value, None),
    };
    if whole.is_empty() || !whole.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let whole = whole.parse::<i64>().ok()?;
    let fraction = match fraction {
        Some(part)
            if !part.is_empty() && part.len() <= 3 && part.bytes().all(|b| b.is_ascii_digit()) =>
        {
            let parsed =
                part.parse::<i64>().ok()? * 10_i64.pow(3 - u32::try_from(part.len()).ok()?);
            (parsed * unit_ms + 500) / 1_000
        }
        Some(_) => return None,
        None => 0,
    };
    whole.checked_mul(unit_ms)?.checked_add(fraction)
}

fn normalize_ttml(text: &str) -> Option<String> {
    let decoded = decode_entities(text);
    let lines: Vec<String> = decoded
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        let tail = &rest[index..];
        let Some(end) = tail.as_bytes()[..tail.len().min(16)]
            .iter()
            .position(|&byte| byte == b';')
        else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..end];
        if let Some(character) = entity_character(entity) {
            out.push(character);
            rest = &tail[end + 1..];
        } else {
            out.push('&');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

fn entity_character(entity: &str) -> Option<char> {
    let character = match entity {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        value => {
            let code = if let Some(hex) = value
                .strip_prefix("#x")
                .or_else(|| value.strip_prefix("#X"))
            {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                value.strip_prefix('#')?.parse().ok()?
            };
            char::from_u32(code)?
        }
    };
    (!character.is_control() || matches!(character, '\n' | '\t')).then_some(character)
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
    fn plain_text_and_lrc_still_work_through_the_dispatcher() {
        assert_eq!(
            plain("\u{feff}Verse one\n\nVerse two\n"),
            ["Verse one", "", "Verse two"]
        );
        assert_eq!(
            synced("[ar:X]\n[00:02.00]Two\n[00:01.00]One"),
            [(1_000, "One".to_owned()), (2_000, "Two".to_owned())]
        );
    }

    #[test]
    fn srt_cues_are_synced_stripped_and_sorted() {
        let text = "\u{feff}2\r\n00:00:04,500 --> 00:00:06,000\r\n{\\an8}Next &amp; last\r\n\r\n\
                    1\r\n00:00:01,000 --> 00:00:03,250\r\n<i>Hello</i>\r\nsecond line\r\n";
        assert_eq!(
            synced(text),
            [
                (1_000, "Hello\nsecond line".to_owned()),
                (4_500, "Next & last".to_owned()),
            ]
        );
        assert_eq!(
            synced("00:01.5 --> 00:03.0\nShort timecodes\n"),
            [(1_500, "Short timecodes".to_owned())]
        );
        assert_eq!(
            synced(
                "1\n00:00:01,000 --> 00:00:02,000\nHello\n\
                 2\n00:00:03,000 --> 00:00:04,000\nWorld\n"
            ),
            [(1_000, "Hello".to_owned()), (3_000, "World".to_owned()),]
        );
    }

    #[test]
    fn ampersands_near_multibyte_text_do_not_panic() {
        let srt = "1\n00:00:01,000 --> 00:00:02,000\n&éééééééé\n";
        assert_eq!(synced(srt), [(1_000, "&éééééééé".to_owned())]);
        let ttml = "<tt><body><p begin=\"1s\">&éééééééé</p></body></tt>";
        assert_eq!(synced(ttml), [(1_000, "&éééééééé".to_owned())]);
    }

    #[test]
    fn ttml_cues_decode_entities_ignore_nested_tags_and_support_offset_times() {
        let text = r#"<?xml version="1.0" encoding="UTF-8"?>
            <tt xmlns="http://www.w3.org/ns/ttml"><body><div>
              <p begin="00:00:01.500" end="00:00:03.000"> Hello <span>world</span> &amp; friends<br/>Second   line </p>
              <p begin="2.25s">Later</p>
              <p>Untimed</p>
            </div></body></tt>"#;
        assert_eq!(
            synced(text),
            [
                (1_500, "Hello world & friends\nSecond line".to_owned()),
                (2_250, "Later".to_owned()),
            ]
        );
        let untimed = r"<tt><body><div><p>Just text</p><p>More &#233;text</p></div></body></tt>";
        assert_eq!(plain(untimed), ["Just text", "More étext"]);
        assert_eq!(parse("<tt><body></body></tt>"), None);
    }

    #[test]
    fn ttml_prologs_cdata_and_namespaces_are_understood() {
        let text = "\n  <?xml version=\"1.0\"?>\n<!-- note -->\n\
                    <!DOCTYPE tt [ <!ENTITY foo \"bar\"> ]>\n\
                    <tt:tt xmlns:tt=\"http://www.w3.org/ns/ttml\"><tt:body>\
                    <tt:p begin=\"1s\">Tom <![CDATA[&amp; Jerry > tom]]><tt:br/>there</tt:p>\
                    </tt:body></tt:tt>";
        assert_eq!(
            synced(text),
            [(1_000, "Tom &amp; Jerry > tom\nthere".to_owned())]
        );
    }

    #[test]
    fn malformed_and_hostile_markup_is_bounded_or_ignored() {
        assert_eq!(parse("00:00:01,000 --> 00:00:02,000\n"), None);
        assert_eq!(
            parse("<tt><p>no timestamp</p></tt>"),
            Some(LyricsText::Plain {
                lines: vec!["no timestamp".to_owned()]
            })
        );
        let many_cues = "00:00:01,000 --> 00:00:02,000\nLine\n\n".repeat(MAX_LINES + 1);
        assert_eq!(parse(&many_cues), None);
        let many_ttml = "<p begin=\"1s\">Line</p>".repeat(MAX_LINES + 1);
        assert_eq!(parse(&format!("<tt>{many_ttml}</tt>")), None);
        assert_eq!(parse(&"a".repeat(MAX_INPUT_BYTES + 1)), None);
        let hostile = format!("1\n00:00:01,000 --> 00:00:02,000\n{}", "<".repeat(200_000));
        assert_eq!(synced(&hostile).len(), 1);
        let hostile_ttml = format!("<tt><p begin=\"1s\">{}</p></tt>", "<".repeat(200_000));
        assert_eq!(parse(&hostile_ttml), None);
    }
}
