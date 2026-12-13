#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Theme {
    pub id: &'static str,
    pub label: &'static str,
}

pub(crate) const THEMES: [Theme; 3] = [
    Theme {
        id: "terminal",
        label: "theme.terminal",
    },
    Theme {
        id: "terminal-light",
        label: "theme.terminal_light",
    },
    Theme {
        id: "terminal-dark",
        label: "theme.terminal_dark",
    },
];

pub(crate) const DEFAULT: &str = "terminal";

/// Every theme defines all of these, so a template never meets an unset token.
#[cfg(test)]
pub(crate) const TOKENS: [&str; 20] = [
    "--bg",
    "--panel",
    "--well",
    "--line",
    "--fg",
    "--soft",
    "--faint",
    "--accent",
    "--on-accent",
    "--warn",
    "--ok",
    "--focus",
    "--type-ui",
    "--type-mono",
    "--type-mono-stretch",
    "--shape-radius",
    "--shape-border",
    "--motion-ease",
    "--motion-fast",
    "color-scheme",
];

pub(crate) fn find(id: &str) -> Option<&'static Theme> {
    THEMES.iter().find(|theme| theme.id == id)
}

/// A stored id that is no longer registered falls back to the default.
pub(crate) fn resolve(preference: Option<&str>) -> &'static str {
    preference.and_then(find).map_or(DEFAULT, |theme| theme.id)
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use super::*;

    /// Declarations per selector in the compiled stylesheet, `@media` wrappers included.
    fn declarations(css: &str) -> HashMap<String, HashSet<String>> {
        let mut found: HashMap<String, HashSet<String>> = HashMap::new();
        let mut rest = css;
        while let Some(open) = rest.find('{') {
            let selector = rest[..open].rsplit(['{', '}', ';']).next().unwrap_or("");
            let after = &rest[open + 1..];
            let close = after.find(['{', '}']).unwrap_or(after.len());
            if after[close..].starts_with('}') {
                let names: HashSet<String> = after[..close]
                    .split(';')
                    .filter_map(|declaration| declaration.split_once(':'))
                    .map(|(name, _)| name.trim().to_owned())
                    .collect();
                for part in selector.split(',') {
                    let key = part.trim().replace('"', "");
                    found.entry(key).or_default().extend(names.iter().cloned());
                }
            }
            rest = after;
        }
        found
    }

    #[test]
    fn every_registered_theme_defines_every_token() {
        let css = include_str!("../../static/web.css");
        let rules = declarations(css);
        for theme in THEMES {
            let declared = rules
                .get(&format!("[data-theme={}]", theme.id))
                .unwrap_or_else(|| panic!("no rule for {}", theme.id));
            for token in TOKENS {
                assert!(declared.contains(token), "{} lacks {token}", theme.id);
            }
        }
    }

    #[test]
    fn every_theme_label_is_translated() {
        for theme in THEMES {
            crate::web::i18n::tests::assert_translated(theme.label);
        }
    }

    #[test]
    fn unknown_preferences_fall_back_to_the_default() {
        assert_eq!(resolve(Some("terminal-dark")), "terminal-dark");
        assert_eq!(resolve(Some("gone")), DEFAULT);
        assert_eq!(resolve(None), DEFAULT);
    }
}
