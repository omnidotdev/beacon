//! Memory repository for long-term memory storage

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use sqlx::Row;
use sqlx::any::AnyRow;

use super::{Backend, DbPool};
use crate::Result;

/// Half-life for temporal decay (in days)
const DECAY_HALF_LIFE_DAYS: f64 = 7.0;

/// Weight of temporal decay in combined scoring (0.0 = no decay effect, 1.0 = full effect)
const DECAY_WEIGHT: f64 = 0.3;

/// Compute temporal decay factor for a memory based on its `accessed_at` timestamp.
///
/// Uses exponential decay with a configurable half-life.
/// Returns a value in `[0.0, 1.0]` where 1.0 means just accessed and ~0.0 means very old.
#[must_use]
pub fn temporal_decay_factor(accessed_at: &DateTime<Utc>, now: &DateTime<Utc>) -> f64 {
    #[allow(clippy::cast_precision_loss)]
    let elapsed_days = (*now - *accessed_at).num_seconds().max(0) as f64 / 86400.0;
    // Exponential decay: 2^(-t/half_life)
    (-elapsed_days / DECAY_HALF_LIFE_DAYS).exp2()
}

use agent_core::knowledge::cosine_similarity;

/// Candidate for MMR re-ranking
struct MmrCandidate {
    memory: Memory,
    score: f64,
}

/// Apply Maximal Marginal Relevance re-ranking to a list of scored candidates.
///
/// Iteratively selects candidates that balance relevance (score) with diversity
/// (dissimilarity to already-selected items). Lambda controls the trade-off:
/// higher lambda favors relevance, lower lambda favors diversity.
fn mmr_rerank(candidates: Vec<MmrCandidate>, limit: usize, lambda: f64) -> Vec<Memory> {
    if candidates.is_empty() || limit == 0 {
        return Vec::new();
    }

    let mut remaining: Vec<MmrCandidate> = candidates;
    let mut selected: Vec<(Memory, Option<Vec<f32>>)> = Vec::with_capacity(limit);

    // Normalize scores to [0, 1] for MMR calculation
    let max_score = remaining
        .iter()
        .map(|c| c.score)
        .fold(f64::NEG_INFINITY, f64::max);
    let min_score = remaining
        .iter()
        .map(|c| c.score)
        .fold(f64::INFINITY, f64::min);
    let score_range = max_score - min_score;

    while selected.len() < limit && !remaining.is_empty() {
        let mut best_idx = 0;
        let mut best_mmr = f64::NEG_INFINITY;

        for (i, candidate) in remaining.iter().enumerate() {
            let relevance = if score_range > f64::EPSILON {
                (candidate.score - min_score) / score_range
            } else {
                1.0
            };

            // Max similarity to any already-selected item
            let max_sim = if selected.is_empty() {
                0.0
            } else {
                candidate.memory.embedding.as_ref().map_or(0.0, |emb| {
                    selected
                        .iter()
                        .filter_map(|(_, sel_emb)| {
                            sel_emb
                                .as_ref()
                                .map(|se| f64::from(cosine_similarity(emb, se)))
                        })
                        .fold(0.0_f64, f64::max)
                })
            };

            let mmr_score = lambda.mul_add(relevance, -((1.0 - lambda) * max_sim));
            if mmr_score > best_mmr {
                best_mmr = mmr_score;
                best_idx = i;
            }
        }

        let chosen = remaining.swap_remove(best_idx);
        let emb = chosen.memory.embedding.clone();
        selected.push((chosen.memory, emb));
    }

    selected.into_iter().map(|(m, _)| m).collect()
}

/// A memory the sync API does not have as it is here: never synced, or
/// changed since the `updated_at` it was last synced at
const UNSYNCED: &str = "(synced_updated_at IS NULL OR synced_updated_at <> updated_at)";

/// The opposite of [`UNSYNCED`]: the sync API has the memory as it is here
const UNSYNCED_NOT: &str = "(synced_updated_at IS NOT NULL AND synced_updated_at = updated_at)";

/// A local write's `updated_at`: RFC 3339 to the microsecond, so two writes
/// in the same second differ, and the sync marks tell them apart
fn write_stamp() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

/// The `SET` list that leaves a tombstone none of its memory's content
const TOMBSTONE_CLEARED: &str = "content = '', tags = '[]', content_hash = NULL, \
     embedding = NULL, source_session_id = NULL, source_channel = NULL";

/// Column list for all memory SELECT queries
const MEMORY_COLUMNS: &str = "id, user_id, category, content, tags, pinned, access_count, created_at, accessed_at, embedding, source_session_id, source_channel, content_hash, origin_device_id, updated_at, deleted_at, synced_at, cloud_id";

/// `memories` with each content once, keeping the first that has it. Sync
/// never merges memories, so devices that learned the same fact each keep
/// their own memory of it; whatever reads memories shows it once
fn dedupe_by_content(memories: Vec<Memory>) -> Vec<Memory> {
    let mut seen = std::collections::HashSet::new();
    memories
        .into_iter()
        .filter(|memory| {
            let key = memory
                .content_hash
                .clone()
                .unwrap_or_else(|| Memory::compute_content_hash(&memory.content));
            seen.insert(key)
        })
        .collect()
}

/// Memories from fetched rows, skipping any row that fails to decode
fn memories_from_rows(rows: &[AnyRow]) -> Vec<Memory> {
    rows.iter()
        .filter_map(|row| row_to_memory_row(row).ok())
        .map(MemoryRow::into_memory)
        .collect()
}

/// Insert or replace a memory's vector
///
/// sqlite-vec tables are virtual, and `SQLite` has no upsert for virtual
/// tables, so there the old vector is deleted first; pgvector upserts
async fn upsert_vector(
    conn: &mut sqlx::AnyConnection,
    backend: Backend,
    memory_id: &str,
    embedding: &[f32],
) -> Result<()> {
    let sql = match backend {
        Backend::Sqlite => {
            sqlx::query("DELETE FROM memories_vec WHERE memory_id = $1")
                .bind(memory_id.to_string())
                .execute(&mut *conn)
                .await?;
            "INSERT INTO memories_vec (memory_id, embedding) VALUES ($1, $2)"
        }
        Backend::Postgres => {
            "INSERT INTO memories_vec (memory_id, embedding) VALUES ($1, $2::vector)
             ON CONFLICT (memory_id) DO UPDATE SET embedding = excluded.embedding"
        }
    };

    super::encode_embedding(backend, embedding)
        .bind(sqlx::query(sql).bind(memory_id.to_string()))
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Map a database row to a `MemoryRow`
fn row_to_memory_row(row: &AnyRow) -> Result<MemoryRow> {
    Ok(MemoryRow {
        id: row.try_get(0)?,
        user_id: row.try_get(1)?,
        category: row.try_get(2)?,
        content: row.try_get(3)?,
        tags: row.try_get(4)?,
        pinned: row.try_get(5)?,
        access_count: row.try_get(6)?,
        created_at: row.try_get(7)?,
        accessed_at: row.try_get(8)?,
        embedding: row.try_get(9)?,
        source_session_id: row.try_get(10)?,
        source_channel: row.try_get(11)?,
        content_hash: row.try_get(12)?,
        origin_device_id: row.try_get(13)?,
        updated_at: row.try_get(14)?,
        deleted_at: row.try_get(15)?,
        synced_at: row.try_get(16)?,
        cloud_id: row.try_get(17)?,
    })
}

/// Memory categories
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryCategory {
    /// User preferences (how they like things done)
    Preference,
    /// Facts about the user or their environment
    Fact,
    /// Corrections from user feedback
    Correction,
    /// General learned information
    General,
}

impl MemoryCategory {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Preference => "preference",
            Self::Fact => "fact",
            Self::Correction => "correction",
            Self::General => "general",
        }
    }

    #[must_use]
    pub fn from_str_value(s: &str) -> Option<Self> {
        match s {
            "preference" => Some(Self::Preference),
            "fact" => Some(Self::Fact),
            "correction" => Some(Self::Correction),
            "general" => Some(Self::General),
            _ => None,
        }
    }
}

impl std::fmt::Display for MemoryCategory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// A memory item stored in the database
#[derive(Debug, Clone)]
pub struct Memory {
    pub id: String,
    pub user_id: String,
    pub category: MemoryCategory,
    pub content: String,
    pub tags: Vec<String>,
    pub pinned: bool,
    pub access_count: u32,
    pub created_at: DateTime<Utc>,
    pub accessed_at: DateTime<Utc>,
    /// Optional embedding for vector search
    pub embedding: Option<Vec<f32>>,
    /// Source session ID (where this memory was learned)
    pub source_session_id: Option<String>,
    /// Source channel (where this memory was learned)
    pub source_channel: Option<String>,
    /// SHA-256 hash of content for dedup across devices
    pub content_hash: Option<String>,
    /// Device ID that originally created this memory
    pub origin_device_id: Option<String>,
    /// Last time this memory was modified
    pub updated_at: String,
    /// Soft-delete tombstone timestamp
    pub deleted_at: Option<String>,
    /// Last time this memory was synced to the cloud
    pub synced_at: Option<String>,
    /// API-side UUID for cross-device identity
    pub cloud_id: Option<String>,
}

impl Memory {
    /// Create a new memory item
    #[must_use]
    pub fn new(user_id: String, category: MemoryCategory, content: String) -> Self {
        let now = Utc::now();
        let content_hash = Self::compute_content_hash(&content);
        Self {
            id: format!("mem_{}", Uuid::new_v4()),
            user_id,
            category,
            content,
            tags: Vec::new(),
            pinned: false,
            access_count: 0,
            created_at: now,
            accessed_at: now,
            embedding: None,
            source_session_id: None,
            source_channel: None,
            content_hash: Some(content_hash),
            origin_device_id: None,
            updated_at: now.to_rfc3339(),
            deleted_at: None,
            synced_at: None,
            cloud_id: None,
        }
    }

