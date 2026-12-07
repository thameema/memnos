//! Unified HTTP/SSE server-push wake client (`memnos wake-daemon`).
//!
//! Connects outbound to `<MEMNOS_URL>/wake/stream` (identical code path for embedded
//! `127.0.0.1` and remote `https://` / Tailscale servers) with Bearer auth,
//! `Last-Event-ID` cursor resume, 45s heartbeat watchdog, jittered exponential backoff,
//! automatic `/wake/poll` fallback for SSE-incompatible proxies, pluggable local
//! `WakeBackend` delivery (`orca`, `tmux`, `headless`, `noop`), and mandatory `POST /wake/ack`.

use futures_util::StreamExt;
use rand::Rng;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

/// Metadata-only wire payload emitted by `GET /wake/stream` and `GET /wake/poll`.
/// Strictly contains zero message body text (Test I).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct WakeWireEvent {
    pub event_id: i64,
    pub session: String,
    pub namespace: String,
    pub channel: String,
    pub ref_id: i64,
    #[serde(default)]
    pub reason: String,
}

/// Structured delivery result reported back to `POST /wake/ack`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeDeliveryOutcome {
    Rang,
    Busy,
    NoTerminal,
    Error(String),
}

impl WakeDeliveryOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Rang => "rang",
            Self::Busy => "busy",
            Self::NoTerminal => "no_terminal",
            Self::Error(_) => "error",
        }
    }

    pub fn detail(&self) -> Option<&str> {
        match self {
            Self::Error(s) if !s.is_empty() => Some(s.as_str()),
            _ => None,
        }
    }
}

/// Pluggable local terminal doorbell backend.
pub trait WakeBackend: Send + Sync {
    fn name(&self) -> &'static str;
    fn ring(
        &self,
        event: &WakeWireEvent,
        doorbell: &str,
        sessions: &[Value],
        local_machine_id: &str,
    ) -> WakeDeliveryOutcome;
}

/// Validate wake event identifiers strictly before typing anything into a local terminal (Must-Fix #3).
/// Rejects newlines, control characters, spaces, and shell/prompt injection payloads.
pub fn validate_wake_event_metadata(ev: &WakeWireEvent) -> Result<(), String> {
    if !crate::control::is_valid_wake_channel(&ev.channel) {
        return Err(format!("invalid wake channel {:?}", ev.channel));
    }
    let sess = ev.session.trim().trim_start_matches('@');
    let sess_ok = !sess.is_empty()
        && sess.len() <= 64
        && sess
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !sess_ok {
        return Err(format!("invalid wake session {:?}", ev.session));
    }
    let ns_ok = !ev.namespace.is_empty()
        && ev.namespace.len() <= 128
        && ev
            .namespace
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':'));
    if !ns_ok {
        return Err(format!("invalid wake namespace {:?}", ev.namespace));
    }
    Ok(())
}

/// Format the metadata-only wake doorbell string (zero message content, Test I).
pub fn format_wake_doorbell(ev: &WakeWireEvent) -> String {
    let target = ev.session.trim().trim_start_matches('@');
    format!(
        "New Memnos message (#{} on {}) for @{} in {} — poll and process via memnos MCP.",
        ev.ref_id, ev.channel, target, ev.namespace
    )
}

/// Redact any accidental appearance of the bearer token from log/error strings.
pub fn sanitize_wake_log(msg: &str, token: &str) -> String {
    if token.is_empty() {
        return msg.to_string();
    }
    msg.replace(token, "<redacted>")
}

/// Configuration for the HTTP/SSE wake client. `Debug` always redacts `token`.
#[derive(Clone)]
pub struct WakeClientConfig {
    pub base_url: String,
    pub token: String,
    pub machine_id: String,
    pub namespace: Option<String>,
    pub session: Option<String>,
    pub initial_cursor: i64,
    pub cursor_file: Option<PathBuf>,
    pub heartbeat_timeout: Duration,
    pub poll_timeout_secs: u64,
    pub poll_fallback_threshold: usize,
    pub poll_fallback_cycles: usize,
    pub min_backoff: Duration,
    pub max_backoff: Duration,
    /// Initial delay before retrying a wake that returned `Busy` (Must-Fix #2).
    pub busy_retry_interval: Duration,
    /// Upper bound on backoff between `Busy` retries.
    pub busy_retry_max_interval: Duration,
    /// Maximum total age to keep retrying a `Busy` wake before acking `error: busy_timeout`.
    pub busy_retry_max_age: Duration,
}

impl fmt::Debug for WakeClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WakeClientConfig")
            .field("base_url", &self.base_url)
            .field("token", &"<redacted>")
            .field("machine_id", &self.machine_id)
            .field("namespace", &self.namespace)
            .field("session", &self.session)
            .field("initial_cursor", &self.initial_cursor)
            .field("cursor_file", &self.cursor_file)
            .field("heartbeat_timeout", &self.heartbeat_timeout)
            .field("poll_timeout_secs", &self.poll_timeout_secs)
            .field("busy_retry_interval", &self.busy_retry_interval)
            .field("busy_retry_max_age", &self.busy_retry_max_age)
            .finish()
    }
}

impl WakeClientConfig {
    pub fn new(base_url: String, token: String, machine_id: String) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            token,
            machine_id,
            namespace: None,
            session: None,
            initial_cursor: 0,
            cursor_file: None,
            heartbeat_timeout: Duration::from_secs(45),
            poll_timeout_secs: 25,
            poll_fallback_threshold: 3,
            poll_fallback_cycles: 6,
            min_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
            busy_retry_interval: Duration::from_secs(5),
            busy_retry_max_interval: Duration::from_secs(15),
            busy_retry_max_age: Duration::from_secs(120),
        }
    }
}

/// Parsed SSE frame from `/wake/stream`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseFrame {
    Ready { max_event_id: i64 },
    Wake { id: Option<i64>, event: WakeWireEvent },
    Reconnect,
    Comment,
    Other(String),
}

/// Incremental line/frame parser for `text/event-stream` chunks (handles `\n\n` and `\r\n\r\n`).
#[derive(Default)]
pub struct SseParser {
    buf: String,
}

impl SseParser {
    pub fn new() -> Self {
        Self { buf: String::new() }
    }

    pub fn push_str(&mut self, chunk: &str) -> Vec<SseFrame> {
        // Normalize CRLF -> LF for clean frame splitting.
        if chunk.contains('\r') {
            self.buf.push_str(&chunk.replace("\r\n", "\n"));
        } else {
            self.buf.push_str(chunk);
        }
        let mut out = Vec::new();
        while let Some(pos) = self.buf.find("\n\n") {
            let raw = self.buf[..pos].to_string();
            self.buf.drain(..pos + 2);
            if let Some(frame) = Self::parse_block(&raw) {
                out.push(frame);
            }
        }
        out
    }

