//! life.json memory export/import API endpoints

use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{delete, get, post},
};
use serde::{Deserialize, Serialize};

use super::ApiState;
use super::auth::{AuthIdentity, RequestScope, request_scope};
use crate::context::life_json_sync;
use crate::db::{Memory, MemoryCategory, is_local_user};

// --- Request/Response types ---

/// Query parameters for export
#[derive(Deserialize)]
pub struct ExportQuery {
    /// User ID to export memories for
    pub user_id: String,
    /// Persona ID for the assistants key (defaults to active persona)
    pub persona_id: Option<String>,
    /// Max number of memories to export
    pub limit: Option<usize>,
}

/// Export response
#[derive(Serialize)]
pub struct ExportResponse {
    /// The life.json content with exported memories
    pub life_json: crate::context::LifeJson,
    /// Number of memories exported
    pub count: usize,
}

/// Request body for import
#[derive(Deserialize)]
pub struct ImportRequest {
    /// User ID to import memories for
    pub user_id: String,
    /// Raw life.json content as a JSON string or object
    pub content: serde_json::Value,
    /// Optional persona ID to filter imports to a single assistant section
    pub persona_id: Option<String>,
}

/// Import response
#[derive(Serialize)]
pub struct ImportResponse {
    /// Number of memories imported
    pub imported: usize,
    /// Number of memories skipped (duplicates)
    pub skipped: usize,
}

#[derive(Serialize)]
pub struct ErrorResponse {
    pub error: ErrorDetail,
}

#[derive(Serialize)]
pub struct ErrorDetail {
    pub code: String,
    pub message: String,
}

fn error_response(code: &str, message: &str) -> Json<ErrorResponse> {
    Json(ErrorResponse {
        error: ErrorDetail {
            code: code.to_string(),
            message: message.to_string(),
        },
    })
}

/// A single memory item in API responses
#[derive(Debug, Serialize)]
pub struct MemoryItem {
    pub id: String,
    pub category: String,
    pub content: String,
    pub tags: Vec<String>,
    pub pinned: bool,
    pub access_count: u32,
    pub created_at: String,
    pub accessed_at: String,
    pub source_channel: Option<String>,
}

impl From<&crate::db::Memory> for MemoryItem {
    fn from(m: &crate::db::Memory) -> Self {
        Self {
            id: m.id.clone(),
            category: m.category.to_string(),
            content: m.content.clone(),
            tags: m.tags.clone(),
            pinned: m.pinned,
            access_count: m.access_count,
            created_at: m.created_at.to_rfc3339(),
            accessed_at: m.accessed_at.to_rfc3339(),
            source_channel: m.source_channel.clone(),
        }
    }
}

/// Query parameters for listing/searching memories
#[derive(Debug, Deserialize)]
pub struct MemoryListQuery {
    /// User ID (required)
    pub user_id: String,
    /// Optional category filter
    pub category: Option<String>,
    /// Optional keyword search query
    pub q: Option<String>,
    /// Max results (default: 50)
    pub limit: Option<usize>,
}

/// Request body for adding a memory
#[derive(Debug, Deserialize)]
pub struct AddMemoryRequest {
    pub user_id: String,
    pub content: String,
    pub category: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub pinned: bool,
}

/// Response for list/search endpoints
#[derive(Debug, Serialize)]
pub struct MemoryListResponse {
    pub memories: Vec<MemoryItem>,
    pub count: usize,
}

/// Memory item DTO (embedding excluded for API responses)
#[derive(Serialize)]
pub struct MemoryDto {
    pub id: String,
    pub user_id: String,
    pub category: String,
    pub content: String,
    pub tags: Vec<String>,
    pub pinned: bool,
    pub access_count: u32,
    pub created_at: String,
    pub accessed_at: String,
    pub source_session_id: Option<String>,
    pub source_channel: Option<String>,
}

impl From<&Memory> for MemoryDto {
    fn from(m: &Memory) -> Self {
        Self {
            id: m.id.clone(),
            user_id: m.user_id.clone(),
            category: m.category.to_string(),
            content: m.content.clone(),
            tags: m.tags.clone(),
            pinned: m.pinned,
            access_count: m.access_count,
            created_at: m.created_at.to_rfc3339(),
            accessed_at: m.accessed_at.to_rfc3339(),
            source_session_id: m.source_session_id.clone(),
            source_channel: m.source_channel.clone(),
        }
    }
}

