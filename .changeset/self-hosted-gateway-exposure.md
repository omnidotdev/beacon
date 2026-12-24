---
"beacon-gateway": patch
---

A self-hosted gateway with no API key now listens on this machine only, answers only its own local host names (add a tunnel's or proxy's name with `BEACON_ALLOWED_HOSTS`; the host of `BEACON_PUBLIC_URL` is always answered), refuses changes from web pages on other sites, and lets only the Beacon app and localhost open its sockets; to reach it from a phone or another machine on a trusted network, set `BEACON_API_HOST=0.0.0.0`. A gateway with `BEACON_API_KEY` set needs the key on every route except health checks, webhooks and the web UI's files, exported skill snapshots hide secret values, and a gateway holds at most 32 nodes, 8 from one address.
