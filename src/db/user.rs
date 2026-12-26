//! User repository for CRUD operations

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use sqlx::Row;
use sqlx::any::AnyRow;

use super::DbPool;
use crate::Result;

/// A user
#[derive(Debug, Clone)]
pub struct User {
    pub id: String,
    pub life_json_path: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// User context entry (learned preference)
#[derive(Debug, Clone)]
pub struct UserContext {
    pub id: String,
    pub user_id: String,
    pub key: String,
    pub value: String,
    pub source: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// User repository
#[derive(Clone)]
pub struct UserRepo {
    pool: DbPool,
}

const USER_COLUMNS: &str = "id, life_json_path, created_at, updated_at";

impl User {
    fn from_row(row: &AnyRow) -> Result<Self> {
        Ok(Self {
            id: row.try_get(0)?,
            life_json_path: row.try_get(1)?,
            created_at: parse_datetime(&row.try_get::<String, _>(2)?),
            updated_at: parse_datetime(&row.try_get::<String, _>(3)?),
        })
    }
}

impl UserRepo {
    /// Create a new user repository
    #[must_use]
    #[allow(clippy::missing_const_for_fn)]
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    /// Find or create a user
    ///
    /// Inserts only when absent, so concurrent first requests for the same
    /// user cannot race into a duplicate key error. Never creates a user for
    /// a deleted Gatekeeper account (see [`Self::delete_account`]), so a
    /// sign-in token still valid after the deletion cannot bring it back
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::AccountDeleted`] for a deleted account, or an
    /// error if the database operation fails
    pub async fn find_or_create(&self, id: &str) -> Result<User> {
        let now = Utc::now().to_rfc3339();

        // One statement, so the deleted check and the insert cannot be split
        sqlx::query(
            "INSERT INTO users (id, created_at, updated_at)
             SELECT $1, $2, $2
              WHERE NOT EXISTS (SELECT 1 FROM deleted_identities WHERE identity_hash = $3)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(id.to_string())
        .bind(now)
        .bind(identity_hash(id))
        .execute(self.pool.pool())
        .await?;

        // Checked whatever the insert did: on Postgres (read committed) a
        // first insert racing the deletion can leave a row beside the record
        let user = self.find(id).await?;
        if self.is_deleted_identity(id).await? {
            return Err(crate::Error::AccountDeleted);
        }
        user.ok_or_else(|| crate::Error::Database(format!("user {id} missing after insert")))
    }

    /// Whether `id` is a Gatekeeper account that was deleted
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn is_deleted_identity(&self, id: &str) -> Result<bool> {
        let found: Option<String> = sqlx::query_scalar(
            "SELECT identity_hash FROM deleted_identities WHERE identity_hash = $1",
        )
        .bind(identity_hash(id))
        .fetch_optional(self.pool.pool())
        .await?;
        Ok(found.is_some())
    }

    /// Find a user by ID (returns None if not found)
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn find(&self, id: &str) -> Result<Option<User>> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {USER_COLUMNS} FROM users WHERE id = $1"
        )))
        .bind(id.to_string())
        .fetch_optional(self.pool.pool())
        .await?
        .as_ref()
        .map(User::from_row)
        .transpose()
    }

    /// List all users
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn list_all(&self) -> Result<Vec<User>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {USER_COLUMNS} FROM users ORDER BY created_at DESC"
        )))
        .fetch_all(self.pool.pool())
        .await?;

        Ok(rows
            .iter()
            .filter_map(|row| User::from_row(row).ok())
            .collect())
    }

    /// Delete a user and everything stored for them
    ///
    /// Removes their messages, sessions and their usage records, memories (and
    /// memory vectors), learned context, the skills they installed, and their
    /// cached billing workspace first, in one transaction, so no row is left
    /// pointing at a user that no longer exists. Deleting a user that is not
    /// there does nothing, so a repeated account deletion is harmless
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn delete(&self, id: &str) -> Result<()> {
        self.delete_with(id, false).await
    }

    /// Delete a deleted Gatekeeper account's user and everything stored for
    /// them, as [`Self::delete`] does, and record the account as deleted (by
    /// the SHA-256 of its id and nothing else) in the same transaction, so
    /// [`Self::find_or_create`] never creates it again
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn delete_account(&self, id: &str) -> Result<()> {
        self.delete_with(id, true).await
    }

    async fn delete_with(&self, id: &str, record_deleted: bool) -> Result<()> {
        let mut tx = self.pool.pool().begin().await?;

        // Recorded first. A first sign-in racing this deletion may still
        // insert its row (Postgres, read committed), but find_or_create checks
        // the record on every call, so that row is never handed out
        if record_deleted {
            sqlx::query(
                "INSERT INTO deleted_identities (identity_hash, deleted_at) VALUES ($1, $2)
                 ON CONFLICT (identity_hash) DO NOTHING",
            )
            .bind(identity_hash(id))
            .bind(super::now())
            .execute(&mut *tx)
            .await?;
        }

        super::session::lock_sessions(
            &mut tx,
            self.pool.backend(),
            "SELECT id FROM sessions WHERE user_id = $1",
            &[id],
        )
        .await?;
        // Every memory of the account, whatever it came from and tombstones
        // too (they reference the account), with exactly its vector. Those
        // the sync API may hold leave their deletes for the next push
        super::MemoryRepo::purge_where(&mut tx, "user_id = $1", &[id]).await?;
        // Where sync pulled to for the account (scoped `<api>#<user>`)
        sqlx::query(
            "DELETE FROM memory_sync_cursors \
             WHERE substr(scope, length(scope) - length($1)) = '#' || $1",
        )
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        for statement in [
            "DELETE FROM messages WHERE session_id IN (SELECT id FROM sessions WHERE user_id = $1)",
            "DELETE FROM usage_records WHERE session_id IN (SELECT id FROM sessions WHERE user_id = $1)",
            "DELETE FROM sessions WHERE user_id = $1",
            "DELETE FROM user_context WHERE user_id = $1",
            "DELETE FROM installed_skills WHERE user_id = $1",
            "DELETE FROM billing_workspaces WHERE user_id = $1",
            "DELETE FROM users WHERE id = $1",
        ] {
            sqlx::query(statement)
                .bind(id.to_string())
                .execute(&mut *tx)
                .await?;
        }

