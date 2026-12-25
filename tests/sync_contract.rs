//! The memory sync client against a stand-in for the Beacon cloud API
//!
//! The stand-in checks every request against a snapshot of beacon-api's real
//! schema (`fixtures/beacon_api_schema.graphql`): the document must validate
//! and its variables must coerce to the declared input types, as the real
//! server would require. It then answers with responses in the schema's
//! shape, so the client is tested end to end against the contract

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

use apollo_compiler::request::coerce_variable_values;
use apollo_compiler::response::JsonMap;
use apollo_compiler::validation::Valid;
use apollo_compiler::{ExecutableDocument, Schema};
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::post;
use axum::{Json, Router};
use beacon_gateway::DbPool;
use beacon_gateway::db::{self, Memory, MemoryCategory, MemoryRepo, UserRepo};
use beacon_gateway::sync::SyncClient;
use serde_json::{Value, json};

const SCHEMA: &str = include_str!("fixtures/beacon_api_schema.graphql");
const TOKEN: &str = "test-token";
const DEVICE: &str = "device-a";
const OWNER: &str = "owner";

/// One request the stand-in received
#[derive(Debug, Clone)]
struct Received {
    operation: String,
    variables: Value,
    authorization: Option<String>,
}

/// The stand-in API's state
struct Api {
    schema: Valid<Schema>,
    received: Mutex<Vec<Received>>,
    /// Requests the real API would have refused, with why
    refused: Mutex<Vec<String>>,
    /// `memoriesSince` pages to answer with, in order
    pages: Mutex<VecDeque<Value>>,
    /// Answer `observer: null`, as the API does for a token it rejects
    signed_out: bool,
    /// Hold the answer to the first request for this operation until the
    /// test releases it; later ones answer at once
    hold: Option<&'static str>,
    /// Whether the held request has come
    held: AtomicBool,
    /// Told when the held operation arrives
    arrived: Notify,
    /// Lets the held operation answer
    release: Notify,
    /// Refuse every push, as the API does when it is down
    fail_push: bool,
    /// What the API holds, kept by its rules for pushes
    cloud: Mutex<Cloud>,
}

/// beacon-api's request limits: lexical tokens a document may hold, and
/// memories a push may carry
const API_MAX_TOKENS: usize = 1000;
const API_MAX_PUSH: usize = 200;

/// The lexical tokens in a GraphQL document, as the API's parser counts
/// them for its token limit
fn tokens(document: &str) -> usize {
    let mut count = 0;
    let mut chars = document.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() || c == ',' => {}
            '#' => while chars.next_if(|c| *c != '\n').is_some() {},
            '"' => {
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => {
                            chars.next();
                        }
                        '"' => break,
                        _ => {}
                    }
                }
                count += 1;
            }
            '.' => {
                chars.next();
                chars.next();
                count += 1;
            }
            c if c.is_alphanumeric() || c == '_' || c == '-' => {
                while chars
                    .next_if(|c| c.is_alphanumeric() || *c == '_' || *c == '.')
                    .is_some()
                {}
                count += 1;
            }
            _ => count += 1,
        }
    }
    count
}

/// One memory the API holds
#[derive(Debug, Clone)]
struct CloudRow {
    /// The gateway id it was pushed under, which with the user is the
    /// memory: nothing is matched by content
    id: String,
    content: String,
    deleted: bool,
}

/// What the API holds for the sync user, by the rules beacon-api keeps: a
/// memory is its gateway id, the newest push of it wins, and deletes are
/// final for their id
#[derive(Debug, Default)]
struct Cloud {
    rows: Vec<CloudRow>,
}

impl Cloud {
    /// Apply one pushed memory
    fn push(&mut self, item: &Value) {
        let id = item["gatewayMemoryId"].as_str().unwrap_or_default();
        let content = item["content"].as_str().unwrap_or_default();
        let deleted = !item["deletedAt"].is_null();
        match self.rows.iter_mut().find(|row| row.id == id) {
            None if deleted => {}
            None => self.rows.push(CloudRow {
                id: id.to_string(),
                content: content.to_string(),
                deleted: false,
            }),
            Some(row) if row.deleted => {}
            Some(row) if deleted => {
                row.deleted = true;
                row.content.clear();
            }
            Some(row) => row.content = content.to_string(),
        }
    }

    /// The memory pushed as `id`
    fn row(&self, id: &str) -> Option<CloudRow> {
        self.rows.iter().find(|row| row.id == id).cloned()
    }
}

/// The name of the operation in `query`, if the real API would run it with
/// `variables`; otherwise why it would refuse
fn check(schema: &Valid<Schema>, query: &str, variables: &Value) -> Result<String, String> {
    let document = ExecutableDocument::parse_and_validate(schema, query, "request.graphql")
        .map_err(|errors| errors.to_string())?;
    let operation = document
        .operations
        .get(None)
        .map_err(|error| format!("{error:?}"))?;
    let variables: JsonMap =
        serde_json::from_value(variables.clone()).map_err(|error| error.to_string())?;
    coerce_variable_values(schema, operation, &variables).map_err(|error| format!("{error:?}"))?;
    if tokens(query) > API_MAX_TOKENS {
        return Err(format!("document over {API_MAX_TOKENS} tokens"));
    }
    if variables
        .get("input")
        .and_then(|input| input.as_array())
        .is_some_and(|input| input.len() > API_MAX_PUSH)
    {
        return Err(format!("a push takes at most {API_MAX_PUSH} memories"));
    }
    Ok(operation
        .name
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default())
}

