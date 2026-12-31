//! Session repository for CRUD operations

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use sqlx::Row;
use sqlx::any::AnyRow;

use super::{DbPool, MemoryRepo};
use crate::{Error, Result};

/// A conversation session
#[derive(Debug, Clone)]
pub struct Session {
    pub id: String,
    pub user_id: String,
    pub channel: String,
    pub channel_id: String,
    pub persona_id: String,
    pub agent_id: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A message in a session
#[derive(Debug, Clone)]
pub struct Message {
    pub id: String,
    pub session_id: String,
    pub role: MessageRole,
    pub content: String,
    pub created_at: DateTime<Utc>,
    /// Thread identifier for grouping related messages
    pub thread_id: Option<String>,
}

/// A web chat conversation as the app lists it
#[derive(Debug, Clone)]
pub struct WebConversation {
    /// The app's conversation id
    pub id: String,
    /// The start of its first message from the user, if it has one
    pub first_message: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// Message role
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageRole {
    User,
    Assistant,
    System,
}

impl MessageRole {
    const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::System => "system",
        }
    }

    /// Display-friendly label for compaction summaries
    #[must_use]
    pub const fn as_display_str(self) -> &'static str {
        match self {
            Self::User => "User",
            Self::Assistant => "Assistant",
            Self::System => "System",
        }
    }

    fn from_str(s: &str) -> Option<Self> {
        match s {
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

const SESSION_COLUMNS: &str =
    "id, user_id, channel, channel_id, persona_id, agent_id, created_at, updated_at";
const MESSAGE_COLUMNS: &str = "id, session_id, role, content, created_at, thread_id";

impl Session {
    fn from_row(row: &AnyRow) -> Result<Self> {
        Ok(Self {
            id: row.try_get(0)?,
            user_id: row.try_get(1)?,
            channel: row.try_get(2)?,
            channel_id: row.try_get(3)?,
            persona_id: row.try_get(4)?,
            agent_id: row.try_get(5)?,
            created_at: parse_datetime(&row.try_get::<String, _>(6)?),
            updated_at: parse_datetime(&row.try_get::<String, _>(7)?),
        })
    }
}

impl Message {
    fn from_row(row: &AnyRow) -> Result<Self> {
        Ok(Self {
            id: row.try_get(0)?,
            session_id: row.try_get(1)?,
            role: MessageRole::from_str(&row.try_get::<String, _>(2)?).unwrap_or(MessageRole::User),
            content: row.try_get(3)?,
            created_at: parse_datetime(&row.try_get::<String, _>(4)?),
            thread_id: row.try_get(5)?,
        })
    }
}

/// Limit as a 64-bit bind (`LIMIT` takes an integer on every backend)
#[allow(clippy::cast_possible_wrap)]
const fn limit_param(limit: usize) -> i64 {
    limit as i64
}

/// Session repository
#[derive(Clone)]
pub struct SessionRepo {
    pool: DbPool,
}

impl SessionRepo {
    /// Create a new session repository
    #[must_use]
    #[allow(clippy::missing_const_for_fn)]
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    /// Find or create a session for a channel conversation
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn find_or_create(
        &self,
        user_id: &str,
        channel: &str,
        channel_id: &str,
        persona_id: &str,
    ) -> Result<Session> {
        self.find_or_create_with_agent(user_id, channel, channel_id, persona_id, "default")
            .await
    }

    /// Find or create a session for a channel conversation with agent routing
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn find_or_create_with_agent(
        &self,
        user_id: &str,
        channel: &str,
        channel_id: &str,
        persona_id: &str,
        agent_id: &str,
    ) -> Result<Session> {
        // Try to find existing session for this channel + agent. A web chat
        // is one person's: its id comes from the client, so a session is
        // found only for the user it belongs to, never someone else's with
        // the same id
        let existing = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {SESSION_COLUMNS} FROM sessions
             WHERE channel = $1 AND channel_id = $2 AND agent_id = $3
               AND (channel <> 'web' OR user_id = $4)"
        )))
        .bind(channel.to_string())
        .bind(channel_id.to_string())
        .bind(agent_id.to_string())
        .bind(user_id.to_string())
        .fetch_optional(self.pool.pool())
        .await?;

        if let Some(row) = existing {
            return Session::from_row(&row);
        }

        // Create new session
        let id = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();

        sqlx::query(
            "INSERT INTO sessions (id, user_id, channel, channel_id, persona_id, agent_id, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $7)",
        )
        .bind(id.clone())
        .bind(user_id.to_string())
        .bind(channel.to_string())
        .bind(channel_id.to_string())
        .bind(persona_id.to_string())
        .bind(agent_id.to_string())
        .bind(now)
        .execute(self.pool.pool())
        .await?;

        Ok(Session {
            id,
            user_id: user_id.to_string(),
            channel: channel.to_string(),
            channel_id: channel_id.to_string(),
            persona_id: persona_id.to_string(),
            agent_id: agent_id.to_string(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        })
    }

    /// List all sessions
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn list_all(&self) -> Result<Vec<Session>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {SESSION_COLUMNS} FROM sessions ORDER BY updated_at DESC"
        )))
        .fetch_all(self.pool.pool())
        .await?;

        Ok(rows
            .iter()
            .filter_map(|row| Session::from_row(row).ok())
            .collect())
    }

    /// Add a message to a session
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn add_message(
        &self,
        session_id: &str,
        role: MessageRole,
        content: &str,
    ) -> Result<Message> {
        self.add_message_with_thread(session_id, role, content, None)
            .await
    }

    /// Add a message to a session with thread context
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn add_message_with_thread(
        &self,
        session_id: &str,
        role: MessageRole,
        content: &str,
        thread_id: Option<&str>,
    ) -> Result<Message> {
        let id = Uuid::new_v4().to_string();
        let now = Utc::now();
        let now_str = now.to_rfc3339();

        let mut tx = self.pool.pool().begin().await?;

        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, created_at, thread_id)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(id.clone())
        .bind(session_id.to_string())
        .bind(role.as_str())
        .bind(content.to_string())
        .bind(now_str.clone())
        .bind(thread_id.map(String::from))
        .execute(&mut *tx)
        .await?;

        // Update session updated_at
        sqlx::query("UPDATE sessions SET updated_at = $1 WHERE id = $2")
            .bind(now_str)
            .bind(session_id.to_string())
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;

        Ok(Message {
            id,
            session_id: session_id.to_string(),
            role,
            content: content.to_string(),
            created_at: now,
            thread_id: thread_id.map(String::from),
        })
    }

    /// The user's web chat session for the app's `conversation_id`, if the
    /// server holds one (a chat with no turns yet has none)
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn find_web_conversation(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<Option<Session>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {SESSION_COLUMNS} FROM sessions
             WHERE channel = 'web' AND channel_id = $1 AND agent_id = 'default' AND user_id = $2"
        )))
        .bind(conversation_id.to_string())
        .bind(user_id.to_string())
        .fetch_optional(self.pool.pool())
        .await?;
        row.as_ref().map(Session::from_row).transpose()
    }

    /// Add a finished turn, the user's message and the reply, together in
    /// one transaction, and only while the session exists. The `memories`
    /// the turn stored move with it: their source becomes this session, so
    /// deleting it deletes them (only ones still in the session they were
    /// stored in, and of this session's user). Returns whether it was
    /// added: a session deleted meanwhile gets nothing, and the memories
    /// stay where they were
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn add_turn(
        &self,
        session_id: &str,
        prompt: &str,
        reply: &str,
        memories: TurnMemories<'_>,
    ) -> Result<bool> {
        let mut tx = self.pool.pool().begin().await?;

        // Hold the session the way memory inserts do, so a delete (which
        // locks its sessions first) either sees the turn or the turn sees
        // the session gone. On SQLite the first write takes the database
        if self.pool.backend() == super::Backend::Postgres
            && sqlx::query("SELECT id FROM sessions WHERE id = $1 FOR KEY SHARE")
                .bind(session_id.to_string())
                .fetch_optional(&mut *tx)
                .await?
                .is_none()
        {
            return Ok(false);
        }

        let asked_at = Utc::now();
        // The reply sorts after the prompt even on a coarse clock
        let replied_at = Utc::now().max(asked_at + chrono::Duration::microseconds(1));
        for (role, content, at) in [
            (MessageRole::User, prompt, asked_at),
            (MessageRole::Assistant, reply, replied_at),
        ] {
            let added = sqlx::query(
                "INSERT INTO messages (id, session_id, role, content, created_at)
                 SELECT $1, $2, $3, $4, $5 WHERE EXISTS (SELECT 1 FROM sessions WHERE id = $6)",
            )
            .bind(Uuid::new_v4().to_string())
            .bind(session_id.to_string())
            .bind(role.as_str())
            .bind(content.to_string())
            .bind(at.to_rfc3339())
            .bind(session_id.to_string())
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if added == 0 {
                return Ok(false);
            }
        }

        // Only memories still in the session they were stored in, and only
        // the session's own user's: a turn never takes another's
        for batch in memories.ids.chunks(ID_BATCH) {
            let ids: Vec<&str> = batch.iter().map(String::as_str).collect();
            let list = (5..ids.len() + 5)
                .map(|n| format!("${n}"))
                .collect::<Vec<_>>()
                .join(", ");
            let query = sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE memories SET source_session_id = $1, \
                 source_channel = (SELECT channel FROM sessions WHERE id = $2) \
                 WHERE source_session_id = $3 \
                 AND user_id = (SELECT user_id FROM sessions WHERE id = $4) \
                 AND id IN ({list})"
            )))
            .bind(session_id.to_string())
            .bind(session_id.to_string())
            .bind(memories.session_id.to_string())
            .bind(session_id.to_string());
            bind_all(query, &ids).execute(&mut *tx).await?;
        }

        sqlx::query("UPDATE sessions SET updated_at = $1 WHERE id = $2")
            .bind(replied_at.to_rfc3339())
            .bind(session_id.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Remove a session's last exchange, so its message can be answered again:
    /// the reply `reply_id` and the message it answered. Does nothing (and
    /// returns false) unless that reply is the session's newest message
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn remove_last_exchange(&self, session_id: &str, reply_id: &str) -> Result<bool> {
        let last = self.get_messages(session_id, 2).await?;
        let [asked, reply] = last.as_slice() else {
            return Ok(false);
        };
        if reply.id != reply_id
            || reply.role != MessageRole::Assistant
            || asked.role != MessageRole::User
        {
            return Ok(false);
        }
        sqlx::query("DELETE FROM messages WHERE session_id = $1 AND id IN ($2, $3)")
            .bind(session_id.to_string())
            .bind(asked.id.clone())
            .bind(reply.id.clone())
            .execute(self.pool.pool())
            .await?;
        Ok(true)
    }

    /// Get recent messages for a session
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn get_messages(&self, session_id: &str, limit: usize) -> Result<Vec<Message>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages WHERE session_id = $1
             ORDER BY created_at DESC LIMIT $2"
        )))
        .bind(session_id.to_string())
        .bind(limit_param(limit))
        .fetch_all(self.pool.pool())
        .await?;

        Ok(rows
            .iter()
            .filter_map(|row| Message::from_row(row).ok())
            .rev()
            .collect())
    }

    /// Get recent messages for a specific thread within a session
    ///
    /// If `thread_id` is None, returns messages that have no thread (root-level messages)
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn get_messages_in_thread(
        &self,
        session_id: &str,
        thread_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Message>> {
        let rows = if let Some(tid) = thread_id {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT {MESSAGE_COLUMNS} FROM messages WHERE session_id = $1 AND thread_id = $2
                 ORDER BY created_at DESC LIMIT $3"
            )))
            .bind(session_id.to_string())
            .bind(tid.to_string())
            .bind(limit_param(limit))
            .fetch_all(self.pool.pool())
            .await?
        } else {
            // Get messages with no thread (root level)
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT {MESSAGE_COLUMNS} FROM messages WHERE session_id = $1 AND thread_id IS NULL
                 ORDER BY created_at DESC LIMIT $2"
            )))
            .bind(session_id.to_string())
            .bind(limit_param(limit))
            .fetch_all(self.pool.pool())
            .await?
        };

        // Reverse to get chronological order
        Ok(rows
            .iter()
            .filter_map(|row| Message::from_row(row).ok())
            .rev()
            .collect())
    }

    /// Delete messages in a session older than the given message ID
    ///
    /// Uses `created_at` ordering to determine which messages are "before" the cutoff.
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn delete_messages_before(&self, session_id: &str, before_id: &str) -> Result<usize> {
        // Find the created_at of the cutoff message
        let cutoff: String =
            sqlx::query_scalar("SELECT created_at FROM messages WHERE id = $1 AND session_id = $2")
                .bind(before_id.to_string())
                .bind(session_id.to_string())
                .fetch_optional(self.pool.pool())
                .await?
                .ok_or_else(|| Error::Database("cutoff message not found".to_string()))?;

        let deleted = sqlx::query("DELETE FROM messages WHERE session_id = $1 AND created_at < $2")
            .bind(session_id.to_string())
            .bind(cutoff)
            .execute(self.pool.pool())
            .await?
            .rows_affected();

        Ok(usize::try_from(deleted).unwrap_or(usize::MAX))
    }

    /// Insert a compaction summary as a system message at the start of a session
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn insert_summary(&self, session_id: &str, summary: &str) -> Result<Message> {
        // Find the earliest message timestamp in the session
        let earliest: Option<String> =
            sqlx::query_scalar("SELECT MIN(created_at) FROM messages WHERE session_id = $1")
                .bind(session_id.to_string())
                .fetch_one(self.pool.pool())
                .await?;

        // Set summary timestamp slightly before the earliest remaining message
        let summary_time = earliest
            .as_deref()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map_or_else(
                || Utc::now().to_rfc3339(),
                |dt| (dt.with_timezone(&Utc) - chrono::Duration::seconds(1)).to_rfc3339(),
            );

        let id = Uuid::new_v4().to_string();

        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, created_at)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(id.clone())
        .bind(session_id.to_string())
        .bind("system")
        .bind(summary.to_string())
        .bind(summary_time.clone())
        .execute(self.pool.pool())
        .await?;

        Ok(Message {
            id,
            session_id: session_id.to_string(),
            role: MessageRole::System,
            content: summary.to_string(),
            created_at: DateTime::parse_from_rfc3339(&summary_time)
                .map_or_else(|_| Utc::now(), |dt| dt.with_timezone(&Utc)),
            thread_id: None,
        })
    }

    /// Delete one user's web chat conversations and everything kept from
    /// them: their messages, the memories extracted from them, and the
    /// sessions
    ///
    /// `channel_id` names one conversation (the app's conversation id); `None`
    /// deletes every app conversation of the user's: the web chats, and the
    /// `ws_push` sessions scheduled runs deliver into the app (whose results
    /// the app saves as messages in the user's chat, so it has no id for the
    /// session itself to delete one by). It never reaches another user's
    ///
    /// Either way it also deletes the user's app memories whose session is
    /// gone, and clearing all also deletes the ones stored without a session:
    /// no chat holds those, so nothing else would delete them
    ///
    /// Returns the number of conversations deleted
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn delete_web_conversations(
        &self,
        user_id: &str,
        channel_id: Option<&str>,
    ) -> Result<u64> {
        // Placeholders stay numbered by position; an empty channel matches all
        let scope = "SELECT id FROM sessions WHERE user_id = $1 \
             AND (($2 = '' AND channel IN ('web', 'ws_push')) \
                  OR (channel = 'web' AND channel_id = $2))";
        let channel = channel_id.unwrap_or_default();
        self.delete_conversations(
            scope,
            &[user_id, channel],
            Sweep::Always(&[user_id]),
            channel.is_empty(),
        )
        .await
    }

    /// Delete a self-hosted gateway's local chat `channel_id`: the one
    /// `user_id` (the user a signed-out socket on it runs as) owns, and a
    /// legacy local chat (`LEGACY_LOCAL_CHAT`) with that id along with its
    /// owner's app memories
    ///
    /// Returns the number of conversations deleted
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn delete_local_web_conversation(
        &self,
        user_id: &str,
        channel_id: &str,
    ) -> Result<u64> {
        let mut deleted = self
            .delete_web_conversations(user_id, Some(channel_id))
            .await?;

        // Its owner's memories go only once the delete holds a legacy chat,
        // so a chat id that names none never sweeps the memories of a user
        // by that id
        let legacy =
            format!("SELECT s.id FROM sessions s WHERE {LEGACY_LOCAL_CHAT} AND s.user_id = $1");
        deleted += self
            .delete_conversations(&legacy, &[channel_id], Sweep::IfLocked(&[channel_id]), true)
            .await?;
        Ok(deleted)
    }

    /// Delete every app conversation of a self-hosted gateway's local
    /// people: the web chats and `ws_push` sessions of every user
    /// [`is_local_user`] counts as local, and of every owner of only
    /// legacy local chats (`LEGACY_LOCAL_CHAT`). It never reaches a user
    /// who has a signed-in chat, so it never reaches everyone
    ///
    /// Returns the number of conversations deleted
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn delete_local_web_conversations(&self) -> Result<u64> {
        let owners: Vec<String> = sqlx::query_scalar(
            "SELECT user_id FROM sessions WHERE channel IN ('web', 'ws_push') \
             UNION SELECT user_id FROM memories WHERE source_channel IN ('web', 'ws_push')",
        )
        .fetch_all(self.pool.pool())
        .await?;
        let legacy: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT DISTINCT s.user_id FROM sessions s WHERE {LEGACY_LOCAL_CHAT}"
        )))
        .fetch_all(self.pool.pool())
        .await?;
        let mut local: Vec<&str> = owners
            .iter()
            .map(String::as_str)
            .filter(|user| is_local_user(user))
            .chain(legacy.iter().map(String::as_str))
            .collect();
        local.sort_unstable();
        local.dedup();

        let mut deleted = 0;
        for batch in local.chunks(ID_BATCH) {
            let scope = format!(
                "SELECT id FROM sessions WHERE channel IN ('web', 'ws_push') \
                 AND user_id IN ({})",
                placeholders(batch.len())
            );
            deleted += self
                .delete_conversations(&scope, batch, Sweep::Always(batch), true)
                .await?;
        }
        Ok(deleted)
    }

    /// Delete the sessions `scope` selects with everything kept from them,
    /// then sweep the app memories no session holds of the users `sweep`
    /// names. `all` also sweeps the ones stored without a session (clear
    /// all)
    async fn delete_conversations(
        &self,
        scope: &str,
        binds: &[&str],
        sweep: Sweep<'_>,
        all: bool,
    ) -> Result<u64> {
        let mut tx = self.pool.pool().begin().await?;

        // Everything below deletes by the sessions locked here, never by
        // selecting again: a chat started meanwhile is not one of them, so
        // its messages are never left pointing at a deleted session
        let sessions = lock_sessions(&mut tx, self.pool.backend(), scope, binds).await?;
        let users = match sweep {
            Sweep::Always(users) => users,
            Sweep::IfLocked(users) if !sessions.is_empty() => users,
            Sweep::IfLocked(_) => &[],
        };
        let mut deleted = 0;
        for batch in sessions.chunks(ID_BATCH) {
            let ids: Vec<&str> = batch.iter().map(String::as_str).collect();
            let list = placeholders(ids.len());
            for statement in [
                format!("DELETE FROM messages WHERE session_id IN ({list})"),
                format!("DELETE FROM usage_records WHERE session_id IN ({list})"),
            ] {
                bind_all(sqlx::query(sqlx::AssertSqlSafe(statement)), &ids)
                    .execute(&mut *tx)
                    .await?;
            }
            MemoryRepo::delete_where(&mut tx, &format!("source_session_id IN ({list})"), &ids)
                .await?;
            deleted += bind_all(
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "DELETE FROM sessions WHERE id IN ({list})"
                ))),
                &ids,
            )
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }

        // Memories with no session to delete them with: their session is
        // gone (pruned, or a turn that finished after its chat was deleted),
        // or, for clear all, they were stored without one. One chat's delete
        // cannot tell which chat a memory without a session came from
        let unsourced = if all {
            "source_session_id IS NULL OR source_session_id = '' OR "
        } else {
            ""
        };
        for user in users {
            MemoryRepo::delete_where(
                &mut tx,
                // Only this device's memories: one synced from another device
                // names a session there, which never exists here
                &format!(
                    "source_channel IN ('web', 'ws_push') AND user_id = $1 \
                     AND (origin_device_id IS NULL OR origin_device_id = '') \
                     AND ({unsourced}(source_session_id <> '' \
                          AND source_session_id NOT IN (SELECT id FROM sessions)))"
                ),
                &[user],
            )
            .await?;
        }

        tx.commit().await?;
        Ok(deleted)
    }

    /// Whether a user already has the web conversation `channel_id` (the
    /// app's conversation id). A conversation exists once it holds a message:
    /// one whose first message got no reply is still new to the plan's limit
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn web_conversation_exists(&self, user_id: &str, channel_id: &str) -> Result<bool> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sessions s \
             WHERE s.channel = 'web' AND s.user_id = $1 AND s.channel_id = $2 \
             AND EXISTS (SELECT 1 FROM messages m WHERE m.session_id = s.id)",
        )
        .bind(user_id.to_string())
        .bind(channel_id.to_string())
        .fetch_one(self.pool.pool())
        .await?;

        Ok(count > 0)
    }

    /// List a user's web conversations, newest first: the same ones
    /// [`count_web_conversations`](Self::count_web_conversations) counts, so
    /// every one that takes a place in the plan's limit can be found and
    /// deleted
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn list_web_conversations(&self, user_id: &str) -> Result<Vec<WebConversation>> {
        let rows = sqlx::query(
            "SELECT s.channel_id, s.updated_at, \
                 (SELECT SUBSTR(m.content, 1, 200) FROM messages m \
                  WHERE m.session_id = s.id AND m.role = 'user' \
                  ORDER BY m.created_at LIMIT 1) \
             FROM sessions s WHERE s.channel = 'web' AND s.user_id = $1 \
             AND EXISTS (SELECT 1 FROM messages kept WHERE kept.session_id = s.id) \
             ORDER BY s.updated_at DESC",
        )
        .bind(user_id.to_string())
        .fetch_all(self.pool.pool())
        .await?;

        // Several agents may have answered in one conversation, each in a
        // session of its own
        let mut conversations: Vec<WebConversation> = Vec::with_capacity(rows.len());
        let mut seen: HashMap<String, usize> = HashMap::with_capacity(rows.len());
        for row in &rows {
            let id: String = row.try_get(0)?;
            let first_message: Option<String> = row.try_get(2)?;
            if let Some(&index) = seen.get(&id) {
                let kept = &mut conversations[index].first_message;
                *kept = kept.take().or(first_message);
                continue;
            }
            seen.insert(id.clone(), conversations.len());
            conversations.push(WebConversation {
                id,
                first_message,
                updated_at: parse_datetime(&row.try_get::<String, _>(1)?),
            });
        }
        Ok(conversations)
    }

    /// Every message a user's web conversation `channel_id` keeps, oldest
    /// first, whichever agent answered. Empty when the user has no such
    /// conversation
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn get_web_conversation_messages(
        &self,
        user_id: &str,
        channel_id: &str,
    ) -> Result<Vec<Message>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages WHERE session_id IN \
                 (SELECT id FROM sessions \
                  WHERE channel = 'web' AND user_id = $1 AND channel_id = $2) \
             ORDER BY created_at"
        )))
        .bind(user_id.to_string())
        .bind(channel_id.to_string())
        .fetch_all(self.pool.pool())
        .await?;

        rows.iter().map(Message::from_row).collect()
    }

    /// Count a user's web conversations (one per app conversation id, however
    /// many agents answered in it). One with no messages is not counted: a
    /// first message that got no reply (out of credits, say) keeps none, and
    /// must not take a place in the plan's limit
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn count_web_conversations(&self, user_id: &str) -> Result<usize> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(DISTINCT s.channel_id) FROM sessions s \
             WHERE s.channel = 'web' AND s.user_id = $1 \
             AND EXISTS (SELECT 1 FROM messages m WHERE m.session_id = s.id)",
        )
        .bind(user_id.to_string())
        .fetch_one(self.pool.pool())
        .await?;

        Ok(usize::try_from(count).unwrap_or(usize::MAX))
    }

    /// Delete sessions older than the given number of days, with their
    /// messages and the memories extracted from them
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn prune_older_than(&self, days: i64) -> Result<Pruned> {
        let cutoff = (Utc::now() - chrono::Duration::days(days)).to_rfc3339();
        let scope = "SELECT id FROM sessions WHERE updated_at < $1";
        let mut tx = self.pool.pool().begin().await?;

        lock_sessions(&mut tx, self.pool.backend(), scope, &[&cutoff]).await?;
        // Messages first (foreign key), then the memories extracted from the
        // pruned sessions, which nothing could find to delete later
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM messages WHERE session_id IN ({scope})"
        )))
        .bind(cutoff.clone())
        .execute(&mut *tx)
        .await?;
        let memories = MemoryRepo::delete_where(
            &mut tx,
            &format!("source_session_id IN ({scope})"),
            &[&cutoff],
        )
        .await?;

        let sessions = sqlx::query("DELETE FROM sessions WHERE updated_at < $1")
            .bind(cutoff)
            .execute(&mut *tx)
            .await?
            .rows_affected();

        tx.commit().await?;
        Ok(Pruned {
            sessions: usize::try_from(sessions).unwrap_or(usize::MAX),
            memories,
        })
    }

    /// Count total sessions
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn count(&self) -> Result<usize> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
            .fetch_one(self.pool.pool())
            .await?;

        Ok(usize::try_from(count).unwrap_or(0))
    }

    /// Get total disk usage of all messages (approximate, in bytes)
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn disk_usage(&self) -> Result<usize> {
        let total: i64 = sqlx::query_scalar(
            "SELECT CAST(COALESCE(SUM(LENGTH(content)), 0) AS BIGINT) FROM messages",
        )
        .fetch_one(self.pool.pool())
        .await?;

        Ok(usize::try_from(total).unwrap_or(0))
    }

    /// Count messages in a session
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn message_count(&self, session_id: &str) -> Result<usize> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE session_id = $1")
            .bind(session_id.to_string())
            .fetch_one(self.pool.pool())
            .await?;

        Ok(usize::try_from(count).unwrap_or(0))
    }
}

