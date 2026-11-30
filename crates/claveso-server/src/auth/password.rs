//! CPU- and memory-heavy: call off the async runtime.

use argon2::{Argon2, PasswordHash, PasswordHasher as _, PasswordVerifier as _};

/// Checked for unknown users to equalize timing; same params as `Argon2::default()`.
pub const DUMMY_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$tOt4nIWAwQYcOqvXFN7Pww$Lp/rm7meg1tTnElcpUPniO6ZHeeGDvezlkOlObMUxJk";

pub fn hash(password: &str) -> Result<String, argon2::password_hash::Error> {
    Ok(Argon2::default()
        .hash_password(password.as_bytes())?
        .to_string())
}

#[must_use]
pub fn verify(password: &str, stored_hash: &str) -> bool {
    PasswordHash::new(stored_hash).is_ok_and(|parsed| {
        Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_round_trips_and_salts_each_hash() {
        let first = hash("correct horse").unwrap();
        let second = hash("correct horse").unwrap();

        assert!(first.starts_with("$argon2id$"));
        assert_ne!(first, second);
        assert!(verify("correct horse", &first));
        assert!(!verify("wrong horse", &first));
    }

    #[test]
    fn malformed_hash_never_verifies() {
        assert!(!verify("anything", "not-a-phc-string"));
        assert!(!verify("", ""));
    }

    #[test]
    fn dummy_hash_matches_current_parameters() {
        let fresh = hash("x").unwrap();
        let params = |phc: &str| phc.split('$').take(4).collect::<Vec<_>>().join("$");
        assert_eq!(params(DUMMY_HASH), params(&fresh));
    }
}
