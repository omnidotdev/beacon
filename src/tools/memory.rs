//! Built-in memory management tools for the LLM

use agent_core::tools::{ToolKind, ToolProvider};

use crate::db::{Memory, MemoryAi, MemoryCategory, MemoryRepo};
use crate::{Error, Result};

/// Built-in memory tools for LLM direct memory management
///
/// Uses `MemoryRepo` directly for access to Beacon's richer search features
/// (BM25+vector hybrid, temporal decay, MMR). `MemoryRepo` also implements
/// `agent_core::memory::MemoryStore` for shared interface compatibility.
pub struct BuiltinMemoryTools {
    memory_repo: MemoryRepo,
    memory_ai: Option<MemoryAi>,
    user_id: String,
    /// The session (and its channel) the turn runs in, recorded as the source
    /// of what it stores so deleting the conversation deletes it too
    source: Option<(String, String)>,
    /// Where the ids of the memories stored are noted, for a caller that
    /// moves them with the turn once it is done
    saved: Option<SavedMemories>,
}

/// The ids of the memories a turn stored
pub type SavedMemories = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

impl BuiltinMemoryTools {
    /// Create a new set of built-in memory tools
    #[must_use]
    pub const fn new(
        memory_repo: MemoryRepo,
        memory_ai: Option<MemoryAi>,
        user_id: String,
    ) -> Self {
        Self {
            memory_repo,
            memory_ai,
            user_id,
            source: None,
            saved: None,
        }
    }

    /// Note the id of every memory stored in `saved`, if given
    #[must_use]
    pub fn with_saved(mut self, saved: Option<SavedMemories>) -> Self {
        self.saved = saved;
        self
    }

    /// Record `session_id` on `channel` as the source of every memory stored
    #[must_use]
    pub fn with_source(mut self, session_id: String, channel: String) -> Self {
        self.source = Some((session_id, channel));
        self
    }

    /// Get a reference to the underlying `MemoryRepo` as `dyn MemoryStore`
    ///
    /// Useful for passing to components that accept the shared trait interface.
    #[must_use]
    pub fn as_memory_store(&self) -> &dyn agent_core::memory::MemoryStore {
        &self.memory_repo
    }

    /// Return tool definitions for all built-in memory tools
    #[must_use]
    pub fn tool_definitions() -> Vec<synapse_client::ToolDefinition> {
        Self::core_definitions()
            .iter()
            .map(crate::tools::to_synapse_definition)
            .collect()
    }

