//! Storing a memory on a self-hosted gateway's `SQLite` file waits for a
//! concurrent writer instead of failing with "database is locked". A file
//! database has several connections, unlike the single-connection in-memory
//! one the other tests use, so only a file shows this

use std::path::PathBuf;
use std::time::Duration;

use beacon_gateway::db::{self, Backend, Memory, MemoryCategory, MemoryRepo, SessionRepo};

/// A scratch database file, removed with its journal files on drop
struct ScratchFile(PathBuf);

impl Drop for ScratchFile {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}

#[tokio::test]
async fn a_memory_waits_for_a_concurrent_writer() {
    let file = ScratchFile(
        std::env::temp_dir().join(format!("beacon-writers-{}.db", uuid::Uuid::new_v4())),
    );
    let db = db::init(&file.0).await.unwrap();
    assert_eq!(db.backend(), Backend::Sqlite);
    sqlx::query("INSERT INTO users (id) VALUES ('test-user')")
        .execute(db.pool())
        .await
        .unwrap();
    let chat = SessionRepo::new(db.clone())
        .find_or_create("test-user", "web", "conv-1", "orin")
        .await
        .unwrap();

    // Another connection is mid-write (a turn storing its message)
    let mut writer = db.pool().begin().await.unwrap();
    sqlx::query("UPDATE sessions SET updated_at = $1 WHERE id = $2")
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(chat.id.clone())
        .execute(&mut *writer)
        .await
        .unwrap();

    let memories = MemoryRepo::new(db.clone());
    let memory = Memory::new(
        "test-user".to_string(),
        MemoryCategory::Fact,
        "likes tea".to_string(),
    )
    .with_source(chat.id.clone(), "web".to_string());
    let store = tokio::spawn(async move { memories.add(&memory).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    writer.commit().await.unwrap();

    assert!(store.await.unwrap().unwrap(), "the memory was not stored");
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM memories")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(stored, 1);
}