    /// Compute SHA-256 hash of content for dedup
    #[must_use]
    pub fn compute_content_hash(content: &str) -> String {
        use sha2::{Digest, Sha256};

        let mut hasher = Sha256::new();
        hasher.update(content.as_bytes());
        hex::encode(hasher.finalize())
    }

    /// Add a tag to this memory
    #[must_use]
    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.push(tag.into());
        self
    }

    /// Mark this memory as pinned
    #[must_use]
    pub const fn pinned(mut self) -> Self {
        self.pinned = true;
        self
    }

    /// Set the embedding for this memory
    #[must_use]
    pub fn with_embedding(mut self, embedding: Vec<f32>) -> Self {
        self.embedding = Some(embedding);
        self
    }

    /// Set the source session and channel
    #[must_use]
    pub fn with_source(mut self, session_id: String, channel: String) -> Self {
        self.source_session_id = Some(session_id);
        self.source_channel = Some(channel);
        self
    }
}

/// Memory repository for database operations
#[derive(Debug, Clone)]
pub struct MemoryRepo {
    pool: DbPool,
}

/// A delete of a deleted account's memory, waiting for a push
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountDelete {
    /// The memory's id, which the sync API knows it by
    pub memory_id: String,
    /// When it was deleted
    pub deleted_at: String,
}

impl MemoryRepo {
    /// Create a new memory repository
    #[must_use]
    pub const fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    /// Add a new memory, returning whether it was stored
    ///
    /// A memory taken from a session is stored only while that session
    /// exists, so a turn that finishes after its chat was deleted leaves
    /// nothing behind
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn add(&self, memory: &Memory) -> Result<bool> {
        let backend = self.pool.backend();
        let session_id = memory
            .source_session_id
            .as_deref()
            .filter(|id| !id.is_empty());
        let mut tx = self.pool.pool().begin().await?;
        // On Postgres a key share lock makes a delete of the session wait for
        // this insert. Deletes lock their sessions first, so either the delete
        // then finds this memory, or this finds the session gone. On `SQLite`
        // the insert checks the session itself, in one statement: a read
        // first would make the insert upgrade to a write, which fails at once
        // with "database is locked" when another connection is writing
        if let (Some(session_id), Backend::Postgres) = (session_id, backend) {
            let session: Option<String> =
                sqlx::query_scalar("SELECT id FROM sessions WHERE id = $1 FOR KEY SHARE")
                    .bind(session_id.to_string())
                    .fetch_optional(&mut *tx)
                    .await?;
            if session.is_none() {
                return Ok(false);
            }
        }
        let stored = Self::insert(&mut tx, backend, memory, session_id).await?;
        tx.commit().await?;
        Ok(stored)
    }

    /// Delete the memories matching `condition` (a `WHERE` clause over
    /// `memories`, its placeholders bound in order from `binds`), then
    /// exactly their vectors, returning how many were deleted
    ///
    /// A memory that sync never sent anywhere is removed outright. One the
    /// sync API may hold a copy of (pushed, pulled, or in a push still out)
    /// becomes a tombstone instead: marked unsynced, so the next push tells
    /// the sync API to delete its copy, and a later pull cannot bring it
    /// back. A tombstone keeps only its id, cloud id, delete time, and sync
    /// fields: its content, tags, hash, source, and embedding go at once.
    /// Each memory is deleted by its own id, here and at the sync API
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub(crate) async fn delete_where(
        tx: &mut sqlx::Transaction<'_, sqlx::Any>,
        condition: &str,
        binds: &[&str],
    ) -> Result<usize> {
        let removed = format!(
            "DELETE FROM memories WHERE ({condition}) AND deleted_at IS NULL \
             AND synced_at IS NULL AND synced_updated_at IS NULL AND cloud_id IS NULL \
             AND push_attempted_at IS NULL RETURNING id"
        );
        let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(removed));
        for bind in binds {
            query = query.bind((*bind).to_string());
        }
        let mut ids = query.fetch_all(&mut **tx).await?;

