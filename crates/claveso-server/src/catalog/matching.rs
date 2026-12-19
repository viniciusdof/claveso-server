use claveso_connectors::fold;
pub(crate) fn title_key(title: &str) -> String {
    let title = title.to_lowercase();
    let mut kept = String::with_capacity(title.len());
    let mut rest = title.as_str();
    while let Some(open) = rest.find(['(', '[']) {
        let closing = if rest[open..].starts_with('(') {
            ')'
        } else {
            ']'
        };
        let Some(len) = rest[open..].find(closing) else {
            break;
        };
        let end = open + len + 1;
        kept.push_str(&rest[..open]);
        if !is_note(&rest[open + 1..end - 1]) {
            kept.push_str(&rest[open..end]);
        }
        rest = &rest[end..];
    }
    kept.push_str(rest);

    let mut base = kept.as_str();
    if let Some((head, tail)) = base.rsplit_once(" - ")
        && is_note(tail)
    {
        base = head;
    }
    for marker in [" feat. ", " ft. ", " featuring "] {
        base = base.split_once(marker).map_or(base, |(head, _)| head);
    }
    if base.trim().is_empty() {
        fold(&title)
    } else {
        fold(base)
    }
}

fn is_note(text: &str) -> bool {
    let text = text.trim();
    text.contains("remaster")
        || ["feat. ", "feat ", "ft. ", "ft ", "featuring "]
            .iter()
            .any(|marker| text.starts_with(marker))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn featured_artists_and_remasters_do_not_change_the_title() {
        for (title, same) in [
            ("Get Lucky (feat. Pharrell Williams)", "Get Lucky"),
            ("Get Lucky [Ft. Pharrell] ", "get lucky"),
            ("Get Lucky feat. Pharrell", "Get Lucky"),
            ("Heroes - 2017 Remaster", "Heroes"),
            ("Heroes (Remastered 2017)", "“Heroes”"),
            ("Café (Live) (feat. Ana)", "Cafe Live"),
        ] {
            assert_eq!(title_key(title), title_key(same), "{title}");
        }
    }

    #[test]
    fn other_versions_stay_apart() {
        for title in [
            "Heroes (Live)",
            "Heroes (Remix)",
            "Heroes - Radio Edit",
            "Heroes (Part 2)",
        ] {
            assert_ne!(title_key(title), title_key("Heroes"), "{title}");
        }
        for title in ["(Remastered)", "Ω (", "()", "ft. ", "İ (feat. X)"] {
            assert!(!title_key(title).is_empty(), "{title}");
        }
    }
}
