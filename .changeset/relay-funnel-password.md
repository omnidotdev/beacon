---
"beacon-gateway": patch
---

A Tailscale Funnel relay with `BEACON_RELAY_PASSWORD` set now refuses to start, because a Funnel cannot require a password and would be open to anyone. The providers list now counts LLM keys set in `config.toml` and ignores blank env vars, and the webhook loopback warning no longer appears when `BEACON_API_HOST` is set on purpose.
