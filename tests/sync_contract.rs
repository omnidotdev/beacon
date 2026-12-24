//! The memory sync client against a stand-in for the Beacon cloud API
//!
//! The stand-in checks every request against a snapshot of beacon-api's real
//! schema (`fixtures/beacon_api_schema.graphql`): the document must validate
//! and its variables must coerce to the declared input types, as the real
//! server would require. It then answers with responses in the schema's
//! shape, so the client is tested end to end against the contract

use std::collections::VecDeque;
use std::net::SocketAddr;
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
    /// Hold the answer to this operation until the test releases it
    hold: Option<&'static str>,
    /// Told when the held operation arrives
    arrived: Notify,
    /// Lets the held operation answer
    release: Notify,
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
    if api.hold == Some(operation.as_str()) {
        api.arrived.notify_one();
        api.release.notified().await;
    }

    let data = match operation.as_str() {
        "PushMemories" => {
            let pushed = variables["input"].as_array().map_or(0, Vec::len);
            json!({ "pushMemories": { "pushed": pushed, "updated": 0, "duplicates": 0 } })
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
    let schema = Schema::parse_and_validate(SCHEMA, "beacon_api_schema.graphql")
        .expect("the schema snapshot is valid");
    let api = Arc::new(Api {
        schema,
        received: Mutex::default(),
        refused: Mutex::default(),
        pages: Mutex::new(pages.into()),
        signed_out,
        hold,
        arrived: Notify::new(),
        release: Notify::new(),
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
            "createdAt": "t", "updatedAt": "t", "contentHash": "h",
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
        .get_without_access_update("mem_one")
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
        .get_without_access_update(&memory.id)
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
    tombstone["contentHash"] = json!("deleted:0b6f2b8e-2f43-4f7e-9d43-000000000001");
    tombstone["deletedAt"] = json!("2999-01-01T00:00:00.000Z");
    let (_, addr) = serve(vec![last_page(&[tombstone])], false).await;

    assert_eq!(client(addr).pull_changes(&db).await.unwrap(), 1);
    let repo = MemoryRepo::new(db.clone());
    let row = repo
        .get_without_access_update(&memory.id)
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
    let input = &received(&api)[0].variables["input"][0];
    assert_eq!(input["content"], "");
    assert_eq!(input["tags"], "[]");
    assert_eq!(input["deletedAt"], "2026-12-01T10:00:00.000Z");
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
