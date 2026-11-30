use super::{AuthError, AuthService};
use crate::db::now_ms;
use sqlx_otel::QueryAnnotateExt as _;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserSummary {
    pub id: String,
    pub username: String,
    pub is_admin: bool,
    pub active_devices: i64,
}

impl AuthService {
    #[tracing::instrument(skip(self))]
    pub async fn list_users(&self) -> Result<Vec<UserSummary>, AuthError> {
        let rows = sqlx::query!(
            r#"SELECT u.id, u.username, u.is_admin AS "is_admin: bool",
                      COUNT(d.id) AS "active_devices!: i64"
               FROM users u
               LEFT JOIN devices d ON d.user_id = u.id AND d.revoked_at IS NULL
               GROUP BY u.id
               ORDER BY u.username"#,
        )
        .with_operation("SELECT", "users")
        .fetch_all(self.db.pool())
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| UserSummary {
                id: row.id,
                username: row.username,
                is_admin: row.is_admin,
                active_devices: row.active_devices,
            })
            .collect())
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn delete_user(&self, actor_id: &str, user_id: &str) -> Result<(), AuthError> {
        if actor_id == user_id {
            return Err(AuthError::CannotChangeSelf);
        }
        let deleted = sqlx::query!(
            "DELETE FROM users
             WHERE id = ?1
               AND (is_admin = 0 OR (SELECT COUNT(*) FROM users WHERE is_admin = 1) > 1)",
            user_id,
        )
        .with_operation("DELETE", "users")
        .execute(self.db.pool())
        .await?
        .rows_affected();
        if deleted == 0 {
            return Err(self.unchanged_reason(user_id).await?);
        }
        tracing::info!(%user_id, "user deleted");
        Ok(())
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn set_admin(
        &self,
        actor_id: &str,
        user_id: &str,
        is_admin: bool,
    ) -> Result<(), AuthError> {
        if actor_id == user_id {
            return Err(AuthError::CannotChangeSelf);
        }
        let now = now_ms();
        let updated = sqlx::query!(
            "UPDATE users SET is_admin = ?2, updated_at = ?3
             WHERE id = ?1
               AND (?2 OR is_admin = 0 OR (SELECT COUNT(*) FROM users WHERE is_admin = 1) > 1)",
            user_id,
            is_admin,
            now,
        )
        .with_operation("UPDATE", "users")
        .execute(self.db.pool())
        .await?
        .rows_affected();
        if updated == 0 {
            return Err(self.unchanged_reason(user_id).await?);
        }
        tracing::info!(%user_id, is_admin, "user role changed");
        Ok(())
    }

    async fn unchanged_reason(&self, user_id: &str) -> Result<AuthError, AuthError> {
        let exists = sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM users WHERE id = ?) AS "exists!: bool""#,
            user_id,
        )
        .with_operation("SELECT", "users")
        .fetch_one(self.db.pool())
        .await?;
        Ok(if exists {
            AuthError::LastAdmin
        } else {
            AuthError::UserNotFound
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AuthConfig;
    use crate::db::Database;

    async fn service() -> AuthService {
        AuthService::new(
            Database::open_in_memory().await.unwrap(),
            &AuthConfig::default(),
        )
    }

    #[tokio::test]
    async fn lists_users_with_active_device_counts() {
        let auth = service().await;
        auth.create_user("bob", "password", false).await.unwrap();
        auth.create_user("alice", "password", true).await.unwrap();
        auth.login("bob", "password", "phone").await.unwrap();
        let (_, laptop) = auth.login("bob", "password", "laptop").await.unwrap();
        auth.revoke_device(&laptop.user_id, &laptop.device_id)
            .await
            .unwrap();

        let users = auth.list_users().await.unwrap();
        let summary: Vec<_> = users
            .iter()
            .map(|u| (u.username.as_str(), u.is_admin, u.active_devices))
            .collect();
        assert_eq!(summary, [("alice", true, 0), ("bob", false, 1)]);
    }

    #[tokio::test]
    async fn admins_cannot_delete_or_demote_themselves() {
        let auth = service().await;
        let root = auth.create_user("root", "password", true).await.unwrap();
        auth.create_user("other", "password", true).await.unwrap();

        for result in [
            auth.delete_user(&root, &root).await,
            auth.set_admin(&root, &root, false).await,
        ] {
            assert!(
                matches!(result, Err(AuthError::CannotChangeSelf)),
                "{result:?}"
            );
        }
    }

    #[tokio::test]
    async fn the_last_admin_cannot_be_removed() {
        let auth = service().await;
        let root = auth.create_user("root", "password", true).await.unwrap();
        // A stale actor, e.g. an admin demoted after their request was authenticated.
        let actor = auth.create_user("actor", "password", false).await.unwrap();

        assert!(matches!(
            auth.set_admin(&actor, &root, false).await,
            Err(AuthError::LastAdmin)
        ));
        assert!(matches!(
            auth.delete_user(&actor, &root).await,
            Err(AuthError::LastAdmin)
        ));
        assert_eq!(auth.list_users().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn promote_demote_and_delete() {
        let auth = service().await;
        let root = auth.create_user("root", "password", true).await.unwrap();
        let bob = auth.create_user("bob", "password", false).await.unwrap();

        auth.set_admin(&root, &bob, true).await.unwrap();
        auth.set_admin(&root, &bob, false).await.unwrap();
        auth.login("bob", "password", "phone").await.unwrap();
        auth.delete_user(&root, &bob).await.unwrap();

        let users = auth.list_users().await.unwrap();
        assert_eq!(users.len(), 1);
        assert!(matches!(
            auth.delete_user(&root, &bob).await,
            Err(AuthError::UserNotFound)
        ));
        assert!(matches!(
            auth.set_admin(&root, &bob, true).await,
            Err(AuthError::UserNotFound)
        ));
    }
}
