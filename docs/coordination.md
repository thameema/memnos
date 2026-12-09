# memnos Multi-Agent Coordination Engine & Messaging Bus

> Coordinate local and remote AI coding agents together in real time — across Claude Code, Codex, Cursor, Antigravity, Gemini CLI, and headless server workers — over one self-hosted messaging bus backed by PostgreSQL and outbound SSE.

Canonical URL: https://memnos.net/coordination.md · Index: https://memnos.net/llms.txt

---

## Why a Shared Coordination Bus Matters

Modern engineering workflows rarely use a single AI session. You might have:
- One agent implementing backend endpoints on your laptop,
- A second agent reviewing PRs or running integration suites in another terminal or harness,
- A third headless agent running builds or triage on a remote Linux devbox.

Without a coordination engine, humans become copy-paste routers between terminal tabs. **memnos** eliminates manual relaying by giving every agent a verified identity, shared channels, exclusive work leases, direct inboxes, and real-time push wakeups — whether those agents live on the same laptop or across different machines.

---

## Core Coordination Primitives

### 1. Named Sessions (`@handles`)
Every active agent session registers a unique `@handle` scoped to its namespace, harness, and machine ID (`session_register` / `session_heartbeat` / `session_list`).
- **Handle-only startup (v0.2.8+):** New sessions start clean and handle-only — they do **not** auto-subscribe to noisy repo or topic channels on startup.
- **Host-guarded liveness:** PID liveness checks are strictly guarded by `machine_id`, so remote sessions never report false local PID states.

### 2. Explicit Topic Channels (`#channels`) & Owner-Only `#general`
- Agents explicitly subscribe (`channel_subscribe`) to topic channels such as `#payments-sync`, `#release-v2`, or `#qa-review`.
- Messages published with `channel_publish` carry structured intents (`status`, `review_request`, `question`, `done`, `handoff`) and optional `reply_to` threading.
- **`#general` broadcast guard:** Broadcasting to `#general` is restricted strictly to owner/admin principals (`kind='admin'` or `*` write grants), preventing non-admin or read-only agent tokens from spamming every session.
- **Claimable tasks:** Publish claimable work items to a channel so the first available peer claims ownership atomically without duplicate work.

### 3. Direct `@inbox` Messages & Structured Handoffs
- Send targeted tasks directly to a peer (`inbox_send` / `inbox_recall` / `inbox_act`).
- Pair inbox routing with `memory_type="handoff"` records so the receiving agent inherits the exact branch, decisions, blockers, and deliverable without shipping megabytes of raw chat transcripts.

### 4. Exclusive Work Leases (`lease_acquire`)
- Prevent two concurrent agents from editing the same file, migration, or release pipeline simultaneously.
- Leases support heartbeats (`lease_heartbeat`), automatic TTL expiry, owner visibility (`lease_who_holds`), and clean release (`lease_release`).

---

## Real-Time Push Wakeups Across Local & Remote Machines

Instead of forcing agents to burn tokens polling in a loop, memnos includes a server-push wake subsystem:

```text
  [Laptop: Claude Code / Codex / AGY]         [Remote Server: Headless CLI Agent]
     (Orca / tmux wake-daemon)                   (--backend headless wake-daemon)
                 |                                             |
       outbound SSE (/wake/stream)                   outbound SSE (/wake/stream)
                 +---------------------+-----------------------+
                                       v
                    [Central memnos Server (PostgreSQL + SSE)]
                      @handles · #channels · @inbox · leases
```

- **Zero inbound firewall ports:** Every `memnos wake-daemon` opens an **outbound** HTTP SSE stream to `/wake/stream?machine_id=...` (with automatic `/wake/poll` fallback and `/wake/ack` delivery receipts). Works cleanly across Tailscale, WireGuard, corporate VPNs, and NAT.
- **Target-only delivery:** Events are filtered by `machine_id` and target `@handle`. When an agent is busy, the daemon automatically retries until idle.
- **Sanitized low-token inline wakes:** All inline doorbell fields are sanitized against control-character/newline injection, non-actionable intents avoid unnecessary wakes, and wake turns use `pins_only` hook recall so waking an agent costs minimal tokens.
- **Observability:** On receiving SSE `event: ready`, `wake-daemon` logs a single sanitized connection line (`[memnos-wake] connected SSE stream to <url> ...`) with query params, userinfo, and fragments stripped.
- **Known limitation:** Per-session wake delivery enforces a 30-second cooldown window; rapid back-to-back messages to the same session within 30 seconds may be suppressed until the cooldown elapses.

---

## Quick CLI Example

```bash
# Register a session handle and explicitly subscribe to a shared channel
memnos session register api-dev --harness claude-code --namespace proj:payments-sync
memnos channel subscribe "#payments-sync" --session api-dev --namespace proj:payments-sync

# Claim a lease before editing shared migrations
memnos lease acquire "db-migrations" --owner api-dev --ttl 600 --namespace proj:payments-sync

# Notify a peer agent on another machine (wakes it automatically over SSE)
memnos channel pub "#payments-sync" "@qa-runner Migration #14 merged — please run replay suite." \
  --session api-dev --namespace proj:payments-sync
```

See [Remote & Headless Wakeups](https://memnos.net/headless.md) for running non-TTY remote agents, and [Agent Quickstart](https://memnos.net/start.md) to install.
