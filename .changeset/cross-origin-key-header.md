---
"beacon-gateway": patch
---

Apps on another origin, such as the desktop app, can now send the gateway's API key: browsers no longer refuse the request before it is sent. On a gateway with a key, the node socket also accepts the key in its first message, so the app can register as a node.
