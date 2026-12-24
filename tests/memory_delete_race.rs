//! A memory written while its chat is being deleted never outlives the chat
//! on Postgres, where an insert and a delete can run at once. The insert
//! takes a key share lock on its session and every delete locks its sessions
//! first, so whichever comes second waits for the first and then sees what
//! it did. Runs when `BEACON_TEST_DATABASE_URL` names a Postgres database
//! (CI provides one); `SQLite` runs one writer at a time, so there it skips

use std::time::Duration;

use beacon_gateway::DbPool;
use beacon_gateway::db::{
    self, Backend, Memory, MemoryCategory, MemoryRepo, MessageRole, SessionRepo, TurnMemories,
    UserRepo,
};

/// How long a blocked task is given to show it is not waiting after all
const SETTLE: Duration = Duration::from_millis(300);

/// A Postgres test database with one user and one web chat, or `None` on
/// `SQLite`
async fn postgres_chat() -> Option<(DbPool, String)> {
    let db = db::init_memory().await.unwrap();
    if db.backend() != Backend::Postgres {
        eprintln!("skipped: needs a Postgres test database");
        return None;
    }
    sqlx::query("INSERT INTO users (id) VALUES ('test-user')")
        .execute(db.pool())
        .await
        .unwrap();
    let chat = SessionRepo::new(db.clone())
        .find_or_create("test-user", "web", "conv-1", "orin")
        .await
        .unwrap();
    Some((db, chat.id))
}

fn memory_from(session_id: &str) -> Memory {
    Memory::new(
        "test-user".to_string(),
        MemoryCategory::Fact,
        "likes tea".to_string(),
    )
    .with_source(session_id.to_string(), "web".to_string())
}

