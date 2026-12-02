mod admin;
pub mod password;
pub mod token;
mod users;

pub use admin::{AdminSessionLimits, AdminUser};
pub use users::UserSummary;

use std::num::NonZeroUsize;
use std::sync::Arc;

use thiserror::Error;
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::config::AuthConfig;
use crate::db::{Database, now_ms};
use sqlx_otel::QueryAnnotateExt as _;

const LAST_SEEN_RESOLUTION_MS: i64 = 5 * 60 * 1000;

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("invalid username or password")]
    InvalidCredentials,

    #[error("missing, malformed or revoked token")]
    InvalidToken,

    #[error("username must not be empty")]
    EmptyUsername,

    #[error("password must be at least {0} characters")]
    PasswordTooShort(usize),

    #[error("setup is already complete")]
    SetupComplete,

    #[error("invalid setup code")]
    InvalidSetupCode,

    #[error("you cannot delete or demote yourself")]
    CannotChangeSelf,

    #[error("the last admin cannot be deleted or demoted")]
    LastAdmin,

    #[error("user not found")]
    UserNotFound,

    #[error("username {0:?} is already taken")]
    UsernameTaken(String),

    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error(transparent)]
    Clock(#[from] crate::db::ClockMovedBack),

    #[error("password hashing failed: {0}")]
    Hashing(String),

    #[error("random number generator failed: {0}")]
    Random(#[from] getrandom::Error),

    #[error("password hashing task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthUser {
    pub user_id: i64,
    pub username: String,
    pub is_admin: bool,
    pub device_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceSummary {
    pub id: i64,
    pub name: String,
    pub created_at: i64,
    pub last_seen_at: Option<i64>,
}

fn valid_username(username: &str) -> Result<&str, AuthError> {
    let username = username.trim();
    if username.is_empty() {
        return Err(AuthError::EmptyUsername);
    }
    Ok(username)
}

struct Credentials {
    id: i64,
    username: String,
    is_admin: bool,
    password_hash: String,
}

#[derive(Debug, Clone)]
pub struct AuthService {
    db: Database,
    admin_sessions: AdminSessionLimits,
    min_password_chars: usize,
    setup_code: Arc<str>,
    /// Argon2 takes ~19 MiB per run.
    hashing_permits: Arc<Semaphore>,
}

impl AuthService {
    #[must_use]
    pub fn new(db: Database, config: &AuthConfig) -> Self {
        let permits = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
        Self {
            db,
            admin_sessions: config.admin_session_limits(),
            min_password_chars: usize::try_from(config.min_password_chars.get())
                .unwrap_or(usize::MAX),
            setup_code: Uuid::new_v4().simple().to_string().into(),
            hashing_permits: Arc::new(Semaphore::new(permits)),
        }
    }

    #[must_use]
    pub fn min_password_chars(&self) -> usize {
        self.min_password_chars
    }

    #[tracing::instrument(skip(self, password), err(level = "info"))]
    pub async fn create_user(
        &self,
        username: &str,
        password: &str,
        is_admin: bool,
    ) -> Result<i64, AuthError> {
        let (username, password_hash) = self.prepare_user(username, password).await?;
        let id = self.db.new_id()?;
        let now = now_ms();
        let result = sqlx::query!(
            "INSERT INTO users (id, username, password_hash, is_admin, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?)",
            id,
            username,
            password_hash,
            is_admin,
            now,
            now,
        )
        .with_operation("INSERT", "users")
        .execute(self.db.pool())
        .await;

        match result {
            Ok(_) => Ok(id),
            Err(sqlx::Error::Database(err)) if err.is_unique_violation() => {
                Err(AuthError::UsernameTaken(username.to_owned()))
            }
            Err(err) => Err(err.into()),
        }
    }

    async fn prepare_user<'a>(
        &self,
        username: &'a str,
        password: &str,
    ) -> Result<(&'a str, String), AuthError> {
        let username = valid_username(username)?;
        Ok((username, self.hash_new_password(password).await?))
    }

    async fn hash_new_password(&self, password: &str) -> Result<String, AuthError> {
        if password.chars().count() < self.min_password_chars {
            return Err(AuthError::PasswordTooShort(self.min_password_chars));
        }
        let password = password.to_owned();
        self.hashing(move || password::hash(&password))
            .await?
            .map_err(|err| AuthError::Hashing(err.to_string()))
    }

    /// Unknown users cost the same Argon2 run as wrong passwords.
    #[tracing::instrument(skip(self, password))]
    async fn verify_credentials(
        &self,
        username: &str,
        password: &str,
    ) -> Result<Credentials, AuthError> {
        let user = sqlx::query!(
            r#"SELECT id AS "id", username, password_hash, is_admin AS "is_admin: bool"
               FROM users WHERE username = ?"#,
            username,
        )
        .with_operation("SELECT", "users")
        .fetch_optional(self.db.pool())
        .await?;

        let stored_hash = user
            .as_ref()
            .map_or(password::DUMMY_HASH, |u| u.password_hash.as_str())
            .to_owned();
        let password = password.to_owned();
        let matches = self
            .hashing(move || password::verify(&password, &stored_hash))
            .await?;
        match user {
            Some(user) if matches => Ok(Credentials {
                id: user.id,
                username: user.username,
                is_admin: user.is_admin,
                password_hash: user.password_hash,
            }),
            _ => Err(AuthError::InvalidCredentials),
        }
    }

    #[tracing::instrument(skip(self, password), err(level = "info"))]
    pub async fn login(
        &self,
        username: &str,
        password: &str,
        device_name: &str,
    ) -> Result<(String, AuthUser), AuthError> {
        let user = self.verify_credentials(username, password).await?;
        let token = token::generate()?;
        let token_hash = token::digest(&token);
        let token_hash = token_hash.as_slice();
        let device_id = self.db.new_id()?;
        let now = now_ms();
        // A password change during the Argon2 run must not leave this token alive.
        let inserted = sqlx::query!(
            "INSERT INTO devices (id, user_id, name, token_hash, created_at, last_seen_at)
             SELECT ?1, id, ?2, ?3, ?4, ?4 FROM users WHERE id = ?5 AND password_hash = ?6",
            device_id,
            device_name,
            token_hash,
            now,
            user.id,
            user.password_hash,
        )
        .with_operation("INSERT", "devices")
        .execute(self.db.pool())
        .await?
        .rows_affected();
        if inserted == 0 {
            return Err(AuthError::InvalidCredentials);
        }

        tracing::info!(user_id = %user.id, %device_id, "device token issued");
        Ok((
            token,
            AuthUser {
                user_id: user.id,
                username: user.username,
                is_admin: user.is_admin,
                device_id,
            },
        ))
    }

    #[tracing::instrument(skip_all, fields(user_id, device_id), err(level = "info"))]
    pub async fn authenticate(&self, token: &str) -> Result<AuthUser, AuthError> {
        if !token::is_well_formed(token) {
            return Err(AuthError::InvalidToken);
        }
        let token_hash = token::digest(token);
        let token_hash = token_hash.as_slice();

        let row = sqlx::query!(
            r#"SELECT d.id AS "device_id!", d.last_seen_at,
                      u.id AS "user_id!", u.username AS "username!",
                      u.is_admin AS "is_admin!: bool"
               FROM devices d
               JOIN users u ON u.id = d.user_id
               WHERE d.token_hash = ? AND d.revoked_at IS NULL"#,
            token_hash,
        )
        .with_operation("SELECT", "devices")
        .fetch_optional(self.db.pool())
        .await?
        .ok_or(AuthError::InvalidToken)?;
        let span = tracing::Span::current();
        span.record("user_id", tracing::field::display(row.user_id));
        span.record("device_id", tracing::field::display(row.device_id));

        let now = now_ms();
        if row
            .last_seen_at
            .is_none_or(|seen| now - seen >= LAST_SEEN_RESOLUTION_MS)
        {
            sqlx::query!(
                "UPDATE devices SET last_seen_at = ? WHERE id = ?",
                now,
                row.device_id,
            )
            .with_operation("UPDATE", "devices")
            .execute(self.db.pool())
            .await?;
        }

        Ok(AuthUser {
            user_id: row.user_id,
            username: row.username,
            is_admin: row.is_admin,
            device_id: row.device_id,
        })
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn devices(&self, user_id: i64) -> Result<Vec<DeviceSummary>, AuthError> {
        Ok(sqlx::query_as!(
            DeviceSummary,
            r#"SELECT id AS "id!", name, created_at, last_seen_at FROM devices
               WHERE user_id = ? AND revoked_at IS NULL
               ORDER BY COALESCE(last_seen_at, created_at) DESC"#,
            user_id,
        )
        .with_operation("SELECT", "devices")
        .fetch_all(self.db.pool())
        .await?)
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn revoke_device(&self, user_id: i64, device_id: i64) -> Result<bool, AuthError> {
        let now = now_ms();
        let result = sqlx::query!(
            "UPDATE devices SET revoked_at = ?
             WHERE id = ? AND user_id = ? AND revoked_at IS NULL",
            now,
            device_id,
            user_id,
        )
        .with_operation("UPDATE", "devices")
        .execute(self.db.pool())
        .await?;
        Ok(result.rows_affected() == 1)
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn device_active(&self, device_id: i64) -> Result<bool, AuthError> {
        Ok(sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM devices WHERE id = ? AND revoked_at IS NULL)
               AS "active!: bool""#,
            device_id,
        )
        .with_operation("SELECT", "devices")
        .fetch_one(self.db.pool())
        .await?)
    }

    #[tracing::instrument(name = "argon2", skip_all, fields(queue_wait_ms))]
    async fn hashing<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, AuthError> {
        let queued = std::time::Instant::now();
        let permit = Arc::clone(&self.hashing_permits)
            .acquire_owned()
            .await
            .map_err(|err| AuthError::Hashing(err.to_string()))?;
        let span = tracing::Span::current();
        span.record(
            "queue_wait_ms",
            u64::try_from(queued.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        // Held until the hash ends, even if the request is dropped.
        Ok(tokio::task::spawn_blocking(move || {
            let _permit = permit;
            span.in_scope(work)
        })
        .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn service() -> AuthService {
        AuthService::new(
            Database::open_in_memory().await.unwrap(),
            &AuthConfig::default(),
        )
    }

    #[tokio::test]
    async fn login_issues_a_token_that_authenticates() {
        let auth = service().await;
        let user_id = auth.create_user("Alice", "s3cret!!", true).await.unwrap();

        let (token, user) = auth.login("alice", "s3cret!!", "phone").await.unwrap();
        assert_eq!(user.user_id, user_id);
        assert_eq!(user.username, "Alice");
        assert!(user.is_admin);

        assert_eq!(auth.authenticate(&token).await.unwrap(), user);
    }

    #[tokio::test]
    async fn rejects_wrong_password_and_unknown_user_alike() {
        let auth = service().await;
        auth.create_user("alice", "s3cret!!", false).await.unwrap();

        for (username, password) in [("alice", "wrong"), ("bob", "s3cret!!")] {
            let err = auth.login(username, password, "phone").await.unwrap_err();
            assert!(matches!(err, AuthError::InvalidCredentials), "{err}");
        }
    }

    #[tokio::test]
    async fn duplicate_usernames_are_reported() {
        let auth = service().await;
        auth.create_user("alice", "password-a", false)
            .await
            .unwrap();

        let err = auth
            .create_user("ALICE", "password-b", false)
            .await
            .unwrap_err();
        assert!(matches!(err, AuthError::UsernameTaken(_)), "{err}");
    }

    #[tokio::test]
    async fn usernames_are_trimmed_and_must_not_be_empty() {
        let auth = service().await;
        auth.create_user(" bob ", "password", false).await.unwrap();
        let (_, user) = auth.login("bob", "password", "phone").await.unwrap();
        assert_eq!(user.username, "bob");

        let err = auth
            .create_user("   ", "password", false)
            .await
            .unwrap_err();
        assert!(matches!(err, AuthError::EmptyUsername), "{err}");
    }

    #[tokio::test]
    async fn passwords_have_a_minimum_length() {
        let auth = service().await;
        let err = auth.create_user("bob", "1234567", false).await.unwrap_err();
        assert!(matches!(err, AuthError::PasswordTooShort(8)), "{err}");
        auth.create_user("bob", "12345678", false).await.unwrap();

        let config = AuthConfig {
            min_password_chars: std::num::NonZeroU32::MIN,
            ..AuthConfig::default()
        };
        let lax = AuthService::new(Database::open_in_memory().await.unwrap(), &config);
        lax.create_user("carol", "x", false).await.unwrap();
    }

    #[tokio::test]
    async fn stores_only_the_token_digest() {
        let auth = service().await;
        auth.create_user("alice", "s3cret!!", false).await.unwrap();
        let (token, _) = auth.login("alice", "s3cret!!", "phone").await.unwrap();

        let stored: Vec<u8> = sqlx::query_scalar("SELECT token_hash FROM devices")
            .fetch_one(auth.db.pool())
            .await
            .unwrap();
        assert_eq!(stored, token::digest(&token));
    }

    #[tokio::test]
    async fn revoking_a_device_invalidates_only_its_token() {
        let auth = service().await;
        auth.create_user("alice", "s3cret!!", false).await.unwrap();
        let (phone, phone_user) = auth.login("alice", "s3cret!!", "phone").await.unwrap();
        let (laptop, _) = auth.login("alice", "s3cret!!", "laptop").await.unwrap();

        assert!(
            auth.revoke_device(phone_user.user_id, phone_user.device_id)
                .await
                .unwrap()
        );
        assert!(
            !auth
                .revoke_device(phone_user.user_id, phone_user.device_id)
                .await
                .unwrap()
        );

        assert!(matches!(
            auth.authenticate(&phone).await,
            Err(AuthError::InvalidToken)
        ));
        assert!(auth.authenticate(&laptop).await.is_ok());
    }

    #[tokio::test]
    async fn users_cannot_revoke_other_users_devices() {
        let auth = service().await;
        let alice_id = auth
            .create_user("alice", "password-a", false)
            .await
            .unwrap();
        auth.create_user("bob", "password-b", false).await.unwrap();
        let (bob_token, bob) = auth.login("bob", "password-b", "phone").await.unwrap();

        assert!(!auth.revoke_device(alice_id, bob.device_id).await.unwrap());
        assert!(auth.authenticate(&bob_token).await.is_ok());
    }

    #[tokio::test]
    async fn rejects_malformed_and_unknown_tokens() {
        let auth = service().await;
        let unknown = token::generate().unwrap();

        for candidate in ["", "Bearer x", unknown.as_str()] {
            assert!(matches!(
                auth.authenticate(candidate).await,
                Err(AuthError::InvalidToken)
            ));
        }
    }
}
