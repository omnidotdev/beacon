---
"beacon-gateway": patch
---

A self-hosted gateway with no API key now listens on this machine only, and its API and sockets answer browsers only from the Beacon app and localhost; to reach it from a phone or another machine on a trusted network, set `BEACON_API_HOST=0.0.0.0`. Skill snapshot export and import, local and dependency installs need the API key, exported snapshots hide secret values, installing or removing marketplace personas needs the key when one is set, and a gateway holds at most 32 nodes, 8 from one address.