        tx.commit().await?;
        Ok(())
    }

    /// Set user's life.json path
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn set_life_json_path(&self, user_id: &str, path: Option<&str>) -> Result<()> {
        sqlx::query("UPDATE users SET life_json_path = $1, updated_at = $2 WHERE id = $3")
            .bind(path.map(str::to_string))
            .bind(Utc::now().to_rfc3339())
            .bind(user_id.to_string())
            .execute(self.pool.pool())
            .await?;

        Ok(())
    }

    /// Get user context (learned preferences)
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn get_context(&self, user_id: &str) -> Result<Vec<UserContext>> {
        let rows = sqlx::query(
            "SELECT id, user_id, key, value, source, created_at, updated_at
             FROM user_context WHERE user_id = $1 ORDER BY key",
        )
        .bind(user_id.to_string())
        .fetch_all(self.pool.pool())
        .await?;

        Ok(rows
            .iter()
            .filter_map(|row| {
                Some(UserContext {
                    id: row.try_get(0).ok()?,
                    user_id: row.try_get(1).ok()?,
                    key: row.try_get(2).ok()?,
                    value: row.try_get(3).ok()?,
                    source: row.try_get(4).ok()?,
                    created_at: parse_datetime(&row.try_get::<String, _>(5).ok()?),
                    updated_at: parse_datetime(&row.try_get::<String, _>(6).ok()?),
                })
            })
            .collect())
    }

    /// Set a user context value
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn set_context(
        &self,
        user_id: &str,
        key: &str,
        value: &str,
        source: &str,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO user_context (id, user_id, key, value, source, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $6)
             ON CONFLICT (user_id, key) DO UPDATE SET
                value = excluded.value,
                source = excluded.source,
                updated_at = excluded.updated_at",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(user_id.to_string())
        .bind(key.to_string())
        .bind(value.to_string())
        .bind(source.to_string())
        .bind(Utc::now().to_rfc3339())
        .execute(self.pool.pool())
        .await?;

        Ok(())
    }

    /// Get a specific context value
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn get_context_value(&self, user_id: &str, key: &str) -> Result<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT value FROM user_context WHERE user_id = $1 AND key = $2")
                .bind(user_id.to_string())
                .bind(key.to_string())
                .fetch_optional(self.pool.pool())
                .await?,
        )
    }
}

