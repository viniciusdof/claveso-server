//! Small helpers shared by built-in connectors.

use unicode_normalization::UnicodeNormalization as _;

/// Percent-encodes a value for a URL query or form body.
#[must_use]
pub fn percent_encode(value: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

#[must_use]
pub fn fold(name: &str) -> String {
    let folded: String = name
        .nfkd()
        .flat_map(char::to_lowercase)
        .map(|character| if character == '$' { 's' } else { character })
        .filter(|character| {
            !character.is_whitespace()
                && !character.is_ascii_punctuation()
                && !matches!(character, '\u{300}'..='\u{36f}' | '\u{2010}'..='\u{205e}')
        })
        .collect();
    if folded.is_empty() {
        name.trim().to_lowercase()
    } else {
        folded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_across_case_accents_and_punctuation() {
        for (left, right) in [
            ("Beyoncé", "BEYONCE"),
            ("A$AP Rocky", "ASAP Rocky"),
            ("AC/DC", "ACDC"),
            ("Guns N’ Roses", "Guns N' Roses"),
            ("!!!", "!!!"),
        ] {
            assert_eq!(fold(left), fold(right));
        }
        for (left, right) in [("Nirvana", "Nirvana UK"), ("!!!", "???"), ("कि", "की")] {
            assert_ne!(fold(left), fold(right));
        }
    }
}
