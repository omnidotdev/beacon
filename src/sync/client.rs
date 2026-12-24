//! HTTP client for syncing memories with the cloud API

use serde::{Deserialize, Serialize};

use crate::db::{DbPool, Memory, MemoryCategory, MemoryRepo, UserRepo};
use crate::{Error, Result};

use super::merge::merge_memory;

/// Client for syncing memories with the Beacon cloud API
#[derive(Clone)]
pub struct SyncClient {
    api_url: String,
    device_id: String,
    /// The local user whose memories this client syncs
    user_id: String,
    client: reqwest::Client,
    auth_token: Option<String>,
}

/// The `pushMemories` mutation, sent with its input as a variable
const PUSH_MUTATION: &str = "mutation PushMemories($input: [PushMemoryInput!]!) {
  pushMemories(input: $input) { pushed updated duplicates }
}";

/// The signed-in user's memories changed since a cursor
const PULL_QUERY: &str = "query MemoriesSince($since: String!, $deviceId: String!) {
  observer {
    memoriesSince(since: $since, deviceId: $deviceId) {
      memories {
        id gatewayMemoryId category content contentHash tags pinned accessCount
        sourceSessionId sourceChannel originDeviceId createdAt updatedAt deletedAt
      }
      cursor
      hasMore
    }
  }
}";

/// One memory as the API's `PushMemoryInput` takes it
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PushMemoryInput {
    gateway_memory_id: String,
    category: String,
    content: String,
    /// A JSON array, encoded as a string
    tags: String,
    pinned: bool,
    access_count: u32,
    source_session_id: Option<String>,
    source_channel: Option<String>,
    origin_device_id: Option<String>,
    created_at: String,
    updated_at: String,
    deleted_at: Option<String>,
}

