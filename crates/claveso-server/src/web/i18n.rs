use std::fmt;

use axum::http::{HeaderMap, header};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Language {
    pub id: &'static str,
    pub label: &'static str,
}

pub(crate) const LANGUAGES: [Language; 2] = [
    Language {
        id: "en",
        label: "English",
    },
    Language {
        id: "pt-BR",
        label: "Português (Brasil)",
    },
];

pub(crate) const DEFAULT: &str = "en";

const MAX_RANGES: usize = 16;

pub(crate) fn find(id: &str) -> Option<&'static Language> {
    LANGUAGES
        .iter()
        .find(|language| language.id.eq_ignore_ascii_case(id))
}

pub(crate) fn resolve(preference: Option<&str>, accept_language: Option<&str>) -> I18n {
    let language = preference
        .and_then(find)
        .or_else(|| accept_language.and_then(negotiate));
    I18n::new(language.map_or(DEFAULT, |language| language.id))
}

pub(crate) fn accept_language(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|value| value.to_str().ok())
}

fn negotiate(header: &str) -> Option<&'static Language> {
    let mut ranges: Vec<(&str, u16)> = header
        .split(',')
        .take(MAX_RANGES)
        .filter_map(range)
        .collect();
    ranges.sort_by_key(|&(_, quality)| std::cmp::Reverse(quality));
    ranges.into_iter().find_map(|(tag, _)| {
        if tag == "*" {
            return find(DEFAULT);
        }
        find(tag).or_else(|| {
            LANGUAGES
                .iter()
                .find(|language| primary(language.id).eq_ignore_ascii_case(primary(tag)))
        })
    })
}

fn range(part: &str) -> Option<(&str, u16)> {
    let mut pieces = part.split(';');
    let tag = pieces.next()?.trim();
    let quality = match pieces.find_map(|piece| piece.trim().strip_prefix("q=")) {
        Some(value) => quality(value)?,
        None => 1000,
    };
    (!tag.is_empty() && quality > 0).then_some((tag, quality))
}

fn quality(value: &str) -> Option<u16> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if fraction.len() > 3 || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let thousandths: u16 = format!("{fraction:0<3}").parse().ok()?;
    match whole {
        "0" => Some(thousandths),
        "1" if thousandths == 0 => Some(1000),
        _ => None,
    }
}

fn primary(tag: &str) -> &str {
    tag.split('-').next().unwrap_or(tag)
}

