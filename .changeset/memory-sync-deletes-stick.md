---
"beacon-gateway": patch
---

With memory sync on, deleting a chat, clearing all chats or pruning old sessions now sends the deletion of their memories to the sync server, and later syncs no longer bring those memories back. Each sync also sends and pulls only what changed since the last one.
