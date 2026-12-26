---
"beacon-gateway": patch
---

A failed Telegram, Signal or Twilio request no longer writes its URL, which for Telegram holds the bot token, to the gateway logs. Telegram media from a sender the DM policy does not let in is no longer downloaded.
