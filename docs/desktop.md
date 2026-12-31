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

---

## Mobile (Slack)

Admins with write access connect Slack from **Settings → Mobile (Slack)**, with no commands or config files.

### 1-Click Connect with Slack

1. Press **Connect with Slack** and click **Allow** in your browser. Only a Slack workspace admin or owner can connect.
2. Copy the 6-character code from the page that follows, paste it into memnos and press **Complete Connection**. Never send that code to anyone. You are added to the allowed users automatically.
3. Under **Memnos #Channels on Slack**, tick channels and press **Sync Selected Channels to Slack**. Memnos creates **private** Slack channels and invites only the allowed users. It never takes over an existing Slack channel: if the name is taken, the new one is prefixed `memnos-`. `#general` and `#random` become `memnos-general` and `memnos-random`. Unticking a channel stops mirroring; nothing is deleted in Slack.
4. Optionally adjust who may message memnos and the default namespace, then **Save Access Settings**.

Events are forwarded to your server by the relay at `relay.memnos.net`, which never stores messages ([source and self-hosting](https://github.com/thameema/memnos/tree/master/relay/slack-worker)). **Disconnect** forgets the allowed users and channel links. memnos remembers which private channels it created in each workspace, so syncing again reuses them.

To use your own relay, set `MEMNOS_SLACK_RELAY_URL` for both the memnos server and the desktop app. It must be `https`; plain `http` is accepted only on `127.0.0.1`, `localhost` or `[::1]`.

### Self-hosted private app (no relay)

Open **Advanced** and follow the three steps to create your own Slack app and paste its App-Level (`xapp-`) and Bot (`xoxb-`) tokens. Then press **Save Access Settings** and **Start**: memnos connects to Slack directly over Socket Mode.

### Notes

- Tokens are kept in the encrypted secret vault. The bridge runs inside the memnos server and resumes when the server restarts. It reads memory with its own token, limited to the default namespace and the synced namespaces.
- Only one bridge runs per database. Stop an existing `memnos slack start` service before using this tab.
- A Slack app created from an older manifest needs `users:read`, `channels:read`, `groups:read`, `channels:manage`, `channels:join` and `groups:write` added (then reinstall).