async fn graphql(
    State(api): State<Arc<Api>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    let query = body["query"].as_str().unwrap_or_default();
    let variables = body.get("variables").cloned().unwrap_or_else(|| json!({}));
    let operation = match check(&api.schema, query, &variables) {
        Ok(operation) => operation,
        Err(why) => {
            api.refused.lock().unwrap().push(why.clone());
            return Json(json!({ "errors": [{ "message": why }] }));
        }
    };
    api.received.lock().unwrap().push(Received {
        operation: operation.clone(),
        variables: variables.clone(),
        authorization: headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
    });
    if api.hold == Some(operation.as_str()) && !api.held.swap(true, Ordering::SeqCst) {
        api.arrived.notify_one();
        api.release.notified().await;
    }

    let data = match operation.as_str() {
        "PushMemories" if api.fail_push => {
            return Json(json!({ "errors": [{ "message": "unavailable" }] }));
        }
        "PushMemories" => {
            let input = variables["input"].as_array().cloned().unwrap_or_default();
            {
                let mut cloud = api.cloud.lock().unwrap();
                for item in &input {
                    cloud.push(item);
                }
            }
            json!({ "pushMemories": {
                "pushed": input.len(), "updated": 0, "duplicates": 0,
            } })
        }
        "MemoriesSince" if api.signed_out => json!({ "observer": null }),
        "MemoriesSince" => {
            let page = api.pages.lock().unwrap().pop_front().unwrap_or_else(
                || json!({ "memories": [], "cursor": variables["since"], "hasMore": false }),
            );
            json!({ "observer": { "memoriesSince": page } })
        }
        other => panic!("unexpected operation {other}"),
    };
    Json(json!({ "data": data }))
}

/// Serve a stand-in API answering `memoriesSince` with `pages`
async fn serve(pages: Vec<Value>, signed_out: bool) -> (Arc<Api>, SocketAddr) {
    serve_holding(pages, signed_out, None).await
}

/// Serve a stand-in API that holds its answer to `hold` until released
async fn serve_holding(
    pages: Vec<Value>,
    signed_out: bool,
    hold: Option<&'static str>,
) -> (Arc<Api>, SocketAddr) {
    serve_with(pages, signed_out, hold, false).await
}