const CLIENT_KEYS: [&str; 9] = [
    "client.show",
    "client.hide",
    "client.password_missing",
    "client.password_enough",
    "client.unsaved_one",
    "client.unsaved_other",
    "client.remove",
    "client.kept_whole",
    "client.confirm",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct I18n {
    locale: &'static str,
}

impl I18n {
    pub(crate) fn new(locale: &'static str) -> Self {
        Self { locale }
    }

    pub fn locale(&self) -> &'static str {
        self.locale
    }

    pub fn t(&self, key: &str) -> Text {
        Text {
            template: rust_i18n::t!(key, locale = self.locale).into_owned(),
            args: Vec::new(),
        }
    }

    pub fn count(&self, key: &str, count: impl fmt::Display) -> Text {
        let count = count.to_string();
        let form = if count == "1" { "one" } else { "other" };
        self.t(&format!("{key}.{form}")).arg("count", count)
    }

    pub fn client(&self) -> String {
        let messages: serde_json::Map<String, serde_json::Value> = CLIENT_KEYS
            .iter()
            .map(|key| {
                let name = key.trim_start_matches("client.");
                (name.to_owned(), self.t(key).to_string().into())
            })
            .collect();
        serde_json::Value::Object(messages).to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Arg {
    Plain(String),
    Code(String),
    Strong(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Text {
    template: String,
    args: Vec<(String, Arg)>,
}

impl Text {
    #[must_use]
    pub fn arg(mut self, name: &str, value: impl fmt::Display) -> Self {
        self.args
            .push((name.to_owned(), Arg::Plain(value.to_string())));
        self
    }

    pub fn code(self, name: &str, value: impl fmt::Display) -> Markup {
        Markup(self).code(name, value)
    }

    pub fn strong(self, name: &str, value: impl fmt::Display) -> Markup {
        Markup(self).strong(name, value)
    }

    fn render(&self, out: &mut impl fmt::Write, html: bool) -> fmt::Result {
        let literal = |out: &mut dyn fmt::Write, text: &str| {
            if html {
                escape(out, text)
            } else {
                out.write_str(text)
            }
        };
        let mut rest = self.template.as_str();
        while let Some(start) = rest.find("%{") {
            let Some(length) = rest[start..].find('}') else {
                break;
            };
            let name = &rest[start + 2..start + length];
            literal(out, &rest[..start])?;
            match self.args.iter().rev().find(|(arg, _)| arg == name) {
                Some((_, Arg::Plain(value))) => literal(out, value)?,
                Some((_, Arg::Code(value))) if html => {
                    out.write_str(r#"<code class="mono">"#)?;
                    escape(out, value)?;
                    out.write_str("</code>")?;
                }
                Some((_, Arg::Strong(value))) if html => {
                    out.write_str(r#"<b class="font-medium">"#)?;
                    escape(out, value)?;
                    out.write_str("</b>")?;
                }
                Some((_, Arg::Code(value) | Arg::Strong(value))) => out.write_str(value)?,
                None => literal(out, &rest[start..=start + length])?,
            }
            rest = &rest[start + length + 1..];
        }
        literal(out, rest)
    }
}

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.render(f, false)
    }
}

impl From<Text> for String {
    fn from(text: Text) -> Self {
        text.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Markup(Text);

impl Markup {
    #[must_use]
    pub fn arg(self, name: &str, value: impl fmt::Display) -> Self {
        Self(self.0.arg(name, value))
    }

    #[must_use]
    pub fn code(mut self, name: &str, value: impl fmt::Display) -> Self {
        self.0
            .args
            .push((name.to_owned(), Arg::Code(value.to_string())));
        self
    }

    #[must_use]
    pub fn strong(mut self, name: &str, value: impl fmt::Display) -> Self {
        self.0
            .args
            .push((name.to_owned(), Arg::Strong(value.to_string())));
        self
    }
}

impl fmt::Display for Markup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.render(f, true)
    }
}

impl askama::filters::HtmlSafe for Markup {}

fn escape(out: &mut dyn fmt::Write, text: &str) -> fmt::Result {
    for character in text.chars() {
        match character {
            '&' => out.write_str("&amp;")?,
            '<' => out.write_str("&lt;")?,
            '>' => out.write_str("&gt;")?,
            '"' => out.write_str("&quot;")?,
            '\'' => out.write_str("&#39;")?,
            other => out.write_char(other)?,
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    use super::*;

    fn keys(locale: &str) -> BTreeSet<String> {
        crate::_rust_i18n_backend()
            .messages_for_locale(locale)
            .unwrap_or_default()
            .into_iter()
            .map(|(key, _)| key.into_owned())
            .collect()
    }

    pub(crate) fn assert_translated(key: &str) {
        for language in LANGUAGES {
            assert!(
                keys(language.id).contains(key),
                "{} has no translation for {key}",
                language.id
            );
        }
    }

    fn sources(dir: &Path, found: &mut Vec<(String, String)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                sources(&path, found);
            } else if let Ok(text) = std::fs::read_to_string(&path) {
                found.push((path.display().to_string(), text));
            }
        }
    }

    fn used_keys() -> BTreeSet<(String, String)> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        sources(&root.join("templates"), &mut files);
        sources(&root.join("src"), &mut files);
        let mut used = BTreeSet::new();
        for (path, text) in files {
            if path.ends_with("i18n.rs") {
                continue;
            }
            for (call, plural) in [(".t(\"", false), (".count(\"", true)] {
                for (at, _) in text.match_indices(call) {
                    let rest = &text[at + call.len()..];
                    let Some(end) = rest.find('"') else { continue };
                    let key = &rest[..end];
                    if plural {
                        used.insert((path.clone(), format!("{key}.one")));
                        used.insert((path.clone(), format!("{key}.other")));
                    } else {
                        used.insert((path.clone(), key.to_owned()));
                    }
                }
            }
        }
        used
    }

    #[test]
    fn every_language_translates_the_same_keys() {
        let english = keys(DEFAULT);
        assert!(!english.is_empty());
        for language in LANGUAGES {
            let translated = keys(language.id);
            let missing: Vec<_> = english.difference(&translated).collect();
            let extra: Vec<_> = translated.difference(&english).collect();
            assert!(missing.is_empty(), "{} lacks {missing:?}", language.id);
            assert!(extra.is_empty(), "{} has unknown {extra:?}", language.id);
        }
    }

    #[test]
    fn every_key_in_use_is_translated() {
        let english = keys(DEFAULT);
        let unknown: Vec<_> = used_keys()
            .into_iter()
            .filter(|(_, key)| !english.contains(key))
            .collect();
        assert!(unknown.is_empty(), "untranslated keys: {unknown:?}");
        for key in CLIENT_KEYS {
            assert_translated(key);
        }
    }

    #[test]
    fn accept_language_picks_the_best_supported_language() {
        let pick = |header: &str| resolve(None, Some(header)).locale();
        assert_eq!(pick("pt-BR,pt;q=0.9,en;q=0.8"), "pt-BR");
        assert_eq!(pick("pt-PT"), "pt-BR");
        assert_eq!(pick("PT"), "pt-BR");
        assert_eq!(pick("en-US,pt-BR;q=0.9"), "en");
        assert_eq!(pick("fr-CA, pt;q=0.5, en;q=0.4"), "pt-BR");
        assert_eq!(pick("en;q=0.2, pt-BR;q=0.8"), "pt-BR");
        assert_eq!(pick("pt-BR;q=0, en"), "en");
        assert_eq!(pick("de, *;q=0.1"), "en");
        assert_eq!(pick("de, fr"), DEFAULT);
        assert_eq!(pick("pt;q=2, pt;q=0.5x, ;q=1"), DEFAULT);
        assert_eq!(pick(""), DEFAULT);
    }

    #[test]
    fn accept_language_reads_a_bounded_number_of_ranges() {
        let header = format!("{}pt-BR", "de,".repeat(MAX_RANGES));
        assert_eq!(resolve(None, Some(&header)).locale(), DEFAULT);
    }

    #[test]
    fn a_stored_choice_wins_over_the_browser() {
        assert_eq!(resolve(Some("pt-BR"), Some("en")).locale(), "pt-BR");
        assert_eq!(resolve(Some("gone"), Some("pt-BR")).locale(), "pt-BR");
        assert_eq!(resolve(None, None).locale(), DEFAULT);
    }

    #[test]
    fn placeholders_are_filled_once_and_escaped_only_in_markup() {
        let text = Text {
            template: "Delete %{name}? %{missing} <%{count}>".to_owned(),
            args: Vec::new(),
        };
        let filled = text.clone().arg("name", "<%{count}>").arg("count", 2);
        assert_eq!(filled.to_string(), "Delete <%{count}>? %{missing} <2>");
        let markup = text.code("name", "a&b").arg("count", "'");
        assert_eq!(
            markup.to_string(),
            r#"Delete <code class="mono">a&amp;b</code>? %{missing} &lt;&#39;&gt;"#
        );
    }

    #[test]
    fn counts_pick_the_plural_form() {
        for language in LANGUAGES {
            let i18n = I18n::new(language.id);
            let one = i18n.count("common.tracks", 1_usize).to_string();
            let many = i18n.count("common.tracks", 2_i64).to_string();
            assert!(one.starts_with("1 ") && many.starts_with("2 ") && one != many);
            assert_ne!(i18n.count("common.tracks", 0_u64).to_string(), "0");
        }
    }

    #[test]
    fn client_strings_are_json() {
        let parsed: serde_json::Value =
            serde_json::from_str(&I18n::new("pt-BR").client()).unwrap_or_default();
        assert_eq!(
            parsed.as_object().map(serde_json::Map::len),
            Some(CLIENT_KEYS.len())
        );
    }
}
