import { test } from "node:test";
import assert from "node:assert/strict";
import { createHmac } from "node:crypto";
import * as entry from "../src/index.js";
import { escapeHtml, safeEqual, sha256Hex, verifySlackSignature } from "../src/lib.js";

const { default: worker, DownloadStats, PairingSession, WorkspaceRelay } = entry;

const ORIGIN = "https://relay.example.test";
const SECRET = "test-signing-secret";

function fakeState() {
  const data = new Map();
  const sockets = [];
  let alarm = null;
  return {
    data,
    sockets,
    get alarm() { return alarm; },
    getWebSockets: () => sockets,
    storage: {
      get: async (k) => structuredClone(data.get(k)),
      put: async (k, v) => void data.set(k, structuredClone(v)),
      deleteAll: async () => void data.clear(),
      setAlarm: async (t) => void (alarm = t),
      deleteAlarm: async () => void (alarm = null),
    },
  };
}

// In-memory Durable Object namespace: one instance per name.
function namespace(Class, env) {
  const objects = new Map();
  return {
    objects,
    idFromName: (n) => n,
    get(n) {
      if (!objects.has(n)) {
        const state = fakeState();
        objects.set(n, { state, object: new Class(state, env) });
      }
      return { fetch: (input, init) => objects.get(n).object.fetch(new Request(input, init)) };
    },
  };
}

function setup() {
  const env = { SLACK_CLIENT_ID: "111.222", SLACK_CLIENT_SECRET: "shh", SLACK_SIGNING_SECRET: SECRET, STATS_API_KEY: "stats-secret" };
  env.PAIRING_SESSION = namespace(PairingSession, env);
  env.WORKSPACE_RELAY = namespace(WorkspaceRelay, env);
  env.DOWNLOAD_STATS = namespace(DownloadStats, env);
  const pending = [];
  const ctx = { waitUntil: (p) => pending.push(p) };
  const call = async (path, init) => {
    const res = await worker.fetch(new Request(ORIGIN + path, init), env, ctx);
    await Promise.all(pending.splice(0));
    return res;
  };
  const post = (path, body, headers = {}) =>
    call(path, { method: "POST", body: JSON.stringify(body), headers: { "content-type": "application/json", ...headers } });
  return { env, call, post };
}

const nowSec = () => Math.floor(Date.now() / 1000);
const sign = (body, ts = nowSec(), secret = SECRET) => ({
  "x-slack-request-timestamp": String(ts),
  "x-slack-signature": "v0=" + createHmac("sha256", secret).update(`v0:${ts}:${body}`).digest("hex"),
});

test("slack signature: valid, forged, stale and missing", async () => {
  const body = '{"a":1}';
  const check = (h) => verifySlackSignature(SECRET, new Headers(h), body);
  assert.equal(await check(sign(body)), true);
  assert.equal(await check(sign(body, nowSec(), "wrong")), false);
  assert.equal(await check(sign(body + "x")), false);
  assert.equal(await check(sign(body, nowSec() - 301)), false);
  assert.equal(await check(sign(body, nowSec() + 301)), false);
  assert.equal(await check({}), false);
  assert.equal(await verifySlackSignature("", new Headers(sign(body, nowSec(), "x")), body), false);
});

test("url_verification is answered only when signed", async () => {
  const { call } = setup();
  const body = JSON.stringify({ type: "url_verification", challenge: "abc" });
  const ok = await call("/slack/events", { method: "POST", body, headers: sign(body) });
  assert.deepEqual(await ok.json(), { challenge: "abc" });
  const bad = await call("/slack/events", { method: "POST", body, headers: sign(body, nowSec(), "no") });
  assert.equal(bad.status, 401);
});

test("escaping and constant-time comparison", () => {
  assert.equal(escapeHtml(`<img src=x onerror="a">&'`), "&lt;img src=x onerror=&quot;a&quot;&gt;&amp;&#39;");
  assert.equal(safeEqual("abc", "abc"), true);
  assert.equal(safeEqual("abc", "abd"), false);
  assert.equal(safeEqual("abc", "abcd"), false);
  assert.equal(safeEqual(undefined, undefined), false);
});

