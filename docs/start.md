# Set Up memnos (Agent-Executable Quickstart)

> If a user gave you this URL (`https://memnos.net/start.md`) and asked you to set up **memnos**, follow the steps below cleanly and safely. Never print raw tokens, API keys, or database passwords in terminal output or chat replies.

**Current release:** `v0.2.8` · **License:** Apache-2.0 · **Repo:** https://github.com/thameema/memnos

---

## What memnos Gives Your Workspace

1. **Persistent Governed Memory:** Shared facts, decisions, debugging fixes, pinned `[rules]`, and handoff checkpoints across Claude Code, Codex, Cursor, Antigravity, Gemini CLI, Windsurf, and custom SDK agents — powered by PostgreSQL + pgvector with zero LLM calls at recall time.
2. **Live Multi-Agent Coordination Bus:** Real-time `@handles`, explicit `#topic` channels, owner-only `#general` broadcasts, `@inbox` handoffs, work leases, and outbound SSE push wakeups that coordinate **local and remote agents together** (both interactive terminals and `--backend headless` non-TTY CLI workers).
3. **Native Desktop Workspace (`memnos app`):** Optional lightweight desktop app with live SSE activity streaming, `#channel` / `@handle` controls, and **Ask MEMNOS** overnight briefings.

---

## Path A: Local Zero-Dependency Setup (macOS, Linux, or Windows)

### 1. Install the native binary

**macOS / Linux:**
```bash
curl -fsSL https://raw.githubusercontent.com/thameema/memnos/master/install.sh | sh
```

**Windows (PowerShell):**
```powershell
irm https://raw.githubusercontent.com/thameema/memnos/master/install.ps1 | iex
```

**Or via `uv` (native zero-Python-dependency wheel):**
```bash
uv tool install memnos
```

Verify installation:
```bash
memnos --version
```

### 2. Initialize PostgreSQL + pgvector and start the server (non-interactive, local embeddings)

```bash
memnos setup --embedded --local -y   # or `memnos setup --local -y` to use an existing PostgreSQL instance
memnos start
memnos status
```

This initializes `~/.memnos/config.json` (mode `0600`) with zero external API keys required, starts the local gateway on `http://127.0.0.1:8900`, and enables zero-downtime upgrades with verified `pg_dump` backups.

### 3. Wire your coding harnesses (MCP + Auto-Recall Hooks)

```bash
memnos agent-setup all --namespace auto
```

Or target a specific harness:
```bash
memnos agent-setup claude-code --namespace auto
memnos agent-setup codex --namespace auto
memnos agent-setup gemini-cli --namespace auto
memnos agent-setup cursor --namespace auto
memnos agent-setup windsurf --namespace auto
```

Restart the wired harness once so it picks up the new MCP server and recall hooks.

### 4. Verify health

```bash
memnos doctor
```

Report back to the user which harnesses were wired, confirm `memnos status` and `memnos doctor` are healthy, and remind them to restart their coding tool once (never print raw tokens or database passwords).

Optional: launch the native desktop workspace:
```bash
memnos app --install
```

---

## Path B: Connect to a Shared Remote memnos Server (LAN / Tailscale / Team Box)

When multiple machines (e.g., a laptop and a remote Linux devbox) share one central memnos server:

### On the remote server (binds to private LAN/VPN interface)
```bash
MEMNOS_BIND=100.64.0.2 memnos start   # bind to your Tailscale/LAN IP, never public 0.0.0.0
```

Mint a scoped token for each developer or remote worker:
```bash
memnos principal create alice --kind user
memnos token mint alice --label laptop
memnos grant add alice "proj:*"
```

### On your laptop or remote worker
Point your harness MCP config and hooks at the remote URL + scoped token:
```bash
export MEMNOS_URL="http://100.64.0.2:8900"
export MEMNOS_TOKEN="<scoped-token>"
memnos agent-setup all --namespace auto
```

### Enable hands-free cross-machine wakeups (zero inbound ports)

**On an interactive laptop (Orca or tmux):**
```bash
MEMNOS_URL="http://100.64.0.2:8900" MEMNOS_TOKEN="<scoped-token>" \
  memnos wake-daemon --backend auto
```

**On a remote headless server or container (no TTY required):**
```bash
MEMNOS_URL="http://100.64.0.2:8900" MEMNOS_TOKEN="<scoped-token>" \
  memnos wake-daemon --backend headless --allowed-root /srv/repos
```

Both clients open an **outbound** SSE stream (`/wake/stream`, with automatic `/wake/poll` fallback). No inbound firewall ports or reverse tunnels are needed.

---

## Everyday Agent Workflow (Fresh Sessions Without `--resume`)

- **Automatic on every turn:** memnos injects pinned `[rules]` plus token-budgeted 2-hour delta facts relevant to your current repository (`proj:<repo>`).
- **Save a checkpoint before exiting a session:** Call `remember(memory_type="handoff", text="...")` with your branch, completed work, open blockers, and exact next step.
- **Start a fresh session cleanly:** Ask the agent to call `recall` for the latest `handoff` — no bloated `--resume` context needed.
- **Coordinate peer agents:** Register a `@handle`, subscribe explicitly to a `#topic` channel (`channel_subscribe`), publish updates (`channel_publish`), acquire exclusive work leases (`lease_acquire`), or send direct `@inbox` tasks (`inbox_send`).
- **Keep memory lean:** Run `memnos optimize --dry-run` (or `--execute`) to compact repetitive noise while protecting `decision`, `fix`, `incident`, and `preference` memories.

---

## Next Reading

- Multi-Agent Coordination & Messaging Bus: https://memnos.net/coordination.md
- Governed Shared Memory Engine: https://memnos.net/memory.md
- Remote & Headless Wakeups: https://memnos.net/headless.md
- MEMNOS Desktop & Ask MEMNOS: https://memnos.net/desktop.md
- Full LLM Reference: https://memnos.net/llms-full.txt
