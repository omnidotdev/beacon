---
"beacon-gateway": patch
---

Twilio SMS and Feishu callbacks are now refused unless their service signed them: Twilio needs the new `TWILIO_WEBHOOK_URL` to check its signature, and Feishu checks the verification token, plus the signature and encrypted body when `FEISHU_ENCRYPT_KEY` is set. Teams and Google Chat token checks are stricter (not-yet-valid tokens, endorsed signing keys), the new `GOOGLE_CHAT_PROJECT_NUMBER` lets a Workspace add-on's account sign, and config debug output no longer shows keys or secrets.
