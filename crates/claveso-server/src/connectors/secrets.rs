use std::path::{Path, PathBuf};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use thiserror::Error;

const VERSION: u8 = 1;
const NONCE_BYTES: usize = 12;
const KEY_BYTES: usize = 32;
const KEY_FILE: &str = "secret.key";

/// Subkey purpose for connector credentials.
const CREDENTIALS_INFO: &[u8] = b"claveso connector credentials v1";
/// Subkey purpose for OAuth state signatures.
const STATE_INFO: &[u8] = b"claveso connector oauth state v1";
/// Subkey purpose for lyrics choice signatures.
const LYRICS_INFO: &[u8] = b"claveso lyrics choice v1";

#[derive(Debug, Error)]
pub enum SecretsError {
    #[error("cannot use the connector secret key: {0}")]
    Io(#[from] std::io::Error),

    #[error("random number generator failed: {0}")]
    Random(#[from] getrandom::Error),

    #[error("CLAVESO_SECRET_KEY must be base64 of exactly {KEY_BYTES} bytes")]
    InvalidKey,

    #[error("connector credential is malformed or uses another key")]
    Decrypt,

    #[error("connector credential could not be encrypted")]
    Encrypt,

    #[error("OAuth state is malformed, expired or signed with another key")]
    InvalidState,

    #[error("lyrics choice is malformed, expired or signed with another key")]
    InvalidLyrics,

    #[error("the server secret key is not loaded")]
    NotLoaded,
}

/// Who a ciphertext belongs to; changing it makes decryption fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// Server-level settings.
    Server,
    /// One user's account.
    User(i64),
}

impl Owner {
    fn associated_data(self, connector_id: &str) -> Vec<u8> {
        match self {
            Self::Server => format!("{connector_id}\0server").into_bytes(),
            Self::User(user_id) => format!("{connector_id}\0user:{user_id}").into_bytes(),
        }
    }
}

/// Claims carried by a signed OAuth state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateClaims {
    /// The signed-in user returning from the service.
    pub user_id: i64,
    /// The connector being linked.
    pub connector_id: String,
    /// Expiry in Unix milliseconds.
    pub expires_ms: i64,
}

/// Claims carried by a signed lyrics choice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsClaims {
    /// Track the candidate was searched for.
    pub track_id: i64,
    /// Connector that returned the candidate.
    pub connector_id: String,
    /// Source-specific identifier of the candidate.
    pub remote_id: String,
    /// Expiry in Unix milliseconds.
    pub expires_ms: i64,
}

/// The server secret key, split into per-purpose subkeys.
#[derive(Clone)]
pub struct Secrets {
    credentials: [u8; KEY_BYTES],
    state: [u8; KEY_BYTES],
    lyrics: [u8; KEY_BYTES],
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secrets").finish_non_exhaustive()
    }
}