/// Query parameters for the CRUD list endpoint
#[derive(Deserialize)]
pub struct ListQuery {
    pub user_id: String,
    pub category: Option<String>,
    pub limit: Option<usize>,
}

/// Query parameters for the memory search endpoint
#[derive(Deserialize)]
pub struct MemorySearchQuery {
    pub user_id: String,
    pub q: String,
    pub limit: Option<usize>,
}

/// Request body for creating a memory via the CRUD endpoint
#[derive(Deserialize)]
pub struct CreateMemoryRequest {
    pub user_id: String,
    pub content: String,
    pub category: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Response for CRUD list/search endpoints
#[derive(Serialize)]
pub struct ListResponse {
    pub memories: Vec<MemoryDto>,
    pub count: usize,
}

// --- Access ---

type Refusal = (StatusCode, Json<ErrorResponse>);

/// The scope a request to the memory routes runs in, or a 401 when it
/// carries none
async fn request_access(
    state: &ApiState,
    identity: Option<&AuthIdentity>,
    headers: &HeaderMap,
) -> Result<RequestScope, Refusal> {
    request_scope(state, identity, headers)
        .await
        .map_err(|status| {
            (
                status,
                error_response("unauthorized", "Sign in to continue"),
            )
        })
}

/// Whether `scope` covers `user_id`'s memories: the operator key covers
/// anyone, a signed-in user only themselves, and a self-hosted gateway's
/// local person (no tokens or API key configured) only local users, never a
/// signed-in one's
fn covers(scope: &RequestScope, user_id: &str) -> bool {
    match scope {
        RequestScope::Operator => true,
        RequestScope::User(signed_in) => signed_in == user_id,
        RequestScope::Local => is_local_user(user_id),
    }
}

/// Refuse a request for `user_id`'s memories unless its scope covers them.
/// A request never names someone else's
async fn authorize(
    state: &ApiState,
    identity: Option<&AuthIdentity>,
    headers: &HeaderMap,
    user_id: &str,
) -> Result<(), Refusal> {
    let scope = request_access(state, identity, headers).await?;
    if covers(&scope, user_id) {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            error_response("forbidden", "Not allowed for this user"),
        ))
    }
}

/// A 500 with a generic `message`, logging the error itself server-side
fn failed(error: &dyn std::fmt::Display, code: &str, message: &str) -> Refusal {
    tracing::error!(error = %error, code, "{message}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        error_response(code, message),
    )
}

// --- Handlers ---

/// Export memories as life.json format
async fn export_memories(
    State(state): State<Arc<ApiState>>,
    identity: Option<Extension<AuthIdentity>>,
    headers: HeaderMap,
    Query(query): Query<ExportQuery>,
) -> Result<Json<ExportResponse>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, identity.as_deref(), &headers, &query.user_id).await?;
    let persona_id = query.persona_id.unwrap_or_else(|| state.persona_id.clone());

    let result = life_json_sync::export_memories(
        &state.memory_repo,
        &query.user_id,
        &persona_id,
        query.limit,
    )
    .await
    .map_err(|e| failed(&e, "export_error", "Could not export memories"))?;

    Ok(Json(ExportResponse {
        life_json: result.life_json,
        count: result.count,
    }))
}

