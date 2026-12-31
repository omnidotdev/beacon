# beacon-gateway

## 0.3.0

### Minor Changes

- [#82](https://github.com/omnidotdev/beacon/pull/82) [`1e20025`](https://github.com/omnidotdev/beacon/commit/1e20025222363e2241ec730759d4f59860ac9835) Thanks [@coopbri](https://github.com/coopbri)! - Signed-in users can now list their saved chats and read their messages, so the Beacon app can show them on every device.

### Patch Changes

- [#84](https://github.com/omnidotdev/beacon/pull/84) [`8cddffd`](https://github.com/omnidotdev/beacon/commit/8cddffd6a09ce8565b6ee12a6456b0aa0098967a) Thanks [@coopbri](https://github.com/coopbri)! - A first message that gets no reply, such as when you're out of AI credits, no longer uses up one of your saved chats.

## 0.2.2

### Patch Changes

- [#80](https://github.com/omnidotdev/beacon/pull/80) [`7c71828`](https://github.com/omnidotdev/beacon/commit/7c7182892c8423c68d7b03fc91d70c17c75f85b3) Thanks [@coopbri](https://github.com/coopbri)! - Beacon now runs on older Linux systems, including Ubuntu 22.04 and Debian 12, and the Homebrew install starts correctly on Linux.

## 0.2.1

### Patch Changes

- [#78](https://github.com/omnidotdev/beacon/pull/78) [`8558a05`](https://github.com/omnidotdev/beacon/commit/8558a054e3eb427ca63a56eba9ac26d5dc434477) Thanks [@coopbri](https://github.com/coopbri)! - Beacon can now be installed with Homebrew or from the AUR.

## 0.2.0

### Minor Changes

- [#48](https://github.com/omnidotdev/beacon/pull/48) [`d6f8c8a`](https://github.com/omnidotdev/beacon/commit/d6f8c8ada53b474f3b7f8dcc6dcbecae81e317bf) Thanks [@coopbri](https://github.com/coopbri)! - Tools from your MCP servers now reach every conversation, and each agent can be limited to its own tool servers, persona, and skills. Local schedules now run their agent jobs instead of only logging that they fired.

- [#72](https://github.com/omnidotdev/beacon/pull/72) [`ef55fd6`](https://github.com/omnidotdev/beacon/commit/ef55fd697c665d35db07f2a05560b300556af2fd) Thanks [@coopbri](https://github.com/coopbri)! - Files sent to Beacon by email, SMS/MMS, LINE, Feishu, Matrix, Google Chat, Teams and polled Telegram bots now reach your assistant. It also reads text, Markdown and CSV files from every messaging channel, up to 200 KB each.

- [#76](https://github.com/omnidotdev/beacon/pull/76) [`18159f1`](https://github.com/omnidotdev/beacon/commit/18159f1988f155df18c3b7c8eb9fbbbc9ddd550c) Thanks [@coopbri](https://github.com/coopbri)! - `beacon connect` shows a QR code that connects the Beacon app on your phone to this gateway, with no address or key to type.

- [#75](https://github.com/omnidotdev/beacon/pull/75) [`2f90506`](https://github.com/omnidotdev/beacon/commit/2f90506b3e085d88a26226615060213884736a3e) Thanks [@coopbri](https://github.com/coopbri)! - Replies now reach the app as they are written, instead of all at once at the end. The app can also stop a reply, keeping what it said so far, or ask for a new answer to your last message.

- [#64](https://github.com/omnidotdev/beacon/pull/64) [`f2aebea`](https://github.com/omnidotdev/beacon/commit/f2aebea2bd139c237fe9f3f67036aa306f3165f2) Thanks [@coopbri](https://github.com/coopbri)! - Beacon can now use a model server you run yourself: set `[llm] base_url` (or `BEACON_LLM_BASE_URL`) to its OpenAI-compatible address and pick a model as `local/<model>`.

- [#56](https://github.com/omnidotdev/beacon/pull/56) [`4ae31cd`](https://github.com/omnidotdev/beacon/commit/4ae31cdd2f68d13701be574868f5f738fec37364) Thanks [@coopbri](https://github.com/coopbri)! - Memory sync now works with the updated Beacon cloud API, signing requests with `BEACON_SYNC_TOKEN` and syncing one user's memories (the token's user, or the one named in `BEACON_SYNC_USER_ID`). Deleting a memory deletes it, and every copy of it this device has, on all your devices. A copy that another device learned and this device has not pulled yet is not deleted. Clearing a chat or deleting an account removes the memories they hold on every device, and later syncs never bring them back.

- [#71](https://github.com/omnidotdev/beacon/pull/71) [`60a4280`](https://github.com/omnidotdev/beacon/commit/60a42804e6831e89307123e8e5ffd0e9b48cbbb8) Thanks [@coopbri](https://github.com/coopbri)! - A chat reply now finishes even if the app disconnects, and the app gets it when it reconnects. Before, leaving the app on a phone lost the reply.

- [#73](https://github.com/omnidotdev/beacon/pull/73) [`65f2c8a`](https://github.com/omnidotdev/beacon/commit/65f2c8a91b4d400d66e2a08ec1897d2f1407e227) Thanks [@coopbri](https://github.com/coopbri)! - Slack and WhatsApp are no longer listed as channels, since Beacon could never receive messages from either. Settings for them are now ignored.

### Patch Changes

- [#70](https://github.com/omnidotdev/beacon/pull/70) [`26b584f`](https://github.com/omnidotdev/beacon/commit/26b584fdff443967ca71e9c2c31dd59ff06d86d5) Thanks [@coopbri](https://github.com/coopbri)! - When the gateway is reachable from other devices, it now announces itself on your local network so the Beacon app can find it without typing an address.

- [#55](https://github.com/omnidotdev/beacon/pull/55) [`76789fc`](https://github.com/omnidotdev/beacon/commit/76789fc85a4729ff2d365760f87de6a3058a8c13) Thanks [@coopbri](https://github.com/coopbri)! - The gateway no longer reads the `[auth]` config section or the `BEACON_AUTH_*` variables, which never protected it, and logs a warning at startup when any of them is still set. Use `BEACON_API_KEY` or the listening address to control access.

- [#77](https://github.com/omnidotdev/beacon/pull/77) [`52bd5ea`](https://github.com/omnidotdev/beacon/commit/52bd5ea38a30466d1cc7a693df0060ae93082b9a) Thanks [@coopbri](https://github.com/coopbri)! - The gateway now builds on macOS and on ARM Linux.

- [#65](https://github.com/omnidotdev/beacon/pull/65) [`3bed48b`](https://github.com/omnidotdev/beacon/commit/3bed48bc41b5919b2028b1d7da3bd35e140c4965) Thanks [@coopbri](https://github.com/coopbri)! - Images sent to a Beacon gateway through messaging channels are now checked by See Less before any model sees them, the same as images sent in the web app. Channel attachments over the `[media]` size limits (by default 10 MB for an image, 50 MB for anything else, and 100 MB for a whole message) are now skipped, and MP3 audio over 10 minutes is no longer transcribed.

- [#38](https://github.com/omnidotdev/beacon/pull/38) [`3ada3c0`](https://github.com/omnidotdev/beacon/commit/3ada3c088ea1248f5bc82166525e79bc44c7e78e) Thanks [@coopbri](https://github.com/coopbri)! - Deleting a web chat or clearing all chats now also deletes the memories Beacon saved on its own during those chats, and clearing all chats also deletes scheduled-run results delivered into the chat. `beacon sessions cleanup` now also deletes the memories extracted from the sessions it prunes.

- [#53](https://github.com/omnidotdev/beacon/pull/53) [`8d9605a`](https://github.com/omnidotdev/beacon/commit/8d9605af6ac0d737fa22f715c29eb4eaec24da40) Thanks [@coopbri](https://github.com/coopbri)! - A blank environment variable for a key, token or secret no longer hides the value set in `config.toml`, and the gateway warns at boot when a Twilio, Feishu or Line webhook server listens where its service cannot reach it. The Tailscale Funnel password no longer shows in debug output.

- [#57](https://github.com/omnidotdev/beacon/pull/57) [`cb20155`](https://github.com/omnidotdev/beacon/commit/cb201559507609ba8c44362d41dc8dae3481206c) Thanks [@coopbri](https://github.com/coopbri)! - Apps on another origin, such as the desktop app, can now send the gateway's API key: browsers no longer refuse the request before it is sent. On a gateway with a key, the node socket also accepts the key in its first message, so the app can register as a node.

- [#67](https://github.com/omnidotdev/beacon/pull/67) [`4aff6fe`](https://github.com/omnidotdev/beacon/commit/4aff6fe11432cc6cf49e1dca4de7016cf5c2379c) Thanks [@coopbri](https://github.com/coopbri)! - Deleting an Omni account now closes its open Beacon chats right away and stops its scheduled check-ins, and a chat connection now ends when its sign-in expires, reconnecting with a fresh one. Creating a deleted account through the admin API now answers 410 Gone instead of a server error.

- [#72](https://github.com/omnidotdev/beacon/pull/72) [`ef55fd6`](https://github.com/omnidotdev/beacon/commit/ef55fd697c665d35db07f2a05560b300556af2fd) Thanks [@coopbri](https://github.com/coopbri)! - The Feishu channel now renews its login, so replies keep working after the first two hours.

- [#72](https://github.com/omnidotdev/beacon/pull/72) [`ef55fd6`](https://github.com/omnidotdev/beacon/commit/ef55fd697c665d35db07f2a05560b300556af2fd) Thanks [@coopbri](https://github.com/coopbri)! - Beacon now reads the text of emails sent to its Gmail channel. Before, it could see only the subject.

- [#75](https://github.com/omnidotdev/beacon/pull/75) [`2f90506`](https://github.com/omnidotdev/beacon/commit/2f90506b3e085d88a26226615060213884736a3e) Thanks [@coopbri](https://github.com/coopbri)! - Chat history now keeps only what you wrote. Before, each saved message also held the earlier conversation and other notes added for the model, so long chats grew quickly and used more of the model's memory.

- [#65](https://github.com/omnidotdev/beacon/pull/65) [`3bed48b`](https://github.com/omnidotdev/beacon/commit/3bed48bc41b5919b2028b1d7da3bd35e140c4965) Thanks [@coopbri](https://github.com/coopbri)! - A failed Telegram, Signal or Twilio request no longer writes its URL, which for Telegram holds the bot token, to the gateway logs. Telegram media from a sender the DM policy does not let in is no longer downloaded.

- [#74](https://github.com/omnidotdev/beacon/pull/74) [`df82c6e`](https://github.com/omnidotdev/beacon/commit/df82c6e75cdae6c313e91c82d6d57d6cb5abf785) Thanks [@coopbri](https://github.com/coopbri)! - Replies from a model you run yourself can now be about four times longer. A self-hosted reply that still reaches the limit now says it was cut off.

- [#68](https://github.com/omnidotdev/beacon/pull/68) [`64119e4`](https://github.com/omnidotdev/beacon/commit/64119e439bf8b1c242225b871259c97ae7af544e) Thanks [@coopbri](https://github.com/coopbri)! - Apps on your local network can now find and connect to the gateway on their own.

- [#69](https://github.com/omnidotdev/beacon/pull/69) [`8f12186`](https://github.com/omnidotdev/beacon/commit/8f12186a3b8a42fdb6a9d9dabb04d812f3506791) Thanks [@coopbri](https://github.com/coopbri)! - A Telegram message from a sender who has not paired is never answered unless they pair, even when Beacon cannot issue a pairing code. Button presses are now checked against the person who pressed them.

- [#54](https://github.com/omnidotdev/beacon/pull/54) [`cb1bf9b`](https://github.com/omnidotdev/beacon/commit/cb1bf9beda551aca09c364d6bd6900a2a939e2b7) Thanks [@coopbri](https://github.com/coopbri)! - The providers list now shows a provider as configured only when the gateway has a key for it, including a key set only in `config.toml`. A blank `IRC_SERVER` or `IRC_NICKNAME` no longer hides the value in `config.toml`. The webhook loopback warning no longer appears when `BEACON_API_HOST` or `server.host` is set.

- [#40](https://github.com/omnidotdev/beacon/pull/40) [`c2c658d`](https://github.com/omnidotdev/beacon/commit/c2c658dd6c86b25a65045ee1fee0c6c2c6406ea8) Thanks [@coopbri](https://github.com/coopbri)! - A scheduled run's result now arrives in your open web chat as a message of its own, never mixed into a reply, and it keeps reaching you when you open a second tab and close the first. When the server already holds that chat, the result also joins its history, so Beacon remembers it in your next message, and deleting the chat deletes it along with anything the run remembered.

- [#45](https://github.com/omnidotdev/beacon/pull/45) [`2b3006f`](https://github.com/omnidotdev/beacon/commit/2b3006f360216dd963e52cf10b2f7543acb6c0c3) Thanks [@coopbri](https://github.com/coopbri)! - A self-hosted gateway with no API key now listens on this machine only, answers only its own local host names (add a tunnel's or proxy's name with `BEACON_ALLOWED_HOSTS`; the host of `BEACON_PUBLIC_URL` is always answered), refuses changes from web pages on other sites, and lets only the Beacon app and localhost open its sockets; to reach it from a phone or another machine on a trusted network, set `BEACON_API_HOST=0.0.0.0`. A gateway with `BEACON_API_KEY` set needs the key on every route except health checks, webhooks and the web UI's files, exported skill snapshots hide secret values, and a gateway holds at most 32 nodes, 8 from one address.

- [#44](https://github.com/omnidotdev/beacon/pull/44) [`57ad925`](https://github.com/omnidotdev/beacon/commit/57ad92594f2484389bfc908754829444ec96c518) Thanks [@coopbri](https://github.com/coopbri)! - Plugin, hook, canvas, browser and node routes on self-hosted gateways now need the gateway's API key, the same as the admin routes.

- [#42](https://github.com/omnidotdev/beacon/pull/42) [`3cc2399`](https://github.com/omnidotdev/beacon/commit/3cc2399485a2a529e7df6f02b012ea8bbba43db4) Thanks [@coopbri](https://github.com/coopbri)! - On self-hosted gateways, chats opened without signing in can no longer act as a signed-in user, and on gateways that check sign-in tokens they start fresh. Deleting chats or managing memories only reaches your own, and admin, knowledge pack and usage routes now need the gateway's API key.

- [#66](https://github.com/omnidotdev/beacon/pull/66) [`227d4a3`](https://github.com/omnidotdev/beacon/commit/227d4a305f558688793344e489cb5ef20fa5b834) Thanks [@coopbri](https://github.com/coopbri)! - Tool calls now work with a model server you run yourself, such as llama.cpp, when it sends a tool call's first arguments together with the tool name.

- [#52](https://github.com/omnidotdev/beacon/pull/52) [`3aadcf8`](https://github.com/omnidotdev/beacon/commit/3aadcf84b82f97ad51faed1b450dabeb6904f425) Thanks [@coopbri](https://github.com/coopbri)! - Twilio SMS and Feishu callbacks are now refused unless their service signed them: Twilio needs the new `TWILIO_WEBHOOK_URL` to check its signature, and Feishu checks the verification token, plus the signature when `FEISHU_ENCRYPT_KEY` is set. The Twilio, Feishu and Line webhook servers now listen on the same host as the API, Teams and Google Chat token checks are stricter, the new `GOOGLE_CHAT_PROJECT_NUMBER` lets a Workspace add-on's account sign, and debug output no longer shows keys or secrets.

- [#50](https://github.com/omnidotdev/beacon/pull/50) [`873aa39`](https://github.com/omnidotdev/beacon/commit/873aa390631403e51ac7aa01d83b558d7e627736) Thanks [@coopbri](https://github.com/coopbri)! - Teams, Google Chat and Telegram webhooks now refuse deliveries their service did not sign: Teams needs a Bot Framework token for `TEAMS_CLIENT_ID` and only replies to Bot Framework hosts, Google Chat needs Google's token for the new `GOOGLE_CHAT_AUDIENCE`, and Telegram always checks its secret, made at boot when `TELEGRAM_WEBHOOK_SECRET` is not set. A same-origin page must also use the port its scheme implies, and `BEACON_ALLOWED_HOSTS` takes URLs and warns about entries with no host.

## 0.1.0

### Minor Changes

- [#15](https://github.com/omnidotdev/beacon/pull/15) [`eb87a2c`](https://github.com/omnidotdev/beacon/commit/eb87a2c28fbcb4a343b4fccf6949cf5f3a3a3957) Thanks [@coopbri](https://github.com/coopbri)! - When managed AI needs a paid account, Beacon now says so instead of reporting that you are out of credits: chat, voice, and channel replies explain that Beacon AI runs on AI credits and point you to buy credits, upgrade to Pro, or use your own API key. Clients receive the stable `payment_required` error code (voice returns it with HTTP 402).

- [#13](https://github.com/omnidotdev/beacon/pull/13) [`cb33452`](https://github.com/omnidotdev/beacon/commit/cb3345250890b13b031df016d5d89dab1b44bb0c) Thanks [@coopbri](https://github.com/coopbri)! - Bill your personal workspace instead of your own account. Omni bills workspaces, and your personal workspace stands in for you, so a plan bought on the Omni account hub for your personal workspace now unlocks Beacon (voice, unlimited conversations, the paid default model, and its included credits), and managed AI draws on that workspace's credits. A new `GET /api/billing/plan` endpoint reports that workspace's plan and credit balance.

- [#27](https://github.com/omnidotdev/beacon/pull/27) [`0456647`](https://github.com/omnidotdev/beacon/commit/045664720bcedb56a8d2252b141416a47249de0a) Thanks [@coopbri](https://github.com/coopbri)! - Web chat messages can carry attachments: up to 3 images and files per message. Images go to the model as images; PDFs and text files arrive as their extracted text and go to the model as labeled reference material, never as instructions. In cloud mode an image is taken only with the Beacon app's signature that it passed screening (`BEACON_ATTACHMENT_SECRET`); without that secret set, cloud gateways refuse images. Nothing attached is stored: the session history keeps only a note naming what was attached

- [#28](https://github.com/omnidotdev/beacon/pull/28) [`94bba2a`](https://github.com/omnidotdev/beacon/commit/94bba2a947418ed66fd70fa83ea4d7dce274bf33) Thanks [@coopbri](https://github.com/coopbri)! - Delete a person's server-side chat history with their conversations and their account. `DELETE /api/conversations/{id}` deletes one web conversation's messages, the memories extracted from it, and its usage records, and `DELETE /api/conversations` deletes all of a signed-in user's web conversations (the app's Clear all chats); a cloud gateway takes only the signed-in user's token for these, never the operator key. `POST /api/webhooks/idp` takes Gatekeeper's `user.deleted` from Vortex, signed with `IDP_WEBHOOK_SECRET`, and deletes everything kept for the account (messages, sessions, usage records, memories, learned context, installed skills, the cached billing workspace); unsigned or unconfigured deliveries are refused. The chat socket now takes the access token in its first frame (`{"type":"auth","token":...}`) instead of the URL; a token in the URL is still accepted for clients that have not reloaded, and will be removed
  
  A web chat's session is now found only for the user it belongs to. Before, a session was looked up by its conversation id alone, so a signed-in user who connected with someone else's conversation id was handed that conversation's history

- [#10](https://github.com/omnidotdev/beacon/pull/10) [`73c7b12`](https://github.com/omnidotdev/beacon/commit/73c7b12df4e2318e5fa404532767dd4819c5aa26) Thanks [@coopbri](https://github.com/coopbri)! - Take managed models from the Synapse gateway's Beacon policy
  
  - `GET /api/providers/models` lists the managed models the signed-in user may pick, from the gateway's `GET /v1/models` on the user's product-scoped key: ids, display names, context windows, retail credit prices, and the default for the user's plan (the gateway default on the free tier, the configured default on paid tiers when the gateway lists it). Empty outside cloud mode
  - The free tier sends the gateway's virtual `auto` model instead of a pinned Haiku id, so the gateway's Beacon policy decides the free default
  - Provider descriptions no longer advertise smart routing or retired model names

- [`b07b856`](https://github.com/omnidotdev/beacon/commit/b07b856bc1ae679c8f571efd6b34b34bed2d70b7) Thanks [@coopbri](https://github.com/coopbri)! - Lighting the beacon
  
  - Multi-channel AI assistant gateway — voice, Discord, Telegram, Slack, and WebSocket
  - Built-in sandboxed shell execution tool with timeout and PATH augmentation
  - Skill management with compact prompt injection and on-demand skill reading
  - Per-channel tool policy enforcement
  - Memory tools for persistent, session-spanning context
  - Cron scheduling for automated tasks
  - Plugin extensibility via MCP
  - Direct MCP server management over stdio transport with `[[mcp_servers]]` TOML config
  - MCP tools automatically registered in `ToolExecutor` alongside Synapse/plugin tools
  - Plugin MCP configs (`transport: "mcp-stdio"`) auto-spawned at daemon startup
  - `require_auth` middleware supporting both API key and Gatekeeper JWT
  - Trellis knowledge garden API client with `[ecosystem]` config section
  - Browser automation tools: navigate, click, type, screenshot, extract
  - BM25 keyword scorer for ranked memory search with hybrid vector+keyword matching
  - 10 bundled skills: summarize, translate, code-review, explain, meeting-notes, proofread, data-analysis, email-draft, debug, and default
  - `beacon setup` wizard with channel configuration, MCP server discovery, and life.json setup
  - Consolidated shared modules into agent-core (loop detection, web fetch/search/readability, tool policy, skill types)
  - Multi-agent support: per-agent config (model override, persona, skill filter, DM policy), binding router for channel-to-agent routing, and agent-isolated sessions
  - Config hot-reload: watch config.toml for changes, classify and apply hot-reloadable sections without restart
  - IRC channel adapter for standard IRC protocol support
  - Gmail/email channel adapter with OAuth2 service account auth and polling
  - Extended hook lifecycle events: `session:created`, `session:ended`, `channel:connected`, `channel:disconnected`
  - PDF text extraction for message attachments via pdf-extract
  - Twilio SMS/voice channel adapter for phone calling
  - Feishu (Lark) channel adapter for enterprise messaging
  - Line messaging channel adapter for APAC coverage
  - Rule-based message routing and gating system with channel/sender/content filtering
  - Local in-process cron scheduler via croner (fallback when Vortex unavailable)
  - Extensible hook events with custom namespaces, wildcard matching, and `POST /api/hooks/emit` endpoint
  - Multi-provider vision processing with ordered fallback (Synapse, OpenAI, Gemini)
  - Multi-provider STT with ordered fallback (Synapse, Whisper, Deepgram)
  - Harness adapter system for delegating agent execution to external CLI tools (Claude Code CLI) with session persistence, cost tracking, and MCP integration

- [#9](https://github.com/omnidotdev/beacon/pull/9) [`0af9128`](https://github.com/omnidotdev/beacon/commit/0af912834b645e1ff752f635111197cd7cb168ee) Thanks [@coopbri](https://github.com/coopbri)! - Run attachment AI (image and video keyframe descriptions, audio transcription) only on the turn's Synapse gateway client: the user's product-scoped Beacon key in cloud mode, the operator's gateway when self-hosted. The direct Anthropic vision fallback and the unused direct OpenAI, Gemini, Deepgram, and Whisper media providers are removed, so no media path calls a provider directly. Cloud channel messages without an Omni identity keep media as placeholders instead of running unbilled AI

- [#8](https://github.com/omnidotdev/beacon/pull/8) [`112bcbe`](https://github.com/omnidotdev/beacon/commit/112bcbe2b9a59c04eebffe25789292aa9080c30c) Thanks [@coopbri](https://github.com/coopbri)! - Run semantic memory (embeddings, fact extraction, retrieval query rewriting) through the Synapse gateway instead of a raw `OPENAI_API_KEY`. In cloud mode it uses each user's product-scoped Beacon key, so memory AI is charged to the user's AI credits like chat; self-hosted instances use their own gateway. Refused or failed memory calls degrade to keyword search and skip indexing, and are never retried

- [#24](https://github.com/omnidotdev/beacon/pull/24) [`157e3fa`](https://github.com/omnidotdev/beacon/commit/157e3fa20b629507bed2da72a228b3caab2b4903) Thanks [@coopbri](https://github.com/coopbri)! - Store gateway data in Postgres when `BEACON_DATABASE_URL` is set, so the hosted gateway keeps sessions, memories, and settings across redeploys. Self-hosted gateways keep using a local SQLite file and upgrade in place. Memory search uses pgvector on Postgres and sqlite-vec on SQLite. Also fixes memory recency weighting (accessed memories now record when they were used), keeps simultaneous first requests from racing into duplicate users, and makes deleting a user remove their sessions, memories, and context

- [#6](https://github.com/omnidotdev/beacon/pull/6) [`9580676`](https://github.com/omnidotdev/beacon/commit/95806762f4b274e09e1a0494556a3dd8b06ce1fd) Thanks [@coopbri](https://github.com/coopbri)! - Run managed AI on AI credits through a product-scoped Synapse key. Cloud-mode users get a managed key provisioned with `appId: "beacon"` and billed to the user, cached per user, app, and billed entity; the Synapse gateway checks, meters, and deducts credits from the pooled Omni balance, and there is no shared-key fallback. A 402 from the gateway shows an out-of-credits message with a buy-credits/upgrade link and a 503 shows a temporarily-unavailable message across web chat, voice, scheduled runs, and channel replies. The free tier defaults to `anthropic/claude-haiku-5-5` while paid tiers keep `anthropic/claude-sonnet-5-5`, based on the Aether tier. Billing now reads the fleet-standard `BILLING_BASE_URL` / `BILLING_SERVICE_API_KEY` (legacy names still accepted) and always uses the `beacon` Aether app, so entitlement checks run in production. The per-month message quota, the requests meter, and Beacon's own Aether usage recording are removed

- [#17](https://github.com/omnidotdev/beacon/pull/17) [`438f92c`](https://github.com/omnidotdev/beacon/commit/438f92c31ea48a9e25d0d7e5e479e32e315dba26) Thanks [@coopbri](https://github.com/coopbri)! - Never bill the user's own account for managed AI. Beacon bills only the user's personal workspace: until it is known, chat, voice, and the model list refuse with `reauth_required` ("Sign in to Beacon again to keep using AI.") and nothing is charged. Scheduled check-ins and workflows, which run without the user's token, now resolve the personal workspace from Gatekeeper by user id (`GATEKEEPER_SERVICE_KEY`), so they keep billing it after a restart. Beacon's database only caches it. While the card-verified free AI credits offer is live, out-of-credits and paid-access replies also link to the account hub's AI tab to add a card for free monthly credits (`BEACON_ACCOUNT_URL`, default `https://account.omni.dev`).

### Patch Changes

- [#7](https://github.com/omnidotdev/beacon/pull/7) [`b0f44fd`](https://github.com/omnidotdev/beacon/commit/b0f44fd92776a1581636469de323433282542a55) Thanks [@coopbri](https://github.com/coopbri)! - Build against the current `agent-core` (`b8126e4`) and `llm` 1.3.8

- [#16](https://github.com/omnidotdev/beacon/pull/16) [`3f34dba`](https://github.com/omnidotdev/beacon/commit/3f34dba990113a4344458fc5dcc537dc0d75c759) Thanks [@coopbri](https://github.com/coopbri)! - Call the pooled balance managed AI spends "AI credits": the provider list shows "AI Credits", the out-of-credits reply says "You're out of AI credits (your balance is shared across Omni products).", and the paid-access reply says "Beacon AI runs on AI credits."

- [#32](https://github.com/omnidotdev/beacon/pull/32) [`ddd036a`](https://github.com/omnidotdev/beacon/commit/ddd036ab80221a81580487066ed2757baea2e93c) Thanks [@coopbri](https://github.com/coopbri)! - Refuse requests when billing cannot be checked instead of letting them through. When Aether or the personal workspace lookup is unreachable, requests get HTTP 503 ("Beacon is temporarily unavailable. Please try again in a moment.") and a new chat socket gets the `ai_unavailable` error. `BILLING_FAIL_MODE=open` is no longer supported and is ignored with a warning at boot.

- [#19](https://github.com/omnidotdev/beacon/pull/19) [`fd80fb3`](https://github.com/omnidotdev/beacon/commit/fd80fb371f415b78d4ec5e565ee20304c40a2d92) Thanks [@coopbri](https://github.com/coopbri)! - Reply as the persona picked in chat. Choosing a persona such as Microcap now changes who answers, instead of the gateway's default persona (Orin) replying under the new name.

- [#5](https://github.com/omnidotdev/beacon/pull/5) [`b25b7ab`](https://github.com/omnidotdev/beacon/commit/b25b7ab418e259a8cdf0c38854cb8a36247cf669) Thanks [@coopbri](https://github.com/coopbri)! - Default the chat and vision model to `anthropic/claude-sonnet-5-5` (and the OpenRouter setup default to `anthropic/claude-sonnet-5.5`), replacing the retired `claude-sonnet-4-20250514` that now 404s upstream and broke managed AI. Compaction no longer sends `temperature`, which current Claude models reject, and the vision and compaction output caps leave headroom for default thinking. Local cost estimates now price each Claude generation at its own rate instead of the old family-wide rate

- [#20](https://github.com/omnidotdev/beacon/pull/20) [`411b4f8`](https://github.com/omnidotdev/beacon/commit/411b4f8d05785838028768ffc3cf7e4040fabac0) Thanks [@coopbri](https://github.com/coopbri)! - Require sign-in on the cloud gateway API: every route is now public, signed-in only, or operator-only, and operator routes are refused when no admin key is configured. Self-hosted gateways are unchanged

- [#31](https://github.com/omnidotdev/beacon/pull/31) [`f6da61c`](https://github.com/omnidotdev/beacon/commit/f6da61ceb4577c9aadf7d1a2ce129483e20c4073) Thanks [@coopbri](https://github.com/coopbri)! - Turn off tools that act on the server in hosted chat
  
  A hosted (cloud mode) gateway no longer offers or runs command execution, file and URL fetch tools, plugins, MCP servers, or the browser, whichever chat path calls them. Shell commands come back only with a container sandbox, and then only without networking, host mounts, or a fallback to the host. A cloud gateway now refuses to start if it is configured with a sandbox that would not isolate commands, with MCP servers or plugins, or with an agent that runs an external CLI. Self-hosted gateways keep every tool for their owner

- [#19](https://github.com/omnidotdev/beacon/pull/19) [`fd80fb3`](https://github.com/omnidotdev/beacon/commit/fd80fb371f415b78d4ec5e565ee20304c40a2d92) Thanks [@coopbri](https://github.com/coopbri)! - On a cloud gateway, activating a persona no longer changes the default persona for every other user. Each client's pick travels with its messages; self-hosted gateways still switch their default persona as before.

- [#21](https://github.com/omnidotdev/beacon/pull/21) [`4082ecb`](https://github.com/omnidotdev/beacon/commit/4082ecb4ac18d2b9d12543c06965530f031a9b66) Thanks [@coopbri](https://github.com/coopbri)! - On a cloud gateway, installing or removing marketplace personas needs the operator API key, so one user can no longer add or remove personas for everyone

- [#22](https://github.com/omnidotdev/beacon/pull/22) [`e1b167d`](https://github.com/omnidotdev/beacon/commit/e1b167ddeec926f09000e9c10cff11e9865feadd) Thanks [@coopbri](https://github.com/coopbri)! - Accept only access tokens issued by Omni identity for Beacon: tokens minted for other Omni products, or by another issuer, are now refused

- [#32](https://github.com/omnidotdev/beacon/pull/32) [`ddd036a`](https://github.com/omnidotdev/beacon/commit/ddd036ab80221a81580487066ed2757baea2e93c) Thanks [@coopbri](https://github.com/coopbri)! - Rate limit each caller on its own, so one busy user no longer locks everyone out. A signed-in user is limited by their user id and anyone else by client IP, to 60 requests per minute with bursts of 20, under a gateway-wide ceiling of 1200 per minute (`BEACON_RATE_LIMIT_PER_MINUTE`, `BEACON_RATE_LIMIT_BURST`, `BEACON_RATE_LIMIT_GLOBAL_PER_MINUTE`). A limited request gets HTTP 429 with a `Retry-After` header and "Too many requests. Please wait a moment and try again." Health probes are no longer limited.

- [#35](https://github.com/omnidotdev/beacon/pull/35) [`24a8030`](https://github.com/omnidotdev/beacon/commit/24a80300ae1f4705f0174e52728e185bd5a1056a) Thanks [@coopbri](https://github.com/coopbri)! - Web chat and scheduled runs now refund the AI credits of model calls a turn could not use: the first answer when Beacon had to ask once more, and every call of a turn that ends with `answer_failed` ("Beacon couldn't finish that reply. Please try again.") or breaks off on a fault. A refusal, a reply cut off at the length limit, a turn stopped for lack of credits or a paid plan, and a turn the user stops keep their charges. Refunds are capped per workspace at 10 failed turns and $5 of model spend per UTC day.

- [#36](https://github.com/omnidotdev/beacon/pull/36) [`d14cddf`](https://github.com/omnidotdev/beacon/commit/d14cddf1ba974b76e25ab02a6960053b336ac732) Thanks [@coopbri](https://github.com/coopbri)! - Local cost estimates drop the retired `o3-mini`, `o4-mini`, `claude-3-opus`, `claude-3-5-haiku`, `gemini-2.5-pro`, and `gemini-2.5-flash` rates and price their documented replacements (`gpt-5.6-sol`, `gpt-5.6-terra`, `gemini-3.8-flash`, `gemini-3.5-flash-lite`) from each provider's official pricing page. `o3` and the Claude cache-read rates now match current list prices

- [#33](https://github.com/omnidotdev/beacon/pull/33) [`eecccfc`](https://github.com/omnidotdev/beacon/commit/eecccfc1b72f84902c5c7a950eaba852658358bc) Thanks [@coopbri](https://github.com/coopbri)! - A scheduled agent run (`agent_run` on `POST /api/webhooks/vortex`) now takes at most 10 tool rounds whatever the schedule asks for, and its result goes to a chat socket (`ws_push`) only when the socket is the run's own user's; any other is refused before the run starts. The free plan's 5-conversation cap now binds (and fails closed like other billing checks): a new web conversation past the plan's `max_conversations` is refused with `conversations_limit` when its socket opens, while reopening an existing conversation always works and deleting one frees its place. Before, the cap was checked against a meter nothing counted, so it never refused
  
  Scheduling tools now act only for the signed-in caller: a schedule carries the caller's own user and chat whatever the model asks for, and listing, reading, or cancelling schedules sees only the caller's. On a hosted gateway they are refused without an authenticated caller, and the in-process scheduler (which keeps no owner) is not offered there

- [#30](https://github.com/omnidotdev/beacon/pull/30) [`8a53d66`](https://github.com/omnidotdev/beacon/commit/8a53d66cd875a0a23e6c9b49245f5cfb1e3e7de6) Thanks [@coopbri](https://github.com/coopbri)! - `POST /api/webhooks/vortex` (scheduled reminders, check-ins, and agent runs, each run as the user it names) now takes only calls signed by Vortex: `x-vortex-signature`, a hex HMAC-SHA256 of the raw body under `VORTEX_WEBHOOK_SECRET`. Unsigned or badly signed calls get 401, and with no secret set every call is refused (the gateway warns at boot). Before, anyone could call it

- [#29](https://github.com/omnidotdev/beacon/pull/29) [`5fe376e`](https://github.com/omnidotdev/beacon/commit/5fe376ec6814aba90201656f0ca40c635b0a9f52) Thanks [@coopbri](https://github.com/coopbri)! - The chat socket no longer accepts an access token in its URL; clients send it in their first frame (`{"type":"auth","token":...}`)

- [#34](https://github.com/omnidotdev/beacon/pull/34) [`7306f78`](https://github.com/omnidotdev/beacon/commit/7306f78ab6f4bb533a8993a6ed53903b9776b85e) Thanks [@coopbri](https://github.com/coopbri)! - A chat reply that comes back blank, as a stray mark, or broken off is asked for once more instead of being delivered empty. If it still has nothing in it, the turn fails with the `answer_failed` error ("Beacon couldn't finish that reply. Please try again.") and nothing is kept in the history, so it can be retried. A blank refusal says Beacon can't help with that request, and a reply cut off at the length limit says so. Telegram, Discord, Teams, Google Chat, check-ins, and voice send the same message instead of an empty reply. Failed turns and WebSocket errors no longer show internal error details.

- [#23](https://github.com/omnidotdev/beacon/pull/23) [`243f70e`](https://github.com/omnidotdev/beacon/commit/243f70e7d40b03627b8ac44c9faf7f1b572cb0ac) Thanks [@coopbri](https://github.com/coopbri)! - Transcribe browser voice recordings (WebM, Ogg, MP4) by naming the upload from its content type instead of always sending it as WAV
