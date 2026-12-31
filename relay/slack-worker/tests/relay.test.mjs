import { test } from "node:test";
import assert from "node:assert/strict";
import { createHmac } from "node:crypto";
import worker, { PairingSession, WorkspaceRelay, verifySlackSignature, sha256Hex, escapeHtml, safeEqual } from "../src/index.js";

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
  const env = { SLACK_CLIENT_ID: "111.222", SLACK_CLIENT_SECRET: "shh", SLACK_SIGNING_SECRET: SECRET };
  env.PAIRING_SESSION = namespace(PairingSession, env);
  env.WORKSPACE_RELAY = namespace(WorkspaceRelay, env);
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

test("pairing: start, redirect, callback, claim once", async (t) => {
  const { env, call, post } = setup();
  const start = await (await post("/pair/start", {})).json();
  assert.match(start.state, /^[0-9a-f]{64}$/);
  assert.match(start.claim_secret, /^[0-9a-f]{64}$/);
  assert.equal(start.authorize_url, `${ORIGIN}/oauth/start?state=${start.state}`);
  assert.equal(start.expires_in, 300);
  const claim = (secret = start.claim_secret) => post("/pair/claim", { state: start.state, claim_secret: secret });

  const redirect = await call(`/oauth/start?state=${start.state}`);
  assert.equal(redirect.status, 302);
  const to = new URL(redirect.headers.get("location"));
  assert.equal(to.origin + to.pathname, "https://slack.com/oauth/v2/authorize");
  assert.equal(to.searchParams.get("client_id"), "111.222");
  assert.equal(to.searchParams.get("redirect_uri"), `${ORIGIN}/slack/callback`);
  for (const s of ["channels:manage", "channels:join", "groups:write", "commands"]) {
    assert.ok(to.searchParams.get("scope").split(",").includes(s), s);
  }

  assert.deepEqual(await (await claim()).json(), { status: "pending" });
  assert.equal((await claim("0".repeat(64))).status, 403);

  t.mock.method(globalThis, "fetch", async (url, init) => {
    assert.equal(String(url), "https://slack.com/api/oauth.v2.access");
    assert.equal(new URLSearchParams(init.body).get("code"), "the-code");
    return Response.json({
      ok: true, access_token: "xoxb-FAKE", bot_user_id: "UBOT",
      team: { id: "T0000001", name: "Acme <script>" }, authed_user: { id: "U0000001" },
    });
  });
  const page = await call(`/slack/callback?code=the-code&state=${start.state}`);
  const html = await page.text();
  assert.equal(page.status, 200);
  assert.ok(html.includes("Acme &lt;script&gt;") && !html.includes("<script>") && !html.includes("xoxb-FAKE"), html);
  assert.ok(html.includes("#7C5CFF") && html.includes("#EC4899"), "brand logo");
  // A second callback with the same state is refused.
  assert.equal((await call(`/slack/callback?code=the-code&state=${start.state}`)).status, 400);

  // A wrong secret burns nothing.
  assert.equal((await claim("0".repeat(64))).status, 403);
  const ready = await (await claim()).json();
  assert.equal(ready.status, "ready");
  assert.equal(ready.bot_token, "xoxb-FAKE");
  assert.equal(ready.authed_user_id, "U0000001");
  assert.match(ready.relay_token, /^[0-9a-f]{64}$/);
  assert.equal(env.PAIRING_SESSION.objects.get(start.state).state.data.size, 0, "burned");
  assert.equal((await claim()).status, 404);
  // The workspace keeps the hash only.
  const stored = [...env.WORKSPACE_RELAY.objects.get("T0000001").state.data.entries()];
  assert.deepEqual(stored, [["relay_token_hash", await sha256Hex(ready.relay_token)]]);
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
