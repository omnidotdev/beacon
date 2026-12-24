---
"beacon-gateway": patch
---

The providers list now shows a provider as configured only when the gateway has a key for it, including a key set only in `config.toml`. A blank `IRC_SERVER` or `IRC_NICKNAME` no longer hides the value in `config.toml`. The webhook loopback warning no longer appears when `BEACON_API_HOST` or `server.host` is set.
