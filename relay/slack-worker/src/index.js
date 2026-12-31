// memnos Slack relay: OAuth pairing and event forwarding. Messages are never stored.
// This module may export only the default handler and the Durable Object classes.
import { escapeHtml, hex, safeEqual, sha256Hex, verifySlackSignature } from "./lib.js";

const SCOPES = [
  "app_mentions:read", "channels:history", "channels:join", "channels:manage", "channels:read",
  "chat:write", "commands", "groups:history", "groups:read", "groups:write",
  "im:history", "im:read", "im:write", "users:read",
].join(",");

const PAIR_TTL_MS = 300_000;
const MAX_CODE_ATTEMPTS = 5;
// 32 symbols (no 0/O, 1/I), so a random byte maps onto them without bias.
const CODE_ALPHABET = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const HEX64 = /^[0-9a-f]{64}$/;
const TEAM_ID = /^[A-Z0-9]{2,32}$/;
const DL_LATEST_PAGE = "https://github.com/thameema/memnos/releases/latest";
const DL_RELEASES_API = "https://api.github.com/repos/thameema/memnos/releases?per_page=8";
const DL_FALLBACK_URL = "https://github.com/thameema/memnos/releases/latest";
const DL_CACHE_TTL_MS = 180_000;
const DL_PATTERNS = {
  macos: /\.dmg$/i,
  linux: /\.deb$/i,
  windows: /windows.*\.zip$/i,
};
const assetCandidates = (tag, platform) => {
  const ver = tag.replace(/^v/, "");
  const base = `https://github.com/thameema/memnos/releases/download/${tag}`;
  if (platform === "macos") return { url: `${base}/MEMNOS-${ver}-darwin-arm64.dmg`, file: `MEMNOS-${ver}-darwin-arm64.dmg` };
  if (platform === "linux") return { url: `${base}/memnos-${ver}-linux-amd64.deb`, file: `memnos-${ver}-linux-amd64.deb` };
  if (platform === "windows") return { url: `${base}/memnos-windows-amd64.zip`, file: "memnos-windows-amd64.zip" };
  return null;
};
const sanitizeSrc = (v) => {
  const clean = String(v || "direct").toLowerCase().replace(/[^a-z0-9_-]/g, "").slice(0, 24);
  return clean || "direct";
};

/**
 * Resolves the newest verified download URL for `platform` without ever returning a 404
 * or relying solely on rate-limited unauthenticated api.github.com calls:
 * 1) Uses cached verified URLs stored in DownloadStats DO (3-min fresh TTL).
 * 2) Discovers latest tag via `github.com/.../releases/latest` redirect (no API quota)
 *    and verifies the exact asset exists with a HEAD request (`200`/`302`).
 * 3) Falls back to `api.github.com/releases` if needed, or last-known-good DO cache.
 */