/// How a deleted Gatekeeper account is recorded: the hex SHA-256 of its id
fn identity_hash(id: &str) -> String {
    hex::encode(Sha256::digest(id.as_bytes()))
}

fn parse_datetime(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).map_or_else(|_| Utc::now(), |dt| dt.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::init_memory;

    async fn setup() -> UserRepo {
        let pool = init_memory().await.unwrap();
        UserRepo::new(pool)
    }

    #[tokio::test]
    async fn a_deleted_account_is_never_created_again() {
        let repo = setup().await;
        repo.find_or_create("gk-1").await.unwrap();

        repo.delete_account("gk-1").await.unwrap();
        assert!(repo.find("gk-1").await.unwrap().is_none());
        assert!(repo.is_deleted_identity("gk-1").await.unwrap());
        assert!(matches!(
            repo.find_or_create("gk-1").await,
            Err(crate::Error::AccountDeleted)
        ));
        assert!(repo.find("gk-1").await.unwrap().is_none());

        // Deleting again is harmless; other users are untouched
        repo.delete_account("gk-1").await.unwrap();
        assert!(repo.find_or_create("gk-2").await.is_ok());
        assert!(!repo.is_deleted_identity("gk-2").await.unwrap());
    }

    #[tokio::test]
    async fn a_row_left_beside_the_record_is_never_handed_out() {
        let repo = setup().await;
        repo.find_or_create("gk-3").await.unwrap();
        // As a first insert that raced the deletion leaves it
        sqlx::query("INSERT INTO deleted_identities (identity_hash, deleted_at) VALUES ($1, $2)")
            .bind(identity_hash("gk-3"))
            .bind(crate::db::now())
            .execute(repo.pool.pool())
            .await
            .unwrap();

        assert!(repo.find("gk-3").await.unwrap().is_some());
        assert!(matches!(
            repo.find_or_create("gk-3").await,
            Err(crate::Error::AccountDeleted)
        ));
    }

    #[tokio::test]
    async fn an_operator_delete_does_not_block_the_user() {
        let repo = setup().await;
        repo.find_or_create("telegram-7").await.unwrap();
        repo.delete("telegram-7").await.unwrap();
        assert!(!repo.is_deleted_identity("telegram-7").await.unwrap());
        assert!(repo.find_or_create("telegram-7").await.is_ok());
    }

    #[tokio::test]
    async fn test_find_or_create_user() {
        let repo = setup().await;

        let user = repo.find_or_create("user-123").await.unwrap();
        assert_eq!(user.id, "user-123");
        assert!(user.life_json_path.is_none());

        // Should return same user
        let user2 = repo.find_or_create("user-123").await.unwrap();
        assert_eq!(user.id, user2.id);
    }

    #[tokio::test]
    async fn deleting_an_account_deletes_all_its_memories() {
        let repo = setup().await;
        repo.find_or_create("user-1").await.unwrap();
        repo.find_or_create("user-2").await.unwrap();
        let sessions = super::super::SessionRepo::new(repo.pool.clone());
        let chat = sessions
            .find_or_create("user-1", "web", "conv-1", "orin")
            .await
            .unwrap();
        // Extracted from a chat, saved by the memory tool before sources
        // were recorded, from life.json, from a session pruned since, and
        // another account's
        sqlx::query(
            "INSERT INTO memories (id, user_id, category, content, source_session_id, source_channel) \
             VALUES ('m1', 'user-1', 'fact', 'likes tea', $1, 'web'), \
                    ('m2', 'user-1', 'fact', 'saved by the agent', NULL, NULL), \
                    ('m3', 'user-1', 'fact', 'from life.json', '', 'life.json'), \
                    ('m4', 'user-1', 'fact', 'orphaned', 'gone-session', 'web'), \
                    ('m5', 'user-2', 'fact', 'not theirs', NULL, NULL)",
        )
        .bind(chat.id.clone())
        .execute(repo.pool.pool())
        .await
        .unwrap();

        let memories = super::super::MemoryRepo::new(repo.pool.clone());
        for id in ["m1", "m2", "m3", "m4", "m5"] {
            assert!(
                memories
                    .set_embedding(id, &[0.1; super::super::EMBEDDING_DIM])
                    .await
                    .unwrap()
            );
        }

        repo.delete("user-1").await.unwrap();

        let left: Vec<String> = sqlx::query_scalar("SELECT id FROM memories ORDER BY id")
            .fetch_all(repo.pool.pool())
            .await
            .unwrap();
        assert_eq!(left, ["m5"]);
        let vectors: Vec<String> = sqlx::query_scalar("SELECT memory_id FROM memories_vec")
            .fetch_all(repo.pool.pool())
            .await
            .unwrap();
        assert_eq!(vectors, ["m5"]);
        assert!(repo.find("user-1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn deleting_an_account_removes_its_memories_and_leaves_their_deletes_for_sync() {
        let repo = setup().await;
        repo.find_or_create("user-1").await.unwrap();
        // A memory the sync API holds, a tombstone not pushed yet, one
        // already pushed, and one that never left the gateway
        sqlx::query(
            "INSERT INTO memories (id, user_id, category, content, content_hash, updated_at, \
                synced_at, synced_updated_at, cloud_id, deleted_at) \
             VALUES ('synced', 'user-1', 'fact', 'likes tea', 'h1', '2026-01-01 00:00:00', \
                     '2026-01-01 00:00:00', '2026-01-01 00:00:00', 'c1', NULL), \
                    ('unpushed', 'user-1', 'fact', '', 'h2', '2026-01-02 00:00:00', \
                     '2026-01-01 00:00:00', '2026-01-01 00:00:00', 'c2', '2026-01-02 00:00:00'), \
                    ('pushed', 'user-1', 'fact', '', 'h3', '2026-01-03 00:00:00', \
                     '2026-01-03 00:00:00', '2026-01-03 00:00:00', 'c3', '2026-01-03 00:00:00'), \
                    ('local', 'user-1', 'fact', 'never synced', 'h4', '2026-01-04 00:00:00', \
                     NULL, NULL, NULL, NULL)",
        )
        .execute(repo.pool.pool())
        .await
        .unwrap();
        for scope in [
            "https://api.example.com#user-1",
            "https://api.example.com#user-10",
        ] {
            sqlx::query("INSERT INTO memory_sync_cursors (scope, cursor) VALUES ($1, 'c')")
                .bind(scope)
                .execute(repo.pool.pool())
                .await
                .unwrap();
        }

        repo.delete("user-1").await.unwrap();

        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM memories")
            .fetch_one(repo.pool.pool())
            .await
            .unwrap();
        assert_eq!(left, 0);
        assert!(repo.find("user-1").await.unwrap().is_none());

        let deletes = super::super::MemoryRepo::new(repo.pool.clone())
            .account_deletes("user-1")
            .await
            .unwrap();
        let ids: Vec<&str> = deletes.iter().map(|d| d.memory_id.as_str()).collect();
        assert_eq!(ids, ["synced", "unpushed"]);
        assert_eq!(deletes[1].deleted_at, "2026-01-02 00:00:00");

        let scopes: Vec<String> = sqlx::query_scalar("SELECT scope FROM memory_sync_cursors")
            .fetch_all(repo.pool.pool())
            .await
            .unwrap();
        assert_eq!(scopes, ["https://api.example.com#user-10"]);
    }

    #[tokio::test]
    async fn test_set_life_json_path() {
        let repo = setup().await;

        let user = repo.find_or_create("user-456").await.unwrap();
        repo.set_life_json_path(&user.id, Some("/home/user/life.json"))
            .await
            .unwrap();

        let user = repo.find_or_create("user-456").await.unwrap();
        assert_eq!(user.life_json_path.as_deref(), Some("/home/user/life.json"));
    }

    #[tokio::test]
    async fn test_user_context() {
        let repo = setup().await;

        let user = repo.find_or_create("user-789").await.unwrap();

        // Set context
        repo.set_context(&user.id, "timezone", "America/Los_Angeles", "learned")
            .await
            .unwrap();
        repo.set_context(&user.id, "name", "Brian", "life.json")
            .await
            .unwrap();

        // Get all context
        let contexts = repo.get_context(&user.id).await.unwrap();
        assert_eq!(contexts.len(), 2);

        // Get specific value
        let tz = repo.get_context_value(&user.id, "timezone").await.unwrap();
        assert_eq!(tz, Some("America/Los_Angeles".to_string()));

        // Update existing context
        repo.set_context(&user.id, "timezone", "America/New_York", "learned")
            .await
            .unwrap();
        let tz = repo.get_context_value(&user.id, "timezone").await.unwrap();
        assert_eq!(tz, Some("America/New_York".to_string()));
    }
}
