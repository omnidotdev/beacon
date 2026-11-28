---
"beacon-gateway": patch
---

The chat socket no longer accepts an access token in its URL; clients send it in their first frame (`{"type":"auth","token":...}`)
