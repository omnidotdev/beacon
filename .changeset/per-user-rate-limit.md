---
"beacon-gateway": patch
---

Rate limit each caller on its own, so one busy user no longer locks everyone out. A signed-in user is limited by their user id and anyone else by client IP, to 60 requests per minute with bursts of 20, under a gateway-wide ceiling of 1200 per minute (`BEACON_RATE_LIMIT_PER_MINUTE`, `BEACON_RATE_LIMIT_BURST`, `BEACON_RATE_LIMIT_GLOBAL_PER_MINUTE`). A limited request gets HTTP 429 with a `Retry-After` header and "Too many requests. Please wait a moment and try again." Health probes are no longer limited.
