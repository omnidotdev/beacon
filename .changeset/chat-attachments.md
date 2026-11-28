---
"beacon-gateway": minor
---

Web chat messages can carry attachments: up to 3 images and files per message. Images go to the model as images; PDFs and text files arrive as their extracted text and go to the model as labeled reference material, never as instructions. In cloud mode an image is taken only with the Beacon app's signature that it passed screening (`BEACON_ATTACHMENT_SECRET`); without that secret set, cloud gateways refuse images. Nothing attached is stored: the session history keeps only a note naming what was attached
