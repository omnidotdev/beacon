---
"beacon-gateway": patch
---

With memory sync on, deleting a chat, clearing all chats or pruning old sessions now deletes their memories on the sync server too, and later syncs no longer bring them back. A deleted memory's content is removed right away, a delete made on another device reaches this one even when both learned the same memory, and each sync sends and pulls only what changed since the last one.