    fn parse_block(raw: &str) -> Option<SseFrame> {
        let mut ev_name = String::from("message");
        let mut ev_id: Option<i64> = None;
        let mut data_lines: Vec<&str> = Vec::new();
        let mut saw_comment = false;

        for line in raw.lines() {
            if line.starts_with(':') {
                saw_comment = true;
                continue;
            }
            if let Some(v) = line.strip_prefix("event:") {
                ev_name = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("id:") {
                ev_id = v.trim().parse::<i64>().ok();
            } else if let Some(v) = line.strip_prefix("data:") {
                data_lines.push(v.trim_start());
            }
        }

        if data_lines.is_empty() {
            return if saw_comment {
                Some(SseFrame::Comment)
            } else {
                None
            };
        }

        let data = data_lines.join("\n");
        match ev_name.as_str() {
            "ready" => serde_json::from_str::<Value>(&data)
                .ok()
                .and_then(|v| v.get("max_event_id").and_then(|x| x.as_i64()))
                .map(|max_event_id| SseFrame::Ready { max_event_id }),
            "wake" => serde_json::from_str::<WakeWireEvent>(&data)
                .ok()
                .map(|event| SseFrame::Wake { id: ev_id, event }),
            "reconnect" => Some(SseFrame::Reconnect),
            other => Some(SseFrame::Other(other.to_string())),
        }
    }
}

/// Format the one-line status log emitted when the SSE stream receives `event: ready`.
/// Strips any URL userinfo (`user:pass@`), query string, and fragment before logging.
pub fn format_sse_connected_log(
    base_url: &str,
    machine_id: &str,
    cursor: i64,
    server_max_event_id: i64,
) -> String {
    let no_query = base_url
        .split(['?', '#'])
        .next()
        .unwrap_or(base_url);
    let clean_url = if let Some(scheme_pos) = no_query.find("://") {
        let after_scheme = &no_query[scheme_pos + 3..];
        let authority_end = after_scheme.find('/').unwrap_or(after_scheme.len());
        let authority = &after_scheme[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            format!(
                "{}{}{}",
                &no_query[..scheme_pos + 3],
                &authority[at_pos + 1..],
                &after_scheme[authority_end..]
            )
        } else {
            no_query.to_string()
        }
    } else {
        no_query.to_string()
    };
    format!(
        "[memnos-wake] connected SSE stream to {} (machine_id={}, cursor={}, server_max_event_id={})",
        clean_url, machine_id, cursor, server_max_event_id
    )
}

/// Compute exponential backoff with +/-20% jitter clamped to `[min_backoff, max_backoff]`.
pub fn compute_backoff(attempt: u32, min_backoff: Duration, max_backoff: Duration) -> Duration {
    let shift = attempt.min(6);
    let base_ms = min_backoff
        .as_millis()
        .saturating_mul(1u128 << shift)
        .min(max_backoff.as_millis());
    let jitter_pct: f64 = rand::thread_rng().gen_range(0.8..=1.2);
    let jittered = ((base_ms as f64) * jitter_pct).round() as u64;
    let floor = min_backoff.as_millis().min(u64::MAX as u128) as u64;
    let ceil = max_backoff.as_millis().min(u64::MAX as u128) as u64;
    Duration::from_millis(jittered.clamp(floor, ceil.max(floor)))
}

fn load_cursor(path: Option<&Path>, fallback: i64) -> i64 {
    let Some(p) = path else {
        return fallback;
    };
    std::fs::read_to_string(p)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .map(|v| v.max(fallback))
        .unwrap_or(fallback)
}

fn save_cursor(path: Option<&Path>, cursor: i64) {
    let Some(p) = path else {
        return;
    };
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = p.with_extension("tmp");
    if std::fs::write(&tmp, format!("{}\n", cursor)).is_ok() {
        let _ = std::fs::rename(&tmp, p);
    }
}

fn build_wake_url(
    base: &str,
    path: &str,
    machine_id: &str,
    session: Option<&str>,
    namespace: Option<&str>,
    cursor: Option<i64>,
    timeout_secs: Option<u64>,
) -> Result<String, String> {
    let mut u = url::Url::parse(&format!("{}{}", base.trim_end_matches('/'), path))
        .map_err(|e| format!("invalid MEMNOS_URL '{}': {}", base, e))?;
    {
        let mut qp = u.query_pairs_mut();
        qp.append_pair("machine_id", machine_id);
        if let Some(s) = session.map(str::trim).filter(|s| !s.is_empty()) {
            qp.append_pair("session", s.trim_start_matches('@'));
        }
        if let Some(ns) = namespace.map(str::trim).filter(|s| !s.is_empty()) {
            qp.append_pair("namespace", ns);
        }
        if let Some(c) = cursor {
            if c > 0 {
                qp.append_pair("cursor", &c.to_string());
            }
        }
        if let Some(t) = timeout_secs {
            qp.append_pair("timeout", &t.to_string());
        }
    }
    Ok(u.to_string())
}

async fn fetch_namespace_sessions(
    api_client: &Client,
    cfg: &WakeClientConfig,
    namespace: &str,
    cache: &mut HashMap<String, (Instant, Vec<Value>)>,
) -> Vec<Value> {
    if let Some((ts, cached)) = cache.get(namespace) {
        if ts.elapsed() < Duration::from_secs(5) {
            return cached.clone();
        }
    }
    let url = format!("{}/session/list", cfg.base_url);
    let mut req = api_client
        .post(&url)
        .json(&json!({ "namespace": namespace, "include_expired": false }));
    if !cfg.token.is_empty() {
        req = req.bearer_auth(&cfg.token);
    }
    let sessions = match req.send().await {
        Ok(resp) if resp.status().is_success() => resp
            .json::<Value>()
            .await
            .ok()
            .and_then(|v| v.get("sessions").and_then(|s| s.as_array()).cloned())
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    cache.insert(namespace.to_string(), (Instant::now(), sessions.clone()));
    sessions
}

async fn post_wake_ack(
    api_client: &Client,
    cfg: &WakeClientConfig,
    event_id: i64,
    outcome: &WakeDeliveryOutcome,
) {
    let url = format!("{}/wake/ack", cfg.base_url);
    let mut body = json!({
        "event_id": event_id,
        "outcome": outcome.as_str(),
    });
    if let Some(d) = outcome.detail() {
        body["detail"] = json!(sanitize_wake_log(d, &cfg.token));
    }
    let mut req = api_client.post(&url).json(&body);
    if !cfg.token.is_empty() {
        req = req.bearer_auth(&cfg.token);
    }
    if let Err(e) = req.send().await {
        eprintln!(
            "[memnos-wake] ack failed for event #{}: {}",
            event_id,
            sanitize_wake_log(&e.to_string(), &cfg.token)
        );
    }
}

#[derive(Debug, Clone)]
struct PendingBusyWake {
    event: WakeWireEvent,
    first_seen: Instant,
    next_retry: Instant,
    attempts: u32,
}

/// Tracks seen event IDs alongside unresolved `Busy` wakes so the persisted cursor
/// NEVER advances past a pending busy wake (Must-Fix #2) and cleanly resets if the
/// server DB was restored (`max_event_id < seen_cursor`, Should-Fix #4).
#[derive(Debug)]
struct WakeCursorState {
    seen_cursor: i64,
    pending_busy: HashMap<i64, PendingBusyWake>,
}

impl WakeCursorState {
    fn new(initial_cursor: i64) -> Self {
        Self {
            seen_cursor: initial_cursor,
            pending_busy: HashMap::new(),
        }
    }

    fn safe_persisted_cursor(&self) -> i64 {
        match self.pending_busy.keys().min().copied() {
            Some(oldest_busy) => oldest_busy.saturating_sub(1).min(self.seen_cursor),
            None => self.seen_cursor,
        }
    }

    fn persist(&self, path: Option<&Path>) {
        save_cursor(path, self.safe_persisted_cursor());
    }

    fn next_busy_retry(&self) -> Option<tokio::time::Instant> {
        self.pending_busy
            .values()
            .map(|p| p.next_retry)
            .min()
            .map(tokio::time::Instant::from_std)
    }

    fn reconcile_server_max_id(&mut self, max_event_id: i64, cursor_file: Option<&Path>) {
        if max_event_id < self.seen_cursor {
            eprintln!(
                "[memnos-wake] server max_event_id ({}) < local cursor ({}); resetting cursor after DB reset",
                max_event_id, self.seen_cursor
            );
            self.seen_cursor = max_event_id;
            self.pending_busy.retain(|&id, _| id <= max_event_id);
            self.persist(cursor_file);
        }
    }
}

async fn handle_wake_event(
    api_client: &Client,
    cfg: &WakeClientConfig,
    backend: &Arc<dyn WakeBackend>,
    ev: &WakeWireEvent,
    session_cache: &mut HashMap<String, (Instant, Vec<Value>)>,
    cursor_state: &mut WakeCursorState,
) {
    if ev.event_id <= cursor_state.seen_cursor || cursor_state.pending_busy.contains_key(&ev.event_id)
    {
        return;
    }
    if let Some(ref ns_filter) = cfg.namespace {
        if !ns_filter.is_empty() && ev.namespace != *ns_filter {
            cursor_state.seen_cursor = cursor_state.seen_cursor.max(ev.event_id);
            cursor_state.persist(cfg.cursor_file.as_deref());
            return;
        }
    }
    // Must-Fix #3: validate channel/session/namespace strictly before formatting/typing doorbell
    if let Err(reason) = validate_wake_event_metadata(ev) {
        let outcome = WakeDeliveryOutcome::Error(format!("invalid_wake_metadata: {}", reason));
        post_wake_ack(api_client, cfg, ev.event_id, &outcome).await;
        eprintln!(
            "[memnos-wake] rejected unsafe wake event #{}: {}",
            ev.event_id,
            sanitize_wake_log(&reason, &cfg.token)
        );
        cursor_state.seen_cursor = cursor_state.seen_cursor.max(ev.event_id);
        cursor_state.persist(cfg.cursor_file.as_deref());
        return;
    }

    let doorbell = format_wake_doorbell(ev);
    let sessions = fetch_namespace_sessions(api_client, cfg, &ev.namespace, session_cache).await;
    let outcome = backend.ring(ev, &doorbell, &sessions, &cfg.machine_id);
    post_wake_ack(api_client, cfg, ev.event_id, &outcome).await;
    println!(
        "[memnos-wake] event #{} -> @{} ({} / {}) backend={} outcome={}",
        ev.event_id,
        ev.session,
        ev.namespace,
        ev.channel,
        backend.name(),
        outcome.as_str()
    );

    cursor_state.seen_cursor = cursor_state.seen_cursor.max(ev.event_id);
    if outcome == WakeDeliveryOutcome::Busy {
        // Must-Fix #2: keep in pending_busy so safe_persisted_cursor stays < ev.event_id and we retry until idle
        let now = Instant::now();
        cursor_state.pending_busy.insert(
            ev.event_id,
            PendingBusyWake {
                event: ev.clone(),
                first_seen: now,
                next_retry: now + cfg.busy_retry_interval,
                attempts: 1,
            },
        );
    }
    cursor_state.persist(cfg.cursor_file.as_deref());
}

async fn retry_due_busy_wakes(
    api_client: &Client,
    cfg: &WakeClientConfig,
    backend: &Arc<dyn WakeBackend>,
    session_cache: &mut HashMap<String, (Instant, Vec<Value>)>,
    cursor_state: &mut WakeCursorState,
) {
    let now = Instant::now();
    let due_ids: Vec<i64> = cursor_state
        .pending_busy
        .iter()
        .filter(|(_, p)| p.next_retry <= now)
        .map(|(&id, _)| id)
        .collect();
    if due_ids.is_empty() {
        return;
    }

    for id in due_ids {
        let Some(entry) = cursor_state.pending_busy.get(&id).cloned() else {
            continue;
        };
        let doorbell = format_wake_doorbell(&entry.event);
        let sessions =
            fetch_namespace_sessions(api_client, cfg, &entry.event.namespace, session_cache).await;
        let outcome = backend.ring(&entry.event, &doorbell, &sessions, &cfg.machine_id);
        match outcome {
            WakeDeliveryOutcome::Busy => {
                if entry.first_seen.elapsed() >= cfg.busy_retry_max_age {
                    let err_out = WakeDeliveryOutcome::Error("busy_timeout".to_string());
                    post_wake_ack(api_client, cfg, id, &err_out).await;
                    println!(
                        "[memnos-wake] event #{} -> @{} gave up after {:?} busy (acked error: busy_timeout)",
                        id, entry.event.session, cfg.busy_retry_max_age
                    );
                    cursor_state.pending_busy.remove(&id);
                    cursor_state.persist(cfg.cursor_file.as_deref());
                } else {
                    let shift = entry.attempts.min(4);
                    let delay = cfg
                        .busy_retry_interval
                        .saturating_mul(1u32 << shift)
                        .min(cfg.busy_retry_max_interval);
                    if let Some(p) = cursor_state.pending_busy.get_mut(&id) {
                        p.attempts = p.attempts.saturating_add(1);
                        p.next_retry = Instant::now() + delay;
                    }
                }
            }
            final_outcome => {
                post_wake_ack(api_client, cfg, id, &final_outcome).await;
                println!(
                    "[memnos-wake] busy retry event #{} -> @{} ({} / {}) backend={} outcome={}",
                    id,
                    entry.event.session,
                    entry.event.namespace,
                    entry.event.channel,
                    backend.name(),
                    final_outcome.as_str()
                );
                cursor_state.pending_busy.remove(&id);
                cursor_state.persist(cfg.cursor_file.as_deref());
            }
        }
    }
}

enum SseExit {
    Shutdown,
    GracefulReconnect,
    AuthError(StatusCode),
    RateLimited,
    IncompatibleProxy(String),
    TransportError(String),
    HeartbeatTimeout,
}

async fn run_sse_session(
    stream_client: &Client,
    api_client: &Client,
    cfg: &WakeClientConfig,
    backend: &Arc<dyn WakeBackend>,
    cursor_state: &mut WakeCursorState,
    session_cache: &mut HashMap<String, (Instant, Vec<Value>)>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> SseExit {
    let url = match build_wake_url(
        &cfg.base_url,
        "/wake/stream",
        &cfg.machine_id,
        cfg.session.as_deref(),
        cfg.namespace.as_deref(),
        None,
        None,
    ) {
        Ok(u) => u,
        Err(e) => return SseExit::TransportError(e),
    };

    let mut req = stream_client
        .get(&url)
        .header("Accept", "text/event-stream");
    if !cfg.token.is_empty() {
        req = req.bearer_auth(&cfg.token);
    }
    let resume_cursor = cursor_state.safe_persisted_cursor();
    if resume_cursor > 0 {
        req = req.header("Last-Event-ID", resume_cursor.to_string());
    }

    let resp = tokio::select! {
        _ = shutdown_rx.changed() => return SseExit::Shutdown,
        res = req.send() => match res {
            Ok(r) => r,
            Err(e) => return SseExit::TransportError(sanitize_wake_log(&e.to_string(), &cfg.token)),
        }
    };

    let status = resp.status();
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return SseExit::AuthError(status);
    }
    if status == StatusCode::TOO_MANY_REQUESTS {
        return SseExit::RateLimited;
    }
    if !status.is_success() {
        return SseExit::IncompatibleProxy(format!("HTTP {}", status.as_u16()));
    }
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !content_type.contains("text/event-stream") {
        return SseExit::IncompatibleProxy(format!(
            "unexpected content-type '{}' (expected text/event-stream)",
            content_type
        ));
    }

    let mut stream = resp.bytes_stream();
    let mut parser = SseParser::new();
    let mut watchdog_deadline = tokio::time::Instant::now() + cfg.heartbeat_timeout;

    loop {
        let busy_wait = async {
            match cursor_state.next_busy_retry() {
                Some(t) => tokio::time::sleep_until(t).await,
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    return SseExit::Shutdown;
                }
            }
            _ = tokio::time::sleep_until(watchdog_deadline) => {
                return SseExit::HeartbeatTimeout;
            }
            _ = busy_wait => {
                retry_due_busy_wakes(api_client, cfg, backend, session_cache, cursor_state).await;
            }
            chunk = stream.next() => {
                match chunk {
                    Some(Ok(bytes)) => {
                        watchdog_deadline = tokio::time::Instant::now() + cfg.heartbeat_timeout;
                        let text = String::from_utf8_lossy(&bytes);
                        for frame in parser.push_str(&text) {
                            match frame {
                                SseFrame::Ready { max_event_id } => {
                                    cursor_state.reconcile_server_max_id(
                                        max_event_id,
                                        cfg.cursor_file.as_deref(),
                                    );
                                    println!(
                                        "{}",
                                        format_sse_connected_log(
                                            &cfg.base_url,
                                            &cfg.machine_id,
                                            cursor_state.seen_cursor,
                                            max_event_id,
                                        )
                                    );
                                }
                                SseFrame::Wake { id, event } => {
                                    let mut ev = event;
                                    if let Some(fid) = id {
                                        if ev.event_id == 0 {
                                            ev.event_id = fid;
                                        }
                                    }
                                    handle_wake_event(
                                        api_client,
                                        cfg,
                                        backend,
                                        &ev,
                                        session_cache,
                                        cursor_state,
                                    )
                                    .await;
                                }
                                SseFrame::Reconnect => {
                                    return SseExit::GracefulReconnect;
                                }
                                SseFrame::Comment | SseFrame::Other(_) => {}
                            }
                        }
                    }
                    Some(Err(e)) => {
                        return SseExit::TransportError(sanitize_wake_log(&e.to_string(), &cfg.token));
                    }
                    None => {
                        return SseExit::TransportError("SSE stream closed by peer".to_string());
                    }
                }
            }
        }
    }
}

async fn run_poll_cycle(
    api_client: &Client,
    cfg: &WakeClientConfig,
    backend: &Arc<dyn WakeBackend>,
    cursor_state: &mut WakeCursorState,
    session_cache: &mut HashMap<String, (Instant, Vec<Value>)>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    retry_due_busy_wakes(api_client, cfg, backend, session_cache, cursor_state).await;
    let url = build_wake_url(
        &cfg.base_url,
        "/wake/poll",
        &cfg.machine_id,
        cfg.session.as_deref(),
        cfg.namespace.as_deref(),
        Some(cursor_state.safe_persisted_cursor()),
        Some(cfg.poll_timeout_secs),
    )?;
    let mut req = api_client.get(&url);
    if !cfg.token.is_empty() {
        req = req.bearer_auth(&cfg.token);
    }
    let resp = tokio::select! {
        _ = shutdown_rx.changed() => return Ok(()),
        res = req.send() => res.map_err(|e| sanitize_wake_log(&e.to_string(), &cfg.token))?,
    };
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let payload: Value = resp
        .json()
        .await
        .map_err(|e| sanitize_wake_log(&e.to_string(), &cfg.token))?;
    if let Some(max_id) = payload.get("max_event_id").and_then(|v| v.as_i64()) {
        cursor_state.reconcile_server_max_id(max_id, cfg.cursor_file.as_deref());
    }
    if let Some(arr) = payload.get("events").and_then(|v| v.as_array()) {
        for raw in arr {
            if let Ok(ev) = serde_json::from_value::<WakeWireEvent>(raw.clone()) {
                handle_wake_event(api_client, cfg, backend, &ev, session_cache, cursor_state).await;
            }
        }
    }
    if let Some(c) = payload.get("cursor").and_then(|v| v.as_i64()) {
        if c > cursor_state.seen_cursor {
            cursor_state.seen_cursor = c;
            cursor_state.persist(cfg.cursor_file.as_deref());
        }
    }
    retry_due_busy_wakes(api_client, cfg, backend, session_cache, cursor_state).await;
    Ok(())
}

/// Run the resilient HTTP/SSE wake client loop until `shutdown_rx` signals `true`.
pub async fn run_http_wake_daemon(
    cfg: WakeClientConfig,
    backend: Arc<dyn WakeBackend>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), String> {
    let stream_client = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("failed to build streaming HTTP client: {}", e))?;
    let api_client = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(cfg.poll_timeout_secs.saturating_add(15)))
        .build()
        .map_err(|e| format!("failed to build API HTTP client: {}", e))?;

    let initial = load_cursor(cfg.cursor_file.as_deref(), cfg.initial_cursor);
    let mut cursor_state = WakeCursorState::new(initial);
    let mut session_cache: HashMap<String, (Instant, Vec<Value>)> = HashMap::new();
    let mut sse_failures: usize = 0;
    let mut backoff_attempt: u32 = 0;

    println!(
        "[memnos-wake] connecting SSE wake client to {} (machine_id={}, backend={}, namespace={}, cursor={})",
        cfg.base_url,
        cfg.machine_id,
        backend.name(),
        cfg.namespace.as_deref().unwrap_or("*"),
        cursor_state.safe_persisted_cursor()
    );

    loop {
        if *shutdown_rx.borrow() {
            return Ok(());
        }

        if sse_failures >= cfg.poll_fallback_threshold {
            eprintln!(
                "[memnos-wake] SSE failed {}x; falling back to /wake/poll for {} cycles",
                sse_failures, cfg.poll_fallback_cycles
            );
            for _ in 0..cfg.poll_fallback_cycles {
                if *shutdown_rx.borrow() {
                    return Ok(());
                }
                if let Err(e) = run_poll_cycle(
                    &api_client,
                    &cfg,
                    &backend,
                    &mut cursor_state,
                    &mut session_cache,
                    &mut shutdown_rx,
                )
                .await
                {
                    eprintln!("[memnos-wake] /wake/poll error: {}", e);
                    let wait = compute_backoff(backoff_attempt, cfg.min_backoff, cfg.max_backoff);
                    backoff_attempt = backoff_attempt.saturating_add(1);
                    tokio::select! {
                        _ = shutdown_rx.changed() => return Ok(()),
                        _ = tokio::time::sleep(wait) => {}
                    }
                } else {
                    backoff_attempt = 0;
                }
            }
            sse_failures = 0;
            continue;
        }

        let started = Instant::now();
        let exit = run_sse_session(
            &stream_client,
            &api_client,
            &cfg,
            &backend,
            &mut cursor_state,
            &mut session_cache,
            &mut shutdown_rx,
        )
        .await;

        if started.elapsed() >= Duration::from_secs(5) {
            backoff_attempt = 0;
            sse_failures = 0;
        }

        match exit {
            SseExit::Shutdown => return Ok(()),
            SseExit::GracefulReconnect => {
                backoff_attempt = 0;
                sse_failures = 0;
                let jitter_ms: u64 = rand::thread_rng().gen_range(100..=300);
                tokio::select! {
                    _ = shutdown_rx.changed() => return Ok(()),
                    _ = tokio::time::sleep(Duration::from_millis(jitter_ms)) => {}
                }
            }
            SseExit::AuthError(code) => {
                eprintln!(
                    "[memnos-wake] auth rejected ({}) by {}; verify MEMNOS_TOKEN / session ownership",
                    code.as_u16(),
                    cfg.base_url
                );
                let wait = compute_backoff(backoff_attempt.max(2), cfg.min_backoff, cfg.max_backoff);
                backoff_attempt = backoff_attempt.saturating_add(1);
                tokio::select! {
                    _ = shutdown_rx.changed() => return Ok(()),
                    _ = tokio::time::sleep(wait) => {}
                }
            }
            SseExit::RateLimited => {
                // Should-Fix #7: 429 stream cap is transient backoff, never auth error or SSE proxy failure
                let wait = compute_backoff(backoff_attempt, cfg.min_backoff, cfg.max_backoff);
                backoff_attempt = backoff_attempt.saturating_add(1);
                eprintln!(
                    "[memnos-wake] stream cap reached (429) on {}; backing off {:?}",
                    cfg.base_url, wait
                );
                tokio::select! {
                    _ = shutdown_rx.changed() => return Ok(()),
                    _ = tokio::time::sleep(wait) => {}
                }
            }
            SseExit::IncompatibleProxy(reason) => {
                sse_failures += 1;
                eprintln!(
                    "[memnos-wake] SSE stream unavailable ({}); attempt {}/{}",
                    reason, sse_failures, cfg.poll_fallback_threshold
                );
                if sse_failures < cfg.poll_fallback_threshold {
                    let wait = compute_backoff(backoff_attempt, cfg.min_backoff, cfg.max_backoff);
                    backoff_attempt = backoff_attempt.saturating_add(1);
                    tokio::select! {
                        _ = shutdown_rx.changed() => return Ok(()),
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
            }
            SseExit::HeartbeatTimeout => {
                eprintln!(
                    "[memnos-wake] heartbeat watchdog fired ({:?} idle); reconnecting with Last-Event-ID={}",
                    cfg.heartbeat_timeout,
                    cursor_state.safe_persisted_cursor()
                );
                let wait = compute_backoff(backoff_attempt, cfg.min_backoff, cfg.max_backoff);
                backoff_attempt = backoff_attempt.saturating_add(1);
                tokio::select! {
                    _ = shutdown_rx.changed() => return Ok(()),
                    _ = tokio::time::sleep(wait) => {}
                }
            }
            SseExit::TransportError(reason) => {
                eprintln!("[memnos-wake] SSE disconnected ({}); reconnecting", reason);
                let wait = compute_backoff(backoff_attempt, cfg.min_backoff, cfg.max_backoff);
                backoff_attempt = backoff_attempt.saturating_add(1);
                tokio::select! {
                    _ = shutdown_rx.changed() => return Ok(()),
                    _ = tokio::time::sleep(wait) => {}
                }
            }
        }
    }
}

// ---------------------------------------------------------------- Built-in Backends

/// No-op backend for headless/server machines without a local terminal multiplexer.
/// Always reports `no_terminal` so the server records delivery honestly via `/wake/ack`.
pub struct NoopWakeBackend;

impl WakeBackend for NoopWakeBackend {
    fn name(&self) -> &'static str {
        "noop"
    }

    fn ring(
        &self,
        _event: &WakeWireEvent,
        _doorbell: &str,
        _sessions: &[Value],
        _local_machine_id: &str,
    ) -> WakeDeliveryOutcome {
        WakeDeliveryOutcome::NoTerminal
    }
}