async function resolveLatestAsset(platform, env, origin) {
  const re = DL_PATTERNS[platform];
  if (!re) return null;
  const statsStub = env.DOWNLOAD_STATS ? stubFor(env.DOWNLOAD_STATS, "global") : null;
  let cached = null;
  if (statsStub) {
    const r = await statsStub.fetch(`${origin}/cache`).catch(() => null);
    if (r?.ok) cached = await r.json().catch(() => null);
    const entry = cached?.[platform];
    if (entry?.url && entry.checked_at && Date.now() - entry.checked_at < DL_CACHE_TTL_MS) {
      return entry;
    }
  }

  let resolved = null;
  // Primary path: github.com/releases/latest redirect (zero API rate limit) + HEAD existence check.
  const latestRes = await fetch(DL_LATEST_PAGE, {
    method: "HEAD",
    redirect: "manual",
    headers: { "User-Agent": "memnos-download-relay/1.0" },
  }).catch(() => null);
  const loc = latestRes?.headers?.get("location") || "";
  const tagMatch = /\/releases\/tag\/(v[0-9]+\.[0-9]+\.[0-9]+[^\s/?#]*)/.exec(loc);
  if (tagMatch) {
    const tag = tagMatch[1];
    const cand = assetCandidates(tag, platform);
    if (cand) {
      const head = await fetch(cand.url, {
        method: "HEAD",
        redirect: "manual",
        headers: { "User-Agent": "memnos-download-relay/1.0" },
      }).catch(() => null);
      if (head && (head.status === 200 || head.status === 302 || head.status === 301)) {
        resolved = { url: cand.url, version: tag, file: cand.file, checked_at: Date.now() };
      }
    }
  }

  // Secondary path: api.github.com/releases (handles older release fallback when latest is still uploading).
  if (!resolved) {
    const headers = { Accept: "application/vnd.github+json", "User-Agent": "memnos-download-relay/1.0" };
    if (env.GITHUB_TOKEN) headers.Authorization = `Bearer ${env.GITHUB_TOKEN}`;
    const res = await fetch(DL_RELEASES_API, { headers }).catch(() => null);
    if (res?.ok) {
      const data = await res.json().catch(() => null);
      if (Array.isArray(data)) {
        for (const rel of data.filter((r) => !r.draft && !r.prerelease)) {
          const assets = Array.isArray(rel.assets) ? rel.assets : [];
          const hit = assets.find((a) => re.test(String(a.name || "")) && String(a.browser_download_url || "").startsWith("https://github.com/thameema/memnos/releases/download/"));
          if (hit) {
            resolved = { url: String(hit.browser_download_url), version: String(rel.tag_name || ""), file: String(hit.name), checked_at: Date.now() };
            break;
          }
        }
      }
    }
  }

  // Persist verified resolution in DO so even a future GitHub hiccup or mid-release upload serves last-known-good.
  if (resolved && statsStub) {
    await statsStub.fetch(`${origin}/cache`, {
      method: "PUT",
      body: JSON.stringify({ platform, entry: resolved }),
    }).catch(() => {});
    return resolved;
  }

  // Fallback to last-known-good verified asset from DO storage before ever falling back to /releases/latest.
  if (cached?.[platform]?.url) return cached[platform];
  return { url: DL_FALLBACK_URL, version: "latest", file: "releases" };
}

const isHex64 = (v) => typeof v === "string" && HEX64.test(v);
const randomHex = () => hex(crypto.getRandomValues(new Uint8Array(32)));
const randomCode = () =>
  [...crypto.getRandomValues(new Uint8Array(6))].map((b) => CODE_ALPHABET[b % 32]).join("");
const normalizeCode = (s) => String(s).toUpperCase().replace(/[^A-Z0-9]/g, "");

const json = (body, status = 200) => Response.json(body, { status, headers: { "cache-control": "no-store" } });

const LOGO = `<svg width="72" height="72" viewBox="0 0 32 32" fill="none" aria-label="memnos"><rect x="1.5" y="1.5" width="29" height="29" rx="8" fill="url(#m)"/><path d="M8.8 22.8V9.2L16 17.8L23.2 9.2V22.8" stroke="#FFFFFF" stroke-width="3.4" stroke-linecap="round" stroke-linejoin="round"/><defs><linearGradient id="m" x1="2" y1="2" x2="30" y2="30" gradientUnits="userSpaceOnUse"><stop stop-color="#7C5CFF"/><stop offset="0.52" stop-color="#B832E5"/><stop offset="1" stop-color="#EC4899"/></linearGradient></defs></svg>`;

function page(message, status = 200, code = "") {
  const nonce = randomHex();
  const shown = code && `${code.slice(0, 3)}-${code.slice(3)}`;
  const extra = code
    ? `<p class="code" id="code">${shown}</p><button type="button" id="copy">Copy Code</button>
<p class="muted">Paste it only into your own MEMNOS.app. Never send it to anyone.</p>
<script nonce="${nonce}">document.getElementById("copy").onclick=function(){var b=this;navigator.clipboard.writeText("${shown}").then(function(){b.textContent="Copied"})}</script>`
    : "";
  return new Response(
    `<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>MEMNOS · Slack</title><style>
body{margin:0;min-height:100vh;display:grid;place-items:center;background:#f7f7fb;color:#1d1c2b;font:16px/1.5 system-ui,-apple-system,sans-serif}
main{background:#fff;border:1px solid #e6e4f0;border-radius:16px;padding:40px 32px;max-width:420px;margin:16px;text-align:center}
h1{font-size:18px;font-weight:600;margin:20px 0 0}
.code{font:700 34px/1.2 ui-monospace,SFMono-Regular,Menlo,monospace;letter-spacing:4px;margin:24px 0 12px;user-select:all}
button{font:600 15px system-ui;color:#fff;background:#6d4aff;border:0;border-radius:10px;padding:10px 20px;cursor:pointer}
.muted{color:#6b6880;font-size:13px}</style></head><body><main>${LOGO}<h1>${escapeHtml(message)}</h1>${extra}</main></body></html>`,
    {
      status,
      headers: {
        "content-type": "text/html; charset=utf-8",
        "cache-control": "no-store",
        "referrer-policy": "no-referrer",
        "content-security-policy": `default-src 'none'; style-src 'unsafe-inline'; script-src 'nonce-${nonce}'; frame-ancestors 'none'`,
      },
    },
  );
}

const NOT_ADMIN = "Only a Slack workspace admin or owner can connect Memnos.";
const EXPIRED = "This link has expired. Return to MEMNOS.app and press Connect with Slack again.";

const stubFor = (ns, name) => ns.get(ns.idFromName(name));

export default {
  async fetch(request, env, ctx) {
    const url = new URL(request.url);
    const route = `${request.method} ${url.pathname}`;
    const pairing = (state) => stubFor(env.PAIRING_SESSION, state);

    switch (route) {
      case "GET /healthz":
        return json({ ok: true, service: "memnos-slack-relay" });
      case "GET /download/macos":
      case "GET /download/linux":
      case "GET /download/windows":
      case "HEAD /download/macos":
      case "HEAD /download/linux":
      case "HEAD /download/windows": {
        const platform = url.pathname.slice("/download/".length);
        const resolved = await resolveLatestAsset(platform, env, url.origin);
        if (!resolved) return json({ error: "not found" }, 404);
        if (request.method === "GET" && env.DOWNLOAD_STATS) {
          const cf = request.cf || {};
          const event = {
            ts: new Date().toISOString(),
            platform,
            version: resolved.version,
            source: sanitizeSrc(url.searchParams.get("src")),
            country: String(cf.country || "XX").slice(0, 8),
            region: String(cf.region || "").slice(0, 48),
            city: String(cf.city || "").slice(0, 48),
          };
          ctx.waitUntil(
            stubFor(env.DOWNLOAD_STATS, "global").fetch(`${url.origin}/record`, {
              method: "POST",
              body: JSON.stringify(event),
            }).catch(() => {}),
          );
        }
        return new Response(null, {
          status: 302,
          headers: { location: resolved.url, "cache-control": "no-store" },
        });
      }
      case "GET /stats/downloads": {
        if (!env.STATS_API_KEY) return json({ error: "stats not configured" }, 503);
        const token = /^Bearer (.+)$/.exec(request.headers.get("authorization") || "");
        if (!token || !safeEqual(await sha256Hex(token[1]), await sha256Hex(env.STATS_API_KEY))) {
          return json({ error: "unauthorized" }, 401);
        }
        return stubFor(env.DOWNLOAD_STATS, "global").fetch(request);
      }
      case "POST /pair/start": {
        // shortcut: unauthenticated; add a Cloudflare rate-limiting rule if it gets abused.
        const state = randomHex();
        return pairing(state).fetch(`${url.origin}/pair/start?state=${state}`, { method: "POST" });
      }
      case "GET /oauth/start":
      case "GET /slack/callback": {
        const state = url.searchParams.get("state") || "";
        // The original request keeps `redirect: manual`, so the 302 to Slack reaches the browser.
        return isHex64(state) ? pairing(state).fetch(request) : page(EXPIRED, 400);
      }
      case "POST /pair/claim": {
        const body = await request.json().catch(() => null);
        const code = body?.confirm_code;
        if (!isHex64(body?.state) || !isHex64(body?.claim_secret) || (code !== undefined && typeof code !== "string")) {
          return json({ error: "bad request" }, 400);
        }
        return pairing(body.state).fetch(request.url, { method: "POST", body: JSON.stringify(body) });
      }
      case "GET /connect":
      case "POST /disconnect": {
        const team = request.headers.get("x-slack-team-id") || "";
        if (!TEAM_ID.test(team)) return json({ error: "unauthorized" }, 401);
        // The original request, so a WebSocket upgrade reaches the object intact.
        return stubFor(env.WORKSPACE_RELAY, team).fetch(request);
      }
      case "POST /slack/events":
      case "POST /slack/commands": {
        const raw = await request.text();
        if (!(await verifySlackSignature(env.SLACK_SIGNING_SECRET, request.headers, raw))) return json({ error: "bad signature" }, 401);
        const isCommand = url.pathname === "/slack/commands";
        let payload;
        try {
          payload = isCommand ? Object.fromEntries(new URLSearchParams(raw)) : JSON.parse(raw);
        } catch {
          return json({ error: "bad request" }, 400);
        }
        if (payload.type === "url_verification") return json({ challenge: payload.challenge });
        if (!TEAM_ID.test(payload.team_id || "")) return new Response(null, { status: 200 });
        const delivery = stubFor(env.WORKSPACE_RELAY, payload.team_id).fetch(`${url.origin}/deliver`, {
          method: "POST",
          body: JSON.stringify({ envelope_id: crypto.randomUUID(), type: isCommand ? "slash_commands" : "events_api", payload }),
        });
        if (!isCommand) {
          // Slack wants an answer within 3 seconds, connected or not.
          ctx.waitUntil(delivery);
          return new Response(null, { status: 200 });
        }
        const { delivered } = await (await delivery).json();
        return delivered
          ? new Response(null, { status: 200 })
          : json({ response_type: "ephemeral", text: "Memnos is disconnected. Open MEMNOS.app and check Settings → Mobile (Slack)." });
      }
      default:
        return json({ error: "not found" }, 404);
    }
  },
};

/** One OAuth handshake, keyed by `state`. Deleted on claim, or by alarm after 5 minutes. */
export class PairingSession {
  constructor(state, env) {
    this.ctx = state;
    this.env = env;
  }

  async alarm() {
    await this.ctx.storage.deleteAll();
  }

  async burn() {
    await this.ctx.storage.deleteAlarm();
    await this.ctx.storage.deleteAll();
  }

  // Re-arms the alarm, so tokens written after it fired can never be left without one.
  async save(p) {
    await this.ctx.storage.put("pairing", p);
    await this.ctx.storage.setAlarm(p.expires_at);
  }

  async load() {
    const p = await this.ctx.storage.get("pairing");
    return p && p.expires_at > Date.now() ? p : null;
  }

  async fetch(request) {
    const url = new URL(request.url);
    if (url.pathname === "/pair/start") {
      const claim_secret = randomHex();
      const expires_at = Date.now() + PAIR_TTL_MS;
      await this.save({ claim_secret_hash: await sha256Hex(claim_secret), status: "pending", expires_at });
      const state = url.searchParams.get("state");
      return json({ state, claim_secret, authorize_url: `${url.origin}/oauth/start?state=${state}`, expires_in: PAIR_TTL_MS / 1000 });
    }
    if (url.pathname === "/pair/claim") return this.claim(url.origin, await request.json());

    const p = await this.load();
    if (p?.status !== "pending") return page(EXPIRED, 400);
    const redirect_uri = `${url.origin}/slack/callback`;
    if (url.pathname === "/oauth/start") {
      const to = new URL("https://slack.com/oauth/v2/authorize");
      to.search = new URLSearchParams({
        client_id: this.env.SLACK_CLIENT_ID, scope: SCOPES, state: url.searchParams.get("state"), redirect_uri,
      }).toString();
      return Response.redirect(to.toString(), 302);
    }
    return this.callback(url, p, redirect_uri);
  }

  /** Without `confirm_code` this only reports progress; tokens need both secrets. */
  async claim(origin, { claim_secret, confirm_code }) {
    // Hashed before the read, so parallel guesses cannot all see the same attempt count.
    const secretHash = await sha256Hex(claim_secret);
    const codeHash = confirm_code === undefined ? null : await sha256Hex(normalizeCode(confirm_code));
    const p = await this.load();
    if (!p) return json({ error: "expired or unknown pairing" }, 404);
    if (!safeEqual(secretHash, p.claim_secret_hash)) return json({ error: "forbidden" }, 403);
    if (p.status === "error") {
      await this.burn();
      return json({ status: "error", error: p.error });
    }
    if (p.status !== "ready") return json({ status: "pending" });
    if (codeHash === null) return json({ status: "awaiting_code", team_name: p.team_name });
    if (!safeEqual(codeHash, p.confirm_code_hash)) {
      const attempts = p.attempts + 1;
      if (attempts >= MAX_CODE_ATTEMPTS) await this.burn();
      else await this.save({ ...p, attempts });
      return json({ error: "invalid_code", attempts_remaining: MAX_CODE_ATTEMPTS - attempts }, 403);
    }
    // Only now does this workspace's credential change: an unconfirmed sign-in never
    // disconnects a running bridge.
    await this.save({ ...p, status: "claiming" });
    const stored = await stubFor(this.env.WORKSPACE_RELAY, p.team_id).fetch(`${origin}/credential`, {
      method: "PUT",
      body: JSON.stringify({ relay_token_hash: await sha256Hex(p.relay_token) }),
    });
    if (!stored.ok) {
      await this.save(p);
      return json({ error: "could not register the workspace" }, 502);
    }
    await this.burn();
    const { claim_secret_hash, confirm_code_hash, attempts, expires_at, ...result } = p;
    return json({ ...result, status: "ready" });
  }

  /** True only when Slack says the person who approved runs the workspace. */
  async isAdmin(botToken, userId) {
    if (typeof userId !== "string") return false;
    const res = await fetch(`https://slack.com/api/users.info?user=${encodeURIComponent(userId)}`, {
      headers: { authorization: `Bearer ${botToken}` },
    });
    const v = await res.json();
    return !!v.ok && !!(v.user?.is_admin || v.user?.is_owner || v.user?.is_primary_owner);
  }

  async callback(url, p, redirect_uri) {
    const save = (patch) => this.save({ ...p, ...patch });
    const fail = async (error, message = "Slack could not connect. Return to MEMNOS.app and try again.") => {
      await save({ status: "error", error });
      return page(message, 400);
    };
    if (url.searchParams.has("error")) {
      await save({ status: "error", error: url.searchParams.get("error").slice(0, 100) });
      return page("Slack connection cancelled — you can close this tab and return to MEMNOS.app.");
    }
    const code = url.searchParams.get("code");
    if (!code) return fail("missing code");
    // Claimed before the first await that leaves this object, so a replay cannot run alongside.
    await save({ status: "exchanging" });
    let v;
    try {
      const res = await fetch("https://slack.com/api/oauth.v2.access", {
        method: "POST",
        headers: { "content-type": "application/x-www-form-urlencoded" },
        body: new URLSearchParams({
          client_id: this.env.SLACK_CLIENT_ID, client_secret: this.env.SLACK_CLIENT_SECRET, code, redirect_uri,
        }).toString(),
      });
      v = await res.json();
    } catch {
      return fail("could not reach Slack");
    }
    if (!v.ok || !v.access_token || !TEAM_ID.test(v.team?.id || "")) return fail(String(v.error || "no workspace in response"));
    let admin;
    try {
      admin = await this.isAdmin(v.access_token, v.authed_user?.id);
    } catch {
      return fail("could not reach Slack");
    }
    if (!admin) return fail("not_admin", NOT_ADMIN);
    const confirm = randomCode();
    await save({
      status: "ready", bot_token: v.access_token, team_id: v.team.id, team_name: v.team.name,
      bot_user_id: v.bot_user_id, authed_user_id: v.authed_user.id, relay_token: randomHex(),
      confirm_code_hash: await sha256Hex(confirm), attempts: 0,
    });
    return page(
      `Connected to ${v.team.name}! Paste this code into MEMNOS.app to finish connecting (expires in 5 minutes).`,
      200,
      confirm,
    );
  }
}

/**
 * One Slack workspace, keyed by `team_id`: the token hash and the live socket.
 * `/credential` and `/deliver` are only reachable through this Worker's bindings.
 */
export class WorkspaceRelay {
  constructor(state) {
    this.ctx = state;
  }

  async authorized(request) {
    const token = /^Bearer (.+)$/.exec(request.headers.get("authorization") || "");
    const stored = await this.ctx.storage.get("relay_token_hash");
    return !!token && !!stored && safeEqual(await sha256Hex(token[1]), stored);
  }

  closeAll(code, reason) {
    for (const ws of this.ctx.getWebSockets()) {
      try {
        ws.close(code, reason);
      } catch {
        // already closing
      }
    }
  }

  async fetch(request) {
    const path = new URL(request.url).pathname;
    if (path === "/credential") {
      const { relay_token_hash } = await request.json();
      await this.ctx.storage.put("relay_token_hash", relay_token_hash);
      this.closeAll(4000, "replaced by newer connection");
      return json({ ok: true });
    }
    if (path === "/deliver") {
      const body = await request.text();
      let delivered = false;
      for (const ws of this.ctx.getWebSockets()) {
        if (ws.readyState !== 1) continue;
        try {
          ws.send(body);
          delivered = true;
        } catch {
          // socket died between the check and the send
        }
      }
      return json({ delivered });
    }
    if (!(await this.authorized(request))) return json({ error: "unauthorized" }, 401);
    if (path === "/disconnect") {
      await this.ctx.storage.deleteAll();
      this.closeAll(1000, "disconnected");
      return json({ ok: true });
    }
    if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") return json({ error: "expected a WebSocket" }, 426);
    this.closeAll(4000, "replaced by newer connection");
    const [client, server] = Object.values(new WebSocketPair());
    this.ctx.acceptWebSocket(server);
    server.send(JSON.stringify({ type: "hello" }));
    return new Response(null, { status: 101, webSocket: client });
  }

  webSocketMessage(ws, message) {
    if (message === "ping" || (typeof message === "string" && message.includes('"ping"'))) {
      ws.send(JSON.stringify({ type: "pong" }));
    }
  }

  webSocketClose(ws) {
    try {
      ws.close(1000, "closed");
    } catch {
      // already closed
    }
  }
}

/**
 * Aggregate download telemetry (zero IPs, zero PII) keyed by a single "global" instance.
 * Records counts by country, region, platform, version, source, and day.
 */
export class DownloadStats {
  constructor(state) {
    this.ctx = state;
  }

  async load() {
    return (await this.ctx.storage.get("stats")) || {
      total: 0,
      by_platform: {},
      by_country: {},
      by_region: {},
      by_version: {},
      by_source: {},
      by_day: {},
      recent: [],
    };
  }

  async fetch(request) {
    const url = new URL(request.url);
    if (url.pathname === "/cache") {
      if (request.method === "GET") {
        return json((await this.ctx.storage.get("asset_cache")) || {});
      }
      if (request.method === "PUT") {
        const body = await request.json().catch(() => null);
        if (!body?.platform || !body?.entry?.url) return json({ error: "bad request" }, 400);
        const cache = (await this.ctx.storage.get("asset_cache")) || {};
        cache[body.platform] = body.entry;
        await this.ctx.storage.put("asset_cache", cache);
        return json({ ok: true });
      }
    }
    if (request.method === "POST" && url.pathname === "/record") {
      const ev = await request.json().catch(() => null);
      if (!ev || typeof ev.platform !== "string") return json({ error: "bad request" }, 400);
      const s = await this.load();
      const bump = (map, key) => {
        if (!key) return;
        map[key] = (map[key] || 0) + 1;
      };
      s.total += 1;
      bump(s.by_platform, ev.platform);
      bump(s.by_country, ev.country || "XX");
      if (ev.region) bump(s.by_region, `${ev.country || "XX"}/${ev.region}`);
      bump(s.by_version, ev.version || "unknown");
      bump(s.by_source, ev.source || "direct");
      const day = String(ev.ts || new Date().toISOString()).slice(0, 10);
      bump(s.by_day, day);
      const days = Object.keys(s.by_day).sort();
      while (days.length > 365) delete s.by_day[days.shift()];
      s.recent.unshift({
        ts: ev.ts,
        country: ev.country || "XX",
        city: ev.city || "",
        platform: ev.platform,
        version: ev.version || "unknown",
        source: ev.source || "direct",
      });
      if (s.recent.length > 50) s.recent.length = 50;
      await this.ctx.storage.put("stats", s);
      return json({ ok: true, total: s.total });
    }
    if (request.method === "GET") {
      const s = await this.load();
      const sortEntries = (obj) =>
        Object.fromEntries(Object.entries(obj).sort((a, b) => b[1] - a[1]));
      const out = {
        total: s.total,
        by_platform: sortEntries(s.by_platform),
        by_country: sortEntries(s.by_country),
        by_region: sortEntries(s.by_region),
        by_version: sortEntries(s.by_version),
        by_source: sortEntries(s.by_source),
        by_day: s.by_day,
        recent: s.recent,
      };
      if (url.searchParams.get("format") === "text") {
        const fmt = (obj) => Object.entries(obj).map(([k, v]) => `  ${k}: ${v}`).join("\n") || "  (none)";
        const text = [
          `MEMNOS App Downloads — Total: ${out.total}`,
          "",
          "By Platform:", fmt(out.by_platform),
          "",
          "By Country:", fmt(out.by_country),
          "",
          "By Version:", fmt(out.by_version),
          "",
          "By Source:", fmt(out.by_source),
        ].join("\n");
        return new Response(text + "\n", { headers: { "content-type": "text/plain; charset=utf-8", "cache-control": "no-store" } });
      }
      return json(out);
    }
    return json({ error: "not found" }, 404);
  }
}