impl Secrets {
    /// Reads `CLAVESO_SECRET_KEY`, else `<data_dir>/secret.key`, generating it on first boot.
    #[tracing::instrument(skip_all, fields(path = %data_dir.join(KEY_FILE).display()))]
    pub fn load(data_dir: &Path) -> Result<Self, SecretsError> {
        if let Ok(value) = std::env::var("CLAVESO_SECRET_KEY")
            && !value.trim().is_empty()
        {
            let bytes = STANDARD
                .decode(value.trim())
                .map_err(|_| SecretsError::InvalidKey)?;
            return Self::from_key(&bytes);
        }
        let path = data_dir.join(KEY_FILE);
        let root = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                create_private_dir(data_dir)?;
                let generated = random_bytes(KEY_BYTES)?;
                let temporary = data_dir.join(format!("{KEY_FILE}.tmp"));
                match std::fs::remove_file(&temporary) {
                    Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                        return Err(err.into());
                    }
                    _ => {}
                }
                write_private(&temporary, &generated)?;
                std::fs::rename(&temporary, &path)?;
                #[cfg(unix)]
                std::fs::File::open(data_dir)?.sync_all()?;
                generated
            }
            Err(err) => return Err(err.into()),
        };
        Self::from_key(&root)
    }

    /// Builds from raw key material, for tests.
    pub fn from_key(root: &[u8]) -> Result<Self, SecretsError> {
        if root.len() != KEY_BYTES {
            return Err(SecretsError::InvalidKey);
        }
        let hkdf = Hkdf::<Sha256>::new(Some(b"claveso connector key"), root);
        let mut credentials = [0u8; KEY_BYTES];
        let mut state = [0u8; KEY_BYTES];
        let mut lyrics = [0u8; KEY_BYTES];
        hkdf.expand(CREDENTIALS_INFO, &mut credentials)
            .map_err(|_| SecretsError::InvalidKey)?;
        hkdf.expand(STATE_INFO, &mut state)
            .map_err(|_| SecretsError::InvalidKey)?;
        hkdf.expand(LYRICS_INFO, &mut lyrics)
            .map_err(|_| SecretsError::InvalidKey)?;
        Ok(Self {
            credentials,
            state,
            lyrics,
        })
    }

    /// Encrypts one value, bound to its connector and owner.
    pub fn encrypt(
        &self,
        plaintext: &[u8],
        connector_id: &str,
        owner: Owner,
    ) -> Result<Vec<u8>, SecretsError> {
        let cipher =
            Aes256Gcm::new_from_slice(&self.credentials).map_err(|_| SecretsError::Encrypt)?;
        let nonce_bytes = random_bytes(NONCE_BYTES)?;
        let nonce = nonce(nonce_bytes.as_slice())?;
        let aad = owner.associated_data(connector_id);
        let ciphertext = cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| SecretsError::Encrypt)?;
        let mut blob = Vec::with_capacity(1 + NONCE_BYTES + ciphertext.len());
        blob.push(VERSION);
        blob.extend_from_slice(&nonce_bytes);
        blob.extend_from_slice(&ciphertext);
        Ok(blob)
    }

    /// Decrypts one value, refusing a ciphertext moved to another connector or owner.
    pub fn decrypt(
        &self,
        blob: &[u8],
        connector_id: &str,
        owner: Owner,
    ) -> Result<Vec<u8>, SecretsError> {
        if blob.len() < 1 + NONCE_BYTES || blob[0] != VERSION {
            return Err(SecretsError::Decrypt);
        }
        let cipher =
            Aes256Gcm::new_from_slice(&self.credentials).map_err(|_| SecretsError::Decrypt)?;
        let nonce = nonce(&blob[1..=NONCE_BYTES])?;
        let aad = owner.associated_data(connector_id);
        cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: &blob[1 + NONCE_BYTES..],
                    aad: &aad,
                },
            )
            .map_err(|_| SecretsError::Decrypt)
    }

    /// Signs the state handed to an OAuth service.
    pub fn sign_state(&self, claims: &StateClaims) -> Result<String, SecretsError> {
        Self::sign(&self.state, claims).ok_or(SecretsError::InvalidState)
    }

    /// Verifies a state signature and its expiry.
    pub fn verify_state(&self, token: &str, now_ms: i64) -> Result<StateClaims, SecretsError> {
        let claims: StateClaims =
            Self::verify(&self.state, token).ok_or(SecretsError::InvalidState)?;
        if claims.expires_ms < now_ms {
            return Err(SecretsError::InvalidState);
        }
        Ok(claims)
    }

    /// Signs a lyrics choice returned by a search.
    pub fn sign_lyrics(&self, claims: &LyricsClaims) -> Result<String, SecretsError> {
        Self::sign(&self.lyrics, claims).ok_or(SecretsError::InvalidLyrics)
    }

    /// Verifies a lyrics choice and its expiry.
    pub fn verify_lyrics(&self, token: &str, now_ms: i64) -> Result<LyricsClaims, SecretsError> {
        let claims: LyricsClaims =
            Self::verify(&self.lyrics, token).ok_or(SecretsError::InvalidLyrics)?;
        if claims.expires_ms < now_ms {
            return Err(SecretsError::InvalidLyrics);
        }
        Ok(claims)
    }

    fn sign<T: Serialize>(key: &[u8; KEY_BYTES], claims: &T) -> Option<String> {
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).ok()?);
        let mut mac = Hmac::<Sha256>::new_from_slice(key).ok()?;
        mac.update(payload.as_bytes());
        let signature = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        Some(format!("{payload}.{signature}"))
    }

    fn verify<T: DeserializeOwned>(key: &[u8; KEY_BYTES], token: &str) -> Option<T> {
        let (payload, signature) = token.split_once('.')?;
        let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
        let mut mac = Hmac::<Sha256>::new_from_slice(key).ok()?;
        mac.update(payload.as_bytes());
        mac.verify_slice(&signature).ok()?;
        let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
        serde_json::from_slice(&bytes).ok()
    }
}

