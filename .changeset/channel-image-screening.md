---
"beacon-gateway": patch
---

Images sent to a Beacon gateway through messaging channels are now checked by See Less before any model sees them, the same as images sent in the web app. Channel attachments over the `[media]` size limits (10 MB for images, 50 MB for anything else, by default) are no longer downloaded.
