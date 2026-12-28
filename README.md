<div align="center">

# Beacon

Voice and messaging gateway for AI assistants

[![License: Apache 2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE.md)

[Website](https://beacon.omni.dev) | [Discord](https://discord.gg/omnidotdev) | [GitHub](https://github.com/omnidotdev/beacon)

</div>

## Overview

Beacon is a Rust daemon that connects AI assistants to voice and 13+ messaging platforms through a single gateway. It handles wake word detection, speech processing, multi-channel messaging, persona management, persistent memory, and tool execution -- all local-first with BYOK provider keys.

## Installation

### From source (current)

```bash
cargo install --path .
```

Requires [Rust](https://rustup.rs) 1.88+.

### Via Omni CLI (coming soon)

```bash
omni install beacon
```

The [Omni CLI](https://github.com/omnidotdev/cli) will be the recommended way to install and manage Beacon once available.

## Quick start

### 1. Configure

```bash
# Interactive setup (recommended)
beacon setup

# Or manually: copy the template and add your API keys
cp .env.local.template .env.local
```

At minimum you need one AI provider key (`ANTHROPIC_API_KEY` or `OPENAI_API_KEY`), or a model server you run yourself: set `BEACON_LLM_BASE_URL` (or `[llm] base_url` in `config.toml`) to its OpenAI-compatible address and pick its models as `local/<model>`. No key is sent to it.

### 2. Run

```bash
# Voice + messaging
beacon --foreground -v

# Messaging only (headless)
beacon --disable-voice
```

The gateway's API starts on `http://localhost:18790` and it connects to any configured channels. With no `BEACON_API_KEY` it listens on this machine only; to reach it from a phone or another machine on a trusted network, set `BEACON_API_HOST=0.0.0.0`. The Twilio, Feishu and Line webhook servers listen on the same address. A gateway that listens beyond this machine also announces itself on the local network (mDNS, `_beacon-gateway._tcp`), so the Beacon app finds it on its own.

### 3. Connect a phone

```bash
beacon connect    # Shows a QR code
```

In the Beacon app, tap **Scan QR code** in setup. The code carries this gateway's addresses and its `BEACON_API_KEY`, so run the command with the same settings as the gateway, and show the code to no one else. Set `BEACON_API_KEY` to a key of your own first, so the gateway answers your network and not just this machine.

### 4. Diagnostics

```bash
beacon doctor    # Health check
beacon status    # Service status
```

## Storage

Beacon keeps sessions, messages, memories, skills, and its other state in a SQL database:

- **Self-hosted (default):** a single SQLite file, `beacon.db` in the data directory (`~/.local/share/omni/beacon` on Linux). Nothing to set up; existing databases upgrade in place on start. `beacon backup create` snapshots it while the gateway runs
- **Postgres:** set `BEACON_DATABASE_URL=postgres://user:password@host:5432/database`. The database needs the [pgvector](https://github.com/pgvector/pgvector) extension (`CREATE EXTENSION vector`, or create it ahead of time if the app role cannot). The hosted deployment uses this, so its data survives redeploys and is backed up with the rest of Beacon's data

Both backends run the same queries and share one schema version; memory and knowledge search use sqlite-vec on SQLite and pgvector on Postgres.

## Cloud mode and AI credits

With `BEACON_CLOUD_MODE=true` (the hosted deployment), Beacon requires a Gatekeeper JWT and runs managed AI on the user's AI credits:

- Beacon bills the user's personal workspace, like every Omni product bills a workspace: its plan sets the entitlements, plan tier, and conversation cap, and its AI credits pay for managed AI. The gateway resolves the personal workspace server-side from Gatekeeper by user id (`AUTH_BASE_URL` plus `GATEKEEPER_SERVICE_KEY`), falling back to userinfo with the user's own token, and caches it in memory and in Beacon's database. The database is only a cache: work that runs without a token (scheduled check-ins, workflows) asks Gatekeeper again when nothing is cached, so it keeps billing the workspace after a restart. The user entity is never billed: when Gatekeeper knows no personal workspace, managed AI refuses with `reauth_required` ("Sign in to Beacon again to keep using AI.", HTTP 401), and when the lookup itself fails it refuses as unavailable, with nothing charged
- Each user gets a product-scoped Synapse key (`appId: "beacon"`, billed to their personal workspace) provisioned through `SYNAPSE_API_URL` and cached per user, app, and billed entity
- The Synapse gateway checks credits before spend, meters the request, and deducts from the personal workspace's AI credit balance. Beacon keeps no ledger, price markup, or usage meter of its own
- A reply with nothing usable in it (blank, a stray mark, or a stream that broke off) is asked for once more. If it still has nothing, the turn fails with `answer_failed` ("Beacon couldn't finish that reply. Please try again.") and the app offers a Retry; nothing is kept in the history. A blank refusal is not asked for again and says "Beacon can't help with that request. Try rephrasing it or asking something else." A reply cut off at the length limit, or broken off after it said something, is delivered with a note saying so. Web chat asks for up to 1,024 tokens a reply, or 4,096 from a model server you run yourself (`local/<model>`). An app that asks for it (`live`) gets the reply's text as the model writes it. It can also stop a reply (`stop`), which keeps what was said, and have the last message answered again (`replaces`), which takes the earlier exchange out of the history. Channels (Telegram, Discord, Teams, Google Chat, check-ins, voice) send the same message instead of an empty post. The gateway charges every call it serves and names each charge, and web chat and scheduled runs refund the calls a turn could not use: the first answer when it was asked for again, and every call (tool rounds included) of a turn that fails with `answer_failed` or breaks off on a fault. A refusal, a reply cut off at the length limit, a turn stopped for lack of credits or a paid plan, and a turn the user stops keep their charges. Refunds are reversed through Aether in the background (`credits:reverse`), tried a few times while a charge is still settling, and capped per workspace at 10 failed turns and $5 of model spend per UTC day, counted in Beacon's database (`workspace_refunds`) so the cap holds across replicas and restarts; past the cap the charges stand. Replies to channel messages (Telegram, Discord, Teams, Google Chat) run on the operator's gateway rather than a workspace's credits, so they have nothing to refund
- `GET /api/billing/plan` (signed in) returns the personal workspace's plan tier and credit balance, so the app shows what the gateway enforces
- Out of AI credits (402) shows an out-of-credits message linking to `BEACON_BILLING_URL` (default `https://beacon.omni.dev/settings`) to buy AI credits or upgrade. While Aether's card-verified free AI credits offer is live (`GET /card-verification/offer`), out-of-credits and paid-access replies also link to the account hub's AI tab (`BEACON_ACCOUNT_URL`, default `https://account.omni.dev`) to add a card for free monthly credits; 503 shows a temporarily-unavailable message. Neither is retried on another model. This applies to web chat, voice, and channel replies
- There is no shared-key fallback: if a managed key cannot be provisioned, AI is reported as unavailable
- Managed models come from the Synapse gateway's Beacon model policy. `GET /api/providers/models` (signed in) returns the models the user may pick from the gateway's `GET /v1/models` on their key (ids, names, context windows, credit prices) with the default for their plan marked; a model outside the policy is refused by the gateway
- The free tier sends the gateway's virtual `auto` model, which resolves to the policy default (Claude Haiku 5.5); paid tiers default to `BEACON_LLM_MODEL` (`anthropic/claude-sonnet-5-5`). The tier comes from Aether entitlements
- Entitlements (`api_access`, `voice_enabled`) are enforced via Aether for the personal workspace when `BILLING_BASE_URL` and `BILLING_SERVICE_API_KEY` are set. Billing fails closed: when Aether or the personal workspace lookup cannot answer, the request is refused with HTTP 503 ("Beacon is temporarily unavailable. Please try again in a moment.") and a new chat socket gets the `ai_unavailable` error instead of starting a conversation. `BILLING_FAIL_MODE=open` is no longer supported and is ignored with a warning at boot
- Requests are rate limited per caller: a signed-in user by their user id, anyone else by client IP (the right-most `X-Forwarded-For` entry). Each caller gets `BEACON_RATE_LIMIT_PER_MINUTE` requests per minute (default 60) with bursts of up to `BEACON_RATE_LIMIT_BURST` (default 20), under a gateway-wide ceiling of `BEACON_RATE_LIMIT_GLOBAL_PER_MINUTE` (default 1200). A limited request gets HTTP 429 with a `Retry-After` header and "Too many requests. Please wait a moment and try again." Health probes are not limited, and signed webhooks count only against the gateway-wide ceiling
- The plan's `max_conversations` (5 on the free tier, unlimited on paid tiers) caps how many web conversations a user keeps. A new conversation over the cap is refused when its socket opens (`conversations_limit`); reopening one the user already has always works, and deleting a conversation frees its place
- Semantic memory (embeddings via `openai/text-embedding-3-small`, fact extraction and retrieval query rewriting via `anthropic/claude-haiku-5-5`) runs through the gateway on the same per-user key, so it is charged to the personal workspace's AI credits like chat. A refused or failed memory call never blocks a reply: memory search falls back to keyword search and indexing is skipped
- Attachment AI (image and video keyframe descriptions, audio transcription) runs through the gateway on the same per-user key. Channel messages without an Omni identity (for example Telegram) get no attachment AI in cloud mode: images, audio, and video stay as placeholders, and PDF text extraction (local) still runs

BYOK keys and self-hosted mode are unaffected.

## Semantic memory

Memory embeddings, fact extraction, and query rewriting always go through a Synapse gateway, never a provider API directly. In cloud mode they use each user's product-scoped key (see above); a self-hosted instance uses its own gateway (`SYNAPSE_URL`) with the operator's provider keys. Without a reachable gateway, memory falls back to keyword search.

## Attachments

Image descriptions (config `[media] vision_model`, default `anthropic/claude-sonnet-5-5`), video keyframe descriptions, and audio transcription (config `[voice] stt_model`) also go only through a Synapse gateway, on the same client as memory: the user's product-scoped key in cloud mode, the operator's gateway (`SYNAPSE_URL`) when self-hosted. Beacon never calls a vision or speech-to-text provider directly. Without a gateway, attachments stay as placeholders.

Images and video keyframes from messaging channels are checked by See Less (`SEE_LESS_URL`, and `SEE_LESS_API_KEY` unless the See Less instance runs without its key check) before they are described. Only an explicit `allow` passes: a blocked, flagged, or unchecked image is left out, and so is an animated image, since See Less checks only the first frame. A video is left out whole if any keyframe is. A message's images and videos are fetched, the videos' keyframes pulled, and all of it screened together within about 25 seconds in all; anything not checked in time is left out. Media that can't be downloaded, including anything over `[media] max_image_size_bytes` (default 10 MB) for an image, `max_video_size_bytes` (default 50 MB) for a video, audio clip or file, or past `max_message_size_bytes` (default 100 MB) for all of a message's attachments together, shows as a placeholder naming the file instead, with no notice to the sender. MP3 audio longer than `max_audio_seconds` (default 10 minutes) is not transcribed. Describing what passed, and transcribing audio or reading PDFs, comes afterwards and does not count toward those 25 seconds. The sender is told straight away when something was left out, and a message whose sender wrote no text or caption, with nothing else attached, gets no reply from the assistant. Without `SEE_LESS_URL`, a self-hosted gateway passes channel images unscreened and logs a warning at boot; a cloud gateway refuses every channel image without both variables. Web chat images are screened by the app before they are sent.

## Agents and tool servers

On a self-hosted gateway, `[[mcp_servers]]` in `config.toml` adds Model Context Protocol tool servers; their tools reach the model as `mcp_<server>__<tool>`. Each `[[agents]]` entry can set its own `persona_id`, `skill_filter`, `model_override` and `mcp_servers` (the server names it may use; unset means all). Chat channels offer MCP tools only to an agent that names its servers. Without Vortex, the local scheduler runs `agent_run` jobs as the person who scheduled them, optionally as a named `agent`, until the gateway restarts. Details: [Beacon docs](https://docs.omni.dev/products/beacon/skills-and-hooks).

## Development

```bash
cargo build
cargo test
cargo clippy --all-targets
cargo run -- --foreground -v
```

`cargo test` runs on in-memory SQLite. To also run the suite on Postgres (as CI does), point it at a database with pgvector; each test gets its own throwaway schema, and `tests/schema_parity.rs` checks both backends' schemas match:

```bash
docker run -d --name beacon-pg -e POSTGRES_PASSWORD=test -e POSTGRES_DB=beacon_gateway -p 55499:5432 pgvector/pgvector:pg17
BEACON_TEST_DATABASE_URL=postgres://postgres:test@localhost:55499/beacon_gateway cargo test
```

`rust-toolchain.toml` pins the stable toolchain, so local builds and the pre-commit hook (`cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`, from `.cargo-husky/hooks/pre-commit`) match CI. Clippy covers test code too. Git dependencies such as agent-core resolve from GitHub at the commits recorded in `Cargo.lock`; no sibling checkout is needed.

## Ecosystem

- **[Omni CLI](https://github.com/omnidotdev/cli)** -- Agentic CLI sharing the agent-core library
- **[Omni Terminal](https://github.com/omnidotdev/terminal)** -- GPU-accelerated terminal emulator
- **[persona.json](https://persona.omni.dev)** -- Portable entity identity spec
- **[life.json](https://life.omni.dev)** -- Portable human identity spec

## License

The code in this repository is licensed under Apache 2.0, &copy; [Omni LLC](https://omni.dev). See [LICENSE.md](LICENSE.md) for more information.