/// Import memories from life.json content
async fn import_memories(
    State(state): State<Arc<ApiState>>,
    identity: Option<Extension<AuthIdentity>>,
    headers: HeaderMap,
    Json(req): Json<ImportRequest>,
) -> Result<(StatusCode, Json<ImportResponse>), (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, identity.as_deref(), &headers, &req.user_id).await?;
    // Normalize content to a JSON string regardless of input format
    let content_str = match req.content {
        serde_json::Value::String(s) => s,
        other => serde_json::to_string(&other).map_err(|e| {
            tracing::debug!(category = ?e.classify(), "could not read life.json content");
            (
                StatusCode::BAD_REQUEST,
                error_response("invalid_content", "The life.json content could not be read"),
            )
        })?,
    };

    let result = life_json_sync::import_memories(
        &state.memory_repo,
        &req.user_id,
        &content_str,
        req.persona_id.as_deref(),
    )
    .await
    .map_err(|e| {
        if let crate::Error::Serialization(json) = &e {
            // Where it failed, never what it read: the content is the user's
            tracing::debug!(
                category = ?json.classify(),
                line = json.line(),
                column = json.column(),
                "could not parse life.json"
            );
            (
                StatusCode::BAD_REQUEST,
                error_response("parse_error", "The life.json content could not be read"),
            )
        } else {
            failed(&e, "import_error", "Could not import memories")
        }
    })?;

    Ok((
        StatusCode::OK,
        Json(ImportResponse {
            imported: result.imported,
            skipped: result.skipped,
        }),
    ))
}

/// List memories for a user (CRUD endpoint)
async fn crud_list_memories(
    State(state): State<Arc<ApiState>>,
    identity: Option<Extension<AuthIdentity>>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Result<Json<ListResponse>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, identity.as_deref(), &headers, &query.user_id).await?;
    let category = query
        .category
        .as_deref()
        .and_then(MemoryCategory::from_str_value);
    let memories = state
        .memory_repo
        .list(&query.user_id, category)
        .await
        .map_err(|e| failed(&e, "db_error", "Could not list memories"))?;

    let mut dtos: Vec<MemoryDto> = memories.iter().map(MemoryDto::from).collect();
    if let Some(limit) = query.limit {
        dtos.truncate(limit);
    }
    let count = dtos.len();
    Ok(Json(ListResponse {
        memories: dtos,
        count,
    }))
}

/// Search memories by text query (CRUD endpoint)
async fn search_memories(
    State(state): State<Arc<ApiState>>,
    identity: Option<Extension<AuthIdentity>>,
    headers: HeaderMap,
    Query(query): Query<MemorySearchQuery>,
) -> Result<Json<ListResponse>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, identity.as_deref(), &headers, &query.user_id).await?;
    let limit = query.limit.unwrap_or(10);
    let memories = state
        .memory_repo
        .search(&query.user_id, &query.q)
        .await
        .map_err(|e| failed(&e, "db_error", "Could not search memories"))?;

    let dtos: Vec<MemoryDto> = memories.iter().take(limit).map(MemoryDto::from).collect();
    let count = dtos.len();
    Ok(Json(ListResponse {
        memories: dtos,
        count,
    }))
}

/// Create a new memory (CRUD endpoint)
async fn create_memory(
    State(state): State<Arc<ApiState>>,
    identity: Option<Extension<AuthIdentity>>,
    headers: HeaderMap,
    Json(req): Json<CreateMemoryRequest>,
) -> Result<(StatusCode, Json<MemoryDto>), (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, identity.as_deref(), &headers, &req.user_id).await?;
    let category = req
        .category
        .as_deref()
        .and_then(MemoryCategory::from_str_value)
        .unwrap_or(MemoryCategory::General);

    let mut memory = Memory::new(req.user_id, category, req.content);
    for tag in req.tags {
        memory = memory.with_tag(tag);
    }

    state
        .memory_repo
        .add(&memory)
        .await
        .map_err(|e| failed(&e, "db_error", "Could not save the memory"))?;

    Ok((StatusCode::CREATED, Json(MemoryDto::from(&memory))))
}

/// Soft-delete a memory by ID
async fn delete_memory(
    State(state): State<Arc<ApiState>>,
    identity: Option<Extension<AuthIdentity>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, Json<ErrorResponse>)> {
    // Authenticate before looking anything up, so an unauthenticated request
    // learns nothing about which memories exist
    let scope = request_access(&state, identity.as_deref(), &headers).await?;
    let not_found = || {
        (
            StatusCode::NOT_FOUND,
            error_response("not_found", &format!("memory {id} not found")),
        )
    };
    let db_error = |e: crate::Error| failed(&e, "db_error", "Could not delete the memory");
    let memory = state
        .memory_repo
        .get_any_without_access_update(&id)
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)?;
    // Someone else's memory is reported as missing, never as forbidden
    if !covers(&scope, &memory.user_id) {
        return Err(not_found());
    }

    if state
        .memory_repo
        .delete_for(&memory.user_id, &id)
        .await
        .map_err(db_error)?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(not_found())
    }
}