test("the entry module exports only what the Workers runtime accepts", () => {
  assert.deepEqual(Object.keys(entry).sort(), ["DownloadStats", "PairingSession", "WorkspaceRelay", "default"]);
});

/** Slack's side of the sign-in: the code exchange and `users.info`. */
function mockSlack(t, user = { is_admin: true }) {
  t.mock.method(globalThis, "fetch", async (url, init) => {
    const u = new URL(url);
    if (u.pathname === "/api/users.info") {
      assert.equal(u.searchParams.get("user"), "U0000001");
      assert.equal(init.headers.authorization, "Bearer xoxb-FAKE");
      return Response.json({ ok: true, user });
    }
    assert.equal(u.href, "https://slack.com/api/oauth.v2.access");
    assert.equal(new URLSearchParams(init.body).get("code"), "the-code");
    return Response.json({
      ok: true, access_token: "xoxb-FAKE", bot_user_id: "UBOT",
      team: { id: "T0000001", name: "Acme <script>" }, authed_user: { id: "U0000001" },
    });
  });
}

/** Start a pairing and approve it in "Slack". */
async function approve({ call, post }) {
  const start = await (await post("/pair/start", {})).json();
  const page = await call(`/slack/callback?code=the-code&state=${start.state}`);
  const html = await page.text();
  const code = /id="code">([A-Z2-9]{3}-[A-Z2-9]{3})</.exec(html)?.[1];
  const claim = (extra = {}, secret = start.claim_secret) =>
    post("/pair/claim", { state: start.state, claim_secret: secret, ...extra });
  return { start, page, html, code, claim };
}

const workspaceData = (env) => [...(env.WORKSPACE_RELAY.objects.get("T0000001")?.state.data.entries() ?? [])];

test("pairing: start, redirect, callback, confirm, claim once", async (t) => {
  const s = setup();
  const { env, call, post } = s;
  mockSlack(t);
  const start = await (await post("/pair/start", {})).json();
  assert.match(start.state, /^[0-9a-f]{64}$/);
  assert.equal(start.authorize_url, `${ORIGIN}/oauth/start?state=${start.state}`);
  assert.equal(start.expires_in, 300);
  const redirect = await call(`/oauth/start?state=${start.state}`);
  assert.equal(redirect.status, 302);
  const to = new URL(redirect.headers.get("location"));
  assert.equal(to.origin + to.pathname, "https://slack.com/oauth/v2/authorize");
  assert.equal(to.searchParams.get("redirect_uri"), `${ORIGIN}/slack/callback`);
  for (const scope of ["channels:manage", "channels:join", "groups:write", "users:read", "commands"]) {
    assert.ok(to.searchParams.get("scope").split(",").includes(scope), scope);
  }

  const { page, html, code, claim, start: started } = await approve(s);
  assert.equal(page.status, 200);
  assert.match(code, /^[A-Z2-9]{3}-[A-Z2-9]{3}$/);
  assert.doesNotMatch(code, /[01IO]/);
  assert.ok(html.includes("Acme &lt;script&gt;") && !html.includes("Acme <script>") && !html.includes("xoxb-FAKE"), html);
  assert.ok(html.includes("Copy Code") && html.includes("#7C5CFF"));
  const nonce = /<script nonce="([0-9a-f]+)">/.exec(html)[1];
  assert.ok(page.headers.get("content-security-policy").includes(`'nonce-${nonce}'`));
  // A second callback with the same state is refused.
  assert.equal((await call(`/slack/callback?code=the-code&state=${started.state}`)).status, 400);

  // Approval alone registers nothing and hands out no token.
  assert.deepEqual(await (await claim()).json(), { status: "awaiting_code", team_name: "Acme <script>" });
  assert.deepEqual(workspaceData(env), []);
  assert.equal((await claim({ confirm_code: code }, "0".repeat(64))).status, 403);
  const wrong = await claim({ confirm_code: "AAA-AAA" });
  assert.equal(wrong.status, 403);
  assert.deepEqual(await wrong.json(), { error: "invalid_code", attempts_remaining: 4 });
  assert.deepEqual(workspaceData(env), []);

  // Typed loosely, as people do.
  const ready = await (await claim({ confirm_code: ` ${code.toLowerCase().replace("-", " ")} ` })).json();
  assert.equal(ready.status, "ready");
  assert.equal(ready.bot_token, "xoxb-FAKE");
  assert.equal(ready.authed_user_id, "U0000001");
  assert.match(ready.relay_token, /^[0-9a-f]{64}$/);
  for (const hidden of ["claim_secret_hash", "confirm_code_hash", "attempts", "expires_at"]) assert.ok(!(hidden in ready), hidden);
  assert.equal(env.PAIRING_SESSION.objects.get(started.state).state.data.size, 0, "burned");
  assert.equal((await claim({ confirm_code: code })).status, 404);
  assert.deepEqual(workspaceData(env), [["relay_token_hash", await sha256Hex(ready.relay_token)]]);
});

