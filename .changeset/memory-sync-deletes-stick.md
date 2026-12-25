---
"beacon-gateway": minor
---

Memory sync now works with the updated Beacon cloud API, signing requests with `BEACON_SYNC_TOKEN` and syncing one user's memories (the token's user, or the one named in `BEACON_SYNC_USER_ID`). Deleting a memory removes every copy your devices learned, clearing a chat or deleting an account removes the memories they hold on every device, and later syncs never bring them back.
