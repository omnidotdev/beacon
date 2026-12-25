//! HTTP client for syncing memories with the cloud API

use std::collections::HashMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::db::{AccountDelete, DbPool, Memory, MemoryCategory, MemoryRepo, UserRepo};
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
  pushMemories(input: $input) { pushed updated duplicates memories { gatewayMemoryId id deleted } }
}";

/// Longest one sync request may take, so a stalled API cannot hang the
/// sync loop
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Longest connecting to the sync API may take
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How much of an API error's body goes into the error and the log
const ERROR_BODY_CHARS: usize = 500;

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

/// How many memories one push request carries: the API's limit of 200 a
/// push, which it can store inside one write's time limit
pub const PUSH_BATCH: usize = 200;

/// The documents the client sends, for checks against the API's limits
pub const DOCUMENTS: [&str; 2] = [PUSH_MUTATION, PULL_QUERY];

/// One memory as the API's `PushMemoryInput` takes it
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PushMemoryInput {
    gateway_memory_id: String,
    category: String,
    content: String,
    /// For a delete, the hash of the content the memory had, so the API can
    /// find a copy it holds under another device's id
    #[serde(skip_serializing_if = "Option::is_none")]
    content_hash: Option<String>,
    /// For a delete, the id of the API memory it went into, when known
    #[serde(skip_serializing_if = "Option::is_none")]
    cloud_id: Option<String>,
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
    /// Where each pushed memory went
    #[serde(default)]
    memories: Vec<PushedMemory>,
}

/// The id the API keeps a pushed memory under, by the id it was pushed as
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PushedMemory {
    gateway_memory_id: String,
    id: String,
    /// Whether that API memory is deleted
    deleted: bool,
}

