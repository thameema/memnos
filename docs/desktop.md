# MEMNOS Desktop (`memnos app`) & Ask MEMNOS

> A lightweight (~5.6 MB) native desktop control plane for watching live local and remote agent activity, browsing memories, managing `#channels` and `@handles`, and catching up on overnight work in one click.

Canonical URL: https://memnos.net/desktop.md · Interactive Tour: https://memnos.net/desktop.html

---

## Key Capabilities

- **Ask MEMNOS Executive Briefing:** Click *While I Was Away* (last 8h / 24h / 3d / 7d) to get an instant role-scoped summary of decisions made, incidents hit, `#channel` threads, `@inbox` handoffs, online `@handles`, and active leases — powered by your own local CLI harness.
- **Conversational Coordination Control:** Create or clean up `#channels`, inspect online `@handles`, route tasks, and jump straight to any channel or handle from clickable inline links.
- **Local & Remote Server Connections (v0.2.8):** Connect MEMNOS Desktop to your local `127.0.0.1:8900` instance **or** a remote LAN/Tailscale team server (with macOS ATS + Local Network support and strict token isolation so local tokens never leak to remote URLs).
- **Live SSE Activity Ticker:** Watch MCP calls, recalls, writes, and wake events stream in real time with latency readouts.
- **Built-In System Doctor:** One-click verification of App/Server version sync, pgvector HNSW index health, vault keys, hooks, and verified pre-upgrade backups.
- **Four Themes:** Switch cleanly between *Slack Aubergine*, *Soft Dusk*, *Obsidian*, and *Daylight*.

---

## Install & Launch

```bash
# Install the native desktop app launcher (MEMNOS.app on macOS, desktop launcher on Linux/Windows)
memnos app --install

# Or launch directly
memnos app
```

To bind your remote server to a private LAN/Tailscale address so MEMNOS Desktop and remote agents can connect:
```bash
MEMNOS_BIND=100.64.0.2 memnos start
```