/// Serve a stand-in API, refusing every push when `fail_push`
async fn serve_with(
    pages: Vec<Value>,
    signed_out: bool,
    hold: Option<&'static str>,
    fail_push: bool,
) -> (Arc<Api>, SocketAddr) {
    let schema = Schema::parse_and_validate(SCHEMA, "beacon_api_schema.graphql")
        .expect("the schema snapshot is valid");
    let api = Arc::new(Api {
        schema,
        received: Mutex::default(),
        refused: Mutex::default(),
        pages: Mutex::new(pages.into()),
        signed_out,
        hold,
        held: AtomicBool::new(false),
        arrived: Notify::new(),
        release: Notify::new(),
        fail_push,
        cloud: Mutex::default(),
    });
    let router = Router::new()
        .route("/graphql", post(graphql))
        .with_state(api.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (api, addr)
}

fn client(addr: SocketAddr) -> SyncClient {
    SyncClient::new(&format!("http://{addr}/"), DEVICE, OWNER).with_auth_token(TOKEN.to_string())
}

async fn database() -> DbPool {
    db::init_memory().await.unwrap()
}

/// The API's id for its `n`th memory
fn cloud_id(n: u8) -> String {
    format!("0b6f2b8e-2f43-4f7e-9d43-{n:012}")
}

/// A memory the API sends back as its `n`th, in the schema's `Memory` shape
fn remote(n: u8, gateway_id: &str, content: &str, updated_at: &str) -> Value {
    json!({
        "id": cloud_id(n),
        "gatewayMemoryId": gateway_id,
        "category": "fact",
        "content": content,
        "contentHash": format!("hash-{gateway_id}"),
        "tags": "[\"travel\"]",
        "pinned": false,
        "accessCount": 2,
        "sourceSessionId": null,
        "sourceChannel": null,
        "originDeviceId": "device-b",
        "createdAt": "2026-12-01T10:00:00.000Z",
        "updatedAt": updated_at,
        "deletedAt": null,
    })
}

fn refused(api: &Api) -> Vec<String> {
    api.refused.lock().unwrap().clone()
}

fn received(api: &Api) -> Vec<Received> {
    api.received.lock().unwrap().clone()
}

#[tokio::test]
async fn the_stand_in_refuses_what_the_real_api_refuses() {
    let (api, _) = serve(Vec::new(), false).await;
    // The shape the client used to send: `memoriesSince` at the root, and a
    // push input with a field the API does not take
    let root = check(
        &api.schema,
        "query { memoriesSince(since: \"x\", deviceId: \"d\") { cursor } }",
        &json!({}),
    );
    assert!(root.is_err());
    let extra_field = check(
        &api.schema,
        "mutation P($input: [PushMemoryInput!]!) { pushMemories(input: $input) { pushed } }",
        &json!({ "input": [{
            "gatewayMemoryId": "m", "category": "fact", "content": "c",
            "createdAt": "t", "updatedAt": "t", "embedding": [0.1],
        }] }),
    );
    assert!(extra_field.is_err());
    let array_tags = check(
        &api.schema,
        "mutation P($input: [PushMemoryInput!]!) { pushMemories(input: $input) { pushed } }",
        &json!({ "input": [{
            "gatewayMemoryId": "m", "category": "fact", "content": "c",
            "createdAt": "t", "updatedAt": "t", "tags": ["a"],
        }] }),
    );
    assert!(array_tags.is_err());
}

#[tokio::test]
async fn a_push_sends_only_the_sync_users_memories_in_the_apis_shape() {
    let (api, addr) = serve(Vec::new(), false).await;
    let db = database().await;
    let users = UserRepo::new(db.clone());
    users.find_or_create(OWNER).await.unwrap();
    users.find_or_create("someone-else").await.unwrap();
    let repo = MemoryRepo::new(db.clone());
    let mut mine = Memory::new(
        OWNER.to_string(),
        MemoryCategory::Fact,
        "Likes trains".to_string(),
    );
    mine.tags = vec!["travel".to_string()];
    repo.add(&mine).await.unwrap();
    let theirs = Memory::new(
        "someone-else".to_string(),
        MemoryCategory::Fact,
        "Private to them".to_string(),
    );
    repo.add(&theirs).await.unwrap();

    assert_eq!(client(addr).push_changes(&db).await.unwrap(), 1);

    assert_eq!(refused(&api), Vec::<String>::new());
    let requests = received(&api);
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.operation, "PushMemories");
    assert_eq!(request.authorization.as_deref(), Some("Bearer test-token"));
    let input = request.variables["input"].as_array().unwrap();
    assert_eq!(input.len(), 1, "only the sync user's memories leave");
    assert_eq!(input[0]["gatewayMemoryId"], mine.id.as_str());
    assert_eq!(input[0]["tags"], "[\"travel\"]");
    assert_eq!(input[0]["originDeviceId"], DEVICE);
    assert!(
        input[0]["updatedAt"].as_str().unwrap().ends_with('Z'),
        "{}",
        input[0]["updatedAt"]
    );

    assert!(repo.unsynced_for(OWNER).await.unwrap().is_empty());
    assert_eq!(repo.unsynced_for("someone-else").await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_pull_stores_every_page_as_the_sync_users_memories() {
    let pages = vec![
        json!({
            "memories": [remote(1, "mem_one", "Lives in Oslo", "2026-12-02T10:00:00.000Z")],
            "cursor": format!("2026-12-02T10:00:00.000Z|{}", cloud_id(1)),
            "hasMore": true,
        }),
        json!({
            "memories": [remote(2, "mem_two", "Has a cat", "2026-12-03T10:00:00.000Z")],
            "cursor": format!("2026-12-03T10:00:00.000Z|{}", cloud_id(2)),
            "hasMore": false,
        }),
    ];
    let (api, addr) = serve(pages, false).await;
    let db = database().await;
    UserRepo::new(db.clone())
        .find_or_create(OWNER)
        .await
        .unwrap();

    assert_eq!(client(addr).pull_changes(&db).await.unwrap(), 2);

    assert_eq!(refused(&api), Vec::<String>::new());
    let requests = received(&api);
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|r| r.operation == "MemoriesSince"));
    assert!(
        requests
            .iter()
            .all(|r| r.authorization.as_deref() == Some("Bearer test-token"))
    );
    assert_eq!(requests[0].variables["deviceId"], DEVICE);
    assert_eq!(
        requests[1].variables["since"],
        format!("2026-12-02T10:00:00.000Z|{}", cloud_id(1))
    );

    let repo = MemoryRepo::new(db.clone());
    let pulled = repo
        .get_without_access_update(OWNER, "mem_one")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pulled.user_id, OWNER);
    assert_eq!(pulled.tags, vec!["travel".to_string()]);
    let listed: Vec<String> = repo
        .list(OWNER, None)
        .await
        .unwrap()
        .into_iter()
        .map(|memory| memory.content)
        .collect();
    assert!(listed.contains(&"Lives in Oslo".to_string()), "{listed:?}");
    assert!(listed.contains(&"Has a cat".to_string()), "{listed:?}");
}

