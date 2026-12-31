//! Slack mobile bridge (`memnos slack`), over Socket Mode or the one-click relay: outbound only, no open ports.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use deadpool_postgres::Pool;
use tokio::sync::watch;

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{self, Message};

pub const APP_TOKEN_SECRET: &str = "slack_app_token";
pub const BOT_TOKEN_SECRET: &str = "slack_bot_token";
pub const RELAY_TOKEN_SECRET: &str = "slack_relay_token";
pub const DEFAULT_RELAY_URL: &str = "https://relay.memnos.net";
pub const RELAY_URL_ENV: &str = "MEMNOS_SLACK_RELAY_URL";
const PAIR_TTL: Duration = Duration::from_secs(300);
/// Most `#channels` one sync handles.
const MAX_SYNC_CHANNELS: usize = 100;
/// Memnos session the bridge publishes and subscribes as.
const SESSION: &str = "slack-bridge";
const SLACK_API: &str = "https://slack.com/api";
const MAX_REPLY_CHARS: usize = 3500;
const POLL_LIMIT: usize = 100;
const HEARTBEAT_EVERY: Duration = Duration::from_secs(600);
const DENY_COOLDOWN: Duration = Duration::from_secs(300);

// ---------------------------------------------------------------- config

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SlackTransportMode {
    /// The user's own Slack app, connected directly to Slack.
    #[default]
    SocketMode,
    /// The shared app, with events forwarded by the relay.
    Relay,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SlackBridgeConfig {
    pub enabled: bool,
    pub allowed_user_ids: Vec<String>,
    pub default_namespace: String,
    /// Slack channel ID -> `#topic` or `namespace/#topic`.
    pub channel_map: BTreeMap<String, String>,
    pub memnos_url: Option<String>,
    pub mode: SlackTransportMode,
    pub relay_url: Option<String>,
    pub team_id: Option<String>,
    pub team_name: Option<String>,
    /// Private channels memnos created: team ID -> `namespace/#channel` -> Slack channel ID.
    /// Outlives unsync and disconnect, so they are reused instead of duplicated.
    pub managed_channels: BTreeMap<String, BTreeMap<String, String>>,
}

impl Default for SlackBridgeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            allowed_user_ids: vec![],
            default_namespace: "proj:default".to_string(),
            channel_map: BTreeMap::new(),
            memnos_url: None,
            mode: SlackTransportMode::SocketMode,
            relay_url: None,
            team_id: None,
            team_name: None,
            managed_channels: BTreeMap::new(),
        }
    }
}

impl SlackBridgeConfig {
    /// What the next connection, maybe to another workspace, must not inherit.
    fn forget_workspace(&mut self) {
        self.enabled = false;
        self.mode = SlackTransportMode::SocketMode;
        self.relay_url = None;
        self.team_id = None;
        self.team_name = None;
        self.allowed_user_ids.clear();
        self.channel_map.clear();
    }

    pub fn path() -> PathBuf {
        crate::config::config_dir().join("slack.json")
    }

    /// A missing file is the default config; an unreadable or corrupt one is an error.
    pub fn load_from(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(s) => serde_json::from_str(&s).map_err(|e| format!("invalid {}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("cannot read {}: {e}", path.display())),
        }
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        let body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let mut open = std::fs::OpenOptions::new();
        open.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.mode(0o600);
        }
        let mut f = open.open(path).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // `mode` only applies on create; tighten a pre-existing file too.
            f.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|e| e.to_string())?;
        }
        f.write_all(body.as_bytes()).map_err(|e| e.to_string())
    }

    /// Fail-closed: an empty allowlist admits nobody.
    pub fn is_allowed(&self, user_id: &str) -> bool {
        !user_id.is_empty() && self.allowed_user_ids.iter().any(|u| u == user_id)
    }

    /// `(namespace, #channel)` for a mapped Slack channel.
    pub fn mapping(&self, slack_channel: &str) -> Option<(String, String)> {
        let target = self.channel_map.get(slack_channel)?;
        parse_channel_target(target, &self.default_namespace).ok()
    }
}

/// `#topic` (in the default namespace) or `namespace/#topic`.
pub fn parse_channel_target(target: &str, default_ns: &str) -> Result<(String, String), String> {
    let t = target.trim();
    let (ns, ch) = match t.rfind("/#") {
        Some(i) => (&t[..i], &t[i + 1..]),
        None => (default_ns, t),
    };
    if ns.is_empty() || !ch.starts_with('#') {
        return Err(format!("invalid channel target {t:?}: use #topic or namespace/#topic"));
    }
    let ch = crate::control::validate_channel(ch).map_err(|e| format!("{e:?}"))?;
    Ok((ns.to_string(), ch))
}

pub fn setup_hint(user: &str) -> String {
    format!("Not authorized. On the memnos host run `memnos slack allow {user}`, then retry.")
}

// ---------------------------------------------------------------- outbound text

/// Redaction first, so truncation can never split a secret into an unmatched prefix.
pub fn outbound_text(text: &str) -> String {
    let mut s = crate::redact::redact(text).0;
    if s.chars().count() > MAX_REPLY_CHARS {
        s = s.chars().take(MAX_REPLY_CHARS).collect::<String>() + "…";
    }
    // Slack control characters: stops stored text from pinging `<!channel>` and friends.
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

/// Unfurling would make Slack fetch (and expand) any URL found in stored memory.
pub fn post_body(channel: &str, thread_ts: Option<&str>, text: &str) -> Value {
    let mut body = json!({
        "channel": channel,
        "text": outbound_text(text),
        "unfurl_links": false,
        "unfurl_media": false,
    });
    if let Some(ts) = thread_ts.filter(|t| !t.is_empty()) {
        body["thread_ts"] = json!(ts);
    }
    body
}

// ---------------------------------------------------------------- Socket Mode protocol

#[derive(Debug, PartialEq)]
pub enum Envelope {
    Hello,
    Disconnect,
    Events { id: String, event: Value },
    Slash { id: String, payload: Value },
    /// Anything else; still ACKed if it carries an envelope id.
    Other { id: Option<String> },
}

pub fn parse_envelope(raw: &str) -> Envelope {
    let v: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    let id = v["envelope_id"].as_str().map(str::to_string);
    match (v["type"].as_str().unwrap_or(""), id) {
        ("hello", _) => Envelope::Hello,
        ("disconnect", _) => Envelope::Disconnect,
        ("events_api", Some(id)) => Envelope::Events {
            id,
            event: v["payload"]["event"].clone(),
        },
        ("slash_commands", Some(id)) => Envelope::Slash {
            id,
            payload: v["payload"].clone(),
        },
        (_, id) => Envelope::Other { id },
    }
}

pub fn ack_json(envelope_id: &str) -> String {
    json!({ "envelope_id": envelope_id }).to_string()
}

// ---------------------------------------------------------------- routing

#[derive(Debug, PartialEq)]
pub enum Action {
    Ignore,
    Deny { channel: String, thread_ts: String, user: String },
    /// `private` is true only for DMs, the one place recall may widen beyond the default namespace.
    Ask { channel: String, thread_ts: String, query: String, private: bool },
    Mirror { channel: String, thread_ts: String, user: String, text: String },
}

pub fn route_event(event: &Value, bot_user_id: &str, cfg: &SlackBridgeConfig) -> Action {
    let kind = event["type"].as_str().unwrap_or("");
    let user = event["user"].as_str().unwrap_or("");
    let subtype = event["subtype"].as_str();
    // Loop guard: never react to bots, edits, joins, or ourselves.
    if event.get("bot_id").is_some_and(|b| !b.is_null())
        || subtype.is_some_and(|s| s != "thread_broadcast" && s != "file_share")
        || user.is_empty()
        || user == bot_user_id
    {
        return Action::Ignore;
    }
    let channel = event["channel"].as_str().unwrap_or("").to_string();
    let thread_ts = event["thread_ts"]
        .as_str()
        .or_else(|| event["ts"].as_str())
        .unwrap_or("")
        .to_string();
    let text = event["text"].as_str().unwrap_or("");
    let mention = format!("<@{bot_user_id}>");
    let is_dm = kind == "message" && event["channel_type"] == "im";
    let is_ask = kind == "app_mention" || is_dm;
    // A mention in a channel also arrives as `message`; `app_mention` owns it.
    let is_mirror = !is_ask
        && kind == "message"
        && cfg.channel_map.contains_key(&channel)
        && !text.contains(&mention);
    if !is_ask && !is_mirror {
        return Action::Ignore;
    }
    if !cfg.is_allowed(user) {
        // Ordinary chatter from others in a mapped channel is dropped silently.
        return if is_ask {
            Action::Deny { channel, thread_ts, user: user.to_string() }
        } else {
            Action::Ignore
        };
    }
    let clean = unescape(text.replace(&mention, "").trim());
    if is_ask {
        Action::Ask { channel, thread_ts, query: clean, private: is_dm }
    } else if clean.is_empty() {
        Action::Ignore
    } else {
        Action::Mirror { channel, thread_ts, user: user.to_string(), text: clean }
    }
}

/// Whether a polled memnos message belongs in Slack.
pub fn should_mirror(msg: &Value, namespace: &str) -> bool {
    // `#topics` are global: a same-named channel in another namespace is not this mapping.
    msg["metadata"]["source"] != "slack"
        && msg["sender_session"] != SESSION
        && msg["origin_namespace"].as_str().map_or(true, |n| n == namespace)
}

#[derive(Debug, PartialEq)]
pub enum SlashCommand {
    Status,
    Remember(String),
    Ask(String),
    Channels,
    Help,
}

pub fn parse_slash(text: &str) -> SlashCommand {
    let t = unescape(text.trim());
    let (verb, rest) = t.split_once(char::is_whitespace).unwrap_or((t.as_str(), ""));
    let rest = rest.trim().to_string();
    match verb.to_ascii_lowercase().as_str() {
        "status" => SlashCommand::Status,
        "channels" => SlashCommand::Channels,
        "remember" if !rest.is_empty() => SlashCommand::Remember(rest),
        "ask" if !rest.is_empty() => SlashCommand::Ask(rest),
        _ => SlashCommand::Help,
    }
}

const HELP: &str = "*/memnos* commands\n\
`status` — server, agents online, channels\n\
`remember <text>` — save a memory\n\
`ask <question>` — search memory\n\
`channels` — Slack ↔ memnos mappings\n\
`help` — this message";

// ---------------------------------------------------------------- manifest

pub fn render_slack_app_manifest() -> String {
    r#"display_information:
  name: memnos
  description: Your agents' memory and channels, from your phone
features:
  app_home:
    messages_tab_enabled: true
    messages_tab_read_only_enabled: false
  bot_user:
    display_name: memnos
    always_online: false
  slash_commands:
    - command: /memnos
      description: Query memnos and your agents
      usage_hint: "status | ask <question> | remember <text> | channels | help"
      should_escape: false
oauth_config:
  scopes:
    bot:
      - app_mentions:read
      - channels:history
      - groups:history
      - im:history
      - im:read
      - chat:write
      - commands
      - users:read
      - channels:read
      - groups:read
      - channels:manage
      - channels:join
      - groups:write
settings:
  event_subscriptions:
    bot_events:
      - app_mention
      - message.channels
      - message.groups
      - message.im
  org_deploy_enabled: false
  socket_mode_enabled: true
  token_rotation_enabled: false
"#
    .to_string()
}

/// Slack's "create app from manifest" page, pre-filled.
pub fn render_slack_manifest_url() -> String {
    let mut url = String::from("https://api.slack.com/apps?new_app=1&manifest_yaml=");
    for b in render_slack_app_manifest().bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            url.push(b as char);
        } else {
            url.push_str(&format!("%{b:02X}"));
        }
    }
    url
}

// ---------------------------------------------------------------- channel names