fn nonce(bytes: &[u8]) -> Result<Nonce<aes_gcm::aead::consts::U12>, SecretsError> {
    Nonce::try_from(bytes).map_err(|_| SecretsError::Decrypt)
}

fn random_bytes(len: usize) -> Result<Vec<u8>, SecretsError> {
    let mut bytes = vec![0u8; len];
    getrandom::fill(&mut bytes)?;
    Ok(bytes)
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;

    let mut file = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?
        }
        #[cfg(not(unix))]
        {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)?
        }
    };
    file.write_all(bytes)?;
    file.sync_all()
}

/// Path of the key file, for diagnostics.
pub fn key_path(data_dir: &Path) -> PathBuf {
    data_dir.join(KEY_FILE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secrets() -> Secrets {
        Secrets::from_key(&[7u8; KEY_BYTES]).unwrap()
    }

    #[test]
    fn ciphertext_is_bound_to_the_connector_and_owner() {
        let secrets = secrets();
        let blob = secrets.encrypt(b"token", "fake", Owner::User(1)).unwrap();
        assert_eq!(
            secrets.decrypt(&blob, "fake", Owner::User(1)).unwrap(),
            b"token"
        );
        assert!(secrets.decrypt(&blob, "other", Owner::User(1)).is_err());
        assert!(secrets.decrypt(&blob, "fake", Owner::User(2)).is_err());
        assert!(secrets.decrypt(&blob, "fake", Owner::Server).is_err());
    }

    #[test]
    fn a_generated_key_survives_an_interrupted_write_and_is_private() {
        let dir = crate::testing::TempDir::new();
        let data = dir.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let temporary = data.join("secret.key.tmp");
        std::fs::write(&temporary, b"half").unwrap();

        let first = Secrets::load(&data).unwrap();
        assert!(!temporary.exists());
        let key = std::fs::metadata(data.join(KEY_FILE)).unwrap();
        assert_eq!(key.len(), KEY_BYTES as u64);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(key.permissions().mode() & 0o777, 0o600);
        }
        let blob = first.encrypt(b"token", "fake", Owner::Server).unwrap();
        let again = Secrets::load(&data).unwrap();
        assert_eq!(
            again.decrypt(&blob, "fake", Owner::Server).unwrap(),
            b"token"
        );
    }

    #[test]
    fn another_key_cannot_decrypt() {
        let blob = secrets().encrypt(b"token", "fake", Owner::Server).unwrap();
        let other = Secrets::from_key(&[8u8; KEY_BYTES]).unwrap();
        assert!(other.decrypt(&blob, "fake", Owner::Server).is_err());
    }

    #[test]
    fn state_roundtrips_and_expires() {
        let secrets = secrets();
        let claims = StateClaims {
            user_id: 9,
            connector_id: "fake".to_owned(),
            expires_ms: 2_000,
        };
        let token = secrets.sign_state(&claims).unwrap();
        assert_eq!(secrets.verify_state(&token, 1_000).unwrap(), claims);
        assert!(secrets.verify_state(&token, 2_001).is_err());
        assert!(secrets.verify_state("tampered.token", 1_000).is_err());
    }
}
