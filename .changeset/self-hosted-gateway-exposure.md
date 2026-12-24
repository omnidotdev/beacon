---
"beacon-gateway": patch
---

A self-hosted gateway with no API key and no sign-in check now listens on this machine only and answers browser requests only from the Beacon app and localhost; to reach it from a phone or another machine, set `BEACON_API_KEY` or `BEACON_API_HOST`. Skill snapshot export and import, local and dependency installs need the API key, exported snapshots hide secret values, and installing or removing marketplace personas needs the key when one is set.