/// Slack's channel-name alphabet: lowercase, digits, `_` and single `-`, 80 characters at most.
fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.to_lowercase().chars() {
        if c.is_alphanumeric() || c == '_' {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    clip(&out)
}

fn clip(name: &str) -> String {
    name.chars().take(80).collect::<String>().trim_matches('-').to_string()
}

/// The Slack name for a memnos channel, given every `(namespace, #channel)` being synced.
pub fn slack_channel_name_for(namespace: &str, channel: &str, all_targets: &[(String, String)]) -> String {
    let base = Some(slug(channel)).filter(|b| !b.is_empty()).unwrap_or_else(|| "channel".into());
    let others: Vec<&str> = all_targets
        .iter()
        .filter(|(ns, ch)| ns != namespace && slug(ch) == base)
        .map(|(ns, _)| ns.as_str())
        .collect();
    let short = |ns: &str| slug(ns.rsplit(':').next().unwrap_or(ns));
    let mut name = base.clone();
    if !others.is_empty() {
        let mine = short(namespace);
        let mine = if others.iter().any(|o| short(o) == mine) { slug(namespace) } else { mine };
        name = format!("{mine}-{base}");
    }
    // Never take over the workspace's own #general or #random.
    if base == "general" || base == "random" {
        name = format!("memnos-{name}");
    }
    clip(&name)
}

// ---------------------------------------------------------------- relay

/// An `https` base URL, or plain `http` on this machine only.
fn check_relay_url(raw: &str) -> Result<String, String> {
    let bad = || format!("invalid Slack relay URL {raw:?}: use https://host");
    let u = url::Url::parse(raw.trim()).map_err(|_| bad())?;
    let local = matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    let scheme_ok = u.scheme() == "https" || (u.scheme() == "http" && local);
    if !scheme_ok || !u.username().is_empty() || u.password().is_some() || u.query().is_some() || u.fragment().is_some() {
        return Err(bad());
    }
    Ok(u.as_str().trim_end_matches('/').to_string())
}

fn env_relay_url() -> Option<String> {
    std::env::var(RELAY_URL_ENV).ok().filter(|v| !v.trim().is_empty())
}

/// The relay a new pairing goes to.
fn pairing_relay_url(cfg: &SlackBridgeConfig) -> Result<String, String> {
    let url = env_relay_url().or_else(|| cfg.relay_url.clone());
    check_relay_url(url.as_deref().unwrap_or(DEFAULT_RELAY_URL))
}

/// The relay an established connection belongs to.
fn saved_relay_url(cfg: &SlackBridgeConfig) -> Result<String, String> {
    let url = cfg.relay_url.clone().or_else(env_relay_url);
    check_relay_url(url.as_deref().unwrap_or(DEFAULT_RELAY_URL))
}

fn relay_request(
    cfg: &SlackBridgeConfig,
    relay_token: &str,
) -> Result<tungstenite::handshake::client::Request, String> {
    let base = saved_relay_url(cfg)?;
    let team = cfg.team_id.as_deref().ok_or("no Slack workspace saved: connect Slack again")?;
    // https -> wss, http -> ws.
    let mut req = format!("ws{}/connect", base.trim_start_matches("http"))
        .into_client_request()
        .map_err(|e| e.to_string())?;
    let header = |v: String| v.parse().map_err(|_| "invalid relay credentials".to_string());
    req.headers_mut().insert("Authorization", header(format!("Bearer {relay_token}"))?);
    req.headers_mut().insert("X-Slack-Team-Id", header(team.to_string())?);
    Ok(req)
}

/// Best effort: the relay forgets this workspace's token.
async fn relay_forget(relay_url: &str, relay_token: &str, team_id: &str) {
    let sent = http()
        .post(format!("{relay_url}/disconnect"))
        .timeout(Duration::from_secs(10))
        .bearer_auth(relay_token)
        .header("X-Slack-Team-Id", team_id)
        .send()
        .await;
    if let Err(e) = sent {
        eprintln!("[slack] relay disconnect: {}", red(e.without_url()));
    }
}

/// What `relay_forget` needs, read under the admin lock and sent after it is released.
async fn relay_credential(pool: &Pool, cfg: &SlackBridgeConfig) -> Result<Option<(String, String, String)>, ApiError> {
    if cfg.mode != SlackTransportMode::Relay {
        return Ok(None);
    }
    let token = vault_get(pool, RELAY_TOKEN_SECRET).await?;
    Ok(match (saved_relay_url(cfg), token, &cfg.team_id) {
        (Ok(url), Some(token), Some(team)) => Some((url, token, team.clone())),
        _ => None,
    })
}

// ---------------------------------------------------------------- one-click pairing

#[derive(Debug, Clone)]
struct PendingPair {
    state: String,
    claim_secret: String,
    relay_url: String,
    started_at: Instant,
}

impl SlackBridgeHandle {
    fn pending(&self) -> std::sync::MutexGuard<'_, Option<PendingPair>> {
        self.pending_pair.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The relay is called without the admin lock; a stop or disconnect meanwhile wins.
async fn oauth_start(handle: &SlackBridgeHandle, relay_url: String) -> Result<Value, ApiError> {
    let cancels = handle.cancels.load(Ordering::SeqCst);
    let unreachable = |e: reqwest::Error| (502, format!("cannot reach the Slack relay: {}", e.without_url()));
    let v: Value = http()
        .post(format!("{relay_url}/pair/start"))
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(unreachable)?
        .json()
        .await
        .map_err(unreachable)?;
    let field = |k: &str| v[k].as_str().unwrap_or("").to_string();
    let (state, claim_secret, authorize_url) = (field("state"), field("claim_secret"), field("authorize_url"));
    // The link is opened in a browser, so it must stay on the relay that was asked.
    if state.is_empty() || claim_secret.is_empty() || !authorize_url.starts_with(&format!("{relay_url}/oauth/start?")) {
        return Err((502, "the Slack relay sent an unexpected answer".into()));
    }
    let _admin = handle.admin.lock().await;
    if handle.cancels.load(Ordering::SeqCst) != cancels {
        return Err((409, "cancelled: Slack was stopped or disconnected meanwhile".into()));
    }
    *handle.pending() = Some(PendingPair { state: state.clone(), claim_secret, relay_url, started_at: Instant::now() });
    Ok(json!({ "authorize_url": authorize_url, "state": state, "expires_in": v["expires_in"] }))
}

/// The 6-character code from the relay's success page, however it was typed.
fn normalize_code(raw: &str) -> Option<String> {
    let code: String = raw.chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_ascii_uppercase();
    (code.len() == 6).then_some(code)
}

/// Ask the relay about the pending pairing. Without a `code` this only reports progress;
/// with the right one it returns the tokens (once). `Err` is an answer for the UI.
async fn claim_pair(handle: &SlackBridgeHandle, code: Option<&str>) -> Result<(PendingPair, Value), Value> {
    let Some(p) = handle.pending().clone() else {
        return Err(json!({ "status": "idle" }));
    };
    let fail = |error: &str| {
        let mut pending = handle.pending();
        if pending.as_ref().is_some_and(|q| q.state == p.state) {
            *pending = None;
        }
        json!({ "status": "error", "error": error })
    };
    const EXPIRED: &str = "the sign-in expired, press Connect with Slack again";
    if p.started_at.elapsed() > PAIR_TTL {
        return Err(fail(EXPIRED));
    }
    let wait = || json!({ "status": "pending" });
    let mut body = json!({ "state": p.state, "claim_secret": p.claim_secret });
    if let Some(code) = code {
        body["confirm_code"] = json!(code);
    }
    let sent = http()
        .post(format!("{}/pair/claim", p.relay_url))
        .timeout(Duration::from_secs(15))
        .json(&body)
        .send()
        .await;
    let Ok(resp) = sent else { return Err(wait()) };
    let http_status = resp.status().as_u16();
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    if v["error"] == "invalid_code" {
        let left = v["attempts_remaining"].as_u64().unwrap_or(0);
        return Err(match left {
            0 => fail("too many wrong codes, press Connect with Slack again"),
            _ => json!({ "status": "invalid_code", "attempts_remaining": left }),
        });
    }
    if matches!(http_status, 400 | 403 | 404) {
        return Err(fail(EXPIRED));
    }
    match v["status"].as_str() {
        Some("ready") => Ok((p, v)),
        Some("awaiting_code") => Err(json!({ "status": "awaiting_code", "team_name": v["team_name"] })),
        Some("error") if v["error"] == "not_admin" => {
            Err(fail("Only a Slack workspace admin or owner can connect Memnos."))
        }
        Some("error") => Err(fail(&red(v["error"].as_str().unwrap_or("Slack sign-in failed")))),
        _ => Err(wait()),
    }
}

/// Fold a finished pairing into the config.
fn apply_pairing(mut cfg: SlackBridgeConfig, relay_url: &str, v: &Value) -> Result<SlackBridgeConfig, String> {
    let team = v["team_id"].as_str().filter(|t| valid_id(t, &['T', 'E'])).ok_or("the relay sent no Slack workspace")?;
    // Member and channel IDs mean nothing in another workspace.
    if cfg.team_id.as_deref().is_some_and(|old| old != team) {
        cfg.allowed_user_ids.clear();
        cfg.channel_map.clear();
    }
    if let Some(user) = v["authed_user_id"].as_str().filter(|u| valid_id(u, &['U', 'W'])) {
        if !cfg.is_allowed(user) {
            cfg.allowed_user_ids.push(user.to_string());
        }
    }
    cfg.mode = SlackTransportMode::Relay;
    cfg.relay_url = Some(relay_url.to_string());
    cfg.team_id = Some(team.to_string());
    cfg.team_name = v["team_name"].as_str().map(str::to_string);
    cfg.enabled = true;
    cfg.memnos_url = None;
    Ok(cfg)
}

async fn oauth_poll(ctx: &ServerCtx<'_>) -> Result<Value, ApiError> {
    // A completion in flight burns the pairing: a poll beside it would read that as expiry.
    let Ok(_one) = ctx.handle.poll_lock.try_lock() else {
        return Ok(json!({ "status": "pending" }));
    };
    Ok(match claim_pair(ctx.handle, None).await {
        Err(answer) => answer,
        // The relay hands out tokens only against a code.
        Ok(_) => json!({ "status": "error", "error": "the Slack relay sent an unexpected answer" }),
    })
}

/// Claim the pairing with the code the user pasted, then save and start.
async fn oauth_complete(ctx: &ServerCtx<'_>, body: &Value) -> Result<Value, ApiError> {
    let code = normalize_code(body["code"].as_str().unwrap_or(""))
        .ok_or((400, "enter the 6-character code shown in your browser".to_string()))?;
    let one = ctx.handle.poll_lock.lock().await;
    let (pair, v) = match claim_pair(ctx.handle, Some(&code)).await {
        Ok(ready) => ready,
        Err(answer) => return Ok(answer),
    };
    let (bot, relay) = (v["bot_token"].as_str().unwrap_or(""), v["relay_token"].as_str().unwrap_or(""));
    let cancelled = {
        let _admin = ctx.handle.admin.lock().await;
        let cancelled = ctx.handle.pending().as_ref().map_or(true, |p| p.state != pair.state);
        if !cancelled {
            *ctx.handle.pending() = None;
            if !bot.starts_with("xoxb-") || relay.is_empty() {
                return Ok(json!({ "status": "error", "error": "the relay sent no Slack token" }));
            }
            let path = SlackBridgeConfig::path();
            let cfg = SlackBridgeConfig::load_from(&path).map_err(internal)?;
            let cfg = apply_pairing(cfg, &pair.relay_url, &v).map_err(|e| (502, e))?;
            vault_set(ctx.pool, BOT_TOKEN_SECRET, bot).await?;
            vault_set(ctx.pool, RELAY_TOKEN_SECRET, relay).await?;
            // An older app-level token belongs to a different Slack app.
            let c = ctx.pool.get().await.map_err(internal)?;
            crate::vault::Vault::delete(&c, APP_TOKEN_SECRET).await.map_err(internal)?;
            cfg.save_to(&path).map_err(internal)?;
            if let Err((_, e)) = start_in_server(ctx, cfg).await {
                ctx.handle.stop().await;
                record_error(&ctx.handle.state, &e);
            }
        }
        cancelled
    };
    drop(one);
    if cancelled {
        relay_forget(&pair.relay_url, relay, v["team_id"].as_str().unwrap_or("")).await;
        return Ok(json!({ "status": "idle" }));
    }
    let workspace = discover_slack_workspace(bot).await.unwrap_or(Value::Null);
    Ok(json!({
        "status": "connected", "slack": status(ctx).await?,
        "workspace": workspace, "authed_user_id": v["authed_user_id"],
    }))
}

// ---------------------------------------------------------------- channel sync

/// Validated, de-duplicated `(namespace, #channel)` pairs from a sync request.
pub fn parse_sync_targets(body: &Value) -> Result<Vec<(String, String)>, String> {
    let list = body["channels"].as_array().ok_or("channels must be a list")?;
    if list.len() > MAX_SYNC_CHANNELS {
        return Err(format!("sync at most {MAX_SYNC_CHANNELS} channels"));
    }
    let mut out: Vec<(String, String)> = vec![];
    for item in list {
        let ns = item["namespace"].as_str().unwrap_or("");
        let ch = item["channel"].as_str().unwrap_or("");
        if !valid_namespace(ns) {
            return Err(format!("invalid namespace {ns:?}"));
        }
        if !ch.starts_with('#') || ch.contains("/#") {
            return Err(format!("invalid channel {ch:?}: use #name"));
        }
        // No wildcards: every entry becomes one Slack channel.
        let ch = crate::control::validate_channel_opts(ch, false).map_err(|e| format!("{e:?}"))?;
        let pair = (ns.to_string(), ch);
        if !out.contains(&pair) {
            out.push(pair);
        }
    }
    Ok(out)
}

/// A Slack call that waits out a short rate limit.
async fn slack_patient(api: &str, method: &str, token: &str, body: Value) -> Result<Value, String> {
    for wait in [3, 10, 30] {
        match slack_call_at(api, method, token, body.clone()).await {
            Err(e) if e.ends_with(": ratelimited") => tokio::time::sleep(Duration::from_secs(wait)).await,
            other => return other,
        }
    }
    slack_call_at(api, method, token, body).await
}

#[derive(Debug, Default)]
struct SyncOutcome {
    channel_map: BTreeMap<String, String>,
    synced: Vec<Value>,
    warnings: Vec<String>,
}

const NEEDS_SCOPES: &str = "your Slack app is missing permissions to manage channels. Press Disconnect, then \
    Connect with Slack again (self-hosted app: update its manifest and reinstall it)";

/// Make Slack match `desired`. A target keeps the channels it is already mapped to, or else
/// gets back the private one memnos created for it in this workspace; otherwise a new private
/// channel, never some other existing one, whose members did not ask for this.
/// `managed` collects changes to that record (`None` drops an entry), filled even on failure.
/// `listed` is the workspace's non-archived channels; when `complete` is false an unlisted
/// mapped channel is assumed to still exist.
async fn sync_with_slack(
    api: &str,
    bot: &str,
    cfg: &SlackBridgeConfig,
    desired: &[(String, String)],
    listed: &[Value],
    complete: bool,
    team: &str,
    managed: &mut BTreeMap<String, Option<String>>,
) -> Result<SyncOutcome, String> {
    let mut out = SyncOutcome::default();
    let find = |id: &str| listed.iter().find(|c| c["id"] == id && c["is_archived"] != true);
    let fatal = |e: &str| e.ends_with(": missing_scope");
    for (ns, ch) in desired {
        let previous: Vec<String> = cfg
            .channel_map
            .keys()
            .filter(|id| cfg.mapping(id).is_some_and(|(n, c)| n == *ns && c == *ch))
            .cloned()
            .collect();
        let mut name = slack_channel_name_for(ns, ch, desired);
        let mut created = false;
        let mut ids: Vec<String> =
            previous.iter().filter(|id| !complete || find(id).is_some()).cloned().collect();
        let target = format!("{ns}/{ch}");
        if ids.is_empty() {
            if let Some(own) = cfg.managed_channels.get(team).and_then(|m| m.get(&target)) {
                // Still there and still private; an incomplete listing proves nothing.
                if find(own).map_or(!complete, |c| c["is_private"] == true) {
                    ids.push(own.clone());
                } else {
                    managed.insert(target.clone(), None);
                }
            }
        }
        if ids.is_empty() {
            let base = name.strip_prefix("memnos-").unwrap_or(&name).to_string();
            let short = slug(ns.rsplit(':').next().unwrap_or(ns));
            let mut candidates =
                vec![name.clone(), clip(&format!("memnos-{base}")), clip(&format!("memnos-{short}-{base}"))];
            candidates.dedup();
            let mut problem = "every candidate name is taken in Slack".to_string();
            for candidate in candidates {
                let body = json!({ "name": candidate, "is_private": true });
                match slack_patient(api, "conversations.create", bot, body).await {
                    Ok(v) => {
                        ids.extend(v["channel"]["id"].as_str().map(str::to_string));
                        managed.extend(ids.first().map(|id| (target.clone(), Some(id.clone()))));
                        name = candidate;
                        created = true;
                        break;
                    }
                    Err(e) if e.ends_with(": name_taken") => continue,
                    Err(e) if fatal(&e) => return Err(NEEDS_SCOPES.to_string()),
                    Err(e) => {
                        problem = red(e);
                        break;
                    }
                }
            }
            if ids.is_empty() {
                out.warnings.push(format!("{ch}: not synced: {problem}"));
            }
        }
        if ids.is_empty() {
            out.channel_map.extend(previous.iter().map(|id| (id.clone(), target.clone())));
            continue;
        }
        // An app without the newer scopes must still be able to keep, or drop, what it already mirrors.
        let abort = |e: &str| fatal(e) && previous.is_empty();
        for id in ids {
            // Only public channels can be joined; the bot is a member of private ones it made or sees.
            let public = find(&id).is_some_and(|c| c["is_private"] != true);
            if public {
                if let Err(e) = slack_patient(api, "conversations.join", bot, json!({ "channel": id })).await {
                    if abort(&e) {
                        return Err(NEEDS_SCOPES.to_string());
                    }
                    if !["already_in_channel", "is_archived", "method_not_supported_for_channel_type"]
                        .iter()
                        .any(|ok| e.ends_with(ok))
                    {
                        out.warnings.push(format!("{ch}: the bot could not join: {}", red(e)));
                    }
                }
            }
            let mut invited = 0;
            for user in &cfg.allowed_user_ids {
                let body = json!({ "channel": id, "users": user });
                match slack_patient(api, "conversations.invite", bot, body).await {
                    Ok(_) => invited += 1,
                    Err(e) if abort(&e) => return Err(NEEDS_SCOPES.to_string()),
                    Err(e) if ["already_in_channel", "cant_invite_self", "user_not_found"].iter().any(|ok| e.ends_with(ok)) => {}
                    Err(e) => out.warnings.push(format!("{ch}: could not invite {user}: {}", red(e))),
                }
            }
            // A kept channel may have been renamed in Slack since.
            let current = find(&id).and_then(|c| c["name"].as_str()).unwrap_or(&name);
            out.synced.push(json!({
                "namespace": ns, "channel": ch, "slack_channel_id": id,
                "slack_channel_name": current, "created": created, "invited": invited,
            }));
            out.channel_map.insert(id, target.clone());
        }
    }
    Ok(out)
}

fn record_managed(cfg: &mut SlackBridgeConfig, team: &str, changes: BTreeMap<String, Option<String>>) {
    for (target, id) in changes {
        let own = cfg.managed_channels.entry(team.to_string()).or_default();
        match id {
            Some(id) => own.insert(target, id),
            None => own.remove(&target),
        };
    }
}

/// Slack is called outside the admin lock, like `configure`.
async fn sync_channels(ctx: &ServerCtx<'_>, body: &Value) -> Result<Value, ApiError> {
    let desired = parse_sync_targets(body).map_err(|e| (400, e))?;
    let cancels = ctx.handle.cancels.load(Ordering::SeqCst);
    let path = SlackBridgeConfig::path();
    let load = || SlackBridgeConfig::load_from(&path).map_err(internal);
    let bot = vault_get(ctx.pool, BOT_TOKEN_SECRET).await?.ok_or((400, "connect Slack first".to_string()))?;
    let deadline = tokio::time::Instant::now() + DISCOVER_DEADLINE;
    let list = |types| {
        let bot = bot.clone();
        async move {
            let q = [("types", types), ("exclude_archived", "true")];
            slack_pages("conversations.list", &bot, "channels", &q, deadline).await
        }
    };
    let (mut listed, mut error) = list("public_channel,private_channel").await;
    let complete = error.is_none();
    if listed.is_empty() && error.is_some() {
        (listed, error) = list("public_channel").await;
        if listed.is_empty() {
            if let Some(e) = error {
                return Err((502, format!("cannot list Slack channels: {e}")));
            }
        }
    }
    let cfg = load()?;
    let team = match &cfg.team_id {
        Some(team) => team.clone(),
        None => {
            let auth = slack_call("auth.test", &bot, json!({})).await.map_err(|e| (502, red(e)))?;
            auth["team_id"].as_str().ok_or((502, "Slack named no workspace".to_string()))?.to_string()
        }
    };
    let mut managed = BTreeMap::new();
    let result =
        sync_with_slack(SLACK_API, &bot, &cfg, &desired, &listed, complete, &team, &mut managed).await;
    let out;
    {
        let _admin = ctx.handle.admin.lock().await;
        let mut cfg = load()?;
        // Saved first: a channel Slack already created must be remembered even if the sync failed.
        record_managed(&mut cfg, &team, managed);
        cfg.save_to(&path).map_err(internal)?;
        out = result.map_err(|e| (502, e))?;
        if ctx.handle.cancels.load(Ordering::SeqCst) != cancels {
            return Err((409, "cancelled: Slack was stopped or disconnected meanwhile".into()));
        }
        let mut channel_map = out.channel_map;
        if body["keep_unlisted"] == true {
            for (id, target) in &cfg.channel_map {
                channel_map.entry(id.clone()).or_insert_with(|| target.clone());
            }
        }
        cfg.channel_map = channel_map;
        cfg.save_to(&path).map_err(internal)?;
        // A restart re-grants the bridge's namespaces and resubscribes every channel.
        if cfg.enabled {
            if let Err((_, e)) = start_in_server(ctx, cfg).await {
                ctx.handle.stop().await;
                record_error(&ctx.handle.state, &e);
            }
        }
    }
    Ok(json!({ "status": status(ctx).await?, "synced": out.synced, "warnings": out.warnings }))
}

// ---------------------------------------------------------------- workspace discovery

/// Read methods take query arguments: Slack ignores a JSON body on them.
async fn slack_get(method: &str, token: &str, query: &[(&str, &str)]) -> Result<Value, String> {
    let v: Value = http()
        .get(format!("{SLACK_API}/{method}"))
        .bearer_auth(token)
        .query(query)
        .send()
        .await
        .map_err(|e| format!("slack {method}: transport: {}", e.without_url()))?
        .json()
        .await
        .map_err(|e| format!("slack {method}: transport: {}", e.without_url()))?;
    if v["ok"] == true {
        Ok(v)
    } else {
        Err(format!("slack {method}: {}", v["error"].as_str().unwrap_or("unknown error")))
    }
}

/// Longest discovery may take; the setup UI gives up on the whole request after 60s.
const DISCOVER_DEADLINE: Duration = Duration::from_secs(25);

/// Every item under `key` across all pages. A failed page keeps what came before it.
async fn slack_pages(
    method: &str,
    token: &str,
    key: &str,
    query: &[(&str, &str)],
    deadline: tokio::time::Instant,
) -> (Vec<Value>, Option<String>) {
    let (mut out, mut cursor) = (vec![], String::new());
    // shortcut: 25 pages (5000 items); add search-as-you-type for bigger workspaces.
    for _ in 0..25 {
        let mut q = query.to_vec();
        q.push(("limit", "200"));
        if !cursor.is_empty() {
            q.push(("cursor", &cursor));
        }
        let v = match tokio::time::timeout_at(deadline, slack_get(method, token, &q)).await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return (out, Some(red(e))),
            Err(_) => return (out, Some(format!("slack {method}: timed out"))),
        };
        out.extend(v[key].as_array().cloned().unwrap_or_default());
        cursor = v["response_metadata"]["next_cursor"].as_str().unwrap_or("").to_string();
        if cursor.is_empty() {
            break;
        }
    }
    (out, None)
}

/// Human, active members only.
pub fn parse_users(members: &[Value]) -> Vec<Value> {
    members
        .iter()
        .filter(|m| m["is_bot"] != true && m["deleted"] != true && m["id"] != "USLACKBOT")
        .filter_map(|m| {
            let id = m["id"].as_str()?;
            let name = m["name"].as_str().unwrap_or(id);
            let real = m["real_name"]
                .as_str()
                .or_else(|| m["profile"]["real_name"].as_str())
                .unwrap_or(name);
            Some(json!({"id": id, "name": name, "real_name": real,
                        "is_owner": m["is_owner"] == true, "is_admin": m["is_admin"] == true}))
        })
        .collect()
}

pub fn parse_channels(channels: &[Value]) -> Vec<Value> {
    channels
        .iter()
        .filter(|c| c["is_archived"] != true)
        .filter_map(|c| {
            Some(json!({"id": c["id"].as_str()?, "name": c["name"].as_str()?, "is_private": c["is_private"] == true}))
        })
        .collect()
}

/// Names for the setup UI. A missing scope yields an empty list and a warning, not a failure.
pub async fn discover_slack_workspace(bot_token: &str) -> Result<Value, String> {
    let deadline = tokio::time::Instant::now() + DISCOVER_DEADLINE;
    let auth = tokio::time::timeout_at(deadline, slack_call("auth.test", bot_token, json!({})))
        .await
        .map_err(|_| "slack auth.test: timed out".to_string())?
        .map_err(red)?;
    let mut warnings = vec![];
    let (users, err) = slack_pages("users.list", bot_token, "members", &[], deadline).await;
    warnings.extend(err);
    let list = |types| async move {
        let q = [("types", types), ("exclude_archived", "true")];
        slack_pages("conversations.list", bot_token, "channels", &q, deadline).await
    };
    let (mut channels, err) = list("public_channel,private_channel").await;
    if let Some(e) = err {
        warnings.push(format!("private channels may be missing: {e}"));
        // Nothing at all usually means no `groups:read`: public channels alone still work.
        if channels.is_empty() {
            let (public, err) = list("public_channel").await;
            channels = public;
            warnings.extend(err);
        }
    }
    let users = parse_users(&users);
    Ok(json!({
        "team_name": auth["team"], "bot_name": auth["user"], "bot_user_id": auth["user_id"],
        "users": users,
        "channels": parse_channels(&channels),
        "warnings": warnings,
    }))
}

// ---------------------------------------------------------------- in-server supervisor

#[derive(Debug, Clone, Default, Serialize)]
pub struct SlackBridgeRuntimeState {
    pub running: bool,
    pub connected: bool,
    pub bot_name: Option<String>,
    pub team_name: Option<String>,
    pub last_error: Option<String>,
}

pub type SharedState = Arc<Mutex<SlackBridgeRuntimeState>>;

fn update(state: &SharedState, f: impl FnOnce(&mut SlackBridgeRuntimeState)) {
    f(&mut state.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Error text on its way to a log or a client.
fn red(e: impl std::fmt::Display) -> String {
    crate::redact::redact(&e.to_string()).0
}

fn record_error(state: &SharedState, e: &str) {
    update(state, |s| s.last_error = Some(red(e)));
}

/// Database-wide "one bridge at a time": two servers overlap during a zero-downtime restart.
/// The lock lives as long as the returned connection, which is detached from the pool.
pub async fn try_bridge_lock(pool: &Pool) -> Result<Option<deadpool_postgres::ClientWrapper>, String> {
    let client = deadpool_postgres::Object::take(pool.get().await.map_err(|e| e.to_string())?);
    let row = client
        .query_one("SELECT pg_try_advisory_lock(hashtext('memnos.slack_bridge'))", &[])
        .await
        .map_err(|e| e.to_string())?;
    Ok(row.get::<_, bool>(0).then_some(client))
}

async fn stopped(mut rx: watch::Receiver<bool>) {
    // A dropped sender also means stop.
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

#[derive(Default)]
pub struct SlackBridgeHandle {
    pub state: SharedState,
    /// Held by everything that changes `slack.json`, the tokens or the running bridge.
    admin: tokio::sync::Mutex<()>,
    /// Counts stop/disconnect, so a `configure` overtaken by one is dropped.
    cancels: std::sync::atomic::AtomicU64,
    pending_pair: Mutex<Option<PendingPair>>,
    poll_lock: tokio::sync::Mutex<()>,
    task: tokio::sync::Mutex<Option<(watch::Sender<bool>, tokio::task::JoinHandle<()>)>>,
}

impl SlackBridgeHandle {
    pub fn snapshot(&self) -> SlackBridgeRuntimeState {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// (Re)start the supervised bridge.
    pub async fn start(&self, mut bridge: Bridge, pool: Pool) {
        let mut task = self.task.lock().await;
        stop_task(task.take()).await;
        bridge.state = self.state.clone();
        update(&self.state, |s| {
            // Names survive a restart; "connected" must be earned again.
            s.running = true;
            s.connected = false;
            s.last_error = None;
        });
        let (tx, rx) = watch::channel(false);
        let join = tokio::spawn(supervise(bridge, pool, rx));
        *task = Some((tx, join));
    }

    /// Server exit: cancels an in-flight `configure` and waits out any other admin action.
    pub async fn shutdown(&self) {
        self.cancels.fetch_add(1, Ordering::SeqCst);
        let _admin = self.admin.lock().await;
        self.stop().await;
    }

    pub async fn stop(&self) {
        let mut task = self.task.lock().await;
        stop_task(task.take()).await;
        update(&self.state, |s| {
            s.running = false;
            s.connected = false;
            s.last_error = None;
        });
    }
}

async fn stop_task(task: Option<(watch::Sender<bool>, tokio::task::JoinHandle<()>)>) {
    let Some((tx, mut join)) = task else { return };
    let _ = tx.send(true);
    if tokio::time::timeout(Duration::from_secs(5), &mut join).await.is_err() {
        join.abort();
        let _ = join.await;
    }
}

/// Resolves once the lock's connection stops answering: Postgres has then released the lock.
pub async fn lock_lost(lock: &deadpool_postgres::ClientWrapper) {
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let ping = tokio::time::timeout(Duration::from_secs(5), lock.simple_query("SELECT 1")).await;
        if !matches!(ping, Ok(Ok(_))) {
            return;
        }
    }
}

async fn supervise(bridge: Bridge, pool: Pool, rx: watch::Receiver<bool>) {
    let state = bridge.state.clone();
    let mut backoff = 2;
    loop {
        let lock = loop {
            match try_bridge_lock(&pool).await {
                Ok(Some(lock)) => break lock,
                Ok(None) => record_error(&state, "waiting for another running Slack bridge to stop"),
                Err(e) => record_error(&state, &e),
            }
            tokio::select! {
                _ = stopped(rx.clone()) => return,
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        };
        let shutdown = async {
            tokio::select! {
                _ = stopped(rx.clone()) => {}
                _ = lock_lost(&lock) => {}
            }
        };
        let error = match run_slack_bridge(bridge.clone(), shutdown).await {
            Ok(()) if *rx.borrow() => return,
            Ok(()) => "lost the database lock".to_string(),
            Err(e) => e,
        };
        eprintln!("[slack] {}; restarting in {backoff}s", red(&error));
        record_error(&state, &error);
        update(&state, |s| s.connected = false);
        drop(lock);
        tokio::select! {
            _ = stopped(rx.clone()) => return,
            _ = tokio::time::sleep(Duration::from_secs(backoff)) => {}
        }
        backoff = (backoff * 2).min(60);
    }
}

// ---------------------------------------------------------------- admin API

/// Scoped memnos identity of the in-server bridge; its grants are managed here.
const PRINCIPAL: &str = "slack-bridge-app";
const BRIDGE_TOKEN_SECRET: &str = "slack_bridge_memnos_token";

/// What the server lends the admin API.
pub struct ServerCtx<'a> {
    pub pool: &'a Pool,
    pub url: String,
    pub handle: &'a SlackBridgeHandle,
}

pub type ApiError = (u16, String);

fn internal(e: impl std::fmt::Display) -> ApiError {
    (500, e.to_string())
}

async fn vault_get(pool: &Pool, name: &str) -> Result<Option<String>, ApiError> {
    let c = pool.get().await.map_err(internal)?;
    crate::vault::Vault::get(&c, name).await.map_err(internal)
}

/// A server that never ran `memnos setup` has no vault key yet: create one, as setup does.
async fn ensure_vault_key(c: &deadpool_postgres::Client) -> Result<(), ApiError> {
    let path = crate::config::config_path();
    // Refuse to rewrite a config we cannot read, or to replace the key of an existing vault.
    if let Ok(raw) = std::fs::read_to_string(&path) {
        serde_json::from_str::<crate::config::Config>(&raw)
            .map_err(|e| internal(format!("invalid {}: {e}", path.display())))?;
    }
    let mut cfg = crate::config::load_config();
    if std::env::var("MEMNOS_SECRET_KEY").is_ok_and(|k| !k.trim().is_empty())
        || !crate::vault::Vault::list(c).await.map_err(internal)?.is_empty()
    {
        return Ok(());
    }
    let key = crate::vault::Vault::keygen();
    cfg.secret_key = Some(key.clone());
    crate::config::save_config(&cfg).map_err(internal)?;
    std::env::set_var("MEMNOS_SECRET_KEY", key);
    Ok(())
}

async fn vault_set(pool: &Pool, name: &str, value: &str) -> Result<(), ApiError> {
    let c = pool.get().await.map_err(internal)?;
    ensure_vault_key(&c).await?;
    crate::vault::Vault::set(&c, name, value, Some("Slack bridge")).await.map_err(internal)
}

/// Grant the bridge exactly the configured namespaces and hand back its token.
async fn bridge_token(pool: &Pool, cfg: &SlackBridgeConfig) -> Result<String, ApiError> {
    use crate::control::Control;
    let mut namespaces = BTreeSet::from([cfg.default_namespace.clone()]);
    namespaces.extend(cfg.channel_map.keys().filter_map(|id| cfg.mapping(id)).map(|(ns, _)| ns));
    // `slack.json` may have been written by the CLI, so check again before granting.
    if !namespaces.iter().all(|n| valid_namespace(n)) {
        return Err((400, "wildcard and secret namespaces are not allowed for the Slack bridge".into()));
    }
    let pid = Control::create_principal(pool, PRINCIPAL, "agent").await.map_err(|e| internal(format!("{e:?}")))?;
    let keep: Vec<&String> = namespaces.iter().collect();
    pool.get()
        .await
        .map_err(internal)?
        .execute("DELETE FROM memnos_control.grants WHERE principal_id=$1 AND namespace <> ALL($2)", &[&pid, &keep])
        .await
        .map_err(internal)?;
    for ns in &namespaces {
        Control::grant(pool, pid, ns, true, true).await.map_err(|e| internal(format!("{e:?}")))?;
    }
    if let Some(t) = vault_get(pool, BRIDGE_TOKEN_SECRET).await? {
        if Control::authenticate(pool, &t).await.ok().flatten() == Some(pid) {
            return Ok(t);
        }
    }
    let t = Control::mint_token(pool, pid, Some("Slack bridge"), None)
        .await
        .map_err(|e| internal(format!("{e:?}")))?;
    vault_set(pool, BRIDGE_TOKEN_SECRET, &t).await?;
    Ok(t)
}

async fn start_in_server(ctx: &ServerCtx<'_>, cfg: SlackBridgeConfig) -> Result<(), ApiError> {
    let (secret, missing) = match cfg.mode {
        SlackTransportMode::SocketMode => (APP_TOKEN_SECRET, "add both Slack tokens (Bot and App-Level) first"),
        SlackTransportMode::Relay => (RELAY_TOKEN_SECRET, "connect with Slack first"),
    };
    let app_token = vault_get(ctx.pool, secret).await?;
    let bot_token = vault_get(ctx.pool, BOT_TOKEN_SECRET).await?;
    let (Some(app_token), Some(bot_token)) = (app_token, bot_token) else {
        return Err((400, missing.into()));
    };
    if cfg.allowed_user_ids.is_empty() {
        return Err((400, "choose at least one allowed Slack user first".into()));
    }
    let memnos_token = bridge_token(ctx.pool, &cfg).await?;
    let bridge = Bridge {
        cfg,
        memnos_url: ctx.url.clone(),
        memnos_token,
        app_token,
        bot_token,
        state: SharedState::default(),
    };
    ctx.handle.start(bridge, ctx.pool.clone()).await;
    Ok(())
}

/// Server boot: resume an enabled bridge. A config pointing at a remote server belongs
/// to `memnos slack start`, not to this one.
pub async fn autostart(ctx: ServerCtx<'_>) {
    let _admin = ctx.handle.admin.lock().await;
    let cfg = match SlackBridgeConfig::load_from(&SlackBridgeConfig::path()) {
        Ok(c) => c,
        Err(e) => return record_error(&ctx.handle.state, &e),
    };
    let remote = cfg.memnos_url.as_deref().is_some_and(|u| !is_local_url(u));
    if !cfg.enabled || remote || cfg.allowed_user_ids.is_empty() {
        return;
    }
    if let Err((_, e)) = start_in_server(&ctx, cfg).await {
        eprintln!("[slack] not started: {}", red(&e));
        record_error(&ctx.handle.state, &e);
    }
}

fn is_local_url(url: &str) -> bool {
    ["://127.0.0.1", "://localhost", "://[::1]"].iter().any(|h| url.contains(h))
}

fn valid_id(id: &str, prefixes: &[char]) -> bool {
    id.len() > 2
        && id.starts_with(prefixes)
        && id.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn valid_namespace(ns: &str) -> bool {
    // `secret:` is the reserved pseudo-namespace of the secret ACL.
    !ns.is_empty()
        && !ns.contains('*')
        && !ns.contains(char::is_whitespace)
        && !ns.to_ascii_lowercase().starts_with("secret:")
}

/// Validate a `configure` body into a new config and the tokens to store. No side effects.
pub fn apply_configure(
    mut cfg: SlackBridgeConfig,
    body: &Value,
) -> Result<(SlackBridgeConfig, Vec<(&'static str, String)>), String> {
    let mut tokens = vec![];
    for (field, secret, prefix) in [("app_token", APP_TOKEN_SECRET, "xapp-"), ("bot_token", BOT_TOKEN_SECRET, "xoxb-")] {
        let t = body[field].as_str().unwrap_or("").trim();
        if t.is_empty() {
            continue;
        }
        if !t.starts_with(prefix) {
            return Err(format!("{field} must start with {prefix}"));
        }
        tokens.push((secret, t.to_string()));
    }
    if let Some(ns) = body["default_namespace"].as_str() {
        cfg.default_namespace = ns.trim().to_string();
    }
    if !valid_namespace(&cfg.default_namespace) {
        return Err("invalid default namespace".into());
    }
    if let Some(users) = body.get("allowed_user_ids").filter(|v| !v.is_null()) {
        let users: Vec<String> = serde_json::from_value(users.clone()).map_err(|_| "allowed_user_ids must be a list")?;
        if let Some(bad) = users.iter().find(|u| !valid_id(u, &['U', 'W'])) {
            return Err(format!("not a Slack user ID: {bad}"));
        }
        cfg.allowed_user_ids = users;
    }
    if let Some(map) = body.get("channel_map").filter(|v| !v.is_null()) {
        let map: BTreeMap<String, String> =
            serde_json::from_value(map.clone()).map_err(|_| "channel_map must be an object")?;
        for (id, target) in &map {
            if !valid_id(id, &['C', 'G']) {
                return Err(format!("not a Slack channel ID: {id}"));
            }
            let (ns, _) = parse_channel_target(target, &cfg.default_namespace)?;
            if !valid_namespace(&ns) {
                return Err(format!("invalid namespace in {target}"));
            }
        }
        cfg.channel_map = map;
    }
    if let Some(on) = body["enabled"].as_bool() {
        cfg.enabled = on;
    }
    // Pasting your own app's tokens means leaving the relay.
    if !tokens.is_empty() {
        cfg.mode = SlackTransportMode::SocketMode;
        cfg.relay_url = None;
        cfg.team_id = None;
        cfg.team_name = None;
    }
    // This server runs the bridge against itself.
    cfg.memnos_url = None;
    Ok((cfg, tokens))
}

/// Status payload. Takes token presence as booleans so a token can never reach it.
pub fn status_json(
    cfg: &SlackBridgeConfig,
    state: &SlackBridgeRuntimeState,
    has_app_token: bool,
    has_bot_token: bool,
    has_relay_token: bool,
) -> Value {
    let mut v = json!(state);
    if let Some(e) = &state.last_error {
        v["last_error"] = json!(crate::redact::redact(e).0);
    }
    for (k, x) in [
        ("enabled", json!(cfg.enabled)),
        ("default_namespace", json!(cfg.default_namespace)),
        ("allowed_user_ids", json!(cfg.allowed_user_ids)),
        ("channel_map", json!(cfg.channel_map)),
        ("has_app_token", json!(has_app_token)),
        ("has_bot_token", json!(has_bot_token)),
        ("has_relay_token", json!(has_relay_token)),
        ("mode", json!(cfg.mode)),
        ("relay_url", json!(saved_relay_url(cfg).ok())),
        ("team_id", json!(cfg.team_id)),
        ("synced_channels", json!(cfg.channel_map.keys().filter_map(|id| cfg.mapping(id)
            .map(|(namespace, channel)| json!({"slack_channel_id": id, "namespace": namespace, "channel": channel})))
            .collect::<Vec<_>>())),
        ("manifest_url", json!(render_slack_manifest_url())),
        ("manifest_yaml", json!(render_slack_app_manifest())),
    ] {
        v[k] = x;
    }
    // The running bridge reports the name too; the saved one covers a stopped bridge.
    if v["team_name"].is_null() {
        v["team_name"] = json!(cfg.team_name);
    }
    v
}

async fn status(ctx: &ServerCtx<'_>) -> Result<Value, ApiError> {
    let cfg = SlackBridgeConfig::load_from(&SlackBridgeConfig::path()).map_err(internal)?;
    let c = ctx.pool.get().await.map_err(internal)?;
    let names = crate::vault::Vault::list(&c).await.map_err(internal)?;
    let has = |n: &str| names.iter().any(|s| s.name == n);
    let state = ctx.handle.snapshot();
    Ok(status_json(&cfg, &state, has(APP_TOKEN_SECRET), has(BOT_TOKEN_SECRET), has(RELAY_TOKEN_SECRET)))
}

fn set_enabled(on: bool) -> Result<SlackBridgeConfig, ApiError> {
    let path = SlackBridgeConfig::path();
    let mut cfg = SlackBridgeConfig::load_from(&path).map_err(internal)?;
    cfg.enabled = on;
    if on {
        cfg.memnos_url = None;
    }
    cfg.save_to(&path).map_err(internal)?;
    Ok(cfg)
}

/// Ask Slack whether a submitted token works, before it can replace a saved one.
async fn verify_token(secret: &str, token: &str) -> Result<(), ApiError> {
    let (method, field) = if secret == APP_TOKEN_SECRET {
        ("apps.connections.open", "app token")
    } else {
        ("auth.test", "bot token")
    };
    let call = slack_call(method, token, json!({}));
    let result = tokio::time::timeout(Duration::from_secs(10), call)
        .await
        .map_err(|_| format!("slack {method}: timed out"))
        .and_then(|r| r);
    result.map(drop).map_err(|e| (400, format!("{field} not saved: {}", red(e))))
}

/// Slack is only called outside the admin lock, so stop and disconnect never wait for it.
async fn configure(ctx: &ServerCtx<'_>, body: &Value) -> Result<Value, ApiError> {
    let cancels = ctx.handle.cancels.load(Ordering::SeqCst);
    let path = SlackBridgeConfig::path();
    let load = || SlackBridgeConfig::load_from(&path).map_err(internal);
    let (_, tokens) = apply_configure(load()?, body).map_err(|e| (400, e))?;
    for (name, value) in &tokens {
        verify_token(name, value).await?;
    }
    let mut left_relay = None;
    {
        let _admin = ctx.handle.admin.lock().await;
        if ctx.handle.cancels.load(Ordering::SeqCst) != cancels {
            return Err((409, "cancelled: Slack was stopped or disconnected meanwhile".into()));
        }
        let old = load()?;
        let (cfg, _) = apply_configure(old.clone(), body).map_err(|e| (400, e))?;
        for (name, value) in &tokens {
            vault_set(ctx.pool, name, value).await?;
        }
        if old.mode != cfg.mode {
            left_relay = relay_credential(ctx.pool, &old).await?;
            let c = ctx.pool.get().await.map_err(internal)?;
            crate::vault::Vault::delete(&c, RELAY_TOKEN_SECRET).await.map_err(internal)?;
        }
        // Written before (re)starting: the bridge re-reads the allowlist from disk.
        cfg.save_to(&path).map_err(internal)?;
        if !cfg.enabled {
            ctx.handle.stop().await;
        } else if let Err(e) = start_in_server(ctx, cfg).await {
            ctx.handle.stop().await;
            if body["enabled"] == true {
                set_enabled(false)?;
                return Err(e);
            }
            record_error(&ctx.handle.state, &e.1);
        }
    }
    if let Some((url, token, team)) = left_relay {
        relay_forget(&url, &token, &team).await;
    }
    let (mut workspace, mut discover_error) = (Value::Null, Value::Null);
    if let Some(bot) = vault_get(ctx.pool, BOT_TOKEN_SECRET).await? {
        match discover_slack_workspace(&bot).await {
            Ok(w) => {
                update(&ctx.handle.state, |s| {
                    s.team_name = w["team_name"].as_str().map(str::to_string);
                    s.bot_name = w["bot_name"].as_str().map(str::to_string);
                });
                workspace = w;
            }
            Err(e) => discover_error = json!(red(e)),
        }
    }
    let mut out = status(ctx).await?;
    out["workspace"] = workspace;
    out["discover_error"] = discover_error;
    Ok(out)
}

/// `/workspace/api/slack/*`. The caller has already required a write-admin principal.
pub async fn admin_api(ctx: ServerCtx<'_>, action: &str, post: bool, body: &Value) -> Result<Value, ApiError> {
    match (action, post) {
        ("status", false) => status(&ctx).await,
        ("discover", false) => {
            let bot = vault_get(ctx.pool, BOT_TOKEN_SECRET).await?.ok_or((400, "no bot token saved yet".to_string()))?;
            discover_slack_workspace(&bot).await.map_err(|e| (502, e))
        }
        ("configure", true) => configure(&ctx, body).await,
        ("oauth/start", true) => {
            let cfg = SlackBridgeConfig::load_from(&SlackBridgeConfig::path()).map_err(internal)?;
            oauth_start(ctx.handle, pairing_relay_url(&cfg).map_err(|e| (400, e))?).await
        }
        ("oauth/poll", false) => oauth_poll(&ctx).await,
        ("oauth/complete", true) => oauth_complete(&ctx, body).await,
        ("oauth/cancel", true) => {
            let _admin = ctx.handle.admin.lock().await;
            *ctx.handle.pending() = None;
            Ok(json!({ "status": "idle" }))
        }
        ("sync-channels", true) => sync_channels(&ctx, body).await,
        ("start", true) => {
            let _admin = ctx.handle.admin.lock().await;
            let cfg = SlackBridgeConfig::load_from(&SlackBridgeConfig::path()).map_err(internal)?;
            start_in_server(&ctx, cfg).await?;
            set_enabled(true)?;
            status(&ctx).await
        }
        ("stop", true) => {
            ctx.handle.cancels.fetch_add(1, Ordering::SeqCst);
            let _admin = ctx.handle.admin.lock().await;
            // A sign-in finishing late must not switch the bridge back on.
            *ctx.handle.pending() = None;
            set_enabled(false)?;
            ctx.handle.stop().await;
            status(&ctx).await
        }
        ("disconnect", true) => {
            ctx.handle.cancels.fetch_add(1, Ordering::SeqCst);
            let admin = ctx.handle.admin.lock().await;
            *ctx.handle.pending() = None;
            let mut cfg = set_enabled(false)?;
            ctx.handle.stop().await;
            let relay = relay_credential(ctx.pool, &cfg).await?;
            cfg.forget_workspace();
            cfg.save_to(&SlackBridgeConfig::path()).map_err(internal)?;
            update(&ctx.handle.state, |s| *s = SlackBridgeRuntimeState::default());
            if let Some(t) = vault_get(ctx.pool, BRIDGE_TOKEN_SECRET).await.ok().flatten() {
                let _ = crate::control::Control::revoke_token(ctx.pool, &t).await;
            }
            let c = ctx.pool.get().await.map_err(internal)?;
            for name in [APP_TOKEN_SECRET, BOT_TOKEN_SECRET, RELAY_TOKEN_SECRET, BRIDGE_TOKEN_SECRET] {
                crate::vault::Vault::delete(&c, name).await.map_err(internal)?;
            }
            drop(admin);
            if let Some((url, token, team)) = relay {
                relay_forget(&url, &token, &team).await;
            }
            status(&ctx).await
        }
        _ => Err((404, "unknown Slack action".into())),
    }
}

// ---------------------------------------------------------------- tokens

/// Remote vault (for a remote server), then the local vault, then env.
pub async fn resolve_slack_token(
    memnos_url: &str,
    memnos_token: &str,
    cfg: &crate::config::Config,
    secret: &str,
    env_var: &str,
) -> Option<String> {
    let non_empty = |v: String| Some(v.trim().to_string()).filter(|v| !v.is_empty());
    if !is_local_url(memnos_url) {
        let remote = memnos_post(&http(), memnos_url, memnos_token, "/secret/resolve", json!({ "name": secret })).await;
        if let Some(v) = remote.ok().and_then(|v| v["value"].as_str().map(str::to_string)).and_then(non_empty) {
            return Some(v);
        }
    }
    // `setup` always writes the local vault, so this covers `setup --url <remote>`.
    let from_vault: Result<Option<String>, String> = async {
        let pool = crate::db::build_pool(&crate::config::dsn(cfg), 1)?;
        let client = pool.get().await.map_err(|e| e.to_string())?;
        crate::vault::Vault::get(&client, secret).await.map_err(|e| e.to_string())
    }
    .await;
    match from_vault {
        Ok(v) => {
            if let Some(v) = v.and_then(non_empty) {
                return Some(v);
            }
        }
        Err(e) => eprintln!("[slack] local vault lookup for {secret} failed ({}); trying {env_var}", red(e)),
    }
    std::env::var(env_var).ok().and_then(non_empty)
}

/// The token the bridge reads memory with. The admin token is never picked up silently.
/// Returns `(token, is_admin_fallback)`.
pub fn choose_bridge_token(
    explicit: Option<String>,
    env_token: Option<String>,
    agent_token: Option<String>,
    admin_token: Option<String>,
    allow_admin: bool,
) -> Result<(String, bool), String> {
    let set = |t: Option<String>| t.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    let admin = set(admin_token);
    if let Some(t) = set(explicit).or_else(|| set(env_token)) {
        return Ok((t, false));
    }
    if let Some(t) = set(agent_token).filter(|t| Some(t) != admin.as_ref()) {
        return Ok((t, false));
    }
    match admin {
        Some(t) if allow_admin => Ok((t, true)),
        _ => Err("no scoped memnos token: pass `--token` (or set MEMNOS_TOKEN), see `memnos token mint`; \
                  `--allow-admin-token` uses the admin token, which can read every namespace"
            .to_string()),
    }
}

// ---------------------------------------------------------------- HTTP

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap_or_default()
}

async fn memnos_post(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    path: &str,
    body: Value,
) -> Result<Value, String> {
    let resp = client
        .post(format!("{}{path}", base.trim_end_matches('/')))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("memnos unreachable: {}", e.without_url()))?;
    let status = resp.status();
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let msg = v["error"].as_str().unwrap_or("request failed");
        return Err(format!("memnos {path}: {status} {msg}"));
    }
    Ok(v)
}

/// Slack reports failures as HTTP 200 with `ok: false`.
pub async fn slack_call(method: &str, token: &str, body: Value) -> Result<Value, String> {
    slack_call_at(SLACK_API, method, token, body).await
}

async fn slack_call_at(api: &str, method: &str, token: &str, body: Value) -> Result<Value, String> {
    let v: Value = http()
        .post(format!("{api}/{method}"))
        .bearer_auth(token)
        .header("Content-Type", "application/json; charset=utf-8")
        .body(body.to_string())
        .send()
        .await
        .map_err(|e| format!("slack {method}: transport: {e}"))?
        .json()
        .await
        .map_err(|e| format!("slack {method}: transport: {e}"))?;
    if v["ok"] == true {
        Ok(v)
    } else {
        Err(format!("slack {method}: {}", v["error"].as_str().unwrap_or("unknown error")))
    }
}

/// Whether to retry a failed mirror post; `failures` counts this message+channel so far.
/// Outages retry until they pass; errors that will not fix themselves are skipped at once.
fn should_retry_post(err: &str, failures: u32) -> bool {
    if err.contains(": transport: ") {
        return true;
    }
    match err.rsplit(": ").next().unwrap_or("") {
        "ratelimited" | "internal_error" | "fatal_error" | "service_unavailable" | "request_timeout" => true,
        "restricted_action" | "channel_not_found" | "not_in_channel" | "is_archived"
        | "account_inactive" | "invalid_auth" | "msg_too_long" | "no_text" => false,
        _ => failures < 3,
    }
}

/// Mapped channels the server no longer lists as subscribed. A server that does not
/// report `channels` gives nothing to compare against.
fn missing_channels<'a>(poll: &Value, mapped: impl Iterator<Item = &'a String>) -> Vec<&'a String> {
    let Some(have) = poll["channels"].as_array() else {
        return vec![];
    };
    mapped.filter(|m| !have.iter().any(|h| h.as_str() == Some(m.as_str()))).collect()
}

/// A full page with nothing new means the server is not moving the cursor.
fn page_stalled(poll: &Value, last: i64) -> bool {
    poll["messages"].as_array().is_some_and(|m| m.len() >= POLL_LIMIT) && max_id(poll) <= last
}

/// At most one "not authorized" reply per user per cooldown.
fn deny_allowed(seen: &mut HashMap<String, Instant>, user: &str, now: Instant) -> bool {
    if seen.get(user).is_some_and(|t| now.duration_since(*t) < DENY_COOLDOWN) {
        return false;
    }
    seen.retain(|_, t| now.duration_since(*t) < DENY_COOLDOWN);
    seen.insert(user.to_string(), now);
    true
}

// ---------------------------------------------------------------- bridge

#[derive(Clone)]
pub struct Bridge {
    pub cfg: SlackBridgeConfig,
    pub memnos_url: String,
    pub memnos_token: String,
    /// The connection credential: the app-level token, or the relay token in relay mode.
    pub app_token: String,
    pub bot_token: String,
    pub state: SharedState,
}

impl Bridge {
    async fn memnos(&self, path: &str, body: Value) -> Result<Value, String> {
        memnos_post(&http(), &self.memnos_url, &self.memnos_token, path, body).await
    }

    async fn post(&self, channel: &str, thread_ts: Option<&str>, text: &str) -> Result<(), String> {
        let body = post_body(channel, thread_ts, text);
        slack_call("chat.postMessage", &self.bot_token, body).await.map(drop)
    }

    /// `private`: only the asker sees the answer, so it may widen across readable namespaces.
    async fn ask(&self, query: &str, private: bool) -> Result<String, String> {
        if query.is_empty() {
            return Ok(HELP.to_string());
        }
        let ns = &self.cfg.default_namespace;
        let body = json!({ "namespace": ns, "query": query });
        let mut v = self.memnos("/recall", body.clone()).await?;
        if private && v["results"].as_array().map_or(true, |r| r.is_empty()) {
            // Widening is limited by the server to namespaces this token may read.
            if let Ok(wide) = self.memnos("/recall/wide", body).await {
                v = wide;
            }
        }
        let mut reply = format_recall(&v);
        let q = query.to_ascii_lowercase();
        if ["who", "agent", "handle"].iter().any(|w| q.contains(w)) {
            if let Ok(d) = self.memnos("/channel/list", json!({ "namespace": ns })).await {
                reply.push_str(&format!("\n*Agents online:* {}", handles(&d)));
            }
        }
        Ok(reply)
    }

    async fn status(&self) -> Result<String, String> {
        let health: Value = http()
            .get(format!("{}/healthz", self.memnos_url.trim_end_matches('/')))
            .send()
            .await
            .map_err(|e| format!("memnos unreachable: {}", e.without_url()))?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        let d = self
            .memnos("/channel/list", json!({ "namespace": self.cfg.default_namespace }))
            .await?;
        let channels: Vec<&str> = d["channels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| c["message_count"].as_i64().unwrap_or(0) > 0)
            .filter_map(|c| c["channel"].as_str())
            .filter(|c| c.starts_with('#'))
            .collect();
        Ok(format!(
            "*memnos {}* — `{}`\n*Agents online:* {}\n*Active channels:* {}",
            health["version"].as_str().unwrap_or("?"),
            self.cfg.default_namespace,
            handles(&d),
            if channels.is_empty() { "none".to_string() } else { channels.join(" ") },
        ))
    }

    async fn slash(&self, cmd: SlashCommand) -> Result<String, String> {
        match cmd {
            SlashCommand::Help => Ok(HELP.to_string()),
            SlashCommand::Status => self.status().await,
            SlashCommand::Ask(q) => self.ask(&q, true).await,
            SlashCommand::Remember(text) => {
                let ns = &self.cfg.default_namespace;
                self.memnos("/remember", json!({ "namespace": ns, "text": format!("[slack] {text}") }))
                    .await?;
                Ok(format!("Saved to `{ns}`."))
            }
            SlashCommand::Channels => Ok(if self.cfg.channel_map.is_empty() {
                "No channels mapped. Use `memnos slack map <channel-id> <#channel>`.".to_string()
            } else {
                self.cfg
                    .channel_map
                    .keys()
                    .filter_map(|id| self.cfg.mapping(id).map(|(ns, ch)| format!("{id} ↔ `{ns}/{ch}`")))
                    .collect::<Vec<_>>()
                    .join("\n")
            }),
        }
    }

    /// The allowlist is re-read per interaction so `disallow` takes effect without a restart.
    fn refresh_allowlist(&mut self) {
        self.cfg.allowed_user_ids = SlackBridgeConfig::load_from(&SlackBridgeConfig::path())
            .map(|c| c.allowed_user_ids)
            .unwrap_or_default();
    }

    async fn handle(
        &mut self,
        envelope: Envelope,
        bot_user_id: &str,
        denied: &mut HashMap<String, Instant>,
    ) -> Result<(), String> {
        self.refresh_allowlist();
        match envelope {
            Envelope::Events { event, .. } => match route_event(&event, bot_user_id, &self.cfg) {
                Action::Ignore => Ok(()),
                Action::Deny { channel, thread_ts, user } => {
                    if !deny_allowed(denied, &user, Instant::now()) {
                        return Ok(());
                    }
                    self.post(&channel, Some(&thread_ts), &setup_hint(&user)).await
                }
                Action::Ask { channel, thread_ts, query, private } => {
                    let reply = self
                        .ask(&query, private)
                        .await
                        .unwrap_or_else(|e| format!("Recall failed: {e}"));
                    self.post(&channel, Some(&thread_ts), &reply).await
                }
                Action::Mirror { channel, thread_ts, user, text } => {
                    let Some((ns, target)) = self.cfg.mapping(&channel) else {
                        return Ok(());
                    };
                    let published = self
                        .memnos(
                            "/channel/publish",
                            json!({
                                "namespace": ns,
                                "channel": target,
                                "sender_session": SESSION,
                                "content": format!("[slack] {text}"),
                                "intent": "message",
                                "metadata": {"source": "slack", "slack_user": user, "slack_channel": channel},
                            }),
                        )
                        .await;
                    match published {
                        Ok(_) => Ok(()),
                        Err(e) => {
                            self.post(&channel, Some(&thread_ts), &format!("Not delivered: {e}"))
                                .await
                        }
                    }
                }
            },
            Envelope::Slash { payload, .. } => {
                let user = payload["user_id"].as_str().unwrap_or("");
                let reply = if self.cfg.is_allowed(user) {
                    self.slash(parse_slash(payload["text"].as_str().unwrap_or("")))
                        .await
                        .unwrap_or_else(|e| format!("Failed: {e}"))
                } else {
                    setup_hint(user)
                };
                let url = payload["response_url"].as_str().unwrap_or("");
                if !url.starts_with("https://hooks.slack.com/") {
                    return Err("slash command without a Slack response_url".to_string());
                }
                http()
                    .post(url)
                    .json(&json!({
                        "response_type": "ephemeral",
                        "unfurl_links": false,
                        "unfurl_media": false,
                        "text": outbound_text(&reply),
                    }))
                    .send()
                    .await
                    .map(drop)
                    .map_err(|e| e.without_url().to_string())
            }
            _ => Ok(()),
        }
    }

    /// Poll mapped memnos channels and post new messages to Slack.
    async fn mirror_outbound(self) {
        let mut namespaces: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
        for id in self.cfg.channel_map.keys() {
            if let Some((ns, ch)) = self.cfg.mapping(id) {
                namespaces.entry(ns).or_default().entry(ch).or_default().push(id.clone());
            }
        }
        // namespace -> last message id handled; absent until the subscription is set up.
        let mut seen: BTreeMap<String, i64> = BTreeMap::new();
        let mut beat: BTreeMap<String, Instant> = BTreeMap::new();
        // Per (message, Slack channel): failed attempts, and what is already finished.
        let mut failures: HashMap<(i64, String), u32> = HashMap::new();
        let mut done: HashSet<(i64, String)> = HashSet::new();
        loop {
            for (ns, channels) in &namespaces {
                let poll = |after: i64| {
                    json!({"namespace": ns, "session_name": SESSION, "peek": true, "advance_to": after, "limit": POLL_LIMIT})
                };
                let names: Vec<&String> = channels.keys().collect();
                if !seen.contains_key(ns) {
                    // Registering keeps channel cleanup from reaping the subscriptions.
                    // Resubscribing moves the cursor to "now"; the drain below swallows old
                    // still-pending tasks. Nothing from before this start reaches Slack.
                    let body = json!({"namespace": ns, "session_name": SESSION, "channels": names});
                    let ready = async {
                        self.register(ns).await?;
                        let _ = self.memnos("/channel/unsubscribe", body.clone()).await;
                        self.memnos("/channel/subscribe", body).await?;
                        self.memnos("/channel/poll", poll(0)).await
                    }
                    .await;
                    match ready {
                        Ok(v) => {
                            seen.insert(ns.clone(), max_id(&v));
                            beat.insert(ns.clone(), Instant::now());
                            update(&self.state, |s| {
                                let prefix = format!("cannot watch {ns}:");
                                if s.last_error.as_ref().is_some_and(|e| e.starts_with(&prefix)) {
                                    s.last_error = None;
                                }
                            });
                        }
                        Err(e) => {
                            let e = format!("cannot watch {ns}: {e}");
                            eprintln!("[slack] {}", red(&e));
                            record_error(&self.state, &e);
                        }
                    }
                    continue;
                }
                if beat.get(ns).map_or(true, |t| t.elapsed() >= HEARTBEAT_EVERY) {
                    let hb = json!({"namespace": ns, "name": SESSION, "publish_status": false});
                    let alive = match self.memnos("/session/heartbeat", hb).await {
                        Ok(_) => Ok(()),
                        Err(_) => self.register(ns).await,
                    };
                    match alive {
                        Ok(()) => {
                            beat.insert(ns.clone(), Instant::now());
                        }
                        Err(e) => eprintln!("[slack] heartbeat {ns}: {}", red(e)),
                    }
                }
                let mut last = seen[ns];
                let v = match self.memnos("/channel/poll", poll(last)).await {
                    Ok(v) => v,
                    Err(e) => {
                        eprintln!("[slack] poll {ns}: {}", red(e));
                        continue;
                    }
                };
                let lost = missing_channels(&v, channels.keys());
                if !lost.is_empty() {
                    eprintln!("[slack] {ns}: subscription lost for {lost:?}; resubscribing");
                    let body = json!({"namespace": ns, "session_name": SESSION, "channels": lost});
                    if let Err(e) = self.memnos("/channel/subscribe", body).await {
                        eprintln!("[slack] resubscribe {ns}: {}", red(e));
                    }
                }
                if page_stalled(&v, last) {
                    eprintln!("[slack] WARNING: {ns}: a full page holds nothing newer than #{last}; mirroring is stalled. Upgrade the memnos server.");
                }
                'messages: for msg in v["messages"].as_array().into_iter().flatten() {
                    let id = msg["id"].as_i64().unwrap_or(0);
                    if id <= last {
                        continue;
                    }
                    let channel = msg["channel"].as_str().unwrap_or("");
                    if let Some(targets) = channels.get(channel).filter(|_| should_mirror(msg, ns)) {
                        let text = format!(
                            "*{channel}* · {}: {}",
                            msg["sender_session"].as_str().unwrap_or("agent"),
                            msg["content"].as_str().unwrap_or("")
                        );
                        for target in targets {
                            let key = (id, target.clone());
                            if done.contains(&key) {
                                continue;
                            }
                            if let Err(e) = self.post(target, None, &text).await {
                                let n = failures.entry(key.clone()).or_insert(0);
                                *n += 1;
                                eprintln!("[slack] mirror #{id} to {target}: {}", red(&e));
                                if should_retry_post(&e, *n) {
                                    break 'messages; // retry next tick
                                }
                                eprintln!("[slack] giving up on #{id} for {target}");
                            }
                            done.insert(key);
                            // Slack allows about one message per second per channel.
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                    }
                    last = id;
                }
                failures.retain(|(id, t), _| *id > last || !channels.values().any(|c| c.contains(t)));
                done.retain(|(id, t)| *id > last || !channels.values().any(|c| c.contains(t)));
                seen.insert(ns.clone(), last);
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }

    async fn register(&self, ns: &str) -> Result<(), String> {
        let body = json!({"namespace": ns, "name": SESSION, "harness": SESSION});
        self.memnos("/session/register", body).await.map(drop)
    }

    /// One connection (to Slack, or to the relay); returns when a reconnect is due or the link drops.
    async fn connect_once(
        &self,
        tx: &tokio::sync::mpsc::Sender<Envelope>,
        backoff: &mut u64,
    ) -> Result<(), String> {
        let relay = self.cfg.mode == SlackTransportMode::Relay;
        let request = if relay {
            relay_request(&self.cfg, &self.app_token)?
        } else {
            let open = slack_call("apps.connections.open", &self.app_token, json!({})).await?;
            let url = open["url"].as_str().ok_or("slack returned no socket url")?;
            url.into_client_request().map_err(|e| e.to_string())?
        };
        let (mut ws, _) = tokio::time::timeout(Duration::from_secs(20), tokio_tungstenite::connect_async(request))
            .await
            .map_err(|_| "socket connect timed out".to_string())?
            .map_err(|e| match e {
                tungstenite::Error::Http(r) if relay && r.status() == 401 => {
                    "the Slack relay rejected this connection: connect with Slack again".to_string()
                }
                e => format!("socket connect failed: {e}"),
            })?;
        // Slack pings every few seconds; the relay only answers, so it is pinged.
        let mut ping = tokio::time::interval(Duration::from_secs(30));
        let idle = tokio::time::sleep(Duration::from_secs(90));
        tokio::pin!(idle);
        loop {
            let msg = tokio::select! {
                msg = ws.next() => msg,
                // Silence means a dead link (e.g. after sleep).
                _ = &mut idle => return Err("socket idle".to_string()),
                _ = ping.tick(), if relay => {
                    ws.send(Message::Ping(vec![])).await.map_err(|e| e.to_string())?;
                    continue;
                }
            };
            idle.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(90));
            let Some(msg) = msg else { return Ok(()) };
            match msg.map_err(|e| e.to_string())? {
                Message::Text(raw) => {
                    let env = parse_envelope(&raw);
                    let ack = match &env {
                        Envelope::Events { id, .. } | Envelope::Slash { id, .. } => Some(id),
                        Envelope::Other { id } => id.as_ref(),
                        _ => None,
                    };
                    // The relay already answered Slack's webhook.
                    if let Some(id) = ack.filter(|_| !relay) {
                        ws.send(Message::Text(ack_json(id))).await.map_err(|e| e.to_string())?;
                    }
                    match env {
                        Envelope::Hello => {
                            *backoff = 1;
                            update(&self.state, |s| {
                                s.connected = true;
                                s.last_error = None;
                            });
                            println!("[slack] connected");
                        }
                        Envelope::Disconnect => return Ok(()),
                        Envelope::Other { .. } => {}
                        work => {
                            // Bounded: a slow worker applies backpressure instead of piling up.
                            tx.send(work).await.map_err(|_| "event worker stopped".to_string())?;
                        }
                    }
                }
                // The pong itself is queued by the socket library; flush it now.
                Message::Ping(_) => ws.flush().await.map_err(|e| e.to_string())?,
                Message::Close(Some(f)) if relay && u16::from(f.code) == 4000 => {
                    // Reconnecting at once would just take turns with the other side.
                    *backoff = 60;
                    return Err("another memnos server connected to this Slack workspace".to_string());
                }
                Message::Close(_) => return Ok(()),
                _ => {}
            }
        }
    }
}

fn max_id(v: &Value) -> i64 {
    v["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["id"].as_i64())
        .max()
        .unwrap_or(0)
}

fn handles(directory: &Value) -> String {
    let h: Vec<String> = directory["active_sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s["name"].as_str())
        .filter(|n| *n != SESSION)
        .map(|n| format!("@{n}"))
        .collect();
    if h.is_empty() {
        "none".to_string()
    } else {
        h.join(" ")
    }
}

/// Pinned rules first, then top facts, each short enough to read on a phone.
pub fn format_recall(v: &Value) -> String {
    let rows: Vec<&Value> = v["results"].as_array().into_iter().flatten().collect();
    let line = |r: &&Value| {
        let c = r["content"].as_str().unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
        // Redact before cutting: a shortened secret would slip past the outbound pass.
        let c = crate::redact::redact(&c).0;
        let short: String = c.chars().take(280).collect();
        format!("• {short}{}", if short.len() < c.len() { "…" } else { "" })
    };
    let pinned = |r: &&&Value| r["pinned"] == true;
    let rules: Vec<String> = rows.iter().filter(pinned).take(3).map(line).collect();
    let facts: Vec<String> = rows.iter().filter(|r| !pinned(r)).take(5).map(line).collect();
    let mut out = vec![];
    if !rules.is_empty() {
        out.push(format!("*Rules*\n{}", rules.join("\n")));
    }
    if !facts.is_empty() {
        out.push(format!("*Memory*\n{}", facts.join("\n")));
    }
    if out.is_empty() {
        "Nothing found.".to_string()
    } else {
        out.join("\n")
    }
}

pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// Run until `shutdown` resolves, reconnecting with exponential backoff.
pub async fn run_slack_bridge(
    mut bridge: Bridge,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<(), String> {
    let auth = slack_call("auth.test", &bridge.bot_token, json!({})).await?;
    let bot_user_id = auth["user_id"].as_str().ok_or("auth.test returned no user_id")?.to_string();
    if bridge.cfg.allowed_user_ids.is_empty() {
        eprintln!("[slack] no allowed users: every request is refused until `memnos slack allow <user-id>`");
    }
    println!("[slack] bot {bot_user_id} → {}", bridge.memnos_url);
    update(&bridge.state, |s| {
        s.team_name = auth["team"].as_str().map(str::to_string);
        s.bot_name = auth["user"].as_str().map(str::to_string);
    });

    // Aborting on drop keeps a cancelled bridge from leaving its tasks behind.
    let mut poller = AbortOnDrop(tokio::spawn(bridge.clone().mirror_outbound()));
    // One worker keeps inbound messages in order while the socket loop keeps ACKing.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Envelope>(256);
    let socket_side = bridge.clone();
    let mut worker = AbortOnDrop(tokio::spawn(async move {
        let mut denied = HashMap::new();
        while let Some(env) = rx.recv().await {
            if let Err(e) = bridge.handle(env, &bot_user_id, &mut denied).await {
                eprintln!("[slack] {}", red(e));
            }
        }
    }));
    let socket = async {
        let mut backoff = 1u64;
        loop {
            let result = socket_side.connect_once(&tx, &mut backoff).await;
            update(&socket_side.state, |s| s.connected = false);
            match result {
                Ok(()) => println!("[slack] reconnecting"),
                Err(e) => {
                    record_error(&socket_side.state, &e);
                    eprintln!("[slack] {}; retry in {backoff}s", red(&e));
                }
            }
            tokio::time::sleep(Duration::from_secs(backoff)).await;
            backoff = (backoff * 2).min(60);
        }
    };
    // Either task ending is a crash: stop, rather than keep ACKing messages nobody handles.
    let outcome = tokio::select! {
        _ = socket => Ok(()),
        r = &mut poller.0 => Err(format!("outbound mirror stopped: {r:?}")),
        r = &mut worker.0 => Err(format!("event worker stopped: {r:?}")),
        _ = shutdown => {
            println!("[slack] shutting down");
            Ok(())
        }
    };
    drop(poller);
    drop(worker);
    // Release the session so a restart with a different token can claim it.
    let cfg = &socket_side.cfg;
    let namespaces: BTreeSet<String> =
        cfg.channel_map.keys().filter_map(|id| cfg.mapping(id)).map(|(ns, _)| ns).collect();
    for ns in namespaces {
        let body = json!({"namespace": ns, "name": SESSION});
        let _ = socket_side.memnos("/session/unregister", body).await;
    }
    outcome
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(users: &[&str]) -> SlackBridgeConfig {
        SlackBridgeConfig {
            allowed_user_ids: users.iter().map(|s| s.to_string()).collect(),
            channel_map: BTreeMap::from([("C01234567".to_string(), "#api-contract".to_string())]),
            ..Default::default()
        }
    }

    fn event(kind: &str, channel_type: &str, channel: &str, text: &str) -> Value {
        json!({"type": kind, "channel_type": channel_type, "channel": channel,
               "user": "U01234567", "text": text, "ts": "1.1"})
    }

    #[test]
    fn envelopes_parse_and_ack() {
        assert_eq!(parse_envelope(r#"{"type":"hello"}"#), Envelope::Hello);
        assert_eq!(
            parse_envelope(r#"{"type":"disconnect","reason":"refresh_requested"}"#),
            Envelope::Disconnect
        );
        assert_eq!(
            parse_envelope(r#"{"type":"events_api","envelope_id":"e1","payload":{"event":{"type":"app_mention"}}}"#),
            Envelope::Events { id: "e1".into(), event: json!({"type": "app_mention"}) }
        );
        assert_eq!(
            parse_envelope(r#"{"type":"slash_commands","envelope_id":"e2","payload":{"text":"help"}}"#),
            Envelope::Slash { id: "e2".into(), payload: json!({"text": "help"}) }
        );
        assert_eq!(
            parse_envelope(r#"{"type":"interactive","envelope_id":"e3"}"#),
            Envelope::Other { id: Some("e3".into()) }
        );
        assert_eq!(parse_envelope("not json"), Envelope::Other { id: None });
        assert_eq!(ack_json("e1"), r#"{"envelope_id":"e1"}"#);
    }

    #[test]
    fn allowlist_fails_closed() {
        assert!(!cfg(&[]).is_allowed("U01234567"));
        assert!(!cfg(&["U01234567"]).is_allowed("U99999999"));
        assert!(!cfg(&["U01234567"]).is_allowed(""));
        assert!(cfg(&["U01234567"]).is_allowed("U01234567"));

        let dm = event("message", "im", "D1", "hi");
        assert!(matches!(route_event(&dm, "UBOT", &cfg(&[])), Action::Deny { .. }));
        let mention = event("app_mention", "channel", "C9", "<@UBOT> hi");
        assert!(matches!(route_event(&mention, "UBOT", &cfg(&["U2"])), Action::Deny { .. }));
        // Mapped-channel chatter from strangers is neither published nor answered.
        let chat = event("message", "channel", "C01234567", "hello");
        assert_eq!(route_event(&chat, "UBOT", &cfg(&[])), Action::Ignore);
    }

    #[test]
    fn routes_allowed_users() {
        let c = cfg(&["U01234567"]);
        let mention = event("app_mention", "channel", "C01234567", "<@UBOT> a &lt; b?");
        assert_eq!(
            route_event(&mention, "UBOT", &c),
            Action::Ask { channel: "C01234567".into(), thread_ts: "1.1".into(), query: "a < b?".into(), private: false }
        );
        let chat = event("message", "channel", "C01234567", "ship it");
        assert!(matches!(route_event(&chat, "UBOT", &c), Action::Mirror { text, .. } if text == "ship it"));
        // The `message` twin of a mention, and unmapped channels, are dropped.
        let twin = event("message", "channel", "C01234567", "<@UBOT> q");
        assert_eq!(route_event(&twin, "UBOT", &c), Action::Ignore);
        let other = event("message", "channel", "C9", "noise");
        assert_eq!(route_event(&other, "UBOT", &c), Action::Ignore);
    }

    #[test]
    fn loops_and_echoes_are_dropped() {
        let c = cfg(&["U01234567", "UBOT"]);
        let base = event("message", "im", "D1", "hi");
        for (k, v) in [("bot_id", "B1"), ("subtype", "bot_message"), ("subtype", "message_changed"), ("user", "UBOT")] {
            let mut e = base.clone();
            e[k] = json!(v);
            assert_eq!(route_event(&e, "UBOT", &c), Action::Ignore, "{k}={v}");
        }
        let msg = json!({"sender_session": "agy-webapp", "origin_namespace": "proj:default", "metadata": {}});
        assert!(should_mirror(&msg, "proj:default"));
        assert!(!should_mirror(&msg, "proj:other"));
        let mut echo = msg.clone();
        echo["metadata"] = json!({"source": "slack"});
        assert!(!should_mirror(&echo, "proj:default"));
        let mut own = msg.clone();
        own["sender_session"] = json!(SESSION);
        assert!(!should_mirror(&own, "proj:default"));
    }

    #[test]
    fn outbound_is_redacted_and_escaped() {
        for secret in [
            "sk-FAKEfakeFAKEfakeFAKEfake",
            "mnk_FAKEfakeFAKEfakeFAKEfake",
            "xoxb-FAKE-FAKE-FAKE",
            "xapp-FAKE-FAKE-FAKE",
        ] {
            let out = outbound_text(&format!("key {secret} end"));
            assert!(!out.contains(secret), "{out}");
            assert!(out.contains("[REDACTED:"), "{out}");
        }
        assert_eq!(outbound_text("<!channel> a&b"), "&lt;!channel&gt; a&amp;b");
        let long = format!("{} sk-FAKEfakeFAKEfakeFAKEfake", "a ".repeat(1745));
        assert!(!outbound_text(&long).contains("sk-FAKE"));
        let row = json!({"results": [{"content": format!("{} sk-FAKEfakeFAKEfakeFAKEfake", "a ".repeat(134))}]});
        assert!(!format_recall(&row).contains("sk-FAKE"));
    }

    #[test]
    fn slash_commands_parse() {
        assert_eq!(parse_slash("status"), SlashCommand::Status);
        assert_eq!(parse_slash(" channels "), SlashCommand::Channels);
        assert_eq!(parse_slash("remember use UTC"), SlashCommand::Remember("use UTC".into()));
        assert_eq!(parse_slash("ask why did auth fail?"), SlashCommand::Ask("why did auth fail?".into()));
        for t in ["", "help", "remember", "ask   ", "bogus"] {
            assert_eq!(parse_slash(t), SlashCommand::Help, "{t:?}");
        }
    }

    #[test]
    fn manifest_is_valid_socket_mode_yaml() {
        let y: serde_yaml::Value = serde_yaml::from_str(&render_slack_app_manifest()).unwrap();
        assert_eq!(y["settings"]["socket_mode_enabled"].as_bool(), Some(true));
        assert_eq!(y["features"]["app_home"]["messages_tab_enabled"].as_bool(), Some(true));
        assert_eq!(y["features"]["slash_commands"][0]["command"].as_str(), Some("/memnos"));
        let list = |v: &serde_yaml::Value| -> Vec<String> {
            v.as_sequence().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect()
        };
        assert_eq!(
            list(&y["oauth_config"]["scopes"]["bot"]),
            ["app_mentions:read", "channels:history", "groups:history", "im:history", "im:read", "chat:write", "commands", "users:read", "channels:read", "groups:read", "channels:manage", "channels:join", "groups:write"]
        );
        assert_eq!(
            list(&y["settings"]["event_subscriptions"]["bot_events"]),
            ["app_mention", "message.channels", "message.groups", "message.im"]
        );
    }

    #[test]
    fn manifest_url_decodes_back_to_the_manifest() {
        let url = render_slack_manifest_url();
        assert!(url.len() < 4000, "{}", url.len());
        let enc = url.strip_prefix("https://api.slack.com/apps?new_app=1&manifest_yaml=").unwrap();
        assert!(enc.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~%".contains(&b)));
        assert!(enc.starts_with("display_information%3A%0A%20%20name%3A%20memnos%0A"));
        let (mut out, mut bytes) = (vec![], enc.bytes());
        while let Some(b) = bytes.next() {
            if b == b'%' {
                let hex = [bytes.next().unwrap(), bytes.next().unwrap()];
                out.push(u8::from_str_radix(std::str::from_utf8(&hex).unwrap(), 16).unwrap());
            } else {
                out.push(b);
            }
        }
        let decoded = String::from_utf8(out).unwrap();
        assert_eq!(decoded, render_slack_app_manifest());
        let y: serde_yaml::Value = serde_yaml::from_str(&decoded).unwrap();
        assert_eq!(y["settings"]["socket_mode_enabled"].as_bool(), Some(true));
        let scopes = y["oauth_config"]["scopes"]["bot"].as_sequence().unwrap();
        for want in ["users:read", "channels:read", "groups:read"] {
            assert!(scopes.iter().any(|s| s.as_str() == Some(want)), "{want}");
        }
    }

    #[test]
    fn discovery_drops_bots_and_deleted_users() {
        let users = parse_users(&[
            json!({"id": "U01", "name": "sam", "real_name": "Sam Doe", "is_owner": true}),
            json!({"id": "U02", "name": "helper", "is_bot": true}),
            json!({"id": "U03", "name": "gone", "deleted": true}),
            json!({"id": "USLACKBOT", "name": "slackbot"}),
            json!({"id": "U04", "name": "kim", "profile": {"real_name": "Kim Poe"}}),
        ]);
        assert_eq!(users.len(), 2);
        assert_eq!(users[0]["is_owner"], true);
        assert_eq!(users[1]["real_name"], "Kim Poe");
        let ch = parse_channels(&[
            json!({"id": "C01", "name": "api-contract"}),
            json!({"id": "C02", "name": "old", "is_archived": true}),
        ]);
        assert_eq!(ch, [json!({"id": "C01", "name": "api-contract", "is_private": false})]);
    }

    #[test]
    fn configure_validates_and_status_never_leaks() {
        let ok = json!({"bot_token": " xoxb-FAKE ", "app_token": "", "allowed_user_ids": ["U01234567"],
                        "channel_map": {"C01234567": "proj:payments-sync/#api-contract"}, "enabled": true});
        let (c, tokens) = apply_configure(SlackBridgeConfig::default(), &ok).unwrap();
        assert_eq!(tokens, [(BOT_TOKEN_SECRET, "xoxb-FAKE".to_string())]);
        assert!(c.enabled && c.is_allowed("U01234567"));
        for bad in [
            json!({"bot_token": "xapp-wrong"}),
            json!({"default_namespace": "*"}),
            json!({"default_namespace": "proj:*"}),
            json!({"allowed_user_ids": ["sam"]}),
            json!({"channel_map": {"general": "#x"}}),
            json!({"channel_map": {"C01234567": "*/#x"}}),
            json!({"default_namespace": "Secret:slack_bot_token"}),
            json!({"channel_map": {"C01234567": "secret:x/#y"}}),
        ] {
            assert!(apply_configure(SlackBridgeConfig::default(), &bad).is_err(), "{bad}");
        }
        let state = SlackBridgeRuntimeState {
            last_error: Some("bad xoxb-FAKE-FAKE-FAKE".into()),
            ..Default::default()
        };
        let out = status_json(&c, &state, true, true, true).to_string();
        assert!(!out.contains("xoxb-FAKE"), "{out}");
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn slack_channel_names() {
        let name = |ns, ch, all: &[(&str, &str)]| slack_channel_name_for(ns, ch, &pairs(all));
        assert_eq!(name("proj:memnos", "#memnos-dev", &[]), "memnos-dev");
        assert_eq!(name("proj:a", "#API  Contract!!.v2--", &[]), "api-contract-v2");
        assert_eq!(name("proj:a", "#general", &[("proj:a", "#general")]), "memnos-general");
        assert_eq!(name("proj:a", "#random", &[]), "memnos-random");
        let both = [("proj:payments", "#dev"), ("proj:auth", "#dev")];
        assert_eq!(name("proj:payments", "#dev", &both), "payments-dev");
        assert_eq!(name("proj:auth", "#dev", &both), "auth-dev");
        let general = [("proj:payments", "#general"), ("proj:auth", "#general")];
        assert_eq!(name("proj:auth", "#general", &general), "memnos-auth-general");
        let same_tail = [("proj:api", "#dev"), ("team:api", "#dev")];
        assert_eq!(name("team:api", "#dev", &same_tail), "team-api-dev");
        let long = format!("#{}", "x".repeat(120));
        assert_eq!(slack_channel_name_for("proj:a", &long, &[]).len(), 80);
        assert_eq!(name("proj:a", "#!!!", &[]), "channel");
    }

    #[test]
    fn sync_targets_are_validated() {
        let one = |ns: &str, ch: &str| json!({"channels": [{"namespace": ns, "channel": ch}]});
        assert_eq!(parse_sync_targets(&one("proj:payments-sync", "#dev")).unwrap(), pairs(&[("proj:payments-sync", "#dev")]));
        assert!(parse_sync_targets(&json!({"channels": []})).unwrap().is_empty());
        for bad in [
            one("secret:slack_bot_token", "#dev"),
            one("proj:*", "#dev"),
            one("proj:a", "dev"),
            one("proj:a", "#has space"),
            one("", "#dev"),
            one("proj:a", "secret:x/#dev"),
            one("proj:a", "#pay*"),
            one("proj:a", "#*"),
            json!({"channels": "#dev"}),
        ] {
            assert!(parse_sync_targets(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn relay_urls_and_pairing_config() {
        assert_eq!(check_relay_url("https://relay.example.test/").unwrap(), "https://relay.example.test");
        assert!(check_relay_url("http://127.0.0.1:1").is_ok());
        for bad in ["http://relay.example.test", "ftp://x", "https://u:p@relay.example.test", "nope"] {
            assert!(check_relay_url(bad).is_err(), "{bad}");
        }
        let ready = json!({"team_id": "T0000002", "team_name": "AcmeApp", "authed_user_id": "U0000009"});
        let mut before = cfg(&["U01234567"]);
        let after = apply_pairing(before.clone(), DEFAULT_RELAY_URL, &ready).unwrap();
        assert_eq!(after.mode, SlackTransportMode::Relay);
        assert_eq!(after.allowed_user_ids, ["U01234567", "U0000009"]);
        assert!(after.enabled && !after.channel_map.is_empty());
        before.team_id = Some("T0000001".into());
        let other = apply_pairing(before, DEFAULT_RELAY_URL, &ready).unwrap();
        assert_eq!(other.allowed_user_ids, ["U0000009"]);
        assert!(other.channel_map.is_empty());
        assert!(apply_pairing(SlackBridgeConfig::default(), DEFAULT_RELAY_URL, &json!({})).is_err());
        // Old config files keep working.
        let old: SlackBridgeConfig = serde_json::from_str(r#"{"enabled": true}"#).unwrap();
        assert_eq!(old.mode, SlackTransportMode::SocketMode);
        let status = status_json(&after, &Default::default(), false, true, true);
        assert_eq!((status["mode"].as_str(), status["has_relay_token"].as_bool()), (Some("relay"), Some(true)));
        assert_eq!(status["synced_channels"][0]["channel"], "#api-contract");
    }

    async fn serve(app: axum::Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        base
    }

    #[tokio::test]
    async fn pairing_needs_the_confirmation_code() {
        use axum::http::StatusCode;
        use axum::routing::post;
        let approved: Arc<Mutex<Value>> = Arc::new(Mutex::new(json!({"status": "pending"})));
        let relay_state = approved.clone();
        let base: Arc<Mutex<String>> = Default::default();
        let own = base.clone();
        let app = axum::Router::new()
            .route("/pair/start", post(move || async move {
                let url = format!("{}/oauth/start?state=ab", own.lock().unwrap());
                axum::Json(json!({"state": "ab", "claim_secret": "s3cret", "authorize_url": url, "expires_in": 300}))
            }))
            .route("/pair/claim", post(move |axum::Json(body): axum::Json<Value>| async move {
                let current = relay_state.lock().unwrap().clone();
                let (code, answer) = match body["confirm_code"].as_str() {
                    _ if current["status"] != "awaiting_code" => (StatusCode::OK, current),
                    None => (StatusCode::OK, current),
                    Some("ABC234") => (StatusCode::OK, json!({"status": "ready", "bot_token": "xoxb-FAKE"})),
                    Some(_) => (StatusCode::FORBIDDEN, json!({"error": "invalid_code", "attempts_remaining": 4})),
                };
                (code, axum::Json(answer))
            }));
        let relay = serve(app).await;
        *base.lock().unwrap() = relay.clone();
        let handle = SlackBridgeHandle::default();
        async fn ask(h: &SlackBridgeHandle, code: Option<&str>) -> Value {
            claim_pair(h, code).await.map(|(_, v)| v).unwrap_or_else(|v| v)
        }
        assert_eq!(ask(&handle, None).await["status"], "idle");
        let started = oauth_start(&handle, relay.clone()).await.unwrap();
        assert!(!started.to_string().contains("s3cret"), "{started}");
        assert_eq!(ask(&handle, None).await["status"], "pending");
        *approved.lock().unwrap() = json!({"status": "awaiting_code", "team_name": "AcmeApp"});
        assert_eq!(ask(&handle, None).await["team_name"], "AcmeApp");
        let wrong = ask(&handle, Some("ZZZZZZ")).await;
        assert_eq!((wrong["status"].as_str(), wrong["attempts_remaining"].as_u64()), (Some("invalid_code"), Some(4)));
        assert_eq!(ask(&handle, Some("ABC234")).await["status"], "ready");
        assert_eq!(normalize_code(" abc-234 ").as_deref(), Some("ABC234"));
        assert!(normalize_code("abc").is_none() && normalize_code("").is_none());
        *approved.lock().unwrap() = json!({"status": "error", "error": "not_admin"});
        assert!(ask(&handle, None).await["error"].as_str().unwrap().contains("admin or owner"));
        assert!(handle.pending().is_none());
        // A relay must not send the browser anywhere else.
        *base.lock().unwrap() = "https://evil.example".into();
        assert!(oauth_start(&handle, relay).await.is_err());
    }

    #[tokio::test]
    async fn channel_sync_makes_private_channels_and_never_takes_over_others() {
        use axum::extract::Path as AxPath;
        use axum::routing::post;
        let calls: Arc<Mutex<Vec<(String, Value)>>> = Default::default();
        let log = calls.clone();
        let app = axum::Router::new().route("/:method", post(
            move |AxPath(method): AxPath<String>, axum::Json(body): axum::Json<Value>| async move {
                log.lock().unwrap().push((method.clone(), body.clone()));
                axum::Json(match (method.as_str(), body["name"].as_str()) {
                    // #dev already exists in the workspace; #full is taken under every name.
                    ("conversations.create", Some("dev" | "full" | "memnos-full" | "memnos-a-full")) => {
                        json!({"ok": false, "error": "name_taken"})
                    }
                    ("conversations.create", Some("locked")) => json!({"ok": false, "error": "missing_scope"}),
                    ("conversations.create", Some(n)) => json!({"ok": true, "channel": {"id": format!("C_{n}")}}),
                    _ => json!({"ok": true}),
                })
            },
        ));
        let api = serve(app).await;
        let mut c = cfg(&["U01234567"]);
        c.channel_map = BTreeMap::from([
            ("C0KEEP".to_string(), "proj:a/#kept".to_string()),
            ("C0ALSO".to_string(), "proj:a/#kept".to_string()),
        ]);
        let listed = [
            json!({"id": "C0KEEP", "name": "renamed", "is_private": false}),
            json!({"id": "C0ALSO", "name": "kept-too", "is_private": true}),
            json!({"id": "C0DEV", "name": "dev"}),
        ];
        let desired = pairs(&[("proj:a", "#kept"), ("proj:a", "#dev"), ("proj:a", "#new"), ("proj:a", "#full")]);
        let mut managed = BTreeMap::new();
        let out = sync_with_slack(&api, "xoxb-FAKE", &c, &desired, &listed, true, "T1", &mut managed).await.unwrap();
        assert_eq!(
            out.channel_map,
            BTreeMap::from([
                ("C0KEEP".to_string(), "proj:a/#kept".to_string()),
                ("C0ALSO".to_string(), "proj:a/#kept".to_string()),
                ("C_memnos-dev".to_string(), "proj:a/#dev".to_string()),
                ("C_new".to_string(), "proj:a/#new".to_string()),
            ])
        );
        assert!(out.warnings.iter().any(|w| w.starts_with("#full")), "{:?}", out.warnings);
        let sent = calls.lock().unwrap().clone();
        let of = |m: &str| sent.iter().filter(|(n, _)| n == m).map(|(_, b)| b.clone()).collect::<Vec<_>>();
        assert!(of("conversations.create").iter().all(|b| b["is_private"] == true));
        // Only the public mapped channel is joined; #dev's existing channel is never touched.
        assert_eq!(of("conversations.join"), [json!({"channel": "C0KEEP"})]);
        assert_eq!(of("conversations.invite").len(), 4);
        assert!(!sent.iter().any(|(_, b)| b["channel"] == "C0DEV"));
        let locked = pairs(&[("proj:a", "#locked")]);
        let err = sync_with_slack(&api, "xoxb-FAKE", &c, &locked, &[], true, "T1", &mut managed).await;
        assert!(err.unwrap_err().contains("Connect with Slack"));
    }

    #[tokio::test]
    async fn memnos_channels_are_reused_after_unsync_and_reconnect() {
        use axum::routing::post;
        let creates = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = creates.clone();
        let app = axum::Router::new()
            .route("/conversations.create", post(move || async move {
                let id = format!("C{}", n.fetch_add(1, Ordering::SeqCst));
                axum::Json(json!({"ok": true, "channel": {"id": id}}))
            }))
            .route("/conversations.invite", post(|| async { axum::Json(json!({"ok": true})) }));
        let api = serve(app).await;
        let desired = pairs(&[("proj:a", "#memnos-dev")]);
        async fn sync(api: &str, c: &mut SlackBridgeConfig, team: &str, listed: &[Value], desired: &[(String, String)]) -> Value {
            let mut managed = BTreeMap::new();
            let out = sync_with_slack(api, "xoxb-FAKE", c, desired, listed, true, team, &mut managed).await.unwrap();
            record_managed(c, team, managed);
            c.channel_map = out.channel_map;
            out.synced.into_iter().next().unwrap_or(Value::Null)
        }
        let mut c = cfg(&["U01234567"]);
        c.channel_map.clear();
        assert_eq!(sync(&api, &mut c, "T1", &[], &desired).await["slack_channel_id"], "C0");
        let listed = [json!({"id": "C0", "name": "memnos-dev", "is_private": true})];

        // Unticked, then ticked again.
        sync(&api, &mut c, "T1", &listed, &[]).await;
        assert!(c.channel_map.is_empty());
        let again = sync(&api, &mut c, "T1", &listed, &desired).await;
        assert_eq!((again["slack_channel_id"].as_str(), again["created"].as_bool()), (Some("C0"), Some(false)));
        assert_eq!(again["invited"], 1);

        // Disconnected, then the same workspace again; the record survives a reload.
        c.forget_workspace();
        assert!(c.channel_map.is_empty() && c.allowed_user_ids.is_empty() && !c.enabled);
        c = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(sync(&api, &mut c, "T1", &listed, &desired).await["slack_channel_id"], "C0");
        assert_eq!(creates.load(Ordering::SeqCst), 1);

        // Another workspace never gets it.
        c.forget_workspace();
        assert_eq!(sync(&api, &mut c, "T2", &listed, &desired).await["slack_channel_id"], "C1");

        // Archived (unlisted) or made public: replaced by a fresh private one.
        c.channel_map.clear();
        assert_eq!(sync(&api, &mut c, "T1", &[], &desired).await["slack_channel_id"], "C2");
        c.channel_map.clear();
        let public = [json!({"id": "C2", "name": "memnos-dev", "is_private": false})];
        assert_eq!(sync(&api, &mut c, "T1", &public, &desired).await["slack_channel_id"], "C3");
        assert_eq!(c.managed_channels["T1"]["proj:a/#memnos-dev"], "C3");
        assert_eq!(c.managed_channels["T2"]["proj:a/#memnos-dev"], "C1");
    }

    #[tokio::test]
    async fn relay_socket_authenticates_and_routes_events() {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut seen = None;
            #[allow(clippy::result_large_err)]
            let record = |req: &Request, res: Response| {
                let h = |k: &str| req.headers()[k].to_str().unwrap().to_string();
                seen = Some((req.uri().path().to_string(), h("authorization"), h("x-slack-team-id")));
                Ok(res)
            };
            let mut ws = tokio_tungstenite::accept_hdr_async(tcp, record).await.unwrap();
            ws.send(Message::Text(r#"{"type":"hello"}"#.into())).await.unwrap();
            let event = json!({"envelope_id": "e1", "type": "events_api", "payload": {"event": {"type": "app_mention"}}});
            ws.send(Message::Text(event.to_string())).await.unwrap();
            ws.close(None).await.unwrap();
            // Nothing is ACKed back: only control frames may follow.
            while let Some(Ok(m)) = ws.next().await {
                assert!(!matches!(m, Message::Text(_)), "{m}");
            }
            seen.unwrap()
        });
        let mut c = cfg(&["U01234567"]);
        c.mode = SlackTransportMode::Relay;
        c.relay_url = Some(url);
        c.team_id = Some("T0000001".into());
        let bridge = Bridge {
            cfg: c,
            memnos_url: String::new(),
            memnos_token: String::new(),
            app_token: "relay-token".into(),
            bot_token: String::new(),
            state: SharedState::default(),
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let mut backoff = 8;
        bridge.connect_once(&tx, &mut backoff).await.unwrap();
        assert_eq!(backoff, 1);
        assert!(bridge.state.lock().unwrap().connected);
        assert!(matches!(rx.try_recv(), Ok(Envelope::Events { event, .. }) if event["type"] == "app_mention"));
        let (path, auth, team) = server.await.unwrap();
        assert_eq!((path.as_str(), auth.as_str(), team.as_str()), ("/connect", "Bearer relay-token", "T0000001"));
    }

    #[tokio::test]
    async fn a_dropped_lock_connection_is_noticed() {
        let Ok(dsn) = std::env::var("MEMNOS_TEST_DSN") else {
            return;
        };
        let pool = crate::db::build_pool(&dsn, 4).unwrap();
        let lock = try_bridge_lock(&pool).await.unwrap().expect("lock free");
        assert!(try_bridge_lock(&pool).await.unwrap().is_none());
        let pid: i32 = lock.query_one("SELECT pg_backend_pid()", &[]).await.unwrap().get(0);
        let other = pool.get().await.unwrap();
        other.execute("SELECT pg_terminate_backend($1)", &[&pid]).await.unwrap();
        tokio::time::timeout(Duration::from_secs(20), lock_lost(&lock)).await.expect("loss noticed");
        assert!(try_bridge_lock(&pool).await.unwrap().is_some());
    }

    #[test]
    fn config_round_trips_with_private_perms() {
        let dir = std::env::temp_dir().join(format!("memnos-slack-test-{}", std::process::id()));
        let path = dir.join("slack.json");
        assert_eq!(SlackBridgeConfig::load_from(&path).unwrap(), SlackBridgeConfig::default());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "{}").unwrap();
        // The retired `redact_outbound` switch is ignored, not honoured.
        std::fs::write(&path, r#"{"redact_outbound": false}"#).unwrap();
        assert_eq!(SlackBridgeConfig::load_from(&path).unwrap(), SlackBridgeConfig::default());
        let c = cfg(&["U01234567"]);
        c.save_to(&path).unwrap();
        assert_eq!(SlackBridgeConfig::load_from(&path).unwrap(), c);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::write(&path, "{broken").unwrap();
        assert!(SlackBridgeConfig::load_from(&path).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_dms_may_widen_recall() {
        let c = cfg(&["U01234567"]);
        let private = |e: &Value| matches!(route_event(e, "UBOT", &c), Action::Ask { private: true, .. });
        assert!(private(&event("message", "im", "D1", "q")));
        assert!(!private(&event("app_mention", "channel", "C9", "<@UBOT> q")));
        assert!(!private(&event("app_mention", "group", "G9", "<@UBOT> q")));
    }

    #[test]
    fn admin_token_needs_opt_in() {
        let s = |v: &str| Some(v.to_string());
        assert!(choose_bridge_token(None, None, None, s("adm"), false).is_err());
        assert!(choose_bridge_token(None, s("  "), s("adm"), s("adm"), false).is_err());
        assert_eq!(choose_bridge_token(None, None, None, s("adm"), true).unwrap(), ("adm".into(), true));
        assert_eq!(choose_bridge_token(None, None, s("agent"), s("adm"), false).unwrap().0, "agent");
        assert_eq!(choose_bridge_token(None, s("env"), s("agent"), None, false).unwrap().0, "env");
        assert_eq!(choose_bridge_token(s("flag"), s("env"), None, None, false).unwrap().0, "flag");
    }

    #[test]
    fn lost_subscriptions_and_stalls_are_detected() {
        let mapped = ["#a".to_string(), "#b".to_string()];
        assert_eq!(missing_channels(&json!({"channels": ["#a", "#general"]}), mapped.iter()), [&mapped[1]]);
        assert!(missing_channels(&json!({"channels": ["#a", "#b"]}), mapped.iter()).is_empty());
        assert!(missing_channels(&json!({}), mapped.iter()).is_empty());
        let page = |n: usize| json!({"messages": (1..=n).map(|i| json!({"id": i})).collect::<Vec<_>>()});
        assert!(page_stalled(&page(POLL_LIMIT), POLL_LIMIT as i64));
        assert!(!page_stalled(&page(POLL_LIMIT), 5));
        assert!(!page_stalled(&page(3), 5));
    }

    #[test]
    fn post_retries_are_capped() {
        let e = |c: &str| format!("slack chat.postMessage: {c}");
        for c in ["restricted_action", "channel_not_found", "not_in_channel", "is_archived", "account_inactive", "invalid_auth"] {
            assert!(!should_retry_post(&e(c), 1), "{c}");
        }
        assert!(should_retry_post(&e("some_new_error"), 2));
        assert!(!should_retry_post(&e("some_new_error"), 3));
        assert!(should_retry_post(&e("ratelimited"), 50));
        assert!(should_retry_post(&e("transport: error sending request"), 50));
    }

    #[test]
    fn posts_never_unfurl_and_denials_are_throttled() {
        let b = post_body("C01234567", Some("1.1"), "see https://example.com");
        assert_eq!(b["unfurl_links"], false);
        assert_eq!(b["unfurl_media"], false);
        assert_eq!(b["thread_ts"], "1.1");
        let (mut seen, t) = (HashMap::new(), Instant::now());
        assert!(deny_allowed(&mut seen, "U1", t));
        assert!(!deny_allowed(&mut seen, "U1", t + Duration::from_secs(10)));
        assert!(deny_allowed(&mut seen, "U2", t));
        assert!(deny_allowed(&mut seen, "U1", t + DENY_COOLDOWN));
    }

    #[test]
    fn channel_targets_parse() {
        assert_eq!(
            parse_channel_target("#api-contract", "proj:default").unwrap(),
            ("proj:default".into(), "#api-contract".into())
        );
        assert_eq!(
            parse_channel_target("proj:payments-sync/#api-contract", "proj:default").unwrap(),
            ("proj:payments-sync".into(), "#api-contract".into())
        );
        for bad in ["api-contract", "/#x", "@someone", ""] {
            assert!(parse_channel_target(bad, "proj:default").is_err(), "{bad:?}");
        }
        assert_eq!(cfg(&[]).mapping("C01234567").unwrap().1, "#api-contract");
    }
}
