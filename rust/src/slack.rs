//! Slack mobile bridge over Socket Mode (`memnos slack`): outbound WebSocket only, no open ports.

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
use tokio_tungstenite::tungstenite::Message;

pub const APP_TOKEN_SECRET: &str = "slack_app_token";
pub const BOT_TOKEN_SECRET: &str = "slack_bot_token";
/// Memnos session the bridge publishes and subscribes as.
const SESSION: &str = "slack-bridge";
const SLACK_API: &str = "https://slack.com/api";
const MAX_REPLY_CHARS: usize = 3500;
const POLL_LIMIT: usize = 100;
const HEARTBEAT_EVERY: Duration = Duration::from_secs(600);
const DENY_COOLDOWN: Duration = Duration::from_secs(300);

// ---------------------------------------------------------------- config

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SlackBridgeConfig {
    pub enabled: bool,
    pub allowed_user_ids: Vec<String>,
    pub default_namespace: String,
    /// Slack channel ID -> `#topic` or `namespace/#topic`.
    pub channel_map: BTreeMap<String, String>,
    pub memnos_url: Option<String>,
}

impl Default for SlackBridgeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            allowed_user_ids: vec![],
            default_namespace: "proj:default".to_string(),
            channel_map: BTreeMap::new(),
            memnos_url: None,
        }
    }
}

impl SlackBridgeConfig {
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
    let app_token = vault_get(ctx.pool, APP_TOKEN_SECRET).await?;
    let bot_token = vault_get(ctx.pool, BOT_TOKEN_SECRET).await?;
    let (Some(app_token), Some(bot_token)) = (app_token, bot_token) else {
        return Err((400, "add both Slack tokens (Bot and App-Level) first".into()));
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
        ("manifest_url", json!(render_slack_manifest_url())),
        ("manifest_yaml", json!(render_slack_app_manifest())),
    ] {
        v[k] = x;
    }
    v
}

async fn status(ctx: &ServerCtx<'_>) -> Result<Value, ApiError> {
    let cfg = SlackBridgeConfig::load_from(&SlackBridgeConfig::path()).map_err(internal)?;
    let c = ctx.pool.get().await.map_err(internal)?;
    let names = crate::vault::Vault::list(&c).await.map_err(internal)?;
    let has = |n: &str| names.iter().any(|s| s.name == n);
    Ok(status_json(&cfg, &ctx.handle.snapshot(), has(APP_TOKEN_SECRET), has(BOT_TOKEN_SECRET)))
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
    {
        let _admin = ctx.handle.admin.lock().await;
        if ctx.handle.cancels.load(Ordering::SeqCst) != cancels {
            return Err((409, "cancelled: Slack was stopped or disconnected meanwhile".into()));
        }
        let (cfg, _) = apply_configure(load()?, body).map_err(|e| (400, e))?;
        for (name, value) in &tokens {
            vault_set(ctx.pool, name, value).await?;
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
            set_enabled(false)?;
            ctx.handle.stop().await;
            status(&ctx).await
        }
        ("disconnect", true) => {
            ctx.handle.cancels.fetch_add(1, Ordering::SeqCst);
            let _admin = ctx.handle.admin.lock().await;
            set_enabled(false)?;
            ctx.handle.stop().await;
            update(&ctx.handle.state, |s| *s = SlackBridgeRuntimeState::default());
            if let Some(t) = vault_get(ctx.pool, BRIDGE_TOKEN_SECRET).await.ok().flatten() {
                let _ = crate::control::Control::revoke_token(ctx.pool, &t).await;
            }
            let c = ctx.pool.get().await.map_err(internal)?;
            for name in [APP_TOKEN_SECRET, BOT_TOKEN_SECRET, BRIDGE_TOKEN_SECRET] {
                crate::vault::Vault::delete(&c, name).await.map_err(internal)?;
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
    let v: Value = http()
        .post(format!("{SLACK_API}/{method}"))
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

    /// One Socket Mode connection; returns when Slack asks for a reconnect or the link drops.
    async fn connect_once(
        &self,
        tx: &tokio::sync::mpsc::Sender<Envelope>,
        backoff: &mut u64,
    ) -> Result<(), String> {
        let open = slack_call("apps.connections.open", &self.app_token, json!({})).await?;
        let url = open["url"].as_str().ok_or("slack returned no socket url")?;
        let (mut ws, _) = tokio::time::timeout(Duration::from_secs(20), tokio_tungstenite::connect_async(url))
            .await
            .map_err(|_| "socket connect timed out".to_string())?
            .map_err(|e| format!("socket connect failed: {e}"))?;
        loop {
            // Slack pings every few seconds, so silence means a dead link (e.g. after sleep).
            let msg = tokio::time::timeout(Duration::from_secs(90), ws.next())
                .await
                .map_err(|_| "socket idle".to_string())?;
            let Some(msg) = msg else { return Ok(()) };
            match msg.map_err(|e| e.to_string())? {
                Message::Text(raw) => {
                    let env = parse_envelope(&raw);
                    let ack = match &env {
                        Envelope::Events { id, .. } | Envelope::Slash { id, .. } => Some(id),
                        Envelope::Other { id } => id.as_ref(),
                        _ => None,
                    };
                    if let Some(id) = ack {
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
            ["app_mentions:read", "channels:history", "groups:history", "im:history", "im:read", "chat:write", "commands", "users:read", "channels:read", "groups:read"]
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
        let out = status_json(&c, &state, true, true).to_string();
        assert!(!out.contains("xoxb-FAKE"), "{out}");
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