async fn memory_count(db: &DbPool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM memories")
        .fetch_one(db.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn an_insert_during_a_delete_waits_and_then_stores_nothing() {
    let Some((db, session_id)) = postgres_chat().await else {
        return;
    };

    // A delete in progress: it holds the session the way deletes lock them
    let mut delete = db.pool().begin().await.unwrap();
    sqlx::query("SELECT id FROM sessions WHERE id = $1 FOR UPDATE")
        .bind(session_id.clone())
        .fetch_all(&mut *delete)
        .await
        .unwrap();

    let memories = MemoryRepo::new(db.clone());
    let memory = memory_from(&session_id);
    let insert = tokio::spawn(async move { memories.add(&memory).await.unwrap() });
    tokio::time::sleep(SETTLE).await;
    assert!(
        !insert.is_finished(),
        "the insert did not wait for the delete"
    );

    sqlx::query("DELETE FROM sessions WHERE id = $1")
        .bind(session_id)
        .execute(&mut *delete)
        .await
        .unwrap();
    delete.commit().await.unwrap();

    assert!(!insert.await.unwrap(), "stored a memory for a deleted chat");
    assert_eq!(memory_count(&db).await, 0);
}

#[tokio::test]
async fn a_turn_kept_during_a_delete_waits_and_then_keeps_nothing() {
    let Some((db, session_id)) = postgres_chat().await else {
        return;
    };
    let sessions = SessionRepo::new(db.clone());
    sessions
        .add_message(&session_id, MessageRole::User, "hello")
        .await
        .unwrap();

    // Hold the chat's message, so the real delete stops once it has locked
    // the chat and reaches its messages
    let mut blocker = db.pool().begin().await.unwrap();
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM messages WHERE session_id = $1 FOR UPDATE")
        .bind(session_id.clone())
        .fetch_all(&mut *blocker)
        .await
        .unwrap();
    let deleting = sessions.clone();
    let delete = tokio::spawn(async move {
        deleting
            .delete_web_conversations("test-user", Some("conv-1"))
            .await
            .unwrap()
    });
    // The delete holds the chat now, and waits on its message
    let delete_pid = blocked_by(&db, blocker_pid).await;
    assert!(
        !delete.is_finished(),
        "the delete did not reach the messages"
    );

    let keeping = sessions.clone();
    let chat = session_id.clone();
    let keep = tokio::spawn(async move {
        keeping
            .add_turn(&chat, "Hi", "Hello", TurnMemories::default())
            .await
            .unwrap()
    });
    blocked_by(&db, delete_pid).await;
    assert!(!keep.is_finished(), "the turn did not wait for the delete");

    blocker.commit().await.unwrap();

    assert_eq!(delete.await.unwrap(), 1);
    assert!(!keep.await.unwrap(), "kept a turn for a deleted chat");
    let messages: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(messages, 0);
}

/// Wait until a backend is blocked on a lock `pid` holds, and return its
/// pid. Polled, so a test goes on once the wait has begun, never on a guess
async fn blocked_by(db: &DbPool, pid: i32) -> i32 {
    for _ in 0..400 {
        let blocked: Option<i32> = sqlx::query_scalar(
            "SELECT pid FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)) LIMIT 1",
        )
        .bind(pid)
        .fetch_optional(db.pool())
        .await
        .unwrap();
        if let Some(blocked) = blocked {
            return blocked;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("nothing waited on backend {pid}");
}

/// An insert in progress on `session_id`: it holds the session the way
/// inserts lock it and has written its memory, not yet committed
async fn insert_in_progress(
    db: &DbPool,
    session_id: &str,
) -> sqlx::Transaction<'static, sqlx::Any> {
    let mut insert = db.pool().begin().await.unwrap();
    sqlx::query("SELECT id FROM sessions WHERE id = $1 FOR KEY SHARE")
        .bind(session_id.to_string())
        .fetch_all(&mut *insert)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO memories (id, user_id, category, content, source_session_id, source_channel) \
         VALUES ('m1', 'test-user', 'fact', 'likes tea', $1, 'web')",
    )
    .bind(session_id.to_string())
    .execute(&mut *insert)
    .await
    .unwrap();
    insert
}

#[tokio::test]
async fn pruning_during_an_insert_waits_and_then_deletes_the_memory() {
    let Some((db, session_id)) = postgres_chat().await else {
        return;
    };
    sqlx::query("UPDATE sessions SET updated_at = '2000-01-01T00:00:00+00:00' WHERE id = $1")
        .bind(session_id.clone())
        .execute(db.pool())
        .await
        .unwrap();

    // Pruning has no sweep after it, so only its lock on the sessions keeps
    // the memory from outliving them
    let insert = insert_in_progress(&db, &session_id).await;
    let sessions = SessionRepo::new(db.clone());
    let prune = tokio::spawn(async move { sessions.prune_older_than(30).await.unwrap() });
    tokio::time::sleep(SETTLE).await;
    assert!(!prune.is_finished(), "pruning did not wait for the insert");

    insert.commit().await.unwrap();

    let pruned = prune.await.unwrap();
    assert_eq!((pruned.sessions, pruned.memories), (1, 1));
    assert_eq!(memory_count(&db).await, 0, "a memory outlived its session");
}

#[tokio::test]
async fn deleting_a_chat_during_an_insert_deletes_the_memory() {
    let Some((db, session_id)) = postgres_chat().await else {
        return;
    };

    let insert = insert_in_progress(&db, &session_id).await;
    let sessions = SessionRepo::new(db.clone());
    let delete = tokio::spawn(async move {
        sessions
            .delete_web_conversations("test-user", Some("conv-1"))
            .await
            .unwrap()
    });
    tokio::time::sleep(SETTLE).await;
    assert!(
        !delete.is_finished(),
        "the delete did not wait for the insert"
    );

    insert.commit().await.unwrap();

    assert_eq!(delete.await.unwrap(), 1);
    assert_eq!(memory_count(&db).await, 0, "a memory outlived its chat");
}

#[tokio::test]
async fn clearing_all_chats_during_an_insert_deletes_the_memory() {
    let Some((db, session_id)) = postgres_chat().await else {
        return;
    };

    let insert = insert_in_progress(&db, &session_id).await;
    let sessions = SessionRepo::new(db.clone());
    let clear = tokio::spawn(async move {
        sessions
            .delete_web_conversations("test-user", None)
            .await
            .unwrap()
    });
    tokio::time::sleep(SETTLE).await;
    assert!(!clear.is_finished(), "clearing did not wait for the insert");

    insert.commit().await.unwrap();

    assert_eq!(clear.await.unwrap(), 1);
    assert_eq!(memory_count(&db).await, 0, "a memory outlived clear all");
}

#[tokio::test]
async fn a_chat_started_while_clearing_waits_is_left_whole() {
    let Some((db, session_id)) = postgres_chat().await else {
        return;
    };

    // A chat started while clear all waits for a lock: its session and first
    // message commit together, after clear all chose what to delete
    let mut insert = insert_in_progress(&db, &session_id).await;
    let sessions = SessionRepo::new(db.clone());
    let clear = tokio::spawn(async move {
        sessions
            .delete_web_conversations("test-user", None)
            .await
            .unwrap()
    });
    tokio::time::sleep(SETTLE).await;
    assert!(!clear.is_finished(), "clearing did not wait for the insert");

    sqlx::query(
        "INSERT INTO sessions (id, user_id, channel, channel_id, persona_id, agent_id, created_at, updated_at) \
         VALUES ('new-chat', 'test-user', 'web', 'conv-2', 'orin', 'default', '2026-12-23T00:00:00Z', '2026-12-23T00:00:00Z')",
    )
    .execute(&mut *insert)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO messages (id, session_id, role, content, created_at) \
         VALUES ('new-message', 'new-chat', 'user', 'hello', '2026-12-23T00:00:00Z')",
    )
    .execute(&mut *insert)
    .await
    .unwrap();
    insert.commit().await.unwrap();

    // Clear all deletes the chats it locked, and none it never saw
    assert_eq!(clear.await.unwrap(), 1);
    let left: Vec<String> = sqlx::query_scalar("SELECT id FROM sessions")
        .fetch_all(db.pool())
        .await
        .unwrap();
    assert_eq!(left, ["new-chat"], "clear all took a chat it never locked");
    let messages: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(messages, 1, "the new chat lost its message");
}

#[tokio::test]
async fn deleting_the_account_during_an_insert_deletes_the_memory() {
    let Some((db, session_id)) = postgres_chat().await else {
        return;
    };

    let insert = insert_in_progress(&db, &session_id).await;
    let users = UserRepo::new(db.clone());
    let delete = tokio::spawn(async move { users.delete("test-user").await });
    tokio::time::sleep(SETTLE).await;
    assert!(
        !delete.is_finished(),
        "account deletion did not wait for the insert"
    );

    insert.commit().await.unwrap();

    delete.await.unwrap().expect("account deletion failed");
    assert_eq!(memory_count(&db).await, 0, "a memory outlived the account");
    assert!(UserRepo::new(db).find("test-user").await.unwrap().is_none());
}