/// Build the memory API router
pub fn router(state: Arc<ApiState>) -> Router {
    Router::new()
        // life.json sync endpoints (existing)
        .route("/export", get(export_memories))
        .route("/import", post(import_memories))
        // Memory management CRUD
        .route("/", get(crud_list_memories).post(create_memory))
        .route("/search", get(search_memories))
        .route("/{id}", delete(delete_memory))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{self, MemoryCategory, MemoryRepo};

    #[tokio::test]
    async fn list_handler_filters_by_user() {
        let pool = db::init_memory().await.unwrap();
        let repo = MemoryRepo::new(pool.clone());
        let user_repo = crate::db::UserRepo::new(pool);

        let alice = user_repo.find_or_create("alice_lhfbu").await.unwrap();
        let bob = user_repo.find_or_create("bob_lhfbu").await.unwrap();

        let m1 = crate::db::Memory::new(
            alice.id.clone(),
            MemoryCategory::Fact,
            "Alice fact".to_string(),
        );
        let m2 =
            crate::db::Memory::new(bob.id.clone(), MemoryCategory::Fact, "Bob fact".to_string());
        repo.add(&m1).await.unwrap();
        repo.add(&m2).await.unwrap();

        let alice_memories = repo.list(&alice.id, None).await.unwrap();
        let bob_memories = repo.list(&bob.id, None).await.unwrap();
        assert_eq!(alice_memories.len(), 1);
        assert_eq!(bob_memories.len(), 1);
        assert!(alice_memories[0].content.contains("Alice"));
        assert!(bob_memories[0].content.contains("Bob"));
    }

    #[tokio::test]
    async fn delete_handler_soft_deletes() {
        let pool = db::init_memory().await.unwrap();
        let repo = MemoryRepo::new(pool.clone());
        let user_repo = crate::db::UserRepo::new(pool);

        let user = user_repo.find_or_create("user_dhsd_delete").await.unwrap();
        let m = crate::db::Memory::new(
            user.id.clone(),
            MemoryCategory::General,
            "to delete".to_string(),
        );
        repo.add(&m).await.unwrap();

        let deleted = repo.delete(&m.id).await.unwrap();
        assert!(deleted);

        // Should not appear in list after soft-delete
        let memories = repo.list(&user.id, None).await.unwrap();
        assert!(memories.is_empty());
    }

    #[test]
    fn memory_dto_omits_embedding() {
        let m = crate::db::Memory::new("u1".to_string(), MemoryCategory::Fact, "test".to_string());
        let dto = MemoryDto::from(&m);
        let json = serde_json::to_string(&dto).unwrap();
        assert!(
            !json.contains("embedding"),
            "DTO must not include embedding field"
        );
    }

    #[test]
    fn memory_item_from_memory() {
        let mem = crate::db::Memory::new(
            "u1".to_string(),
            crate::db::MemoryCategory::Preference,
            "Likes dark mode".to_string(),
        );
        let item = MemoryItem::from(&mem);
        assert_eq!(item.content, "Likes dark mode");
        assert_eq!(item.category, "preference");
        assert!(!item.pinned);
    }

    #[test]
    fn add_memory_request_deserializes() {
        let json =
            r#"{"user_id":"u1","content":"Uses vim","category":"preference","tags":["editor"]}"#;
        let req: AddMemoryRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.content, "Uses vim");
        assert_eq!(req.category, Some("preference".to_string()));
        assert_eq!(req.tags, vec!["editor"]);
    }

    #[test]
    fn add_memory_request_defaults() {
        let json = r#"{"user_id":"u1","content":"Some fact"}"#;
        let req: AddMemoryRequest = serde_json::from_str(json).unwrap();
        assert!(req.category.is_none());
        assert!(req.tags.is_empty());
        assert!(!req.pinned);
    }

    #[test]
    fn memory_list_response_serializes() {
        let resp = MemoryListResponse {
            memories: vec![],
            count: 0,
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"count\":0"));
    }
}