#[tokio::test]
async fn a_rejected_token_fails_the_pull() {
    let (_, addr) = serve(Vec::new(), true).await;
    let db = database().await;
    UserRepo::new(db.clone())
        .find_or_create(OWNER)
        .await
        .unwrap();
    let error = client(addr).pull_changes(&db).await.unwrap_err();
    assert!(error.to_string().contains("BEACON_SYNC_TOKEN"), "{error}");
}

#[tokio::test]
async fn a_pull_for_a_user_this_gateway_does_not_have_stores_nothing() {
    let page = json!({
        "memories": [remote(1, "mem_one", "Lives in Oslo", "2026-12-02T10:00:00.000Z")],
        "cursor": "2026-12-02T10:00:00.000Z",
        "hasMore": false,
    });
    let (api, addr) = serve(vec![page], false).await;
    let db = database().await;
    let error = client(addr).pull_changes(&db).await.unwrap_err();
    assert!(error.to_string().contains("BEACON_SYNC_USER_ID"), "{error}");
    assert!(received(&api).is_empty(), "nothing is asked for");
    assert!(
        UserRepo::new(db.clone())
            .find(OWNER)
            .await
            .unwrap()
            .is_none()
    );
}

/// A memory of the sync user, stored and then pushed once
async fn pushed_memory(db: &DbPool, content: &str) -> Memory {
    UserRepo::new(db.clone())
        .find_or_create(OWNER)
        .await
        .unwrap();
    let memory = Memory::new(OWNER.to_string(), MemoryCategory::Fact, content.to_string());
    MemoryRepo::new(db.clone()).add(&memory).await.unwrap();
    let (_, addr) = serve(Vec::new(), false).await;
    client(addr).push_changes(db).await.unwrap();
    memory
}

