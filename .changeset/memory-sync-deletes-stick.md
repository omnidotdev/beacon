---
"beacon-gateway": minor
---

Memory sync now works with the updated Beacon cloud API, signing requests with `BEACON_SYNC_TOKEN` and syncing one user's memories (the token's user, or the one named in `BEACON_SYNC_USER_ID`). Deleting a memory, a chat or an account now deletes its synced copies on every device, and later syncs never bring them back.
