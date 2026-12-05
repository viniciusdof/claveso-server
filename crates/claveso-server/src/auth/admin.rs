use std::time::Duration;

use super::{AuthError, AuthService, token};
use crate::db::now_ms;
use sqlx_otel::QueryAnnotateExt as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdminSignInLimits {
    pub idle: Duration,
    pub max: Duration,
}

impl AdminSignInLimits {
    fn ms(duration: Duration) -> i64 {
        i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminSignInSummary {
    pub id: i64,
    pub created_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminUser {
    pub user_id: i64,
    pub username: String,
    pub theme: Option<String>,
    pub shortcuts: bool,
}

impl AuthService {
    #[tracing::instrument(skip(self))]
    pub async fn has_users(&self) -> Result<bool, AuthError> {
        Ok(
            sqlx::query_scalar!(r#"SELECT EXISTS (SELECT 1 FROM users) AS "exists!: bool""#)
                .with_operation("SELECT", "users")
                .fetch_one(self.db.pool())
                .await?,
        )
    }

    /// Proves the admin setting up can read the server log.
    #[must_use]
    pub fn setup_code(&self) -> &str {
        &self.setup_code
    }

    #[tracing::instrument(skip(self, setup_code, password), err(level = "info"))]
    pub async fn create_first_admin(
        &self,
        setup_code: &str,
        username: &str,
        password: &str,
    ) -> Result<AdminUser, AuthError> {
        if self.has_users().await? {
            return Err(AuthError::SetupComplete);
        }
        // Digests compare in constant time with respect to the code itself.
        if token::digest(setup_code.trim()) != token::digest(&self.setup_code) {
            return Err(AuthError::InvalidSetupCode);
        }
        let (username, password_hash) = self.prepare_user(username, password).await?;

        let id = self.db.new_id()?;
        let now = now_ms();
        let inserted = sqlx::query!(
            "INSERT INTO users (id, username, password_hash, is_admin, created_at, updated_at)
             SELECT ?, ?, ?, 1, ?, ?
             WHERE NOT EXISTS (SELECT 1 FROM users)",
            id,
            username,
            password_hash,
            now,
            now,
        )
        .with_operation("INSERT", "users")
        .execute(self.db.pool())
        .await?
        .rows_affected();
        if inserted == 0 {
            return Err(AuthError::SetupComplete);
        }

        tracing::info!(user_id = %id, "initial admin created");
        Ok(AdminUser {
            user_id: id,
            username: username.to_owned(),
            theme: None,
            shortcuts: true,
        })
    }

    /// Non-admins get the same error as a wrong password.
    #[tracing::instrument(skip(self, password), err(level = "info"))]
    pub async fn admin_sign_in(
        &self,
        username: &str,
        password: &str,
    ) -> Result<(String, AdminUser), AuthError> {
        let user = self.verify_credentials(username, password).await?;
        if !user.is_admin {
            return Err(AuthError::WrongCredentials);
        }
        let token = self
            .open_admin_sign_in(user.id, Some(&user.password_hash))
            .await?;
        let user = AdminUser {
            user_id: user.id,
            username: user.username,
            theme: None,
            shortcuts: true,
        };
        Ok((token, user))
    }

    pub async fn start_admin_sign_in(&self, user: &AdminUser) -> Result<String, AuthError> {
        self.open_admin_sign_in(user.user_id, None).await
    }

    /// With `verified_hash`, fails if the password changed since it was checked.
    #[tracing::instrument(skip(self, verified_hash))]
    async fn open_admin_sign_in(
        &self,
        user_id: i64,
        verified_hash: Option<&str>,
    ) -> Result<String, AuthError> {
        let now = now_ms();
        let token = token::generate()?;
        let token_hash = token::digest(&token);
        let token_hash = token_hash.as_slice();
        let id = self.db.new_id()?;
        let limits = self.admin_sign_in_limits();
        let expires_at = now.saturating_add(AdminSignInLimits::ms(limits.idle.min(limits.max)));
        let inserted = sqlx::query!(
            "INSERT INTO admin_sign_ins (id, user_id, token_hash, created_at, expires_at)
             SELECT ?1, id, ?2, ?3, ?4 FROM users
             WHERE id = ?5 AND (?6 IS NULL OR password_hash = ?6)",
            id,
            token_hash,
            now,
            expires_at,
            user_id,
            verified_hash,
        )
        .with_operation("INSERT", "admin_sign_ins")
        .execute(self.db.pool())
        .await?
        .rows_affected();
        if inserted == 0 {
            return Err(AuthError::WrongCredentials);
        }
        Ok(token)
    }

    /// Extends the idle deadline, capped at the absolute one.
    #[tracing::instrument(skip_all, fields(user_id), err(level = "info"))]
    pub async fn authenticate_admin_sign_in(&self, token: &str) -> Result<AdminUser, AuthError> {
        if !token::is_well_formed(token) {
            return Err(AuthError::InvalidToken);
        }
        let token_hash = token::digest(token);
        let token_hash = token_hash.as_slice();
        let now = now_ms();
        let limits = self.admin_sign_in_limits();
        let idle_ms = AdminSignInLimits::ms(limits.idle);
        let max_ms = AdminSignInLimits::ms(limits.max);

        let row = sqlx::query!(
            r#"SELECT s.id AS "session_id!", u.id AS "user_id!", u.username AS "username!",
                      u.admin_theme, u.admin_shortcuts AS "admin_shortcuts!: bool"
               FROM admin_sign_ins s
               JOIN users u ON u.id = s.user_id
               WHERE s.token_hash = ?1 AND s.expires_at > ?2 AND s.created_at + ?3 > ?2
                 AND u.is_admin = 1"#,
            token_hash,
            now,
            max_ms,
        )
        .with_operation("SELECT", "admin_sign_ins")
        .fetch_optional(self.db.pool())
        .await?
        .ok_or(AuthError::InvalidToken)?;
        tracing::Span::current().record("user_id", tracing::field::display(row.user_id));

        let renewed_until = now.saturating_add(idle_ms);
        sqlx::query!(
            "UPDATE admin_sign_ins SET expires_at = MIN(?1, created_at + ?2) WHERE id = ?3",
            renewed_until,
            max_ms,
            row.session_id,
        )
        .with_operation("UPDATE", "admin_sign_ins")
        .execute(self.db.pool())
        .await?;

        Ok(AdminUser {
            user_id: row.user_id,
            username: row.username,
            theme: row.admin_theme,
            shortcuts: row.admin_shortcuts,
        })
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn set_admin_preferences(
        &self,
        user_id: i64,
        theme: Option<&str>,
        shortcuts: bool,
    ) -> Result<(), AuthError> {
        let updated = sqlx::query!(
            "UPDATE users SET admin_theme = ?, admin_shortcuts = ? WHERE id = ?",
            theme,
            shortcuts,
            user_id,
        )
        .with_operation("UPDATE", "users")
        .execute(self.db.pool())
        .await?
        .rows_affected();
        if updated == 0 {
            return Err(AuthError::UserNotFound);
        }
        Ok(())
    }

    /// Returns how many were removed.
    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn purge_expired_admin_sign_ins(&self) -> Result<u64, AuthError> {
        let now = now_ms();
        let max_ms = AdminSignInLimits::ms(self.admin_sign_in_limits().max);
        Ok(sqlx::query!(
            "DELETE FROM admin_sign_ins WHERE expires_at <= ?1 OR created_at + ?2 <= ?1",
            now,
            max_ms,
        )
        .with_operation("DELETE", "admin_sign_ins")
        .execute(self.db.pool())
        .await?
        .rows_affected())
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn admin_sign_ins(&self, user_id: i64) -> Result<Vec<AdminSignInSummary>, AuthError> {
        let now = now_ms();
        let max_ms = AdminSignInLimits::ms(self.admin_sign_in_limits().max);
        Ok(sqlx::query_as!(
            AdminSignInSummary,
            r#"SELECT id AS "id!", created_at, expires_at FROM admin_sign_ins
               WHERE user_id = ?1 AND expires_at > ?2 AND created_at + ?3 > ?2
               ORDER BY created_at DESC"#,
            user_id,
            now,
            max_ms,
        )
        .with_operation("SELECT", "admin_sign_ins")
        .fetch_all(self.db.pool())
        .await?)
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn end_admin_sign_in_by_id(
        &self,
        user_id: i64,
        session_id: i64,
    ) -> Result<bool, AuthError> {
        let deleted = sqlx::query!(
            "DELETE FROM admin_sign_ins WHERE id = ? AND user_id = ?",
            session_id,
            user_id,
        )
        .with_operation("DELETE", "admin_sign_ins")
        .execute(self.db.pool())
        .await?
        .rows_affected();
        Ok(deleted == 1)
    }

    #[tracing::instrument(skip_all)]
    pub async fn end_admin_sign_in(&self, token: &str) -> Result<(), AuthError> {
        let token_hash = token::digest(token);
        let token_hash = token_hash.as_slice();
        sqlx::query!(
            "DELETE FROM admin_sign_ins WHERE token_hash = ?",
            token_hash
        )
        .with_operation("DELETE", "admin_sign_ins")
        .execute(self.db.pool())
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::AuthSettings;

    use crate::auth::tests::service;

    async fn expires_at(auth: &AuthService) -> i64 {
        sqlx::query_scalar("SELECT expires_at FROM admin_sign_ins")
            .fetch_one(auth.db.pool())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn activity_extends_the_idle_deadline_up_to_the_absolute_limit() {
        let auth = service().await;
        let admin = auth
            .create_first_admin(auth.setup_code(), "root", "password")
            .await
            .unwrap();
        let token = auth.start_admin_sign_in(&admin).await.unwrap();
        let limits = AuthSettings::default().admin_sign_in_limits();
        let idle_ms = AdminSignInLimits::ms(limits.idle);
        let max_ms = AdminSignInLimits::ms(limits.max);

        let soon = now_ms() + 1_000;
        sqlx::query("UPDATE admin_sign_ins SET expires_at = ?")
            .bind(soon)
            .execute(auth.db.pool())
            .await
            .unwrap();
        auth.authenticate_admin_sign_in(&token).await.unwrap();
        assert!(expires_at(&auth).await >= soon - 1_000 + idle_ms);

        let created_at = now_ms() - max_ms + 60_000;
        sqlx::query("UPDATE admin_sign_ins SET created_at = ?")
            .bind(created_at)
            .execute(auth.db.pool())
            .await
            .unwrap();
        auth.authenticate_admin_sign_in(&token).await.unwrap();
        assert_eq!(expires_at(&auth).await, created_at + max_ms);

        sqlx::query("UPDATE admin_sign_ins SET created_at = ?, expires_at = ?")
            .bind(now_ms() - max_ms)
            .bind(now_ms() + idle_ms)
            .execute(auth.db.pool())
            .await
            .unwrap();
        assert!(auth.authenticate_admin_sign_in(&token).await.is_err());
    }

    #[tokio::test]
    async fn first_admin_can_only_be_created_once() {
        let auth = service().await;
        assert!(!auth.has_users().await.unwrap());

        let admin = auth
            .create_first_admin(auth.setup_code(), " root ", "password")
            .await
            .unwrap();
        assert_eq!(admin.username, "root");
        assert!(auth.has_users().await.unwrap());

        let err = auth
            .create_first_admin(auth.setup_code(), "other", "password")
            .await
            .unwrap_err();
        assert!(matches!(err, AuthError::SetupComplete), "{err}");
    }

    #[tokio::test]
    async fn setup_requires_the_logged_code() {
        let auth = service().await;
        let err = auth
            .create_first_admin("wrong", "root", "password")
            .await
            .unwrap_err();
        assert!(matches!(err, AuthError::InvalidSetupCode), "{err}");
        assert!(!auth.has_users().await.unwrap());

        let padded = format!(" {} ", auth.setup_code());
        auth.create_first_admin(&padded, "root", "password")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn concurrent_setups_create_exactly_one_admin() {
        let auth = service().await;
        let code = auth.setup_code();
        let (a, b) = tokio::join!(
            auth.create_first_admin(code, "a", "password"),
            auth.create_first_admin(code, "b", "password"),
        );

        assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
        let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
            .fetch_one(auth.db.pool())
            .await
            .unwrap();
        assert_eq!(users, 1);
    }

    #[tokio::test]
    async fn admin_sign_in_rejects_non_admins_like_wrong_passwords() {
        let auth = service().await;
        auth.create_user("alice", "password", false).await.unwrap();

        let err = auth.admin_sign_in("alice", "password").await.unwrap_err();
        assert!(matches!(err, AuthError::WrongCredentials), "{err}");
    }

    #[tokio::test]
    async fn sessions_authenticate_until_ended_expired_or_demoted() {
        let auth = service().await;
        let admin = auth
            .create_first_admin(auth.setup_code(), "root", "password")
            .await
            .unwrap();

        let (token, user) = auth.admin_sign_in("root", "password").await.unwrap();
        assert_eq!(user, admin);
        assert_eq!(
            auth.authenticate_admin_sign_in(&token).await.unwrap(),
            admin
        );
        auth.end_admin_sign_in(&token).await.unwrap();
        assert!(auth.authenticate_admin_sign_in(&token).await.is_err());

        let expired = auth.start_admin_sign_in(&admin).await.unwrap();
        sqlx::query("UPDATE admin_sign_ins SET expires_at = 0")
            .execute(auth.db.pool())
            .await
            .unwrap();
        assert!(auth.authenticate_admin_sign_in(&expired).await.is_err());

        let demoted = auth.start_admin_sign_in(&admin).await.unwrap();
        sqlx::query("UPDATE users SET is_admin = 0")
            .execute(auth.db.pool())
            .await
            .unwrap();
        assert!(auth.authenticate_admin_sign_in(&demoted).await.is_err());
    }

    #[tokio::test]
    async fn purging_removes_only_expired_sessions() {
        let auth = service().await;
        let admin = auth
            .create_first_admin(auth.setup_code(), "root", "password")
            .await
            .unwrap();
        let idle = auth.start_admin_sign_in(&admin).await.unwrap();
        let too_old = auth.start_admin_sign_in(&admin).await.unwrap();
        let alive = auth.start_admin_sign_in(&admin).await.unwrap();
        let hash = |token: &str| token::digest(token).to_vec();
        sqlx::query("UPDATE admin_sign_ins SET expires_at = 0 WHERE token_hash = ?")
            .bind(hash(&idle))
            .execute(auth.db.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE admin_sign_ins SET created_at = 0 WHERE token_hash = ?")
            .bind(hash(&too_old))
            .execute(auth.db.pool())
            .await
            .unwrap();

        assert_eq!(auth.purge_expired_admin_sign_ins().await.unwrap(), 2);
        assert!(auth.authenticate_admin_sign_in(&alive).await.is_ok());
        assert_eq!(auth.purge_expired_admin_sign_ins().await.unwrap(), 0);
    }
}