/// The memories a turn stored, and the session they are stored in now
#[derive(Debug, Clone, Copy, Default)]
pub struct TurnMemories<'a> {
    /// The session the memories were stored in
    pub session_id: &'a str,
    /// Their ids
    pub ids: &'a [String],
}

/// Whose app memories a conversation delete sweeps afterwards
#[derive(Debug, Clone, Copy)]
enum Sweep<'a> {
    /// These users', whatever the delete found
    Always(&'a [&'a str]),
    /// These users', only when the delete locked a session
    IfLocked(&'a [&'a str]),
}

/// What pruning old sessions deleted
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pruned {
    /// Sessions deleted
    pub sessions: usize,
    /// Memories extracted from them, deleted with them
    pub memories: usize,
}

/// Whether `user_id` is a local person's rather than a signed-in user's
///
/// This assumes every signed-in id comes from Gatekeeper, whose user ids
/// are hyphenated UUIDs (`crypto.randomUUID()`), and that a signed-out id
/// never has that shape: signed-out sockets run as `anon-`, `local-` or
/// `web-user-` ids, and other channels use their own prefixes. So an id is a
/// signed-in user's exactly when it is shaped like a hyphenated UUID. Every
/// local scope (conversation deletes, memory routes, `ws_push` sessions)
/// starts from this check, with one exception: a legacy local chat
/// (`LEGACY_LOCAL_CHAT`) is owned by a UUID, its own chat id, yet
/// conversation deletes in the local and operator scopes treat it as local
///
/// An identity provider whose user ids are not UUIDs breaks that
/// assumption: its signed-in users would count as local, so a local
/// gateway's local scope (no tokens or API key) and the operator's clear
/// all would reach their chats and memories. Such a provider needs its own
/// marker for signed-in ids before this check can trust it
#[must_use]
pub const fn is_local_user(user_id: &str) -> bool {
    user_id.len() != 36 || uuid::Uuid::try_parse(user_id).is_err()
}

