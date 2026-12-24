---
"beacon-gateway": patch
---

Memory sync now sends requests the cloud API accepts and signs them with `BEACON_SYNC_TOKEN`, and syncs only one user's memories: the token's user, or the one named in `BEACON_SYNC_USER_ID`. Pulled memories now belong to that user instead of to no one.