        // The placeholders after the condition's own, so `binds` keep theirs
        let now = format!("${}", binds.len() + 1);
        let tombstoned = format!(
            "UPDATE memories SET deleted_at = {now}, updated_at = {now}, \
             {TOMBSTONE_CLEARED} WHERE ({condition}) AND deleted_at IS NULL RETURNING id"
        );
        let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(tombstoned));
        for bind in binds {
            query = query.bind((*bind).to_string());
        }
        ids.extend(query.bind(write_stamp()).fetch_all(&mut **tx).await?);
        Self::delete_vectors(tx, &ids).await?;
        Ok(ids.len())
    }

    /// Remove the memories matching `condition` outright, tombstones
    /// included, then exactly their vectors, returning how many were
    /// removed. For deleting an account, whose rows nothing may keep
    /// pointing at
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub(crate) async fn purge_where(
        tx: &mut sqlx::Transaction<'_, sqlx::Any>,
        condition: &str,
        binds: &[&str],
    ) -> Result<usize> {
        // The sync API may hold copies of some: their deletes wait, apart
        // from the account, for the next push
        let outbox = format!(
            "INSERT INTO memory_sync_deletes (memory_id, user_id, deleted_at) \
             SELECT id, user_id, COALESCE(deleted_at, ${}) FROM memories \
             WHERE ({condition}) AND (synced_at IS NOT NULL OR synced_updated_at IS NOT NULL \
             OR cloud_id IS NOT NULL OR push_attempted_at IS NOT NULL) \
             AND NOT (deleted_at IS NOT NULL AND {UNSYNCED_NOT}) \
             ON CONFLICT (memory_id) DO NOTHING",
            binds.len() + 1
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(outbox));
        for bind in binds {
            query = query.bind((*bind).to_string());
        }
        query.bind(write_stamp()).execute(&mut **tx).await?;

        let sql = format!("DELETE FROM memories WHERE {condition} RETURNING id");
        let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql));
        for bind in binds {
            query = query.bind((*bind).to_string());
        }
        let ids = query.fetch_all(&mut **tx).await?;
        Self::delete_vectors(tx, &ids).await?;
        Ok(ids.len())
    }

    /// Delete the vectors of exactly the given memories
    async fn delete_vectors(
        tx: &mut sqlx::Transaction<'_, sqlx::Any>,
        ids: &[String],
    ) -> Result<()> {
        // One statement per batch, within every backend's placeholder limit
        for batch in ids.chunks(super::session::ID_BATCH) {
            let sql = format!(
                "DELETE FROM memories_vec WHERE memory_id IN ({})",
                super::session::placeholders(batch.len())
            );
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
            for id in batch {
                query = query.bind(id.clone());
            }
            query.execute(&mut **tx).await?;
        }
        Ok(())
    }

    /// Insert a memory row (and its vector) inside a transaction. With
    /// `only_while_session`, the row is inserted only if that session exists,
    /// checked in the insert itself. Returns whether it was inserted
    async fn insert(
        tx: &mut sqlx::Transaction<'_, sqlx::Any>,
        backend: Backend,
        memory: &Memory,
        only_while_session: Option<&str>,
    ) -> Result<bool> {
        let tags_json = serde_json::to_string(&memory.tags).unwrap_or_else(|_| "[]".to_string());

        // Convert embedding to bytes if present
        let embedding_bytes = memory
            .embedding
            .as_ref()
            .map(|e| super::embedder::Embedder::to_bytes(e));

        let columns = "id, user_id, category, content, tags, pinned, access_count, created_at, accessed_at, embedding, source_session_id, source_channel, content_hash, origin_device_id, updated_at, deleted_at, synced_at, cloud_id";
        let values =
            "$1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18";
        let sql = if only_while_session.is_some() {
            format!(
                "INSERT INTO memories ({columns}) SELECT {values} \
                 WHERE EXISTS (SELECT 1 FROM sessions WHERE id = $19)"
            )
        } else {
            format!("INSERT INTO memories ({columns}) VALUES ({values})")
        };
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(memory.id.clone())
            .bind(memory.user_id.clone())
            .bind(memory.category.as_str())
            .bind(memory.content.clone())
            .bind(tags_json)
            .bind(i64::from(memory.pinned))
            .bind(i64::from(memory.access_count))
            .bind(memory.created_at.to_rfc3339())
            .bind(memory.accessed_at.to_rfc3339())
            .bind(embedding_bytes)
            .bind(memory.source_session_id.clone())
            .bind(memory.source_channel.clone())
            .bind(memory.content_hash.clone())
            .bind(memory.origin_device_id.clone())
            .bind(memory.updated_at.clone())
            .bind(memory.deleted_at.clone())
            .bind(memory.synced_at.clone())
            .bind(memory.cloud_id.clone());
        if let Some(session_id) = only_while_session {
            query = query.bind(session_id.to_string());
        }
        if query.execute(&mut **tx).await?.rows_affected() == 0 {
            return Ok(false);
        }

        // Also insert into vector table if embedding is present
        if let Some(ref embedding) = memory.embedding {
            upsert_vector(tx, backend, &memory.id, embedding).await?;
        }

        Ok(true)
    }

    /// Get a memory by ID (and update access stats)
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn get(&self, id: &str) -> Result<Option<Memory>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {MEMORY_COLUMNS} FROM memories WHERE id = $1 AND deleted_at IS NULL"
        )))
        .bind(id.to_string())
        .fetch_optional(self.pool.pool())
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };
        let memory = row_to_memory_row(&row)?;

        // Update access stats (RFC 3339, the format memories are created with
        // and parsed back in)
        sqlx::query(
            "UPDATE memories SET access_count = access_count + 1, accessed_at = $1 WHERE id = $2",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(id.to_string())
        .execute(self.pool.pool())
        .await?;

        Ok(Some(memory.into_memory()))
    }

    /// Get a memory by ID without updating access stats (for sync operations)
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn get_without_access_update(
        &self,
        user_id: &str,
        id: &str,
    ) -> Result<Option<Memory>> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {MEMORY_COLUMNS} FROM memories WHERE id = $1 AND user_id = $2"
        )))
        .bind(id.to_string())
        .bind(user_id.to_string())
        .fetch_optional(self.pool.pool())
        .await?
        .as_ref()
        .map(|row| row_to_memory_row(row).map(MemoryRow::into_memory))
        .transpose()
    }

    /// Get any user's memory by id, tombstones included, without counting
    /// an access. For callers that check its owner themselves
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn get_any_without_access_update(&self, id: &str) -> Result<Option<Memory>> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {MEMORY_COLUMNS} FROM memories WHERE id = $1"
        )))
        .bind(id.to_string())
        .fetch_optional(self.pool.pool())
        .await?
        .as_ref()
        .map(|row| row_to_memory_row(row).map(MemoryRow::into_memory))
        .transpose()
    }

    /// List memories for a user, optionally filtered by category
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn list(
        &self,
        user_id: &str,
        category: Option<MemoryCategory>,
    ) -> Result<Vec<Memory>> {
        let rows = if let Some(cat) = category {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT {MEMORY_COLUMNS} FROM memories
                 WHERE user_id = $1 AND category = $2 AND deleted_at IS NULL
                 ORDER BY pinned DESC, accessed_at DESC"
            )))
            .bind(user_id.to_string())
            .bind(cat.as_str())
            .fetch_all(self.pool.pool())
            .await?
        } else {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT {MEMORY_COLUMNS} FROM memories
                 WHERE user_id = $1 AND deleted_at IS NULL
                 ORDER BY pinned DESC, accessed_at DESC"
            )))
            .bind(user_id.to_string())
            .fetch_all(self.pool.pool())
            .await?
        };

        Ok(dedupe_by_content(memories_from_rows(&rows)))
    }

    /// Search memories by content (simple substring match)
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn search(&self, user_id: &str, query: &str) -> Result<Vec<Memory>> {
        // Lowercase both sides: SQLite's LIKE ignores ASCII case, Postgres's
        // does not
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {MEMORY_COLUMNS} FROM memories
             WHERE user_id = $1 AND (LOWER(content) LIKE $2 OR LOWER(tags) LIKE $2)
               AND deleted_at IS NULL
             ORDER BY pinned DESC, accessed_at DESC"
        )))
        .bind(user_id.to_string())
        .bind(format!("%{}%", query.to_lowercase()))
        .fetch_all(self.pool.pool())
        .await?;

        Ok(dedupe_by_content(memories_from_rows(&rows)))
    }

    /// Get memories for context injection (pinned + recent, up to `max_items`)
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn get_context(&self, user_id: &str, max_items: usize) -> Result<Vec<Memory>> {
        // Over-fetched, so copies of one memory do not leave it short
        #[allow(clippy::cast_possible_wrap)]
        let limit = max_items.saturating_mul(3) as i64;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {MEMORY_COLUMNS} FROM memories
             WHERE user_id = $1 AND deleted_at IS NULL
             ORDER BY pinned DESC, access_count DESC, accessed_at DESC LIMIT $2"
        )))
        .bind(user_id.to_string())
        .bind(limit)
        .fetch_all(self.pool.pool())
        .await?;

        let mut memories = dedupe_by_content(memories_from_rows(&rows));
        memories.truncate(max_items);
        Ok(memories)
    }

    /// Search memories by vector similarity with temporal decay and MMR diversity re-ranking.
    ///
    /// Over-fetches 3x candidates, applies temporal decay to distance scores,
    /// then uses MMR to select diverse results before returning the top `limit`.
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn search_similar(
        &self,
        user_id: &str,
        embedding: &[f32],
        limit: usize,
    ) -> Result<Vec<Memory>> {
        // Over-fetch 3x candidates for temporal decay + MMR re-ranking
        let fetch_limit = limit * 3;

        // Nearest vectors by L2 distance, joined back to memories to filter by user
        let prefixed_columns = MEMORY_COLUMNS
            .split(", ")
            .map(|c| format!("m.{c}"))
            .collect::<Vec<_>>()
            .join(", ");

        let nearest = match self.pool.backend() {
            Backend::Sqlite => {
                r"SELECT memory_id, distance
                  FROM memories_vec
                  WHERE embedding MATCH $1
                  ORDER BY distance
                  LIMIT $2"
            }
            Backend::Postgres => {
                r"SELECT memory_id, CAST(embedding <-> $1::vector AS DOUBLE PRECISION) AS distance
                  FROM memories_vec
                  ORDER BY embedding <-> $1::vector
                  LIMIT $2"
            }
        };
        let sql = format!(
            r"SELECT {prefixed_columns}, v.distance
              FROM memories m
              INNER JOIN ({nearest}) v ON m.id = v.memory_id
              WHERE m.user_id = $3 AND m.deleted_at IS NULL"
        );

        #[allow(clippy::cast_possible_wrap)]
        let rows = super::encode_embedding(self.pool.backend(), embedding)
            .bind(sqlx::query(sqlx::AssertSqlSafe(sql)))
            .bind(fetch_limit as i64)
            .bind(user_id.to_string())
            .fetch_all(self.pool.pool())
            .await?;

        let rows = rows.iter().filter_map(|row| {
            let memory_row = row_to_memory_row(row).ok()?;
            // distance is the 19th column (0-indexed 18)
            let distance: f64 = row.try_get(18).ok()?;
            Some((memory_row, distance))
        });

        let now = Utc::now();
        let mut candidates: Vec<MmrCandidate> = rows
            .map(|(row, distance)| {
                let memory = row.into_memory();
                let decay = temporal_decay_factor(&memory.accessed_at, &now);
                // Lower distance = better. Apply temporal decay as a bonus for recent memories.
                // Combined score: lower is better (subtract decay bonus)
                let combined = distance * DECAY_WEIGHT.mul_add(-decay, 1.0);
                // Invert so higher = better for MMR (MMR selects highest scores)
                let score = 1.0 / (1.0 + combined);
                MmrCandidate { memory, score }
            })
            .collect();
        // Copies of one memory count once, as their best match
        candidates.sort_by(|a, b| b.score.total_cmp(&a.score));
        let mut seen = std::collections::HashSet::new();
        candidates.retain(|candidate| {
            seen.insert(
                candidate
                    .memory
                    .content_hash
                    .clone()
                    .unwrap_or_else(|| Memory::compute_content_hash(&candidate.memory.content)),
            )
        });

        Ok(mmr_rerank(candidates, limit, 0.7))
    }

    /// Search memories using BM25 keyword ranking
    ///
    /// Loads all non-deleted memories for the user, scores them with BM25,
    /// and returns the top matches. Falls back to LIKE search if BM25
    /// returns no results (handles partial/substring matches).
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn search_keyword(
        &self,
        user_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Memory>> {
        let all = self.list(user_id, None).await?;

        if all.is_empty() {
            return Ok(Vec::new());
        }

        // Build searchable text for each memory: content + tags
        let documents: Vec<String> = all
            .iter()
            .map(|m| {
                let mut text = m.content.clone();
                if !m.tags.is_empty() {
                    text.push(' ');
                    text.push_str(&m.tags.join(" "));
                }
                text
            })
            .collect();

        let scorer = agent_core::knowledge::Bm25Scorer::new(&documents);
        let ranked = scorer.score(query);

        if ranked.is_empty() {
            // BM25 found nothing; fall back to LIKE for partial matches
            let mut fallback = self.search(user_id, query).await?;
            fallback.truncate(limit);
            return Ok(fallback);
        }

        let results: Vec<Memory> = ranked
            .into_iter()
            .take(limit)
            .map(|(idx, _score)| all[idx].clone())
            .collect();

        Ok(results)
    }

    /// Hybrid search combining BM25 keyword ranking with vector similarity
    ///
    /// When an embedding is provided, results from both BM25 keyword search
    /// and vector search are merged and deduplicated. Keyword matches are
    /// prioritized (appear first), followed by vector-similar results.
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn search_hybrid(
        &self,
        user_id: &str,
        query: &str,
        embedding: Option<&[f32]>,
        limit: usize,
    ) -> Result<Vec<Memory>> {
        // Start with BM25-ranked keyword results
        let mut results = self.search_keyword(user_id, query, limit).await?;
        let mut seen: std::collections::HashSet<String> =
            results.iter().map(|m| m.id.clone()).collect();

        // Merge in vector search results if embedding available
        if let Some(emb) = embedding {
            let similar = self.search_similar(user_id, emb, limit).await?;
            for mem in similar {
                if seen.insert(mem.id.clone()) {
                    results.push(mem);
                }
            }
        }

        // Copies of one memory, found once by each search, count once
        let mut results = dedupe_by_content(results);
        results.truncate(limit);
        Ok(results)
    }

    /// Delete a memory the user chose to delete, and every other live copy
    /// of it the user has (the same content, learned on other devices or in
    /// other chats), each by its own id and as a tombstone when memory sync
    /// already sent it (see [`Self::delete_where`]). Clearing a chat deletes
    /// only that chat's memories instead
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn delete(&self, id: &str) -> Result<bool> {
        self.delete_copies(id, None).await
    }

    /// [`Self::delete`], for `user_id` only: a memory of another user's is
    /// not found, and nothing of theirs is touched. For callers acting as a
    /// user, such as the memory tools
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn delete_for(&self, user_id: &str, id: &str) -> Result<bool> {
        self.delete_copies(id, Some(user_id)).await
    }

    /// Delete memory `id` (of `user_id`, when given) and every live copy of
    /// it its user has
    async fn delete_copies(&self, id: &str, user_id: Option<&str>) -> Result<bool> {
        let mut tx = self.pool.pool().begin().await?;
        // The lookup is a write that changes nothing, so the transaction
        // takes the write lock first: a read first would make SQLite fail
        // the later writes with "database is locked" when another
        // connection writes in between, instead of waiting its turn
        let target = sqlx::query(
            "UPDATE memories SET content_hash = content_hash \
             WHERE id = $1 AND deleted_at IS NULL AND user_id = COALESCE($2, user_id) \
             RETURNING user_id, content_hash",
        )
        .bind(id.to_string())
        .bind(user_id.map(str::to_string))
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = target else {
            return Ok(false);
        };
        let owner: String = row.try_get(0)?;
        let hash: Option<String> = row.try_get(1)?;
        let deleted = match hash {
            Some(hash) => {
                Self::delete_where(
                    &mut tx,
                    "user_id = $1 AND (id = $2 OR content_hash = $3)",
                    &[&owner, id, &hash],
                )
                .await?
            }
            None => Self::delete_where(&mut tx, "user_id = $1 AND id = $2", &[&owner, id]).await?,
        };
        tx.commit().await?;
        Ok(deleted > 0)
    }

    /// Remove tombstones for good: pushed ones (the sync API has the
    /// delete) once deleted more than `pushed_days` ago, and any other once
    /// deleted more than `max_days` ago, so a gateway whose sync is off or
    /// failing does not keep them forever. Returns how many went
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn purge_tombstones(&self, pushed_days: u32, max_days: Option<u32>) -> Result<usize> {
        let before = |days: u32| {
            super::format_timestamp(Utc::now() - chrono::Duration::days(i64::from(days)))
        };
        let deleted_on = "substr(replace(deleted_at, 'T', ' '), 1, 19)";
        let mut deleted = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM memories WHERE deleted_at IS NOT NULL AND {UNSYNCED_NOT} \
             AND {deleted_on} < $1"
        )))
        .bind(before(pushed_days))
        .execute(self.pool.pool())
        .await?
        .rows_affected();
        // Unpushed ones too, and account deletes never sent, only with sync
        // off: with sync on, the sync API still needs every one of them
        if let Some(max_days) = max_days {
            deleted += sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM memories WHERE deleted_at IS NOT NULL AND {deleted_on} < $1"
            )))
            .bind(before(max_days))
            .execute(self.pool.pool())
            .await?
            .rows_affected();
            deleted += sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM memory_sync_deletes WHERE {deleted_on} < $1"
            )))
            .bind(before(max_days))
            .execute(self.pool.pool())
            .await?
            .rows_affected();
        }

        if deleted > 0 {
            tracing::info!(
                count = deleted,
                pushed_days,
                max_days,
                "purged memory tombstones"
            );
        }

        Ok(usize::try_from(deleted).unwrap_or(usize::MAX))
    }

    /// Update a memory's embedding
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn set_embedding(&self, id: &str, embedding: &[f32]) -> Result<bool> {
        let mut tx = self.pool.pool().begin().await?;

        // Update in memories table
        let updated = sqlx::query("UPDATE memories SET embedding = $1 WHERE id = $2")
            .bind(super::embedder::Embedder::to_bytes(embedding))
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?
            .rows_affected();

        if updated == 0 {
            return Ok(false);
        }

        // Upsert in vector table
        upsert_vector(&mut tx, self.pool.backend(), id, embedding).await?;

        tx.commit().await?;
        Ok(true)
    }

    /// Update a memory's content or pinned status
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn update(
        &self,
        id: &str,
        content: Option<&str>,
        pinned: Option<bool>,
    ) -> Result<bool> {
        if content.is_none() && pinned.is_none() {
            return Ok(false);
        }

        // Unchanged fields keep their value; content_hash follows content
        let rows_affected = sqlx::query(
            "UPDATE memories SET
                content = COALESCE($1, content),
                content_hash = COALESCE($2, content_hash),
                pinned = COALESCE($3, pinned),
                updated_at = $4
             WHERE id = $5 AND deleted_at IS NULL",
        )
        .bind(content.map(str::to_string))
        .bind(content.map(Memory::compute_content_hash))
        .bind(pinned.map(i64::from))
        .bind(write_stamp())
        .bind(id.to_string())
        .execute(self.pool.pool())
        .await?
        .rows_affected();

        Ok(rows_affected > 0)
    }

    /// `user_id`'s memories that need syncing: never synced, or changed
    /// since their last sync
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn unsynced_for(&self, user_id: &str) -> Result<Vec<Memory>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {MEMORY_COLUMNS} FROM memories
             WHERE user_id = $1 AND {UNSYNCED}
             ORDER BY updated_at ASC"
        )))
        .bind(user_id.to_string())
        .fetch_all(self.pool.pool())
        .await?;

        Ok(memories_from_rows(&rows))
    }

    /// Take `user_id`'s unsynced memories for a push: read and marked
    /// `push_attempted_at` in one statement, so a delete from the moment
    /// they are read leaves a tombstone (and goes out with the next push)
    /// instead of removing a row the sync API is about to get
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn claim_unsynced(&self, user_id: &str) -> Result<Vec<Memory>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE memories SET push_attempted_at = $1
             WHERE user_id = $2 AND {UNSYNCED}
             RETURNING {MEMORY_COLUMNS}"
        )))
        .bind(super::now())
        .bind(user_id.to_string())
        .fetch_all(self.pool.pool())
        .await?;

        let mut claimed = memories_from_rows(&rows);
        claimed.sort_by(|a, b| a.updated_at.cmp(&b.updated_at));
        Ok(claimed)
    }

    /// Mark the pushed `sent` memories as synced at the `updated_at` they
    /// were sent with, each only if it is still exactly as it was sent: one
    /// edited or deleted while the push was out stays unsynced, so the next
    /// push sends the change. The sync API keeps each memory under its own
    /// id, so there is nothing else to record
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn mark_synced(&self, sent: &[Memory]) -> Result<()> {
        let now = super::now();
        let mut tx = self.pool.pool().begin().await?;
        for memory in sent {
            sqlx::query(
                "UPDATE memories SET synced_at = $1, synced_updated_at = updated_at \
                 WHERE id = $2 AND user_id = $3 AND updated_at = $4 \
                 AND deleted_at IS NOT DISTINCT FROM $5",
            )
            .bind(now.clone())
            .bind(memory.id.clone())
            .bind(memory.user_id.clone())
            .bind(memory.updated_at.clone())
            .bind(memory.deleted_at.clone())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Deletes of `user_id`'s deleted account still to push to the sync API
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn account_deletes(&self, user_id: &str) -> Result<Vec<AccountDelete>> {
        let rows = sqlx::query(
            "SELECT memory_id, deleted_at FROM memory_sync_deletes \
             WHERE user_id = $1 ORDER BY memory_id",
        )
        .bind(user_id.to_string())
        .fetch_all(self.pool.pool())
        .await?;
        rows.iter()
            .map(|row| {
                Ok(AccountDelete {
                    memory_id: row.try_get(0)?,
                    deleted_at: row.try_get(1)?,
                })
            })
            .collect()
    }

    /// Whether memory `memory_id` is a deleted account's, its delete still
    /// to push
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn is_account_delete(&self, memory_id: &str) -> Result<bool> {
        let found: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM memory_sync_deletes WHERE memory_id = $1")
                .bind(memory_id.to_string())
                .fetch_optional(self.pool.pool())
                .await?;
        Ok(found.is_some())
    }

    /// The device id memory sync runs as: the one stored by an earlier
    /// start, else `generated`, stored for the next start
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn sync_device_id(&self, generated: &str) -> Result<String> {
        sqlx::query(
            "INSERT INTO memory_sync_state (key, value) VALUES ('device_id', $1) \
             ON CONFLICT (key) DO NOTHING",
        )
        .bind(generated.to_string())
        .execute(self.pool.pool())
        .await?;
        Ok(
            sqlx::query_scalar("SELECT value FROM memory_sync_state WHERE key = 'device_id'")
                .fetch_one(self.pool.pool())
                .await?,
        )
    }

    /// Forget account deletes the sync API now has
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn clear_account_deletes(&self, memory_ids: &[String]) -> Result<()> {
        for batch in memory_ids.chunks(super::session::ID_BATCH) {
            let sql = format!(
                "DELETE FROM memory_sync_deletes WHERE memory_id IN ({})",
                super::session::placeholders(batch.len())
            );
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
            for id in batch {
                query = query.bind(id.clone());
            }
            query.execute(self.pool.pool()).await?;
        }
        Ok(())
    }

    /// Delete a live memory that the sync API says was deleted elsewhere:
    /// a tombstone without content, its vector gone, and marked synced since
    /// the delete came from the sync API. Returns whether it was live
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn apply_remote_delete(
        &self,
        user_id: &str,
        id: &str,
        deleted_at: &str,
    ) -> Result<bool> {
        let mut tx = self.pool.pool().begin().await?;
        // Already deleted at the sync API: nothing to push back
        let changed = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE memories SET deleted_at = $1, synced_at = $2, synced_updated_at = updated_at, \
             {TOMBSTONE_CLEARED} \
             WHERE id = $3 AND user_id = $4 AND deleted_at IS NULL"
        )))
        .bind(deleted_at.to_string())
        .bind(super::now())
        .bind(id.to_string())
        .bind(user_id.to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed > 0 {
            Self::delete_vectors(&mut tx, &[id.to_string()]).await?;
        }
        tx.commit().await?;
        Ok(changed > 0)
    }

    /// Where memory sync last pulled to for `scope` (one sync API and
    /// user), or `None` before the first pull
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn pull_cursor(&self, scope: &str) -> Result<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT cursor FROM memory_sync_cursors WHERE scope = $1")
                .bind(scope.to_string())
                .fetch_optional(self.pool.pool())
                .await?,
        )
    }

    /// Record where memory sync pulled to for `scope`
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn set_pull_cursor(&self, scope: &str, cursor: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO memory_sync_cursors (scope, cursor, updated_at) VALUES ($1, $2, $3) \
             ON CONFLICT (scope) DO UPDATE SET cursor = excluded.cursor, updated_at = excluded.updated_at",
        )
        .bind(scope.to_string())
        .bind(cursor.to_string())
        .bind(super::now())
        .execute(self.pool.pool())
        .await?;
        Ok(())
    }

    /// Store a memory pulled from the sync API (it is the sync user's, its id
    /// the gateway id the API keeps it under)
    ///
    /// A memory is only ever its id: a pulled memory updates the local
    /// memory with the same id, when the pulled one is newer (last writer
    /// wins), or is stored as new. Never matched by content: two devices
    /// that learned the same fact keep a memory each, and readers show it
    /// once. A memory deleted here stays deleted, its delete going out with
    /// the next push
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn upsert_from_remote(&self, memory: &Memory) -> Result<bool> {
        // Deletes arrive through [`Self::apply_remote_delete`]; a tombstone is
        // never stored from a pull, so one cannot replace a live memory here
        if memory.deleted_at.is_some() {
            return Ok(false);
        }
        let tags_json = serde_json::to_string(&memory.tags).unwrap_or_else(|_| "[]".to_string());
        let mut tx = self.pool.pool().begin().await?;

        let existing = sqlx::query(
            "SELECT COALESCE(updated_at, created_at), access_count, synced_updated_at, \
                    CASE WHEN deleted_at IS NULL THEN 0 ELSE 1 END
             FROM memories WHERE id = $1 AND user_id = $2",
        )
        .bind(memory.id.clone())
        .bind(memory.user_id.clone())
        .fetch_optional(&mut *tx)
        .await?;

        if let Some(row) = existing {
            // A deleted memory stays deleted for its id
            if row.try_get::<i64, _>(3)? != 0 {
                return Ok(false);
            }
            let existing_updated: String = row.try_get(0)?;
            let existing_count = u32::try_from(row.try_get::<i64, _>(1)?).unwrap_or(0);
            let existing_synced: Option<String> = row.try_get(2)?;
            let merged_count = std::cmp::max(memory.access_count, existing_count);

            if super::is_later(&memory.updated_at, &existing_updated) {
                // Only onto the row as it was read: a local edit or delete
                // since then wins, and goes out with the next push
                let applied = sqlx::query(
                    r"UPDATE memories SET
                        content = $1, tags = $2, pinned = $3, access_count = $4,
                        updated_at = $5, cloud_id = $6, content_hash = $7,
                        synced_at = $8, synced_updated_at = $5
                      WHERE id = $9 AND user_id = $10 AND deleted_at IS NULL
                        AND COALESCE(updated_at, created_at) = $11
                        AND synced_updated_at IS NOT DISTINCT FROM $12",
                )
                .bind(memory.content.clone())
                .bind(tags_json)
                .bind(i64::from(memory.pinned))
                .bind(i64::from(merged_count))
                .bind(memory.updated_at.clone())
                .bind(memory.cloud_id.clone())
                .bind(Memory::compute_content_hash(&memory.content))
                .bind(super::now())
                .bind(memory.id.clone())
                .bind(memory.user_id.clone())
                .bind(existing_updated)
                .bind(existing_synced)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                tx.commit().await?;
                return Ok(applied > 0);
            }

            // Remote is older: only its access count can add anything, and
            // that leaves the row's sync marks as they are
            if merged_count > existing_count {
                sqlx::query(
                    "UPDATE memories SET access_count = $1 \
                     WHERE id = $2 AND user_id = $3 AND deleted_at IS NULL",
                )
                .bind(i64::from(merged_count))
                .bind(memory.id.clone())
                .bind(memory.user_id.clone())
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            return Ok(false);
        }

        // The id is another user's here: storing it would collide
        let taken: Option<i64> = sqlx::query_scalar("SELECT 1 FROM memories WHERE id = $1")
            .bind(memory.id.clone())
            .fetch_optional(&mut *tx)
            .await?;
        if taken.is_some() {
            tracing::warn!(memory_id = %memory.id, "pulled memory's id belongs to another user, skipped");
            return Ok(false);
        }

        let mut stored = memory.clone();
        stored.content_hash = Some(Memory::compute_content_hash(&memory.content));
        Self::insert(&mut tx, self.pool.backend(), &stored, None).await?;

        // Synced already, since it came from the sync API
        sqlx::query(
            "UPDATE memories SET synced_at = $1, synced_updated_at = updated_at WHERE id = $2",
        )
        .bind(super::now())
        .bind(memory.id.clone())
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(true)
    }

    /// Check if a memory with the given content hash already exists for a user
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn exists_by_content_hash(&self, user_id: &str, content_hash: &str) -> Result<bool> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM memories WHERE user_id = $1 AND content_hash = $2 AND deleted_at IS NULL",
        )
        .bind(user_id.to_string())
        .bind(content_hash.to_string())
        .fetch_one(self.pool.pool())
        .await?;

        Ok(count > 0)
    }

    /// Get exportable memories: pinned + top by access count
    ///
    /// # Errors
    ///
    /// Returns error if database operation fails
    pub async fn get_exportable(&self, user_id: &str, max_items: usize) -> Result<Vec<Memory>> {
        // Over-fetched, so copies of one memory do not leave it short
        #[allow(clippy::cast_possible_wrap)]
        let limit = max_items.saturating_mul(3) as i64;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {MEMORY_COLUMNS} FROM memories
             WHERE user_id = $1 AND deleted_at IS NULL
             ORDER BY pinned DESC, access_count DESC, accessed_at DESC LIMIT $2"
        )))
        .bind(user_id.to_string())
        .bind(limit)
        .fetch_all(self.pool.pool())
        .await?;

        let mut memories = dedupe_by_content(memories_from_rows(&rows));
        memories.truncate(max_items);
        Ok(memories)
    }

    /// Format memories for prompt injection
    #[must_use]
    pub fn format_for_prompt(memories: &[Memory]) -> String {
        use std::fmt::Write;

        if memories.is_empty() {
            return String::new();
        }

        let mut output = String::from("Remembered facts about you:\n");

        for mem in memories {
            let _ = writeln!(output, "- [{}] {}", mem.category, mem.content);
        }

        output
    }
}