/// A GraphQL response: `data` or `errors`
#[derive(Debug, Deserialize)]
struct GraphQlResponse<T> {
    data: Option<T>,
    errors: Option<Vec<GraphQlError>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PushMemoriesData {
    push_memories: PushResult,
}

#[derive(Debug, Deserialize)]
struct PushResult {
    pushed: usize,
    updated: usize,
    duplicates: usize,
}

#[derive(Debug, Deserialize)]
struct PullMemoriesData {
    /// `None` when the API did not accept the sign-in token
    observer: Option<ObserverMemories>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ObserverMemories {
    memories_since: MemoriesSinceResult,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MemoriesSinceResult {
    memories: Vec<RemoteMemory>,
    cursor: String,
    has_more: bool,
}

/// Memory as returned from the cloud API
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteMemory {
    id: String,
    gateway_memory_id: String,
    category: String,
    content: String,
    content_hash: Option<String>,
    /// A JSON array, encoded as a string
    tags: String,
    pinned: bool,
    access_count: i32,
    source_session_id: Option<String>,
    source_channel: Option<String>,
    origin_device_id: Option<String>,
    created_at: String,
    updated_at: String,
    deleted_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GraphQlError {
    message: String,
}

impl<T> GraphQlResponse<T> {
    /// The response's data, or an error naming `what` and the API's errors
    fn into_data(self, what: &str) -> Result<T> {
        if let Some(errors) = self.errors.filter(|errors| !errors.is_empty()) {
            let messages: Vec<&str> = errors.iter().map(|e| e.message.as_str()).collect();
            return Err(Error::Database(format!(
                "{what} sync errors: {}",
                messages.join(", ")
            )));
        }
        self.data
            .ok_or_else(|| Error::Database(format!("{what} response missing data")))
    }
}

/// The subject (`sub`) of the sign-in token `token`, read without checking
/// its signature: the gateway only uses it to name the local user whose
/// memories sync, and the cloud API checks the token itself
#[must_use]
pub fn token_subject(token: &str) -> Option<String> {
    use base64::Engine;

    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    claims
        .get("sub")?
        .as_str()
        .filter(|sub| !sub.trim().is_empty())
        .map(str::to_string)
}

/// `stamp` as RFC 3339 in UTC; the database writes `YYYY-MM-DD HH:MM:SS`
/// (UTC, no zone), which the API would otherwise read as its local time
fn utc_rfc3339(stamp: &str) -> String {
    use chrono::{DateTime, NaiveDateTime, SecondsFormat, Utc};

    DateTime::parse_from_rfc3339(stamp)
        .map(|at| at.with_timezone(&Utc))
        .or_else(|_| {
            NaiveDateTime::parse_from_str(stamp, "%Y-%m-%d %H:%M:%S%.f").map(|at| at.and_utc())
        })
        .map_or_else(
            |_| stamp.to_string(),
            |at| at.to_rfc3339_opts(SecondsFormat::Millis, true),
        )
}

impl SyncClient {
    /// Create a client syncing `user_id`'s memories with the API at
    /// `api_url`, as device `device_id`
    #[must_use]
    pub fn new(api_url: &str, device_id: &str, user_id: &str) -> Self {
        Self {
            api_url: api_url.trim_end_matches('/').to_string(),
            device_id: device_id.to_string(),
            user_id: user_id.to_string(),
            client: reqwest::Client::new(),
            auth_token: None,
        }
    }

    /// Set the authentication token for API calls
    #[must_use]
    pub fn with_auth_token(mut self, token: String) -> Self {
        self.auth_token = Some(token);
        self
    }

    /// Push the sync user's local changes to the cloud API
    ///
    /// Sends the user's memories where `updated_at > synced_at` (or
    /// `synced_at` is NULL) through the API's `pushMemories` mutation, and
    /// updates their `synced_at` on success. Other users' memories never
    /// leave the gateway
    ///
    /// # Errors
    ///
    /// Returns error if database query or API call fails
    pub async fn push_changes(&self, db: &DbPool) -> Result<usize> {
        let repo = MemoryRepo::new(db.clone());
        let unsynced = repo.unsynced_for(&self.user_id).await?;

        if unsynced.is_empty() {
            tracing::debug!("no unsynced memories to push");
            return Ok(0);
        }

        let input: Vec<PushMemoryInput> = unsynced
            .iter()
            .map(|m| PushMemoryInput {
                gateway_memory_id: m.id.clone(),
                category: m.category.to_string(),
                // A deleted memory's content never leaves the gateway
                content: if m.deleted_at.is_some() {
                    String::new()
                } else {
                    m.content.clone()
                },
                tags: if m.deleted_at.is_some() {
                    "[]".to_string()
                } else {
                    serde_json::to_string(&m.tags).unwrap_or_else(|_| "[]".to_string())
                },
                pinned: m.pinned,
                access_count: m.access_count,
                source_session_id: m.source_session_id.clone(),
                source_channel: m.source_channel.clone(),
                origin_device_id: m
                    .origin_device_id
                    .clone()
                    .or_else(|| Some(self.device_id.clone())),
                created_at: utc_rfc3339(&m.created_at.to_rfc3339()),
                updated_at: utc_rfc3339(&m.updated_at),
                deleted_at: m.deleted_at.as_deref().map(utc_rfc3339),
            })
            .collect();

        let result = self
            .graphql::<PushMemoriesData>(
                PUSH_MUTATION,
                serde_json::json!({ "input": input }),
                "push",
            )
            .await?
            .push_memories;

        // Mark pushed memories as synced, unless they changed meanwhile
        repo.mark_synced(&unsynced).await?;

        tracing::info!(
            pushed = result.pushed,
            updated = result.updated,
            duplicates = result.duplicates,
            "pushed memory changes to cloud"
        );

        Ok(unsynced.len())
    }

    /// Pull changes from the cloud API
    ///
    /// Calls the API's `memoriesSince` query for the signed-in user, upserts
    /// locally with LWW merge as the sync user's memories, and marks pulled
    /// memories for re-embedding.
    ///
    /// # Errors
    ///
    /// Returns error if API call or database operation fails, or if the API
    /// did not accept the sign-in token
    pub async fn pull_changes(&self, db: &DbPool) -> Result<usize> {
        let repo = MemoryRepo::new(db.clone());
        // Pulled memories belong to the sync user, who has to be a user of
        // this gateway already
        if UserRepo::new(db.clone())
            .find(&self.user_id)
            .await?
            .is_none()
        {
            return Err(Error::Database(format!(
                "memory sync user {} is not a user of this gateway; set BEACON_SYNC_USER_ID",
                self.user_id
            )));
        }
        let mut total_pulled = 0;
        let mut since = "1970-01-01T00:00:00Z".to_string();

        loop {
            let data = self
                .graphql::<PullMemoriesData>(
                    PULL_QUERY,
                    serde_json::json!({ "since": since, "deviceId": self.device_id }),
                    "pull",
                )
                .await?;
            let Some(observer) = data.observer else {
                return Err(Error::Database(
                    "the sync API did not accept the sync token; set a current \
                     BEACON_SYNC_TOKEN"
                        .to_string(),
                ));
            };
            let result = observer.memories_since;

            for remote in &result.memories {
                let memory = remote_to_memory(remote, &self.user_id);

                // Check if we already have this memory locally
                if let Some(local) = repo.get_without_access_update(&memory.id).await? {
                    let merged = merge_memory(&local, &memory);
                    repo.upsert_from_remote(&merged).await?;
                } else {
                    repo.upsert_from_remote(&memory).await?;
                }

                total_pulled += 1;
            }

            if !result.has_more {
                break;
            }
            // A page that does not move the cursor would come back forever
            if result.cursor == since {
                tracing::warn!(
                    cursor = %since,
                    "memory sync stopped: the API returned more changes without moving its cursor"
                );
                break;
            }
            since = result.cursor;
        }

        if total_pulled > 0 {
            tracing::info!(count = total_pulled, "pulled memory changes from cloud");
        }

        Ok(total_pulled)
    }

    /// Run a full sync: push local changes, then pull remote changes
    ///
    /// # Errors
    ///
    /// Returns error if push or pull fails
    pub async fn full_sync(&self, db: &DbPool) -> Result<()> {
        let pushed = self.push_changes(db).await?;
        let pulled = self.pull_changes(db).await?;

        if pushed > 0 || pulled > 0 {
            tracing::info!(pushed, pulled, "memory sync complete");
        }

        Ok(())
    }

    /// Send `query` with `variables` to the API, and read its data as `T`
    async fn graphql<T: serde::de::DeserializeOwned>(
        &self,
        query: &str,
        variables: serde_json::Value,
        what: &str,
    ) -> Result<T> {
        let url = format!("{}/graphql", self.api_url);

        let body = serde_json::json!({
            "query": query,
            "variables": variables,
        });

        let mut request = self.client.post(&url).json(&body);

        if let Some(ref token) = self.auth_token {
            request = request.bearer_auth(token);
        }

        let response = request.send().await?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(Error::Database(format!("sync API error {status}: {body}")));
        }

        response.json::<GraphQlResponse<T>>().await?.into_data(what)
    }
}

/// Convert a remote memory from the API into `user_id`'s local memory
fn remote_to_memory(remote: &RemoteMemory, user_id: &str) -> Memory {
    use chrono::{DateTime, Utc};

    let category = match remote.category.as_str() {
        "preference" => MemoryCategory::Preference,
        "fact" => MemoryCategory::Fact,
        "correction" => MemoryCategory::Correction,
        _ => MemoryCategory::General,
    };

    let tags: Vec<String> = serde_json::from_str(&remote.tags).unwrap_or_default();

    let created_at = DateTime::parse_from_rfc3339(&remote.created_at)
        .map_or_else(|_| Utc::now(), |dt| dt.with_timezone(&Utc));

    let accessed_at = created_at;

    Memory {
        id: remote.gateway_memory_id.clone(),
        user_id: user_id.to_string(),
        category,
        content: remote.content.clone(),
        tags,
        pinned: remote.pinned,
        access_count: u32::try_from(remote.access_count).unwrap_or(0),
        created_at,
        accessed_at,
        embedding: None, // Embeddings are device-local, will be re-generated
        source_session_id: remote.source_session_id.clone(),
        source_channel: remote.source_channel.clone(),
        content_hash: remote.content_hash.clone(),
        origin_device_id: remote.origin_device_id.clone(),
        updated_at: remote.updated_at.clone(),
        deleted_at: remote.deleted_at.clone(),
        synced_at: None,
        cloud_id: Some(remote.id.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::{token_subject, utc_rfc3339};

    #[test]
    fn database_timestamps_go_out_as_utc() {
        assert_eq!(
            utc_rfc3339("2026-12-24 10:00:00"),
            "2026-12-24T10:00:00.000Z"
        );
        assert_eq!(
            utc_rfc3339("2026-12-24T12:00:00.5+02:00"),
            "2026-12-24T10:00:00.500Z"
        );
        assert_eq!(utc_rfc3339("not a time"), "not a time");
    }

    #[test]
    fn the_token_subject_is_read_from_its_payload() {
        use base64::Engine;
        let payload =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"sub":"user-1"}"#);
        assert_eq!(
            token_subject(&format!("head.{payload}.sig")).as_deref(),
            Some("user-1")
        );
        assert_eq!(token_subject("opaque-key"), None);
        let blank = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"sub":" "}"#);
        assert_eq!(token_subject(&format!("head.{blank}.sig")), None);
    }
}