    /// Return agent-core tool definitions (shared by trait and legacy path)
    fn core_definitions() -> Vec<agent_core::types::Tool> {
        vec![
            agent_core::types::Tool {
                name: "memory_store".to_string(),
                description: "Save important information to long-term memory. Use for user preferences, facts, decisions, and corrections.".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "content": {
                            "type": "string",
                            "description": "The information to remember"
                        },
                        "category": {
                            "type": "string",
                            "enum": ["preference", "fact", "correction", "general"],
                            "description": "Memory category (default: general)"
                        }
                    },
                    "required": ["content"]
                }),
            },
            agent_core::types::Tool {
                name: "memory_search".to_string(),
                description: "Search long-term memory for relevant information. Use to recall past preferences, decisions, or context.".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Search query"
                        },
                        "limit": {
                            "type": "integer",
                            "description": "Max results to return (default: 5)"
                        }
                    },
                    "required": ["query"]
                }),
            },
            agent_core::types::Tool {
                name: "memory_forget".to_string(),
                description: "Delete a specific memory by ID. Use when correcting or removing outdated information.".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "id": {
                            "type": "string",
                            "description": "Memory ID to delete (from memory_store or memory_search results)"
                        }
                    },
                    "required": ["id"]
                }),
            },
        ]
    }

    /// Execute a named memory tool
    ///
    /// # Errors
    ///
    /// Returns error if arguments are malformed or database operation fails
    pub async fn execute(&self, name: &str, arguments: &str) -> Result<String> {
        self.dispatch(name, arguments).await
    }

    /// Internal dispatch for memory tool execution
    async fn dispatch(&self, name: &str, arguments: &str) -> Result<String> {
        match name {
            "memory_store" => self.store(arguments).await,
            "memory_search" => self.search(arguments).await,
            "memory_forget" => self.forget(arguments).await,
            _ => Err(Error::Tool(format!("unknown memory tool: {name}"))),
        }
    }

    async fn store(&self, arguments: &str) -> Result<String> {
        #[derive(serde::Deserialize)]
        struct StoreArgs {
            content: String,
            #[serde(default)]
            category: Option<String>,
        }

        let args: StoreArgs = serde_json::from_str(arguments)
            .map_err(|e| Error::Tool(format!("memory_store: invalid arguments: {e}")))?;

        let category = args
            .category
            .as_deref()
            .and_then(MemoryCategory::from_str_value)
            .unwrap_or(MemoryCategory::General);

        let mut memory = Memory::new(self.user_id.clone(), category, args.content.clone());
        if let Some((session_id, channel)) = &self.source {
            memory = memory.with_source(session_id.clone(), channel.clone());
        }

        // Embed through the gateway when available (best-effort: log and continue without)
        if let Some(ref ai) = self.memory_ai {
            match ai.embed(&args.content).await {
                Ok(embedding) => {
                    memory = memory.with_embedding(embedding);
                }
                Err(e) => {
                    tracing::warn!(error = %e, "memory_store: embedding failed, storing without vector");
                }
            }
        }

        if !self.memory_repo.add(&memory).await? {
            return Err(Error::Tool(
                "memory_store: this conversation was deleted, so nothing was saved".to_string(),
            ));
        }
        if let Some(saved) = &self.saved
            && let Ok(mut saved) = saved.lock()
        {
            saved.push(memory.id.clone());
        }

        let response = serde_json::json!({
            "id": memory.id,
            "status": "stored",
            "content": memory.content
        });

        Ok(response.to_string())
    }

    async fn search(&self, arguments: &str) -> Result<String> {
        #[derive(serde::Deserialize)]
        struct SearchArgs {
            query: String,
            #[serde(default = "default_limit")]
            limit: usize,
        }

        const fn default_limit() -> usize {
            5
        }

        let args: SearchArgs = serde_json::from_str(arguments)
            .map_err(|e| Error::Tool(format!("memory_search: invalid arguments: {e}")))?;

        let memories = if let Some(ref ai) = self.memory_ai {
            match ai.embed(&args.query).await {
                Ok(embedding) => {
                    self.memory_repo
                        .search_hybrid(&self.user_id, &args.query, Some(&embedding), args.limit)
                        .await?
                }
                Err(e) => {
                    tracing::warn!(error = %e, "memory_search: embedding failed, falling back to text search");
                    self.memory_repo.search(&self.user_id, &args.query).await?
                }
            }
        } else {
            self.memory_repo.search(&self.user_id, &args.query).await?
        };

        let results: Vec<serde_json::Value> = memories
            .iter()
            .take(args.limit)
            .map(|m| {
                serde_json::json!({
                    "id": m.id,
                    "content": m.content,
                    "category": m.category.to_string(),
                    "tags": m.tags
                })
            })
            .collect();

        Ok(serde_json::json!({ "memories": results }).to_string())
    }

    async fn forget(&self, arguments: &str) -> Result<String> {
        #[derive(serde::Deserialize)]
        struct ForgetArgs {
            id: String,
        }

        let args: ForgetArgs = serde_json::from_str(arguments)
            .map_err(|e| Error::Tool(format!("memory_forget: invalid arguments: {e}")))?;

        // Only this user's: another user's memory is not found, and copies
        // of it are never touched
        let deleted = self.memory_repo.delete_for(&self.user_id, &args.id).await?;

        let response = if deleted {
            serde_json::json!({ "status": "forgotten", "id": args.id })
        } else {
            serde_json::json!({ "status": "not_found", "id": args.id })
        };

        Ok(response.to_string())
    }
}

#[async_trait::async_trait]
impl ToolProvider for BuiltinMemoryTools {
    fn definitions(&self) -> Vec<agent_core::types::Tool> {
        Self::core_definitions()
    }