/// Orca terminal multiplexer backend (strict multi-session terminal matching).
pub struct OrcaWakeBackend {
    pub orca_bin: PathBuf,
}

impl OrcaWakeBackend {
    pub fn new(orca_bin: PathBuf) -> Self {
        Self { orca_bin }
    }
}

fn fetch_orca_terminals(orca_bin: &Path) -> Vec<Value> {
    let Ok(out) = Command::new(orca_bin)
        .args(["terminal", "list", "--json"])
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let Ok(parsed) = serde_json::from_slice::<Value>(&out.stdout) else {
        return Vec::new();
    };
    if let Some(arr) = parsed.as_array() {
        return arr.clone();
    }
    parsed
        .get("result")
        .and_then(|r| r.get("terminals"))
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default()
}

fn is_orca_terminal_idle(term: &Value) -> bool {
    if !term.get("connected").and_then(|v| v.as_bool()).unwrap_or(true)
        || !term.get("writable").and_then(|v| v.as_bool()).unwrap_or(true)
    {
        return false;
    }
    if let Some(st) = term
        .get("state")
        .or_else(|| term.get("status"))
        .and_then(|v| v.as_str())
    {
        return matches!(st, "waiting" | "tui-idle" | "idle");
    }
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let last_out = term.get("lastOutputAt").and_then(|v| v.as_u64()).unwrap_or(0);
    if last_out > 0 && now_ms.saturating_sub(last_out) < 4500 {
        return false;
    }
    let preview = term.get("preview").and_then(|v| v.as_str()).unwrap_or("");
    let tail: String = preview
        .lines()
        .rev()
        .take(3)
        .collect::<Vec<_>>()
        .join("\n");
    let low_tail = tail.to_ascii_lowercase();
    if low_tail.contains("running")
        || low_tail.contains("esc to interrupt")
        || low_tail.contains("esc to cancel")
        || tail
            .chars()
            .any(|ch| "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏⣽⣾⣷⣯⣟⡿⢿⣻".contains(ch))
    {
        return false;
    }
    true
}

