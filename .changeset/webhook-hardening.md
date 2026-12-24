---
"beacon-gateway": patch
---

Twilio SMS and Feishu callbacks are now refused unless their service signed them: Twilio needs the new `TWILIO_WEBHOOK_URL` to check its signature, and Feishu checks the verification token, plus the signature when `FEISHU_ENCRYPT_KEY` is set. The Twilio, Feishu and Line webhook servers now listen on the same host as the API, Teams and Google Chat token checks are stricter, the new `GOOGLE_CHAT_PROJECT_NUMBER` lets a Workspace add-on's account sign, and debug output no longer shows keys or secrets.
