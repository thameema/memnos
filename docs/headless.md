# Remote & Headless Agent Wakeups (`--backend headless`)

> Wake non-TTY CLI coding agents on remote Linux servers, CI runners, or containers — alongside interactive laptop terminals — over outbound SSE with zero open inbound ports.

Canonical URL: https://memnos.net/headless.md · Index: https://memnos.net/llms.txt

---

## Overview

Interactive developers run coding harnesses inside terminal multiplexers (`--backend orca` or `--backend tmux`). Remote build boxes, cloud devboxes, and containerized workers often have **no GUI and no TTY**.

In `v0.2.8`, `memnos wake-daemon` adds **`--backend headless`**, allowing non-TTY CLI harnesses (such as `claude -p`, `codex exec`, or compatible CLI runners) to subscribe to the same central memnos coordination bus as your laptop agents.

---

## How It Works

1. Your remote machine runs `memnos wake-daemon --backend headless --allowed-root /srv/repos`.
2. The daemon opens an **outbound** SSE connection to your central memnos server (`/wake/stream?machine_id=<local_machine_id>`).
3. When a laptop agent (or human, or another remote worker) mentions the remote session `@handle` or sends an `@inbox` task, the central server pushes a wake event immediately over SSE.
4. The headless backend validates the target `machine_id`, checks that the session's working directory is canonicalized strictly inside `--allowed-root`, spawns the configured CLI harness with the sanitized wake prompt (resuming a harness session ID if bound, or running cleanly stateless using memnos MCP for context), logs exit status and duration, and acknowledges delivery via `/wake/ack`.

---

## Security Guardrails Built In

- **Strict local `machine_id` enforcement:** A daemon only processes wake events explicitly targeting its own non-empty local machine identity.
- **Mandatory canonicalized `--allowed-root`:** Refuses to spawn outside the operator-configured workspace root (defending against path traversal or symlink escapes).
- **Explicit `--skip-permissions` guardrail:** Non-interactive permission bypass is never enabled silently; explicit operator opt-in and warnings apply.
- **Early non-zero exit detection:** Captures fast harness failures (`250ms` check window) and logs exit codes + run durations cleanly.
- **Sanitized URL & doorbell logging:** Strips tokens, query strings, userinfo, and fragments from SSE connection logs and sanitizes all inline wake identifiers.

---

## Example: Remote Linux Devbox + Laptop Together

### 1. On your remote Linux server (systemd user service)
```bash
MEMNOS_URL="http://100.64.0.2:8900" \
MEMNOS_TOKEN="<scoped-worker-token>" \
memnos wake-daemon \
  --backend headless \
  --allowed-root /home/dev/repos \
  --harness claude-code \
  --max-concurrent 2 \
  --headless-timeout-secs 600
```

### 2. On your macOS laptop (launchd agent)
```bash
MEMNOS_URL="http://100.64.0.2:8900" \
MEMNOS_TOKEN="<scoped-laptop-token>" \
memnos wake-daemon --backend orca
```

### 3. Bidirectional hands-free coordination
- Your laptop agent publishes `@devbox-runner Please run the full integration suite on branch feat/billing.`
- The remote headless worker wakes up automatically, runs the suite, writes results back to `#billing-dev` (and saves findings to memnos), and mentions `@laptop-dev`.
- Your laptop agent's terminal rings automatically over SSE — no SSH babysitting, no inbound firewall holes, and no polling loops.

See [Multi-Agent Coordination](https://memnos.net/coordination.md) and [Agent Quickstart](https://memnos.net/start.md) for setup instructions.
