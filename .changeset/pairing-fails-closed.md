---
"beacon-gateway": patch
---

The Telegram pairing check now fails closed: a message from a sender who has not paired is never handled, even when a pairing code cannot be issued.