/// Whether the web session `s` is a legacy local chat: one a signed-out
/// socket kept on a gateway that checked no tokens before signed-out
/// sockets were namespaced, so it ran as its chat's own id (`user_id =
/// channel_id`), and whose owner has no other kind of web chat. A
/// signed-in user's chats pair their Gatekeeper id with other conversation
/// ids, so theirs never match
const LEGACY_LOCAL_CHAT: &str = "s.channel = 'web' AND s.user_id = s.channel_id \
     AND NOT EXISTS (SELECT 1 FROM sessions o \
         WHERE o.channel = 'web' AND o.user_id = s.user_id AND o.channel_id <> o.user_id)";

/// How many ids one statement lists, within every backend's placeholder limit
pub(super) const ID_BATCH: usize = 500;

/// `$1, $2, ..., $n`
pub(super) fn placeholders(n: usize) -> String {
    (1..=n)
        .map(|i| format!("${i}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Bind every id to `query`, in order
fn bind_all<'q>(
    mut query: sqlx::query::Query<'q, sqlx::Any, sqlx::any::AnyArguments>,
    ids: &[&str],
) -> sqlx::query::Query<'q, sqlx::Any, sqlx::any::AnyArguments> {
    for id in ids {
        query = query.bind((*id).to_string());
    }
    query
}

/// Lock the sessions `scope` selects (a `SELECT id FROM sessions ...` with
/// no `ORDER BY`, its placeholders bound from `binds`) before deleting them,
/// returning their ids. A memory being added to one of them then either
/// commits before the delete reads memories, or waits and finds its session
/// gone. On Postgres that is a `FOR UPDATE` lock, in id order so concurrent
/// deletes always lock in the same order. `SQLite` runs one writer at a
/// time, so there the step is a no-op write: as the transaction's first
/// statement it waits for any other writer, then holds the write lock
pub(super) async fn lock_sessions(
    tx: &mut sqlx::Transaction<'_, sqlx::Any>,
    backend: super::Backend,
    scope: &str,
    binds: &[&str],
) -> Result<Vec<String>> {
    let sql = match backend {
        super::Backend::Postgres => format!("{scope} ORDER BY id FOR UPDATE"),
        super::Backend::Sqlite => format!(
            "UPDATE sessions SET updated_at = updated_at WHERE id IN ({scope}) RETURNING id"
        ),
    };
    let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql));
    for bind in binds {
        query = query.bind((*bind).to_string());
    }
    Ok(query.fetch_all(&mut **tx).await?)
}

