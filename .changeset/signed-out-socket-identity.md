---
"beacon-gateway": patch
---

On self-hosted gateways, deleting chats and managing memories now only ever reach your own: they need a valid sign-in where the gateway checks tokens, and a chat opened without signing in can no longer act as another user. On gateways that check tokens, chats opened without signing in start fresh, since their earlier history stays under the old ids.