/// Where the API keeps a pushed memory: its id there, and whether it is
/// deleted
#[derive(Debug, Clone)]
struct Placed {
    cloud_id: String,
    deleted: bool,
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
                capped(&messages.join(", "))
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

/// `stamp` as RFC 3339 in UTC, or `None` when it is not a time; the
/// database writes `YYYY-MM-DD HH:MM:SS` (UTC, no zone), which the API would
/// otherwise read as its local time
fn utc_rfc3339(stamp: &str) -> Option<String> {
    crate::db::parse_timestamp(stamp)
        .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

/// `memory` as the API's push input, or `None` (with a warning) when one of
/// its times is unreadable: the API would refuse the whole push for it. A
/// deleted memory goes out with no content, only the hash it had
fn push_input(memory: &Memory, device_id: &str) -> Option<PushMemoryInput> {
    let deleted_at = memory.deleted_at.as_deref().map(utc_rfc3339);
    let (Some(updated_at), false) = (
        utc_rfc3339(&memory.updated_at),
        matches!(deleted_at, Some(None)),
    ) else {
        tracing::warn!(
            memory_id = %memory.id,
            "memory has a time the sync API cannot read; not sent"
        );
        return None;
    };
    let deleted_at = deleted_at.flatten();
    let deleted = deleted_at.is_some();
    Some(PushMemoryInput {
        gateway_memory_id: memory.id.clone(),
        category: memory.category.to_string(),
        content: if deleted {
            String::new()
        } else {
            memory.content.clone()
        },
        cloud_id: if deleted {
            memory.cloud_id.clone()
        } else {
            None
        },
        content_hash: if deleted {
            memory.content_hash.clone()
        } else {
            None
        },
        tags: if deleted {
            "[]".to_string()
        } else {
            serde_json::to_string(&memory.tags).unwrap_or_else(|_| "[]".to_string())
        },
        pinned: memory.pinned,
        access_count: memory.access_count,
        source_session_id: if deleted {
            None
        } else {
            memory.source_session_id.clone()
        },
        source_channel: if deleted {
            None
        } else {
            memory.source_channel.clone()
        },
        origin_device_id: memory
            .origin_device_id
            .clone()
            .or_else(|| Some(device_id.to_string())),
        created_at: memory
            .created_at
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        updated_at,
        deleted_at,
    })
}

/// A deleted account's memory delete as the API's push input. One with a
/// delete time the API cannot read goes out with the current time: the
/// account and its memories are gone, so the delete must still reach the API
fn account_delete_input(delete: &AccountDelete, device_id: &str) -> PushMemoryInput {
    let deleted_at = utc_rfc3339(&delete.deleted_at).unwrap_or_else(|| {
        tracing::warn!(
            memory_id = %delete.memory_id,
            "account delete has a time the sync API cannot read; sent with the current time"
        );
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    });
    PushMemoryInput {
        gateway_memory_id: delete.memory_id.clone(),
        category: MemoryCategory::Fact.to_string(),
        content: String::new(),
        content_hash: delete.content_hash.clone(),
        cloud_id: delete.cloud_id.clone(),
        tags: "[]".to_string(),
        pinned: false,
        access_count: 0,
        source_session_id: None,
        source_channel: None,
        origin_device_id: Some(device_id.to_string()),
        created_at: deleted_at.clone(),
        updated_at: deleted_at.clone(),
        deleted_at: Some(deleted_at),
    }
}

/// At most [`ERROR_BODY_CHARS`] of `body`, marked when cut
fn capped(body: &str) -> String {
    match body.char_indices().nth(ERROR_BODY_CHARS) {
        Some((end, _)) => format!("{}...", &body[..end]),
        None => body.to_string(),
    }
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
            client: reqwest::Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .connect_timeout(CONNECT_TIMEOUT)
                .build()
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "memory sync HTTP client without timeouts");
                    reqwest::Client::new()
                }),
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
    /// Takes the user's unsynced memories (never synced, or changed since)
    /// and sends them through `pushMemories`, at most [`PUSH_BATCH`] a
    /// request: deletes first, then live memories. In the other order, a
    /// memory deleted and learned again before a sync would go out live
    /// first, merge into the cloud copy of the deleted one, and be removed
    /// by its delete right after. Each is marked synced only if nothing
    /// changed it while the push was out. A deleted account's deletes go
    /// first of all. Other users' memories never leave the gateway
    ///
    /// # Errors
    ///
    /// Returns error if database query or API call fails
    pub async fn push_changes(&self, db: &DbPool) -> Result<usize> {
        let repo = MemoryRepo::new(db.clone());
        let mut sent = 0;

        let account = repo.account_deletes(&self.user_id).await?;
        for batch in account.chunks(PUSH_BATCH) {
            let input: Vec<PushMemoryInput> = batch
                .iter()
                .map(|delete| account_delete_input(delete, &self.device_id))
                .collect();
            self.push(&input).await?;
            let ids: Vec<String> = batch.iter().map(|d| d.memory_id.clone()).collect();
            repo.clear_account_deletes(&ids).await?;
            sent += input.len();
        }

        let claimed = repo.claim_unsynced(&self.user_id).await?;
        let (deleted, live): (Vec<&Memory>, Vec<&Memory>) =
            claimed.iter().partition(|m| m.deleted_at.is_some());
        for batch in deleted.chunks(PUSH_BATCH).chain(live.chunks(PUSH_BATCH)) {
            let (input, ready): (Vec<PushMemoryInput>, Vec<Memory>) = batch
                .iter()
                .filter_map(|m| push_input(m, &self.device_id).map(|input| (input, (*m).clone())))
                .unzip();
            let placed = self.push(&input).await?;
            let cloud_ids: HashMap<String, String> = placed
                .iter()
                .map(|(id, at)| (id.clone(), at.cloud_id.clone()))
                .collect();
            repo.mark_synced(&ready, &cloud_ids).await?;
            // Sent live, but the API's memory is deleted (a delete made
            // elsewhere, which this gateway may have missed while an
            // earlier answer was lost): delete it here too
            for memory in ready.iter().filter(|m| m.deleted_at.is_none()) {
                if placed.get(&memory.id).is_some_and(|at| at.deleted) {
                    repo.apply_remote_delete(&self.user_id, &memory.id, &crate::db::now())
                        .await?;
                }
            }
            sent += ready.len();
        }

        if sent == 0 {
            tracing::debug!("no unsynced memories to push");
        }
        Ok(sent)
    }

    /// Send one `pushMemories` request, unless `input` is empty, and read
    /// the id the API keeps each memory under, by the id it was pushed as
    async fn push(&self, input: &[PushMemoryInput]) -> Result<HashMap<String, Placed>> {
        if input.is_empty() {
            return Ok(HashMap::new());
        }
        let result = self
            .graphql::<PushMemoriesData>(
                PUSH_MUTATION,
                serde_json::json!({ "input": input }),
                "push",
            )
            .await?
            .push_memories;
        tracing::info!(
            pushed = result.pushed,
            updated = result.updated,
            duplicates = result.duplicates,
            "pushed memory changes to cloud"
        );
        Ok(result
            .memories
            .into_iter()
            .map(|memory| {
                (
                    memory.gateway_memory_id,
                    Placed {
                        cloud_id: memory.id,
                        deleted: memory.deleted,
                    },
                )
            })
            .collect())
    }

    /// Pull changes from the cloud API
    ///
    /// Calls the API's `memoriesSince` query for the signed-in user from
    /// where the last pull stopped, stores new and changed memories as the
    /// sync user's (LWW merge), and applies deletes made elsewhere. A memory
    /// deleted here is never brought back by a pull: its delete goes out
    /// with the next push
    ///
    /// # Errors
    ///
    /// Returns error if API call or database operation fails, or if the API
    /// did not accept the sign-in token
    pub async fn pull_changes(&self, db: &DbPool) -> Result<usize> {
        let repo = MemoryRepo::new(db.clone());
        // A deleted account's deletes go out first: until then, a pull would
        // bring its memories back from the API
        if !repo.account_deletes(&self.user_id).await?.is_empty() {
            tracing::info!("memory sync pull waits for a deleted account's deletes to go out");
            return Ok(0);
        }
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
        let scope = self.cursor_scope();
        let mut since = repo
            .pull_cursor(&scope)
            .await?
            .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string());
        let mut total_pulled = 0;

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
                let memory = remote_to_memory(remote, &self.user_id, &self.device_id);
                // A deleted account's memory, its delete not out yet
                if repo.is_account_delete(&memory.id).await? {
                    continue;
                }
                if let Some(deleted_at) = memory.deleted_at.as_deref() {
                    // Deleted elsewhere: delete every copy here, by its id
                    // or by the API memory it went into (a delete under
                    // another device's id names that memory). A deleted
                    // memory stays deleted for its id (beacon-api keeps the
                    // same rule); content learned again has a new id
                    repo.apply_remote_delete_of(&self.user_id, &memory.id, &remote.id, deleted_at)
                        .await?;
                    total_pulled += 1;
                    continue;
                }
                // By its id, else the copy this gateway merged into it, which
                // carries it as its `cloud_id`: an edit elsewhere updates that
                // copy instead of adding the memory beside it
                let local = match repo
                    .get_without_access_update(&self.user_id, &memory.id)
                    .await?
                {
                    Some(local) => Some(local),
                    None => repo.find_by_cloud_id(&self.user_id, &remote.id).await?,
                };
                match local {
                    // Deleted here and not pushed yet: the delete wins
                    Some(local) if local.deleted_at.is_some() => {}
                    Some(local) => {
                        let mut merged = merge_memory(&local, &memory);
                        merged.id.clone_from(&local.id);
                        merged.cloud_id = Some(remote.id.clone());
                        repo.upsert_from_remote(&merged).await?;
                    }
                    None => {
                        repo.upsert_from_remote(&memory).await?;
                    }
                }

                total_pulled += 1;
            }

            // A page that does not move the cursor would come back forever
            let stuck = result.has_more && result.cursor == since;
            since = result.cursor;
            repo.set_pull_cursor(&scope, &since).await?;
            if stuck {
                tracing::warn!(
                    cursor = %since,
                    "memory sync stopped: the API returned more changes without moving its cursor"
                );
                break;
            }
            if !result.has_more {
                break;
            }
        }

        if total_pulled > 0 {
            tracing::info!(count = total_pulled, "pulled memory changes from cloud");
        }

        Ok(total_pulled)
    }

    /// The key the pull cursor is kept under: the sync API and the sync
    /// user, whose memories the cursor walks. Not the device id, which
    /// changes when `BEACON_DEVICE_ID` does
    fn cursor_scope(&self) -> String {
        format!("{}#{}", self.api_url, self.user_id)
    }

    /// Run a full sync: push local changes, then pull remote changes
    ///
    /// # Errors
    ///
    /// Returns error if push or pull fails
    pub async fn full_sync(&self, db: &DbPool) -> Result<()> {
        // A failed push still lets this sync pull what changed elsewhere
        let pushed = self.push_changes(db).await;
        if let Err(error) = &pushed {
            tracing::warn!(%error, "memory sync push failed; pulling anyway");
        }
        let pulled = self.pull_changes(db).await?;
        let pushed = pushed?;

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
            return Err(Error::Database(format!(
                "sync API error {status}: {}",
                capped(&body)
            )));
        }

        response.json::<GraphQlResponse<T>>().await?.into_data(what)
    }
}

