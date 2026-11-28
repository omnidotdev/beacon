---
"beacon-gateway": patch
---

`POST /api/webhooks/vortex` (scheduled reminders, check-ins, and agent runs, each run as the user it names) now takes only calls signed by Vortex: `x-vortex-signature`, a hex HMAC-SHA256 of the raw body under `VORTEX_WEBHOOK_SECRET`. Unsigned or badly signed calls get 401, and with no secret set every call is refused (the gateway warns at boot). Before, anyone could call it
