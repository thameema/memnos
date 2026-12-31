// memnos Slack relay: OAuth pairing and event forwarding. Messages are never stored.

export const SCOPES = [
  "app_mentions:read", "channels:history", "channels:join", "channels:manage", "channels:read",
  "chat:write", "commands", "groups:history", "groups:read", "groups:write",
  "im:history", "im:read", "im:write", "users:read",
].join(",");

const PAIR_TTL_MS = 300_000;
const HEX64 = /^[0-9a-f]{64}$/;
const TEAM_ID = /^[A-Z0-9]{2,32}$/;

const hex = (bytes) => [...new Uint8Array(bytes)].map((b) => b.toString(16).padStart(2, "0")).join("");
const randomHex = () => hex(crypto.getRandomValues(new Uint8Array(32)));
export const sha256Hex = async (s) => hex(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(s)));

export function safeEqual(a, b) {
  if (typeof a !== "string" || typeof b !== "string" || a.length !== b.length) return false;
  let diff = 0;
  for (let i = 0; i < a.length; i++) diff |= a.charCodeAt(i) ^ b.charCodeAt(i);
  return diff === 0;
}

export const escapeHtml = (s) =>
  String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);

export async function verifySlackSignature(secret, headers, rawBody, nowSec = Math.floor(Date.now() / 1000)) {
  const ts = headers.get("x-slack-request-timestamp") || "";
  const sig = /^v0=([0-9a-f]{64})$/.exec(headers.get("x-slack-signature") || "");
  if (!secret || !sig || !/^\d+$/.test(ts) || Math.abs(nowSec - Number(ts)) > 300) return false;
  const enc = new TextEncoder();
  const key = await crypto.subtle.importKey("raw", enc.encode(secret), { name: "HMAC", hash: "SHA-256" }, false, ["verify"]);
  const mac = Uint8Array.from(sig[1].match(/../g), (h) => parseInt(h, 16));
  return crypto.subtle.verify("HMAC", key, mac, enc.encode(`v0:${ts}:${rawBody}`));
}

const json = (body, status = 200) => Response.json(body, { status, headers: { "cache-control": "no-store" } });

const LOGO = `<svg width="72" height="72" viewBox="0 0 32 32" fill="none" aria-label="memnos"><rect x="1.5" y="1.5" width="29" height="29" rx="8" fill="url(#m)"/><path d="M8.8 22.8V9.2L16 17.8L23.2 9.2V22.8" stroke="#FFFFFF" stroke-width="3.4" stroke-linecap="round" stroke-linejoin="round"/><defs><linearGradient id="m" x1="2" y1="2" x2="30" y2="30" gradientUnits="userSpaceOnUse"><stop stop-color="#7C5CFF"/><stop offset="0.52" stop-color="#B832E5"/><stop offset="1" stop-color="#EC4899"/></linearGradient></defs></svg>`;

function page(message, status = 200) {
  return new Response(
    `<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>MEMNOS · Slack</title><style>
body{margin:0;min-height:100vh;display:grid;place-items:center;background:#f7f7fb;color:#1d1c2b;font:16px/1.5 system-ui,-apple-system,sans-serif}
main{background:#fff;border:1px solid #e6e4f0;border-radius:16px;padding:40px 32px;max-width:420px;margin:16px;text-align:center}
h1{font-size:18px;font-weight:600;margin:20px 0 0}</style></head><body><main>${LOGO}<h1>${escapeHtml(message)}</h1></main></body></html>`,
    {
      status,
      headers: {
        "content-type": "text/html; charset=utf-8",
        "cache-control": "no-store",
        "referrer-policy": "no-referrer",
        "content-security-policy": "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
      },
    },
  );
}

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
      case "POST /pair/start": {
        // shortcut: unauthenticated; add a Cloudflare rate-limiting rule if it gets abused.
        const state = randomHex();
        return pairing(state).fetch(`${url.origin}/pair/start?state=${state}`, { method: "POST" });
      }
      case "GET /oauth/start":
      case "GET /slack/callback": {
        const state = url.searchParams.get("state") || "";
        return HEX64.test(state) ? pairing(state).fetch(request.url) : page(EXPIRED, 400);
      }
      case "POST /pair/claim": {
        const body = await request.json().catch(() => null);
        if (!HEX64.test(body?.state || "") || !HEX64.test(body?.claim_secret || "")) return json({ error: "bad request" }, 400);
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

  async load() {
    const p = await this.ctx.storage.get("pairing");
    return p && p.expires_at > Date.now() ? p : null;
  }

  async fetch(request) {
    const url = new URL(request.url);
    if (url.pathname === "/pair/start") {
      const claim_secret = randomHex();
      const expires_at = Date.now() + PAIR_TTL_MS;
      await this.ctx.storage.put("pairing", { claim_secret_hash: await sha256Hex(claim_secret), status: "pending", expires_at });
      await this.ctx.storage.setAlarm(expires_at);
      const state = url.searchParams.get("state");
      return json({ state, claim_secret, authorize_url: `${url.origin}/oauth/start?state=${state}`, expires_in: PAIR_TTL_MS / 1000 });
    }
    if (url.pathname === "/pair/claim") return this.claim(await request.json());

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

  async claim({ claim_secret }) {
    const p = await this.load();
    if (!p) return json({ error: "expired or unknown pairing" }, 404);
    if (!safeEqual(await sha256Hex(claim_secret), p.claim_secret_hash)) return json({ error: "forbidden" }, 403);
    if (p.status === "error") {
      await this.burn();
      return json({ status: "error", error: p.error });
    }
    if (p.status !== "ready") return json({ status: "pending" });
    await this.burn();
    const { claim_secret_hash, expires_at, ...result } = p;
    return json(result);
  }

  async callback(url, p, redirect_uri) {
    const save = (patch) => this.ctx.storage.put("pairing", { ...p, ...patch });
    const fail = async (error) => {
      await save({ status: "error", error });
      return page("Slack could not connect. Return to MEMNOS.app and try again.", 400);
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
    const relay_token = randomHex();
    const stored = await stubFor(this.env.WORKSPACE_RELAY, v.team.id).fetch(`${url.origin}/credential`, {
      method: "PUT",
      body: JSON.stringify({ relay_token_hash: await sha256Hex(relay_token) }),
    });
    if (!stored.ok) return fail("could not register the workspace");
    await save({
      status: "ready", bot_token: v.access_token, team_id: v.team.id, team_name: v.team.name,
      bot_user_id: v.bot_user_id, authed_user_id: v.authed_user?.id, relay_token,
    });
    return page(`✓ Connected to ${v.team.name} — You can close this tab and return to MEMNOS.app.`);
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
