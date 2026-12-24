---
"beacon-gateway": patch
---

A blank environment variable for a key, token or secret no longer hides the value set in `config.toml`, and the gateway warns at boot when a Twilio, Feishu or Line webhook server listens where its service cannot reach it. The Tailscale Funnel password no longer shows in debug output.