/// Implement agent-core's `MemoryStore` trait for shared interface compatibility
///
/// Maps between Beacon's rich `Memory`/`MemoryCategory` types and agent-core's
/// `MemoryItem`/`MemoryCategory`. The underlying storage remains Beacon's
/// SQLite+sqlite-vec hybrid search backend.
#[async_trait::async_trait]
impl agent_core::memory::MemoryStore for MemoryRepo {
    async fn add(&self, item: agent_core::memory::MemoryItem) -> anyhow::Result<String> {
        let category = match item.category {
            agent_core::memory::MemoryCategory::Preference => MemoryCategory::Preference,
            agent_core::memory::MemoryCategory::Fact => MemoryCategory::Fact,
            agent_core::memory::MemoryCategory::Correction => MemoryCategory::Correction,
            agent_core::memory::MemoryCategory::General => MemoryCategory::General,
        };

        let user_id = item.user_id.unwrap_or_else(|| "default".to_string());
        let mut memory = Memory::new(user_id, category, item.content);

        if item.pinned {
            memory = memory.pinned();
        }
        for tag in &item.tags {
            memory = memory.with_tag(tag);
        }
        if let Some(embedding) = item.embedding {
            memory = memory.with_embedding(embedding);
        }

        let id = memory.id.clone();
        Self::add(self, &memory).await?;
        Ok(id)
    }