/// Convert a remote memory from the API into `user_id`'s local memory on
/// device `device_id`
fn remote_to_memory(remote: &RemoteMemory, user_id: &str, device_id: &str) -> Memory {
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
        // One this device made comes back as its own, not another device's
        origin_device_id: remote
            .origin_device_id
            .clone()
            .filter(|origin| !origin.is_empty() && origin != device_id),
        updated_at: remote.updated_at.clone(),
        deleted_at: remote.deleted_at.clone(),
        synced_at: None,
        cloud_id: Some(remote.id.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Memory, MemoryCategory, PUSH_BATCH, RemoteMemory, SyncClient, push_input, remote_to_memory,
        token_subject, utc_rfc3339,
    };

    fn remote(origin: Option<&str>) -> RemoteMemory {
        RemoteMemory {
            id: "cloud-1".to_string(),
            gateway_memory_id: "mem-1".to_string(),
            category: "fact".to_string(),
            content: "remembered".to_string(),
            content_hash: None,
            tags: "[]".to_string(),
            pinned: false,
            access_count: 0,
            source_session_id: Some("session-1".to_string()),
            source_channel: Some("web".to_string()),
            origin_device_id: origin.map(str::to_string),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            deleted_at: None,
        }
    }

    #[test]
    fn this_devices_own_memories_come_back_as_local_ones() {
        let origin =
            |remote: &RemoteMemory| remote_to_memory(remote, "user", "device-a").origin_device_id;
        assert_eq!(origin(&remote(Some("device-a"))), None);
        assert_eq!(origin(&remote(Some(""))), None);
        assert_eq!(origin(&remote(None)), None);
        assert_eq!(
            origin(&remote(Some("device-b"))).as_deref(),
            Some("device-b")
        );
    }

    #[test]
    fn the_cursor_is_kept_per_api_and_user() {
        let a = SyncClient::new("https://api.example.com/", "device-a", "user-1");
        let restarted = SyncClient::new("https://api.example.com", "device-b", "user-1");
        let other = SyncClient::new("https://api.example.com", "device-a", "user-2");
        assert_eq!(a.cursor_scope(), "https://api.example.com#user-1");
        assert_eq!(a.cursor_scope(), restarted.cursor_scope());
        assert_ne!(a.cursor_scope(), other.cursor_scope());
    }

    #[test]
    fn a_deleted_memory_goes_out_with_only_its_hash() {
        let mut memory = Memory::new(
            "user".to_string(),
            MemoryCategory::Fact,
            "private".to_string(),
        );
        memory.tags = vec!["secret".to_string()];
        memory.source_channel = Some("web".to_string());
        memory.deleted_at = Some("2026-12-24 10:00:00".to_string());
        let input = serde_json::to_value(push_input(&memory, "device-a").unwrap()).unwrap();
        assert_eq!(input["content"], "");
        assert_eq!(input["tags"], "[]");
        assert_eq!(input["sourceChannel"], serde_json::Value::Null);
        assert_eq!(
            input["contentHash"],
            Memory::compute_content_hash("private").as_str()
        );
        assert_eq!(input["deletedAt"], "2026-12-24T10:00:00.000Z");

        // A live memory leaves the hash to the API
        memory.deleted_at = None;
        let input = serde_json::to_value(push_input(&memory, "device-a").unwrap()).unwrap();
        assert!(input.get("contentHash").is_none());
        assert_eq!(input["content"], "private");
    }

    #[test]
    fn a_memory_with_an_unreadable_time_is_not_sent() {
        let mut memory = Memory::new("user".to_string(), MemoryCategory::Fact, "x".to_string());
        memory.updated_at = "yesterday".to_string();
        assert!(push_input(&memory, "device-a").is_none());
        memory.updated_at = "2026-12-24 10:00:00".to_string();
        memory.deleted_at = Some("soon".to_string());
        assert!(push_input(&memory, "device-a").is_none());
    }

    #[test]
    fn an_account_delete_with_an_unreadable_time_still_goes_out() {
        let delete = crate::db::AccountDelete {
            memory_id: "mem_gone".to_string(),
            content_hash: Some("h".to_string()),
            cloud_id: Some("cloud-1".to_string()),
            deleted_at: "soon".to_string(),
        };
        let input = super::account_delete_input(&delete, "device-a");
        let sent = input.deleted_at.expect("a delete time");
        assert!(crate::db::parse_timestamp(&sent).is_some(), "{sent}");
        assert_eq!(input.content_hash.as_deref(), Some("h"));
        assert_eq!(input.cloud_id.as_deref(), Some("cloud-1"));
    }

    #[test]
    fn an_api_error_body_is_cut_short() {
        let long = "é".repeat(600);
        let cut = super::capped(&long);
        assert_eq!(cut.chars().count(), super::ERROR_BODY_CHARS + 3);
        assert!(cut.ends_with("..."));
        assert_eq!(super::capped("short"), "short");
    }

    #[test]
    fn a_push_batch_fits_the_apis_push_limit() {
        // beacon-api refuses a push of more than 200 memories
        const API_MAX_PUSH: usize = 200;
        assert!((1..=API_MAX_PUSH).contains(&PUSH_BATCH));
    }

    #[test]
    fn database_timestamps_go_out_as_utc() {
        assert_eq!(
            utc_rfc3339("2026-12-24 10:00:00").as_deref(),
            Some("2026-12-24T10:00:00.000Z")
        );
        assert_eq!(
            utc_rfc3339("2026-12-24T12:00:00.5+02:00").as_deref(),
            Some("2026-12-24T10:00:00.500Z")
        );
        assert_eq!(utc_rfc3339("not a time"), None);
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