fn orca_handle_from_pid(pid: Option<i64>) -> Option<String> {
    #[cfg(unix)]
    {
        let p = pid.filter(|&n| n > 1 && n <= u32::MAX as i64)?;
        let out = Command::new("ps")
            .args(["eww", "-o", "command=", "-p", &p.to_string()])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let line = String::from_utf8_lossy(&out.stdout);
        for tok in line.split_whitespace() {
            if let Some(val) = tok
                .strip_prefix("ORCA_TERMINAL_HANDLE=")
                .or_else(|| tok.strip_prefix("ORCA_TERMINAL_ID="))
            {
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
        None
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

fn match_orca_handle(
    terms: &[Value],
    harness: &str,
    cwd: &str,
    meta: &Value,
    pid: Option<i64>,
    claimed_handles: &HashSet<String>,
    claimed_panes: &HashSet<String>,
    cwd_session_count: usize,
) -> Option<Value> {
    let explicit_opt = meta
        .get("orca_terminal_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| orca_handle_from_pid(pid));
    if let Some(ref explicit) = explicit_opt {
        return terms
            .iter()
            .find(|t| {
                t.get("handle").and_then(|v| v.as_str()) == Some(explicit.as_str())
                    || t.get("id").and_then(|v| v.as_str()) == Some(explicit.as_str())
                    || t.get("terminal_id").and_then(|v| v.as_str()) == Some(explicit.as_str())
            })
            .cloned();
    }
    if let Some(pane_key) = meta
        .get("orca_pane_key")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return terms
            .iter()
            .find(|t| {
                if t.get("paneKey").and_then(|v| v.as_str()) == Some(pane_key) {
                    return true;
                }
                if let Some((tab_id, leaf_id)) = pane_key.split_once(':') {
                    t.get("tabId").and_then(|v| v.as_str()) == Some(tab_id)
                        && t.get("leafId").and_then(|v| v.as_str()) == Some(leaf_id)
                } else {
                    false
                }
            })
            .cloned();
    }
    if cwd_session_count > 1 {
        return None;
    }
    let expected_ident = match harness {
        "claude-code" | "claude" => "claude",
        "antigravity" | "agy" => "antigravity",
        other => other,
    };
    let meta_wt_id = meta
        .get("orca_worktree_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let matches: Vec<&Value> = terms
        .iter()
        .filter(|t| {
            let t_handle = t
                .get("handle")
                .or_else(|| t.get("id"))
                .or_else(|| t.get("terminal_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !t_handle.is_empty() && claimed_handles.contains(t_handle) {
                return false;
            }
            if let (Some(tab), Some(leaf)) = (
                t.get("tabId").and_then(|v| v.as_str()),
                t.get("leafId").and_then(|v| v.as_str()),
            ) {
                if claimed_panes.contains(&format!("{}:{}", tab, leaf)) {
                    return false;
                }
            }
            let wt = t.get("worktreePath").and_then(|v| v.as_str()).unwrap_or("");
            let wt_id = t.get("worktreeId").and_then(|v| v.as_str()).unwrap_or("");
            let ident = t
                .get("agentIdentity")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let path_ok =
                (!cwd.is_empty() && wt == cwd) || (!meta_wt_id.is_empty() && wt_id == meta_wt_id);
            path_ok && !expected_ident.is_empty() && ident == expected_ident
        })
        .collect();
    if matches.len() == 1 {
        Some(matches[0].clone())
    } else {
        None
    }
}

impl WakeBackend for OrcaWakeBackend {
    fn name(&self) -> &'static str {
        "orca"
    }

    fn ring(
        &self,
        event: &WakeWireEvent,
        doorbell: &str,
        sessions: &[Value],
        local_machine_id: &str,
    ) -> WakeDeliveryOutcome {
        let mut claimed_handles: HashSet<String> = HashSet::new();
        let mut claimed_panes: HashSet<String> = HashSet::new();
        let mut cwd_counts: HashMap<String, usize> = HashMap::new();
        let mut target_sess: Option<&Value> = None;

        for s in sessions {
            let mid = s.get("machine_id").and_then(|v| v.as_str()).unwrap_or("");
            if !mid.is_empty() && mid != local_machine_id {
                continue;
            }
            let cwd = s.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
            if !cwd.is_empty() {
                *cwd_counts.entry(cwd.to_string()).or_insert(0) += 1;
            }
            let meta = s.get("metadata").unwrap_or(&Value::Null);
            if let Some(h) = meta
                .get("orca_terminal_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                claimed_handles.insert(h.to_string());
            }
            if let Some(pk) = meta
                .get("orca_pane_key")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                claimed_panes.insert(pk.to_string());
            }
            let name = s
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim_start_matches('@');
            if name.eq_ignore_ascii_case(event.session.trim_start_matches('@')) {
                target_sess = Some(s);
            }
        }

        let Some(sess) = target_sess else {
            return WakeDeliveryOutcome::NoTerminal;
        };
        let terms = fetch_orca_terminals(&self.orca_bin);
        if terms.is_empty() {
            return WakeDeliveryOutcome::NoTerminal;
        }
        let harness = sess.get("harness").and_then(|v| v.as_str()).unwrap_or("");
        let cwd = sess.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
        let meta = sess.get("metadata").unwrap_or(&Value::Null);
        let pid = sess.get("pid").and_then(|v| v.as_i64());
        let cwd_n = cwd_counts.get(cwd).copied().unwrap_or(0);

        let Some(term) = match_orca_handle(
            &terms,
            harness,
            cwd,
            meta,
            pid,
            &claimed_handles,
            &claimed_panes,
            cwd_n,
        ) else {
            return WakeDeliveryOutcome::NoTerminal;
        };

        if !is_orca_terminal_idle(&term) {
            return WakeDeliveryOutcome::Busy;
        }
        let handle = term
            .get("handle")
            .or_else(|| term.get("id"))
            .or_else(|| term.get("terminal_id"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if handle.is_empty() {
            return WakeDeliveryOutcome::NoTerminal;
        }

        let ok = Command::new(&self.orca_bin)
            .args([
                "terminal",
                "send",
                "--terminal",
                handle,
                "--text",
                doorbell,
                "--enter",
                "--wait-submit",
                "5",
                "--json",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            WakeDeliveryOutcome::Rang
        } else {
            WakeDeliveryOutcome::Error("orca terminal send failed".to_string())
        }
    }
}

/// Tmux terminal multiplexer backend.
pub struct TmuxWakeBackend;

impl WakeBackend for TmuxWakeBackend {
    fn name(&self) -> &'static str {
        "tmux"
    }

    fn ring(
        &self,
        event: &WakeWireEvent,
        doorbell: &str,
        sessions: &[Value],
        local_machine_id: &str,
    ) -> WakeDeliveryOutcome {
        let target = sessions.iter().find(|s| {
            let mid = s.get("machine_id").and_then(|v| v.as_str()).unwrap_or("");
            if !mid.is_empty() && mid != local_machine_id {
                return false;
            }
            s.get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim_start_matches('@')
                .eq_ignore_ascii_case(event.session.trim_start_matches('@'))
        });
        let Some(sess) = target else {
            return WakeDeliveryOutcome::NoTerminal;
        };
        let pane = sess
            .get("metadata")
            .and_then(|m| m.get("tmux_pane"))
            .or_else(|| sess.get("tmux_pane"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(pane_id) = pane else {
            return WakeDeliveryOutcome::NoTerminal;
        };

        let Ok(out) = Command::new("tmux")
            .args([
                "list-panes",
                "-a",
                "-F",
                "#{pane_id} #{pane_in_mode} #{pane_current_command}",
            ])
            .stderr(Stdio::null())
            .output()
        else {
            return WakeDeliveryOutcome::Error("tmux list-panes failed".to_string());
        };
        if !out.status.success() {
            return WakeDeliveryOutcome::NoTerminal;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut found = false;
        let mut idle = false;
        for line in text.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.first().copied() == Some(pane_id) {
                found = true;
                let in_mode = parts.get(1).copied() == Some("1");
                let cmd = parts
                    .get(2)
                    .copied()
                    .unwrap_or("")
                    .trim_start_matches('-')
                    .to_ascii_lowercase();
                idle = !in_mode
                    && matches!(
                        cmd.as_str(),
                        "bash"
                            | "zsh"
                            | "sh"
                            | "fish"
                            | "dash"
                            | "ksh"
                            | "tcsh"
                            | "nu"
                            | "pwsh"
                            | "elvish"
                    );
                break;
            }
        }
        if !found {
            return WakeDeliveryOutcome::NoTerminal;
        }
        if !idle {
            return WakeDeliveryOutcome::Busy;
        }
        // Must-Fix #3: send literal text via `-l` (never interpret tmux key names) and Enter separately
        let ok_text = Command::new("tmux")
            .args(["send-keys", "-l", "-t", pane_id, "--", doorbell])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        let ok_enter = ok_text
            && Command::new("tmux")
                .args(["send-keys", "-t", pane_id, "Enter"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
        if ok_enter {
            WakeDeliveryOutcome::Rang
        } else {
            WakeDeliveryOutcome::Error("tmux send-keys failed".to_string())
        }
    }
}

/// Configuration for the headless CLI wake backend (`--backend headless`).
/// `Debug` always redacts `token`.
#[derive(Clone)]
pub struct HeadlessWakeConfig {
    pub base_url: String,
    pub token: String,
    /// Optional default harness key (`claude-code`, `antigravity`, `codex`, `gemini`, `cursor`).
    pub default_harness: Option<String>,
    /// Mandatory canonicalized root directory; session `cwd` must stay inside this root.
    pub allowed_root: Option<PathBuf>,
    /// Optional fallback working directory when a session has no local `cwd` (must be inside `allowed_root`).
    pub default_cwd: Option<PathBuf>,
    /// Optional model override forwarded to the harness CLI.
    pub model: Option<String>,
    /// Maximum simultaneous headless child processes spawned by this daemon (`1..=16`).
    pub max_concurrent: usize,
    /// Per-turn watchdog timeout; hung children are terminated cleanly.
    pub timeout: Duration,
    /// Brief post-spawn grace window to catch immediate non-zero CLI failures before acking `rang`.
    pub early_exit_grace: Duration,
    /// Strip pay-per-token API key env vars by default so flat subscriptions are used.
    pub subscription_only: bool,
    /// Explicit opt-in for unattended permission-bypass flags (`false` by default; requires `allowed_root`).
    pub skip_permissions: bool,
    /// Directory for per-session redacted headless run logs (`None` disables file logging).
    pub log_dir: Option<PathBuf>,
    /// Optional explicit executable path override (primarily for deterministic testing).
    pub harness_bin_override: Option<PathBuf>,
}

impl fmt::Debug for HeadlessWakeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeadlessWakeConfig")
            .field("base_url", &self.base_url)
            .field("token", &"<redacted>")
            .field("default_harness", &self.default_harness)
            .field("allowed_root", &self.allowed_root)
            .field("default_cwd", &self.default_cwd)
            .field("model", &self.model)
            .field("max_concurrent", &self.max_concurrent)
            .field("timeout", &self.timeout)
            .field("early_exit_grace", &self.early_exit_grace)
            .field("subscription_only", &self.subscription_only)
            .field("skip_permissions", &self.skip_permissions)
            .field("log_dir", &self.log_dir)
            .field("harness_bin_override", &self.harness_bin_override)
            .finish()
    }
}

impl HeadlessWakeConfig {
    pub fn new(base_url: String, token: String) -> Self {
        Self {
            base_url,
            token,
            default_harness: None,
            allowed_root: None,
            default_cwd: None,
            model: None,
            max_concurrent: 2,
            timeout: Duration::from_secs(900),
            early_exit_grace: Duration::from_millis(250),
            subscription_only: true,
            skip_permissions: false,
            log_dir: None,
            harness_bin_override: None,
        }
    }
}

/// Build the sanitized environment map for a headless child process.
/// Strips all pay-per-token API keys when `subscription_only` is true.
pub fn build_headless_child_env<'a, I>(
    parent_env: I,
    subscription_only: bool,
    base_url: &str,
    token: &str,
    namespace: &str,
    session: &str,
) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (String, String)>,
{
    let parent_map: HashMap<String, String> = parent_env.into_iter().collect();
    let mut out = Vec::new();
    for &k in crate::spawner::SAFE_OS_ENV_ALLOWLIST {
        if let Some(val) = parent_map.get(k) {
            out.push((k.to_string(), val.clone()));
        }
    }
    if !subscription_only {
        for &k in crate::spawner::API_KEY_ENV_VARS {
            if let Some(val) = parent_map.get(k) {
                out.push((k.to_string(), val.clone()));
            }
        }
    }
    out.push(("TERM".to_string(), "dumb".to_string()));
    out.push(("NO_COLOR".to_string(), "1".to_string()));
    out.push(("MEMNOS_HEADLESS".to_string(), "1".to_string()));
    out.push(("MEMNOS_SESSION".to_string(), session.to_string()));
    out.push(("MEMNOS_NS".to_string(), namespace.to_string()));
    out.push(("MEMNOS_URL".to_string(), base_url.to_string()));
    if !token.is_empty() {
        out.push(("MEMNOS_TOKEN".to_string(), token.to_string()));
    }
    out
}

#[derive(Default)]
struct HeadlessRuntimeState {
    active: HashSet<String>,
    cli_session_ids: HashMap<String, String>,
}

struct ActiveSlotGuard {
    state: Arc<std::sync::Mutex<HeadlessRuntimeState>>,
    key: String,
}

impl Drop for ActiveSlotGuard {
    fn drop(&mut self) {
        if let Ok(mut st) = self.state.lock() {
            st.active.remove(&self.key);
        }
    }
}

/// Build the non-TTY argv list and stdin mode for a supported headless harness CLI.
/// Strictly passes only the validated metadata-only doorbell (zero shell interpolation).
pub fn build_headless_harness_args(
    harness_key: &str,
    doorbell: &str,
    resume_session_id: Option<&str>,
    model: Option<&str>,
    skip_permissions: bool,
) -> (Vec<String>, bool) {
    let model_trim = model.map(str::trim).filter(|s| !s.is_empty());
    let resume_clean = resume_session_id.and_then(crate::spawner::sanitize_session_id);
    let mut args = Vec::new();
    let mut pipe_stdin = false;
    match harness_key {
        "claude-code" => {
            pipe_stdin = true;
            args.extend([
                "-p".to_string(),
                "--output-format".to_string(),
                "stream-json".to_string(),
                "--verbose".to_string(),
                "--settings".to_string(),
                r#"{"hooks":{}}"#.to_string(),
            ]);
            if let Some(sid) = resume_clean {
                args.push("--resume".to_string());
                args.push(sid);
            }
            if skip_permissions {
                args.push("--dangerously-skip-permissions".to_string());
            }
            if let Some(m) = model_trim {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
        }
        "antigravity" => {
            args.push("--output-format=stream-json".to_string());
            if let Some(sid) = resume_clean {
                args.push(format!("--conversation={}", sid));
            }
            if skip_permissions {
                args.push("--dangerously-skip-permissions".to_string());
            }
            if let Some(m) = model_trim {
                args.push(format!("--model={}", m));
            }
            args.push(format!("--print={}", doorbell));
        }
        "codex" => {
            pipe_stdin = true;
            args.push("exec".to_string());
            args.push("--json".to_string());
            if skip_permissions {
                args.push("--full-auto".to_string());
            }
            if let Some(m) = model_trim {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
            args.push("-".to_string());
        }
        "gemini" => {
            args.push("--output-format".to_string());
            args.push("stream-json".to_string());
            if skip_permissions {
                args.push("--yolo".to_string());
            }
            if let Some(m) = model_trim {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
            args.push("-p".to_string());
            args.push(doorbell.to_string());
        }
        "cursor" => {
            args.push("--output-format".to_string());
            args.push("stream-json".to_string());
            if let Some(m) = model_trim {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
            args.push("-p".to_string());
            args.push(doorbell.to_string());
        }
        _ => {
            pipe_stdin = true;
        }
    }
    (args, pipe_stdin)
}

/// Extract a sanitized `session_id` / `conversation_id` from a stream-json output line.
pub fn extract_headless_session_id(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let parsed: Value = serde_json::from_str(trimmed).ok()?;
    for key in ["session_id", "conversation_id", "thread_id"] {
        if let Some(raw) = parsed.get(key).and_then(|v| v.as_str()) {
            if let Some(clean) = crate::spawner::sanitize_session_id(raw) {
                return Some(clean);
            }
        }
    }
    None
}

fn terminate_pid_tree(pid: u32) {
    #[cfg(unix)]
    if pid > 1 {
        unsafe {
            let _ = libc::kill(-(pid as i32), libc::SIGTERM);
        }
        std::thread::sleep(Duration::from_millis(150));
        unsafe {
            let _ = libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    if pid > 1 {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn terminate_std_child_tree(child: &mut std::process::Child) {
    terminate_pid_tree(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

/// Headless CLI wake backend (`--backend headless`).
///
/// Spawns or resumes a local non-TTY AI harness (`claude -p`, `agy --print=...`,
/// `codex exec`, `gemini -p`, `cursor-agent -p`) whenever a remote or local wake
/// event arrives for a session belonging to this machine—requiring zero open
/// terminal windows (no Orca or tmux needed).
pub struct HeadlessWakeBackend {
    pub cfg: HeadlessWakeConfig,
    state: Arc<std::sync::Mutex<HeadlessRuntimeState>>,
}

impl HeadlessWakeBackend {
    pub fn new(mut cfg: HeadlessWakeConfig) -> Self {
        cfg.max_concurrent = cfg.max_concurrent.clamp(1, 16);
        if cfg.timeout.is_zero() {
            cfg.timeout = Duration::from_secs(60);
        }
        Self {
            cfg,
            state: Arc::new(std::sync::Mutex::new(HeadlessRuntimeState::default())),
        }
    }

    /// Number of currently running headless worker processes managed by this backend.
    pub fn active_count(&self) -> usize {
        self.state.lock().map(|s| s.active.len()).unwrap_or(0)
    }

    /// Last captured CLI session/conversation ID for `(namespace, session)`, if any.
    pub fn captured_cli_session_id(&self, namespace: &str, session: &str) -> Option<String> {
        let key = format!("{}::{}", namespace, session.trim().trim_start_matches('@'));
        self.state
            .lock()
            .ok()
            .and_then(|s| s.cli_session_ids.get(&key).cloned())
    }

    fn resolve_harness(&self, session_val: &Value) -> Result<(String, PathBuf), String> {
        let requested_raw = self
            .cfg
            .default_harness
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                session_val
                    .get("harness")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
            });

        if let Some(ref override_bin) = self.cfg.harness_bin_override {
            let key = requested_raw
                .map(crate::spawner::normalize_harness_key)
                .filter(|k| !k.is_empty())
                .unwrap_or("claude-code");
            return Ok((key.to_string(), override_bin.clone()));
        }

        let installed = crate::spawner::discover_harnesses();
        if let Some(raw) = requested_raw {
            let key = crate::spawner::normalize_harness_key(raw);
            if !key.is_empty() {
                if let Some(spec) = installed.iter().find(|h| h.key == key && h.installed) {
                    if let Some(ref p) = spec.resolved_path {
                        return Ok((spec.key.clone(), p.clone()));
                    }
                }
                return Err(format!("headless harness '{}' is not installed on this host", key));
            }
        }
        if let Some(spec) = installed.into_iter().find(|h| h.installed && h.resolved_path.is_some()) {
            return Ok((spec.key, spec.resolved_path.unwrap()));
        }
        Err("no_headless_harness_installed".to_string())
    }

    fn resolve_cwd(&self, session_val: &Value) -> Result<PathBuf, String> {
        let Some(ref raw_root) = self.cfg.allowed_root else {
            return Err("missing_allowed_root".to_string());
        };
        let canon_root = std::fs::canonicalize(raw_root)
            .map_err(|_| "missing_allowed_root".to_string())?;
        if !canon_root.is_dir() {
            return Err("missing_allowed_root".to_string());
        }

        let candidate = if let Some(raw) = session_val
            .get("cwd")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            PathBuf::from(raw)
        } else if let Some(ref fallback) = self.cfg.default_cwd {
            fallback.clone()
        } else {
            canon_root.clone()
        };

        let canon_cwd = std::fs::canonicalize(&candidate)
            .map_err(|_| "missing_local_cwd".to_string())?;
        if !canon_cwd.is_dir() {
            return Err("missing_local_cwd".to_string());
        }
        if !canon_cwd.starts_with(&canon_root) {
            return Err("cwd_outside_allowed_root".to_string());
        }
        Ok(canon_cwd)
    }
}

impl WakeBackend for HeadlessWakeBackend {
    fn name(&self) -> &'static str {
        "headless"
    }

    fn ring(
        &self,
        event: &WakeWireEvent,
        doorbell: &str,
        sessions: &[Value],
        local_machine_id: &str,
    ) -> WakeDeliveryOutcome {
        if local_machine_id.trim().is_empty() {
            return WakeDeliveryOutcome::NoTerminal;
        }
        let target = event.session.trim().trim_start_matches('@');
        // Must-Fix #1: strict machine_id scoping — never match empty machine_id on headless hosts
        let Some(sess) = sessions.iter().find(|s| {
            let mid = s.get("machine_id").and_then(|v| v.as_str()).unwrap_or("").trim();
            let mid_ok = !mid.is_empty() && mid == local_machine_id;
            let name = s
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim_start_matches('@');
            mid_ok && name == target
        }) else {
            return WakeDeliveryOutcome::NoTerminal;
        };

        // Should-Fix #3: refuse skip_permissions unless allowed_root is configured
        if self.cfg.skip_permissions && self.cfg.allowed_root.is_none() {
            return WakeDeliveryOutcome::Error("skip_permissions_requires_allowed_root".to_string());
        }

        let (harness_key, bin_path) = match self.resolve_harness(sess) {
            Ok(pair) => pair,
            Err(e) => return WakeDeliveryOutcome::Error(e),
        };
        let cwd = match self.resolve_cwd(sess) {
            Ok(p) => p,
            Err(e) => return WakeDeliveryOutcome::Error(e),
        };

        let slot_key = format!("{}::{}", event.namespace, target);
        let resume_id = {
            let mut st = match self.state.lock() {
                Ok(g) => g,
                Err(_) => return WakeDeliveryOutcome::Error("headless_state_poisoned".to_string()),
            };
            if st.active.contains(&slot_key) || st.active.len() >= self.cfg.max_concurrent {
                return WakeDeliveryOutcome::Busy;
            }
            st.active.insert(slot_key.clone());
            st.cli_session_ids.get(&slot_key).cloned().or_else(|| {
                sess.get("metadata")
                    .and_then(|m| m.get("cli_session_id"))
                    .and_then(|v| v.as_str())
                    .and_then(crate::spawner::sanitize_session_id)
            })
        };

        let guard = ActiveSlotGuard {
            state: Arc::clone(&self.state),
            key: slot_key.clone(),
        };

        let (args, pipe_stdin) = build_headless_harness_args(
            &harness_key,
            doorbell,
            resume_id.as_deref(),
            self.cfg.model.as_deref(),
            self.cfg.skip_permissions,
        );

        let mut cmd = Command::new(&bin_path);
        cmd.current_dir(&cwd)
            .args(&args)
            .stdin(if pipe_stdin { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear();

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }

        let child_env = build_headless_child_env(
            std::env::vars(),
            self.cfg.subscription_only,
            &self.cfg.base_url,
            &self.cfg.token,
            &event.namespace,
            target,
        );
        for (k, v) in child_env {
            cmd.env(k, v);
        }

        let started_at = Instant::now();
        let mut child = match cmd.spawn() {
            Ok(ch) => ch,
            Err(e) => {
                drop(guard);
                return WakeDeliveryOutcome::Error(format!(
                    "headless_spawn_failed: {}",
                    sanitize_wake_log(&e.to_string(), &self.cfg.token)
                ));
            }
        };

        if pipe_stdin {
            if let Some(mut stdin_pipe) = child.stdin.take() {
                use std::io::Write;
                let _ = stdin_pipe.write_all(doorbell.as_bytes());
                let _ = stdin_pipe.write_all(b"\n");
                let _ = stdin_pipe.flush();
            }
        }

        let token_for_redact = self.cfg.token.clone();
        let log_path = self.cfg.log_dir.as_ref().map(|dir| {
            let safe_name: String = target
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            dir.join(format!("{}.log", safe_name))
        });
        let log_file: Option<Arc<std::sync::Mutex<std::fs::File>>> = log_path.and_then(|p| {
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&p)
                .ok()
                .map(|f| Arc::new(std::sync::Mutex::new(f)))
        });

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let state_ref = Arc::clone(&self.state);
        let drain_stdout = stdout.map(|out| {
            let st_c = Arc::clone(&state_ref);
            let key_c = slot_key.clone();
            let tok_c = token_for_redact.clone();
            let lf_c = log_file.clone();
            std::thread::spawn(move || {
                use std::io::{BufRead, BufReader, Write};
                let reader = BufReader::new(out);
                for line_res in reader.lines() {
                    let Ok(line) = line_res else { break };
                    if let Some(sid) = extract_headless_session_id(&line) {
                        if let Ok(mut st) = st_c.lock() {
                            st.cli_session_ids.insert(key_c.clone(), sid);
                        }
                    }
                    if let Some(ref lf) = lf_c {
                        if let Ok(mut f) = lf.lock() {
                            let clean = sanitize_wake_log(&line, &tok_c);
                            let _ = writeln!(f, "{}", clean);
                        }
                    }
                }
            })
        });
        let drain_stderr = stderr.map(|err| {
            let tok_c = token_for_redact.clone();
            let lf_c = log_file.clone();
            std::thread::spawn(move || {
                use std::io::{BufRead, BufReader, Write};
                let reader = BufReader::new(err);
                for line_res in reader.lines() {
                    let Ok(line) = line_res else { break };
                    if let Some(ref lf) = lf_c {
                        if let Ok(mut f) = lf.lock() {
                            let clean = sanitize_wake_log(&line, &tok_c);
                            let _ = writeln!(f, "[stderr] {}", clean);
                        }
                    }
                }
            })
        });

        // Should-Fix #4: catch immediate non-zero CLI failures (bad flags, missing auth, etc.)
        // before acking `rang`, and always log exit status + duration.
        let grace_deadline = Instant::now() + self.cfg.early_exit_grace;
        let mut early_status: Option<std::process::ExitStatus> = None;
        while Instant::now() < grace_deadline {
            match child.try_wait() {
                Ok(Some(st)) => {
                    early_status = Some(st);
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => break,
            }
        }
        if let Some(st) = early_status {
            if let Some(h) = drain_stdout {
                let _ = h.join();
            }
            if let Some(h) = drain_stderr {
                let _ = h.join();
            }
            let elapsed_ms = started_at.elapsed().as_millis();
            if let Some(ref lf) = log_file {
                use std::io::Write;
                if let Ok(mut f) = lf.lock() {
                    let _ = writeln!(
                        f,
                        "[headless] event=#{} exit code={:?} duration_ms={}",
                        event.event_id,
                        st.code(),
                        elapsed_ms
                    );
                }
            }
            drop(guard);
            return if st.success() {
                WakeDeliveryOutcome::Rang
            } else {
                WakeDeliveryOutcome::Error(format!(
                    "headless_early_exit: code={:?} duration_ms={}",
                    st.code(),
                    elapsed_ms
                ))
            };
        }

        let timeout = self.cfg.timeout;
        let ev_id = event.event_id;
        let child_pid = child.id();
        let spawn_reaper = std::thread::Builder::new()
            .name(format!("memnos-headless-{}", target))
            .spawn(move || {
                let _slot_guard = guard;
                let deadline = started_at + timeout;
                let mut timed_out = false;
                let mut final_code: Option<i32> = None;
                loop {
                    match child.try_wait() {
                        Ok(Some(st)) => {
                            final_code = st.code();
                            break;
                        }
                        Ok(None) => {
                            if Instant::now() >= deadline {
                                timed_out = true;
                                terminate_std_child_tree(&mut child);
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        Err(_) => {
                            terminate_std_child_tree(&mut child);
                            break;
                        }
                    }
                }
                if let Some(h) = drain_stdout {
                    let _ = h.join();
                }
                if let Some(h) = drain_stderr {
                    let _ = h.join();
                }
                let elapsed_ms = started_at.elapsed().as_millis();
                if let Some(ref lf) = log_file {
                    use std::io::Write;
                    if let Ok(mut f) = lf.lock() {
                        if timed_out {
                            let _ = writeln!(
                                f,
                                "[headless] event=#{} timed_out duration_ms={}",
                                ev_id, elapsed_ms
                            );
                        } else {
                            let _ = writeln!(
                                f,
                                "[headless] event=#{} exit code={:?} duration_ms={}",
                                ev_id, final_code, elapsed_ms
                            );
                        }
                    }
                }
            });

        if let Err(e) = spawn_reaper {
            terminate_pid_tree(child_pid);
            return WakeDeliveryOutcome::Error(format!("headless_reaper_failed: {}", e));
        }

        WakeDeliveryOutcome::Rang
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parser_handles_split_chunks_crlf_comments_and_reconnect() {
        let mut p = SseParser::new();
        assert!(p.push_str(": keepalive\r\n\r\n").eq(&vec![SseFrame::Comment]));

        // Split a wake frame across two chunks
        let part1 = "id: 101\nevent: wake\ndata: {\"event_id\":101,\"session\":\"agy-webapp\",";
        let part2 = "\"namespace\":\"proj:acme\",\"channel\":\"#payments-sync\",\"ref_id\":55,\"reason\":\"mention\"}\n\n";
        assert!(p.push_str(part1).is_empty());
        let frames = p.push_str(part2);
        assert_eq!(frames.len(), 1);
        match &frames[0] {
            SseFrame::Wake { id, event } => {
                assert_eq!(*id, Some(101));
                assert_eq!(event.event_id, 101);
                assert_eq!(event.session, "agy-webapp");
                assert_eq!(event.channel, "#payments-sync");
                assert_eq!(event.ref_id, 55);
            }
            other => panic!("expected Wake frame, got {:?}", other),
        }

        let rec = p.push_str("event: reconnect\ndata: {\"reason\":\"shutdown\"}\n\n");
        assert_eq!(rec, vec![SseFrame::Reconnect]);

        let ready = p.push_str("event: ready\ndata: {\"max_event_id\": 99}\n\n");
        assert_eq!(ready, vec![SseFrame::Ready { max_event_id: 99 }]);
    }

    #[test]
    fn wake_metadata_validation_and_cursor_state_handle_injection_busy_and_db_reset() {
        let good = WakeWireEvent {
            event_id: 10,
            session: "agy-webapp".into(),
            namespace: "proj:acme".into(),
            channel: "#payments-sync".into(),
            ref_id: 50,
            reason: "mention".into(),
        };
        assert!(validate_wake_event_metadata(&good).is_ok());

        for bad_ch in ["#pay\nrm -rf /", "#pay\r", "#has space", ""] {
            let mut ev = good.clone();
            ev.channel = bad_ch.into();
            assert!(
                validate_wake_event_metadata(&ev).is_err(),
                "channel {bad_ch:?} must be rejected"
            );
        }
        let mut bad_sess = good.clone();
        bad_sess.session = "agy\nEnter".into();
        assert!(validate_wake_event_metadata(&bad_sess).is_err());

        let mut bad_ns = good.clone();
        bad_ns.namespace = "proj:acme; echo pwn".into();
        assert!(validate_wake_event_metadata(&bad_ns).is_err());

        // Safe cursor stays below pending busy event ID until resolved, and resets on DB restore
        let mut st = WakeCursorState::new(5);
        st.seen_cursor = 12;
        st.pending_busy.insert(
            10,
            PendingBusyWake {
                event: good.clone(),
                first_seen: Instant::now(),
                next_retry: Instant::now() + Duration::from_secs(5),
                attempts: 1,
            },
        );
        assert_eq!(st.safe_persisted_cursor(), 9);
        st.pending_busy.remove(&10);
        assert_eq!(st.safe_persisted_cursor(), 12);

        // Server DB reset (max_event_id < seen_cursor) resets cursor cleanly
        st.reconcile_server_max_id(2, None);
        assert_eq!(st.seen_cursor, 2);
        assert_eq!(st.safe_persisted_cursor(), 2);
    }

    #[test]
    fn wake_doorbell_and_logging_are_metadata_only_and_never_leak_tokens() {
        let ev = WakeWireEvent {
            event_id: 77,
            session: "@agy-webapp".into(),
            namespace: "proj:acme".into(),
            channel: "#payments-sync".into(),
            ref_id: 412,
            reason: "mention".into(),
        };
        let doorbell = format_wake_doorbell(&ev);
        assert_eq!(
            doorbell,
            "New Memnos message (#412 on #payments-sync) for @agy-webapp in proj:acme — poll and process via memnos MCP."
        );

        let secret_tok = "memnos_live_supersecret_token_9911";
        let cfg = WakeClientConfig::new(
            "http://100.64.0.2:8900".into(),
            secret_tok.into(),
            "laptop-1".into(),
        );
        let dbg = format!("{:?}", cfg);
        assert!(!dbg.contains(secret_tok), "Debug output leaked bearer token!");
        assert!(dbg.contains("<redacted>"));

        let sanitized = sanitize_wake_log(&format!("err with bearer {}", secret_tok), secret_tok);
        assert!(!sanitized.contains(secret_tok));
        assert!(sanitized.contains("<redacted>"));
    }

    #[test]
    fn backoff_is_clamped_within_min_and_max() {
        let min = Duration::from_secs(1);
        let max = Duration::from_secs(30);
        for attempt in 0..10 {
            let d = compute_backoff(attempt, min, max);
            assert!(d >= min && d <= max, "backoff {:?} out of bounds for attempt {}", d, attempt);
        }
    }

    #[test]
    fn sse_connected_log_includes_cursor_and_strips_query() {
        let line = format_sse_connected_log(
            "http://alice:supersecret@100.64.0.2:8900?token=should-not-appear",
            "laptop-1",
            42,
            50,
        );
        assert_eq!(
            line,
            "[memnos-wake] connected SSE stream to http://100.64.0.2:8900 (machine_id=laptop-1, cursor=42, server_max_event_id=50)"
        );
        assert!(!line.contains("should-not-appear"));
        assert!(!line.contains("supersecret"));
        assert!(!line.contains("alice"));
    }

    #[test]
    fn headless_harness_args_respect_skip_permissions_resume_and_sanitization() {
        let doorbell = "New Memnos message (#12 on #payments-sync) for @worker-1 in proj:acme — poll and process via memnos MCP.";

        // Claude Code: safe default omits --dangerously-skip-permissions, pipes stdin, accepts valid resume ID
        let (args, pipe) =
            build_headless_harness_args("claude-code", doorbell, Some("sess_abc-123"), Some("sonnet"), false);
        assert!(pipe);
        assert!(args.contains(&"--resume".to_string()));
        assert!(args.contains(&"sess_abc-123".to_string()));
        assert!(args.contains(&"--model".to_string()));
        assert!(!args.contains(&"--dangerously-skip-permissions".to_string()));

        // Unsafe resume IDs are rejected (flag injection / shell metachars)
        let (args_bad, _) =
            build_headless_harness_args("claude-code", doorbell, Some("--evil;rm"), None, true);
        assert!(!args_bad.contains(&"--resume".to_string()));
        assert!(args_bad.contains(&"--dangerously-skip-permissions".to_string()));

        // Antigravity passes --print=<doorbell> and --conversation=<id> without stdin piping
        let (agy_args, agy_pipe) =
            build_headless_harness_args("antigravity", doorbell, Some("conv-42"), None, false);
        assert!(!agy_pipe);
        assert!(agy_args.contains(&"--conversation=conv-42".to_string()));
        assert!(agy_args.contains(&format!("--print={}", doorbell)));
        assert!(!agy_args.contains(&"--dangerously-skip-permissions".to_string()));

        // Codex pipes stdin and only adds --full-auto when skip_permissions=true
        let (codex_safe, codex_pipe) =
            build_headless_harness_args("codex", doorbell, None, None, false);
        assert!(codex_pipe);
        assert!(!codex_safe.contains(&"--full-auto".to_string()));
        let (codex_auto, _) = build_headless_harness_args("codex", doorbell, None, None, true);
        assert!(codex_auto.contains(&"--full-auto".to_string()));

        // Gemini only adds --yolo when skip_permissions=true
        let (gem_safe, gem_pipe) =
            build_headless_harness_args("gemini", doorbell, None, None, false);
        assert!(!gem_pipe);
        assert!(!gem_safe.contains(&"--yolo".to_string()));
        assert!(gem_safe.contains(&doorbell.to_string()));
    }

    #[test]
    fn headless_config_debug_redacts_token_and_extract_session_id_validates() {
        let secret = "memnos_live_headless_secret_4242";
        let cfg = HeadlessWakeConfig::new("http://100.64.0.2:8900".into(), secret.into());
        let dbg = format!("{:?}", cfg);
        assert!(!dbg.contains(secret), "HeadlessWakeConfig Debug leaked token!");
        assert!(dbg.contains("<redacted>"));

        assert_eq!(
            extract_headless_session_id(r#"{"type":"init","session_id":"conv_99-a"}"#),
            Some("conv_99-a".to_string())
        );
        assert_eq!(
            extract_headless_session_id(r#"{"conversation_id":"agy-thread-7"}"#),
            Some("agy-thread-7".to_string())
        );
        assert_eq!(extract_headless_session_id("plain text"), None);
        assert_eq!(
            extract_headless_session_id(r#"{"session_id":"--flag-injection"}"#),
            None
        );
        assert_eq!(
            extract_headless_session_id(r#"{"session_id":"bad id; rm -rf /"}"#),
            None
        );
    }

    #[test]
    fn headless_child_env_strips_api_keys_in_subscription_mode_without_global_mutation() {
        let fake_parent = vec![
            ("HOME".to_string(), "/home/dev".to_string()),
            ("PATH".to_string(), "/usr/bin:/bin".to_string()),
            ("ANTHROPIC_API_KEY".to_string(), "sk-ant-secret".to_string()),
            ("OPENAI_API_KEY".to_string(), "sk-openai-secret".to_string()),
            ("GEMINI_API_KEY".to_string(), "gm-secret".to_string()),
            ("UNRELATED_SECRET".to_string(), "should-not-pass".to_string()),
        ];

        let sub_env: HashMap<String, String> = build_headless_child_env(
            fake_parent.clone(),
            true,
            "http://100.64.0.2:8900",
            "tok-123",
            "proj:acme",
            "worker-1",
        )
        .into_iter()
        .collect();
        assert_eq!(sub_env.get("HOME").map(String::as_str), Some("/home/dev"));
        assert_eq!(sub_env.get("MEMNOS_HEADLESS").map(String::as_str), Some("1"));
        assert_eq!(sub_env.get("MEMNOS_SESSION").map(String::as_str), Some("worker-1"));
        assert_eq!(sub_env.get("MEMNOS_NS").map(String::as_str), Some("proj:acme"));
        assert_eq!(sub_env.get("MEMNOS_URL").map(String::as_str), Some("http://100.64.0.2:8900"));
        assert_eq!(sub_env.get("MEMNOS_TOKEN").map(String::as_str), Some("tok-123"));
        assert!(!sub_env.contains_key("ANTHROPIC_API_KEY"));
        assert!(!sub_env.contains_key("OPENAI_API_KEY"));
        assert!(!sub_env.contains_key("GEMINI_API_KEY"));
        assert!(!sub_env.contains_key("UNRELATED_SECRET"));

        let api_env: HashMap<String, String> = build_headless_child_env(
            fake_parent,
            false,
            "http://100.64.0.2:8900",
            "tok-123",
            "proj:acme",
            "worker-1",
        )
        .into_iter()
        .collect();
        assert_eq!(api_env.get("ANTHROPIC_API_KEY").map(String::as_str), Some("sk-ant-secret"));
        assert_eq!(api_env.get("OPENAI_API_KEY").map(String::as_str), Some("sk-openai-secret"));
        assert_eq!(api_env.get("GEMINI_API_KEY").map(String::as_str), Some("gm-secret"));
        assert!(!api_env.contains_key("UNRELATED_SECRET"));
    }

    #[test]
    fn headless_backend_machine_scoping_and_allowed_root_fail_closed() {
        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base_tmp = std::env::temp_dir().join(format!("memnos-headless-root-{}", uniq));
        let root_dir = base_tmp.join("allowed");
        let outside_dir = base_tmp.join("outside");
        std::fs::create_dir_all(&root_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        let ev = WakeWireEvent {
            event_id: 1,
            session: "worker-1".into(),
            namespace: "proj:acme".into(),
            channel: "#payments-sync".into(),
            ref_id: 10,
            reason: "mention".into(),
        };
        let doorbell = format_wake_doorbell(&ev);

        // 0. No allowed_root + skip_permissions -> fails closed immediately
        let mut no_root_skip = HeadlessWakeConfig::new("http://100.64.0.2:8900".into(), "tok".into());
        no_root_skip.harness_bin_override = Some(PathBuf::from("/bin/true"));
        no_root_skip.skip_permissions = true;
        let matching_sess = vec![json!({
            "name": "worker-1",
            "machine_id": "laptop-1",
            "harness": "claude-code",
            "cwd": root_dir.to_string_lossy()
        })];
        assert_eq!(
            HeadlessWakeBackend::new(no_root_skip).ring(&ev, &doorbell, &matching_sess, "laptop-1"),
            WakeDeliveryOutcome::Error("skip_permissions_requires_allowed_root".to_string())
        );

        // 1. No allowed_root configured -> fails closed
        let mut no_root_cfg = HeadlessWakeConfig::new("http://100.64.0.2:8900".into(), "tok".into());
        no_root_cfg.harness_bin_override = Some(PathBuf::from("/bin/true"));
        assert_eq!(
            HeadlessWakeBackend::new(no_root_cfg).ring(&ev, &doorbell, &matching_sess, "laptop-1"),
            WakeDeliveryOutcome::Error("missing_allowed_root".to_string())
        );

        let mut cfg = HeadlessWakeConfig::new("http://100.64.0.2:8900".into(), "tok".into());
        cfg.harness_bin_override = Some(PathBuf::from("/bin/true"));
        cfg.allowed_root = Some(root_dir.clone());
        let backend = HeadlessWakeBackend::new(cfg);

        // 2. Session registered on a different host -> NoTerminal
        let other_host_sessions = vec![json!({
            "name": "worker-1",
            "machine_id": "remote-box-2",
            "harness": "claude-code",
            "cwd": root_dir.to_string_lossy()
        })];
        assert_eq!(
            backend.ring(&ev, &doorbell, &other_host_sessions, "laptop-1"),
            WakeDeliveryOutcome::NoTerminal
        );

        // 3. Must-Fix #1: empty or missing machine_id must NEVER match on headless hosts
        let empty_mid_sessions = vec![json!({
            "name": "worker-1",
            "machine_id": "",
            "harness": "claude-code",
            "cwd": root_dir.to_string_lossy()
        })];
        assert_eq!(
            backend.ring(&ev, &doorbell, &empty_mid_sessions, "laptop-1"),
            WakeDeliveryOutcome::NoTerminal
        );
        let missing_mid_sessions = vec![json!({
            "name": "worker-1",
            "harness": "claude-code",
            "cwd": root_dir.to_string_lossy()
        })];
        assert_eq!(
            backend.ring(&ev, &doorbell, &missing_mid_sessions, "laptop-1"),
            WakeDeliveryOutcome::NoTerminal
        );

        // 4. Nonexistent cwd -> missing_local_cwd
        let missing_cwd_sessions = vec![json!({
            "name": "worker-1",
            "machine_id": "laptop-1",
            "harness": "claude-code",
            "cwd": root_dir.join("does-not-exist").to_string_lossy()
        })];
        assert_eq!(
            backend.ring(&ev, &doorbell, &missing_cwd_sessions, "laptop-1"),
            WakeDeliveryOutcome::Error("missing_local_cwd".to_string())
        );

        // 5. Must-Fix #2: cwd outside allowed_root -> cwd_outside_allowed_root
        let outside_sessions = vec![json!({
            "name": "worker-1",
            "machine_id": "laptop-1",
            "harness": "claude-code",
            "cwd": outside_dir.to_string_lossy()
        })];
        assert_eq!(
            backend.ring(&ev, &doorbell, &outside_sessions, "laptop-1"),
            WakeDeliveryOutcome::Error("cwd_outside_allowed_root".to_string())
        );

        // 6. Must-Fix #2: `..` traversal escaping allowed_root -> cwd_outside_allowed_root
        let traversal_sessions = vec![json!({
            "name": "worker-1",
            "machine_id": "laptop-1",
            "harness": "claude-code",
            "cwd": root_dir.join("..").join("outside").to_string_lossy()
        })];
        assert_eq!(
            backend.ring(&ev, &doorbell, &traversal_sessions, "laptop-1"),
            WakeDeliveryOutcome::Error("cwd_outside_allowed_root".to_string())
        );

        // 7. Must-Fix #2 (Unix): symlink inside allowed_root pointing outside -> defeated by canonicalize
        #[cfg(unix)]
        {
            let link_path = root_dir.join("escape-link");
            std::os::unix::fs::symlink(&outside_dir, &link_path).unwrap();
            let symlink_sessions = vec![json!({
                "name": "worker-1",
                "machine_id": "laptop-1",
                "harness": "claude-code",
                "cwd": link_path.to_string_lossy()
            })];
            assert_eq!(
                backend.ring(&ev, &doorbell, &symlink_sessions, "laptop-1"),
                WakeDeliveryOutcome::Error("cwd_outside_allowed_root".to_string())
            );
        }

        let _ = std::fs::remove_dir_all(&base_tmp);
    }

    #[cfg(unix)]
    #[test]
    fn headless_backend_real_spawn_busy_concurrency_resume_early_exit_and_redacted_logs() {
        use std::os::unix::fs::PermissionsExt;

        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!("memnos-headless-test-{}", uniq));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let capture_file = tmp_dir.join("capture.txt");
        let log_dir = tmp_dir.join("logs");
        let script_path = tmp_dir.join("fake-claude.sh");
        let fail_script_path = tmp_dir.join("fail-claude.sh");

        let script = format!(
            "#!/bin/sh\n\
             PATH=/usr/bin:/bin\n\
             STDIN_DATA=$(cat)\n\
             {{\n\
               echo \"ARGS=$*\"\n\
               echo \"STDIN=$STDIN_DATA\"\n\
               echo \"MEMNOS_URL=$MEMNOS_URL\"\n\
               echo \"MEMNOS_SESSION=$MEMNOS_SESSION\"\n\
               echo \"MEMNOS_NS=$MEMNOS_NS\"\n\
               echo \"MEMNOS_HEADLESS=$MEMNOS_HEADLESS\"\n\
               echo \"API_KEY=${{ANTHROPIC_API_KEY:-STRIPPED}}\"\n\
             }} >> \"{}\"\n\
             echo '{{\"session_id\":\"conv-wake-77\"}}'\n\
             echo \"debug-leak-$MEMNOS_TOKEN\"\n\
             sleep 0.45\n",
            capture_file.display()
        );
        std::fs::write(&script_path, script).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();

        std::fs::write(&fail_script_path, "#!/bin/sh\necho 'auth failed' >&2\nexit 1\n").unwrap();
        let mut fperms = std::fs::metadata(&fail_script_path).unwrap().permissions();
        fperms.set_mode(0o755);
        std::fs::set_permissions(&fail_script_path, fperms).unwrap();

        let secret_tok = "memnos_live_headless_tok_98765";
        let mut cfg = HeadlessWakeConfig::new("http://100.64.0.2:8900".into(), secret_tok.into());
        cfg.default_harness = Some("claude-code".into());
        cfg.allowed_root = Some(tmp_dir.clone());
        cfg.default_cwd = Some(tmp_dir.clone());
        cfg.max_concurrent = 1;
        cfg.timeout = Duration::from_secs(5);
        cfg.early_exit_grace = Duration::from_millis(120);
        cfg.subscription_only = true;
        cfg.skip_permissions = false;
        cfg.log_dir = Some(log_dir.clone());
        cfg.harness_bin_override = Some(script_path.clone());

        let backend = HeadlessWakeBackend::new(cfg);

        let sessions = vec![
            json!({
                "name": "worker-1",
                "machine_id": "laptop-1",
                "harness": "claude-code",
                "cwd": tmp_dir.to_string_lossy()
            }),
            json!({
                "name": "worker-2",
                "machine_id": "laptop-1",
                "harness": "claude-code",
                "cwd": tmp_dir.to_string_lossy()
            }),
        ];

        let ev1 = WakeWireEvent {
            event_id: 10,
            session: "worker-1".into(),
            namespace: "proj:acme".into(),
            channel: "#payments-sync".into(),
            ref_id: 101,
            reason: "mention".into(),
        };
        let ev2 = WakeWireEvent {
            event_id: 11,
            session: "worker-2".into(),
            namespace: "proj:acme".into(),
            channel: "#payments-sync".into(),
            ref_id: 102,
            reason: "mention".into(),
        };
        let doorbell1 = format_wake_doorbell(&ev1);
        let doorbell2 = format_wake_doorbell(&ev2);

        // 1. First wake spawns successfully
        assert_eq!(
            backend.ring(&ev1, &doorbell1, &sessions, "laptop-1"),
            WakeDeliveryOutcome::Rang
        );
        assert_eq!(backend.active_count(), 1);

        // 2. Concurrent wake for same session -> Busy
        assert_eq!(
            backend.ring(&ev1, &doorbell1, &sessions, "laptop-1"),
            WakeDeliveryOutcome::Busy
        );

        // 3. Concurrent wake for second session when max_concurrent=1 -> Busy
        assert_eq!(
            backend.ring(&ev2, &doorbell2, &sessions, "laptop-1"),
            WakeDeliveryOutcome::Busy
        );

        // 4. Wait for child to finish and slot to release
        let wait_start = Instant::now();
        while backend.active_count() > 0 && wait_start.elapsed() < Duration::from_secs(4) {
            std::thread::sleep(Duration::from_millis(30));
        }
        assert_eq!(backend.active_count(), 0, "headless slot was not released after exit");
        assert_eq!(
            backend.captured_cli_session_id("proj:acme", "worker-1"),
            Some("conv-wake-77".to_string())
        );

        // 5. Second wake for worker-1 automatically resumes conv-wake-77
        let ev3 = WakeWireEvent {
            event_id: 12,
            session: "worker-1".into(),
            namespace: "proj:acme".into(),
            channel: "#payments-sync".into(),
            ref_id: 103,
            reason: "mention".into(),
        };
        assert_eq!(
            backend.ring(&ev3, &format_wake_doorbell(&ev3), &sessions, "laptop-1"),
            WakeDeliveryOutcome::Rang
        );
        let wait_start2 = Instant::now();
        while backend.active_count() > 0 && wait_start2.elapsed() < Duration::from_secs(4) {
            std::thread::sleep(Duration::from_millis(30));
        }
        assert_eq!(backend.active_count(), 0);

        let captured = std::fs::read_to_string(&capture_file).unwrap();
        assert!(captured.contains("API_KEY=STRIPPED"), "subscription_only failed to strip ANTHROPIC_API_KEY: {}", captured);
        assert!(captured.contains("MEMNOS_URL=http://100.64.0.2:8900"));
        assert!(captured.contains("MEMNOS_SESSION=worker-1"));
        assert!(captured.contains("MEMNOS_NS=proj:acme"));
        assert!(captured.contains("MEMNOS_HEADLESS=1"));
        assert!(captured.contains(&format!("STDIN={}", doorbell1)));
        assert!(captured.contains("--resume conv-wake-77"), "second run did not resume captured session_id: {}", captured);
        assert!(!captured.contains("--dangerously-skip-permissions"));

        // 6. Log file exists, redacted bearer token, and logged exit code + duration
        let log_contents = std::fs::read_to_string(log_dir.join("worker-1.log")).unwrap();
        assert!(!log_contents.contains(secret_tok), "headless log leaked bearer token!");
        assert!(log_contents.contains("debug-leak-<redacted>"));
        assert!(log_contents.contains("exit code=Some(0) duration_ms="), "log missing exit status/duration: {}", log_contents);

        // 7. Should-Fix #4: immediate non-zero exit returns Error (never silently acks Rang)
        let mut fail_cfg = HeadlessWakeConfig::new("http://100.64.0.2:8900".into(), secret_tok.into());
        fail_cfg.default_harness = Some("claude-code".into());
        fail_cfg.allowed_root = Some(tmp_dir.clone());
        fail_cfg.early_exit_grace = Duration::from_millis(500);
        fail_cfg.log_dir = Some(log_dir.clone());
        fail_cfg.harness_bin_override = Some(fail_script_path);
        let fail_backend = HeadlessWakeBackend::new(fail_cfg);
        let fail_out = fail_backend.ring(&ev2, &doorbell2, &sessions, "laptop-1");
        match fail_out {
            WakeDeliveryOutcome::Error(msg) => {
                assert!(msg.contains("headless_early_exit: code=Some(1)"), "unexpected error: {}", msg);
            }
            other => panic!("expected headless_early_exit Error, got {:?}", other),
        }
        assert_eq!(fail_backend.active_count(), 0);
        let fail_log = std::fs::read_to_string(log_dir.join("worker-2.log")).unwrap();
        assert!(fail_log.contains("exit code=Some(1) duration_ms="), "fail log missing exit status: {}", fail_log);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[cfg(unix)]
    #[test]
    fn headless_backend_watchdog_kills_hung_child_and_releases_slot() {
        use std::os::unix::fs::PermissionsExt;

        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!("memnos-headless-timeout-{}", uniq));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let script_path = tmp_dir.join("hung-agent.sh");
        std::fs::write(&script_path, "#!/bin/sh\nPATH=/usr/bin:/bin\nsleep 15\n").unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();

        let mut cfg = HeadlessWakeConfig::new("http://100.64.0.2:8900".into(), "tok".into());
        cfg.default_harness = Some("claude-code".into());
        cfg.allowed_root = Some(tmp_dir.clone());
        cfg.default_cwd = Some(tmp_dir.clone());
        cfg.timeout = Duration::from_millis(250);
        cfg.early_exit_grace = Duration::from_millis(50);
        cfg.harness_bin_override = Some(script_path);

        let backend = HeadlessWakeBackend::new(cfg);
        let sessions = vec![json!({
            "name": "worker-hung",
            "machine_id": "laptop-1",
            "harness": "claude-code",
            "cwd": tmp_dir.to_string_lossy()
        })];
        let ev = WakeWireEvent {
            event_id: 99,
            session: "worker-hung".into(),
            namespace: "proj:acme".into(),
            channel: "#payments-sync".into(),
            ref_id: 200,
            reason: "mention".into(),
        };

        assert_eq!(
            backend.ring(&ev, &format_wake_doorbell(&ev), &sessions, "laptop-1"),
            WakeDeliveryOutcome::Rang
        );
        let start = Instant::now();
        while backend.active_count() > 0 && start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(30));
        }
        assert_eq!(backend.active_count(), 0, "watchdog failed to reap hung headless child");
        assert!(start.elapsed() < Duration::from_secs(2), "watchdog took too long to kill hung child");

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
