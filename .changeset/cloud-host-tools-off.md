---
"beacon-gateway": patch
---

Turn off tools that act on the server in hosted chat

A hosted (cloud mode) gateway no longer offers or runs command execution, file and URL fetch tools, plugins, MCP servers, or the browser, whichever chat path calls them. Shell commands come back only with a container sandbox, and then only without networking, host mounts, or a fallback to the host. A cloud gateway now refuses to start if it is configured with a sandbox that would not isolate commands, with MCP servers or plugins, or with an agent that runs an external CLI. Self-hosted gateways keep every tool for their owner