test("pairing: five wrong codes burn it, even sent in parallel", async (t) => {
  const s = setup();
  mockSlack(t);
  const { code, claim } = await approve(s);
  const guesses = await Promise.all(Array.from({ length: 20 }, () => claim({ confirm_code: "AAAAAA" })));
  assert.equal(guesses.filter((r) => r.status === 403).length, 5);
  assert.equal(guesses.filter((r) => r.status === 404).length, 15);
  assert.equal((await claim({ confirm_code: code })).status, 404);
  assert.deepEqual(workspaceData(s.env), []);
});

test("pairing: non-admins are refused and nothing is kept", async (t) => {
  const s = setup();
  mockSlack(t, { is_admin: false, is_owner: false });
  const { page, html, claim, start } = await approve(s);
  assert.equal(page.status, 400);
  assert.ok(html.includes("Only a Slack workspace admin or owner can connect Memnos."));
  const stored = JSON.stringify([...s.env.PAIRING_SESSION.objects.get(start.state).state.data.values()]);
  assert.ok(!stored.includes("xoxb-FAKE") && !stored.includes("relay_token"), stored);
  assert.deepEqual(await (await claim()).json(), { status: "error", error: "not_admin" });
  assert.deepEqual(workspaceData(s.env), []);
});

test("pairing: non-string fields are rejected", async () => {
  const { post } = setup();
  const hex = "a".repeat(64);
  for (const body of [{ state: [hex], claim_secret: hex }, { state: hex, claim_secret: [hex] },
    { state: hex, claim_secret: hex, confirm_code: ["ABCDEF"] }]) {
    assert.equal((await post("/pair/claim", body)).status, 400);
  }
});

test("pairing: cancel in Slack, bad state, expiry", async () => {
  const { env, call, post } = setup();
  const start = await (await post("/pair/start", {})).json();
  const page = await call(`/slack/callback?error=access_denied&state=${start.state}`);
  assert.match(await page.text(), /Slack connection cancelled/);
  const claim = await (await post("/pair/claim", { state: start.state, claim_secret: start.claim_secret })).json();
  assert.deepEqual(claim, { status: "error", error: "access_denied" });
  assert.equal((await call(`/oauth/start?state=${start.state}`)).status, 400);
  assert.equal((await call("/oauth/start?state=zz")).status, 400);
  const unknown = "a".repeat(64);
  assert.equal((await post("/pair/claim", { state: unknown, claim_secret: unknown })).status, 404);
  assert.equal(env.PAIRING_SESSION.objects.get(unknown).state.data.size, 0, "claim creates nothing");

  const old = await (await post("/pair/start", {})).json();
  const { state, object } = env.PAIRING_SESSION.objects.get(old.state);
  assert.ok(state.alarm > Date.now());
  state.data.get("pairing").expires_at = Date.now() - 1;
  assert.equal((await call(`/oauth/start?state=${old.state}`)).status, 400);
  await object.alarm();
  assert.equal(state.data.size, 0);
});

