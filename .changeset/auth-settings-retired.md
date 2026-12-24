---
"beacon-gateway": patch
---

The gateway no longer reads the `[auth]` config section or the `BEACON_AUTH_*` variables, which never protected it, and logs a warning at startup when any of them is still set. Use `BEACON_API_KEY` or the listening address to control access.