    async fn get(&self, id: &str) -> anyhow::Result<Option<agent_core::memory::MemoryItem>> {
        Ok(Self::get(self, id).await?.map(to_core_item))
    }

    async fn list(
        &self,
        category: Option<agent_core::memory::MemoryCategory>,
    ) -> anyhow::Result<Vec<agent_core::memory::MemoryItem>> {
        let beacon_cat = category.as_ref().map(to_beacon_category);
        // Use "default" user_id since trait doesn't pass one
        let memories = Self::list(self, "default", beacon_cat).await?;
        Ok(memories.into_iter().map(to_core_item).collect())
    }

    async fn search(
        &self,
        query: &str,
        limit: Option<usize>,
    ) -> anyhow::Result<Vec<agent_core::memory::MemoryItem>> {
        let memories = self
            .search_keyword("default", query, limit.unwrap_or(10))
            .await?;
        Ok(memories.into_iter().map(to_core_item).collect())
    }

    async fn delete(&self, id: &str) -> anyhow::Result<bool> {
        Ok(Self::delete(self, id).await?)
    }

    async fn update(
        &self,
        id: &str,
        content: Option<String>,
        pinned: Option<bool>,
    ) -> anyhow::Result<()> {
        Self::update(self, id, content.as_deref(), pinned).await?;
        Ok(())
    }

    async fn get_context(
        &self,
        max_items: usize,
    ) -> anyhow::Result<Vec<agent_core::memory::MemoryItem>> {
        let memories = Self::get_context(self, "default", max_items).await?;
        Ok(memories.into_iter().map(to_core_item).collect())
    }
}

