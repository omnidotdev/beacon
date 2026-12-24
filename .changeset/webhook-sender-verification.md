---
"beacon-gateway": patch
---

Teams, Google Chat and Telegram webhooks now refuse deliveries their service did not sign: Teams needs a Bot Framework token for `TEAMS_CLIENT_ID` and only replies to Bot Framework hosts, Google Chat needs Google's token for the new `GOOGLE_CHAT_AUDIENCE`, and Telegram always checks its secret, made at boot when `TELEGRAM_WEBHOOK_SECRET` is not set. A same-origin page must also use the port its scheme implies, and `BEACON_ALLOWED_HOSTS` takes URLs and warns about entries with no host.
