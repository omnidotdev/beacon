---
"beacon-gateway": patch
---

Images sent to a Beacon gateway through messaging channels are now checked by See Less before any model sees them, the same as images sent in the web app. Channel attachments over the `[media]` size limits (by default 10 MB for an image, 50 MB for anything else, and 100 MB for a whole message) are now skipped, and MP3 audio over 10 minutes is no longer transcribed.
