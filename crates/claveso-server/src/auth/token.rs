use std::fmt::Write as _;

use sha2::{Digest as _, Sha256};

/// Makes leaked tokens easy to spot for secret scanners.
const PREFIX: &str = "claveso_";
const RANDOM_BYTES: usize = 32;

pub type TokenDigest = [u8; 32];

pub fn generate() -> Result<String, getrandom::Error> {
    let mut bytes = [0u8; RANDOM_BYTES];
    getrandom::fill(&mut bytes)?;

    let mut token = String::with_capacity(PREFIX.len() + RANDOM_BYTES * 2);
    token.push_str(PREFIX);
    for byte in bytes {
        // Writing to a `String` cannot fail.
        let _ = write!(token, "{byte:02x}");
    }
    Ok(token)
}

#[must_use]
pub fn digest(token: &str) -> TokenDigest {
    Sha256::digest(token.as_bytes()).into()
}

#[must_use]
pub fn is_well_formed(token: &str) -> bool {
    token.strip_prefix(PREFIX).is_some_and(|hex| {
        hex.len() == RANDOM_BYTES * 2
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_tokens_are_well_formed_and_unique() {
        let first = generate().unwrap();
        let second = generate().unwrap();

        assert!(is_well_formed(&first), "{first}");
        assert_ne!(first, second);
        assert_ne!(digest(&first), digest(&second));
        assert_eq!(digest(&first), digest(&first));
    }

    #[test]
    fn rejects_malformed_tokens() {
        let valid = generate().unwrap();
        let hex = valid.strip_prefix(PREFIX).unwrap();

        assert!(!is_well_formed(""));
        assert!(!is_well_formed(hex));
        assert!(!is_well_formed(&valid[..valid.len() - 1]));
        assert!(!is_well_formed(&format!("{valid}0")));
        assert!(!is_well_formed(&valid.to_uppercase()));
        assert!(!is_well_formed(&format!("{PREFIX}{}", "g".repeat(64))));
    }
}
