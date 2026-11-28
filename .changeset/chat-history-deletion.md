---
"beacon-gateway": minor
---

Delete a person's server-side chat history with their conversations and their account. `DELETE /api/conversations/{id}` deletes one web conversation's messages, the memories extracted from it, and its usage records, and `DELETE /api/conversations` deletes all of a signed-in user's web conversations (the app's Clear all chats); a cloud gateway takes only the signed-in user's token for these, never the operator key. `POST /api/webhooks/idp` takes Gatekeeper's `user.deleted` from Vortex, signed with `IDP_WEBHOOK_SECRET`, and deletes everything kept for the account (messages, sessions, usage records, memories, learned context, installed skills, the cached billing workspace); unsigned or unconfigured deliveries are refused. The chat socket now takes the access token in its first frame (`{"type":"auth","token":...}`) instead of the URL; a token in the URL is still accepted for clients that have not reloaded, and will be removed

A web chat's session is now found only for the user it belongs to. Before, a session was looked up by its conversation id alone, so a signed-in user who connected with someone else's conversation id was handed that conversation's history
