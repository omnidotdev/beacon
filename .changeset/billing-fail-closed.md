---
"beacon-gateway": patch
---

Refuse requests when billing cannot be checked instead of letting them through. When Aether or the personal workspace lookup is unreachable, requests get HTTP 503 ("Beacon is temporarily unavailable. Please try again in a moment.") and a new chat socket gets the `ai_unavailable` error. `BILLING_FAIL_MODE=open` is no longer supported and is ignored with a warning at boot.