fn parse_datetime(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).map_or_else(|_| Utc::now(), |dt| dt.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::init_memory;

    #[test]
    fn only_a_uuid_is_a_signed_in_users_id() {
        assert!(!is_local_user("95624051-4a7d-45ad-bfbe-56110878be91"));
        for local in [
            "anon-95624051-4a7d-45ad-bfbe-56110878be91",
            "local-95624051-4a7d-45ad-bfbe-56110878be91",
            "web-user-1",
            "web-1",
            "95624051",
            "956240514a7d45adbfbe56110878be91",
            "{95624051-4a7d-45ad-bfbe-56110878be91}",
            "",
        ] {
            assert!(is_local_user(local), "{local}");
        }
    }

    async fn setup() -> SessionRepo {
        let pool = init_memory().await.unwrap();

        // Create a test user
        sqlx::query("INSERT INTO users (id) VALUES ('test-user')")
            .execute(pool.pool())
            .await
            .unwrap();

        SessionRepo::new(pool)
    }

    #[tokio::test]
    async fn test_find_or_create_session() {
        let repo = setup().await;

        let session = repo
            .find_or_create("test-user", "discord", "channel-123", "orin")
            .await
            .unwrap();

        assert_eq!(session.channel, "discord");
        assert_eq!(session.channel_id, "channel-123");

        // Should return same session
        let session2 = repo
            .find_or_create("test-user", "discord", "channel-123", "orin")
            .await
            .unwrap();

        assert_eq!(session.id, session2.id);
    }

    #[tokio::test]
    async fn only_the_newest_exchange_can_be_answered_again() {
        let repo = setup().await;
        let session = repo
            .find_or_create("test-user", "web", "c", "orin")
            .await
            .unwrap();
        for (asked, reply) in [("one", "1"), ("two", "2")] {
            repo.add_turn(&session.id, asked, reply, TurnMemories::default())
                .await
                .unwrap();
        }
        let messages = repo.get_messages(&session.id, 10).await.unwrap();
        let (first, last) = (messages[1].id.clone(), messages[3].id.clone());

        // An older reply, or one from another chat, removes nothing
        assert!(
            !repo
                .remove_last_exchange(&session.id, &first)
                .await
                .unwrap()
        );
        assert!(!repo.remove_last_exchange("other", &last).await.unwrap());
        assert!(repo.remove_last_exchange(&session.id, &last).await.unwrap());
        // Asking twice never reaches the exchange before it
        assert!(!repo.remove_last_exchange(&session.id, &last).await.unwrap());
        let left = repo.get_messages(&session.id, 10).await.unwrap();
        assert_eq!(left.len(), 2);
        assert_eq!(left[1].content, "1");
    }

    #[tokio::test]
    async fn test_add_and_get_messages() {
        let repo = setup().await;

        let session = repo
            .find_or_create("test-user", "voice", "local", "orin")
            .await
            .unwrap();

        repo.add_message(&session.id, MessageRole::User, "Hello")
            .await
            .unwrap();
        repo.add_message(&session.id, MessageRole::Assistant, "Hi there!")
            .await
            .unwrap();

        let messages = repo.get_messages(&session.id, 10).await.unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content, "Hello");
        assert_eq!(messages[1].content, "Hi there!");
        assert!(messages[0].thread_id.is_none());
    }

    #[tokio::test]
    async fn test_thread_messages() {
        let repo = setup().await;

        let session = repo
            .find_or_create("test-user", "discord", "channel-123", "orin")
            .await
            .unwrap();

        // Add root-level message
        repo.add_message(&session.id, MessageRole::User, "Root message")
            .await
            .unwrap();

        // Add threaded messages
        repo.add_message_with_thread(
            &session.id,
            MessageRole::User,
            "Thread message 1",
            Some("thread-abc"),
        )
        .await
        .unwrap();
        repo.add_message_with_thread(
            &session.id,
            MessageRole::Assistant,
            "Thread reply 1",
            Some("thread-abc"),
        )
        .await
        .unwrap();

        // Get all messages
        let all = repo.get_messages(&session.id, 10).await.unwrap();
        assert_eq!(all.len(), 3);

        // Get only root-level messages
        let root = repo
            .get_messages_in_thread(&session.id, None, 10)
            .await
            .unwrap();
        assert_eq!(root.len(), 1);
        assert_eq!(root[0].content, "Root message");

        // Get only threaded messages
        let threaded = repo
            .get_messages_in_thread(&session.id, Some("thread-abc"), 10)
            .await
            .unwrap();
        assert_eq!(threaded.len(), 2);
        assert_eq!(threaded[0].content, "Thread message 1");
        assert_eq!(threaded[1].content, "Thread reply 1");
    }

    #[tokio::test]
    async fn test_message_count() {
        let repo = setup().await;

        let session = repo
            .find_or_create("test-user", "slack", "channel-456", "orin")
            .await
            .unwrap();

        assert_eq!(repo.message_count(&session.id).await.unwrap(), 0);

        repo.add_message(&session.id, MessageRole::User, "Test")
            .await
            .unwrap();

        assert_eq!(repo.message_count(&session.id).await.unwrap(), 1);
    }

    /// Seed memory rows as `(id, user, source session, source channel)`,
    /// each with a vector
    async fn seed_memories(repo: &SessionRepo, rows: &[(&str, &str, Option<&str>, Option<&str>)]) {
        let memories = MemoryRepo::new(repo.pool.clone());
        for (id, user, session, channel) in rows {
            sqlx::query(
                "INSERT INTO memories (id, user_id, category, content, source_session_id, source_channel) \
                 VALUES ($1, $2, 'fact', 'remembered', $3, $4)",
            )
            .bind((*id).to_string())
            .bind((*user).to_string())
            .bind(session.map(str::to_string))
            .bind(channel.map(str::to_string))
            .execute(repo.pool.pool())
            .await
            .unwrap();
            assert!(
                memories
                    .set_embedding(id, &[0.1; crate::db::EMBEDDING_DIM])
                    .await
                    .unwrap()
            );
        }
    }

    #[tokio::test]
    async fn a_turn_moves_only_its_own_users_memories_from_its_session() {
        let repo = setup().await;
        sqlx::query("INSERT INTO users (id) VALUES ('someone-else')")
            .execute(repo.pool.pool())
            .await
            .unwrap();
        let run = repo
            .find_or_create("test-user", "ws_push", "test-user", "orin")
            .await
            .unwrap();
        let other = repo
            .find_or_create("test-user", "web", "conv-2", "orin")
            .await
            .unwrap();
        let chat = repo
            .find_or_create("test-user", "web", "conv-1", "orin")
            .await
            .unwrap();
        seed_memories(
            &repo,
            &[
                ("mine", "test-user", Some(&run.id), Some("ws_push")),
                ("theirs", "someone-else", Some(&run.id), Some("ws_push")),
                ("elsewhere", "test-user", Some(&other.id), Some("web")),
            ],
        )
        .await;

        let ids = ["mine", "theirs", "elsewhere"].map(str::to_string);
        assert!(
            repo.add_turn(
                &chat.id,
                "Hi",
                "Hello",
                TurnMemories {
                    session_id: &run.id,
                    ids: &ids,
                },
            )
            .await
            .unwrap()
        );

        let mut sources: Vec<(String, String)> =
            sqlx::query_as("SELECT id, source_session_id FROM memories")
                .fetch_all(repo.pool.pool())
                .await
                .unwrap();
        sources.sort();
        assert_eq!(
            sources,
            [
                ("elsewhere".to_string(), other.id.clone()),
                ("mine".to_string(), chat.id.clone()),
                ("theirs".to_string(), run.id.clone()),
            ]
        );
    }

    /// Assert exactly these memories are left, each still with its vector
    /// and no vector without its memory
    async fn assert_memories_left(repo: &SessionRepo, expected: &[&str]) {
        let mut expected: Vec<String> = expected.iter().map(|id| (*id).to_string()).collect();
        expected.sort();
        // Sorted here: the backends collate punctuation differently
        let mut memories: Vec<String> = sqlx::query_scalar("SELECT id FROM memories")
            .fetch_all(repo.pool.pool())
            .await
            .unwrap();
        memories.sort();
        let mut vectors: Vec<String> = sqlx::query_scalar("SELECT memory_id FROM memories_vec")
            .fetch_all(repo.pool.pool())
            .await
            .unwrap();
        vectors.sort();
        assert_eq!(memories, expected, "memories left");
        assert_eq!(vectors, expected, "vectors left");
    }

    #[tokio::test]
    async fn deletes_one_web_conversation_and_only_that_users() {
        let repo = setup().await;
        sqlx::query("INSERT INTO users (id) VALUES ('other-user')")
            .execute(repo.pool.pool())
            .await
            .unwrap();

        let mine = repo
            .find_or_create("test-user", "web", "conv-1", "orin")
            .await
            .unwrap();
        let kept = repo
            .find_or_create("test-user", "web", "conv-2", "orin")
            .await
            .unwrap();
        let theirs = repo
            .find_or_create("other-user", "web", "conv-1", "orin")
            .await
            .unwrap();
        let discord = repo
            .find_or_create("test-user", "discord", "conv-1", "orin")
            .await
            .unwrap();
        // Scheduled runs deliver into the app's open chat, never a chat the
        // app can name, so deleting one chat leaves them
        let pushed = repo
            .find_or_create("test-user", "ws_push", "test-user", "orin")
            .await
            .unwrap();
        for session in [&mine, &kept, &theirs, &discord, &pushed] {
            repo.add_message(&session.id, MessageRole::User, "hello")
                .await
                .unwrap();
        }
        seed_memories(
            &repo,
            &[
                (
                    "from-this-chat",
                    "test-user",
                    Some(mine.id.as_str()),
                    Some("web"),
                ),
                (
                    "from-another-chat",
                    "test-user",
                    Some(kept.id.as_str()),
                    Some("web"),
                ),
                (
                    "from-their-chat",
                    "other-user",
                    Some(theirs.id.as_str()),
                    Some("web"),
                ),
                (
                    "from-a-push",
                    "test-user",
                    Some(pushed.id.as_str()),
                    Some("ws_push"),
                ),
                // A turn that finished after its chat was deleted
                ("chat-gone", "test-user", Some("gone-session"), Some("web")),
                ("push-gone", "test-user", Some("gone-push"), Some("ws_push")),
                (
                    "their-chat-gone",
                    "other-user",
                    Some("gone-session"),
                    Some("web"),
                ),
                ("unsourced", "test-user", None, Some("web")),
            ],
        )
        .await;

        let deleted = repo
            .delete_web_conversations("test-user", Some("conv-1"))
            .await
            .unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(repo.message_count(&mine.id).await.unwrap(), 0);
        for session in [&kept, &theirs, &discord, &pushed] {
            assert_eq!(repo.message_count(&session.id).await.unwrap(), 1);
        }
        assert_memories_left(
            &repo,
            &[
                "from-another-chat",
                "from-their-chat",
                "from-a-push",
                "their-chat-gone",
                "unsourced",
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn clearing_all_chats_deletes_every_app_conversation_and_memory() {
        let repo = setup().await;
        sqlx::query("INSERT INTO users (id) VALUES ('other-user')")
            .execute(repo.pool.pool())
            .await
            .unwrap();
        let chat = repo
            .find_or_create("test-user", "web", "conv-1", "orin")
            .await
            .unwrap();
        let pushed = repo
            .find_or_create("test-user", "ws_push", "test-user", "orin")
            .await
            .unwrap();
        let telegram = repo
            .find_or_create("test-user", "telegram", "chat-1", "orin")
            .await
            .unwrap();
        let theirs = repo
            .find_or_create("other-user", "ws_push", "other-user", "orin")
            .await
            .unwrap();
        for session in [&chat, &pushed, &telegram, &theirs] {
            repo.add_message(&session.id, MessageRole::User, "hello")
                .await
                .unwrap();
        }
        seed_memories(
            &repo,
            &[
                (
                    "from-a-chat",
                    "test-user",
                    Some(chat.id.as_str()),
                    Some("web"),
                ),
                (
                    "from-a-push",
                    "test-user",
                    Some(pushed.id.as_str()),
                    Some("ws_push"),
                ),
                (
                    "from-telegram",
                    "test-user",
                    Some(telegram.id.as_str()),
                    Some("telegram"),
                ),
                (
                    "from-their-push",
                    "other-user",
                    Some(theirs.id.as_str()),
                    Some("ws_push"),
                ),
                ("unsourced-web", "test-user", None, Some("web")),
                ("empty-source-web", "test-user", Some(""), Some("web")),
                ("chat-gone", "test-user", Some("gone-session"), Some("web")),
                ("from-life-json", "test-user", Some(""), Some("life.json")),
                ("unsourced-telegram", "test-user", None, Some("telegram")),
                ("their-unsourced-web", "other-user", None, Some("web")),
                // Saved before sources were recorded: no session or channel
                // says where they came from, so they stay
                ("no-source-or-channel", "test-user", None, None),
                ("empty-source-and-channel", "test-user", Some(""), Some("")),
            ],
        )
        .await;

        assert_eq!(
            repo.delete_web_conversations("test-user", None)
                .await
                .unwrap(),
            2
        );
        for session in [&chat, &pushed] {
            assert_eq!(repo.message_count(&session.id).await.unwrap(), 0);
        }
        for session in [&telegram, &theirs] {
            assert_eq!(repo.message_count(&session.id).await.unwrap(), 1);
        }
        let mut sessions: Vec<String> = repo
            .list_all()
            .await
            .unwrap()
            .into_iter()
            .map(|session| session.id)
            .collect();
        sessions.sort();
        let mut expected = vec![telegram.id.clone(), theirs.id.clone()];
        expected.sort();
        assert_eq!(sessions, expected);
        assert_memories_left(
            &repo,
            &[
                "from-telegram",
                "from-their-push",
                "from-life-json",
                "unsourced-telegram",
                "their-unsourced-web",
                "no-source-or-channel",
                "empty-source-and-channel",
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn clearing_chats_with_sync_leaves_tombstones_and_other_devices_memories() {
        let repo = setup().await;
        let chat = repo
            .find_or_create("test-user", "web", "conv-1", "orin")
            .await
            .unwrap();
        seed_memories(
            &repo,
            &[
                (
                    "never-synced",
                    "test-user",
                    Some(chat.id.as_str()),
                    Some("web"),
                ),
                ("pushed", "test-user", Some(chat.id.as_str()), Some("web")),
                (
                    "pulled-back",
                    "test-user",
                    Some(chat.id.as_str()),
                    Some("web"),
                ),
                // Synced from another device's web chat: its session is there
                (
                    "other-device",
                    "test-user",
                    Some("their-session"),
                    Some("web"),
                ),
            ],
        )
        .await;
        for (id, synced, cloud, origin) in [
            ("pushed", true, false, None),
            ("pulled-back", true, true, None),
            ("other-device", true, true, Some("device-b")),
        ] {
            sqlx::query(
                "UPDATE memories SET synced_at = CASE WHEN $1 = 1 THEN '2026-01-01 00:00:00' END, \
                 synced_updated_at = CASE WHEN $1 = 1 THEN updated_at END, \
                 cloud_id = CASE WHEN $2 = 1 THEN 'cloud-' || id END, origin_device_id = $3 \
                 WHERE id = $4",
            )
            .bind(i64::from(synced))
            .bind(i64::from(cloud))
            .bind(origin.map(str::to_string))
            .bind(id.to_string())
            .execute(repo.pool.pool())
            .await
            .unwrap();
        }

        repo.delete_web_conversations("test-user", None)
            .await
            .unwrap();

        // The never-synced memory is gone; the synced ones stay as tombstones
        // the next push sends; the other device's memory is untouched
        let rows: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT id, deleted_at FROM memories ORDER BY id")
                .fetch_all(repo.pool.pool())
                .await
                .unwrap();
        let ids: Vec<&str> = rows.iter().map(|row| row.0.as_str()).collect();
        assert_eq!(ids, ["other-device", "pulled-back", "pushed"]);
        for (id, deleted_at) in &rows {
            if id == "other-device" {
                assert!(deleted_at.is_none(), "{id} kept");
            } else {
                assert!(deleted_at.is_some(), "{id} is a tombstone");
            }
        }
        let vectors: Vec<String> = sqlx::query_scalar("SELECT memory_id FROM memories_vec")
            .fetch_all(repo.pool.pool())
            .await
            .unwrap();
        assert_eq!(vectors, ["other-device"]);

        let pending: Vec<String> = MemoryRepo::new(repo.pool.clone())
            .unsynced_for("test-user")
            .await
            .unwrap()
            .into_iter()
            .map(|memory| memory.id)
            .collect();
        // Both tombstones wait for the next push; the kept memory does not
        assert!(pending.contains(&"pushed".to_string()));
        assert!(pending.contains(&"pulled-back".to_string()));
        assert!(!pending.contains(&"other-device".to_string()));
    }

    #[tokio::test]
    async fn a_memory_for_a_deleted_chat_is_never_stored() {
        use crate::db::{Memory, MemoryCategory};

        let repo = setup().await;
        let memories = MemoryRepo::new(repo.pool.clone());
        let chat = repo
            .find_or_create("test-user", "web", "conv-1", "orin")
            .await
            .unwrap();
        repo.delete_web_conversations("test-user", Some("conv-1"))
            .await
            .unwrap();

        // Background extraction or the memory tool finishing after the delete
        let late = Memory::new(
            "test-user".to_string(),
            MemoryCategory::Fact,
            "likes tea".to_string(),
        )
        .with_source(chat.id.clone(), "web".to_string())
        .with_embedding(vec![0.1; crate::db::EMBEDDING_DIM]);
        assert!(!memories.add(&late).await.unwrap());
        assert_memories_left(&repo, &[]).await;

        // A memory from no session is stored as before
        let unsourced = Memory::new(
            "test-user".to_string(),
            MemoryCategory::Fact,
            "likes coffee".to_string(),
        )
        .with_embedding(vec![0.1; crate::db::EMBEDDING_DIM]);
        assert!(memories.add(&unsourced).await.unwrap());
        assert_memories_left(&repo, &[unsourced.id.as_str()]).await;
    }

    #[tokio::test]
    async fn pruning_sessions_deletes_the_memories_extracted_from_them() {
        let repo = setup().await;
        let old = repo
            .find_or_create("test-user", "web", "conv-old", "orin")
            .await
            .unwrap();
        let fresh = repo
            .find_or_create("test-user", "web", "conv-new", "orin")
            .await
            .unwrap();
        sqlx::query("UPDATE sessions SET updated_at = '2000-01-01T00:00:00+00:00' WHERE id = $1")
            .bind(old.id.clone())
            .execute(repo.pool.pool())
            .await
            .unwrap();
        seed_memories(
            &repo,
            &[
                ("from-old", "test-user", Some(old.id.as_str()), Some("web")),
                (
                    "from-fresh",
                    "test-user",
                    Some(fresh.id.as_str()),
                    Some("web"),
                ),
                ("unsourced", "test-user", None, None),
            ],
        )
        .await;

        assert_eq!(
            repo.prune_older_than(30).await.unwrap(),
            Pruned {
                sessions: 1,
                memories: 1
            }
        );
        assert_memories_left(&repo, &["from-fresh", "unsourced"]).await;
    }

    #[tokio::test]
    async fn never_hands_one_users_web_chat_to_another() {
        let repo = setup().await;
        sqlx::query("INSERT INTO users (id) VALUES ('other-user')")
            .execute(repo.pool.pool())
            .await
            .unwrap();
        let mine = repo
            .find_or_create("test-user", "web", "conv-1", "orin")
            .await
            .unwrap();
        let theirs = repo
            .find_or_create("other-user", "web", "conv-1", "orin")
            .await
            .unwrap();
        assert_ne!(mine.id, theirs.id);
        assert_eq!(theirs.user_id, "other-user");
    }

    #[tokio::test]
    async fn counts_only_a_users_own_web_conversations() {
        let repo = setup().await;
        sqlx::query("INSERT INTO users (id) VALUES ('other-user')")
            .execute(repo.pool.pool())
            .await
            .unwrap();
        for channel_id in ["conv-1", "conv-2"] {
            let session = repo
                .find_or_create("test-user", "web", channel_id, "orin")
                .await
                .unwrap();
            repo.add_message(&session.id, MessageRole::User, "hello")
                .await
                .unwrap();
        }
        // A first message that got no reply keeps none
        repo.find_or_create("test-user", "web", "conv-empty", "orin")
            .await
            .unwrap();
        // Another agent in the same conversation is still one conversation
        repo.find_or_create_with_agent("test-user", "web", "conv-1", "orin", "helper")
            .await
            .unwrap();
        repo.find_or_create("test-user", "discord", "chan", "orin")
            .await
            .unwrap();
        repo.find_or_create("other-user", "web", "conv-9", "orin")
            .await
            .unwrap();

        assert_eq!(repo.count_web_conversations("test-user").await.unwrap(), 2);
        assert!(
            repo.web_conversation_exists("test-user", "conv-1")
                .await
                .unwrap()
        );
        assert!(
            !repo
                .web_conversation_exists("test-user", "conv-empty")
                .await
                .unwrap()
        );
        assert!(
            !repo
                .web_conversation_exists("test-user", "conv-9")
                .await
                .unwrap()
        );
        assert!(
            !repo
                .web_conversation_exists("test-user", "chan")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn clears_all_of_a_users_web_conversations() {
        let repo = setup().await;
        for channel_id in ["conv-1", "conv-2"] {
            let session = repo
                .find_or_create("test-user", "web", channel_id, "orin")
                .await
                .unwrap();
            repo.add_message(&session.id, MessageRole::User, "hello")
                .await
                .unwrap();
        }
        let discord = repo
            .find_or_create("test-user", "discord", "chan", "orin")
            .await
            .unwrap();

        assert_eq!(
            repo.delete_web_conversations("test-user", None)
                .await
                .unwrap(),
            2
        );
        assert_eq!(repo.message_count(&discord.id).await.unwrap(), 0);
        assert_eq!(
            repo.list_all()
                .await
                .unwrap()
                .iter()
                .map(|session| session.id.clone())
                .collect::<Vec<_>>(),
            vec![discord.id.clone()]
        );
    }
}