    async fn execute(&self, name: &str, arguments: &str) -> anyhow::Result<String> {
        self.dispatch(name, arguments)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    fn kind(&self, name: &str) -> ToolKind {
        match name {
            "memory_search" => ToolKind::Read,
            _ => ToolKind::Mutate,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn make_tools() -> BuiltinMemoryTools {
        let pool = crate::db::init_memory().await.unwrap();
        let user_repo = crate::db::UserRepo::new(pool.clone());
        let user = user_repo.find_or_create("test_user").await.unwrap();
        let repo = MemoryRepo::new(pool);
        BuiltinMemoryTools::new(repo, None, user.id)
    }

    #[tokio::test]
    async fn memory_store_creates_entry() {
        let tools = make_tools().await;
        let result = tools
            .execute(
                "memory_store",
                r#"{"content":"User prefers dark mode","category":"preference"}"#,
            )
            .await
            .unwrap();
        assert!(
            result.contains("stored") || result.contains("Stored"),
            "result: {result}"
        );
    }

    #[tokio::test]
    async fn a_stored_memory_is_deleted_with_its_chat() {
        let pool = crate::db::init_memory().await.unwrap();
        crate::db::UserRepo::new(pool.clone())
            .find_or_create("test_user")
            .await
            .unwrap();
        let sessions = crate::db::SessionRepo::new(pool.clone());
        let chat = sessions
            .find_or_create("test_user", "web", "conv-1", "orin")
            .await
            .unwrap();
        let tools =
            BuiltinMemoryTools::new(MemoryRepo::new(pool.clone()), None, "test_user".into())
                .with_source(chat.id.clone(), "web".to_string());

        tools
            .execute("memory_store", r#"{"content":"User prefers dark mode"}"#)
            .await
            .unwrap();
        let source: (Option<String>, Option<String>) =
            sqlx::query_as("SELECT source_session_id, source_channel FROM memories")
                .fetch_one(pool.pool())
                .await
                .unwrap();
        assert_eq!(source, (Some(chat.id.clone()), Some("web".to_string())));

        sessions
            .delete_web_conversations("test_user", Some("conv-1"))
            .await
            .unwrap();
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM memories")
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert_eq!(left, 0);

        // A turn still running when its chat was deleted saves nothing
        let late = tools
            .execute("memory_store", r#"{"content":"User likes tea"}"#)
            .await;
        assert!(late.is_err());
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM memories")
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert_eq!(left, 0);
    }

    #[tokio::test]
    async fn memory_search_returns_results() {
        let tools = make_tools().await;
        // Store something first
        tools
            .execute("memory_store", r#"{"content":"User likes coffee"}"#)
            .await
            .unwrap();
        let result = tools
            .execute("memory_search", r#"{"query":"coffee"}"#)
            .await
            .unwrap();
        assert!(result.contains("coffee"), "result: {result}");
    }

    #[tokio::test]
    async fn memory_forget_deletes_entry() {
        let tools = make_tools().await;
        // Store and get an ID
        let stored = tools
            .execute("memory_store", r#"{"content":"Temporary memory"}"#)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&stored).unwrap();
        let id = v["id"].as_str().unwrap().to_string();

        let result = tools
            .execute("memory_forget", &format!(r#"{{"id":"{id}"}}"#))
            .await
            .unwrap();
        assert!(result.contains("forgotten"), "result: {result}");
    }

    /// Store a memory through `tools`, returning its id
    async fn store_tea(tools: &BuiltinMemoryTools) -> String {
        let stored = tools
            .execute("memory_store", r#"{"content":"User prefers tea"}"#)
            .await
            .unwrap();
        let stored: serde_json::Value = serde_json::from_str(&stored).unwrap();
        stored["id"].as_str().unwrap().to_string()
    }

    /// Whether `user`'s memory `id` is there and not deleted
    async fn live(repo: &MemoryRepo, user: &str, id: &str) -> bool {
        repo.get_without_access_update(user, id)
            .await
            .unwrap()
            .is_some_and(|memory| memory.deleted_at.is_none())
    }

    #[tokio::test]
    async fn memory_forget_reaches_only_the_callers_memories() {
        let pool = crate::db::init_memory().await.unwrap();
        let users = crate::db::UserRepo::new(pool.clone());
        users.find_or_create("alice").await.unwrap();
        users.find_or_create("bob").await.unwrap();
        let repo = MemoryRepo::new(pool.clone());
        let alice = BuiltinMemoryTools::new(repo.clone(), None, "alice".into());
        let bob = BuiltinMemoryTools::new(repo.clone(), None, "bob".into());
        let alices = store_tea(&alice).await;
        let bobs = store_tea(&bob).await;
        let forget = |id: &str| format!(r#"{{"id":"{id}"}}"#);

        // Another user's memory is not found, and stays
        let result = alice
            .execute("memory_forget", &forget(&bobs))
            .await
            .unwrap();
        assert!(result.contains("not_found"), "result: {result}");
        assert!(live(&repo, "bob", &bobs).await);

        // Forgetting one's own leaves another user's with the same content
        let result = alice
            .execute("memory_forget", &forget(&alices))
            .await
            .unwrap();
        assert!(result.contains("forgotten"), "result: {result}");
        assert!(!live(&repo, "alice", &alices).await);
        assert!(live(&repo, "bob", &bobs).await);
    }

    #[tokio::test]
    async fn tool_definitions_returns_three_tools() {
        let defs = BuiltinMemoryTools::tool_definitions();
        assert_eq!(defs.len(), 3);
        let names: Vec<&str> = defs.iter().map(|d| d.function.name.as_str()).collect();
        assert!(names.contains(&"memory_store"));
        assert!(names.contains(&"memory_search"));
        assert!(names.contains(&"memory_forget"));
    }

    #[tokio::test]
    async fn unknown_tool_returns_error() {
        let tools = make_tools().await;
        let result = tools.execute("memory_unknown", "{}").await;
        assert!(result.is_err());
    }
}
