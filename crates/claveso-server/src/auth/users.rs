use super::{AuthError, AuthService, valid_device_name, valid_username};
use crate::db::now_ms;
use sqlx_otel::QueryAnnotateExt as _;

/// What a password change leaves signed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    Nothing,
    Device(i64),
    WebSignIn(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserSummary {
    pub id: i64,
    pub username: String,
    pub is_admin: bool,
    pub active_devices: i64,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewDevice {
    pub username: String,
    pub name: String,
    pub created_at: i64,
}

impl AuthService {
    /// The CLI has no actor to authorize; it resolves a name before resetting.
    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn find_by_username(&self, username: &str) -> Result<(i64, bool), AuthError> {
        let user = sqlx::query!(
            r#"SELECT id AS "id", is_admin AS "is_admin: bool"
               FROM users WHERE username = ?"#,
            username.trim(),
        )
        .with_operation("SELECT", "users")
        .fetch_optional(self.db.pool())
        .await?
        .ok_or(AuthError::UserNotFound)?;
        Ok((user.id, user.is_admin))
    }

    #[tracing::instrument(skip(self))]
    pub async fn list_users(&self) -> Result<Vec<UserSummary>, AuthError> {
        let rows = sqlx::query!(
            r#"SELECT u.id AS "id", u.username, u.is_admin AS "is_admin: bool",
                      u.created_at, COUNT(d.id) AS "active_devices!: i64"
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
                created_at: row.created_at,
            })
            .collect())
    }

    #[tracing::instrument(skip(self))]
    pub async fn recent_devices(&self, limit: i64) -> Result<Vec<NewDevice>, AuthError> {
        let rows = sqlx::query!(
            r#"SELECT u.username, d.name, d.created_at
               FROM devices d JOIN users u ON u.id = d.user_id
               ORDER BY d.created_at DESC LIMIT ?"#,
            limit,
        )
        .with_operation("SELECT", "devices")
        .fetch_all(self.db.pool())
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| NewDevice {
                username: row.username,
                name: row.name,
                created_at: row.created_at,
            })
            .collect())
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn delete_user(&self, actor_id: i64, user_id: i64) -> Result<(), AuthError> {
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
        actor_id: i64,
        user_id: i64,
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

    /// Signs the user out everywhere except what `keep` names.
    #[tracing::instrument(skip(self, password), err(level = "info"))]
    pub async fn set_password(
        &self,
        user_id: i64,
        password: &str,
        keep: Keep,
    ) -> Result<(), AuthError> {
        let (keep_device, keep_sign_in) = match keep {
            Keep::Nothing => (None, None),
            Keep::Device(id) => (Some(id), None),
            Keep::WebSignIn(id) => (None, Some(id)),
        };
        let password_hash = self.hash_new_password(password).await?;
        let now = now_ms();
        let mut tx = self.db.begin_write().await?;
        let updated = sqlx::query!(
            "UPDATE users SET password_hash = ?, updated_at = ? WHERE id = ?",
            password_hash,
            now,
            user_id,
        )
        .with_operation("UPDATE", "users")
        .execute(&mut tx)
        .await?
        .rows_affected();
        if updated == 0 {
            return Err(AuthError::UserNotFound);
        }
        sqlx::query!(
            "UPDATE devices SET revoked_at = ?
             WHERE user_id = ? AND revoked_at IS NULL AND id IS NOT ?",
            now,
            user_id,
            keep_device,
        )
        .with_operation("UPDATE", "devices")
        .execute(&mut tx)
        .await?;
        sqlx::query!(
            "DELETE FROM web_sign_ins WHERE user_id = ? AND id IS NOT ?",
            user_id,
            keep_sign_in,
        )
        .with_operation("DELETE", "web_sign_ins")
        .execute(&mut tx)
        .await?;
        tx.commit().await?;
        tracing::info!(%user_id, "password changed");
        Ok(())
    }

    /// `username` is checked against `current`, so it must be the user's own.
    #[tracing::instrument(skip(self, current, new), err(level = "info"))]
    pub async fn change_password(
        &self,
        user_id: i64,
        username: &str,
        current: &str,
        new: &str,
        keep: Keep,
    ) -> Result<(), AuthError> {
        let verified = self.verify_credentials(username, current).await?;
        if verified.id != user_id {
            return Err(AuthError::WrongCredentials);
        }
        self.set_password(user_id, new, keep).await
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn rename_device(
        &self,
        user_id: i64,
        device_id: i64,
        name: &str,
    ) -> Result<Option<String>, AuthError> {
        let name = valid_device_name(name)?;
        let renamed = sqlx::query!(
            "UPDATE devices SET name = ? WHERE id = ? AND user_id = ? AND revoked_at IS NULL",
            name,
            device_id,
            user_id,
        )
        .with_operation("UPDATE", "devices")
        .execute(self.db.pool())
        .await?
        .rows_affected();
        Ok((renamed == 1).then(|| name.to_owned()))
    }

    #[tracing::instrument(skip(self), err(level = "info"))]
    pub async fn rename_user(&self, user_id: i64, username: &str) -> Result<String, AuthError> {
        let username = valid_username(username)?;
        let now = now_ms();
        let result = sqlx::query!(
            "UPDATE users SET username = ?, updated_at = ? WHERE id = ?",
            username,
            now,
            user_id,
        )
        .with_operation("UPDATE", "users")
        .execute(self.db.pool())
        .await;
        match result {
            Ok(done) if done.rows_affected() == 1 => Ok(username.to_owned()),
            Ok(_) => Err(AuthError::UserNotFound),
            Err(sqlx::Error::Database(err)) if err.is_unique_violation() => {
                Err(AuthError::UsernameTaken(username.to_owned()))
            }
            Err(err) => Err(err.into()),
        }
    }

    async fn unchanged_reason(&self, user_id: i64) -> Result<AuthError, AuthError> {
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

    use crate::auth::tests::service;

    #[tokio::test]
    async fn lists_users_with_active_device_counts() {
        let auth = service().await;
        auth.create_user("bob", "password", false).await.unwrap();
        auth.create_user("alice", "password", true).await.unwrap();
        auth.sign_in("bob", "password", "phone").await.unwrap();
        let (_, laptop) = auth.sign_in("bob", "password", "laptop").await.unwrap();
        auth.revoke_device(laptop.user_id, laptop.device_id)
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
            auth.delete_user(root, root).await,
            auth.set_admin(root, root, false).await,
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
            auth.set_admin(actor, root, false).await,
            Err(AuthError::LastAdmin)
        ));
        assert!(matches!(
            auth.delete_user(actor, root).await,
            Err(AuthError::LastAdmin)
        ));
        assert_eq!(auth.list_users().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn promote_demote_and_delete() {
        let auth = service().await;
        let root = auth.create_user("root", "password", true).await.unwrap();
        let bob = auth.create_user("bob", "password", false).await.unwrap();

        auth.set_admin(root, bob, true).await.unwrap();
        auth.set_admin(root, bob, false).await.unwrap();
        auth.sign_in("bob", "password", "phone").await.unwrap();
        auth.delete_user(root, bob).await.unwrap();

        let users = auth.list_users().await.unwrap();
        assert_eq!(users.len(), 1);
        assert!(matches!(
            auth.delete_user(root, bob).await,
            Err(AuthError::UserNotFound)
        ));
        assert!(matches!(
            auth.set_admin(root, bob, true).await,
            Err(AuthError::UserNotFound)
        ));
    }

    #[tokio::test]
    async fn changing_a_password_signs_out_everything_but_the_current_device() {
        let auth = service().await;
        let root = auth.create_user("root", "password", true).await.unwrap();
        let (_, phone) = auth.sign_in("root", "password", "phone").await.unwrap();
        let (laptop_token, _) = auth.sign_in("root", "password", "laptop").await.unwrap();
        let admin = auth.web_sign_in("root", "password").await.unwrap();
        let change = |current: &'static str, new: &'static str| {
            auth.change_password(root, "root", current, new, Keep::Device(phone.device_id))
        };

        assert!(matches!(
            change("wrong", "new-password").await,
            Err(AuthError::WrongCredentials)
        ));
        assert!(matches!(
            change("password", "short").await,
            Err(AuthError::PasswordTooShort(_))
        ));
        change("password", "new-password").await.unwrap();

        let devices = auth.devices(root).await.unwrap();
        assert_eq!(
            devices.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
            ["phone"]
        );
        assert!(auth.authenticate(&laptop_token).await.is_err());
        assert!(auth.authenticate_web_sign_in(&admin.token).await.is_err());
        assert!(auth.sign_in("root", "password", "x").await.is_err());
        auth.sign_in("root", "new-password", "x").await.unwrap();

        auth.set_password(root, "reset-by-admin", Keep::Nothing)
            .await
            .unwrap();
        assert_eq!(auth.devices(root).await.unwrap().len(), 0);
        assert!(matches!(
            auth.set_password(0, "whatever1", Keep::Nothing).await,
            Err(AuthError::UserNotFound)
        ));
    }

    #[tokio::test]
    async fn a_web_password_change_keeps_only_that_browser() {
        let auth = service().await;
        let alice = auth.create_user("alice", "password", false).await.unwrap();
        auth.create_user("bob", "password", false).await.unwrap();
        auth.sign_in("alice", "password", "phone").await.unwrap();
        let here = auth.start_web_sign_in(alice).await.unwrap();
        let there = auth.start_web_sign_in(alice).await.unwrap();
        let current = auth.authenticate_web_sign_in(&here).await.unwrap();

        assert!(matches!(
            auth.change_password(alice, "bob", "password", "new-password", Keep::Nothing)
                .await,
            Err(AuthError::WrongCredentials)
        ));
        auth.change_password(
            alice,
            "alice",
            "password",
            "new-password",
            Keep::WebSignIn(current.sign_in_id),
        )
        .await
        .unwrap();
        assert!(auth.authenticate_web_sign_in(&here).await.is_ok());
        assert!(auth.authenticate_web_sign_in(&there).await.is_err());
        assert_eq!(auth.devices(alice).await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn devices_are_renamed_only_by_their_owner() {
        let auth = service().await;
        let alice = auth.create_user("alice", "password", false).await.unwrap();
        let bob = auth.create_user("bob", "password", false).await.unwrap();
        let (_, phone) = auth.sign_in("alice", "password", "phone").await.unwrap();

        let renamed = auth
            .rename_device(alice, phone.device_id, " kitchen ")
            .await
            .unwrap();
        assert_eq!(renamed.as_deref(), Some("kitchen"));
        assert_eq!(auth.devices(alice).await.unwrap()[0].name, "kitchen");
        assert_eq!(
            auth.rename_device(bob, phone.device_id, "mine")
                .await
                .unwrap(),
            None
        );
        assert!(matches!(
            auth.rename_device(alice, phone.device_id, "  ").await,
            Err(AuthError::InvalidDeviceName)
        ));
    }

    #[tokio::test]
    async fn users_can_be_renamed_to_a_free_name() {
        let auth = service().await;
        let alice = auth.create_user("alice", "password", false).await.unwrap();
        auth.create_user("bob", "password", false).await.unwrap();

        assert_eq!(auth.rename_user(alice, " Ally ").await.unwrap(), "Ally");
        assert!(matches!(
            auth.rename_user(alice, "BOB").await,
            Err(AuthError::UsernameTaken(_))
        ));
        assert!(matches!(
            auth.rename_user(alice, " ").await,
            Err(AuthError::InvalidUsername)
        ));
        assert!(matches!(
            auth.rename_user(alice, &"x".repeat(101)).await,
            Err(AuthError::InvalidUsername)
        ));
        auth.sign_in("ally", "password", "phone").await.unwrap();
    }
}
