---
"beacon-gateway": minor
---

Memory sync now works with the updated Beacon cloud API, signing requests with `BEACON_SYNC_TOKEN` and syncing one user's memories (the token's user, or the one named in `BEACON_SYNC_USER_ID`). Deleting a memory deletes it, and every copy of it this device has, on all your devices. A copy that another device learned and this device has not pulled yet is not deleted. Clearing a chat or deleting an account removes the memories they hold on every device, and later syncs never bring them back.