/// Convert a Beacon `Memory` to agent-core `MemoryItem`
fn to_core_item(memory: Memory) -> agent_core::memory::MemoryItem {
    let category = match memory.category {
        MemoryCategory::Preference => agent_core::memory::MemoryCategory::Preference,
        MemoryCategory::Fact => agent_core::memory::MemoryCategory::Fact,
        MemoryCategory::Correction => agent_core::memory::MemoryCategory::Correction,
        MemoryCategory::General => agent_core::memory::MemoryCategory::General,
    };

    let mut item = agent_core::memory::MemoryItem::new(memory.content, category);
    // Preserve the original ID instead of generating a new one
    item.id = memory.id;
    item.created_at = memory.created_at;
    item.accessed_at = memory.accessed_at;
    item.access_count = memory.access_count;
    item.tags = memory.tags;
    item.pinned = memory.pinned;
    item.embedding = memory.embedding;
    item.user_id = Some(memory.user_id);
    item
}

/// Convert an agent-core `MemoryCategory` to Beacon's `MemoryCategory`
const fn to_beacon_category(cat: &agent_core::memory::MemoryCategory) -> MemoryCategory {
    match cat {
        agent_core::memory::MemoryCategory::Preference => MemoryCategory::Preference,
        agent_core::memory::MemoryCategory::Fact => MemoryCategory::Fact,
        agent_core::memory::MemoryCategory::Correction => MemoryCategory::Correction,
        agent_core::memory::MemoryCategory::General => MemoryCategory::General,
    }
}

/// Internal struct for database row mapping
struct MemoryRow {
    id: String,
    user_id: String,
    category: String,
    content: String,
    tags: String,
    pinned: i64,
    access_count: i64,
    created_at: String,
    accessed_at: String,
    embedding: Option<Vec<u8>>,
    source_session_id: Option<String>,
    source_channel: Option<String>,
    content_hash: Option<String>,
    origin_device_id: Option<String>,
    updated_at: Option<String>,
    deleted_at: Option<String>,
    synced_at: Option<String>,
    cloud_id: Option<String>,
}

