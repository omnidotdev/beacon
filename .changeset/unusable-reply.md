---
"beacon-gateway": patch
---

A chat reply that comes back blank, as a stray mark, or broken off is asked for once more instead of being delivered empty. If it still has nothing in it, the turn fails with the `answer_failed` error ("Beacon couldn't finish that reply. Please try again.") and nothing is kept in the history, so it can be retried. A blank refusal says Beacon can't help with that request, and a reply cut off at the length limit says so. Telegram, Discord, Teams, Google Chat, check-ins, and voice send the same message instead of an empty reply. Failed turns and WebSocket errors no longer show internal error details.