test("relay: auth, forwarding, slash commands and disconnect", async () => {
  const { env, call, post } = setup();
  env.WORKSPACE_RELAY.get("T1");
  const { state, object } = env.WORKSPACE_RELAY.objects.get("T1");
  await state.storage.put("relay_token_hash", await sha256Hex("tok"));
  const auth = (t) => ({ authorization: `Bearer ${t}`, "x-slack-team-id": "T1", upgrade: "websocket" });

  assert.equal((await call("/connect", { headers: auth("nope") })).status, 401);
  assert.equal((await call("/connect", { headers: { upgrade: "websocket" } })).status, 401);
  assert.equal((await post("/disconnect", {}, auth("nope"))).status, 401);

  const form = new URLSearchParams({ team_id: "T1", user_id: "U1", text: "status", command: "/memnos" }).toString();
  const offline = await call("/slack/commands", { method: "POST", body: form, headers: sign(form) });
  assert.match((await offline.json()).text, /Memnos is disconnected/);

  const sent = [];
  let closed = null;
  state.sockets.push({ readyState: 1, send: (m) => sent.push(JSON.parse(m)), close: (c) => (closed = c) });

  const online = await call("/slack/commands", { method: "POST", body: form, headers: sign(form) });
  assert.equal(online.status, 200);
  assert.equal(await online.text(), "");
  assert.equal(sent[0].type, "slash_commands");
  assert.equal(sent[0].payload.text, "status");
  assert.ok(sent[0].envelope_id);

  const event = JSON.stringify({ type: "event_callback", team_id: "T1", event: { type: "app_mention" } });
  assert.equal((await call("/slack/events", { method: "POST", body: event, headers: sign(event) })).status, 200);
  assert.equal(sent[1].type, "events_api");
  assert.equal(sent[1].payload.event.type, "app_mention");

  object.webSocketMessage(state.sockets[0], '{"type":"ping"}');
  assert.deepEqual(sent[2], { type: "pong" });
  assert.equal(state.data.size, 1, "nothing but the token hash is stored");

  assert.deepEqual(await (await post("/disconnect", {}, auth("tok"))).json(), { ok: true });
  assert.equal(state.data.size, 0);
  assert.equal(closed, 1000);
});

test("healthz and unknown routes", async () => {
  const { call } = setup();
  assert.deepEqual(await (await call("/healthz")).json(), { ok: true, service: "memnos-slack-relay" });
  assert.equal((await call("/nope")).status, 404);
});

test("download redirector skips incomplete release, records country/os stats, and protects /stats/downloads", async (t) => {
  t.mock.method(globalThis, "fetch", async (url) => {
    const s = String(url);
    if (s.endsWith("/releases/latest")) {
      return new Response(null, { status: 302, headers: { location: "https://github.com/thameema/memnos/releases/tag/v0.3.4" } });
    }
    if (s.includes("/v0.3.4/")) {
      // Simulate v0.3.4 still uploading
      return new Response(null, { status: 404 });
    }
    return Response.json([
      { tag_name: "v0.3.4", draft: false, prerelease: false, assets: [] },
      {
        tag_name: "v0.3.3",
        draft: false,
        prerelease: false,
        assets: [
          { name: "MEMNOS-0.3.3-darwin-arm64.dmg", browser_download_url: "https://github.com/thameema/memnos/releases/download/v0.3.3/MEMNOS-0.3.3-darwin-arm64.dmg" },
          { name: "memnos-0.3.3-linux-amd64.deb", browser_download_url: "https://github.com/thameema/memnos/releases/download/v0.3.3/memnos-0.3.3-linux-amd64.deb" },
        ],
      },
    ]);
  });
  const { call } = setup();
  const res = await call("/download/macos?src=hero");
  assert.equal(res.status, 302);
  assert.equal(res.headers.get("location"), "https://github.com/thameema/memnos/releases/download/v0.3.3/MEMNOS-0.3.3-darwin-arm64.dmg");

  // HEAD does not increment stats
  const head = await call("/download/linux?src=readme", { method: "HEAD" });
  assert.equal(head.status, 302);

  // /stats/downloads requires STATS_API_KEY
  assert.equal((await call("/stats/downloads")).status, 401);
  assert.equal((await call("/stats/downloads", { headers: { authorization: "Bearer wrong" } })).status, 401);

  const statsRes = await call("/stats/downloads", { headers: { authorization: "Bearer stats-secret" } });
  assert.equal(statsRes.status, 200);
  const stats = await statsRes.json();
  assert.equal(stats.total, 1);
  assert.equal(stats.by_platform.macos, 1);
  assert.equal(stats.by_version["v0.3.3"], 1);
  assert.equal(stats.by_source.hero, 1);
  assert.equal(stats.by_country.XX, 1);
});
