---
"beacon-gateway": patch
---

A scheduled agent run (`agent_run` on `POST /api/webhooks/vortex`) now takes at most 10 tool rounds whatever the schedule asks for, and its result goes to a chat socket (`ws_push`) only when the socket is the run's own user's; any other is refused before the run starts. The free plan's 5-conversation cap now binds (and fails closed like other billing checks): a new web conversation past the plan's `max_conversations` is refused with `conversations_limit` when its socket opens, while reopening an existing conversation always works and deleting one frees its place. Before, the cap was checked against a meter nothing counted, so it never refused

Scheduling tools now act only for the signed-in caller: a schedule carries the caller's own user and chat whatever the model asks for, and listing, reading, or cancelling schedules sees only the caller's. On a hosted gateway they are refused without an authenticated caller, and the in-process scheduler (which keeps no owner) is not offered there
