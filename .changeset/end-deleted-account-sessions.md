---
"beacon-gateway": patch
---

Deleting an Omni account now closes its open Beacon chats right away and stops its scheduled check-ins, and a chat connection now ends when its sign-in expires, reconnecting with a fresh one. Creating a deleted account through the admin API now answers 410 Gone instead of a server error.
