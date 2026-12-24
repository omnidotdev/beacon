---
"beacon-gateway": patch
---

On self-hosted gateways, deleting chats and managing memories now only ever reach your own: they need a valid sign-in where the gateway checks tokens, and a chat opened without signing in can no longer act as a signed-in user. Admin, knowledge pack and usage routes now need the gateway's API key in every mode and are refused when none is set.

Chats opened without signing in start fresh where the gateway checks tokens, and on gateways that check no tokens wherever the chat's id has the shape of a signed-in user's, since their earlier history and memories stay under the old ids.