impl MemoryRow {
    fn into_memory(self) -> Memory {
        let now_str = Utc::now().to_rfc3339();
        Memory {
            id: self.id,
            user_id: self.user_id,
            category: MemoryCategory::from_str_value(&self.category)
                .unwrap_or(MemoryCategory::General),
            content: self.content,
            tags: serde_json::from_str(&self.tags).unwrap_or_default(),
            pinned: self.pinned != 0,
            access_count: u32::try_from(self.access_count).unwrap_or(0),
            created_at: DateTime::parse_from_rfc3339(&self.created_at)
                .map_or_else(|_| Utc::now(), |dt| dt.with_timezone(&Utc)),
            accessed_at: DateTime::parse_from_rfc3339(&self.accessed_at)
                .map_or_else(|_| Utc::now(), |dt| dt.with_timezone(&Utc)),
            embedding: self
                .embedding
                .map(|b| super::embedder::Embedder::from_bytes(&b)),
            source_session_id: self.source_session_id,
            source_channel: self.source_channel,
            content_hash: self.content_hash,
            origin_device_id: self.origin_device_id,
            updated_at: self.updated_at.unwrap_or(now_str),
            deleted_at: self.deleted_at,
            synced_at: self.synced_at,
            cloud_id: self.cloud_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[tokio::test]
    async fn test_memory_crud() {
        let pool = db::init_memory().await.unwrap();
        let repo = MemoryRepo::new(pool);

        // Create a user first
        let user_repo = crate::db::UserRepo::new(repo.pool.clone());
        let user = user_repo.find_or_create("test_user").await.unwrap();

        // Add a memory
        let memory = Memory::new(
            user.id.clone(),
            MemoryCategory::Preference,
            "User prefers dark mode".to_string(),
        );
        repo.add(&memory).await.unwrap();

        // Get the memory
        let fetched = repo.get(&memory.id).await.unwrap().unwrap();
        assert_eq!(fetched.content, "User prefers dark mode");
        assert_eq!(fetched.category, MemoryCategory::Preference);

        // List memories
        let memories = repo.list(&user.id, None).await.unwrap();
        assert_eq!(memories.len(), 1);

        // Search
        let found = repo.search(&user.id, "dark mode").await.unwrap();
        assert_eq!(found.len(), 1);

        // Delete
        assert!(repo.delete(&memory.id).await.unwrap());
        assert!(repo.get(&memory.id).await.unwrap().is_none());
    }

    /// A repo over a fresh database, and its user's id
    async fn repo_and_user() -> (MemoryRepo, String) {
        let pool = db::init_memory().await.unwrap();
        let repo = MemoryRepo::new(pool);
        let user = crate::db::UserRepo::new(repo.pool.clone())
            .find_or_create("test_user")
            .await
            .unwrap();
        (repo, user.id)
    }

    /// The ids of `user`'s memories waiting for a push
    async fn pending(repo: &MemoryRepo, user: &str) -> Vec<String> {
        repo.unsynced_for(user)
            .await
            .unwrap()
            .into_iter()
            .map(|memory| memory.id)
            .collect()
    }

    #[tokio::test]
    async fn deleting_a_synced_memory_leaves_a_tombstone_with_no_content() {
        let (repo, user) = repo_and_user().await;
        let local = Memory::new(user.clone(), MemoryCategory::Fact, "local".to_string());
        let mut synced = Memory::new(user.clone(), MemoryCategory::Fact, "synced".to_string());
        synced.tags = vec!["tag".to_string()];
        synced.source_channel = Some("telegram".to_string());
        repo.add(&local).await.unwrap();
        repo.add(&synced).await.unwrap();
        repo.set_embedding(&synced.id, &[0.1; crate::db::EMBEDDING_DIM])
            .await
            .unwrap();
        let sent: Vec<Memory> = repo
            .unsynced_for(&user)
            .await
            .unwrap()
            .into_iter()
            .filter(|memory| memory.id == synced.id)
            .collect();
        repo.mark_synced(&sent).await.unwrap();
        // Marked synced in the same second it was made, it stays synced
        assert_eq!(pending(&repo, &user).await, std::slice::from_ref(&local.id));

        let synced_id = synced.id.clone();
        let local_id = local.id.clone();
        assert!(repo.delete(&local_id).await.unwrap());
        assert!(repo.delete(&synced_id).await.unwrap());
        assert!(!repo.delete(&synced_id).await.unwrap(), "already deleted");

        // Never synced: nothing else holds it, so it is simply gone
        assert!(
            repo.get_without_access_update(&user, &local_id)
                .await
                .unwrap()
                .is_none()
        );
        // Synced: a tombstone, with nothing of the memory left in it
        let tombstone = repo
            .get_without_access_update(&user, &synced_id)
            .await
            .unwrap()
            .unwrap();
        assert!(tombstone.deleted_at.is_some());
        assert_eq!(tombstone.content, "");
        assert!(tombstone.tags.is_empty());
        assert!(tombstone.content_hash.is_none());
        assert!(tombstone.source_channel.is_none());
        assert!(tombstone.embedding.is_none());
        assert!(repo.get(&synced_id).await.unwrap().is_none());
        assert_eq!(
            pending(&repo, &user).await,
            std::slice::from_ref(&synced_id)
        );

        let sent = repo.unsynced_for(&user).await.unwrap();
        repo.mark_synced(&sent).await.unwrap();
        assert!(pending(&repo, &user).await.is_empty());
    }

    #[tokio::test]
    async fn a_delete_while_the_first_push_is_out_leaves_a_tombstone() {
        let (repo, user) = repo_and_user().await;
        let memory = Memory::new(user.clone(), MemoryCategory::Fact, "fresh".to_string());
        repo.add(&memory).await.unwrap();

        // The push takes its rows and goes out; the delete lands first
        let sent = repo.claim_unsynced(&user).await.unwrap();
        assert!(repo.delete(&memory.id).await.unwrap());
        // Then the push reports back
        repo.mark_synced(&sent).await.unwrap();

        // The sync API may now hold it, so the delete has to reach it
        let row = repo
            .get_without_access_update(&user, &memory.id)
            .await
            .unwrap()
            .expect("a tombstone, not a hard delete");
        assert!(row.deleted_at.is_some());
        assert_eq!(
            pending(&repo, &user).await,
            std::slice::from_ref(&memory.id)
        );
    }

    #[tokio::test]
    async fn a_change_while_a_push_is_out_stays_unsynced() {
        let (repo, user) = repo_and_user().await;
        let edited = Memory::new(user.clone(), MemoryCategory::Fact, "edited".to_string());
        let deleted = Memory::new(user.clone(), MemoryCategory::Fact, "deleted".to_string());
        let untouched = Memory::new(user.clone(), MemoryCategory::Fact, "same".to_string());
        for memory in [&edited, &deleted, &untouched] {
            repo.add(memory).await.unwrap();
        }
        let sent = repo.claim_unsynced(&user).await.unwrap();
        sqlx::query("UPDATE memories SET updated_at = '2999-01-01 00:00:00' WHERE id = $1")
            .bind(edited.id.clone())
            .execute(repo.pool.pool())
            .await
            .unwrap();
        assert!(repo.delete(&deleted.id).await.unwrap());
        repo.mark_synced(&sent).await.unwrap();

        let mut left = pending(&repo, &user).await;
        left.sort();
        let mut expected = vec![edited.id.clone(), deleted.id.clone()];
        expected.sort();
        assert_eq!(left, expected);
    }

    #[tokio::test]
    async fn a_pull_never_replaces_a_tombstone_or_stores_one() {
        let (repo, user) = repo_and_user().await;
        let memory = Memory::new(user.clone(), MemoryCategory::Fact, "gone".to_string());
        repo.add(&memory).await.unwrap();
        let sent = repo.unsynced_for(&user).await.unwrap();
        repo.mark_synced(&sent).await.unwrap();
        assert!(repo.delete(&memory.id).await.unwrap());

        // The sync API has not heard about the delete yet and sends the old copy
        assert!(!repo.upsert_from_remote(&memory).await.unwrap());
        let row = repo
            .get_without_access_update(&user, &memory.id)
            .await
            .unwrap()
            .unwrap();
        assert!(row.deleted_at.is_some());
        assert_eq!(row.content, "");

        // A deletion for a memory this gateway never had stores nothing
        let mut elsewhere = Memory::new(user.clone(), MemoryCategory::Fact, "other".to_string());
        elsewhere.deleted_at = Some("2026-01-01T00:00:00Z".to_string());
        assert!(!repo.upsert_from_remote(&elsewhere).await.unwrap());
        assert!(
            repo.get_without_access_update(&user, &elsewhere.id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn tombstones_are_purged_once_their_window_passes() {
        let (repo, user) = repo_and_user().await;
        let mut ids = Vec::new();
        for content in ["pushed", "unpushed", "abandoned", "live"] {
            let memory = Memory::new(user.clone(), MemoryCategory::Fact, content.to_string());
            repo.add(&memory).await.unwrap();
            ids.push(memory.id);
        }
        let sent = repo.unsynced_for(&user).await.unwrap();
        repo.mark_synced(&sent).await.unwrap();
        for id in &ids[..3] {
            assert!(repo.delete(id).await.unwrap());
        }
        let ago =
            |days: i64| crate::db::format_timestamp(Utc::now() - chrono::Duration::days(days));
        let age = |id: &str, deleted: String, pushed: bool| {
            sqlx::query(
                "UPDATE memories SET deleted_at = $1, updated_at = $1, \
                 synced_updated_at = CASE WHEN $2 = 1 THEN $1 ELSE 'older' END WHERE id = $3",
            )
            .bind(deleted)
            .bind(i64::from(pushed))
            .bind(id.to_string())
        };
        // Pushed 10 days ago; unpushed for 10 days; unpushed for 40 days
        for (id, days, pushed) in [
            (&ids[0], 10, true),
            (&ids[1], 10, false),
            (&ids[2], 40, false),
        ] {
            age(id, ago(days), pushed)
                .execute(repo.pool.pool())
                .await
                .unwrap();
        }
        let left = || async {
            let mut left: Vec<String> = sqlx::query_scalar("SELECT id FROM memories")
                .fetch_all(repo.pool.pool())
                .await
                .unwrap();
            left.sort();
            left
        };
        let sorted = |mut ids: Vec<String>| {
            ids.sort();
            ids
        };

        // With sync on, only the pushed one: the API still needs the others
        assert_eq!(repo.purge_tombstones(7, None).await.unwrap(), 1);
        assert_eq!(
            left().await,
            sorted(vec![ids[1].clone(), ids[2].clone(), ids[3].clone()])
        );
        // With sync off, any tombstone past 30 days too
        assert_eq!(repo.purge_tombstones(7, Some(30)).await.unwrap(), 1);
        assert_eq!(left().await, sorted(vec![ids[1].clone(), ids[3].clone()]));
    }

    #[tokio::test]
    async fn an_edit_in_the_same_second_as_a_sync_still_goes_out() {
        let (repo, user) = repo_and_user().await;
        let memory = Memory::new(user.clone(), MemoryCategory::Fact, "first".to_string());
        repo.add(&memory).await.unwrap();
        let sent = repo.claim_unsynced(&user).await.unwrap();
        repo.mark_synced(&sent).await.unwrap();
        assert!(pending(&repo, &user).await.is_empty());

        assert!(repo.update(&memory.id, Some("second"), None).await.unwrap());
        assert_eq!(
            pending(&repo, &user).await,
            std::slice::from_ref(&memory.id)
        );
    }

    #[tokio::test]
    async fn an_edit_never_puts_content_back_into_a_tombstone() {
        let (repo, user) = repo_and_user().await;
        let memory = Memory::new(user.clone(), MemoryCategory::Fact, "gone".to_string());
        repo.add(&memory).await.unwrap();
        let sent = repo.claim_unsynced(&user).await.unwrap();
        repo.mark_synced(&sent).await.unwrap();
        assert!(repo.delete(&memory.id).await.unwrap());

        assert!(
            !repo
                .update(&memory.id, Some("back"), Some(true))
                .await
                .unwrap()
        );
        let row = repo
            .get_without_access_update(&user, &memory.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.content, "");
        assert!(!row.pinned);
    }

    #[tokio::test]
    async fn a_delete_from_another_device_removes_the_live_memory_here() {
        let pool = db::init_memory().await.unwrap();
        let repo = MemoryRepo::new(pool);
        let user = crate::db::UserRepo::new(repo.pool.clone())
            .find_or_create("test_user")
            .await
            .unwrap();
        let memory = Memory::new(user.id.clone(), MemoryCategory::Fact, "shared".to_string());
        repo.add(&memory).await.unwrap();
        repo.set_embedding(&memory.id, &[0.1; crate::db::EMBEDDING_DIM])
            .await
            .unwrap();

        // Another user's delete never reaches it
        assert!(
            !repo
                .apply_remote_delete("someone-else", &memory.id, "2026-01-01T00:00:00Z")
                .await
                .unwrap()
        );
        assert!(
            repo.get_without_access_update("someone-else", &memory.id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            repo.apply_remote_delete(&user.id, &memory.id, "2026-01-02T00:00:00Z")
                .await
                .unwrap()
        );
        assert!(
            !repo
                .apply_remote_delete(&user.id, &memory.id, "2026-01-03T00:00:00Z")
                .await
                .unwrap()
        );
        let row = repo
            .get_without_access_update(&user.id, &memory.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.deleted_at.as_deref(), Some("2026-01-02T00:00:00Z"));
        assert_eq!(row.content, "");
        assert!(row.content_hash.is_none());
        assert!(row.embedding.is_none());
        assert!(
            repo.unsynced_for(&user.id).await.unwrap().is_empty(),
            "nothing to push back"
        );
        let vectors: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM memories_vec")
            .fetch_one(repo.pool.pool())
            .await
            .unwrap();
        assert_eq!(vectors, 0);
    }

    /// `user`'s memory `id` with `content`, as pulled from the sync API
    fn pulled(user: &str, id: &str, content: &str) -> Memory {
        let mut memory = Memory::new(user.to_string(), MemoryCategory::Fact, content.to_string());
        memory.id = id.to_string();
        memory.updated_at = "2999-01-01T00:00:00.000Z".to_string();
        memory
    }

    /// The ids of `user`'s memories still live, in id order
    async fn live_ids(repo: &MemoryRepo, user: &str) -> Vec<String> {
        let mut ids: Vec<String> =
            sqlx::query_scalar("SELECT id FROM memories WHERE user_id = $1 AND deleted_at IS NULL")
                .bind(user.to_string())
                .fetch_all(repo.pool.pool())
                .await
                .unwrap();
        ids.sort();
        ids
    }

    #[tokio::test]
    async fn a_pulled_memory_with_the_same_content_is_a_memory_of_its_own() {
        let (repo, user) = repo_and_user().await;
        let mut mine = Memory::new(user.clone(), MemoryCategory::Fact, "same".to_string());
        mine.id = "mem_mine".to_string();
        repo.add(&mine).await.unwrap();

        // Another device learned it too, under its own id
        assert!(
            repo.upsert_from_remote(&pulled(&user, "mem_theirs", "same"))
                .await
                .unwrap()
        );
        assert_eq!(live_ids(&repo, &user).await, ["mem_mine", "mem_theirs"]);
        let mine_now = repo
            .get_without_access_update(&user, &mine.id)
            .await
            .unwrap()
            .unwrap();
        assert!(mine_now.cloud_id.is_none(), "nothing ties the two together");
        assert_eq!(
            pending(&repo, &user).await,
            std::slice::from_ref(&mine.id),
            "never pushed, so still sent"
        );

        // An edit to the other device's memory updates only that memory
        let mut edited = pulled(&user, "mem_theirs", "same, edited");
        edited.updated_at = "2999-01-02T00:00:00.000Z".to_string();
        assert!(repo.upsert_from_remote(&edited).await.unwrap());
        let theirs = repo
            .get_without_access_update(&user, "mem_theirs")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(theirs.content, "same, edited");
        assert_eq!(
            theirs.content_hash.as_deref(),
            Some(Memory::compute_content_hash("same, edited").as_str())
        );
        let mine_now = repo
            .get_without_access_update(&user, &mine.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mine_now.content, "same");
    }

    #[tokio::test]
    async fn a_remote_delete_reaches_only_the_memory_with_its_id() {
        let (repo, user) = repo_and_user().await;
        let mut mine = Memory::new(user.clone(), MemoryCategory::Fact, "twice".to_string());
        mine.id = "mem_mine".to_string();
        repo.add(&mine).await.unwrap();
        repo.upsert_from_remote(&pulled(&user, "mem_theirs", "twice"))
            .await
            .unwrap();

        assert!(
            repo.apply_remote_delete(&user, "mem_theirs", "2026-01-02T00:00:00Z")
                .await
                .unwrap()
        );
        assert_eq!(live_ids(&repo, &user).await, ["mem_mine"]);
    }

    #[tokio::test]
    async fn deleting_a_memory_deletes_every_copy_of_it() {
        let (repo, user) = repo_and_user().await;
        let users = crate::db::UserRepo::new(repo.pool.clone());
        let other = users.find_or_create("other_user").await.unwrap().id;
        let mut mine = Memory::new(user.clone(), MemoryCategory::Fact, "forget me".to_string());
        mine.id = "mem_mine".to_string();
        repo.add(&mine).await.unwrap();
        repo.upsert_from_remote(&pulled(&user, "mem_theirs", "forget me"))
            .await
            .unwrap();
        repo.upsert_from_remote(&pulled(&user, "mem_kept", "keep me"))
            .await
            .unwrap();
        let mut not_theirs =
            Memory::new(other.clone(), MemoryCategory::Fact, "forget me".to_string());
        not_theirs.id = "mem_other_user".to_string();
        repo.add(&not_theirs).await.unwrap();

        assert!(repo.delete(&mine.id).await.unwrap());
        assert_eq!(live_ids(&repo, &user).await, ["mem_kept"]);
        assert_eq!(live_ids(&repo, &other).await, ["mem_other_user"]);
        // The pulled copy is a tombstone whose delete goes out by its own id;
        // the copy never pushed is simply gone
        let theirs = repo
            .get_any_without_access_update("mem_theirs")
            .await
            .unwrap()
            .unwrap();
        assert!(theirs.deleted_at.is_some());
        assert_eq!(theirs.content, "");
        assert!(theirs.content_hash.is_none());
        assert_eq!(pending(&repo, &user).await, ["mem_theirs"]);
        assert!(
            repo.get_any_without_access_update(&mine.id)
                .await
                .unwrap()
                .is_none()
        );

        // Deleting it again, or a memory that is gone, deletes nothing more
        assert!(!repo.delete(&mine.id).await.unwrap());
        assert!(!repo.delete("mem_theirs").await.unwrap());
    }

    #[tokio::test]
    async fn readers_show_each_memory_once_however_many_copies() {
        let (repo, user) = repo_and_user().await;
        for (id, content) in [
            ("mem_a", "likes tea"),
            ("mem_b", "likes tea"),
            ("mem_c", "has a cat"),
        ] {
            repo.upsert_from_remote(&pulled(&user, id, content))
                .await
                .unwrap();
        }
        let contents = |memories: Vec<Memory>| {
            let mut contents: Vec<String> = memories.into_iter().map(|m| m.content).collect();
            contents.sort();
            contents
        };
        let both = ["has a cat", "likes tea"];
        assert_eq!(contents(repo.list(&user, None).await.unwrap()), both);
        assert_eq!(contents(repo.get_context(&user, 2).await.unwrap()), both);
        assert_eq!(contents(repo.get_exportable(&user, 2).await.unwrap()), both);
        assert_eq!(
            contents(repo.search(&user, "likes").await.unwrap()),
            ["likes tea"]
        );
        assert_eq!(
            contents(repo.search_hybrid(&user, "tea", None, 5).await.unwrap()),
            ["likes tea"]
        );
        for id in ["mem_a", "mem_b"] {
            repo.set_embedding(id, &[0.1; crate::db::EMBEDDING_DIM])
                .await
                .unwrap();
        }
        assert_eq!(
            contents(
                repo.search_similar(&user, &[0.1; crate::db::EMBEDDING_DIM], 5)
                    .await
                    .unwrap()
            ),
            ["likes tea"]
        );
    }

    #[tokio::test]
    async fn the_sync_device_id_is_made_once() {
        let pool = db::init_memory().await.unwrap();
        let repo = MemoryRepo::new(pool);
        assert_eq!(repo.sync_device_id("gw_first").await.unwrap(), "gw_first");
        assert_eq!(repo.sync_device_id("gw_second").await.unwrap(), "gw_first");
    }

    #[tokio::test]
    async fn the_pull_cursor_is_kept_per_scope() {
        let pool = db::init_memory().await.unwrap();
        let repo = MemoryRepo::new(pool);
        assert!(repo.pull_cursor("api#a").await.unwrap().is_none());
        repo.set_pull_cursor("api#a", "2026-01-01T00:00:00Z")
            .await
            .unwrap();
        repo.set_pull_cursor("api#a", "2026-02-01T00:00:00Z")
            .await
            .unwrap();
        repo.set_pull_cursor("api#b", "2026-03-01T00:00:00Z")
            .await
            .unwrap();
        assert_eq!(
            repo.pull_cursor("api#a").await.unwrap().as_deref(),
            Some("2026-02-01T00:00:00Z")
        );
        assert_eq!(
            repo.pull_cursor("api#b").await.unwrap().as_deref(),
            Some("2026-03-01T00:00:00Z")
        );
    }

    #[tokio::test]
    async fn test_memory_context() {
        let pool = db::init_memory().await.unwrap();
        let repo = MemoryRepo::new(pool);

        let user_repo = crate::db::UserRepo::new(repo.pool.clone());
        let user = user_repo.find_or_create("context_user").await.unwrap();

        // Add some memories
        let m1 = Memory::new(
            user.id.clone(),
            MemoryCategory::Preference,
            "Prefers vim".to_string(),
        );
        let m2 = Memory::new(
            user.id.clone(),
            MemoryCategory::Fact,
            "Lives in Seattle".to_string(),
        )
        .pinned();
        repo.add(&m1).await.unwrap();
        repo.add(&m2).await.unwrap();

        // Get context (pinned should come first)
        let context = repo.get_context(&user.id, 10).await.unwrap();
        assert_eq!(context.len(), 2);
        assert!(context[0].pinned); // Pinned first
    }

    #[tokio::test]
    async fn test_search_hybrid_text_only() {
        let pool = db::init_memory().await.unwrap();
        let repo = MemoryRepo::new(pool);

        let user_repo = crate::db::UserRepo::new(repo.pool.clone());
        let user = user_repo.find_or_create("hybrid_user").await.unwrap();

        let m1 = Memory::new(
            user.id.clone(),
            MemoryCategory::Preference,
            "Likes dark mode".to_string(),
        );
        let m2 = Memory::new(
            user.id.clone(),
            MemoryCategory::Fact,
            "Works at Acme Corp".to_string(),
        );
        repo.add(&m1).await.unwrap();
        repo.add(&m2).await.unwrap();

        // Text-only hybrid search (no embedding)
        let results = repo
            .search_hybrid(&user.id, "dark", None, 10)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].content, "Likes dark mode");
    }

    #[tokio::test]
    async fn temporal_decay_recent_is_high() {
        let now = Utc::now();
        let factor = super::temporal_decay_factor(&now, &now);
        assert!(factor > 0.99, "factor for now should be ~1.0, got {factor}");
    }

    #[tokio::test]
    async fn temporal_decay_old_is_low() {
        let now = Utc::now();
        let old = now - chrono::Duration::days(30);
        let factor = super::temporal_decay_factor(&old, &now);
        assert!(
            factor < 0.1,
            "factor for 30 days ago should be < 0.1, got {factor}"
        );
    }

    #[tokio::test]
    async fn temporal_decay_half_life() {
        let now = Utc::now();
        let half = now - chrono::Duration::days(7);
        let factor = super::temporal_decay_factor(&half, &now);
        assert!(
            (factor - 0.5).abs() < 0.01,
            "factor at 7 days should be ~0.5, got {factor}"
        );
    }

    #[tokio::test]
    async fn cosine_similarity_identical_is_one() {
        let v = vec![1.0_f32, 2.0, 3.0];
        let sim = super::cosine_similarity(&v, &v);
        assert!(
            (sim - 1.0).abs() < 0.001,
            "identical vectors should have sim ~1.0, got {sim}"
        );
    }

    #[tokio::test]
    async fn cosine_similarity_orthogonal_is_zero() {
        let a = vec![1.0_f32, 0.0, 0.0];
        let b = vec![0.0_f32, 1.0, 0.0];
        let sim = super::cosine_similarity(&a, &b);
        assert!(
            sim.abs() < 0.001,
            "orthogonal vectors should have sim ~0.0, got {sim}"
        );
    }

    #[tokio::test]
    async fn mmr_reduces_duplicate_results() {
        // Create 3 candidates: 2 near-identical + 1 distinct
        let emb_a = vec![1.0_f32; 8];
        let emb_a2 = {
            let mut v = vec![1.0_f32; 8];
            v[0] = 0.99; // Nearly identical to a
            v
        };
        let emb_b = vec![0.0_f32, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]; // Orthogonal

        let candidates = vec![
            super::MmrCandidate {
                memory: Memory::new(
                    "u1".to_string(),
                    MemoryCategory::Fact,
                    "Dark mode".to_string(),
                )
                .with_embedding(emb_a),
                score: 0.9,
            },
            super::MmrCandidate {
                memory: Memory::new(
                    "u1".to_string(),
                    MemoryCategory::Fact,
                    "Dark theme".to_string(),
                )
                .with_embedding(emb_a2),
                score: 0.9,
            },
            super::MmrCandidate {
                memory: Memory::new(
                    "u1".to_string(),
                    MemoryCategory::Fact,
                    "Works at Acme".to_string(),
                )
                .with_embedding(emb_b),
                score: 0.9,
            },
        ];

        // With equal relevance scores, MMR should prefer diversity
        let results = super::mmr_rerank(candidates, 2, 0.5);
        assert_eq!(results.len(), 2);
        // Both groups should be represented
        let contents: Vec<&str> = results.iter().map(|m| m.content.as_str()).collect();
        assert!(
            contents.contains(&"Works at Acme"),
            "diverse result should be included: {contents:?}"
        );
    }

    #[tokio::test]
    async fn test_format_for_prompt() {
        let memories = vec![
            Memory::new(
                "u1".to_string(),
                MemoryCategory::Preference,
                "Uses vim".to_string(),
            ),
            Memory::new(
                "u1".to_string(),
                MemoryCategory::Fact,
                "Works at Acme".to_string(),
            ),
        ];

        let formatted = MemoryRepo::format_for_prompt(&memories);
        assert!(formatted.contains("[preference] Uses vim"));
        assert!(formatted.contains("[fact] Works at Acme"));
    }
}
