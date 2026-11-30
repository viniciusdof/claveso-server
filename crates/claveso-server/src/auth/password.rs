//! Both functions are CPU- and memory-heavy; call them off the async runtime.

use argon2::{Argon2, PasswordHash, PasswordHasher as _, PasswordVerifier as _};

/// Verified against when the username does not exist, so a login for an unknown
/// user costs the same as one with a wrong password and cannot be told apart by
/// timing. Must use the same parameters as `Argon2::default()`.
pub const DUMMY_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$tOt4nIWAwQYcOqvXFN7Pww$Lp/rm7meg1tTnElcpUPniO6ZHeeGDvezlkOlObMUxJk";

pub fn hash(password: &str) -> Result<String, argon2::password_hash::Error> {
    Ok(Argon2::default()
        .hash_password(password.as_bytes())?
        .to_string())
}

/// A malformed stored hash counts as a mismatch.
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