/// `memory` under the id the stand-in gave its gateway id when that was
/// pushed, as the real API sends its own memory back
fn as_pushed(mut memory: Value) -> Value {
    let gateway_id = memory["gatewayMemoryId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    memory["id"] = json!(format!("cloud-{gateway_id}"));
    memory
}

/// A page holding `memories`, the last one
fn last_page(memories: &[Value]) -> Value {
    json!({ "memories": memories, "cursor": "2026-12-10T00:00:00.000Z|end", "hasMore": false })
}

#[tokio::test]
async fn an_edit_made_elsewhere_updates_the_memory_here() {
    let db = database().await;
    let memory = pushed_memory(&db, "Lives in Oslo").await;
    let edited = remote(1, &memory.id, "Lives in Bergen", "2999-01-01T00:00:00.000Z");
    let (_, addr) = serve(vec![last_page(&[edited])], false).await;

    // The new content has a new hash; the id still finds the memory
    assert_eq!(client(addr).pull_changes(&db).await.unwrap(), 1);
    let repo = MemoryRepo::new(db.clone());
    let row = repo
        .get_without_access_update(OWNER, &memory.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.content, "Lives in Bergen");
    assert_eq!(
        repo.list(OWNER, None).await.unwrap().len(),
        1,
        "no second copy"
    );
}

#[tokio::test]
async fn a_delete_made_elsewhere_does_not_wedge_the_pull() {
    let db = database().await;
    let memory = pushed_memory(&db, "Lives in Oslo").await;
    let mut tombstone = remote(1, &memory.id, "", "2999-01-01T00:00:00.000Z");
    tombstone["contentHash"] = Value::Null;
    tombstone["deletedAt"] = json!("2999-01-01T00:00:00.000Z");
    let (_, addr) = serve(vec![last_page(&[as_pushed(tombstone)])], false).await;

    assert_eq!(client(addr).pull_changes(&db).await.unwrap(), 1);
    let repo = MemoryRepo::new(db.clone());
    let row = repo
        .get_without_access_update(OWNER, &memory.id)
        .await
        .unwrap()
        .unwrap();
    assert!(row.deleted_at.is_some());
    assert!(repo.list(OWNER, None).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_deleted_memory_goes_out_without_its_content() {
    let (api, addr) = serve(Vec::new(), false).await;
    let db = database().await;
    UserRepo::new(db.clone())
        .find_or_create(OWNER)
        .await
        .unwrap();
    let mut memory = Memory::new(
        OWNER.to_string(),
        MemoryCategory::Fact,
        "Private".to_string(),
    );
    memory.tags = vec!["secret".to_string()];
    memory.deleted_at = Some("2026-12-01 10:00:00".to_string());
    MemoryRepo::new(db.clone()).add(&memory).await.unwrap();

    client(addr).push_changes(&db).await.unwrap();
    assert_eq!(refused(&api), Vec::<String>::new());
    assert_eq!(deletes(&api), std::slice::from_ref(&memory.id));
    assert!(
        received(&api)
            .iter()
            .all(|r| !r.variables.to_string().contains("Private"))
    );
    let sent = &pushed(&api)[0];
    assert_eq!(sent["content"], "");
    assert_eq!(sent["tags"], "[]");
}

#[tokio::test]
async fn an_edit_during_a_push_is_sent_by_the_next_one() {
    let (api, addr) = serve_holding(Vec::new(), false, Some("PushMemories")).await;
    let db = database().await;
    UserRepo::new(db.clone())
        .find_or_create(OWNER)
        .await
        .unwrap();
    let memory = Memory::new(OWNER.to_string(), MemoryCategory::Fact, "First".to_string());
    MemoryRepo::new(db.clone()).add(&memory).await.unwrap();

    let push = tokio::spawn({
        let (client, db) = (client(addr), db.clone());
        async move { client.push_changes(&db).await }
    });
    api.arrived.notified().await;
    sqlx::query(
        "UPDATE memories SET content = 'Second', updated_at = '2999-01-01 00:00:00' WHERE id = $1",
    )
    .bind(memory.id.clone())
    .execute(db.pool())
    .await
    .unwrap();
    api.release.notify_one();
    push.await.unwrap().unwrap();

    let pending = MemoryRepo::new(db.clone())
        .unsynced_for(OWNER)
        .await
        .unwrap();
    assert_eq!(pending.len(), 1, "the edit still has to go out");
    assert_eq!(pending[0].content, "Second");
}

#[tokio::test]
async fn a_page_that_does_not_move_the_cursor_ends_the_pull() {
    let stuck = json!({
        "memories": [remote(1, "mem_one", "Lives in Oslo", "1970-01-01T00:00:00.000Z")],
        "cursor": "1970-01-01T00:00:00Z",
        "hasMore": true,
    });
    let (api, addr) = serve(vec![stuck.clone(), stuck], false).await;
    let db = database().await;
    UserRepo::new(db.clone())
        .find_or_create(OWNER)
        .await
        .unwrap();
    assert_eq!(client(addr).pull_changes(&db).await.unwrap(), 1);
    assert_eq!(received(&api).len(), 1);
}

/// `remote`, as the API sends a memory deleted elsewhere: no content left
fn deleted_remote(n: u8, gateway_id: &str, deleted_at: &str) -> Value {
    let mut memory = remote(n, gateway_id, "", deleted_at);
    memory["deletedAt"] = json!(deleted_at);
    memory["contentHash"] = Value::Null;
    memory["tags"] = json!("[]");
    memory
}

/// The stored row for `id`, tombstones included
async fn row(db: &DbPool, id: &str) -> Option<Memory> {
    MemoryRepo::new(db.clone())
        .get_without_access_update(OWNER, id)
        .await
        .unwrap()
}

/// The ids the stand-in was asked to delete, in order
fn deletes(api: &Api) -> Vec<String> {
    pushed(api)
        .into_iter()
        .filter(|item| !item["deletedAt"].is_null())
        .filter_map(|item| item["gatewayMemoryId"].as_str().map(str::to_string))
        .collect()
}

/// Every memory the stand-in was pushed, in order
fn pushed(api: &Api) -> Vec<Value> {
    received(api)
        .into_iter()
        .filter(|r| r.operation == "PushMemories")
        .flat_map(|r| r.variables["input"].as_array().cloned().unwrap_or_default())
        .collect()
}

#[tokio::test]
async fn a_delete_goes_out_by_id_and_a_pull_never_brings_it_back() {
    let db = database().await;
    let memory = pushed_memory(&db, "Private detail").await;
    assert!(
        MemoryRepo::new(db.clone())
            .delete(&memory.id)
            .await
            .unwrap()
    );

    // The API has not heard about the delete yet and sends its live copy
    let stale = remote(1, &memory.id, "Private detail", "2026-12-09T00:00:00.000Z");
    let (api, addr) = serve(vec![last_page(&[stale])], false).await;
    client(addr).pull_changes(&db).await.unwrap();
    let kept = row(&db, &memory.id).await.unwrap();
    assert!(kept.deleted_at.is_some(), "still deleted");
    assert_eq!(kept.content, "");

    // The next push sends the delete by id, and none of the content
    client(addr).push_changes(&db).await.unwrap();
    assert_eq!(refused(&api), Vec::<String>::new());
    assert_eq!(deletes(&api), std::slice::from_ref(&memory.id));
    assert!(
        received(&api)
            .iter()
            .all(|r| !r.variables.to_string().contains("Private detail"))
    );
    let repo = MemoryRepo::new(db.clone());
    assert!(repo.unsynced_for(OWNER).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_delete_made_elsewhere_is_applied_here() {
    let db = database().await;
    let memory = pushed_memory(&db, "Shared detail").await;
    let page = last_page(&[as_pushed(deleted_remote(
        1,
        &memory.id,
        "2999-01-01T00:00:00.000Z",
    ))]);
    let (_, addr) = serve(vec![page], false).await;
    client(addr).pull_changes(&db).await.unwrap();

    let tombstone = row(&db, &memory.id).await.unwrap();
    assert!(tombstone.deleted_at.is_some());
    assert_eq!(tombstone.content, "");
    let repo = MemoryRepo::new(db.clone());
    assert!(repo.list(OWNER, None).await.unwrap().is_empty());
    assert!(
        repo.unsynced_for(OWNER).await.unwrap().is_empty(),
        "nothing to send back"
    );
}

#[tokio::test]
async fn a_memory_learned_again_survives_the_old_delete() {
    let db = database().await;
    let old = pushed_memory(&db, "Learned again").await;
    let repo = MemoryRepo::new(db.clone());
    assert!(repo.delete(&old.id).await.unwrap());
    // The same content learned again is a new memory with a new id
    let again = Memory::new(
        OWNER.to_string(),
        MemoryCategory::Fact,
        "Learned again".to_string(),
    );
    repo.add(&again).await.unwrap();

    let page = last_page(&[deleted_remote(1, &old.id, "2999-01-01T00:00:00.000Z")]);
    let (_, addr) = serve(vec![page], false).await;
    client(addr).pull_changes(&db).await.unwrap();
    assert!(row(&db, &old.id).await.unwrap().deleted_at.is_some());
    assert!(row(&db, &again.id).await.unwrap().deleted_at.is_none());
}

#[tokio::test]
async fn a_delete_during_the_first_push_still_reaches_the_api() {
    let db = database().await;
    UserRepo::new(db.clone())
        .find_or_create(OWNER)
        .await
        .unwrap();
    let memory = Memory::new(
        OWNER.to_string(),
        MemoryCategory::Fact,
        "Brand new".to_string(),
    );
    MemoryRepo::new(db.clone()).add(&memory).await.unwrap();

    let (api, addr) = serve_holding(Vec::new(), false, Some("PushMemories")).await;
    let push = tokio::spawn({
        let (client, db) = (client(addr), db.clone());
        async move { client.push_changes(&db).await }
    });
    api.arrived.notified().await;
    // Deleted while the API is taking in its first copy
    assert!(
        MemoryRepo::new(db.clone())
            .delete(&memory.id)
            .await
            .unwrap()
    );
    api.release.notify_one();
    push.await.unwrap().unwrap();

    let tombstone = row(&db, &memory.id).await.expect("a tombstone, not gone");
    assert!(tombstone.deleted_at.is_some());
    // Not marked synced by the push that sent the live copy
    let pending = MemoryRepo::new(db.clone())
        .unsynced_for(OWNER)
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);

    client(addr).push_changes(&db).await.unwrap();
    assert_eq!(deletes(&api), std::slice::from_ref(&memory.id));
}

#[tokio::test]
async fn a_pull_racing_a_delete_never_brings_the_memory_back() {
    let db = database().await;
    let memory = pushed_memory(&db, "Racing").await;
    let stale = remote(1, &memory.id, "Racing", "2999-01-01T00:00:00.000Z");
    let (api, addr) = serve_holding(vec![last_page(&[stale])], false, Some("MemoriesSince")).await;
    let pull = tokio::spawn({
        let (client, db) = (client(addr), db.clone());
        async move { client.pull_changes(&db).await }
    });
    api.arrived.notified().await;
    assert!(
        MemoryRepo::new(db.clone())
            .delete(&memory.id)
            .await
            .unwrap()
    );
    api.release.notify_one();
    pull.await.unwrap().unwrap();

    let kept = row(&db, &memory.id).await.unwrap();
    assert!(kept.deleted_at.is_some());
    assert_eq!(kept.content, "");
}

#[tokio::test]
async fn the_next_pull_starts_where_the_last_one_stopped() {
    let db = database().await;
    UserRepo::new(db.clone())
        .find_or_create(OWNER)
        .await
        .unwrap();
    let first = json!({
        "memories": [remote(1, "mem_one", "Lives in Oslo", "2026-12-02T10:00:00.000Z")],
        "cursor": format!("2026-12-02T10:00:00.000Z|{}", cloud_id(1)),
        "hasMore": false,
    });
    let (api, addr) = serve(vec![first], false).await;
    client(addr).pull_changes(&db).await.unwrap();
    client(addr).pull_changes(&db).await.unwrap();

    let requests = received(&api);
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].variables["since"], "1970-01-01T00:00:00Z");
    assert_eq!(
        requests[1].variables["since"],
        format!("2026-12-02T10:00:00.000Z|{}", cloud_id(1))
    );
}

#[test]
fn every_document_fits_the_apis_token_limit() {
    for document in beacon_gateway::sync::DOCUMENTS {
        assert!(tokens(document) <= API_MAX_TOKENS, "{document}");
    }
    // The count matches the parser's on a document of known size
    assert_eq!(tokens("query Q($a: Int!) { x(a: $a) { ...F } }"), 22);
}

#[tokio::test]
async fn a_memory_deleted_and_learned_again_before_a_sync_stays_live_in_the_cloud() {
    let db = database().await;
    UserRepo::new(db.clone())
        .find_or_create(OWNER)
        .await
        .unwrap();
    let repo = MemoryRepo::new(db.clone());
    let (api, addr) = serve(Vec::new(), false).await;
    let first = Memory::new(
        OWNER.to_string(),
        MemoryCategory::Fact,
        "Lives in Oslo".to_string(),
    );
    repo.add(&first).await.unwrap();
    client(addr).push_changes(&db).await.unwrap();

    // Deleted, then learned again under a new id, before the next sync
    assert!(repo.delete(&first.id).await.unwrap());
    let again = Memory::new(
        OWNER.to_string(),
        MemoryCategory::Fact,
        "Lives in Oslo".to_string(),
    );
    repo.add(&again).await.unwrap();
    client(addr).push_changes(&db).await.unwrap();

    let (gone, live) = {
        let cloud = api.cloud.lock().unwrap();
        (cloud.row(&first.id), cloud.row(&again.id))
    };
    assert!(gone.unwrap().deleted);
    let live = live.expect("the relearned memory reached the cloud");
    assert!(!live.deleted);
    assert_eq!(live.content, "Lives in Oslo");
    assert_eq!(refused(&api), Vec::<String>::new());
}

#[tokio::test]
async fn a_large_push_goes_out_in_batches_the_api_takes() {
    let db = database().await;
    UserRepo::new(db.clone())
        .find_or_create(OWNER)
        .await
        .unwrap();
    let repo = MemoryRepo::new(db.clone());
    for n in 0..450 {
        let memory = Memory::new(OWNER.to_string(), MemoryCategory::Fact, format!("Fact {n}"));
        repo.add(&memory).await.unwrap();
    }
    let (api, addr) = serve(Vec::new(), false).await;
    assert_eq!(client(addr).push_changes(&db).await.unwrap(), 450);

    let sizes: Vec<usize> = received(&api)
        .iter()
        .map(|r| r.variables["input"].as_array().map_or(0, Vec::len))
        .collect();
    assert_eq!(sizes, [200, 200, 50]);
    assert_eq!(refused(&api), Vec::<String>::new());
    assert!(repo.unsynced_for(OWNER).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_push_still_pulls() {
    let db = database().await;
    UserRepo::new(db.clone())
        .find_or_create(OWNER)
        .await
        .unwrap();
    let memory = Memory::new(
        OWNER.to_string(),
        MemoryCategory::Fact,
        "Not sent".to_string(),
    );
    MemoryRepo::new(db.clone()).add(&memory).await.unwrap();
    let page = last_page(&[remote(
        1,
        "mem_elsewhere",
        "From elsewhere",
        "2026-12-02T10:00:00.000Z",
    )]);
    let (api, addr) = serve_with(vec![page], false, None, true).await;

    assert!(
        client(addr).full_sync(&db).await.is_err(),
        "the push failure is reported"
    );
    assert!(
        received(&api)
            .iter()
            .any(|r| r.operation == "MemoriesSince")
    );
    let repo = MemoryRepo::new(db.clone());
    assert!(
        repo.get_without_access_update(OWNER, "mem_elsewhere")
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        repo.unsynced_for(OWNER).await.unwrap().len(),
        1,
        "sent next time"
    );
}

#[tokio::test]
async fn a_deleted_accounts_memories_are_deleted_in_the_cloud() {
    let db = database().await;
    let memory = pushed_memory(&db, "About to go").await;
    let (api, addr) = serve(Vec::new(), false).await;
    api.cloud.lock().unwrap().push(&json!({
        "gatewayMemoryId": memory.id,
        "content": "About to go",
        "deletedAt": null,
    }));

    UserRepo::new(db.clone()).delete(OWNER).await.unwrap();
    client(addr).push_changes(&db).await.unwrap();

    assert!(api.cloud.lock().unwrap().row(&memory.id).unwrap().deleted);
    assert!(
        !pushed(&api)
            .iter()
            .any(|item| item.to_string().contains("About to go"))
    );
    let repo = MemoryRepo::new(db.clone());
    assert!(
        repo.account_deletes(OWNER).await.unwrap().is_empty(),
        "sent once"
    );
}

#[tokio::test]
async fn a_deleted_accounts_memories_are_not_pulled_back_before_their_deletes_go_out() {
    let db = database().await;
    let memory = pushed_memory(&db, "Account gone").await;
    let users = UserRepo::new(db.clone());
    users.delete(OWNER).await.unwrap();
    // The same user signs up again before the deletes went out
    users.find_or_create(OWNER).await.unwrap();

    let live = remote(1, &memory.id, "Account gone", "2999-01-01T00:00:00.000Z");
    let (api, addr) = serve_with(
        vec![last_page(std::slice::from_ref(&live))],
        false,
        None,
        true,
    )
    .await;
    assert!(
        client(addr).full_sync(&db).await.is_err(),
        "the push failed"
    );
    assert!(
        !received(&api)
            .iter()
            .any(|r| r.operation == "MemoriesSince"),
        "no pull while the deletes wait"
    );
    assert!(row(&db, &memory.id).await.is_none());

    // A pull for another user skips the deleted account's ids too
    users.find_or_create("someone-else").await.unwrap();
    let (_, addr) = serve(vec![last_page(&[live])], false).await;
    SyncClient::new(&format!("http://{addr}/"), DEVICE, "someone-else")
        .with_auth_token(TOKEN.to_string())
        .pull_changes(&db)
        .await
        .unwrap();
    assert!(
        MemoryRepo::new(db.clone())
            .get_any_without_access_update(&memory.id)
            .await
            .unwrap()
            .is_none()
    );
}

/// The sync user, with one memory of `content` learned here
async fn learned_here(db: &DbPool, content: &str) -> Memory {
    UserRepo::new(db.clone())
        .find_or_create(OWNER)
        .await
        .unwrap();
    let memory = Memory::new(OWNER.to_string(), MemoryCategory::Fact, content.to_string());
    MemoryRepo::new(db.clone()).add(&memory).await.unwrap();
    memory
}

#[tokio::test]
async fn a_chat_cleared_on_another_device_leaves_the_copy_learned_here() {
    // Both devices learned the same fact, each under its own id
    let db = database().await;
    let mine = learned_here(&db, "Shared fact").await;
    let theirs = as_pushed(remote(
        1,
        "mem_other_device",
        "Shared fact",
        "2026-12-02T10:00:00.000Z",
    ));
    let (api, addr) = serve(vec![last_page(&[theirs])], false).await;
    client(addr).full_sync(&db).await.unwrap();
    let repo = MemoryRepo::new(db.clone());
    assert!(
        row(&db, "mem_other_device").await.is_some(),
        "kept as its own memory"
    );
    assert_eq!(repo.list(OWNER, None).await.unwrap().len(), 1, "shown once");
    assert!(!api.cloud.lock().unwrap().row(&mine.id).unwrap().deleted);

    // The other device clears the chat it learned it in: only its memory goes
    let page = last_page(&[deleted_remote(
        1,
        "mem_other_device",
        "2999-01-01T00:00:00.000Z",
    )]);
    let (_, addr) = serve(vec![page], false).await;
    client(addr).pull_changes(&db).await.unwrap();
    assert!(
        row(&db, "mem_other_device")
            .await
            .unwrap()
            .deleted_at
            .is_some()
    );
    let kept = row(&db, &mine.id).await.unwrap();
    assert!(kept.deleted_at.is_none());
    assert_eq!(kept.content, "Shared fact");
    assert_eq!(repo.list(OWNER, None).await.unwrap().len(), 1);
}

#[tokio::test]
async fn deleting_a_memory_here_deletes_every_devices_copy_in_the_cloud() {
    let db = database().await;
    let mine = learned_here(&db, "Forget this").await;
    let theirs = as_pushed(remote(
        1,
        "mem_other_device",
        "Forget this",
        "2026-12-02T10:00:00.000Z",
    ));
    let (api, addr) = serve(vec![last_page(&[theirs])], false).await;
    api.cloud.lock().unwrap().push(&json!({
        "gatewayMemoryId": "mem_other_device",
        "content": "Forget this",
        "deletedAt": null,
    }));
    client(addr).full_sync(&db).await.unwrap();

    // The user deletes it here: both copies go, each by its own id
    assert!(MemoryRepo::new(db.clone()).delete(&mine.id).await.unwrap());
    client(addr).push_changes(&db).await.unwrap();
    let mut sent = deletes(&api);
    sent.sort();
    let mut both = vec![mine.id.clone(), "mem_other_device".to_string()];
    both.sort();
    assert_eq!(sent, both);
    let cloud = api.cloud.lock().unwrap();
    assert!(cloud.row(&mine.id).unwrap().deleted);
    assert!(cloud.row("mem_other_device").unwrap().deleted);
    drop(cloud);
    for sent in pushed(&api).iter().filter(|m| !m["deletedAt"].is_null()) {
        assert_eq!(sent["content"], "");
        assert!(sent.get("contentHash").is_none());
    }
}

#[tokio::test]
async fn an_edit_elsewhere_racing_a_delete_here_leaves_the_memory_deleted() {
    let db = database().await;
    let memory = pushed_memory(&db, "Before the edit").await;
    assert!(
        MemoryRepo::new(db.clone())
            .delete(&memory.id)
            .await
            .unwrap()
    );

    // The edit made elsewhere is newer than anything here, and arrives
    // before this gateway's delete went out
    let mut edited = as_pushed(remote(
        1,
        &memory.id,
        "After the edit",
        "2999-01-01T00:00:00.000Z",
    ));
    edited["contentHash"] = json!(Memory::compute_content_hash("After the edit"));
    let (api, addr) = serve(vec![last_page(&[edited])], false).await;
    api.cloud.lock().unwrap().push(&json!({
        "gatewayMemoryId": memory.id,
        "content": "After the edit",
        "deletedAt": null,
    }));
    client(addr).pull_changes(&db).await.unwrap();
    let here = row(&db, &memory.id).await.unwrap();
    assert!(here.deleted_at.is_some());
    assert_eq!(here.content, "");

    // The delete still goes out, and wins in the cloud
    client(addr).push_changes(&db).await.unwrap();
    assert_eq!(deletes(&api), std::slice::from_ref(&memory.id));
    assert!(api.cloud.lock().unwrap().row(&memory.id).unwrap().deleted);
}
