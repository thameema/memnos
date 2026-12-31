//! `memnos serve` — Unified HTTP Server (`server.rs`).
//!
//! Serves 100% of the MEMNOS REST API, the workspace & admin JSON APIs + WebSocket bus,
//! the Streamable-HTTP `/mcp` JSON-RPC 2.0 mount, and the `LISTEN memnos_channel`
//! `/channel/wait` long-polling bus.

use crate::config::{dsn, load_config, server_port, BUILD_SHA, VERSION};
use crate::control::{
    Advert, Control, ControlError, HeartbeatOpts, PublishOpts, SendOpts, SessionOpts, Webhook,
    SECRET_NS_PREFIX,
};
use crate::db::{build_pool, spawn_channel_listener};
use crate::embed::Embedder;
use crate::extract::Extractor;
use crate::mcp::{handle_jsonrpc_message, McpContext, McpProfile};
use crate::nsresolve::is_local_pid_alive;
use crate::store::{BrainStore, RecallOpts};
use crate::vault::{Vault, VaultError};
use axum::{
    body::Bytes,
    extract::{
        ws::{Message as WsMessage, WebSocketUpgrade},
        Path as AxumPath, Query, State,
    },
    http::{header, HeaderMap, Method, StatusCode, Uri},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{any, delete, get, post},
    Json, Router,
};
use deadpool_postgres::Pool;
use futures_util::{stream, SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::env;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, Semaphore};
use tower_http::cors::CorsLayer;

const ALLOWED_MEMORY_TYPES: &[&str] = &[
    "decision",
    "incident",
    "constraint",
    "skill",
    "fact",
    "handoff",
    "fix",
];

#[derive(Clone)]
pub struct AppState {
    pub port: u16,
    pub pg_dsn: String,
    pub pool: Pool,
    pub store: Arc<BrainStore>,
    pub embedder: Arc<Embedder>,
    pub extractor: Arc<Extractor>,
    pub channel_notify: Arc<Notify>,
    pub event_tx: tokio::sync::broadcast::Sender<Value>,
    pub wake_tx: tokio::sync::broadcast::Sender<crate::control::WakeStreamEvent>,
    pub wake_streams_by_principal: Arc<Mutex<HashMap<i64, usize>>>,
    pub shutdown_rx: tokio::sync::watch::Receiver<bool>,
    pub warm_proven: Arc<AtomicBool>,
    pub embed_configured: Arc<AtomicBool>,
    pub setup_reason: Arc<Mutex<String>>,
    pub ns_cache: Arc<Mutex<Option<(Instant, Vec<Value>)>>>,
    pub mcp_sessions: Arc<Mutex<HashMap<String, Arc<Mutex<String>>>>>,
    pub mcp_semaphore: Arc<Semaphore>,
    pub spawner: Arc<crate::spawner::HeadlessSpawner>,
    pub copilot: Arc<crate::copilot::CopilotEngine>,
    pub slack: Arc<crate::slack::SlackBridgeHandle>,
    pub started_at: Instant,
    pub last_activity_epoch_secs: Arc<AtomicU64>,
}

fn unix_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl AppState {
    pub fn touch_activity(&self) {
        self.last_activity_epoch_secs
            .store(unix_epoch_secs(), Ordering::Relaxed);
    }
}

/// Check whether local wall-clock `(hour, minute)` falls inside an optional `"HH:MM-HH:MM"`
/// off-peak window (supports midnight wrap-around such as `"23:00-04:00"`). Empty/`None` means
/// any time is allowed; malformed values conservatively return `false`.
pub fn is_within_optimize_window(window: Option<&str>, hour: u32, minute: u32) -> bool {
    let Some(raw) = window.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let Some((start_s, end_s)) = raw.split_once('-') else {
        return false;
    };
    let parse_hm = |part: &str| -> Option<u32> {
        let (h_s, m_s) = part.trim().split_once(':')?;
        let h: u32 = h_s.trim().parse().ok()?;
        let m: u32 = m_s.trim().parse().ok()?;
        if h < 24 && m < 60 {
            Some(h * 60 + m)
        } else {
            None
        }
    };
    let (Some(start), Some(end)) = (parse_hm(start_s), parse_hm(end_s)) else {
        return false;
    };
    let now_min = hour.min(23) * 60 + minute.min(59);
    if start == end {
        return true;
    }
    if start < end {
        now_min >= start && now_min < end
    } else {
        // Wrap across midnight (e.g., 23:00-04:00)
        now_min >= start || now_min < end
    }
}

pub const OPTIMIZER_ADVISORY_LOCK_ID: i64 = 763_666_704;

/// Acquire the global optimizer advisory lock on a **dedicated, non-pooled** PostgreSQL connection.
/// Because the connection is never returned to a pool, dropping the returned `Client` (on normal
/// completion, error, cancellation, or panic) closes the PG session and automatically releases the
/// advisory lock—preventing stuck locks on pooled connections while serializing CLI `--execute`
/// against background server passes.
pub async fn acquire_optimizer_advisory_lock(
    pg_dsn: &str,
) -> Result<Option<tokio_postgres::Client>, String> {
    let (client, connection) = tokio_postgres::connect(pg_dsn, tokio_postgres::NoTls)
        .await
        .map_err(|e| format!("optimizer lock connect failed: {}", e))?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let locked: bool = client
        .query_one(
            "SELECT pg_try_advisory_lock($1)",
            &[&OPTIMIZER_ADVISORY_LOCK_ID],
        )
        .await
        .map_err(|e| format!("optimizer advisory lock query failed: {}", e))?
        .get(0);
    if locked {
        Ok(Some(client))
    } else {
        Ok(None)
    }
}

/// Run a single background optimizer cycle with mandatory verified-backup enforcement (PR #255 Finding 3):
/// - When `opts.dry_run == true`, runs read-only dry-run analysis.
/// - When `opts.dry_run == false`, first runs a read-only dry-run pre-check; if any candidates exist,
///   `take_backup` MUST succeed before any destructive mutation runs (aborting with `Err` otherwise).
pub async fn run_background_optimize_pass<F, Fut>(
    store: &BrainStore,
    ns_filter: Option<&str>,
    opts: &crate::store::OptimizeOpts,
    activity_guard: Option<(&AtomicU64, u64)>,
    take_backup: F,
) -> Result<Value, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<std::path::PathBuf, String>>,
{
    if opts.dry_run {
        return store.optimize_namespace(ns_filter, opts, activity_guard).await;
    }
    let mut pre_opts = opts.clone();
    pre_opts.dry_run = true;
    pre_opts.run_vacuum = false;
    pre_opts.run_graph_and_episodes = false;
    let pre = store
        .optimize_namespace(ns_filter, &pre_opts, activity_guard)
        .await?;
    let t = &pre["totals"];
    let wake_noise = t["wake_noise"].as_u64().unwrap_or(0);
    let destructive_beyond_wake = t["assistant_chatter"].as_u64().unwrap_or(0)
        + t["exact_duplicates"].as_u64().unwrap_or(0)
        + t["near_duplicates"].as_u64().unwrap_or(0)
        + t["cold_embeddings"].as_u64().unwrap_or(0)
        + t["invalid_entities"].as_u64().unwrap_or(0);
    let candidates = wake_noise + destructive_beyond_wake;
    if candidates == 0 || pre["yielded"].as_bool().unwrap_or(false) {
        return Ok(pre);
    }

    // Only run a full verified pg_dump when destructive changes beyond wake-noise exist
    // (avoiding multi-GB dumps for pure wake-doorbell soft-expirations).
    let backup_path = if destructive_beyond_wake > 0 {
        Some(take_backup().await.map_err(|e| {
            format!(
                "background optimizer aborted before destructive pass (verified backup failed): {}",
                e
            )
        })?)
    } else {
        None
    };
    let mut report = store.optimize_namespace(ns_filter, opts, activity_guard).await?;
    if let (Some(obj), Some(bp)) = (report.as_object_mut(), backup_path) {
        obj.insert(
            "pre_backup".into(),
            json!(bp.to_string_lossy().to_string()),
        );
    }
    Ok(report)
}

fn current_process_memory_mb() -> (Option<f64>, Option<f64>) {
    #[cfg(target_os = "macos")]
    {
        #[repr(C)]
        struct RusageInfoV4 {
            ri_uuid: [u8; 16],
            ri_user_time: u64,
            ri_system_time: u64,
            ri_pkg_idle_wkups: u64,
            ri_interrupt_wkups: u64,
            ri_pageins: u64,
            ri_wired_size: u64,
            ri_resident_size: u64,
            ri_phys_footprint: u64,
            _pad: [u64; 30],
        }
        extern "C" {
            fn proc_pid_rusage(pid: libc::c_int, flavor: libc::c_int, buffer: *mut RusageInfoV4) -> libc::c_int;
        }
        unsafe {
            let mut info: RusageInfoV4 = std::mem::zeroed();
            if proc_pid_rusage(std::process::id() as libc::c_int, 4, &mut info) == 0 {
                let rss = (info.ri_resident_size as f64) / (1024.0 * 1024.0);
                let fp = (info.ri_phys_footprint as f64) / (1024.0 * 1024.0);
                return (
                    Some((rss * 10.0).round() / 10.0),
                    Some((fp * 10.0).round() / 10.0),
                );
            }
        }
        (None, None)
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(statm) = std::fs::read_to_string("/proc/self/statm") {
            let mut parts = statm.split_whitespace();
            let _ = parts.next();
            if let Some(rss_pages) = parts.next().and_then(|s| s.parse::<u64>().ok()) {
                let page_sz = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
                let rss = ((rss_pages * page_sz) as f64) / (1024.0 * 1024.0);
                let r = (rss * 10.0).round() / 10.0;
                return (Some(r), Some(r));
            }
        }
        (None, None)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        (None, None)
    }
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get("authorization")?.to_str().ok()?;
    let rest = raw
        .strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))?;
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn json_resp(code: StatusCode, body: Value) -> Response {
    (code, Json(body)).into_response()
}

fn ctrl_err_resp(err: ControlError) -> Response {
    let (status, msg) = match err {
        ControlError::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
        ControlError::Unauthorized(m) => (StatusCode::UNAUTHORIZED, m),
        ControlError::Forbidden(m) => (StatusCode::FORBIDDEN, m),
        ControlError::NotFound(m) => (StatusCode::NOT_FOUND, m),
        ControlError::Conflict(m) => (StatusCode::CONFLICT, m),
        ControlError::Db(m) => {
            if m.starts_with("pool:") {
                (StatusCode::SERVICE_UNAVAILABLE, m)
            } else {
                (StatusCode::INTERNAL_SERVER_ERROR, m)
            }
        }
    };
    json_resp(status, json!({ "error": msg }))
}

fn is_write_op(path: &str) -> bool {
    matches!(
        path,
        "/remember"
            | "/consolidate"
            | "/memory/write"
            | "/memory/delete"
            | "/memory/handoff"
            | "/corpus/ingest"
            | "/corpus/deviation"
            | "/ingest/file"
            | "/episode/segment"
            | "/episode/decay"
            | "/namespace/copy"
            | "/lease/acquire"
            | "/lease/heartbeat"
            | "/lease/release"
            | "/session/register"
            | "/session/rename"
            | "/session/quota"
            | "/session/heartbeat"
            | "/session/unregister"
            | "/channel/publish"
            | "/channel/subscribe"
            | "/channel/unsubscribe"
            | "/channel/advertise"
            | "/channel/registry"
            | "/channel/ack"
            | "/channel/cleanup"
            | "/inbox/send"
            | "/inbox/recall"
            | "/inbox/retract"
            | "/inbox/act"
    )
}

fn sync_local_session_rename(info: &Value) {
    let host = info.get("host").and_then(|v| v.as_str()).unwrap_or("");
    let local_host = crate::nsresolve::hostname();
    if !host.is_empty() && host != local_host {
        return;
    }
    let new_s = info.get("new_name").and_then(|v| v.as_str()).unwrap_or("");
    let old_s = info.get("old_name").and_then(|v| v.as_str()).unwrap_or("");
    let ns = info.get("namespace").and_then(|v| v.as_str()).unwrap_or("");
    let cwd = info.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
    let tty = info.get("tty").and_then(|v| v.as_str()).unwrap_or("");
    let harness = info.get("harness").and_then(|v| v.as_str()).unwrap_or("");
    if new_s.is_empty() {
        return;
    }
    // 1. Update any active_sessions.json keys matching old_name or this TTY
    let p = crate::config::config_dir().join("active_sessions.json");
    if let Ok(raw) = std::fs::read_to_string(&p) {
        if let Ok(mut map) = serde_json::from_str::<serde_json::Map<String, Value>>(&raw) {
            let mut changed = false;
            for (_, v) in map.iter_mut() {
                let matches_old = !old_s.is_empty()
                    && v.get("name").and_then(|x| x.as_str()) == Some(old_s);
                let matches_tty = !tty.is_empty()
                    && v.get("tty").and_then(|x| x.as_str()) == Some(tty);
                if matches_old || matches_tty {
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("name".to_string(), json!(new_s));
                        changed = true;
                    }
                }
            }
            if changed {
                let _ = std::fs::write(&p, serde_json::to_string_pretty(&map).unwrap_or_default());
            }
        }
    }
    if !cwd.is_empty() || !tty.is_empty() {
        crate::nsresolve::save_active_session_for_tty(new_s, cwd, ns, tty, harness);
    }
    // 2. Bust local statusline badge cache files that still hold old_name so statusline updates immediately!
    let sm_dir = crate::config::config_dir().join("sessmark");
    if let Ok(entries) = std::fs::read_dir(&sm_dir) {
        for ent in entries.flatten() {
            let fname = ent.file_name();
            if fname.to_string_lossy().starts_with("badge_") {
                if let Ok(raw_b) = std::fs::read_to_string(ent.path()) {
                    if !old_s.is_empty() && raw_b.contains(old_s) {
                        let _ = std::fs::remove_file(ent.path());
                    }
                }
            }
        }
    }
}

fn requires_embedding_setup(path: &str) -> bool {
    matches!(
        path,
        "/recall"
            | "/recall_v2"
            | "/recall/wide"
            | "/context"
            | "/remember"
            | "/memory/write"
            | "/memory/search"
            | "/memory/delete"
            | "/reconcile"
            | "/consolidate"
            | "/corpus/ingest"
            | "/corpus/check"
            | "/corpus/deviation"
            | "/corpus/diff"
            | "/corpus/list"
            | "/ingest/file"
            | "/episode/segment"
            | "/episode/recall"
            | "/episode/get"
            | "/episode/decay"
            | "/entity"
            | "/entity/related"
            | "/entity/dossier"
            | "/graph/query"
            | "/community/search"
            | "/contradictions"
            | "/provenance"
    )
}

async fn healthz_handler() -> Response {
    json_resp(
        StatusCode::OK,
        json!({
            "ok": true,
            "version": VERSION,
            "build": BUILD_SHA,
            "mcp_unlisted_tool_calls": crate::mcp::unlisted_tool_call_count(),
        }),
    )
}

async fn readyz_handler(State(st): State<AppState>) -> Response {
    let db_ok = match st.pool.get().await {
        Ok(c) => c.query_one("SELECT 1", &[]).await.is_ok(),
        Err(_) => false,
    };
    let configured = st.embed_configured.load(Ordering::Acquire);
    let models_ready = configured
        && crate::rerank::models_ready_for_server(st.embedder.is_openai());
    let warm = st.warm_proven.load(Ordering::Relaxed) && models_ready;
    let ready = db_ok && warm;
    if ready {
        json_resp(
            StatusCode::OK,
            json!({
                "ready": true,
                "db": true,
                "warm": true,
                "version": VERSION,
                "build": BUILD_SHA
            }),
        )
    } else {
        let reason = if !db_ok {
            "database unreachable".to_string()
        } else if !configured {
            st.setup_reason
                .lock()
                .ok()
                .map(|g| g.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    "memnos is not set up yet, run `memnos setup embeddings`".to_string()
                })
        } else if let Some(err) = crate::rerank::prewarm_error() {
            err
        } else {
            "loading neural models and warming indexes".to_string()
        };
        json_resp(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({
                "ready": false,
                "db": db_ok,
                "warm": false,
                "reason": reason,
                "error": reason,
                "version": VERSION,
                "build": BUILD_SHA
            }),
        )
    }
}

async fn metrics_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(qs): Query<HashMap<String, String>>,
) -> Response {
    let tok = bearer_token(&headers).unwrap_or_default();
    match Control::authenticate(&st.pool, &tok).await {
        Ok(Some(_)) => {}
        Ok(None) => return json_resp(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" })),
        Err(e) => return ctrl_err_resp(e),
    }
    let hours = qs
        .get("hours")
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(24)
        .clamp(1, 720);
    match Control::stats(&st.pool, hours).await {
        Ok(ops) => json_resp(
            StatusCode::OK,
            json!({ "window_hours": hours, "ops": ops }),
        ),
        Err(e) => ctrl_err_resp(e),
    }
}

async fn metrics_prometheus_handler(State(st): State<AppState>) -> Response {
    let warm = if st.warm_proven.load(Ordering::Relaxed) {
        1
    } else {
        0
    };
    let mut lines = vec![
        "# HELP memnos_up Process liveness".to_string(),
        "# TYPE memnos_up gauge".to_string(),
        "memnos_up 1".to_string(),
        "# HELP memnos_ready Readiness including DB + HNSW warm".to_string(),
        "# TYPE memnos_ready gauge".to_string(),
        format!("memnos_ready {}", warm),
    ];
    if let Ok(ops) = Control::stats(&st.pool, 24).await {
        lines.push("# HELP memnos_ops_24h Operations in last 24h".to_string());
        lines.push("# TYPE memnos_ops_24h gauge".to_string());
        for row in ops {
            let act = row.get("action").and_then(|v| v.as_str()).unwrap_or("unknown");
            let total = row
                .get("calls")
                .or_else(|| row.get("total"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            lines.push(format!("memnos_ops_24h{{action={:?}}} {}", act, total));
        }
    }
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        format!("{}\n", lines.join("\n")),
    )
        .into_response()
}

async fn root_status_handler() -> Response {
    json_resp(
        StatusCode::OK,
        json!({
            "ok": true,
            "service": "memnos",
            "version": VERSION,
            "build": BUILD_SHA,
            "hint": "Use the MEMNOS desktop app (`memnos app`) or `memnos` CLI."
        }),
    )
}

async fn mcp_http_handler(
    State(st): State<AppState>,
    method: Method,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if method == Method::DELETE {
        return (StatusCode::NO_CONTENT, "").into_response();
    }
    let profile = match McpProfile::resolve(query.get("profile").map(|s| s.as_str())) {
        Ok(p) => p,
        Err(e) => return json_resp(StatusCode::BAD_REQUEST, json!({ "error": e })),
    };

    if method == Method::GET {
        return json_resp(
            StatusCode::OK,
            json!({ "ok": true, "transport": "streamable-http", "profile": profile.as_str() }),
        );
    }
    if method != Method::POST {
        return json_resp(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({ "error": "method not allowed" }),
        );
    }
    st.touch_activity();

    // Origin guard against browser DNS-rebinding / cross-origin requests on loopback
    if let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok()) {
        let allow_all = env::var("MEMNOS_MCP_ALLOW_ORIGINS").unwrap_or_default() == "*";
        if !allow_all {
            let ok_origin = url::Url::parse(origin)
                .ok()
                .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
                .map(|h| matches!(h.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]"))
                .unwrap_or(false);
            if !ok_origin {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "origin not allowed on /mcp" }),
                );
            }
        }
    }

    let tok = bearer_token(&headers).unwrap_or_default();
    let pid = match Control::authenticate(&st.pool, &tok).await {
        Ok(Some(p)) => p,
        Ok(None) => return json_resp(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" })),
        Err(e) => return ctrl_err_resp(e),
    };

    let default_ns = headers
        .get("x-memnos-namespace")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "default".to_string());

    let mcp_sid = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim();
    let sess_key = format!("{}:{}:{}", pid, default_ns, mcp_sid);
    let active_session = {
        let mut map = st.mcp_sessions.lock().unwrap();
        if map.len() > 2048 {
            map.clear();
        }
        map.entry(sess_key)
            .or_insert_with(|| Arc::new(Mutex::new(String::new())))
            .clone()
    };

    let Ok(req_val) = serde_json::from_slice::<Value>(&body) else {
        return json_resp(
            StatusCode::BAD_REQUEST,
            json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32700, "message": "Parse error" }
            }),
        );
    };

    let Ok(_permit) = st.mcp_semaphore.clone().acquire_owned().await else {
        return json_resp(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "error": "MCP concurrency limit reached" }),
        );
    };

    let ctx = McpContext {
        url: format!("http://127.0.0.1:{}", st.port),
        token: tok,
        default_ns,
        active_session,
        profile,
        strict_profile: McpProfile::strict_from_env(),
    };

    let resp_opt = tokio::task::spawn_blocking(move || {
        if let Some(arr) = req_val.as_array() {
            let mut out = Vec::new();
            for item in arr {
                if let Some(r) = handle_jsonrpc_message(&ctx, item) {
                    out.push(r);
                }
            }
            if out.is_empty() {
                None
            } else {
                Some(Value::Array(out))
            }
        } else {
            handle_jsonrpc_message(&ctx, &req_val)
        }
    })
    .await
    .ok()
    .flatten();

    match resp_opt {
        Some(v) => json_resp(StatusCode::OK, v),
        None => (StatusCode::ACCEPTED, "").into_response(),
    }
}

async fn secret_resolve_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let t0 = Instant::now();
    let Ok(req) = serde_json::from_slice::<Value>(&body) else {
        return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "invalid json" }));
    };
    let name = req
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if name.is_empty() {
        return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "name required" }));
    }
    if name.contains('*') {
        return json_resp(
            StatusCode::BAD_REQUEST,
            json!({ "error": "name must not contain '*'" }),
        );
    }

    let tok = bearer_token(&headers).unwrap_or_default();
    let pid = match Control::authenticate(&st.pool, &tok).await {
        Ok(Some(p)) => p,
        Ok(None) => return json_resp(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" })),
        Err(e) => return ctrl_err_resp(e),
    };

    let pseudo_ns = format!("{}{}", SECRET_NS_PREFIX, name);
    let allowed = match Control::authorize(&st.pool, pid, &pseudo_ns, false).await {
        Ok(b) => b,
        Err(e) => return ctrl_err_resp(e),
    };
    if !allowed {
        let _ = Control::audit(
            &st.pool,
            Some(pid),
            "secret/resolve",
            Some(&pseudo_ns),
            false,
            Some(json!({ "name": name, "reason": "forbidden" })),
            Some(t0.elapsed().as_millis() as i32),
            None,
            Some(403),
        )
        .await;
        return json_resp(
            StatusCode::FORBIDDEN,
            json!({ "error": "forbidden for secret" }),
        );
    }

    let obj = match st.pool.get().await {
        Ok(o) => o,
        Err(e) => {
            return json_resp(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({ "error": format!("database unreachable: {}", e) }),
            )
        }
    };

    match Vault::get(&obj, &name).await {
        Ok(Some(val)) => {
            let _ = Control::audit(
                &st.pool,
                Some(pid),
                "secret/resolve",
                Some(&pseudo_ns),
                true,
                Some(json!({ "name": name })),
                Some(t0.elapsed().as_millis() as i32),
                None,
                Some(200),
            )
            .await;
            json_resp(StatusCode::OK, json!({ "name": name, "value": val }))
        }
        Ok(None) => {
            let _ = Control::audit(
                &st.pool,
                Some(pid),
                "secret/resolve",
                Some(&pseudo_ns),
                false,
                Some(json!({ "name": name, "reason": "not_found" })),
                Some(t0.elapsed().as_millis() as i32),
                None,
                Some(404),
            )
            .await;
            json_resp(
                StatusCode::NOT_FOUND,
                json!({ "error": "secret not found" }),
            )
        }
        Err(VaultError::Locked(m)) => {
            let _ = Control::audit(
                &st.pool,
                Some(pid),
                "secret/resolve",
                Some(&pseudo_ns),
                false,
                Some(json!({ "name": name, "reason": "vault_locked" })),
                Some(t0.elapsed().as_millis() as i32),
                None,
                Some(409),
            )
            .await;
            json_resp(
                StatusCode::CONFLICT,
                json!({ "error": "vault locked", "msg": m }),
            )
        }
        Err(e) => json_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": e.to_string() }),
        ),
    }
}

async fn user_routes_handler(
    State(st): State<AppState>,
    method: Method,
    uri: Uri,
    Query(qs): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let tok = bearer_token(&headers).unwrap_or_default();
    let pid = match Control::authenticate(&st.pool, &tok).await {
        Ok(Some(p)) => p,
        Ok(None) => return json_resp(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" })),
        Err(e) => return ctrl_err_resp(e),
    };

    let path = uri.path();
    let b: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(v) => v,
            Err(_) => return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "invalid json" })),
        }
    };

    if path == "/bindings/recap" && method == Method::GET {
        let days = qs
            .get("days")
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(7);
        return match Control::write_recap(&st.pool, pid, days, 50).await {
            Ok(recap) => json_resp(StatusCode::OK, json!({ "days": days, "recap": recap })),
            Err(e) => ctrl_err_resp(e),
        };
    }

    if path == "/bindings" && method == Method::GET {
        let bindings = match Control::list_bindings(&st.pool, pid).await {
            Ok(v) => v,
            Err(e) => return ctrl_err_resp(e),
        };
        let hosts = match Control::list_hosts(&st.pool, pid).await {
            Ok(v) => v,
            Err(e) => return ctrl_err_resp(e),
        };
        return json_resp(
            StatusCode::OK,
            json!({ "bindings": bindings, "hosts": hosts }),
        );
    }

    if path == "/bindings" && method == Method::POST {
        let kt = b.get("key_type").and_then(|v| v.as_str()).unwrap_or("").trim();
        let key = b.get("key").and_then(|v| v.as_str()).unwrap_or("").trim();
        let ns = b
            .get("namespace")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let host_id = b
            .get("host_id")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        if !matches!(kt, "repo" | "host_repo" | "host_path") {
            return json_resp(
                StatusCode::BAD_REQUEST,
                json!({ "error": "key_type must be 'repo'|'host_repo'|'host_path'" }),
            );
        }
        if key.is_empty() || ns.is_empty() || ns.len() > 200 {
            return json_resp(
                StatusCode::BAD_REQUEST,
                json!({ "error": "key and namespace required (namespace <=200 chars)" }),
            );
        }
        if matches!(kt, "host_repo" | "host_path") && host_id.is_none() {
            return json_resp(
                StatusCode::BAD_REQUEST,
                json!({ "error": "host_id required for host-scoped binding" }),
            );
        }
        return match Control::upsert_binding(&st.pool, pid, kt, key, ns, host_id).await {
            Ok(row) => json_resp(StatusCode::OK, json!({ "binding": row })),
            Err(e) => ctrl_err_resp(e),
        };
    }

    if let Some(rest) = path.strip_prefix("/bindings/") {
        if method == Method::DELETE {
            let Ok(bid) = rest.parse::<i64>() else {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "binding id (int) required" }),
                );
            };
            return match Control::delete_binding(&st.pool, pid, bid).await {
                Ok(true) => json_resp(StatusCode::OK, json!({ "ok": true })),
                Ok(false) => json_resp(
                    StatusCode::NOT_FOUND,
                    json!({ "error": "binding not found" }),
                ),
                Err(e) => ctrl_err_resp(e),
            };
        }
    }

    if path == "/nudges" && method == Method::GET {
        return match Control::take_pending_nudges(&st.pool, pid, 20).await {
            Ok(nudges) => json_resp(StatusCode::OK, json!({ "nudges": nudges })),
            Err(e) => ctrl_err_resp(e),
        };
    }

    if path == "/hosts" && method == Method::GET {
        return match Control::list_hosts(&st.pool, pid).await {
            Ok(hosts) => json_resp(StatusCode::OK, json!({ "hosts": hosts })),
            Err(e) => ctrl_err_resp(e),
        };
    }

    if path == "/hosts" && method == Method::POST {
        let mid = b
            .get("machine_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let fname = b
            .get("friendly_name")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        if mid.is_empty() {
            return json_resp(
                StatusCode::BAD_REQUEST,
                json!({ "error": "machine_id required" }),
            );
        }
        return match Control::upsert_host(&st.pool, pid, mid, fname).await {
            Ok(host) => json_resp(StatusCode::OK, json!({ "host": host })),
            Err(e) => ctrl_err_resp(e),
        };
    }

    json_resp(
        StatusCode::NOT_FOUND,
        json!({ "error": "unknown user route" }),
    )
}

async fn admin_api_handler(
    State(st): State<AppState>,
    AxumPath(sub): AxumPath<String>,
    method: Method,
    Query(qs): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let tok = bearer_token(&headers).unwrap_or_default();
    let pid = match Control::authenticate(&st.pool, &tok).await {
        Ok(Some(p)) => p,
        Ok(None) => return json_resp(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" })),
        Err(e) => return ctrl_err_resp(e),
    };
    match Control::is_admin(&st.pool, pid).await {
        Ok(true) => {}
        Ok(false) => {
            return json_resp(
                StatusCode::FORBIDDEN,
                json!({ "error": "admin token required ('*' grant)" }),
            )
        }
        Err(e) => return ctrl_err_resp(e),
    }

    let b: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(v) => v,
            Err(_) => return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "invalid json" })),
        }
    };

    match (sub.as_str(), method.clone()) {
        ("namespaces", Method::GET) => {
            if let Ok(guard) = st.ns_cache.lock() {
                if let Some((ts, ref cached)) = *guard {
                    if ts.elapsed() < Duration::from_secs(10) {
                        return json_resp(StatusCode::OK, json!({ "namespaces": cached }));
                    }
                }
            }
            match Control::list_namespaces(&st.pool).await {
                Ok(list) => {
                    if let Ok(mut guard) = st.ns_cache.lock() {
                        *guard = Some((Instant::now(), list.clone()));
                    }
                    json_resp(StatusCode::OK, json!({ "namespaces": list }))
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("namespaces", Method::POST) => {
            let name = b.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
            if name.is_empty() || name.len() > 200 {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "name required (<=200 chars)" }),
                );
            }
            let desc = b.get("description").and_then(|v| v.as_str());
            if let Err(e) = Control::create_namespace(&st.pool, name, Some(pid), desc).await {
                return ctrl_err_resp(e);
            }
            if let Some(kind) = b.get("kind").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                if let Err(e) = Control::set_namespace_kind(&st.pool, name, kind).await {
                    return ctrl_err_resp(e);
                }
            }
            if let Ok(mut g) = st.ns_cache.lock() {
                *g = None;
            }
            json_resp(StatusCode::OK, json!({ "ok": true, "name": name }))
        }
        ("namespaces", Method::DELETE) => {
            let name = qs.get("name").map(|s| s.trim()).unwrap_or("");
            if name.is_empty() {
                return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "name required" }));
            }
            let purge = qs.get("purge").map(|s| s == "1" || s == "true").unwrap_or(false);
            let backup_file = if purge {
                match crate::backup::take_verified_db_backup_dsn(&st.pg_dsn, "pre-purge", None, 1).await {
                    Ok(p) => Some(p.to_string_lossy().to_string()),
                    Err(e) => {
                        return json_resp(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({ "error": e }),
                        );
                    }
                }
            } else {
                None
            };
            if let Err(e) = Control::delete_namespace(&st.pool, name, purge).await {
                return ctrl_err_resp(e);
            }
            if let Ok(mut g) = st.ns_cache.lock() {
                *g = None;
            }
            json_resp(
                StatusCode::OK,
                json!({ "ok": true, "purged": purge, "pre_backup": backup_file }),
            )
        }
        ("namespaces/links", Method::GET) => {
            let src = qs
                .get("ns")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty());
            match Control::list_links(&st.pool, src).await {
                Ok(links) => json_resp(StatusCode::OK, json!({ "links": links })),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("namespaces/links", Method::POST) => {
            let src = b.get("src").and_then(|v| v.as_str()).unwrap_or("").trim();
            let dst = b.get("dst").and_then(|v| v.as_str()).unwrap_or("").trim();
            let kind = b
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("link")
                .trim();
            if src.is_empty() || dst.is_empty() || src == dst {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "distinct src and dst required" }),
                );
            }
            match Control::link_namespaces(&st.pool, src, dst, Some(pid), kind).await {
                Ok(()) => json_resp(
                    StatusCode::OK,
                    json!({ "ok": true, "src": src, "dst": dst, "kind": kind }),
                ),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("namespaces/links", Method::DELETE) => {
            let src = qs.get("src").map(|s| s.trim()).unwrap_or("");
            let dst = qs.get("dst").map(|s| s.trim()).unwrap_or("");
            if src.is_empty() || dst.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "src and dst required" }),
                );
            }
            match Control::unlink_namespaces(&st.pool, src, dst).await {
                Ok(removed) => json_resp(StatusCode::OK, json!({ "ok": true, "removed": removed })),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("namespaces/kind", Method::POST) => {
            let name = b.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
            let kind = b.get("kind").and_then(|v| v.as_str()).unwrap_or("").trim();
            if name.is_empty() || !matches!(kind, "memory" | "knowledge") {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "name and kind ('memory'|'knowledge') required" }),
                );
            }
            match Control::set_namespace_kind(&st.pool, name, kind).await {
                Ok(()) => {
                    if let Ok(mut g) = st.ns_cache.lock() {
                        *g = None;
                    }
                    json_resp(StatusCode::OK, json!({ "ok": true, "name": name, "kind": kind }))
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("namespaces/inherit-ancestors", Method::POST) => {
            let name = b.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
            let Some(inherit) = b.get("inherit").and_then(|v| v.as_bool()) else {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "name and inherit (bool) required" }),
                );
            };
            match Control::set_namespace_inherit_ancestors(&st.pool, name, inherit).await {
                Ok(()) => {
                    if let Ok(mut g) = st.ns_cache.lock() {
                        *g = None;
                    }
                    json_resp(
                        StatusCode::OK,
                        json!({ "ok": true, "name": name, "inherit_ancestors": inherit }),
                    )
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("namespaces/signed-only", Method::POST) => {
            if !Control::is_write_admin(&st.pool, pid).await.unwrap_or(false) {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "write-admin principal required to toggle signed_only" }),
                );
            }
            let name = b.get("name").or_else(|| b.get("namespace")).and_then(|v| v.as_str()).unwrap_or("").trim();
            let Some(signed_only) = b.get("signed_only").and_then(|v| v.as_bool()) else {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "name and signed_only (bool) required" }),
                );
            };
            match Control::set_namespace_signed_only(&st.pool, name, signed_only, Some(pid)).await {
                Ok(v) => {
                    if let Ok(mut g) = st.ns_cache.lock() {
                        *g = None;
                    }
                    json_resp(StatusCode::OK, json!({ "ok": true, "namespace": v }))
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("pubkeys", Method::GET) => {
            let active_only = qs
                .get("active_only")
                .map(|s| !matches!(s.as_str(), "0" | "false"))
                .unwrap_or(true);
            match Control::list_trusted_pubkeys(&st.pool, active_only).await {
                Ok(keys) => json_resp(StatusCode::OK, json!({ "ok": true, "pubkeys": keys })),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("pubkeys", Method::POST) => {
            if !Control::is_write_admin(&st.pool, pid).await.unwrap_or(false) {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "write-admin principal required to register trusted public keys" }),
                );
            }
            let pk = b
                .get("public_key_b64")
                .or_else(|| b.get("public_key"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if pk.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "public_key_b64 required" }),
                );
            }
            let label = b.get("label").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
            match Control::register_trusted_pubkey(&st.pool, pk, label, Some(pid)).await {
                Ok(row) => json_resp(StatusCode::OK, json!({ "ok": true, "pubkey": row })),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("pubkeys", Method::DELETE) => {
            if !Control::is_write_admin(&st.pool, pid).await.unwrap_or(false) {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "write-admin principal required to revoke trusted public keys" }),
                );
            }
            let fp = qs
                .get("fingerprint")
                .map(|s| s.as_str())
                .or_else(|| b.get("fingerprint").and_then(|v| v.as_str()))
                .unwrap_or("")
                .trim();
            if fp.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "fingerprint required" }),
                );
            }
            match Control::revoke_trusted_pubkey(&st.pool, fp).await {
                Ok(revoked) => json_resp(StatusCode::OK, json!({ "ok": true, "revoked": revoked })),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("constraints/pending", Method::GET) | ("constraints/pending", Method::POST) => {
            let fns = qs
                .get("namespace")
                .map(|s| s.as_str())
                .or_else(|| b.get("namespace").and_then(|v| v.as_str()))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let adopt_existing = qs
                .get("adopt_existing")
                .map(|s| matches!(s.as_str(), "1" | "true"))
                .or_else(|| b.get("adopt_existing").and_then(|v| v.as_bool()))
                .unwrap_or(false);
            let limit = qs
                .get("limit")
                .and_then(|s| s.parse::<i64>().ok())
                .or_else(|| b.get("limit").and_then(|v| v.as_i64()))
                .unwrap_or(100);
            match st
                .store
                .list_constraints_for_review(fns, adopt_existing, limit)
                .await
            {
                Ok(items) => json_resp(
                    StatusCode::OK,
                    json!({
                        "ok": true,
                        "adopt_existing": adopt_existing,
                        "count": items.len(),
                        "constraints": items
                    }),
                ),
                Err(e) => json_resp(StatusCode::BAD_REQUEST, json!({ "error": e })),
            }
        }
        ("constraints/approve", Method::POST) => {
            if !Control::is_write_admin(&st.pool, pid).await.unwrap_or(false) {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "write-admin principal required to approve constraints" }),
                );
            }
            let tbl = b.get("table").or_else(|| b.get("tbl")).and_then(|v| v.as_str()).unwrap_or("raw_turns");
            let id = b.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
            if id <= 0 {
                return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "id required" }));
            }
            let rule_sig = b.get("rule_sig").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
            let signed_by = b.get("signed_by").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
            let retire_sig = b.get("retire_sig").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
            match st.store.approve_constraint(tbl, id, rule_sig, signed_by, retire_sig).await {
                Ok(v) => json_resp(StatusCode::OK, v),
                Err(e) => json_resp(StatusCode::BAD_REQUEST, json!({ "error": e })),
            }
        }
        ("constraints/reject", Method::POST) => {
            if !Control::is_write_admin(&st.pool, pid).await.unwrap_or(false) {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "write-admin principal required to reject constraints" }),
                );
            }
            let tbl = b.get("table").or_else(|| b.get("tbl")).and_then(|v| v.as_str()).unwrap_or("raw_turns");
            let id = b.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
            if id <= 0 {
                return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "id required" }));
            }
            let actor = format!("principal:{}", pid);
            match st.store.reject_constraint(tbl, id, Some(&actor)).await {
                Ok(rejected) => json_resp(StatusCode::OK, json!({ "ok": true, "rejected": rejected, "id": id })),
                Err(e) => json_resp(StatusCode::BAD_REQUEST, json!({ "error": e })),
            }
        }
        ("principals", Method::GET) => match Control::list_principals(&st.pool).await {
            Ok(p) => json_resp(StatusCode::OK, json!({ "principals": p, "caller_id": pid })),
            Err(e) => ctrl_err_resp(e),
        },
        ("principals", Method::POST) => {
            let name = b.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
            let kind = b.get("kind").and_then(|v| v.as_str()).unwrap_or("user");
            if name.is_empty() {
                return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "name required" }));
            }
            match Control::create_principal(&st.pool, name, kind).await {
                Ok(id) => json_resp(StatusCode::OK, json!({ "ok": true, "id": id })),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("principals", Method::DELETE) => {
            let id = qs
                .get("id")
                .and_then(|s| s.parse::<i64>().ok())
                .or_else(|| b.get("id").and_then(|v| v.as_i64()))
                .unwrap_or(0);
            if id <= 0 {
                return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "id required" }));
            }
            match Control::delete_principal(&st.pool, id, pid).await {
                Ok(v) => json_resp(StatusCode::OK, v),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("tokens", Method::GET) => {
            let p = qs
                .get("principal")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            match Control::list_tokens(&st.pool, p).await {
                Ok(t) => json_resp(StatusCode::OK, json!({ "tokens": t })),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("tokens", Method::POST) => {
            let p = b.get("principal_id").and_then(|v| v.as_i64()).unwrap_or(0);
            let label = b.get("label").and_then(|v| v.as_str());
            let ttl = b
                .get("ttl_days")
                .and_then(|v| v.as_i64())
                .map(|x| x as i32);
            match Control::mint_token(&st.pool, p, label, ttl).await {
                Ok(tok) => json_resp(StatusCode::OK, json!({ "token": tok })),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("tokens/revoke", Method::POST) => {
            let id = b.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
            match Control::revoke_token_by_id(&st.pool, id).await {
                Ok(()) => json_resp(StatusCode::OK, json!({ "ok": true })),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("tokens/reveal", Method::GET) => {
            let id = qs
                .get("id")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            if id <= 0 {
                return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "id required" }));
            }
            match Control::reveal_token(&st.pool, id).await {
                Ok(v) => {
                    let _ = Control::audit(
                        &st.pool,
                        Some(pid),
                        "token.reveal",
                        None,
                        true,
                        Some(json!({ "token_id": id })),
                        Some(1),
                        None,
                        Some(200),
                    )
                    .await;
                    json_resp(StatusCode::OK, v)
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("grants", Method::GET) => {
            let p = qs
                .get("principal")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            match Control::authorized_namespaces(&st.pool, p).await {
                Ok(g) => json_resp(StatusCode::OK, json!({ "grants": g })),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("grants", Method::POST) => {
            let p = b.get("principal_id").and_then(|v| v.as_i64()).unwrap_or(0);
            let ns = b.get("namespace").and_then(|v| v.as_str()).unwrap_or("");
            let cr = b.get("can_read").and_then(|v| v.as_bool()).unwrap_or(true);
            let cw = b.get("can_write").and_then(|v| v.as_bool()).unwrap_or(true);
            match Control::grant(&st.pool, p, ns, cr, cw).await {
                Ok(()) => json_resp(StatusCode::OK, json!({ "ok": true })),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("grants", Method::DELETE) => {
            let p = qs
                .get("principal")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            let ns = qs.get("namespace").map(|s| s.as_str()).unwrap_or("");
            match Control::revoke_grant(&st.pool, p, ns).await {
                Ok(()) => json_resp(StatusCode::OK, json!({ "ok": true })),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("stats", Method::GET) => {
            let hours = qs
                .get("hours")
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(24)
                .clamp(1, 720);
            match Control::stats(&st.pool, hours).await {
                Ok(ops) => json_resp(
                    StatusCode::OK,
                    json!({ "ops": ops, "window_hours": hours }),
                ),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("usage", Method::GET) => {
            let days = qs
                .get("days")
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(30)
                .clamp(1, 365);
            let ns = qs
                .get("namespace")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty());
            match Control::usage_summary(&st.pool, days, ns).await {
                Ok(mut u) => {
                    if let Some(obj) = u.as_object_mut() {
                        obj.insert("period_days".to_string(), json!(days));
                        obj.insert("namespace".to_string(), json!(ns));
                    }
                    json_resp(StatusCode::OK, u)
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("budget", Method::GET) => {
            let daily = env::var("MEMNOS_BUDGET_DAILY_USD")
                .ok()
                .and_then(|s| s.parse::<f64>().ok());
            let monthly = env::var("MEMNOS_BUDGET_MONTHLY_USD")
                .ok()
                .and_then(|s| s.parse::<f64>().ok());
            match Control::budget_status(&st.pool, daily, monthly).await {
                Ok(v) => json_resp(StatusCode::OK, v),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("memory/feed", Method::GET) => {
            let limit = qs
                .get("limit")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(50)
                .clamp(1, 200);
            let offset = qs
                .get("offset")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0)
                .max(0);
            let fns = qs
                .get("namespace")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty());
            let ftype = qs
                .get("type")
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty());
            if let Some(ref ft) = ftype {
                if !ALLOWED_MEMORY_TYPES.contains(&ft.as_str()) {
                    return json_resp(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": format!("unknown type {:?}", ft) }),
                    );
                }
            }
            match Control::memory_feed(&st.pool, limit, offset, fns, ftype.as_deref()).await {
                Ok(m) => json_resp(
                    StatusCode::OK,
                    json!({ "memories": m, "limit": limit, "offset": offset }),
                ),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("audit", Method::GET) => {
            let limit = qs
                .get("limit")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(100)
                .clamp(1, 1000);
            let offset = qs
                .get("offset")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0)
                .max(0);
            let audit = match Control::recent_audit(&st.pool, limit, offset).await {
                Ok(v) => v,
                Err(e) => return ctrl_err_resp(e),
            };
            let total = Control::audit_total(&st.pool).await.unwrap_or(0);
            json_resp(
                StatusCode::OK,
                json!({
                    "audit": audit,
                    "total": total,
                    "total_estimated": true,
                    "limit": limit,
                    "offset": offset
                }),
            )
        }
        ("health", Method::GET) => match Control::health(&st.pool, 24).await {
            Ok(v) => {
                let findings: Vec<Value> = v
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .map(|item| {
                                if let Some(pair) = item.as_array() {
                                    json!({
                                        "level": pair.first().and_then(|x| x.as_str()).unwrap_or("INFO"),
                                        "msg": pair.get(1).and_then(|x| x.as_str()).unwrap_or(""),
                                    })
                                } else {
                                    item.clone()
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                json_resp(StatusCode::OK, json!({ "findings": findings }))
            }
            Err(e) => ctrl_err_resp(e),
        },
        ("quality", Method::GET) => {
            match Control::eval_trend(&st.pool, "stale_suppression", "rate", 10).await {
                Ok(trend) => json_resp(StatusCode::OK, json!({ "trend": trend })),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("subscriptions", Method::GET) => {
            let target = qs
                .get("principal")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(pid);
            match Control::list_subscriptions(&st.pool, target).await {
                Ok(subs) => json_resp(StatusCode::OK, json!({ "subscriptions": subs })),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("deliver", Method::POST) => {
            let d1 = Control::deliver_pending(&st.pool, 50, 10)
                .await
                .unwrap_or_default();
            let d2 = Control::deliver_pending_sessions(&st.pool, 50, 10)
                .await
                .unwrap_or_default();
            json_resp(
                StatusCode::OK,
                json!({ "delivered": d1, "delivered_sessions": d2 }),
            )
        }
        ("provider", Method::GET) => json_resp(
            StatusCode::OK,
            json!({
                "mode": if st.embedder.is_openai() { "openai" } else { "local" },
                "dim": st.embedder.dim,
                "key_present": env::var("OPENAI_API_KEY").map(|s| !s.is_empty()).unwrap_or(false),
                "extraction": st.extractor.enabled(),
                "extract_base_url": env::var("MEMNOS_EXTRACT_BASE_URL").ok(),
                "extract_model": if st.extractor.enabled() { Some(st.extractor.model.clone()) } else { None },
                "vault_unlocked": Vault::available()
            }),
        ),
        ("secrets", Method::GET) => {
            let Ok(obj) = st.pool.get().await else {
                return json_resp(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({ "error": "database unreachable" }),
                );
            };
            match Vault::list(&obj).await {
                Ok(secrets) => json_resp(
                    StatusCode::OK,
                    json!({ "secrets": secrets, "unlocked": Vault::available() }),
                ),
                Err(e) => json_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": e.to_string() }),
                ),
            }
        }
        ("secrets", Method::POST) => {
            let name = b.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
            let val = b.get("value").and_then(|v| v.as_str()).unwrap_or("").trim();
            let desc = b.get("description").and_then(|v| v.as_str());
            if name.is_empty() || val.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "name and value required" }),
                );
            }
            let Ok(obj) = st.pool.get().await else {
                return json_resp(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({ "error": "database unreachable" }),
                );
            };
            match Vault::set(&obj, name, val, desc).await {
                Ok(()) => json_resp(StatusCode::OK, json!({ "ok": true, "name": name })),
                Err(VaultError::Locked(m)) => json_resp(
                    StatusCode::CONFLICT,
                    json!({ "error": "vault locked", "msg": m }),
                ),
                Err(VaultError::BadValue(m)) => json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "bad secret value", "msg": m }),
                ),
                Err(e) => json_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": e.to_string() }),
                ),
            }
        }
        ("secrets", Method::DELETE) => {
            let name = qs.get("name").map(|s| s.trim()).unwrap_or("");
            let Ok(obj) = st.pool.get().await else {
                return json_resp(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({ "error": "database unreachable" }),
                );
            };
            match Vault::delete(&obj, name).await {
                Ok(_) => json_resp(StatusCode::OK, json!({ "ok": true })),
                Err(e) => json_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": e.to_string() }),
                ),
            }
        }
        _ => json_resp(
            StatusCode::NOT_FOUND,
            json!({ "error": "unknown admin route" }),
        ),
    }
}

async fn workspace_ws_handler(
    State(st): State<AppState>,
    Query(qs): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let tok = bearer_token(&headers)
        .or_else(|| {
            qs.get("token")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default();
    let pid = match Control::authenticate(&st.pool, &tok).await {
        Ok(Some(p)) => p,
        Ok(None) => return json_resp(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" })),
        Err(e) => return ctrl_err_resp(e),
    };
    let is_admin = Control::is_admin(&st.pool, pid).await.unwrap_or(false);
    let auth_ns: HashSet<String> = if is_admin {
        HashSet::new()
    } else {
        Control::readable_namespaces(&st.pool, pid, None, None)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect()
    };

    ws.on_upgrade(move |socket| async move {
        let (mut tx, mut rx) = socket.split();
        let mut event_rx = st.event_tx.subscribe();
        let mut seq: u64 = 1;

        let hello = json!({
            "type": "connected",
            "transport": "websocket",
            "seq": 0,
            "version": VERSION,
            "build": BUILD_SHA,
        });
        if tx.send(WsMessage::Text(hello.to_string())).await.is_err() {
            return;
        }

        let mut hb = tokio::time::interval(Duration::from_secs(15));
        hb.tick().await;

        loop {
            tokio::select! {
                res = event_rx.recv() => {
                    match res {
                        Ok(mut v) => {
                            if let Some(tp) = v.get("target_principal_id").and_then(|x| x.as_i64()) {
                                if tp != pid {
                                    continue;
                                }
                            }
                            let ev_ns = v.get("namespace").and_then(|x| x.as_str()).unwrap_or("");
                            if is_admin || ev_ns.is_empty() || ev_ns == "*" || auth_ns.contains(ev_ns) {
                                if let Some(obj) = v.as_object_mut() {
                                    obj.insert("seq".to_string(), json!(seq));
                                }
                                seq += 1;
                                if tx.send(WsMessage::Text(v.to_string())).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let msg = json!({
                                "type": "refresh",
                                "seq": seq,
                                "ts": chrono::Utc::now().to_rfc3339(),
                            });
                            seq += 1;
                            if tx.send(WsMessage::Text(msg.to_string())).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                incoming = rx.next() => {
                    let Some(Ok(msg)) = incoming else { break; };
                    match msg {
                        WsMessage::Text(txt) => {
                            let Ok(cmd) = serde_json::from_str::<Value>(&txt) else { continue; };
                            let kind = cmd.get("type").and_then(|v| v.as_str()).unwrap_or("");
                            let req_id = cmd.get("req_id").cloned().unwrap_or(Value::Null);
                            match kind {
                                "ping" => {
                                    let pong = json!({
                                        "type": "pong",
                                        "req_id": req_id,
                                        "ts": chrono::Utc::now().to_rfc3339(),
                                    });
                                    if tx.send(WsMessage::Text(pong.to_string())).await.is_err() {
                                        break;
                                    }
                                }
                                "publish_channel" => {
                                    let ns = cmd.get("namespace").and_then(|v| v.as_str()).unwrap_or("").trim();
                                    let ch = cmd.get("channel").and_then(|v| v.as_str()).unwrap_or("").trim();
                                    let sender = cmd
                                        .get("sender_session")
                                        .and_then(|v| v.as_str())
                                        .map(|s| s.trim().trim_start_matches('@'))
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or("owner");
                                    let content = cmd.get("content").and_then(|v| v.as_str()).unwrap_or("");
                                    let claimable = cmd.get("claimable").and_then(|v| v.as_bool()).unwrap_or(false);
                                    let reply = if ns.is_empty() || ch.is_empty() || content.trim().is_empty() {
                                        json!({ "type": "ack", "req_id": req_id, "ok": false, "error": "namespace, channel, and content required" })
                                    } else if !Control::authorize(&st.pool, pid, ns, true).await.unwrap_or(false) {
                                        json!({ "type": "ack", "req_id": req_id, "ok": false, "error": format!("write grant required on '{}'", ns) })
                                    } else {
                                        let opts = PublishOpts {
                                            intent: if claimable { "task".to_string() } else { "message".to_string() },
                                            metadata: cmd.get("metadata").cloned().unwrap_or_else(|| json!({})),
                                            description: String::new(),
                                            what_you_get: String::new(),
                                            claimable,
                                            reply_to: None,
                                        };
                                        match Control::channel_publish(&st.pool, ns, ch, sender, pid, content, &opts).await {
                                            Ok(v) => {
                                                let ref_id = v.get("id").and_then(|x| x.as_i64()).unwrap_or(0);
                                                emit_and_broadcast_channel_wakes(&st, ns, ch, ref_id, sender, &opts.intent, content, &opts.metadata).await;
                                                st.channel_notify.notify_waiters();
                                                let _ = st.event_tx.send(json!({
                                                    "type": "activity",
                                                    "op": "channel/publish",
                                                    "namespace": ns,
                                                    "actor": sender,
                                                    "detail": ch,
                                                    "ok": true,
                                                    "status": 200,
                                                    "latency_ms": 1,
                                                    "ts": chrono::Utc::now().to_rfc3339(),
                                                }));
                                                json!({ "type": "ack", "req_id": req_id, "ok": true, "result": v })
                                            }
                                            Err(e) => json!({ "type": "ack", "req_id": req_id, "ok": false, "error": format!("{:?}", e) }),
                                        }
                                    };
                                    if tx.send(WsMessage::Text(reply.to_string())).await.is_err() {
                                        break;
                                    }
                                }
                                "send_dm" => {
                                    let ns = cmd.get("namespace").and_then(|v| v.as_str()).unwrap_or("").trim();
                                    let to_s = cmd.get("to_session").and_then(|v| v.as_str()).map(|s| s.trim().trim_start_matches('@')).unwrap_or("");
                                    let from_s = cmd.get("from_session").and_then(|v| v.as_str()).map(|s| s.trim().trim_start_matches('@')).filter(|s| !s.is_empty()).unwrap_or("owner");
                                    let content = cmd.get("content").and_then(|v| v.as_str()).unwrap_or("");
                                    let intent = cmd.get("intent").and_then(|v| v.as_str()).unwrap_or("message").to_string();
                                    let reply = if ns.is_empty() || to_s.is_empty() || content.trim().is_empty() {
                                        json!({ "type": "ack", "req_id": req_id, "ok": false, "error": "namespace, to_session, and content required" })
                                    } else if !Control::authorize(&st.pool, pid, ns, true).await.unwrap_or(false) {
                                        json!({ "type": "ack", "req_id": req_id, "ok": false, "error": format!("write grant required on '{}'", ns) })
                                    } else {
                                        let opts = SendOpts {
                                            subject: String::new(),
                                            intent,
                                            priority: "normal".to_string(),
                                            thread_key: String::new(),
                                            replaces_id: None,
                                            replace_pending: false,
                                            in_reply_to: None,
                                            metadata: json!({}),
                                        };
                                        match Control::inbox_send(&st.pool, ns, to_s, from_s, pid, content, &opts).await {
                                            Ok(mut v) => {
                                                let ref_id = v.get("id").and_then(|x| x.as_i64()).unwrap_or(0);
                                                emit_and_broadcast_inbox_wakes(&st, ns, to_s, ref_id, from_s, &opts.intent, content, &opts.thread_key, &opts.metadata).await;
                                                let is_adm = Control::is_admin(&st.pool, pid).await.unwrap_or(false);
                                                if let Some(hd_mode) = st.spawner.deliver_dm(
                                                    &st.pool,
                                                    st.port,
                                                    pid,
                                                    is_adm,
                                                    st.event_tx.clone(),
                                                    Arc::clone(&st.channel_notify),
                                                    ns,
                                                    to_s,
                                                    from_s,
                                                    content,
                                                ).await {
                                                    v["headless_delivery"] = json!(hd_mode);
                                                }
                                                st.channel_notify.notify_waiters();
                                                let _ = st.event_tx.send(json!({
                                                    "type": "activity",
                                                    "op": "inbox/send",
                                                    "namespace": ns,
                                                    "actor": from_s,
                                                    "detail": format!("@{}", to_s),
                                                    "ok": true,
                                                    "status": 200,
                                                    "latency_ms": 1,
                                                    "ts": chrono::Utc::now().to_rfc3339(),
                                                }));
                                                json!({ "type": "ack", "req_id": req_id, "ok": true, "result": v })
                                            }
                                            Err(e) => json!({ "type": "ack", "req_id": req_id, "ok": false, "error": format!("{:?}", e) }),
                                        }
                                    };
                                    if tx.send(WsMessage::Text(reply.to_string())).await.is_err() {
                                        break;
                                    }
                                }
                                _ => {}
                            }
                        }
                        WsMessage::Ping(p) => {
                            if tx.send(WsMessage::Pong(p)).await.is_err() {
                                break;
                            }
                        }
                        WsMessage::Close(_) => break,
                        _ => {}
                    }
                }
                _ = hb.tick() => {
                    let beat = json!({
                        "type": "heartbeat",
                        "seq": seq,
                        "ts": chrono::Utc::now().to_rfc3339(),
                    });
                    seq += 1;
                    if tx.send(WsMessage::Text(beat.to_string())).await.is_err() {
                        break;
                    }
                }
            }
        }
    })
}

async fn workspace_events_handler(
    State(st): State<AppState>,
    Query(qs): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let tok = bearer_token(&headers)
        .or_else(|| qs.get("token").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
        .unwrap_or_default();
    let pid = match Control::authenticate(&st.pool, &tok).await {
        Ok(Some(p)) => p,
        Ok(None) => return json_resp(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" })),
        Err(e) => return ctrl_err_resp(e),
    };
    let is_admin = Control::is_admin(&st.pool, pid).await.unwrap_or(false);
    let auth_ns: HashSet<String> = if is_admin {
        HashSet::new()
    } else {
        Control::readable_namespaces(&st.pool, pid, None, None)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect()
    };

    let event_rx = st.event_tx.subscribe();
    let s = stream::unfold(
        (event_rx, auth_ns, is_admin, pid, 0u64),
        |(mut event_rx, auth_ns, is_admin, pid, seq)| async move {
            if seq == 0 {
                // 2 KB comment preamble flushes macOS WKWebView / CFNetwork's initial chunk buffer immediately
                let ev = Event::default()
                    .comment(" ".repeat(2048))
                    .data(json!({ "type": "connected", "seq": 0, "version": VERSION, "build": BUILD_SHA }).to_string());
                return Some((Ok::<Event, Infallible>(ev), (event_rx, auth_ns, is_admin, pid, 1)));
            }
            let payload = loop {
                tokio::select! {
                    res = event_rx.recv() => {
                        match res {
                            Ok(mut v) => {
                                if let Some(tp) = v.get("target_principal_id").and_then(|x| x.as_i64()) {
                                    if tp != pid {
                                        continue;
                                    }
                                }
                                let ev_ns = v.get("namespace").and_then(|x| x.as_str()).unwrap_or("");
                                if is_admin || ev_ns.is_empty() || ev_ns == "*" || auth_ns.contains(ev_ns) {
                                    if let Some(obj) = v.as_object_mut() {
                                        obj.insert("seq".to_string(), json!(seq));
                                    }
                                    break v;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                break json!({
                                    "type": "refresh",
                                    "seq": seq,
                                    "ts": chrono::Utc::now().to_rfc3339(),
                                });
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_secs(10)) => {
                        break json!({
                            "type": "heartbeat",
                            "seq": seq,
                            "ts": chrono::Utc::now().to_rfc3339(),
                        });
                    }
                }
            };
            let ev = Event::default().data(payload.to_string());
            Some((
                Ok::<Event, Infallible>(ev),
                (event_rx, auth_ns, is_admin, pid, seq + 1),
            ))
        },
    );

    let mut resp = Sse::new(s)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("keepalive"))
        .into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-cache, no-transform"),
    );
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-accel-buffering"),
        header::HeaderValue::from_static("no"),
    );
    resp
}

struct WakeStreamGuard {
    counts: Arc<Mutex<HashMap<i64, usize>>>,
    pid: i64,
}

impl Drop for WakeStreamGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.counts.lock() {
            if let Some(c) = g.get_mut(&self.pid) {
                *c = c.saturating_sub(1);
                if *c == 0 {
                    g.remove(&self.pid);
                }
            }
        }
    }
}

fn wake_max_streams_per_principal() -> usize {
    env::var("MEMNOS_WAKE_MAX_STREAMS_PER_PRINCIPAL")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(16)
        .clamp(1, 2000)
}

fn wake_heartbeat_secs() -> u64 {
    env::var("MEMNOS_WAKE_HEARTBEAT_SECS")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(15)
        .clamp(1, 300)
}

async fn emit_and_broadcast_channel_wakes(
    st: &AppState,
    ns: &str,
    channel: &str,
    ref_id: i64,
    sender: &str,
    intent: &str,
    content: &str,
    metadata: &Value,
) {
    let policy = crate::control::WakePolicy::from_env();
    match Control::emit_wakes_for_channel_message(
        &st.pool, ns, channel, ref_id, sender, intent, content, metadata, &policy,
    )
    .await
    {
        Ok(events) => {
            for ev in events {
                let _ = st.wake_tx.send(ev);
            }
        }
        Err(e) => {
            eprintln!(
                "[memnos] wake emit failed closed for channel {} in {}: {:?}",
                channel, ns, e
            );
        }
    }
}

async fn emit_and_broadcast_inbox_wakes(
    st: &AppState,
    ns: &str,
    to_session: &str,
    ref_id: i64,
    from_session: &str,
    intent: &str,
    content: &str,
    thread_key: &str,
    metadata: &Value,
) {
    let policy = crate::control::WakePolicy::from_env();
    match Control::emit_wakes_for_inbox_item(
        &st.pool,
        ns,
        to_session,
        ref_id,
        from_session,
        intent,
        content,
        thread_key,
        metadata,
        &policy,
    )
    .await
    {
        Ok(events) => {
            for ev in events {
                let _ = st.wake_tx.send(ev);
            }
        }
        Err(e) => {
            eprintln!(
                "[memnos] wake emit failed closed for inbox @{} in {}: {:?}",
                to_session, ns, e
            );
        }
    }
}

/// Server-push outbound SSE wake stream (`GET /wake/stream?machine_id=<mid>[&session=<name>][&cursor=<id>]`).
/// Enforces Bearer auth, strict `(principal_id, machine_id)` + namespace read-grant filtering,
/// `Last-Event-ID` cursor replay, live token revocation & session-deletion checks on every
/// heartbeat, per-principal stream cap, graceful reload close, and ZERO message content on the wire.
async fn wake_stream_handler(
    State(st): State<AppState>,
    Query(qs): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let tok = bearer_token(&headers).unwrap_or_default();
    if tok.is_empty() {
        return json_resp(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" }));
    }
    let pid = match Control::authenticate(&st.pool, &tok).await {
        Ok(Some(p)) => p,
        Ok(None) => return json_resp(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" })),
        Err(e) => return ctrl_err_resp(e),
    };
    let machine_id = qs
        .get("machine_id")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(machine_id) = machine_id else {
        return json_resp(
            StatusCode::BAD_REQUEST,
            json!({ "error": "machine_id query parameter required" }),
        );
    };
    let session_filter = qs
        .get("session")
        .map(|s| s.trim().trim_start_matches('@').to_string())
        .filter(|s| !s.is_empty());
    let namespace_filter = qs
        .get("namespace")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(ref sf) = session_filter {
        match Control::verify_wake_stream_session(
            &st.pool,
            pid,
            &machine_id,
            sf,
            namespace_filter.as_deref(),
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => {
                return json_resp(
                    StatusCode::NOT_FOUND,
                    json!({ "error": format!("session '@{}' not active on machine '{}'", sf, machine_id) }),
                );
            }
            Err(e) => return ctrl_err_resp(e),
        }
    }

    let max_streams = wake_max_streams_per_principal();
    {
        let mut g = st.wake_streams_by_principal.lock().unwrap();
        let cur = g.get(&pid).copied().unwrap_or(0);
        if cur >= max_streams {
            return json_resp(
                StatusCode::TOO_MANY_REQUESTS,
                json!({ "error": format!("per-principal wake stream cap reached ({})", max_streams) }),
            );
        }
        *g.entry(pid).or_insert(0) += 1;
    }
    let guard = WakeStreamGuard {
        counts: Arc::clone(&st.wake_streams_by_principal),
        pid,
    };

    let after_id: i64 = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<i64>().ok())
        .or_else(|| qs.get("cursor").and_then(|s| s.trim().parse::<i64>().ok()))
        .unwrap_or(0)
        .max(0);

    // Subscribe BEFORE replaying so no event emitted between replay and live stream is lost
    let wake_rx = st.wake_tx.subscribe();
    let max_event_id = Control::max_wake_event_id(&st.pool).await.unwrap_or(0);
    // Should-Fix #4: if DB was restored/reset and server max_event_id < client cursor, clamp replay to 0
    // so new events are not permanently skipped; client also resets on the initial `ready` frame.
    let effective_after_id = if after_id > max_event_id { 0 } else { after_id };

    let initial_replay = Control::replay_wake_events(
        &st.pool,
        pid,
        &machine_id,
        effective_after_id,
        session_filter.as_deref(),
        100,
    )
    .await
    .unwrap_or_default();

    struct WakeStreamState {
        pool: Pool,
        raw_token: String,
        pid: i64,
        machine_id: String,
        session_filter: Option<String>,
        namespace_filter: Option<String>,
        wake_rx: tokio::sync::broadcast::Receiver<crate::control::WakeStreamEvent>,
        shutdown_rx: tokio::sync::watch::Receiver<bool>,
        pending: std::collections::VecDeque<crate::control::WakeStreamEvent>,
        last_sent_id: i64,
        hb_interval: Duration,
        next_check: tokio::time::Instant,
        ready_sent: bool,
        initial_max_id: i64,
        closing: bool,
        _guard: WakeStreamGuard,
    }

    let hb_interval = Duration::from_secs(wake_heartbeat_secs());
    let init_state = WakeStreamState {
        pool: st.pool.clone(),
        raw_token: tok,
        pid,
        machine_id,
        session_filter,
        namespace_filter,
        wake_rx,
        shutdown_rx: st.shutdown_rx.clone(),
        pending: initial_replay.into_iter().collect(),
        last_sent_id: effective_after_id,
        hb_interval,
        next_check: tokio::time::Instant::now() + hb_interval,
        ready_sent: false,
        initial_max_id: max_event_id,
        closing: false,
        _guard: guard,
    };

    let s = futures_util::stream::unfold(init_state, |mut state| async move {
        if state.closing {
            return None;
        }
        if !state.ready_sent {
            state.ready_sent = true;
            let sse_ev = Event::default()
                .event("ready")
                .data(json!({ "max_event_id": state.initial_max_id }).to_string());
            return Some((Ok::<Event, Infallible>(sse_ev), state));
        }
        loop {
            if *state.shutdown_rx.borrow() {
                state.closing = true;
                let sse_ev = Event::default()
                    .event("reconnect")
                    .data(json!({ "reason": "server_reloading" }).to_string());
                return Some((Ok::<Event, Infallible>(sse_ev), state));
            }

            // Must-Fix #1: never starve token-revocation / session-existence checks even under
            // heavy broadcast traffic from other principals or replay bursts.
            if tokio::time::Instant::now() >= state.next_check {
                state.next_check = tokio::time::Instant::now() + state.hb_interval;
                if !Control::is_token_active(&state.pool, &state.raw_token)
                    .await
                    .unwrap_or(false)
                {
                    return None;
                }
                if let Some(ref sf) = state.session_filter {
                    if !Control::verify_wake_stream_session(
                        &state.pool,
                        state.pid,
                        &state.machine_id,
                        sf,
                        state.namespace_filter.as_deref(),
                    )
                    .await
                    .unwrap_or(false)
                    {
                        return None;
                    }
                }
                let sse_ev = Event::default()
                    .event("heartbeat")
                    .data(json!({ "ts": chrono::Utc::now().to_rfc3339() }).to_string());
                return Some((Ok::<Event, Infallible>(sse_ev), state));
            }

            if let Some(ev) = state.pending.pop_front() {
                if ev.event_id <= state.last_sent_id {
                    continue;
                }
                state.last_sent_id = ev.event_id;
                let sse_ev = Event::default()
                    .id(ev.event_id.to_string())
                    .event("wake")
                    .data(ev.to_wire_json().to_string());
                return Some((Ok::<Event, Infallible>(sse_ev), state));
            }

            tokio::select! {
                biased;
                _ = state.shutdown_rx.changed() => {
                    if *state.shutdown_rx.borrow() {
                        state.closing = true;
                        let sse_ev = Event::default()
                            .event("reconnect")
                            .data(json!({ "reason": "server_reloading" }).to_string());
                        return Some((Ok::<Event, Infallible>(sse_ev), state));
                    }
                }
                _ = tokio::time::sleep_until(state.next_check) => {
                    // Enforce Test D even under continuous cross-principal traffic
                    state.next_check = tokio::time::Instant::now() + state.hb_interval;
                    if !Control::is_token_active(&state.pool, &state.raw_token).await.unwrap_or(false) {
                        return None;
                    }
                    if let Some(ref sf) = state.session_filter {
                        if !Control::verify_wake_stream_session(
                            &state.pool,
                            state.pid,
                            &state.machine_id,
                            sf,
                            state.namespace_filter.as_deref(),
                        )
                        .await
                        .unwrap_or(false)
                        {
                            return None;
                        }
                    }
                    let sse_ev = Event::default()
                        .event("heartbeat")
                        .data(json!({ "ts": chrono::Utc::now().to_rfc3339() }).to_string());
                    return Some((Ok::<Event, Infallible>(sse_ev), state));
                }
                rec = state.wake_rx.recv() => {
                    match rec {
                        Ok(ev) => {
                            let sess_ok = state.session_filter.as_deref().map(|f| f == ev.session).unwrap_or(true);
                            if ev.principal_id == state.pid
                                && ev.machine_id == state.machine_id
                                && ev.event_id > state.last_sent_id
                                && sess_ok
                            {
                                state.last_sent_id = ev.event_id;
                                let sse_ev = Event::default()
                                    .id(ev.event_id.to_string())
                                    .event("wake")
                                    .data(ev.to_wire_json().to_string());
                                return Some((Ok::<Event, Infallible>(sse_ev), state));
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            // Backpressure recovery: replay missed events from durable cursor
                            if let Ok(missed) = Control::replay_wake_events(
                                &state.pool,
                                state.pid,
                                &state.machine_id,
                                state.last_sent_id,
                                state.session_filter.as_deref(),
                                100,
                            )
                            .await
                            {
                                for m in missed {
                                    state.pending.push_back(m);
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            return None;
                        }
                    }
                }
            }
        }
    });

    let mut resp = Sse::new(s).into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-cache, no-transform"),
    );
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-accel-buffering"),
        header::HeaderValue::from_static("no"),
    );
    resp
}

/// Long-poll fallback when SSE streaming is blocked by an intermediary (`GET /wake/poll?machine_id=<mid>&cursor=<id>&timeout=<secs>`).
async fn wake_poll_handler(
    State(st): State<AppState>,
    Query(qs): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let tok = bearer_token(&headers).unwrap_or_default();
    let pid = match Control::authenticate(&st.pool, &tok).await {
        Ok(Some(p)) => p,
        Ok(None) => return json_resp(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" })),
        Err(e) => return ctrl_err_resp(e),
    };
    let Some(machine_id) = qs
        .get("machine_id")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return json_resp(
            StatusCode::BAD_REQUEST,
            json!({ "error": "machine_id query parameter required" }),
        );
    };
    let session_filter = qs
        .get("session")
        .map(|s| s.trim().trim_start_matches('@').to_string())
        .filter(|s| !s.is_empty());
    let namespace_filter = qs
        .get("namespace")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(ref sf) = session_filter {
        match Control::verify_wake_stream_session(
            &st.pool,
            pid,
            &machine_id,
            sf,
            namespace_filter.as_deref(),
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => {
                return json_resp(
                    StatusCode::NOT_FOUND,
                    json!({ "error": format!("session '@{}' not active on machine '{}'", sf, machine_id) }),
                );
            }
            Err(e) => return ctrl_err_resp(e),
        }
    }
    let after_id: i64 = qs
        .get("cursor")
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0)
        .max(0);
    let timeout_secs: u64 = qs
        .get("timeout")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(20)
        .min(30);

    let mut wake_rx = st.wake_tx.subscribe();
    let mut shutdown_rx = st.shutdown_rx.clone();
    let max_event_id = Control::max_wake_event_id(&st.pool).await.unwrap_or(0);
    let effective_after_id = if after_id > max_event_id { 0 } else { after_id };
    let mut events = Control::replay_wake_events(
        &st.pool,
        pid,
        &machine_id,
        effective_after_id,
        session_filter.as_deref(),
        100,
    )
    .await
    .unwrap_or_default();

    if events.is_empty() && timeout_secs > 0 {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline || *shutdown_rx.borrow() {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                _ = shutdown_rx.changed() => break,
                rec = wake_rx.recv() => {
                    match rec {
                        Ok(ev) => {
                            let sess_ok = session_filter.as_deref().map(|f| f == ev.session).unwrap_or(true);
                            if ev.principal_id == pid && ev.machine_id == machine_id && ev.event_id > effective_after_id && sess_ok {
                                events.push(ev);
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            events = Control::replay_wake_events(
                                &st.pool,
                                pid,
                                &machine_id,
                                effective_after_id,
                                session_filter.as_deref(),
                                100,
                            )
                            .await
                            .unwrap_or_default();
                            if !events.is_empty() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    }

    let next_cursor = events.last().map(|e| e.event_id).unwrap_or(effective_after_id);
    let wire: Vec<Value> = events.iter().map(|e| e.to_wire_json()).collect();
    json_resp(
        StatusCode::OK,
        json!({ "events": wire, "cursor": next_cursor, "max_event_id": max_event_id }),
    )
}

/// Client delivery acknowledgement (`POST /wake/ack` with `{event_id, outcome, detail?}`).
async fn wake_ack_handler(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let tok = bearer_token(&headers).unwrap_or_default();
    let pid = match Control::authenticate(&st.pool, &tok).await {
        Ok(Some(p)) => p,
        Ok(None) => return json_resp(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" })),
        Err(e) => return ctrl_err_resp(e),
    };
    let req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "invalid JSON body" })),
    };
    let event_id = req.get("event_id").and_then(|v| v.as_i64()).unwrap_or(0);
    let outcome = req.get("outcome").and_then(|v| v.as_str()).unwrap_or("");
    let detail = req.get("detail").and_then(|v| v.as_str()).unwrap_or("");
    if event_id <= 0 {
        return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "event_id required" }));
    }
    match Control::ack_wake_event(&st.pool, pid, event_id, outcome, detail).await {
        Ok(true) => json_resp(StatusCode::OK, json!({ "ok": true, "event_id": event_id, "outcome": outcome })),
        Ok(false) => json_resp(StatusCode::NOT_FOUND, json!({ "error": "wake event not found for this principal" })),
        Err(e) => ctrl_err_resp(e),
    }
}

/// How the in-process Slack bridge reaches this server.
fn slack_ctx(st: &AppState) -> crate::slack::ServerCtx<'_> {
    let host = match env::var("MEMNOS_BIND").unwrap_or_default().trim() {
        "" | "0.0.0.0" => "127.0.0.1".to_string(),
        "::" | "[::]" => "[::1]".to_string(),
        h if h.contains(':') && !h.starts_with('[') => format!("[{h}]"),
        h => h.to_string(),
    };
    crate::slack::ServerCtx {
        pool: &st.pool,
        url: format!("http://{host}:{}", st.port),
        handle: &st.slack,
    }
}

async fn workspace_api_handler(
    State(st): State<AppState>,
    AxumPath(sub): AxumPath<String>,
    method: Method,
    Query(qs): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if method == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    let tok = bearer_token(&headers).unwrap_or_default();
    let pid = match Control::authenticate(&st.pool, &tok).await {
        Ok(Some(p)) => p,
        Ok(None) => return json_resp(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" })),
        Err(e) => return ctrl_err_resp(e),
    };

    let b: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(v) => v,
            Err(_) => return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "invalid json" })),
        }
    };

    // One gate for every Slack route: tokens and allowlist are admin-only.
    if let Some(action) = sub.strip_prefix("slack/") {
        // Write-admin: a read-only `*` grant must not allowlist itself into write access.
        if !Control::is_write_admin(&st.pool, pid).await.unwrap_or(false) {
            return json_resp(StatusCode::FORBIDDEN, json!({ "error": "write-admin role required for Slack setup" }));
        }
        let post = method == Method::POST;
        if !post && method != Method::GET {
            return json_resp(StatusCode::METHOD_NOT_ALLOWED, json!({ "error": "method not allowed" }));
        }
        return match crate::slack::admin_api(slack_ctx(&st), action, post, &b).await {
            Ok(v) => json_resp(StatusCode::OK, v),
            Err((code, e)) => json_resp(
                StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                json!({ "error": crate::redact::redact(&e).0 }),
            ),
        };
    }

    match (sub.as_str(), method.clone()) {
        ("overview", Method::GET) => {
            let ns_filter = qs.get("namespace").map(|s| s.as_str());
            match Control::workspace_overview(&st.pool, pid, ns_filter).await {
                Ok(mut v) => {
                    let (rss_mb, footprint_mb) = current_process_memory_mb();
                    let emb_mode = if st.embedder.is_openai() {
                        format!("OpenAI ({}-d)", st.embedder.dim)
                    } else {
                        format!("Local {} ({}-d)", st.embedder.model_name(), st.embedder.dim)
                    };
                    if let Some(vitals) = v.get_mut("vitals").and_then(|x| x.as_object_mut()) {
                        vitals.insert("version".into(), json!(VERSION));
                        vitals.insert("build".into(), json!(BUILD_SHA));
                        vitals.insert("uptime_secs".into(), json!(st.started_at.elapsed().as_secs()));
                        vitals.insert("rss_mb".into(), json!(rss_mb));
                        vitals.insert("footprint_mb".into(), json!(footprint_mb));
                        vitals.insert("embedding_mode".into(), json!(emb_mode));
                        vitals.insert("ready".into(), json!(st.embed_configured.load(Ordering::Acquire)));
                        vitals.insert("warm".into(), json!(st.warm_proven.load(Ordering::Relaxed)));
                    }
                    json_resp(StatusCode::OK, v)
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("channel/messages", Method::GET) => {
            let ns = qs.get("namespace").map(|s| s.trim()).unwrap_or("");
            let ch = qs.get("channel").map(|s| s.trim()).unwrap_or("");
            if ns.is_empty() || ch.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "namespace and channel required" }),
                );
            }
            let limit = qs
                .get("limit")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(120);
            let before_id = qs.get("before_id").and_then(|s| s.parse::<i64>().ok());
            match Control::workspace_channel_messages(&st.pool, pid, ns, ch, limit, before_id).await {
                Ok(msgs) => json_resp(
                    StatusCode::OK,
                    json!({ "namespace": ns, "channel": ch, "messages": msgs }),
                ),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("channel/create", Method::POST) => {
            let ns = b.get("namespace").and_then(|v| v.as_str()).unwrap_or("").trim();
            let raw_ch = b.get("channel").and_then(|v| v.as_str()).unwrap_or("").trim();
            if ns.is_empty() || raw_ch.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "namespace and channel required" }),
                );
            }
            match Control::authorize(&st.pool, pid, ns, true).await {
                Ok(true) => {}
                Ok(false) => {
                    return json_resp(
                        StatusCode::FORBIDDEN,
                        json!({ "error": format!("write grant required on namespace '{}'", ns) }),
                    )
                }
                Err(e) => return ctrl_err_resp(e),
            }
            let ch = if raw_ch.starts_with('#') {
                raw_ch.to_string()
            } else {
                format!("#{}", raw_ch)
            };
            let desc = b.get("description").and_then(|v| v.as_str()).unwrap_or("");
            let ad = Advert {
                owner_session: "owner",
                description: desc,
                what_you_get: "",
                intents: None,
                metadata: None,
            };
            match Control::channel_advertise(&st.pool, ns, &ch, pid, ad).await {
                Ok(v) => {
                    st.channel_notify.notify_waiters();
                    json_resp(StatusCode::OK, v)
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("channel", Method::DELETE) => {
            let ns = qs
                .get("namespace")
                .map(|s| s.as_str())
                .or_else(|| b.get("namespace").and_then(|v| v.as_str()))
                .unwrap_or("")
                .trim();
            let ch = qs
                .get("channel")
                .map(|s| s.as_str())
                .or_else(|| b.get("channel").and_then(|v| v.as_str()))
                .unwrap_or("")
                .trim();
            if ns.is_empty() || ch.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "namespace and channel required" }),
                );
            }
            match Control::workspace_delete_channel(&st.pool, pid, ns, ch).await {
                Ok(v) => {
                    st.channel_notify.notify_waiters();
                    json_resp(StatusCode::OK, v)
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("channel/subscribe", Method::POST) => {
            let ns = b.get("namespace").and_then(|v| v.as_str()).unwrap_or("").trim();
            let ch = b.get("channel").and_then(|v| v.as_str()).unwrap_or("").trim();
            let sess = b
                .get("session_name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            match Control::workspace_manage_subscription(&st.pool, pid, ns, ch, sess, true).await {
                Ok(v) => {
                    st.channel_notify.notify_waiters();
                    json_resp(StatusCode::OK, v)
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("channel/unsubscribe", Method::POST) => {
            let ns = b.get("namespace").and_then(|v| v.as_str()).unwrap_or("").trim();
            let ch = b.get("channel").and_then(|v| v.as_str()).unwrap_or("").trim();
            let sess = b
                .get("session_name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            match Control::workspace_manage_subscription(&st.pool, pid, ns, ch, sess, false).await {
                Ok(v) => {
                    st.channel_notify.notify_waiters();
                    json_resp(StatusCode::OK, v)
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("channel/publish", Method::POST) => {
            let ns = b.get("namespace").and_then(|v| v.as_str()).unwrap_or("").trim();
            let ch = b.get("channel").and_then(|v| v.as_str()).unwrap_or("").trim();
            let sender = b
                .get("sender_session")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().trim_start_matches('@'))
                .filter(|s| !s.is_empty())
                .unwrap_or("owner");
            let content = b.get("content").and_then(|v| v.as_str()).unwrap_or("");
            if ns.is_empty() || ch.is_empty() || content.trim().is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "namespace, channel, and content required" }),
                );
            }
            match Control::authorize(&st.pool, pid, ns, true).await {
                Ok(true) => {}
                Ok(false) => {
                    return json_resp(
                        StatusCode::FORBIDDEN,
                        json!({ "error": format!("write grant required on namespace '{}'", ns) }),
                    )
                }
                Err(e) => return ctrl_err_resp(e),
            }
            let claimable = b.get("claimable").and_then(|v| v.as_bool()).unwrap_or(false);
            let default_intent = if claimable { "task" } else { "message" };
            let opts = PublishOpts {
                intent: b
                    .get("intent")
                    .and_then(|v| v.as_str())
                    .unwrap_or(default_intent)
                    .to_string(),
                metadata: b.get("metadata").cloned().unwrap_or_else(|| json!({})),
                description: String::new(),
                what_you_get: String::new(),
                claimable,
                reply_to: b.get("reply_to").and_then(|v| v.as_i64()).filter(|&x| x > 0),
            };
            match Control::channel_publish(&st.pool, ns, ch, sender, pid, content, &opts).await {
                Ok(v) => {
                    let ref_id = v.get("id").and_then(|x| x.as_i64()).unwrap_or(0);
                    emit_and_broadcast_channel_wakes(&st, ns, ch, ref_id, sender, &opts.intent, content, &opts.metadata).await;
                    st.channel_notify.notify_waiters();
                    let _ = st.event_tx.send(json!({
                        "type": "activity",
                        "op": "channel/publish",
                        "namespace": ns,
                        "actor": sender,
                        "detail": ch,
                        "ok": true,
                        "status": 200,
                        "latency_ms": 1,
                        "ts": chrono::Utc::now().to_rfc3339(),
                    }));
                    json_resp(StatusCode::OK, v)
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("session/messages", Method::GET) => {
            let ns = qs.get("namespace").map(|s| s.trim()).unwrap_or("");
            let sess = qs.get("session").map(|s| s.trim()).unwrap_or("");
            if ns.is_empty() || sess.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "namespace and session required" }),
                );
            }
            let limit = qs
                .get("limit")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(120);
            match Control::workspace_session_messages(&st.pool, pid, ns, sess, limit).await {
                Ok(msgs) => json_resp(
                    StatusCode::OK,
                    json!({ "namespace": ns, "session": sess, "messages": msgs }),
                ),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("session/send", Method::POST) => {
            let ns = b.get("namespace").and_then(|v| v.as_str()).unwrap_or("").trim();
            let to_s = b
                .get("to_session")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().trim_start_matches('@'))
                .unwrap_or("");
            let from_s = b
                .get("from_session")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().trim_start_matches('@'))
                .filter(|s| !s.is_empty())
                .unwrap_or("owner");
            let content = b.get("content").and_then(|v| v.as_str()).unwrap_or("");
            if ns.is_empty() || to_s.is_empty() || content.trim().is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "namespace, to_session, and content required" }),
                );
            }
            match Control::authorize(&st.pool, pid, ns, true).await {
                Ok(true) => {}
                Ok(false) => {
                    return json_resp(
                        StatusCode::FORBIDDEN,
                        json!({ "error": format!("write grant required on namespace '{}'", ns) }),
                    )
                }
                Err(e) => return ctrl_err_resp(e),
            }
            let opts = SendOpts {
                subject: b
                    .get("subject")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                intent: b
                    .get("intent")
                    .and_then(|v| v.as_str())
                    .unwrap_or("message")
                    .to_string(),
                priority: b
                    .get("priority")
                    .and_then(|v| v.as_str())
                    .unwrap_or("normal")
                    .to_string(),
                thread_key: String::new(),
                replaces_id: None,
                replace_pending: false,
                in_reply_to: None,
                metadata: json!({}),
            };
            match Control::inbox_send(&st.pool, ns, to_s, from_s, pid, content, &opts).await {
                Ok(mut v) => {
                    let ref_id = v.get("id").and_then(|x| x.as_i64()).unwrap_or(0);
                    emit_and_broadcast_inbox_wakes(&st, ns, to_s, ref_id, from_s, &opts.intent, content, &opts.thread_key, &opts.metadata).await;
                    let is_adm = Control::is_admin(&st.pool, pid).await.unwrap_or(false);
                    if let Some(hd_mode) = st
                        .spawner
                        .deliver_dm(
                            &st.pool,
                            st.port,
                            pid,
                            is_adm,
                            st.event_tx.clone(),
                            Arc::clone(&st.channel_notify),
                            ns,
                            to_s,
                            from_s,
                            content,
                        )
                        .await
                    {
                        v["headless_delivery"] = json!(hd_mode);
                    }
                    st.channel_notify.notify_waiters();
                    json_resp(StatusCode::OK, v)
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("spawner/status", Method::GET) => {
            let is_admin = Control::is_admin(&st.pool, pid).await.unwrap_or(false);
            let allowed_ns: Option<Vec<String>> = if is_admin {
                None
            } else if let Ok(c) = st.pool.get().await {
                Control::workspace_authorized_ns_map(&**c, pid)
                    .await
                    .ok()
                    .map(|v| v.into_iter().map(|(n, _)| n).collect())
            } else {
                Some(vec![])
            };
            json_resp(
                StatusCode::OK,
                st.spawner.status_snapshot(allowed_ns.as_deref(), is_admin),
            )
        }
        ("spawner/launch", Method::POST) => {
            let is_admin = Control::is_admin(&st.pool, pid).await.unwrap_or(false);
            if !is_admin {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "admin role required to spawn local headless workers" }),
                );
            }
            let lreq: crate::spawner::LaunchRequest = match serde_json::from_value(b.clone()) {
                Ok(r) => r,
                Err(e) => {
                    return json_resp(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": format!("invalid launch payload: {}", e) }),
                    )
                }
            };
            match st
                .spawner
                .launch(
                    st.pool.clone(),
                    st.port,
                    pid,
                    st.event_tx.clone(),
                    Arc::clone(&st.channel_notify),
                    lreq,
                )
                .await
            {
                Ok(rec) => json_resp(StatusCode::OK, json!({ "ok": true, "worker": rec })),
                Err(e) => json_resp(StatusCode::BAD_REQUEST, json!({ "error": e })),
            }
        }
        ("spawner/stop", Method::POST) => {
            let is_admin = Control::is_admin(&st.pool, pid).await.unwrap_or(false);
            if !is_admin {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "admin role required to stop local headless workers" }),
                );
            }
            let run_id = b.get("run_id").and_then(|v| v.as_u64());
            let handle = b.get("handle").and_then(|v| v.as_str());
            let ns_opt = b.get("namespace").and_then(|v| v.as_str());
            match st.spawner.stop_worker(run_id, handle, ns_opt) {
                Ok(v) => {
                    st.channel_notify.notify_waiters();
                    json_resp(StatusCode::OK, v)
                }
                Err(e) => json_resp(StatusCode::BAD_REQUEST, json!({ "error": e })),
            }
        }
        ("session/quota", Method::POST) => {
            let ns = b.get("namespace").and_then(|v| v.as_str()).unwrap_or("").trim();
            let sess = b
                .get("session_name")
                .or_else(|| b.get("name"))
                .or_else(|| b.get("session"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let paused = b.get("paused").and_then(|v| v.as_bool()).unwrap_or(true);
            let mins = b.get("cooldown_minutes").and_then(|v| v.as_i64()).unwrap_or(60);
            let reason = b.get("reason").and_then(|v| v.as_str()).unwrap_or("");
            if ns.is_empty() || sess.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "namespace and session_name required" }),
                );
            }
            match Control::workspace_set_session_quota(&st.pool, pid, ns, sess, paused, mins, reason)
                .await
            {
                Ok(v) => {
                    st.channel_notify.notify_waiters();
                    json_resp(StatusCode::OK, v)
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("session/rename", Method::POST) => {
            let ns = b.get("namespace").and_then(|v| v.as_str()).unwrap_or("").trim();
            let old_s = b.get("old_name").and_then(|v| v.as_str()).unwrap_or("").trim();
            let new_s = b.get("new_name").and_then(|v| v.as_str()).unwrap_or("").trim();
            if ns.is_empty() || old_s.is_empty() || new_s.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "namespace, old_name, and new_name required" }),
                );
            }
            match Control::workspace_rename_session(&st.pool, pid, ns, old_s, new_s).await {
                Ok(v) => {
                    sync_local_session_rename(&v);
                    st.channel_notify.notify_waiters();
                    json_resp(StatusCode::OK, v)
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("session", Method::DELETE) => {
            let ns = qs
                .get("namespace")
                .map(|s| s.as_str())
                .or_else(|| b.get("namespace").and_then(|v| v.as_str()))
                .unwrap_or("")
                .trim();
            let sess = qs
                .get("session")
                .map(|s| s.as_str())
                .or_else(|| b.get("session_name").and_then(|v| v.as_str()))
                .unwrap_or("")
                .trim();
            if ns.is_empty() || sess.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "namespace and session required" }),
                );
            }
            match Control::workspace_delete_session(&st.pool, pid, ns, sess).await {
                Ok(v) => {
                    st.channel_notify.notify_waiters();
                    json_resp(StatusCode::OK, v)
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("memories", Method::GET) => {
            let ns = qs.get("namespace").map(|s| s.as_str());
            let ftype = qs
                .get("type")
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty());
            if let Some(ref ft) = ftype {
                if !ALLOWED_MEMORY_TYPES.contains(&ft.as_str()) {
                    return json_resp(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": format!("unknown type {:?}", ft) }),
                    );
                }
            }
            let q = qs.get("q").map(|s| s.as_str());
            let limit = qs
                .get("limit")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(50);
            let offset = qs
                .get("offset")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            match Control::workspace_memories(
                &st.pool,
                pid,
                ns,
                ftype.as_deref(),
                q,
                limit,
                offset,
            )
            .await
            {
                Ok(memories) => json_resp(
                    StatusCode::OK,
                    json!({ "memories": memories, "limit": limit, "offset": offset }),
                ),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("activity", Method::GET) => {
            let limit = qs
                .get("limit")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(60);
            let after_id = qs.get("after_id").and_then(|s| s.parse::<i64>().ok());
            match Control::workspace_recent_activity(&st.pool, pid, limit, after_id).await {
                Ok(events) => json_resp(StatusCode::OK, json!({ "events": events })),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("constraints", Method::GET) => {
            let ns = qs.get("namespace").map(|s| s.as_str());
            match Control::workspace_constraints(&st.pool, pid, ns).await {
                Ok(v) => json_resp(StatusCode::OK, v),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("constraints/validate", Method::POST) => {
            let ns = b
                .get("namespace")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty());
            let tool_subj = b
                .get("tool_subject")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let statement = b
                .get("statement")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();

            let mut out = serde_json::Map::new();
            out.insert("ok".to_string(), json!(true));

            if !tool_subj.is_empty() {
                match Control::workspace_validate_tool(&st.pool, pid, ns, tool_subj).await {
                    Ok(tv) => {
                        out.insert("tool_validation".to_string(), tv);
                    }
                    Err(e) => return ctrl_err_resp(e),
                }
            }

            if !statement.is_empty() {
                let cs_data = match Control::workspace_constraints(&st.pool, pid, ns).await {
                    Ok(d) => d,
                    Err(e) => return ctrl_err_resp(e),
                };
                let target_nss: Vec<String> = cs_data
                    .get("target_namespaces")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();

                let corpus_hits = if !target_nss.is_empty() {
                    st.store
                        .corpus_check(&target_nss, statement, 10, None)
                        .await
                        .unwrap_or_default()
                } else {
                    vec![]
                };

                // Also rank pinned constraints by token/substring overlap so prose constraints match deterministically even before corpus ingest
                let pinned = cs_data
                    .get("pinned_constraints")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let words: Vec<String> = statement
                    .to_lowercase()
                    .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
                    .filter(|w| w.len() >= 3)
                    .map(|w| w.to_string())
                    .collect();
                let mut pinned_matches: Vec<Value> = pinned
                    .into_iter()
                    .filter_map(|mut p| {
                        let txt = p
                            .get("content")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_lowercase();
                        let subj = p
                            .get("subject")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_lowercase();
                        let hits = words
                            .iter()
                            .filter(|w| txt.contains(w.as_str()) || subj.contains(w.as_str()))
                            .count();
                        if hits > 0 || words.is_empty() {
                            if let Some(obj) = p.as_object_mut() {
                                obj.insert("matched_terms".to_string(), json!(hits));
                            }
                            Some((hits, p))
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
                    .into_iter()
                    .map(|(_, p)| p)
                    .collect();
                pinned_matches.sort_by(|a, b| {
                    let ha = a.get("matched_terms").and_then(|x| x.as_u64()).unwrap_or(0);
                    let hb = b.get("matched_terms").and_then(|x| x.as_u64()).unwrap_or(0);
                    hb.cmp(&ha)
                });
                pinned_matches.truncate(12);

                let reconcile = if let Some(single_ns) = ns.filter(|s| *s != "*") {
                    st.store
                        .reconcile_claim(single_ns, statement, None, None)
                        .await
                        .ok()
                } else {
                    None
                };

                out.insert(
                    "statement_validation".to_string(),
                    json!({
                        "statement": statement,
                        "pinned_matches": pinned_matches,
                        "corpus_matches": corpus_hits,
                        "reconcile": reconcile,
                    }),
                );
            }

            json_resp(StatusCode::OK, Value::Object(out))
        }
        ("constraints/enforcement", Method::POST) => {
            let ns = b.get("namespace").and_then(|v| v.as_str()).unwrap_or("");
            let rule_text = b.get("rule_text").and_then(|v| v.as_str()).unwrap_or("");
            let level = b
                .get("enforce_level")
                .and_then(|v| v.as_str())
                .unwrap_or("block");
            let matcher = b.get("tool_matcher").and_then(|v| v.as_str()).unwrap_or("");
            match Control::workspace_add_enforcement(&st.pool, pid, ns, rule_text, level, matcher)
                .await
            {
                Ok(id) => json_resp(StatusCode::OK, json!({ "ok": true, "id": id })),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("constraints/enforcement", Method::DELETE) => {
            let id = qs
                .get("id")
                .and_then(|s| s.parse::<i64>().ok())
                .or_else(|| b.get("id").and_then(|v| v.as_i64()))
                .unwrap_or(0);
            if id <= 0 {
                return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "id required" }));
            }
            match Control::workspace_remove_enforcement(&st.pool, pid, id).await {
                Ok(removed) => json_resp(StatusCode::OK, json!({ "ok": true, "removed": removed })),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("constraints/pin", Method::POST) => {
            let ns = b.get("namespace").and_then(|v| v.as_str()).unwrap_or("").trim();
            let text = b.get("text").and_then(|v| v.as_str()).unwrap_or("").trim();
            let subject = b
                .get("subject")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty());
            if ns.is_empty() || text.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "namespace and text required" }),
                );
            }
            match Control::authorize(&st.pool, pid, ns, true).await {
                Ok(true) => {}
                Ok(false) => {
                    return json_resp(
                        StatusCode::FORBIDDEN,
                        json!({ "error": format!("write grant required on namespace '{}'", ns) }),
                    )
                }
                Err(e) => return ctrl_err_resp(e),
            }
            let p_name = Control::principal_info(&st.pool, pid)
                .await
                .ok()
                .flatten()
                .and_then(|v| v.get("name").and_then(|s| s.as_str()).map(|s| s.to_string()));
            let _ = Control::create_namespace(&st.pool, ns, Some(pid), None).await;
            match st
                .store
                .remember_ex_with_principal(
                    ns,
                    text,
                    Some("user"),
                    None,
                    Some("constraint"),
                    subject,
                    p_name.as_deref(),
                    Some(pid),
                    None,
                    None,
                    true,
                    false,
                )
                .await
            {
                Ok(v) => json_resp(StatusCode::OK, v),
                Err(e) => json_resp(StatusCode::BAD_REQUEST, json!({ "error": e })),
            }
        }
        ("constraints/pin", Method::DELETE) => {
            let id = qs
                .get("id")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            let ns = qs.get("namespace").map(|s| s.as_str()).unwrap_or("");
            if id <= 0 || ns.trim().is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "id and namespace required" }),
                );
            }
            match Control::workspace_retire_pinned_constraint(&st.pool, pid, ns, id).await {
                Ok(retired) => json_resp(StatusCode::OK, json!({ "ok": true, "retired": retired })),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("namespace/detail", Method::GET) => {
            let ns = qs.get("namespace").map(|s| s.as_str()).unwrap_or("").trim();
            if ns.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "namespace required" }),
                );
            }
            match Control::workspace_namespace_detail(&st.pool, pid, ns).await {
                Ok(v) => json_resp(StatusCode::OK, v),
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("namespace/create", Method::POST) => {
            let name = b.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
            if name.is_empty()
                || name.len() > 200
                || name == "*"
                || name.contains('*')
                || name.starts_with("secret:")
            {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "valid concrete namespace name required (<=200 chars)" }),
                );
            }
            match Control::authorize(&st.pool, pid, name, true).await {
                Ok(true) => {}
                Ok(false) => {
                    return json_resp(
                        StatusCode::FORBIDDEN,
                        json!({ "error": format!("write grant required to create namespace '{}'", name) }),
                    )
                }
                Err(e) => return ctrl_err_resp(e),
            }
            let desc = b
                .get("description")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty());
            if let Err(e) = Control::create_namespace(&st.pool, name, Some(pid), desc).await {
                return ctrl_err_resp(e);
            }
            let kind = b
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("memory")
                .trim();
            if matches!(kind, "memory" | "knowledge") {
                if let Err(e) = Control::set_namespace_kind(&st.pool, name, kind).await {
                    return ctrl_err_resp(e);
                }
            }
            if let Some(inh) = b.get("inherit_ancestors").and_then(|v| v.as_bool()) {
                let _ = Control::set_namespace_inherit_ancestors(&st.pool, name, inh).await;
            }
            if let Some(dst) = b
                .get("link_to")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty() && *s != name)
            {
                let lkind = b
                    .get("link_kind")
                    .and_then(|v| v.as_str())
                    .unwrap_or("link")
                    .trim();
                if Control::authorize(&st.pool, pid, dst, false)
                    .await
                    .unwrap_or(false)
                {
                    let _ = Control::link_namespaces(&st.pool, name, dst, Some(pid), lkind).await;
                }
            }
            if let Some(bkey) = b
                .get("bind_key")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                let ktype = b
                    .get("bind_key_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("repo")
                    .trim();
                let _ = Control::upsert_binding(&st.pool, pid, ktype, bkey, name, None).await;
            }
            if let Ok(mut g) = st.ns_cache.lock() {
                *g = None;
            }
            let _ = st.event_tx.send(json!({ "type": "refresh", "namespace": name }));
            json_resp(StatusCode::OK, json!({ "ok": true, "name": name }))
        }
        ("namespace/update", Method::POST) => {
            let name = b.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
            if name.is_empty() || name == "*" || name.starts_with("secret:") {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "concrete namespace name required" }),
                );
            }
            match Control::authorize(&st.pool, pid, name, true).await {
                Ok(true) => {}
                Ok(false) => {
                    return json_resp(
                        StatusCode::FORBIDDEN,
                        json!({ "error": format!("write grant required on namespace '{}'", name) }),
                    )
                }
                Err(e) => return ctrl_err_resp(e),
            }
            if let Some(desc) = b.get("description").and_then(|v| v.as_str()) {
                if let Err(e) =
                    Control::create_namespace(&st.pool, name, Some(pid), Some(desc.trim())).await
                {
                    return ctrl_err_resp(e);
                }
            }
            if let Some(kind) = b.get("kind").and_then(|v| v.as_str()).map(|s| s.trim()) {
                if matches!(kind, "memory" | "knowledge") {
                    if let Err(e) = Control::set_namespace_kind(&st.pool, name, kind).await {
                        return ctrl_err_resp(e);
                    }
                }
            }
            if let Some(inh) = b.get("inherit_ancestors").and_then(|v| v.as_bool()) {
                if let Err(e) = Control::set_namespace_inherit_ancestors(&st.pool, name, inh).await
                {
                    return ctrl_err_resp(e);
                }
            }
            if let Ok(mut g) = st.ns_cache.lock() {
                *g = None;
            }
            let _ = st.event_tx.send(json!({ "type": "refresh", "namespace": name }));
            json_resp(StatusCode::OK, json!({ "ok": true, "name": name }))
        }
        ("namespace/link", Method::POST) => {
            let src = b.get("src").and_then(|v| v.as_str()).unwrap_or("").trim();
            let dst = b.get("dst").and_then(|v| v.as_str()).unwrap_or("").trim();
            let kind = b
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("link")
                .trim();
            if src.is_empty() || dst.is_empty() || src == dst {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "distinct src and dst namespaces required" }),
                );
            }
            if !Control::authorize(&st.pool, pid, src, true)
                .await
                .unwrap_or(false)
            {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": format!("write grant required on '{}'", src) }),
                );
            }
            if !Control::authorize(&st.pool, pid, dst, false)
                .await
                .unwrap_or(false)
            {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": format!("read grant required on target '{}'", dst) }),
                );
            }
            match Control::link_namespaces(&st.pool, src, dst, Some(pid), kind).await {
                Ok(()) => {
                    if let Ok(mut g) = st.ns_cache.lock() {
                        *g = None;
                    }
                    let _ = st.event_tx.send(json!({ "type": "refresh", "namespace": src }));
                    json_resp(
                        StatusCode::OK,
                        json!({ "ok": true, "src": src, "dst": dst, "kind": kind }),
                    )
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("namespace/unlink", Method::POST) => {
            let src = b.get("src").and_then(|v| v.as_str()).unwrap_or("").trim();
            let dst = b.get("dst").and_then(|v| v.as_str()).unwrap_or("").trim();
            if src.is_empty() || dst.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "src and dst required" }),
                );
            }
            if !Control::authorize(&st.pool, pid, src, true)
                .await
                .unwrap_or(false)
            {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": format!("write grant required on '{}'", src) }),
                );
            }
            match Control::unlink_namespaces(&st.pool, src, dst).await {
                Ok(removed) => {
                    if let Ok(mut g) = st.ns_cache.lock() {
                        *g = None;
                    }
                    let _ = st.event_tx.send(json!({ "type": "refresh", "namespace": src }));
                    json_resp(StatusCode::OK, json!({ "ok": true, "removed": removed }))
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("namespace/bind", Method::POST) => {
            let ns = b.get("namespace").and_then(|v| v.as_str()).unwrap_or("").trim();
            let ktype = b
                .get("key_type")
                .and_then(|v| v.as_str())
                .unwrap_or("repo")
                .trim();
            let key = b.get("key").and_then(|v| v.as_str()).unwrap_or("").trim();
            let host_id = b
                .get("host_id")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty());
            if ns.is_empty() || key.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "namespace and key required" }),
                );
            }
            if !Control::authorize(&st.pool, pid, ns, true)
                .await
                .unwrap_or(false)
            {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": format!("write grant required on '{}'", ns) }),
                );
            }
            match Control::upsert_binding(&st.pool, pid, ktype, key, ns, host_id).await {
                Ok(v) => {
                    let _ = st.event_tx.send(json!({ "type": "refresh", "namespace": ns }));
                    json_resp(StatusCode::OK, json!({ "ok": true, "binding": v }))
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("namespace/unbind", Method::POST) => {
            let id = b
                .get("id")
                .and_then(|v| v.as_i64())
                .or_else(|| qs.get("id").and_then(|s| s.parse::<i64>().ok()))
                .unwrap_or(0);
            if id <= 0 {
                return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "id required" }));
            }
            let is_adm = Control::is_admin(&st.pool, pid).await.unwrap_or(false);
            let removed = if is_adm {
                if let Ok(c) = st.pool.get().await {
                    c.execute("DELETE FROM memnos_control.bindings WHERE id = $1", &[&id])
                        .await
                        .map(|n| n > 0)
                        .unwrap_or(false)
                } else {
                    false
                }
            } else {
                Control::delete_binding(&st.pool, pid, id)
                    .await
                    .unwrap_or(false)
            };
            let _ = st.event_tx.send(json!({ "type": "refresh", "namespace": "*" }));
            json_resp(StatusCode::OK, json!({ "ok": true, "removed": removed }))
        }
        ("namespace/transfer", Method::POST) => {
            let src = b.get("src").and_then(|v| v.as_str()).unwrap_or("").trim();
            let dst = b.get("dst").and_then(|v| v.as_str()).unwrap_or("").trim();
            let mode = b
                .get("mode")
                .and_then(|v| v.as_str())
                .unwrap_or("merge")
                .trim();
            let dry_run = b.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false);
            let like_filter = b
                .get("like_filter")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty());

            if src.is_empty() || src == "*" || src.starts_with("secret:") {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "concrete source namespace required" }),
                );
            }
            if !matches!(mode, "merge" | "move" | "copy") {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "mode must be 'merge', 'move', or 'copy'" }),
                );
            }

            if dry_run {
                return match Control::workspace_namespace_transfer_preview(
                    &st.pool,
                    pid,
                    src,
                    like_filter,
                )
                .await
                {
                    Ok(v) => json_resp(StatusCode::OK, v),
                    Err(e) => ctrl_err_resp(e),
                };
            }

            if dst.is_empty()
                || dst.len() > 200
                || dst == "*"
                || dst.contains('*')
                || dst.starts_with("secret:")
                || dst == src
            {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "distinct concrete target namespace required" }),
                );
            }

            let need_src_write = mode != "copy";
            if !Control::authorize(&st.pool, pid, src, need_src_write)
                .await
                .unwrap_or(false)
            {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({
                        "error": format!(
                            "{} grant required on source namespace '{}'",
                            if need_src_write { "write" } else { "read" },
                            src
                        )
                    }),
                );
            }
            if !Control::authorize(&st.pool, pid, dst, true)
                .await
                .unwrap_or(false)
            {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": format!("write grant required on target namespace '{}'", dst) }),
                );
            }

            let is_adm = Control::is_admin(&st.pool, pid).await.unwrap_or(false);
            let include_memories = b
                .get("include_memories")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let include_coordination = b
                .get("include_coordination")
                .and_then(|v| v.as_bool())
                .unwrap_or(mode != "copy");
            let include_routing = b
                .get("include_routing")
                .and_then(|v| v.as_bool())
                .unwrap_or(mode == "merge");
            let delete_source = b
                .get("delete_source")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let pre_backup = if mode != "copy" || delete_source {
                match crate::backup::take_verified_db_backup_dsn(
                    &st.pg_dsn,
                    "pre-transfer",
                    None,
                    1,
                )
                .await
                {
                    Ok(p) => Some(p.to_string_lossy().to_string()),
                    Err(e) => {
                        return json_resp(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({ "error": e }),
                        );
                    }
                }
            } else {
                None
            };

            let (mem_res, ctrl_res, source_deleted) = match Control::transfer_namespace_atomic(
                &st.pool,
                &st.store,
                pid,
                is_adm,
                src,
                dst,
                mode,
                like_filter,
                include_memories,
                include_coordination,
                include_routing,
                delete_source && mode == "merge",
            )
            .await
            {
                Ok(v) => v,
                Err(e) => return ctrl_err_resp(e),
            };

            if let Ok(mut g) = st.ns_cache.lock() {
                *g = None;
            }
            st.channel_notify.notify_waiters();
            let _ = st.event_tx.send(json!({
                "type": "activity",
                "op": format!("namespace/{}", mode),
                "namespace": dst,
                "actor": "workspace",
                "detail": format!("{} -> {}", src, dst),
                "ok": true,
            }));
            let _ = st.event_tx.send(json!({ "type": "refresh", "namespace": "*" }));

            json_resp(
                StatusCode::OK,
                json!({
                    "ok": true,
                    "mode": mode,
                    "src": src,
                    "dst": dst,
                    "memories": mem_res,
                    "coordination": ctrl_res,
                    "source_deleted": source_deleted,
                    "pre_backup": pre_backup,
                }),
            )
        }
        ("namespace", Method::DELETE) => {
            if !Control::is_admin(&st.pool, pid).await.unwrap_or(false) {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "admin role required to delete namespaces" }),
                );
            }
            let ns = qs
                .get("namespace")
                .or_else(|| qs.get("name"))
                .map(|s| s.as_str())
                .or_else(|| b.get("namespace").and_then(|v| v.as_str()))
                .unwrap_or("")
                .trim();
            let purge = qs
                .get("purge")
                .map(|s| s == "1" || s == "true")
                .or_else(|| b.get("purge").and_then(|v| v.as_bool()))
                .unwrap_or(false);
            if ns.is_empty() || ns == "*" || ns.starts_with("secret:") {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "concrete namespace required" }),
                );
            }
            let pre_backup = if purge {
                match crate::backup::take_verified_db_backup_dsn(&st.pg_dsn, "pre-purge", None, 1)
                    .await
                {
                    Ok(p) => Some(p.to_string_lossy().to_string()),
                    Err(e) => {
                        return json_resp(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({ "error": e }),
                        );
                    }
                }
            } else {
                None
            };
            match Control::delete_namespace(&st.pool, ns, purge).await {
                Ok(()) => {
                    if let Ok(mut g) = st.ns_cache.lock() {
                        *g = None;
                    }
                    let _ = st.event_tx.send(json!({ "type": "refresh", "namespace": "*" }));
                    json_resp(
                        StatusCode::OK,
                        json!({ "ok": true, "deleted": ns, "purged": purge, "pre_backup": pre_backup }),
                    )
                }
                Err(e) => ctrl_err_resp(e),
            }
        }
        ("doctor", Method::GET) => {
            let ns_opt = qs.get("namespace").map(|s| s.as_str());
            match crate::doctor::run_doctor_scan(&st.pool, Some(pid), ns_opt).await {
                Ok(v) => json_resp(StatusCode::OK, v),
                Err(e) if e.starts_with("Forbidden:") => json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": e.trim_start_matches("Forbidden:").trim() }),
                ),
                Err(e) => json_resp(StatusCode::BAD_REQUEST, json!({ "error": e })),
            }
        }
        ("doctor/run", Method::POST) => {
            let ns_opt = b
                .get("namespace")
                .and_then(|v| v.as_str())
                .or_else(|| qs.get("namespace").map(|s| s.as_str()));
            let dry_run = b.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false);
            let actions: Vec<String> = b
                .get("actions")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .or_else(|| {
                    b.get("action")
                        .and_then(|v| v.as_str())
                        .map(|s| vec![s.trim().to_string()])
                })
                .unwrap_or_else(|| vec!["all".to_string()]);

            match crate::doctor::execute_doctor_actions(
                &st.pool,
                &st.store,
                &st.pg_dsn,
                Some(pid),
                ns_opt,
                &actions,
                dry_run,
                Some(&st.event_tx),
            )
            .await
            {
                Ok(v) => {
                    if !dry_run {
                        if let Ok(mut g) = st.ns_cache.lock() {
                            *g = None;
                        }
                        st.channel_notify.notify_waiters();
                        let _ = st.event_tx.send(json!({
                            "type": "activity",
                            "op": "doctor/run",
                            "namespace": ns_opt.unwrap_or("*"),
                            "actor": "doctor",
                            "detail": actions.join(","),
                            "ok": true,
                        }));
                        let _ = st.event_tx.send(json!({ "type": "refresh", "namespace": "*" }));
                    }
                    json_resp(StatusCode::OK, v)
                }
                Err(e) if e.starts_with("Forbidden:") => json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": e.trim_start_matches("Forbidden:").trim() }),
                ),
                Err(e) => json_resp(StatusCode::BAD_REQUEST, json!({ "error": e })),
            }
        }
        ("chat/threads", Method::GET) => {
            if !Control::is_admin(&st.pool, pid).await.unwrap_or(false) {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "admin role required for Ask MEMNOS" }),
                );
            }
            match st.copilot.list_threads(&st.pool, pid).await {
                Ok(v) => json_resp(StatusCode::OK, v),
                Err(e) => json_resp(StatusCode::BAD_REQUEST, json!({ "error": e })),
            }
        }
        ("chat/messages", Method::GET) => {
            if !Control::is_admin(&st.pool, pid).await.unwrap_or(false) {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "admin role required for Ask MEMNOS" }),
                );
            }
            let tid = qs
                .get("thread_id")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            if tid <= 0 {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "thread_id required" }),
                );
            }
            match st.copilot.get_thread_messages(&st.pool, pid, tid).await {
                Ok(v) => json_resp(StatusCode::OK, v),
                Err(e) if e.starts_with("NotFound:") => json_resp(
                    StatusCode::NOT_FOUND,
                    json!({ "error": e.trim_start_matches("NotFound:").trim() }),
                ),
                Err(e) => json_resp(StatusCode::BAD_REQUEST, json!({ "error": e })),
            }
        }
        ("chat/digest", Method::GET) => {
            if !Control::is_admin(&st.pool, pid).await.unwrap_or(false) {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "admin role required for Ask MEMNOS" }),
                );
            }
            let ns_opt = qs.get("namespace").map(|s| s.as_str());
            let hrs = qs
                .get("hours")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(8);
            match crate::copilot::CopilotEngine::build_digest(&st.pool, pid, ns_opt, hrs).await {
                Ok(v) => json_resp(StatusCode::OK, v),
                Err(e) if e.starts_with("Forbidden:") => json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": e.trim_start_matches("Forbidden:").trim() }),
                ),
                Err(e) => json_resp(StatusCode::BAD_REQUEST, json!({ "error": e })),
            }
        }
        ("chat/send", Method::POST) => {
            if !Control::is_admin(&st.pool, pid).await.unwrap_or(false) {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "admin role required for Ask MEMNOS" }),
                );
            }
            let creq: crate::copilot::CopilotSendRequest = match serde_json::from_value(b.clone()) {
                Ok(r) => r,
                Err(e) => {
                    return json_resp(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": format!("invalid chat payload: {}", e) }),
                    )
                }
            };
            match st
                .copilot
                .send_message(
                    st.pool.clone(),
                    st.port,
                    pid,
                    st.event_tx.clone(),
                    Arc::clone(&st.channel_notify),
                    creq,
                )
                .await
            {
                Ok(v) => json_resp(StatusCode::OK, v),
                Err(e) if e.starts_with("Forbidden:") => json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": e.trim_start_matches("Forbidden:").trim() }),
                ),
                Err(e) if e.starts_with("NotFound:") => json_resp(
                    StatusCode::NOT_FOUND,
                    json!({ "error": e.trim_start_matches("NotFound:").trim() }),
                ),
                Err(e) if e.starts_with("TooManyRequests:") => json_resp(
                    StatusCode::TOO_MANY_REQUESTS,
                    json!({ "error": e.trim_start_matches("TooManyRequests:").trim() }),
                ),
                Err(e) => json_resp(StatusCode::BAD_REQUEST, json!({ "error": e })),
            }
        }
        ("chat/stop", Method::POST) => {
            if !Control::is_admin(&st.pool, pid).await.unwrap_or(false) {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "admin role required for Ask MEMNOS" }),
                );
            }
            let tid = b
                .get("thread_id")
                .and_then(|v| v.as_i64())
                .or_else(|| qs.get("thread_id").and_then(|s| s.parse::<i64>().ok()))
                .unwrap_or(0);
            if tid <= 0 {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "thread_id required" }),
                );
            }
            match st.copilot.stop_thread(&st.pool, pid, tid).await {
                Ok(v) => json_resp(StatusCode::OK, v),
                Err(e) if e.starts_with("NotFound:") => json_resp(
                    StatusCode::NOT_FOUND,
                    json!({ "error": e.trim_start_matches("NotFound:").trim() }),
                ),
                Err(e) => json_resp(StatusCode::BAD_REQUEST, json!({ "error": e })),
            }
        }
        ("chat/thread", Method::DELETE) => {
            if !Control::is_admin(&st.pool, pid).await.unwrap_or(false) {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "admin role required for Ask MEMNOS" }),
                );
            }
            let tid = qs
                .get("thread_id")
                .and_then(|s| s.parse::<i64>().ok())
                .or_else(|| b.get("thread_id").and_then(|v| v.as_i64()))
                .unwrap_or(0);
            if tid <= 0 {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "thread_id required" }),
                );
            }
            match st.copilot.delete_thread(&st.pool, pid, tid).await {
                Ok(v) => json_resp(StatusCode::OK, v),
                Err(e) if e.starts_with("NotFound:") => json_resp(
                    StatusCode::NOT_FOUND,
                    json!({ "error": e.trim_start_matches("NotFound:").trim() }),
                ),
                Err(e) => json_resp(StatusCode::BAD_REQUEST, json!({ "error": e })),
            }
        }
        _ => json_resp(
            StatusCode::NOT_FOUND,
            json!({ "error": "unknown workspace route" }),
        ),
    }
}

async fn api_post_handler(
    State(st): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        return json_resp(StatusCode::NOT_FOUND, json!({ "error": "not found" }));
    }
    let t0 = Instant::now();
    let path = uri.path();
    let action = path.trim_start_matches('/');

    let req: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(v) if v.is_object() => v,
            _ => return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "invalid json" })),
        }
    };

    let tok = bearer_token(&headers).unwrap_or_default();
    let pid = match Control::authenticate(&st.pool, &tok).await {
        Ok(Some(p)) => p,
        Ok(None) => return json_resp(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" })),
        Err(e) => return ctrl_err_resp(e),
    };

    if requires_embedding_setup(path) {
        let configured = st.embed_configured.load(Ordering::Acquire);
        let models_ready = configured
            && crate::rerank::models_ready_for_server(st.embedder.is_openai());
        if !models_ready {
            let reason = if !configured {
                st.setup_reason
                    .lock()
                    .ok()
                    .map(|g| g.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        "memnos is not set up yet, run `memnos setup embeddings`".to_string()
                    })
            } else if let Some(err) = crate::rerank::prewarm_error() {
                err
            } else {
                "memnos models are still loading — wait for /readyz before querying".to_string()
            };
            return json_resp(StatusCode::SERVICE_UNAVAILABLE, json!({ "error": reason }));
        }
    }

    let principal_name = Control::principal_info(&st.pool, pid)
        .await
        .ok()
        .flatten()
        .and_then(|v| v.get("name").and_then(|s| s.as_str()).map(|s| s.to_string()));

    let actor_model_hint = req
        .get("actor_model")
        .or_else(|| req.get("model"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let actor_hint = req
        .get("actor_session")
        .or_else(|| req.get("session_name"))
        .or_else(|| req.get("name"))
        .or_else(|| req.get("sender_session"))
        .or_else(|| req.get("from_session"))
        .or_else(|| req.get("agent"))
        .or_else(|| req.get("author"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let speaker_prefix = req
        .get("speaker")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| format!("[{}] ", s))
        .unwrap_or_default();
    let op_detail = req
        .get("query")
        .or_else(|| req.get("channel"))
        .or_else(|| req.get("statement"))
        .or_else(|| req.get("subject"))
        .or_else(|| req.get("to_session"))
        .or_else(|| req.get("content"))
        .or_else(|| req.get("text"))
        .and_then(|v| v.as_str())
        .map(|s| {
            let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
            format!("{}{}", speaker_prefix, flat)
                .chars()
                .take(84)
                .collect::<String>()
        })
        .unwrap_or_default();

    let raw_ns = req
        .get("namespace")
        .and_then(|v| v.as_str())
        .or_else(|| {
            headers
                .get("x-memnos-namespace")
                .and_then(|h| h.to_str().ok())
        })
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());

    let scope_wide = path == "/recall/wide"
        || matches!(
            req.get("scope").and_then(|v| v.as_str()),
            Some("all" | "wide")
        );
    let ns_optional = (scope_wide
        && matches!(
            path,
            "/recall" | "/recall/wide" | "/recall_v2" | "/memory/search" | "/memory/context"
        ))
        || path == "/recall/explain";
    let ns = match raw_ns {
        Some(s) => s.to_string(),
        None if ns_optional => "default".to_string(),
        None => {
            return json_resp(
                StatusCode::BAD_REQUEST,
                json!({ "error": "namespace required" }),
            );
        }
    };

    let write = is_write_op(path);

    if !(scope_wide
        && matches!(
            path,
            "/recall" | "/recall/wide" | "/recall_v2" | "/memory/search" | "/memory/context"
        ))
        && path != "/recall/explain"
    {
        match Control::authorize(&st.pool, pid, &ns, write).await {
            Ok(true) => {}
            Ok(false) => {
                let _ = Control::audit(
                    &st.pool,
                    Some(pid),
                    action,
                    Some(&ns),
                    false,
                    Some(json!({ "reason": "forbidden" })),
                    Some(t0.elapsed().as_millis() as i32),
                    None,
                    Some(403),
                )
                .await;
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": format!("forbidden for namespace {:?}", ns) }),
                );
            }
            Err(e) => return ctrl_err_resp(e),
        }
    }

    if !matches!(path, "/health" | "/status") {
        st.touch_activity();
    }
    let result: Result<(StatusCode, Value), Response> = match path {
        "/remember" | "/memory/write" => {
            st.touch_activity();
            let text = req
                .get("text")
                .or_else(|| req.get("content"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "text required" }));
            }
            let mtype: Option<&str> = match req.get("type").or_else(|| req.get("memory_type")) {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if s.trim().is_empty() => None,
                Some(Value::String(s)) => {
                    let t = s.trim();
                    if !ALLOWED_MEMORY_TYPES.contains(&t) {
                        return json_resp(
                            StatusCode::BAD_REQUEST,
                            json!({ "error": format!("unknown memory type {:?}", t) }),
                        );
                    }
                    Some(t)
                }
                _ => {
                    return json_resp(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": "type must be a string" }),
                    );
                }
            };
            let speaker = req.get("speaker").and_then(|v| v.as_str()).or(Some("user"));
            let session_id = req
                .get("session_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let csubj = req
                .get("constraint_subject")
                .or_else(|| req.get("subject"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let code_anchors = req.get("code_anchors").cloned();
            let do_extract = req.get("extract").and_then(|v| v.as_bool()).unwrap_or(true);
            let async_mode = req.get("async").and_then(|v| v.as_bool()).unwrap_or(false);
            let source_ref = req
                .get("source_ref")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let extract_profile = req
                .get("profile")
                .or_else(|| req.get("extract_profile"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let turn_ts: Option<chrono::DateTime<chrono::Utc>> = match req
                .get("observed_at")
                .or_else(|| req.get("ts"))
            {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if s.trim().is_empty() => None,
                Some(Value::String(s)) => match chrono::DateTime::parse_from_rfc3339(s.trim()) {
                    Ok(dt) => {
                        let utc = dt.with_timezone(&chrono::Utc);
                        let max_future = chrono::Utc::now() + chrono::Duration::hours(24);
                        Some(if utc > max_future { max_future } else { utc })
                    }
                    Err(_) => {
                        return json_resp(
                            StatusCode::BAD_REQUEST,
                            json!({ "error": "observed_at must be a valid RFC3339 timestamp" }),
                        );
                    }
                },
                _ => {
                    return json_resp(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": "observed_at must be an RFC3339 string" }),
                    );
                }
            };

            let _ = Control::create_namespace(&st.pool, &ns, Some(pid), None).await;

            // Rule Quarantine + Ed25519 signature governance for `memory_type == "constraint"`:
            // - Non-write-admin agent tokens always land in `review_status = 'pending'` (quarantined)
            //   so agents cannot silently pin or replace owner guardrails.
            // - Write-admin tokens create active constraints; if `rule_sig` is supplied it must verify
            //   against active `trusted_pubkeys`, and `signed_only` namespaces require a valid signature.
            let mut gov = crate::store::ConstraintGovernance::default();
            if mtype == Some("constraint") {
                let is_write_admin = match Control::is_write_admin(&st.pool, pid).await {
                    Ok(v) => v,
                    Err(e) => return ctrl_err_resp(e),
                };
                if !is_write_admin {
                    gov.review_status = Some("pending".to_string());
                } else {
                    gov.review_status = Some("approved".to_string());
                    let supplied_sig = req
                        .get("rule_sig")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let supplied_by = req
                        .get("signed_by")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let signed_only = match Control::namespace_signed_only(&st.pool, &ns).await {
                        Ok(v) => v,
                        Err(e) => return ctrl_err_resp(e),
                    };
                    if supplied_sig.is_some() || signed_only {
                        let clean_input = text.replace('\0', "");
                        let (clean_preview, _) = crate::redact::redact(&clean_input);
                        let eff_subj = crate::store::effective_constraint_subject(
                            mtype,
                            csubj,
                            &clean_preview,
                        )
                        .unwrap_or_default();
                        let pubkeys = match Control::active_trusted_pubkeys_map(&st.pool).await {
                            Ok(m) => m,
                            Err(e) => return ctrl_err_resp(e),
                        };
                        let verified = crate::signing::verify_rule_against_keyset(
                            &pubkeys,
                            supplied_by,
                            supplied_sig,
                            &ns,
                            &eff_subj,
                            &clean_preview,
                        );
                        if !verified {
                            return json_resp(
                                StatusCode::FORBIDDEN,
                                json!({
                                    "error": if signed_only {
                                        "namespace has signed_only=true: a valid Ed25519 rule_sig from a trusted owner key is required (run `memnos key init` / `memnos review`)"
                                    } else {
                                        "supplied rule_sig failed verification against active trusted_pubkeys"
                                    }
                                }),
                            );
                        }
                        gov.rule_sig = supplied_sig.map(|s| s.to_string());
                        gov.signed_by = supplied_by.map(|s| s.to_string());
                    }
                }
            }

            match st
                .store
                .remember_ex_with_opts(
                    &ns,
                    text,
                    speaker,
                    session_id,
                    mtype,
                    csubj,
                    principal_name.as_deref(),
                    Some(pid),
                    turn_ts,
                    code_anchors,
                    do_extract,
                    async_mode,
                    gov,
                    source_ref,
                    extract_profile,
                )
                .await
            {
                Ok(v) => Ok((StatusCode::OK, v)),
                Err(e) => Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": e }))),
            }
        }
        "/recall" | "/recall/wide" | "/recall_v2" | "/memory/search" | "/memory/context" => {
            st.touch_activity();
            let query = req
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if query.is_empty() {
                return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "query required" }));
            }
            let type_filter: Option<String> = match req.get("type") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if s.trim().is_empty() => None,
                Some(Value::String(s)) => {
                    let t = s.trim();
                    if !ALLOWED_MEMORY_TYPES.contains(&t) {
                        return json_resp(
                            StatusCode::BAD_REQUEST,
                            json!({ "error": format!("unknown memory type {:?}", t) }),
                        );
                    }
                    Some(t.to_string())
                }
                _ => {
                    return json_resp(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": "type must be a string" }),
                    );
                }
            };
            let constraint_cap: Option<usize> = match req.get("constraint_cap") {
                None | Some(Value::Null) => None,
                Some(v) => match v.as_i64() {
                    Some(n) => Some(n.max(0) as usize),
                    None => {
                        return json_resp(
                            StatusCode::BAD_REQUEST,
                            json!({ "error": "constraint_cap must be an integer" }),
                        );
                    }
                },
            };
            let deadline: Option<Instant> = match req.get("deadline_ms") {
                None | Some(Value::Null) => None,
                Some(v) => match v.as_i64() {
                    Some(ms) if ms < 0 => Some(t0),
                    Some(0) => None,
                    Some(ms) => Some(t0 + Duration::from_millis(ms as u64)),
                    None => {
                        return json_resp(
                            StatusCode::BAD_REQUEST,
                            json!({ "error": "deadline_ms must be an integer" }),
                        );
                    }
                },
            };
            let limit: Option<usize> = match req.get("limit") {
                None | Some(Value::Null) => None,
                Some(v) => match v.as_i64() {
                    Some(n) => Some(n.max(0) as usize),
                    None => {
                        return json_resp(
                            StatusCode::BAD_REQUEST,
                            json!({ "error": "limit must be an integer" }),
                        );
                    }
                },
            };
            let k = req.get("k").and_then(|v| v.as_u64()).unwrap_or(40) as usize;
            let raw_quota = req.get("raw_quota").and_then(|v| v.as_u64()).unwrap_or(11) as usize;
            let fact_quota = req.get("fact_quota").and_then(|v| v.as_u64()).unwrap_or(8) as usize;
            let max_chars = req
                .get("max_chars")
                .and_then(|v| v.as_u64())
                .unwrap_or(9000) as usize;
            let pins_only = req
                .get("pins_only")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let max_said_chars = req
                .get("max_said_chars")
                .and_then(|v| v.as_u64())
                .map(|n| (n as usize).clamp(64, 8000));
            let compact = req
                .get("compact")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let deep_mode = req
                .get("mode")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().eq_ignore_ascii_case("deep"))
                .unwrap_or(false);
            let budget_auto = match req.get("budget").and_then(|v| v.as_str()) {
                Some(s) => s.trim().eq_ignore_ascii_case("auto"),
                None => deep_mode,
            };
            let expand = req
                .get("expand")
                .and_then(|v| v.as_bool())
                .unwrap_or(budget_auto);
            let include_profile = req
                .get("include_profile")
                .and_then(|v| v.as_bool())
                .unwrap_or(budget_auto);
            let exclude_keys: HashSet<String> = req
                .get("exclude_keys")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .take(500)
                        .collect()
                })
                .unwrap_or_default();
            let subject = req
                .get("subject")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let author_filter = req
                .get("author")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let repo_root = req
                .get("repo_root")
                .or_else(|| req.get("cwd"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);

            if scope_wide {
                let nss = match Control::readable_namespaces(&st.pool, pid, None, Some(200)).await {
                    Ok(v) => v,
                    Err(e) => return ctrl_err_resp(e),
                };
                if nss.is_empty() {
                    return json_resp(
                        StatusCode::OK,
                        json!({
                            "query": query,
                            "context": "",
                            "results": [],
                            "memories": [],
                            "namespaces_searched": [],
                            "count": 0
                        }),
                    );
                }
                let mut ordered = Vec::with_capacity(nss.len());
                if nss.contains(&ns) {
                    ordered.push(ns.clone());
                }
                for n in nss {
                    if !ordered.contains(&n) {
                        ordered.push(n);
                    }
                }
                let ov = Control::get_constraint_overrides(&st.pool, &ordered)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .collect::<HashSet<_>>();
                let opts = RecallOpts {
                    k: k.clamp(1, 100),
                    raw_quota,
                    fact_quota,
                    max_chars,
                    ancestors: vec![],
                    inherited_skipped: vec![],
                    grounded_in: vec![],
                    links_skipped: vec![],
                    overrides: ov,
                    subject,
                    type_filter,
                    author_filter,
                    constraint_cap,
                    limit,
                    deadline,
                    viewer: principal_name.clone(),
                    principal_id: Some(pid),
                    repo_root,
                    pins_only,
                    max_said_chars,
                    compact,
                    exclude_keys: exclude_keys.clone(),
                    budget_auto,
                    expand,
                    include_profile,
                    deep_mode,
                };
                match st.store.recall_wide(&ordered, query, &opts).await {
                    Ok(v) => Ok((StatusCode::OK, v)),
                    Err(e) => Err(json_resp(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": e }),
                    )),
                }
            } else {
                let mut grounded_in = Vec::new();
                let mut links_skipped = Vec::new();
                if let Ok(linked) = Control::linked_namespaces(&st.pool, &ns).await {
                    for lns in linked {
                        if Control::authorize(&st.pool, pid, &lns, false)
                            .await
                            .unwrap_or(false)
                        {
                            grounded_in.push(lns);
                        } else {
                            links_skipped.push(lns);
                        }
                    }
                }
                let mut inherited = Vec::new();
                let mut inherited_skipped = Vec::new();
                if constraint_cap != Some(0) {
                    if let Ok(ancs) = Control::effective_ancestors(&st.pool, &ns).await {
                        for ans in ancs {
                            if Control::authorize(&st.pool, pid, &ans, false)
                                .await
                                .unwrap_or(false)
                            {
                                inherited.push(ans);
                            } else {
                                inherited_skipped.push(ans);
                            }
                        }
                    }
                }
                let mut all_nss = vec![ns.clone()];
                all_nss.extend(grounded_in.iter().cloned());
                all_nss.extend(inherited.iter().cloned());
                let ov = Control::get_constraint_overrides(&st.pool, &all_nss)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .collect::<HashSet<_>>();
                let opts = RecallOpts {
                    k: k.clamp(1, 100),
                    raw_quota,
                    fact_quota,
                    max_chars,
                    ancestors: inherited,
                    inherited_skipped,
                    grounded_in,
                    links_skipped,
                    overrides: ov,
                    subject,
                    type_filter,
                    author_filter,
                    constraint_cap,
                    limit,
                    deadline,
                    viewer: principal_name.clone(),
                    principal_id: Some(pid),
                    repo_root,
                    pins_only,
                    max_said_chars,
                    compact,
                    exclude_keys,
                    budget_auto,
                    expand,
                    include_profile,
                    deep_mode,
                };
                let res = match path {
                    "/memory/search" => st.store.memory_search(&ns, query, &opts).await,
                    "/memory/context" => st.store.memory_context(&ns, query, &opts).await,
                    _ => st.store.recall(&ns, query, &opts).await,
                };
                match res {
                    Ok(mut v) => {
                        let inc_peers = req
                            .get("include_peers")
                            .and_then(|x| x.as_bool())
                            .unwrap_or(false);
                        let poll_inb = req
                            .get("poll_inbox")
                            .and_then(|x| x.as_bool())
                            .unwrap_or(false);
                        let sess_n = req
                            .get("session_name")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .trim();
                        if inc_peers || poll_inb || !sess_n.is_empty() {
                            if let Ok(pd) = Control::discover(&st.pool, &ns).await {
                                v["peer_directory"] = pd;
                            }
                        }
                        if poll_inb && !sess_n.is_empty() {
                            if let Ok(pr) =
                                Control::channel_poll(&st.pool, &ns, sess_n, pid, None, false, 50)
                                    .await
                            {
                                v["inbox"] = pr
                                    .get("messages")
                                    .cloned()
                                    .unwrap_or_else(|| json!([]));
                            }
                        }
                        Ok((StatusCode::OK, v))
                    }
                    Err(e) => Err(json_resp(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": e }),
                    )),
                }
            }
        }
        "/recall/explain" => {
            let limit = req
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(5)
                .clamp(1, 50) as usize;
            let entries = st.store.recall_explain(limit);
            Ok((
                StatusCode::OK,
                json!({ "entries": entries, "count": entries.len() }),
            ))
        }
        "/memory/delete" => {
            let id = req
                .get("id")
                .or_else(|| req.get("semantic_id"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            if id <= 0 {
                return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "id required" }));
            }
            // Fail-closed capability + content-hash-bound retire signature guard across all 3 stores
            let matched_constraints = match st.store.inspect_constraint_for_delete(&ns, id).await {
                Ok(rows) => rows,
                Err(e) => {
                    return json_resp(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": format!("constraint delete guard failed (fail-closed): {}", e) }),
                    );
                }
            };
            if !matched_constraints.is_empty() {
                let is_write_admin = match Control::is_write_admin(&st.pool, pid).await {
                    Ok(v) => v,
                    Err(e) => return ctrl_err_resp(e),
                };
                if !is_write_admin {
                    return json_resp(
                        StatusCode::FORBIDDEN,
                        json!({
                            "error": "only a write-admin principal can retire or delete constraints"
                        }),
                    );
                }
                let retire_sig = req
                    .get("retire_sig")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let any_signed = matched_constraints.iter().any(|c| {
                    c.get("rule_sig")
                        .and_then(|v| v.as_str())
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false)
                });
                if any_signed {
                    let pubkeys = match Control::active_trusted_pubkeys_map(&st.pool).await {
                        Ok(m) => m,
                        Err(e) => return ctrl_err_resp(e),
                    };
                    let id_str = id.to_string();
                    for cons in &matched_constraints {
                        let has_sig = cons
                            .get("rule_sig")
                            .and_then(|v| v.as_str())
                            .map(|s| !s.trim().is_empty())
                            .unwrap_or(false);
                        if !has_sig {
                            continue;
                        }
                        let exact_text = cons
                            .get("content")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let ok_retire = !retire_sig.is_empty()
                            && pubkeys.values().any(|pk| {
                                crate::signing::verify_retire_signature(
                                    pk,
                                    &ns,
                                    &id_str,
                                    exact_text,
                                    retire_sig,
                                )
                            });
                        if !ok_retire {
                            return json_resp(
                                StatusCode::FORBIDDEN,
                                json!({
                                    "error": "retiring a signed constraint requires a valid content-hash-bound retire_sig"
                                }),
                            );
                        }
                    }
                }
            }
            match st.store.memory_delete(&ns, id).await {
                Ok(v) => {
                    if v.get("deleted").and_then(|x| x.as_bool()).unwrap_or(false) {
                        Ok((
                            StatusCode::OK,
                            json!({
                                "ok": true,
                                "deleted": 1,
                                "id": id,
                                "statement": v.get("statement").cloned().unwrap_or(Value::Null),
                            }),
                        ))
                    } else {
                        Ok((
                            StatusCode::NOT_FOUND,
                            json!({ "error": "memory not found" }),
                        ))
                    }
                }
                Err(e) => Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": e }))),
            }
        }
        "/memory/by_type" => {
            let mtype = req
                .get("type")
                .or_else(|| req.get("memory_type"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if mtype.is_empty() || !ALLOWED_MEMORY_TYPES.contains(&mtype) {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": format!("unknown memory type {:?}", mtype) }),
                );
            }
            let limit = req.get("limit").and_then(|v| v.as_i64()).unwrap_or(50);
            let desc = req
                .get("order")
                .and_then(|v| v.as_str())
                .map(|s| s.eq_ignore_ascii_case("desc"))
                .unwrap_or(false);
            let sid = req
                .get("session_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match st.store.list_by_type_opts(&ns, mtype, limit, desc, sid).await {
                Ok(v) => Ok((StatusCode::OK, v)),
                Err(e) => Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": e }))),
            }
        }
        "/memory/handoff" => {
            let sid = req
                .get("session_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("default");
            let text = req
                .get("text")
                .or_else(|| req.get("content"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "text required" }),
                );
            }
            let _ = Control::create_namespace(&st.pool, &ns, Some(pid), None).await;
            match st
                .store
                .upsert_handoff(&ns, sid, text, principal_name.as_deref())
                .await
            {
                Ok(v) => Ok((StatusCode::OK, v)),
                Err(e) => Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": e }))),
            }
        }
        "/memory/handoff/latest" => {
            let sid = req
                .get("session_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match st
                .store
                .latest_handoff(&ns, sid, principal_name.as_deref())
                .await
            {
                Ok(Some(row)) => Ok((StatusCode::OK, json!({ "ok": true, "handoff": row }))),
                Ok(None) => Ok((StatusCode::OK, json!({ "ok": true, "handoff": Value::Null }))),
                Err(e) => Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": e }))),
            }
        }
        "/reconcile" => {
            let statement = req
                .get("statement")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if statement.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "statement required" }),
                );
            }
            let subj = req
                .get("subject")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let pred = req
                .get("predicate")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            match st.store.reconcile_claim(&ns, statement, subj, pred).await {
                Ok(v) => Ok((StatusCode::OK, v)),
                Err(e) => Err(json_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": e }),
                )),
            }
        }
        "/contradictions" => match st.store.check_contradictions(&ns).await {
            Ok(v) => Ok((StatusCode::OK, v)),
            Err(e) => Err(json_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": e }),
            )),
        },
        "/knowledge/health" => match st.store.knowledge_health(&ns).await {
            Ok(v) => Ok((StatusCode::OK, v)),
            Err(e) => Err(json_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": e }),
            )),
        },
        "/feedback" => {
            let query = req.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let helpful = req.get("helpful").and_then(|v| v.as_bool()).unwrap_or(true);
            let note = req.get("note").and_then(|v| v.as_str());
            let _ = Control::record_feedback(&st.pool, Some(pid), &ns, query, helpful, note).await;
            Ok((StatusCode::OK, json!({ "ok": true })))
        }
        "/entity" => {
            let name = req.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
            let depth = req.get("depth").and_then(|v| v.as_i64()).unwrap_or(1) as i32;
            let limit = req.get("limit").and_then(|v| v.as_i64()).unwrap_or(50);
            match st.store.get_entity(&ns, name, depth, limit).await {
                Ok(Some(v)) => Ok((StatusCode::OK, v)),
                Ok(None) => Ok((StatusCode::NOT_FOUND, json!({ "error": "entity not found" }))),
                Err(e) => Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": e }))),
            }
        }
        "/entity/dossier" => {
            let name = req
                .get("entity")
                .or_else(|| req.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            match st.store.get_entity_dossier(&ns, name).await {
                Ok(Some(v)) => Ok((StatusCode::OK, v)),
                Ok(None) => Ok((StatusCode::NOT_FOUND, json!({ "error": "dossier not found" }))),
                Err(e) => Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": e }))),
            }
        }
        "/related" => {
            let name = req.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
            let limit = req.get("limit").and_then(|v| v.as_i64()).unwrap_or(30);
            match st.store.get_related(&ns, name, limit).await {
                Ok(v) => Ok((StatusCode::OK, v)),
                Err(e) => Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": e }))),
            }
        }
        "/graph" => {
            let entities: Vec<String> = req
                .get("entities")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .or_else(|| {
                    req.get("entity")
                        .and_then(|v| v.as_str())
                        .map(|s| vec![s.to_string()])
                })
                .unwrap_or_default();
            let hops = req.get("hops").and_then(|v| v.as_i64()).unwrap_or(2) as i32;
            let limit = req.get("limit").and_then(|v| v.as_i64()).unwrap_or(50);
            match st.store.graph_query(&ns, &entities, hops, limit).await {
                Ok(v) => Ok((StatusCode::OK, v)),
                Err(e) => Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": e }))),
            }
        }
        "/community" => {
            let name = req.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
            let max_nodes = req.get("max_nodes").and_then(|v| v.as_u64()).unwrap_or(25) as usize;
            match st.store.community_search(&ns, name, max_nodes).await {
                Ok(Some(v)) => Ok((StatusCode::OK, v)),
                Ok(None) => Ok((
                    StatusCode::NOT_FOUND,
                    json!({ "error": "community not found" }),
                )),
                Err(e) => Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": e }))),
            }
        }
        "/provenance" => {
            let id = req
                .get("fact_id")
                .or_else(|| req.get("id"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            match st.store.get_provenance(&ns, id).await {
                Ok(Some(v)) => Ok((StatusCode::OK, v)),
                Ok(None) => Ok((StatusCode::NOT_FOUND, json!({ "error": "fact not found" }))),
                Err(e) => Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": e }))),
            }
        }
        "/ingest/file" => {
            let filename = req
                .get("filename")
                .or_else(|| req.get("path"))
                .or_else(|| req.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("document")
                .trim();
            let text_opt: Option<String> = req
                .get("text")
                .or_else(|| req.get("content"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| {
                    use base64::Engine;
                    let b64 = req.get("content_b64")?.as_str()?;
                    let bytes = base64::engine::general_purpose::STANDARD.decode(b64.trim()).ok()?;
                    Some(String::from_utf8_lossy(&bytes).to_string())
                });
            let Some(text) = text_opt.filter(|t| !t.trim().is_empty()) else {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "text or content_b64 required" }),
                );
            };
            let chunk_size = req
                .get("chunk_size")
                .and_then(|v| v.as_u64())
                .unwrap_or(1500) as usize;
            let do_extract = req.get("extract").and_then(|v| v.as_bool()).unwrap_or(false);
            let _ = Control::create_namespace(&st.pool, &ns, Some(pid), None).await;
            match st
                .store
                .ingest_file_opts(
                    &ns,
                    filename,
                    &text,
                    chunk_size,
                    do_extract,
                    principal_name.as_deref(),
                )
                .await
            {
                Ok(v) => Ok((StatusCode::OK, v)),
                Err(e) => Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": e }))),
            }
        }
        "/episode/segment" => {
            let gap = req
                .get("gap_minutes")
                .and_then(|v| v.as_i64())
                .unwrap_or(30);
            let max_ep = req
                .get("max_episodes")
                .and_then(|v| v.as_u64())
                .unwrap_or(50)
                .clamp(1, 200) as usize;
            let summarize = req
                .get("summarize")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            match st.store.segment_episodes_opts(&ns, gap, max_ep, summarize).await {
                Ok(v) => Ok((StatusCode::OK, v)),
                Err(e) => Err(json_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": e }),
                )),
            }
        }
        "/episode/recall" => {
            let q = req.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let k = req.get("k").and_then(|v| v.as_i64()).unwrap_or(5);
            match st.store.recall_episodes(&ns, q, k).await {
                Ok(v) => Ok((StatusCode::OK, v)),
                Err(e) => Err(json_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": e }),
                )),
            }
        }
        "/episode" => {
            let id = req
                .get("episode_id")
                .or_else(|| req.get("id"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            match st.store.get_episode(&ns, id).await {
                Ok(Some(v)) => Ok((StatusCode::OK, v)),
                Ok(None) => Ok((
                    StatusCode::NOT_FOUND,
                    json!({ "error": "episode not found" }),
                )),
                Err(e) => Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": e }))),
            }
        }
        "/episode/decay" => {
            let hl = req
                .get("half_life_days")
                .and_then(|v| v.as_f64())
                .unwrap_or(30.0);
            match st.store.decay_episodes(&ns, hl).await {
                Ok(v) => Ok((StatusCode::OK, v)),
                Err(e) => Err(json_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": e }),
                )),
            }
        }
        "/consolidate" => {
            let _ = Control::channel_cleanup(&st.pool, &ns, 7, 30, false).await;
            match st.store.consolidate(&ns).await {
                Ok(v) => Ok((StatusCode::OK, v)),
                Err(e) => Err(json_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": e }),
                )),
            }
        }
        "/namespace/copy" => {
            let src = req
                .get("src")
                .or_else(|| req.get("source"))
                .or_else(|| req.get("from_namespace"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if src.is_empty() || src == ns {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "src and dst must be two different non-empty namespaces" }),
                );
            }
            let mode = req.get("mode").and_then(|v| v.as_str()).unwrap_or("copy");
            if !Control::authorize(&st.pool, pid, src, mode == "move")
                .await
                .unwrap_or(false)
            {
                return json_resp(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "forbidden for source namespace" }),
                );
            }
            if mode == "move" {
                if let Err(e) =
                    crate::backup::take_verified_db_backup_dsn(&st.pg_dsn, "pre-move", None, 1)
                        .await
                {
                    return json_resp(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e }));
                }
            }
            let like_f = req.get("like").and_then(|v| v.as_str());
            let _ = Control::create_namespace(&st.pool, &ns, Some(pid), None).await;
            match st
                .store
                .namespace_copy(src, &ns, mode, like_f, Some(pid))
                .await
            {
                Ok(v) => Ok((StatusCode::OK, v)),
                Err(e) => Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": e }))),
            }
        }
        "/subscribe" => {
            let wh = req
                .get("webhook")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            Control::subscribe(&st.pool, pid, &ns, wh)
                .await
                .map(|v| (StatusCode::OK, v))
                .map_err(ctrl_err_resp)
        }
        "/feed" => {
            let sid = req
                .get("subscription_id")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let limit = req.get("limit").and_then(|v| v.as_i64()).unwrap_or(50);
            match Control::feed(&st.pool, pid, sid, &ns, limit).await {
                Ok(Some(v)) => Ok((StatusCode::OK, v)),
                Ok(None) => Ok((
                    StatusCode::NOT_FOUND,
                    json!({ "error": "subscription not found" }),
                )),
                Err(e) => Err(ctrl_err_resp(e)),
            }
        }
        "/unsubscribe" => {
            let sid = req
                .get("subscription_id")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            Control::unsubscribe(&st.pool, pid, sid)
                .await
                .map(|ok| (StatusCode::OK, json!({ "unsubscribed": ok, "ok": ok })))
                .map_err(ctrl_err_resp)
        }
        "/corpus/ingest" => {
            let source = req
                .get("source")
                .or_else(|| req.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let text = req
                .get("text")
                .or_else(|| req.get("content"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let since = req.get("since").and_then(|v| v.as_str());
            let until = req.get("until").and_then(|v| v.as_str());
            let kind = req.get("kind").and_then(|v| v.as_str());
            let git_sha = req.get("git_sha").and_then(|v| v.as_str());
            match st
                .store
                .corpus_ingest(&ns, source, text, principal_name.as_deref(), since, until)
                .await
            {
                Ok(v) => {
                    let cnt = v
                        .get("ids")
                        .and_then(|a| a.as_array())
                        .map(|a| a.len() as i32)
                        .unwrap_or(0);
                    let _ = Control::corpus_record(&st.pool, &ns, source, kind, git_sha, cnt).await;
                    Ok((StatusCode::OK, v))
                }
                Err(e) => Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": e }))),
            }
        }
        "/corpus/check" => {
            let snippet = req.get("snippet").and_then(|v| v.as_str()).unwrap_or("");
            let k = req.get("k").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
            let ver = req.get("version").and_then(|v| v.as_str());
            let mut nss = vec![ns.clone()];
            if let Ok(anc) = Control::effective_ancestors(&st.pool, &ns).await {
                nss.extend(anc);
            }
            match st.store.corpus_check(&nss, snippet, k, ver).await {
                Ok(rows) => Ok((
                    StatusCode::OK,
                    json!({ "constraints": rows, "count": rows.len() }),
                )),
                Err(e) => Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": e }))),
            }
        }
        "/corpus/check_diff" => {
            let diff = req.get("diff").and_then(|v| v.as_str()).unwrap_or("");
            if diff.trim().is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "diff required" }),
                );
            }
            let name = req.get("name").and_then(|v| v.as_str());
            let k = req.get("k").and_then(|v| v.as_u64()).unwrap_or(15) as usize;
            let ver = req.get("version").and_then(|v| v.as_str());
            let mut nss = vec![ns.clone()];
            if let Ok(anc) = Control::effective_ancestors(&st.pool, &ns).await {
                nss.extend(anc);
            }
            match st.store.corpus_check_diff(&nss, diff, name, k, ver).await {
                Ok(v) => Ok((StatusCode::OK, v)),
                Err(e) => Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": e }))),
            }
        }
        "/corpus/deviation" => {
            let cid = req
                .get("constraint_id")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let rationale = req
                .get("rationale")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if cid <= 0 || rationale.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "constraint_id and rationale required" }),
                );
            }
            let until = req
                .get("until")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(u) = until {
                if let Err(e) = crate::store::parse_semver_key(u) {
                    return json_resp(StatusCode::BAD_REQUEST, json!({ "error": e }));
                }
            }
            match st.store.constraint_exists(&ns, cid).await {
                Ok(true) => {}
                Ok(false) => {
                    return json_resp(
                        StatusCode::NOT_FOUND,
                        json!({ "error": "constraint not found" }),
                    );
                }
                Err(e) => {
                    return json_resp(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": e }),
                    );
                }
            }
            let approved_by = req
                .get("approved_by")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(principal_name.as_deref())
                .unwrap_or("unknown");
            Control::corpus_deviation_record(
                &st.pool,
                &ns,
                cid,
                rationale,
                approved_by,
                until,
                Some(pid),
            )
            .await
            .map(|v| (StatusCode::OK, v))
            .map_err(ctrl_err_resp)
        }
        "/corpus/list" => Control::corpus_list(&st.pool, &ns)
            .await
            .map(|rows| (StatusCode::OK, json!({ "sources": rows })))
            .map_err(ctrl_err_resp),
        "/lease/acquire" => {
            let key = req.get("key").and_then(|v| v.as_str()).unwrap_or("").trim();
            let holder = req
                .get("holder_id")
                .or_else(|| req.get("holder"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if key.is_empty() || holder.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "key and holder_id required" }),
                );
            }
            let ttl = req
                .get("ttl_seconds")
                .and_then(|v| v.as_f64())
                .unwrap_or(1200.0);
            Control::lease_acquire(&st.pool, &ns, key, holder, Some(pid), ttl)
                .await
                .map(|v| (StatusCode::OK, v))
                .map_err(ctrl_err_resp)
        }
        "/lease/heartbeat" => {
            let key = req.get("key").and_then(|v| v.as_str()).unwrap_or("").trim();
            let holder = req
                .get("holder_id")
                .or_else(|| req.get("holder"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if key.is_empty() || holder.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "key and holder_id required" }),
                );
            }
            let ttl = req
                .get("ttl_seconds")
                .and_then(|v| v.as_f64())
                .unwrap_or(1200.0);
            Control::lease_heartbeat(&st.pool, &ns, key, holder, ttl)
                .await
                .map(|v| (StatusCode::OK, v))
                .map_err(ctrl_err_resp)
        }
        "/lease/release" => {
            let key = req.get("key").and_then(|v| v.as_str()).unwrap_or("").trim();
            let holder = req
                .get("holder_id")
                .or_else(|| req.get("holder"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if key.is_empty() || holder.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "key and holder_id required" }),
                );
            }
            Control::lease_release(&st.pool, &ns, key, holder)
                .await
                .map(|v| (StatusCode::OK, v))
                .map_err(ctrl_err_resp)
        }
        "/lease/who_holds" => {
            let key = req.get("key").and_then(|v| v.as_str()).unwrap_or("").trim();
            if key.is_empty() {
                return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "key required" }));
            }
            Control::lease_who_holds(&st.pool, &ns, key)
                .await
                .map(|v| (StatusCode::OK, v))
                .map_err(ctrl_err_resp)
        }
        "/lease/list" => Control::lease_list(&st.pool, &ns)
            .await
            .map(|leases| (StatusCode::OK, json!({ "leases": leases })))
            .map_err(ctrl_err_resp),
        "/session/register" => {
            let name = req.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let meta = req.get("metadata").cloned().unwrap_or_else(|| json!({}));
            let auto_named = req
                .get("auto_named")
                .and_then(|v| v.as_bool())
                .or_else(|| meta.get("auto_named").and_then(|v| v.as_bool()))
                .unwrap_or(false);
            let channels: Vec<String> = req
                .get("channels")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let webhook = match req.get("webhook") {
                None | Some(Value::Null) => Webhook::Unset,
                Some(Value::String(s)) => Webhook::Set(s.clone()),
                _ => Webhook::Unset,
            };
            let opts = SessionOpts {
                harness: req
                    .get("harness")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                model: req
                    .get("model")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                role: req
                    .get("role")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                host: req
                    .get("host")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                cwd: req
                    .get("cwd")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                status: req
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("active")
                    .to_string(),
                current_task: req
                    .get("current_task")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                metadata: meta,
                channels,
                channel_ads: req.get("channel_ads").cloned().unwrap_or_else(|| json!({})),
                ttl_seconds: req
                    .get("ttl_seconds")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(1800),
                webhook,
                machine_id: req
                    .get("machine_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                pid: req.get("pid").and_then(|v| v.as_i64()),
                tty: req
                    .get("tty")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                run_state: req
                    .get("run_state")
                    .and_then(|v| v.as_str())
                    .unwrap_or("idle")
                    .to_string(),
                auto_named,
            };
            Control::session_register(&st.pool, &ns, name, pid, &opts)
                .await
                .map(|v| (StatusCode::OK, v))
                .map_err(ctrl_err_resp)
        }
        "/session/quota" => {
            let sess = req
                .get("session_name")
                .or_else(|| req.get("name"))
                .or_else(|| req.get("session"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let paused = req.get("paused").and_then(|v| v.as_bool()).unwrap_or(true);
            let mins = req
                .get("cooldown_minutes")
                .and_then(|v| v.as_i64())
                .unwrap_or(60);
            let reason = req.get("reason").and_then(|v| v.as_str()).unwrap_or("");
            Control::workspace_set_session_quota(&st.pool, pid, &ns, sess, paused, mins, reason)
                .await
                .map(|v| (StatusCode::OK, v))
                .map_err(ctrl_err_resp)
        }
        "/session/rename" => {
            let old_s = req.get("old_name").and_then(|v| v.as_str()).unwrap_or("");
            let new_s = req.get("new_name").and_then(|v| v.as_str()).unwrap_or("");
            match Control::workspace_rename_session(&st.pool, pid, &ns, old_s, new_s).await {
                Ok(v) => {
                    sync_local_session_rename(&v);
                    Ok((StatusCode::OK, v))
                }
                Err(e) => Err(ctrl_err_resp(e)),
            }
        }
        "/session/heartbeat" => {
            let name = req.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let opts = HeartbeatOpts {
                status: req
                    .get("status")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                current_task: req
                    .get("current_task")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                metadata: req.get("metadata").cloned(),
                ttl_seconds: req.get("ttl_seconds").and_then(|v| v.as_i64()),
                publish_status: req
                    .get("publish_status")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
                machine_id: req
                    .get("machine_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                pid: req.get("pid").and_then(|v| v.as_i64()),
                tty: req
                    .get("tty")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                run_state: req
                    .get("run_state")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
            };
            match Control::session_heartbeat(&st.pool, &ns, name, pid, &opts).await {
                Ok(Some(v)) => Ok((StatusCode::OK, v)),
                Ok(None) => Ok((
                    StatusCode::NOT_FOUND,
                    json!({ "error": format!("session {:?} not registered", name) }),
                )),
                Err(e) => Err(ctrl_err_resp(e)),
            }
        }
        "/session/unregister" => {
            let name = req.get("name").and_then(|v| v.as_str()).unwrap_or("");
            Control::session_unregister(&st.pool, &ns, name, pid)
                .await
                .map(|v| (StatusCode::OK, v))
                .map_err(ctrl_err_resp)
        }
        "/session/list" => {
            let inc_exp = req
                .get("include_expired")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let role = req
                .get("role")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let harness = req
                .get("harness")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            Control::session_list(&st.pool, &ns, inc_exp, role, harness)
                .await
                .map(|sessions| {
                    let cnt = sessions.len();
                    (
                        StatusCode::OK,
                        json!({ "sessions": sessions, "count": cnt }),
                    )
                })
                .map_err(ctrl_err_resp)
        }
        "/channel/publish" => {
            let ch = req.get("channel").and_then(|v| v.as_str()).unwrap_or("");
            let sender = req
                .get("sender_session")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let content = req.get("content").and_then(|v| v.as_str()).unwrap_or("");
            let remember_flag = req
                .get("remember")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let opts = PublishOpts {
                intent: req
                    .get("intent")
                    .and_then(|v| v.as_str())
                    .unwrap_or("message")
                    .to_string(),
                metadata: req.get("metadata").cloned().unwrap_or_else(|| json!({})),
                description: req
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                what_you_get: req
                    .get("what_you_get")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                claimable: req
                    .get("claimable")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                reply_to: req
                    .get("reply_to")
                    .and_then(|v| v.as_i64())
                    .filter(|&x| x > 0),
            };
            match Control::channel_publish(&st.pool, &ns, ch, sender, pid, content, &opts).await {
                Ok(mut v) => {
                    let ref_id = v.get("id").and_then(|x| x.as_i64()).unwrap_or(0);
                    emit_and_broadcast_channel_wakes(&st, &ns, ch, ref_id, sender, &opts.intent, content, &opts.metadata).await;
                    if remember_flag && !content.trim().is_empty() {
                        let mem_text = format!(
                            "[{} -> {} ({})] {}",
                            if sender.is_empty() { "session" } else { sender },
                            ch,
                            opts.intent,
                            content
                        );
                        let upper = content.trim_start().to_ascii_uppercase();
                        let inferred_type = if upper.starts_with("DECISION:") {
                            "decision"
                        } else if upper.starts_with("CONSTRAINT:") {
                            "constraint"
                        } else if upper.starts_with("INCIDENT:") {
                            "incident"
                        } else {
                            "handoff"
                        };
                        let mut pub_gov = crate::store::ConstraintGovernance::default();
                        if inferred_type == "constraint" {
                            // Channel messages never carry an owner Ed25519 signature: quarantine
                            // whenever the caller is not write-admin OR the namespace is signed_only.
                            let is_wa = Control::is_write_admin(&st.pool, pid).await.unwrap_or(false);
                            let so = Control::namespace_signed_only(&st.pool, &ns).await.unwrap_or(true);
                            if !is_wa || so {
                                pub_gov.review_status = Some("pending".to_string());
                            } else {
                                pub_gov.review_status = Some("approved".to_string());
                            }
                        }
                        let _ = st
                            .store
                            .remember_ex_with_governance(
                                &ns,
                                &mem_text,
                                Some("user"),
                                None,
                                Some(inferred_type),
                                None,
                                principal_name.as_deref(),
                                Some(pid),
                                None,
                                None,
                                true,
                                false,
                                pub_gov,
                            )
                            .await;
                        v["remembered"] = json!(true);
                    }
                    Ok((StatusCode::OK, v))
                }
                Err(e) => Err(ctrl_err_resp(e)),
            }
        }
        "/channel/registry" => {
            let topic = req.get("topic").and_then(|v| v.as_str()).unwrap_or("");
            let sn = req
                .get("session_name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let task = req
                .get("task")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty());
            let from_beg = req
                .get("from_beginning")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mut base = SessionOpts::default();
            if let Some(d) = req.get("description").and_then(|v| v.as_str()) {
                base.metadata["description"] = json!(d);
            }
            Control::channel_registry(&st.pool, &ns, topic, sn, pid, task, from_beg, &base)
                .await
                .map(|v| (StatusCode::OK, v))
                .map_err(ctrl_err_resp)
        }
        "/channel/ack" => {
            let sn = req
                .get("session_name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let mid = req
                .get("message_id")
                .or_else(|| req.get("id"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let status = req
                .get("action")
                .or_else(|| req.get("status"))
                .and_then(|v| v.as_str())
                .unwrap_or("done");
            let note = req
                .get("resolution")
                .or_else(|| req.get("note"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            Control::channel_ack(&st.pool, &ns, sn, pid, mid, status, note)
                .await
                .map(|v| (StatusCode::OK, v))
                .map_err(ctrl_err_resp)
        }
        "/channel/subscribe" => {
            let sn = req
                .get("session_name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let channels: Vec<String> = req
                .get("channels")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let from_beg = req
                .get("from_beginning")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let desc = req.get("description").and_then(|v| v.as_str()).unwrap_or("");
            let wyg = req
                .get("what_you_get")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            Control::channel_subscribe(&st.pool, &ns, sn, pid, &channels, from_beg, desc, wyg)
                .await
                .map(|v| (StatusCode::OK, v))
                .map_err(ctrl_err_resp)
        }
        "/channel/unsubscribe" => {
            let sn = req
                .get("session_name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let channels: Vec<String> = req
                .get("channels")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            Control::channel_unsubscribe(&st.pool, &ns, sn, pid, &channels)
                .await
                .map(|v| (StatusCode::OK, v))
                .map_err(ctrl_err_resp)
        }
        "/channel/advertise" => {
            let ch = req.get("channel").and_then(|v| v.as_str()).unwrap_or("");
            let owner = req
                .get("owner_session")
                .or_else(|| req.get("session_name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let desc = req.get("description").and_then(|v| v.as_str()).unwrap_or("");
            let wyg = req
                .get("what_you_get")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let intents: Option<Vec<String>> = req
                .get("intents")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                });
            let ad = Advert {
                owner_session: owner,
                description: desc,
                what_you_get: wyg,
                intents: intents.as_deref(),
                metadata: req.get("metadata"),
            };
            Control::channel_advertise(&st.pool, &ns, ch, pid, ad)
                .await
                .map(|v| (StatusCode::OK, v))
                .map_err(ctrl_err_resp)
        }
        "/channel/poll" => {
            let mut sn = req
                .get("session_name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let host = req.get("host").and_then(|v| v.as_str()).unwrap_or("").trim();
            let cwd = req.get("cwd").and_then(|v| v.as_str()).unwrap_or("").trim();
            if sn.is_empty() && !host.is_empty() && !cwd.is_empty() {
                if let Ok(Some(resolved)) =
                    Control::resolve_session_for_cwd(&st.pool, &ns, host, cwd).await
                {
                    sn = resolved;
                }
            }
            if sn.is_empty() {
                if !host.is_empty() && !cwd.is_empty() {
                    Ok((
                        StatusCode::OK,
                        json!({ "session_name": "", "messages": [], "count": 0 }),
                    ))
                } else {
                    Err(json_resp(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": "session_name required" }),
                    ))
                }
            } else {
                let ch = req
                    .get("channel")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty());
                let peek = req.get("peek").and_then(|v| v.as_bool()).unwrap_or(false);
                let limit = req.get("limit").and_then(|v| v.as_i64()).unwrap_or(50);
                if let Some(upto) = req.get("advance_to").and_then(|v| v.as_i64()) {
                    if let Err(e) = Control::channel_advance(&st.pool, &ns, &sn, pid, upto).await {
                        return ctrl_err_resp(e);
                    }
                }
                Control::channel_poll(&st.pool, &ns, &sn, pid, ch, peek, limit)
                    .await
                    .map(|v| (StatusCode::OK, v))
                    .map_err(ctrl_err_resp)
            }
        }
        "/channel/wait" => {
            let sn = req
                .get("session_name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if sn.is_empty() {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "session_name required" }),
                );
            }
            let ch = req
                .get("channel")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let timeout_secs = req
                .get("timeout_seconds")
                .or_else(|| req.get("timeout"))
                .and_then(|v| v.as_u64())
                .unwrap_or(60)
                .clamp(1, 600);
            let deadline = Instant::now() + Duration::from_secs(timeout_secs);

            loop {
                // Arm & register notification waiter BEFORE polling so a notification arriving mid-poll is never missed!
                let notified = st.channel_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                match Control::channel_poll(&st.pool, &ns, sn, pid, ch, false, 50).await {
                    Ok(mut v) => {
                        let cnt = v.get("count").and_then(|x| x.as_u64()).unwrap_or(0);
                        let inb = v
                            .get("inbox_items")
                            .and_then(|x| x.as_array())
                            .map(|a| a.len())
                            .unwrap_or(0);
                        if cnt > 0 || inb > 0 {
                            v["timed_out"] = json!(false);
                            break Ok((StatusCode::OK, v));
                        }
                        if Instant::now() >= deadline {
                            v["timed_out"] = json!(true);
                            break Ok((StatusCode::OK, v));
                        }
                    }
                    Err(e) => break Err(ctrl_err_resp(e)),
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                let wait_dur = rem.min(Duration::from_secs(5));
                let _ = tokio::time::timeout(wait_dur, notified).await;
            }
        }
        "/channel/cleanup" => {
            let idle = req
                .get("idle_days")
                .and_then(|v| v.as_i64())
                .unwrap_or(7);
            let ret = req
                .get("message_retention_days")
                .or_else(|| req.get("retention_days"))
                .and_then(|v| v.as_i64())
                .unwrap_or(30);
            let dry_run = req
                .get("dry_run")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            Control::channel_cleanup(&st.pool, &ns, idle, ret, dry_run)
                .await
                .map(|v| (StatusCode::OK, v))
                .map_err(ctrl_err_resp)
        }
        "/channel/list" => Control::discover(&st.pool, &ns)
            .await
            .map(|v| (StatusCode::OK, v))
            .map_err(ctrl_err_resp),
        "/inbox/send" => {
            let to_s = req
                .get("to_session")
                .or_else(|| req.get("to"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let from_s = req
                .get("from_session")
                .or_else(|| req.get("sender_session"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let content = req.get("content").and_then(|v| v.as_str()).unwrap_or("");
            let opts = SendOpts {
                subject: req
                    .get("subject")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                intent: req
                    .get("intent")
                    .and_then(|v| v.as_str())
                    .unwrap_or("task")
                    .to_string(),
                priority: req
                    .get("priority")
                    .and_then(|v| v.as_str())
                    .unwrap_or("normal")
                    .to_string(),
                thread_key: req
                    .get("thread_key")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                replaces_id: req
                    .get("replaces_id")
                    .and_then(|v| v.as_i64())
                    .filter(|&x| x > 0),
                replace_pending: req
                    .get("replace_pending")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                in_reply_to: req
                    .get("in_reply_to")
                    .and_then(|v| v.as_i64())
                    .filter(|&x| x > 0),
                metadata: req.get("metadata").cloned().unwrap_or_else(|| json!({})),
            };
            match Control::inbox_send(&st.pool, &ns, to_s, from_s, pid, content, &opts).await {
                Ok(v) => {
                    let ref_id = v.get("id").and_then(|x| x.as_i64()).unwrap_or(0);
                    emit_and_broadcast_inbox_wakes(&st, &ns, to_s, ref_id, from_s, &opts.intent, content, &opts.thread_key, &opts.metadata).await;
                    Ok((StatusCode::OK, v))
                }
                Err(e) => Err(ctrl_err_resp(e)),
            }
        }
        "/inbox/recall" | "/inbox/retract" => {
            let mid = req
                .get("message_id")
                .or_else(|| req.get("id"))
                .and_then(|v| v.as_i64())
                .filter(|&x| x > 0);
            let cmid = req
                .get("channel_message_id")
                .and_then(|v| v.as_i64())
                .filter(|&x| x > 0);
            let tkey = req
                .get("thread_key")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let from_s = req
                .get("from_session")
                .or_else(|| req.get("sender_session"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let reason = req.get("reason").and_then(|v| v.as_str()).unwrap_or("");
            Control::inbox_recall(&st.pool, &ns, pid, mid, cmid, tkey, from_s, reason)
                .await
                .map(|v| (StatusCode::OK, v))
                .map_err(ctrl_err_resp)
        }
        "/inbox/list" => {
            let mut to_s = req
                .get("to_session")
                .or_else(|| req.get("session_name"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if to_s.is_empty() {
                let host = req.get("host").and_then(|v| v.as_str()).unwrap_or("");
                let cwd = req.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
                if !host.is_empty() && !cwd.is_empty() {
                    if let Ok(Some(resolved)) =
                        Control::resolve_session_for_cwd(&st.pool, &ns, host, cwd).await
                    {
                        to_s = resolved;
                    }
                }
            }
            let status = req
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("active");
            let prio = req
                .get("priority")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let inc_rec = req
                .get("include_recalled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mark_read = req
                .get("mark_read")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let limit = req.get("limit").and_then(|v| v.as_i64()).unwrap_or(50);
            Control::inbox_list(
                &st.pool, &ns, &to_s, pid, status, prio, inc_rec, mark_read, limit,
            )
            .await
            .map(|v| (StatusCode::OK, v))
            .map_err(ctrl_err_resp)
        }
        "/inbox/act" => {
            let to_s = req
                .get("to_session")
                .or_else(|| req.get("session_name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let mid = req
                .get("message_id")
                .or_else(|| req.get("id"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let act = req
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("acted");
            let res_txt = req
                .get("resolution")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let reply = req.get("reply").and_then(|v| v.as_str()).unwrap_or("");
            Control::inbox_act(&st.pool, &ns, to_s, pid, mid, act, res_txt, reply)
                .await
                .map(|v| (StatusCode::OK, v))
                .map_err(ctrl_err_resp)
        }
        _ => Err(json_resp(
            StatusCode::NOT_FOUND,
            json!({ "error": format!("unknown route {}", path) }),
        )),
    };

    match result {
        Ok((code, payload)) => {
            let elapsed_ms = t0.elapsed().as_millis() as i32;
            let actor = actor_hint
                .clone()
                .or_else(|| principal_name.clone())
                .unwrap_or_else(|| format!("p:{}", pid));
            if action != "session/unregister" {
                if let Some(ref sess_name) = actor_hint {
                    let clean_sn = sess_name.trim_start_matches('@');
                    let model_up = actor_model_hint.as_deref().unwrap_or("");
                    if !clean_sn.is_empty() && !ns.is_empty() {
                        if let Ok(c) = st.pool.get().await {
                            let _ = c
                                .execute(
                                    "UPDATE memnos_control.agent_sessions
                                     SET last_heartbeat_at = now(),
                                         expires_at = GREATEST(expires_at, now() + interval '30 minutes'),
                                         status = CASE WHEN status = 'offline' THEN 'online' ELSE status END,
                                         model = CASE WHEN $3 <> '' THEN $3 ELSE model END
                                     WHERE namespace = $1 AND name = $2 AND principal_id = $4",
                                    &[&ns, &clean_sn, &model_up, &pid],
                                )
                                .await;
                        }
                    }
                }
            }
            let mut final_detail = op_detail.clone();
            let mut is_empty_poll = false;
            if action == "channel/poll" {
                let mc = payload
                    .get("messages")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                let ic = payload
                    .get("inbox_items")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                if mc + ic == 0 {
                    is_empty_poll = true;
                } else if final_detail.is_empty() {
                    final_detail = format!("{} unread delivered", mc + ic);
                }
            }
            // Skip audit-logging successful session heartbeats (keep failures; last_heartbeat_at
            // is already updated on agent_sessions).
            if !(action == "session/heartbeat" && code.is_success()) {
                let audit_detail = if action != "session/heartbeat" {
                    Some(json!({ "actor": actor, "detail": final_detail }))
                } else {
                    Some(json!({ "actor": actor, "error": payload.get("error").cloned().unwrap_or(Value::Null) }))
                };
                let _ = Control::audit(
                    &st.pool,
                    Some(pid),
                    action,
                    Some(&ns),
                    code.is_success(),
                    audit_detail,
                    Some(elapsed_ms),
                    None,
                    Some(code.as_u16() as i32),
                )
                .await;
            }
            if !matches!(action, "session/heartbeat" | "channel/list") && !is_empty_poll {
                let _ = st.event_tx.send(json!({
                    "type": "activity",
                    "op": action,
                    "namespace": if scope_wide { "*" } else { ns.as_str() },
                    "actor": actor,
                    "principal": principal_name.unwrap_or_default(),
                    "detail": final_detail,
                    "ok": code.is_success(),
                    "status": code.as_u16(),
                    "latency_ms": elapsed_ms,
                    "ts": chrono::Utc::now().to_rfc3339(),
                }));
            }
            if matches!(
                action,
                "channel/ack"
                    | "channel/subscribe"
                    | "channel/unsubscribe"
                    | "channel/advertise"
                    | "channel/cleanup"
                    | "inbox/send"
                    | "inbox/act"
                    | "inbox/retract"
                    | "inbox/recall"
                    | "session/register"
                    | "session/rename"
                    | "session/quota"
                    | "session/unregister"
            ) {
                st.channel_notify.notify_waiters();
            }
            json_resp(code, payload)
        }
        Err(resp) => resp,
    }
}

pub async fn run_server(port_override: Option<u16>) -> Result<(), String> {
    run_server_opts(port_override, false).await
}

pub async fn run_server_opts(
    port_override: Option<u16>,
    require_empty_db: bool,
) -> Result<(), String> {
    let cfg = load_config();
    let port = port_override.unwrap_or_else(|| server_port(&cfg));
    let pg_dsn = dsn(&cfg);
    let cfg_file = crate::config::config_path();
    let cfg_state = if cfg_file.is_file() {
        "present"
    } else {
        "not found"
    };
    let db_target = crate::config::redact_dsn_target(&pg_dsn);

    println!(
        "[memnos] config: {} ({})",
        cfg_file.display(),
        cfg_state
    );
    println!("[memnos] target db: {}", db_target);

    let pool_max = env::var("MEMNOS_POOL_MAX")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(10)
        .clamp(2, 64);
    let pool = build_pool(&pg_dsn, pool_max)?;
    let must_be_empty = require_empty_db
        || matches!(
            env::var("MEMNOS_REQUIRE_EMPTY_DB")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "yes" | "on"
        );
    if must_be_empty {
        let probe_conn = pool
            .get()
            .await
            .map_err(|e| format!("database connection failed ({}): {}", db_target, e))?;
        let has_existing: bool = probe_conn
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM pg_namespace WHERE nspname IN ('memnos_control', 'tenant_memnos'))",
                &[],
            )
            .await
            .map(|r| r.get(0))
            .map_err(|e| format!("database schema probe failed ({}): {}", db_target, e))?;
        if has_existing {
            return Err(format!(
                "refusing to start with --require-empty-db: target database '{}' already contains existing memnos schemas — point MEMNOS_DSN at a fresh database or omit --require-empty-db",
                db_target
            ));
        }
    }

    Control::init(&pool)
        .await
        .map_err(|e| format!("Control::init failed: {}", e))?;

    let raw_openai_key = env::var("OPENAI_API_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| cfg.openai.clone());
    let openai_key =
        crate::vault::Vault::resolve_provider_key_from_pool(&pool, raw_openai_key, true).await;

    let embedder = Arc::new(Embedder::from_env(openai_key.clone(), None));
    let extractor = Arc::new(Extractor::from_env(openai_key));
    let store = Arc::new(BrainStore::new(
        pool.clone(),
        None,
        embedder.clone(),
        extractor.clone(),
    )?);

    let explicit_choice = crate::config::explicit_embed_choice(&cfg);
    let existing_lineage = store.has_existing_embed_lineage().await?;
    let warm_proven = Arc::new(AtomicBool::new(false));
    let embed_configured = Arc::new(AtomicBool::new(false));
    let setup_reason = Arc::new(Mutex::new(String::new()));

    if embedder.is_openai() || explicit_choice.as_deref() == Some("local") || existing_lineage {
        store.init_schema().await?;
        let active_model = embedder.model_name();
        let (emb_spec, rerank_spec) = crate::rerank::specs_for_embed_model(&active_model);
        let local_ready = embedder.is_openai()
            || (crate::rerank::is_model_cached(emb_spec)
                && (!crate::rerank::rerank_enabled()
                    || crate::rerank::is_model_cached(rerank_spec)));
        if !embedder.is_openai() && !local_ready && crate::rerank::offline_models_only() {
            return Err(format!(
                "local neural models for '{}' are not cached locally and MEMNOS_OFFLINE_MODELS=1 — run `memnos models pull --yes` while online or configure OPENAI_API_KEY",
                active_model
            ));
        }
        if local_ready {
            embed_configured.store(true, Ordering::Release);
            let warm_store = store.clone();
            let warm_flag = warm_proven.clone();
            tokio::spawn(async move {
                let _ = warm_store.warm_indexes().await;
                warm_flag.store(true, Ordering::Relaxed);
            });
            if embedder.is_openai() {
                crate::rerank::spawn_background_prewarm_opts(&active_model, false);
            } else {
                crate::rerank::spawn_background_prewarm_opts(&active_model, true);
            }
        } else if let Ok(mut r) = setup_reason.lock() {
            *r = "memnos is not set up yet: local neural models (~930 MB) are not downloaded — run `memnos setup embeddings` or `memnos models pull --yes`".to_string();
        }
    } else if let Ok(mut r) = setup_reason.lock() {
        *r = "memnos is not set up yet, run `memnos setup embeddings`".to_string();
    }

    let channel_notify = Arc::new(Notify::new());
    spawn_channel_listener(pg_dsn.clone(), channel_notify.clone());
    let (event_tx, _) = tokio::sync::broadcast::channel::<Value>(512);
    {
        let cn = channel_notify.clone();
        let tx = event_tx.clone();
        tokio::spawn(async move {
            loop {
                cn.notified().await;
                let _ = tx.send(json!({
                    "type": "refresh",
                    "ts": chrono::Utc::now().to_rfc3339(),
                }));
            }
        });
    }

    // Background webhook pusher (every 5s)
    let wh_pool = pool.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let _ = Control::deliver_pending(&wh_pool, 50, 10).await;
            let _ = Control::deliver_pending_sessions(&wh_pool, 50, 10).await;
        }
    });

    // Durable async extraction queue worker (lease-safe across zero-downtime reloads & multi-server)
    {
        let ext_store = store.clone();
        let ext_ready = embed_configured.clone();
        let ext_notify = ext_store.extract_notify();
        tokio::spawn(async move {
            let lease_secs = crate::store::extraction_lease_secs();
            let mut last_requeue = Instant::now() - Duration::from_secs(60);
            loop {
                if !ext_ready.load(Ordering::Acquire) {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
                if last_requeue.elapsed() >= Duration::from_secs(30) {
                    if let Ok(n) = ext_store.requeue_stale_extractions(lease_secs).await {
                        if n > 0 {
                            eprintln!(
                                "[memnos] extraction worker reclaimed {} expired lease(s)",
                                n
                            );
                        }
                    }
                    last_requeue = Instant::now();
                }

                match ext_store.process_extraction_batch(8).await {
                    Ok(stats) if stats.claimed > 0 => {
                        continue;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("[memnos] extraction worker batch error: {}", e);
                    }
                }
                tokio::select! {
                    _ = ext_notify.notified() => {},
                    _ = tokio::time::sleep(Duration::from_secs(3)) => {},
                }
            }
        });
    }

    // Optional parent gateway watcher (`MEMNOS_GATEWAY_PID`)
    let (gw_dead_tx, mut gw_dead_rx) = tokio::sync::mpsc::channel::<()>(1);
    if let Ok(gw_pid_str) = env::var("MEMNOS_GATEWAY_PID") {
        if let Ok(gw_pid) = gw_pid_str.parse::<u32>() {
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    if !is_local_pid_alive(gw_pid) {
                        let _ = gw_dead_tx.send(()).await;
                        return;
                    }
                }
            });
        }
    }

    let (wake_tx, _) = tokio::sync::broadcast::channel::<crate::control::WakeStreamEvent>(2048);
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let last_activity_epoch_secs = Arc::new(AtomicU64::new(unix_epoch_secs()));

    // Opt-in idle / off-peak background memory optimizer & compactor (`MEMNOS_AUTO_OPTIMIZE`).
    // Default is OFF ("0") so live databases are never mutated unexpectedly; set
    // `MEMNOS_AUTO_OPTIMIZE=dry_run` to log periodic reports or `MEMNOS_AUTO_OPTIMIZE=1` to
    // apply bounded, non-destructive soft-retirements and cold-embedding compaction when idle.
    {
        let mode = env::var("MEMNOS_AUTO_OPTIMIZE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let enabled = matches!(mode.as_str(), "1" | "true" | "yes" | "on" | "execute" | "dry_run" | "dry-run");
        if enabled {
            let dry_run = matches!(mode.as_str(), "dry_run" | "dry-run");
            let idle_secs: u64 = env::var("MEMNOS_OPTIMIZE_IDLE_SECS")
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(300)
                .clamp(30, 86_400);
            let interval_secs: u64 = env::var("MEMNOS_OPTIMIZE_INTERVAL_SECS")
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(86_400)
                .clamp(60, 86_400 * 7);
            let batch_limit: usize = env::var("MEMNOS_OPTIMIZE_BATCH")
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(200)
                .clamp(10, 5_000);
            let cold_days: i64 = env::var("MEMNOS_OPTIMIZE_COLD_DAYS")
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(90)
                .clamp(7, 3650);
            let window = env::var("MEMNOS_OPTIMIZE_WINDOW")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let opt_store = store.clone();
            let opt_dsn = pg_dsn.clone();
            let opt_ready = embed_configured.clone();
            let opt_activity = last_activity_epoch_secs.clone();
            let mut opt_shutdown = shutdown_rx.clone();

            tokio::spawn(async move {
                use chrono::Timelike;
                let mut last_run = Instant::now() - Duration::from_secs(interval_secs);
                loop {
                    tokio::select! {
                        _ = opt_shutdown.changed() => {
                            if *opt_shutdown.borrow() {
                                break;
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                    }
                    if *opt_shutdown.borrow() {
                        break;
                    }
                    if !opt_ready.load(Ordering::Acquire) {
                        continue;
                    }
                    if last_run.elapsed() < Duration::from_secs(interval_secs) {
                        continue;
                    }
                    let now_local = chrono::Local::now();
                    if !is_within_optimize_window(window.as_deref(), now_local.hour(), now_local.minute()) {
                        continue;
                    }
                    let now_ep = unix_epoch_secs();
                    let last_ep = opt_activity.load(Ordering::Relaxed);
                    if now_ep.saturating_sub(last_ep) < idle_secs {
                        continue;
                    }
                    let Ok(Some(_lock_conn)) = acquire_optimizer_advisory_lock(&opt_dsn).await else {
                        continue;
                    };
                    let opts = crate::store::OptimizeOpts {
                        dry_run,
                        batch_limit,
                        cold_days,
                        chatter_min_age_days: 7,
                        duplicate_cos_dist: 0.04,
                        run_graph_and_episodes: true,
                        run_vacuum: !dry_run,
                    };
                    let dsn_for_backup = opt_dsn.clone();
                    let res = run_background_optimize_pass(
                        &opt_store,
                        None,
                        &opts,
                        Some((opt_activity.as_ref(), last_ep)),
                        move || async move {
                            crate::backup::take_verified_db_backup_dsn(
                                &dsn_for_backup,
                                "pre-auto-optimize",
                                None,
                                1,
                            )
                            .await
                        },
                    )
                    .await;
                    // `_lock_conn` is a dedicated non-pooled PG connection; dropping it closes the
                    // session and releases the advisory lock cleanly on every exit path.
                    drop(_lock_conn);
                    last_run = Instant::now();
                    match res {
                        Ok(report) => {
                            let t = &report["totals"];
                            let touched = t["wake_noise"].as_u64().unwrap_or(0)
                                + t["assistant_chatter"].as_u64().unwrap_or(0)
                                + t["exact_duplicates"].as_u64().unwrap_or(0)
                                + t["near_duplicates"].as_u64().unwrap_or(0)
                                + t["cold_embeddings"].as_u64().unwrap_or(0);
                            if touched > 0 || report["yielded"].as_bool().unwrap_or(false) {
                                eprintln!(
                                    "[memnos] idle optimizer (dry_run={}, yielded={}): wake={}, chatter={}, exact_dups={}, near_dups={}, cold_emb={}, est_mb={:.2} ({}ms)",
                                    dry_run,
                                    report["yielded"].as_bool().unwrap_or(false),
                                    t["wake_noise"].as_u64().unwrap_or(0),
                                    t["assistant_chatter"].as_u64().unwrap_or(0),
                                    t["exact_duplicates"].as_u64().unwrap_or(0),
                                    t["near_duplicates"].as_u64().unwrap_or(0),
                                    t["cold_embeddings"].as_u64().unwrap_or(0),
                                    t["estimated_reclaim_mb"].as_f64().unwrap_or(0.0),
                                    report["elapsed_ms"].as_u64().unwrap_or(0),
                                );
                            }
                        }
                        Err(e) => {
                            eprintln!("[memnos] idle optimizer error: {}", e);
                        }
                    }
                }
            });
        }
    }

    let state = AppState {
        port,
        pg_dsn,
        pool,
        store,
        embedder,
        extractor,
        channel_notify,
        event_tx,
        wake_tx,
        wake_streams_by_principal: Arc::new(Mutex::new(HashMap::new())),
        shutdown_rx,
        warm_proven,
        embed_configured,
        setup_reason,
        ns_cache: Arc::new(Mutex::new(None)),
        mcp_sessions: Arc::new(Mutex::new(HashMap::new())),
        mcp_semaphore: Arc::new(Semaphore::new(24)),
        spawner: crate::spawner::HeadlessSpawner::new(),
        copilot: crate::copilot::CopilotEngine::new(),
        slack: Default::default(),
        started_at: Instant::now(),
        last_activity_epoch_secs,
    };

    // Enforce single-backup retention on startup so accumulated multi-GB dumps never fill disk
    let _ = crate::backup::prune_old_backups(&crate::config::config_dir().join("backups"), 1, None);

    // Best-effort backfill of local config tokens into `token_enc` on boot
    for maybe_tok in [cfg.admin_token.clone(), Some(crate::config::session_token(&cfg))] {
        if let Some(t) = maybe_tok.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            let _ = Control::authenticate(&state.pool, &t).await;
        }
    }

    let cors_routes = Router::new()
        .route("/", get(root_status_handler))
        .route("/healthz", get(healthz_handler))
        .route("/health", get(healthz_handler))
        .route("/readyz", get(readyz_handler))
        .route("/metrics", get(metrics_handler))
        .route("/metrics/prometheus", get(metrics_prometheus_handler))
        .route("/wake/stream", get(wake_stream_handler))
        .route("/wake/poll", get(wake_poll_handler))
        .route("/wake/ack", post(wake_ack_handler))
        .route("/workspace/ws", get(workspace_ws_handler))
        .route("/workspace/events", get(workspace_events_handler))
        .route("/workspace/api/*sub", any(workspace_api_handler))
        .route("/admin/api/*sub", any(admin_api_handler))
        .route("/secret/resolve", post(secret_resolve_handler))
        .route("/bindings", get(user_routes_handler).post(user_routes_handler))
        .route("/bindings/recap", get(user_routes_handler))
        .route("/bindings/*rest", delete(user_routes_handler))
        .route("/hosts", get(user_routes_handler).post(user_routes_handler))
        .route("/nudges", get(user_routes_handler))
        .fallback(any(api_post_handler))
        .layer(CorsLayer::permissive());

    let slack_state = state.clone();
    let app = Router::new()
        .route("/mcp", any(mcp_http_handler))
        .merge(cors_routes)
        .with_state(state);

    let bind_host = env::var("MEMNOS_BIND").unwrap_or_else(|_| "127.0.0.1".to_string());
    let listener = tokio::net::TcpListener::bind((bind_host.as_str(), port))
        .await
        .map_err(|e| format!("failed to bind {}:{}: {}", bind_host, port, e))?;

    println!(
        "[memnos] server v{} listening on http://{}:{} (db={}, config={})",
        VERSION,
        bind_host,
        port,
        db_target,
        cfg_file.display()
    );

    let boot = slack_state.clone();
    tokio::spawn(async move { crate::slack::autostart(slack_ctx(&boot)).await });

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            #[cfg(unix)]
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
            #[cfg(unix)]
            let term_fut = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            #[cfg(not(unix))]
            let term_fut = std::future::pending::<()>();

            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term_fut => {}
                _ = gw_dead_rx.recv() => {
                    println!("[memnos] parent gateway exited — shutting down internal backend.");
                }
            }
            // Stopped while requests are still served, so it can unregister its session.
            slack_state.slack.shutdown().await;
            // Notify all active `/wake/stream` SSE subscribers to reconnect cleanly
            let _ = shutdown_tx.send(true);
        })
        .await
        .map_err(|e| format!("server error: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies:
    /// 1. Successful `POST /session/heartbeat` updates `last_heartbeat_at` and does NOT write to `audit_log`.
    /// 2. Failed `POST /session/heartbeat` (404 for unregistered session) DOES write to `audit_log`.
    /// 3. `POST /session/unregister` leaves `status = 'offline'` (not resurrected back to `'online'`).
    #[tokio::test]
    #[ignore]
    async fn runtime_heartbeat_audit_suppression_and_unregister_offline() {
        let Ok(pg_dsn) = env::var("MEMNOS_TEST_DSN") else {
            return;
        };
        let pool = build_pool(&pg_dsn, 4).unwrap();
        Control::init(&pool).await.unwrap();
        let schema = format!("t_srv_hb_{}", std::process::id());
        let embedder = Arc::new(Embedder::synthetic_for_test(384, "test-srv-hb"));
        let extractor = Arc::new(Extractor::from_env(None));
        let store = Arc::new(
            BrainStore::new(pool.clone(), Some(&schema), embedder.clone(), extractor.clone())
                .unwrap(),
        );
        store.init_schema().await.unwrap();

        let ns = format!("proj:hb-audit-{}", std::process::id());
        let pid = Control::create_principal(
            &pool,
            &format!("hb-user-{}", std::process::id()),
            "user",
        )
        .await
        .unwrap();
        let tok = Control::mint_token(&pool, pid, Some("hb-test"), None)
            .await
            .unwrap();
        Control::create_namespace(&pool, &ns, Some(pid), None).await.unwrap();
        Control::grant(&pool, pid, &ns, true, true).await.unwrap();

        let (event_tx, _) = tokio::sync::broadcast::channel::<Value>(64);
        let (wake_tx, _) = tokio::sync::broadcast::channel::<crate::control::WakeStreamEvent>(64);
        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let state = AppState {
            port: 0,
            pg_dsn: pg_dsn.clone(),
            pool: pool.clone(),
            store: store.clone(),
            embedder,
            extractor,
            channel_notify: Arc::new(Notify::new()),
            event_tx,
            wake_tx,
            wake_streams_by_principal: Arc::new(Mutex::new(HashMap::new())),
            shutdown_rx,
            warm_proven: Arc::new(AtomicBool::new(true)),
            embed_configured: Arc::new(AtomicBool::new(true)),
            setup_reason: Arc::new(Mutex::new(String::new())),
            ns_cache: Arc::new(Mutex::new(None)),
            mcp_sessions: Arc::new(Mutex::new(HashMap::new())),
            mcp_semaphore: Arc::new(Semaphore::new(8)),
            spawner: crate::spawner::HeadlessSpawner::new(),
            copilot: crate::copilot::CopilotEngine::new(),
            slack: Default::default(),
            started_at: Instant::now(),
            last_activity_epoch_secs: Arc::new(AtomicU64::new(unix_epoch_secs())),
        };
        let app = Router::new()
            .fallback(any(api_post_handler))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();
        let base = format!("http://{}", addr);

        // Register session
        let reg = client
            .post(format!("{}/session/register", base))
            .bearer_auth(&tok)
            .json(&json!({
                "namespace": ns,
                "name": "agy-webapp",
                "harness": "antigravity"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(reg.status(), StatusCode::OK);

        let before_ts: chrono::DateTime<chrono::Utc> = {
            let c = pool.get().await.unwrap();
            c.query_one(
                "SELECT last_heartbeat_at FROM memnos_control.agent_sessions WHERE namespace=$1 AND name='agy-webapp'",
                &[&ns],
            )
            .await
            .unwrap()
            .get(0)
        };
        tokio::time::sleep(Duration::from_millis(30)).await;

        // 1. Successful heartbeat: 200 OK, last_heartbeat_at advances, ZERO heartbeat rows in audit_log
        let hb_ok = client
            .post(format!("{}/session/heartbeat", base))
            .bearer_auth(&tok)
            .json(&json!({
                "namespace": ns,
                "name": "agy-webapp",
                "status": "active",
                "publish_status": false
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(hb_ok.status(), StatusCode::OK);

        let after_ts: chrono::DateTime<chrono::Utc> = {
            let c = pool.get().await.unwrap();
            c.query_one(
                "SELECT last_heartbeat_at FROM memnos_control.agent_sessions WHERE namespace=$1 AND name='agy-webapp'",
                &[&ns],
            )
            .await
            .unwrap()
            .get(0)
        };
        assert!(after_ts > before_ts, "last_heartbeat_at must advance on successful heartbeat");

        let ok_audit_cnt: i64 = {
            let c = pool.get().await.unwrap();
            c.query_one(
                "SELECT count(*) FROM memnos_control.audit_log WHERE namespace=$1 AND action='session/heartbeat' AND ok=true",
                &[&ns],
            )
            .await
            .unwrap()
            .get(0)
        };
        assert_eq!(ok_audit_cnt, 0, "successful session heartbeats must not be audit-logged");

        // 2. Failed heartbeat (unregistered session -> 404): MUST still be audit-logged
        let hb_fail = client
            .post(format!("{}/session/heartbeat", base))
            .bearer_auth(&tok)
            .json(&json!({
                "namespace": ns,
                "name": "missing-session",
                "publish_status": false
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(hb_fail.status(), StatusCode::NOT_FOUND);

        let fail_audit_cnt: i64 = {
            let c = pool.get().await.unwrap();
            c.query_one(
                "SELECT count(*) FROM memnos_control.audit_log WHERE namespace=$1 AND action='session/heartbeat' AND ok=false",
                &[&ns],
            )
            .await
            .unwrap()
            .get(0)
        };
        assert_eq!(fail_audit_cnt, 1, "failed session heartbeats must remain audit-logged");

        // 3. Unregister must leave status='offline' (not immediately flipped back to 'online')
        let unreg = client
            .post(format!("{}/session/unregister", base))
            .bearer_auth(&tok)
            .json(&json!({
                "namespace": ns,
                "name": "agy-webapp"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(unreg.status(), StatusCode::OK);
        let st_after: String = {
            let c = pool.get().await.unwrap();
            c.query_one(
                "SELECT status FROM memnos_control.agent_sessions WHERE namespace=$1 AND name='agy-webapp'",
                &[&ns],
            )
            .await
            .unwrap()
            .get(0)
        };
        assert_eq!(st_after, "offline", "unregister must keep status='offline'");

        srv.abort();
        let c = pool.get().await.unwrap();
        let _ = c.execute("DELETE FROM memnos_control.audit_log WHERE namespace=$1", &[&ns]).await;
        let _ = Control::delete_namespace(&pool, &ns, false).await;
        c.batch_execute(&format!("DROP SCHEMA {} CASCADE", schema)).await.unwrap();
    }

    /// Comprehensive acceptance test suite for `/wake/stream`, `/wake/poll`, `/wake/ack`:
    /// - A: machine_id, namespace grant, and principal isolation (exact-once on target machine)
    /// - B: dropped stream replay via `Last-Event-ID` (all N replayed, zero duplicates)
    /// - C: graceful reload/shutdown mid-stream emits clean `reconnect` + zero lost wakes after restart
    /// - D: revoked token and deleted session close live SSE stream within heartbeat interval
    /// - E: spoofed machine_id / cross-principal session rejected (403); cross-principal ack rejected (404)
    /// - F: 50 concurrent senders respect `max_thread_hops=4` atomically (zero double wakes)
    /// - G: 200 concurrent idle streams stay within memory budget (logs measured KB/stream)
    /// - I: zero message content in wake events
    #[tokio::test]
    #[ignore]
    async fn runtime_wake_stream_acceptance_suite() {
        use futures_util::StreamExt;

        let Ok(pg_dsn) = env::var("MEMNOS_TEST_DSN") else {
            return;
        };
        env::set_var("MEMNOS_WAKE_HEARTBEAT_SECS", "1");
        env::set_var("MEMNOS_WAKE_COOLDOWN_SECS", "0");
        env::set_var("MEMNOS_WAKE_HOURLY_CAP", "500");
        env::set_var("MEMNOS_WAKE_DAILY_BUDGET", "500");
        env::set_var("MEMNOS_WAKE_MAX_HOPS", "100");
        env::set_var("MEMNOS_WAKE_MAX_STREAMS_PER_PRINCIPAL", "250");

        let pool = build_pool(&pg_dsn, 24).unwrap();
        Control::init(&pool).await.unwrap();
        let schema = format!("t_wake_sse_{}", std::process::id());
        let embedder = Arc::new(Embedder::synthetic_for_test(384, "test-wake-sse"));
        let extractor = Arc::new(Extractor::from_env(None));
        let store = Arc::new(
            BrainStore::new(pool.clone(), Some(&schema), embedder.clone(), extractor.clone())
                .unwrap(),
        );
        store.init_schema().await.unwrap();

        let ns1 = format!("proj:wake-a-{}", std::process::id());
        let ns2 = format!("proj:wake-b-{}", std::process::id());
        let p1 = Control::create_principal(&pool, &format!("wake-u1-{}", std::process::id()), "user")
            .await
            .unwrap();
        let p2 = Control::create_principal(&pool, &format!("wake-u2-{}", std::process::id()), "user")
            .await
            .unwrap();
        let tok1 = Control::mint_token(&pool, p1, Some("wake-t1"), None).await.unwrap();
        let tok1_rev = Control::mint_token(&pool, p1, Some("wake-t1-rev"), None).await.unwrap();
        let tok2 = Control::mint_token(&pool, p2, Some("wake-t2"), None).await.unwrap();
        Control::create_namespace(&pool, &ns1, Some(p1), None).await.unwrap();
        Control::create_namespace(&pool, &ns2, Some(p2), None).await.unwrap();
        Control::grant(&pool, p1, &ns1, true, true).await.unwrap();
        Control::grant(&pool, p2, &ns2, true, true).await.unwrap();

        let spawn_srv = |pool: Pool, store: Arc<BrainStore>, embedder: Arc<Embedder>, extractor: Arc<Extractor>, pg_dsn: String| async move {
            let (event_tx, _) = tokio::sync::broadcast::channel::<Value>(64);
            let (wake_tx, _) = tokio::sync::broadcast::channel::<crate::control::WakeStreamEvent>(2048);
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            let state = AppState {
                port: 0,
                pg_dsn,
                pool,
                store,
                embedder,
                extractor,
                channel_notify: Arc::new(Notify::new()),
                event_tx,
                wake_tx,
                wake_streams_by_principal: Arc::new(Mutex::new(HashMap::new())),
                shutdown_rx,
                warm_proven: Arc::new(AtomicBool::new(true)),
                embed_configured: Arc::new(AtomicBool::new(true)),
                setup_reason: Arc::new(Mutex::new(String::new())),
                ns_cache: Arc::new(Mutex::new(None)),
                mcp_sessions: Arc::new(Mutex::new(HashMap::new())),
                mcp_semaphore: Arc::new(Semaphore::new(16)),
                spawner: crate::spawner::HeadlessSpawner::new(),
                copilot: crate::copilot::CopilotEngine::new(),
                slack: Default::default(),
                started_at: Instant::now(),
                last_activity_epoch_secs: Arc::new(AtomicU64::new(unix_epoch_secs())),
            };
            let app = Router::new()
                .route("/wake/stream", get(wake_stream_handler))
                .route("/wake/poll", get(wake_poll_handler))
                .route("/wake/ack", post(wake_ack_handler))
                .fallback(any(api_post_handler))
                .with_state(state);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut rx_stop = shutdown_tx.subscribe();
            let handle = tokio::spawn(async move {
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = rx_stop.changed().await;
                    })
                    .await;
            });
            (format!("http://{}", addr), shutdown_tx, handle)
        };

        let (base, shutdown_tx, srv_handle) =
            spawn_srv(pool.clone(), store.clone(), embedder.clone(), extractor.clone(), pg_dsn.clone()).await;
        let client = reqwest::Client::new();

        // Register sessions:
        // - agy-m1 on machine M1 (p1, ns1, #payments-sync)
        // - agy-m2 on machine M2 (p1, ns1, #payments-sync)
        // - claude-sender on M1 (p1, ns1, #payments-sync)
        // - p2-agent on M1 (p2, ns2, #payments-sync)
        let reg = |ns: &str, name: &str, mid: &str, pid: i64| {
            let p = pool.clone();
            let ns_s = ns.to_string();
            let name_s = name.to_string();
            let mid_s = mid.to_string();
            async move {
                Control::session_register(
                    &p,
                    &ns_s,
                    &name_s,
                    pid,
                    &SessionOpts {
                        harness: "antigravity".into(),
                        machine_id: mid_s,
                        channels: vec!["#payments-sync".into()],
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            }
        };
        reg(&ns1, "agy-m1", "machine-m1", p1).await;
        reg(&ns1, "agy-m2", "machine-m2", p1).await;
        reg(&ns1, "claude-sender", "machine-m1", p1).await;
        reg(&ns2, "p2-agent", "machine-m1", p2).await;

        // Helper to read SSE chunks until predicate or timeout
        async fn next_wake_event(
            stream: &mut (impl futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Unpin),
            buf: &mut String,
            timeout_ms: u64,
        ) -> Option<(String, Option<i64>, String)> {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
            loop {
                if let Some(pos) = buf.find("\n\n") {
                    let frame = buf[..pos].to_string();
                    buf.drain(..pos + 2);
                    let mut ev_name = String::from("message");
                    let mut ev_id: Option<i64> = None;
                    let mut data = String::new();
                    for line in frame.lines() {
                        if let Some(v) = line.strip_prefix("event:") {
                            ev_name = v.trim().to_string();
                        } else if let Some(v) = line.strip_prefix("id:") {
                            ev_id = v.trim().parse().ok();
                        } else if let Some(v) = line.strip_prefix("data:") {
                            data.push_str(v.trim());
                        }
                    }
                    if !data.is_empty() {
                        return Some((ev_name, ev_id, data));
                    }
                    continue;
                }
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                if rem.is_zero() {
                    return None;
                }
                match tokio::time::timeout(rem, stream.next()).await {
                    Ok(Some(Ok(chunk))) => buf.push_str(&String::from_utf8_lossy(&chunk)),
                    _ => return None,
                }
            }
        }

        // --- TEST A + TEST I: exact-once delivery on M1, zero cross-machine/cross-principal leaks, ZERO content ---
        let mut s_m1 = client
            .get(format!("{}/wake/stream?machine_id=machine-m1&session=agy-m1", base))
            .bearer_auth(&tok1)
            .send()
            .await
            .unwrap()
            .bytes_stream();
        let mut buf_m1 = String::new();

        // Should-Fix #4: first SSE frame is `event: ready` with server `max_event_id`
        let (ready_ev, _, ready_data) = next_wake_event(&mut s_m1, &mut buf_m1, 2000)
            .await
            .expect("first SSE frame must be event: ready");
        assert_eq!(ready_ev, "ready");
        let ready_json: Value = serde_json::from_str(&ready_data).unwrap();
        assert!(ready_json.get("max_event_id").and_then(|v| v.as_i64()).is_some());

        // Must-Fix #3: publishing to a newline/instruction-injected channel is rejected with 400
        let bad_ch_res = client
            .post(format!("{}/channel/publish", base))
            .bearer_auth(&tok1)
            .json(&json!({
                "namespace": ns1,
                "channel": "#payments-sync\nrm -rf /",
                "sender_session": "claude-sender",
                "intent": "task",
                "content": "injected channel",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_ch_res.status(), StatusCode::BAD_REQUEST, "Must-Fix #3: newline-injected channel must be rejected");

        let mut s_p2 = client
            .get(format!("{}/wake/stream?machine_id=machine-m1", base))
            .bearer_auth(&tok2)
            .send()
            .await
            .unwrap()
            .bytes_stream();
        let mut buf_p2 = String::new();

        let secret_sentinel = "SECRET_PAYLOAD_DO_NOT_LEAK_IN_WAKE_99182";
        let pub_res = client
            .post(format!("{}/channel/publish", base))
            .bearer_auth(&tok1)
            .json(&json!({
                "namespace": ns1,
                "channel": "#payments-sync",
                "sender_session": "claude-sender",
                "intent": "review_request",
                "content": format!("Please review PR #42 ({})", secret_sentinel),
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(pub_res.status(), StatusCode::OK);

        // M1 receives exact wake event with zero message content
        let mut got_a: Option<(i64, Value)> = None;
        for _ in 0..4 {
            if let Some((ev, id, data)) = next_wake_event(&mut s_m1, &mut buf_m1, 2000).await {
                if ev == "wake" {
                    assert!(
                        !data.contains(secret_sentinel),
                        "Test I FAILED: message content leaked into wake SSE event: {data}"
                    );
                    let v: Value = serde_json::from_str(&data).unwrap();
                    got_a = Some((id.unwrap(), v));
                    break;
                }
            }
        }
        let (first_ev_id, first_ev_json) = got_a.expect("Test A: M1 must receive wake event");
        assert_eq!(first_ev_json["session"], "agy-m1");
        assert_eq!(first_ev_json["namespace"], ns1);
        assert_eq!(first_ev_json["channel"], "#payments-sync");

        // Also verify direct inbox_send emits a wake event with zero content leakage (Test A + I)
        let inbox_secret = "INBOX_SECRET_PAYLOAD_77123";
        let inbox_res = client
            .post(format!("{}/inbox/send", base))
            .bearer_auth(&tok1)
            .json(&json!({
                "namespace": ns1,
                "from_session": "claude-sender",
                "to_session": "agy-m1",
                "content": format!("Direct handoff {}", inbox_secret),
                "priority": "urgent",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(inbox_res.status(), StatusCode::OK);
        let mut got_inbox: Option<(i64, Value)> = None;
        for _ in 0..4 {
            if let Some((ev, id, data)) = next_wake_event(&mut s_m1, &mut buf_m1, 2000).await {
                if ev == "wake" {
                    assert!(
                        !data.contains(inbox_secret),
                        "Test I FAILED: inbox content leaked into wake SSE event: {data}"
                    );
                    let v: Value = serde_json::from_str(&data).unwrap();
                    got_inbox = Some((id.unwrap(), v));
                    break;
                }
            }
        }
        let (inbox_ev_id, inbox_ev_json) = got_inbox.expect("Test A: M1 must receive direct inbox wake event");
        assert_eq!(inbox_ev_json["session"], "agy-m1");
        assert_eq!(inbox_ev_json["channel"], "@agy-m1");
        assert!(inbox_ev_id > first_ev_id);

        // p2 (different principal & namespace without grant on ns1) MUST receive NO wake event
        let mut p2_saw_wake = false;
        if let Some((ev, _, _)) = next_wake_event(&mut s_p2, &mut buf_p2, 400).await {
            if ev == "wake" {
                p2_saw_wake = true;
            }
        }
        assert!(!p2_saw_wake, "Test A: different principal without grant must not receive wake");

        // Ack event from wrong principal -> 404 (Test E); Ack from right principal -> 200
        let bad_ack = client
            .post(format!("{}/wake/ack", base))
            .bearer_auth(&tok2)
            .json(&json!({"event_id": first_ev_id, "outcome": "rang"}))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_ack.status(), StatusCode::NOT_FOUND, "Test E: cross-principal ack must fail");

        let ok_ack = client
            .post(format!("{}/wake/ack", base))
            .bearer_auth(&tok1)
            .json(&json!({"event_id": first_ev_id, "outcome": "rang"}))
            .send()
            .await
            .unwrap();
        assert_eq!(ok_ack.status(), StatusCode::OK);

        // --- TEST E (Finding A): uniform 404 for cross-principal spoof, wrong machine_id, and wrong namespace (no 403/404 handle oracle) ---
        let spoof = client
            .get(format!("{}/wake/stream?machine_id=machine-m1&session=agy-m1&namespace={}", base, ns1))
            .bearer_auth(&tok2)
            .send()
            .await
            .unwrap();
        assert_eq!(spoof.status(), StatusCode::NOT_FOUND, "Test E: cross-principal session must return uniform 404");

        let wrong_machine = client
            .get(format!("{}/wake/stream?machine_id=machine-m2&session=agy-m1&namespace={}", base, ns1))
            .bearer_auth(&tok1)
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_machine.status(), StatusCode::NOT_FOUND, "Test E: wrong machine_id for session must return 404");

        let wrong_ns = client
            .get(format!("{}/wake/stream?machine_id=machine-m1&session=agy-m1&namespace={}", base, ns2))
            .bearer_auth(&tok1)
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_ns.status(), StatusCode::NOT_FOUND, "Test E: wrong namespace for session must return 404");

        // Verify per-principal concurrent stream cap returns 429
        env::set_var("MEMNOS_WAKE_MAX_STREAMS_PER_PRINCIPAL", "2");
        let cap_1 = client
            .get(format!("{}/wake/stream?machine_id=machine-m1", base))
            .bearer_auth(&tok2)
            .send()
            .await
            .unwrap();
        assert_eq!(cap_1.status(), StatusCode::OK);
        // s_p2 is already open on tok2 (count=2 now), so a 3rd stream on tok2 must return 429
        let cap_over = client
            .get(format!("{}/wake/stream?machine_id=machine-m1", base))
            .bearer_auth(&tok2)
            .send()
            .await
            .unwrap();
        assert_eq!(cap_over.status(), StatusCode::TOO_MANY_REQUESTS, "Test E: exceeding per-principal stream cap must return 429");
        drop(cap_1);
        env::set_var("MEMNOS_WAKE_MAX_STREAMS_PER_PRINCIPAL", "250");

        // --- TEST B: drop stream, send 5 messages, reconnect with Last-Event-ID -> exact 5 replayed, 0 duplicates ---
        drop(s_m1);
        drop(s_p2);
        for i in 1..=5 {
            let r = client
                .post(format!("{}/channel/publish", base))
                .bearer_auth(&tok1)
                .json(&json!({
                    "namespace": ns1,
                    "channel": "#payments-sync",
                    "sender_session": "claude-sender",
                    "intent": "task",
                    "content": format!("Offline burst message {}", i),
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
        }
        let mut s_replay = client
            .get(format!("{}/wake/stream?machine_id=machine-m1&session=agy-m1", base))
            .bearer_auth(&tok1)
            .header("Last-Event-ID", inbox_ev_id.to_string())
            .send()
            .await
            .unwrap()
            .bytes_stream();
        let mut buf_r = String::new();
        let mut replayed_ids = Vec::new();
        for _ in 0..8 {
            if let Some((ev, id, _)) = next_wake_event(&mut s_replay, &mut buf_r, 1500).await {
                if ev == "wake" {
                    replayed_ids.push(id.unwrap());
                    if replayed_ids.len() == 5 {
                        break;
                    }
                }
            }
        }
        assert_eq!(replayed_ids.len(), 5, "Test B: all 5 missed wakes must replay, got {:?}", replayed_ids);
        let uniq: HashSet<i64> = replayed_ids.iter().copied().collect();
        assert_eq!(uniq.len(), 5, "Test B: zero duplicate event IDs on replay");
        assert!(replayed_ids.windows(2).all(|w| w[0] < w[1]), "Test B: event IDs must be strictly monotonic");
        let cursor_after_b = *replayed_ids.last().unwrap();

        // Also verify `/wake/poll` fallback works cleanly
        let poll_empty = client
            .get(format!("{}/wake/poll?machine_id=machine-m1&session=agy-m1&cursor={}&timeout=0", base, cursor_after_b))
            .bearer_auth(&tok1)
            .send()
            .await
            .unwrap();
        assert_eq!(poll_empty.status(), StatusCode::OK);
        let poll_j: Value = poll_empty.json().await.unwrap();
        assert_eq!(poll_j["events"].as_array().unwrap().len(), 0);

        // --- TEST D (Must-Fix #1): revoking token closes live SSE stream within 2x heartbeat
        // EVEN WHILE a second principal emits broadcast events every 200ms (faster than 1s heartbeat!) ---
        reg(&ns2, "p2-sender", "machine-m1", p2).await;
        let mut s_rev = client
            .get(format!("{}/wake/stream?machine_id=machine-m1&session=agy-m1&cursor={}", base, cursor_after_b))
            .bearer_auth(&tok1_rev)
            .send()
            .await
            .unwrap()
            .bytes_stream();
        let mut buf_rev = String::new();
        // Start continuous cross-principal wake traffic (every 200ms) that would have starved a reset-on-loop timer
        let (spam_stop_tx, mut spam_stop_rx) = tokio::sync::watch::channel(false);
        let spam_client = client.clone();
        let spam_base = base.clone();
        let spam_tok2 = tok2.clone();
        let spam_ns2 = ns2.clone();
        let spam_handle = tokio::spawn(async move {
            let mut n = 0u32;
            loop {
                if *spam_stop_rx.borrow() {
                    break;
                }
                n += 1;
                let _ = spam_client
                    .post(format!("{}/channel/publish", spam_base))
                    .bearer_auth(&spam_tok2)
                    .json(&json!({
                        "namespace": spam_ns2,
                        "channel": "#payments-sync",
                        "sender_session": "p2-sender",
                        "intent": "task",
                        "content": format!("Busy cross-principal wake {}", n),
                    }))
                    .send()
                    .await;
                tokio::select! {
                    _ = spam_stop_rx.changed() => break,
                    _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                }
            }
        });
        // Let busy traffic start, then revoke tok1_rev in DB
        tokio::time::sleep(Duration::from_millis(250)).await;
        {
            let c = pool.get().await.unwrap();
            let th = crate::control::hash_token(&tok1_rev);
            c.execute("UPDATE memnos_control.api_tokens SET revoked = true WHERE token_hash = $1", &[&th])
                .await
                .unwrap();
        }
        let closed_promptly = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(chunk) = s_rev.next().await {
                if chunk.is_err() {
                    break;
                }
                let _ = &mut buf_rev;
            }
        })
        .await
        .is_ok();
        let _ = spam_stop_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), spam_handle).await;
        assert!(
            closed_promptly,
            "Test D (Must-Fix #1): revoked token must close live SSE stream within 2x heartbeat even under busy cross-principal broadcast load"
        );

        // Also test unregistering a session closes its scoped live SSE stream within heartbeat time
        reg(&ns1, "agy-ephemeral", "machine-m1", p1).await;
        let mut s_eph = client
            .get(format!("{}/wake/stream?machine_id=machine-m1&session=agy-ephemeral&cursor={}", base, cursor_after_b))
            .bearer_auth(&tok1)
            .send()
            .await
            .unwrap()
            .bytes_stream();
        Control::session_unregister(&pool, &ns1, "agy-ephemeral", p1)
            .await
            .unwrap();
        let eph_closed = tokio::time::timeout(Duration::from_secs(4), async {
            while let Some(chunk) = s_eph.next().await {
                if chunk.is_err() {
                    break;
                }
            }
        })
        .await
        .is_ok();
        assert!(eph_closed, "Test D: unregistered session must close live SSE stream within heartbeat time");

        // --- TEST F: 50 concurrent senders respect max_thread_hops=4 atomically ---
        env::set_var("MEMNOS_WAKE_MAX_HOPS", "4");
        reg(&ns1, "agy-conc", "machine-conc", p1).await;
        Control::channel_subscribe(&pool, &ns1, "agy-conc", p1, &["#conc-hop".into()], false, "", "")
            .await
            .unwrap();
        let mut conc_handles = Vec::with_capacity(50);
        for i in 0..50usize {
            let cl = client.clone();
            let b = base.clone();
            let t = tok1.clone();
            let n = ns1.clone();
            conc_handles.push(tokio::spawn(async move {
                cl.post(format!("{}/channel/publish", b))
                    .bearer_auth(&t)
                    .json(&json!({
                        "namespace": n,
                        "channel": "#conc-hop",
                        "sender_session": "claude-sender",
                        "intent": "task",
                        "content": format!("Concurrent ping {}", i),
                    }))
                    .send()
                    .await
                    .unwrap()
                    .status()
            }));
        }
        for h in conc_handles {
            assert_eq!(h.await.unwrap(), StatusCode::OK);
        }
        let conc_poll: Value = client
            .get(format!("{}/wake/poll?machine_id=machine-conc&session=agy-conc&cursor=0&timeout=0", base))
            .bearer_auth(&tok1)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let conc_events = conc_poll["events"].as_array().unwrap();
        assert_eq!(
            conc_events.len(),
            4,
            "Test F: 50 concurrent senders must emit exact max_thread_hops=4 wakes, got {}",
            conc_events.len()
        );
        env::set_var("MEMNOS_WAKE_MAX_HOPS", "100");

        // --- TEST G: 200 concurrent idle streams memory/RSS budget measurement ---
        let rss_before_mb = current_process_memory_mb().0.unwrap_or(0.0);
        let mut idle_streams = Vec::with_capacity(200);
        for _ in 0..200 {
            let resp = client
                .get(format!("{}/wake/stream?machine_id=machine-m2&cursor={}", base, cursor_after_b))
                .bearer_auth(&tok1)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            idle_streams.push(resp);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let rss_after_mb = current_process_memory_mb().0.unwrap_or(rss_before_mb);
        let delta_mb = (rss_after_mb - rss_before_mb).max(0.0);
        let kb_per_stream = (delta_mb * 1024.0) / 200.0;
        println!(
            "[Test G] 200 concurrent idle /wake/stream connections: RSS before={:.1} MB, after={:.1} MB, delta={:.2} MB ({:.1} KB/stream)",
            rss_before_mb, rss_after_mb, delta_mb, kb_per_stream
        );
        assert!(
            delta_mb < 64.0,
            "Test G: 200 idle streams exceeded 64 MB RSS delta ({:.2} MB)",
            delta_mb
        );
        drop(idle_streams);

        // --- TEST C: graceful reload/shutdown mid-stream emits `reconnect` & zero lost wakes after restart ---
        let _ = shutdown_tx.send(true);
        let mut saw_reconnect = false;
        let rec_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < rec_deadline {
            let rem_ms = rec_deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .as_millis()
                .max(1) as u64;
            match next_wake_event(&mut s_replay, &mut buf_r, rem_ms).await {
                Some((ev, _, _)) if ev == "reconnect" => {
                    saw_reconnect = true;
                    break;
                }
                Some(_) => continue, // Drain any buffered heartbeat frames emitted while Tests D/F/G ran
                None => break,
            }
        }
        assert!(saw_reconnect, "Test C: graceful shutdown must emit SSE reconnect event");
        drop(s_replay);
        let _ = tokio::time::timeout(Duration::from_secs(3), srv_handle).await;

        // Boot fresh server instance simulating rolling reload / server restart
        let (base2, shutdown_tx2, srv_handle2) =
            spawn_srv(pool.clone(), store.clone(), embedder.clone(), extractor.clone(), pg_dsn.clone()).await;
        let pub_after = client
            .post(format!("{}/channel/publish", base2))
            .bearer_auth(&tok1)
            .json(&json!({
                "namespace": ns1,
                "channel": "#payments-sync",
                "sender_session": "claude-sender",
                "intent": "task",
                "content": "Post-restart wake check",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(pub_after.status(), StatusCode::OK);
        let after_poll: Value = client
            .get(format!("{}/wake/poll?machine_id=machine-m1&session=agy-m1&cursor={}&timeout=0", base2, cursor_after_b))
            .bearer_auth(&tok1)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            after_poll["events"].as_array().unwrap().len(),
            1,
            "Test C: zero lost wakes across server reload/restart"
        );

        let _ = shutdown_tx2.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), srv_handle2).await;

        // Cleanup scratch rows/schema
        let c = pool.get().await.unwrap();
        let _ = c.execute("DELETE FROM memnos_control.wake_events WHERE namespace IN ($1,$2)", &[&ns1, &ns2]).await;
        let _ = Control::delete_namespace(&pool, &ns1, false).await;
        let _ = Control::delete_namespace(&pool, &ns2, false).await;
        c.batch_execute(&format!("DROP SCHEMA {} CASCADE", schema)).await.unwrap();
    }

    /// End-to-end PR B client test against live Axum server + PG16:
    /// 1) SSE wake delivery -> WakeBackend::ring -> POST /wake/ack ('rang') + metadata-only doorbell (Test I)
    /// 2) Headless session with no local terminal -> POST /wake/ack ('no_terminal') (Condition 3)
    /// 3) Graceful server reload (`event: reconnect`) + restart -> Last-Event-ID resume, 0 duplicates, 0 lost wakes
    /// 4) Proxy returning 502 on `/wake/stream` -> automatic `/wake/poll` fallback + `/wake/ack`
    #[tokio::test]
    #[ignore]
    async fn runtime_wake_daemon_client_sse_ack_and_poll_fallback() {
        use crate::wake_client::{
            run_http_wake_daemon, WakeBackend, WakeClientConfig, WakeDeliveryOutcome, WakeWireEvent,
        };
        use std::sync::Mutex as StdMutex;

        let Ok(pg_dsn) = env::var("MEMNOS_TEST_DSN") else {
            return;
        };
        let pool = crate::db::build_pool(&pg_dsn, 12).unwrap();
        Control::init(&pool).await.unwrap();
        let schema = format!("tenant_wake_cli_{}", std::process::id());
        let embedder = Arc::new(Embedder::synthetic_for_test(384, "test"));
        let extractor = Arc::new(Extractor::from_env(None));
        let store = Arc::new(
            BrainStore::new(pool.clone(), Some(&schema), embedder.clone(), extractor.clone())
                .unwrap(),
        );
        store.init_schema().await.unwrap();

        env::set_var("MEMNOS_WAKE_HEARTBEAT_SECS", "1");
        env::set_var("MEMNOS_WAKE_COOLDOWN_SECS", "0");
        env::set_var("MEMNOS_WAKE_MAX_PER_HOUR", "500");
        env::set_var("MEMNOS_WAKE_MAX_HOPS", "100");

        let suffix = format!(
            "{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        );
        let ns = format!("proj:wake-cli-{}", suffix);
        let p1 = Control::create_principal(&pool, &format!("wakecli-{}", suffix), "user")
            .await
            .unwrap();
        Control::create_namespace(&pool, &ns, Some(p1), None)
            .await
            .unwrap();
        Control::grant(&pool, p1, &ns, true, true).await.unwrap();
        let tok = Control::mint_token(&pool, p1, Some("wake-cli-tok"), None)
            .await
            .unwrap();

        for (name, mid) in [
            ("agy-m1", "laptop-cli-1"),
            ("agy-headless", "laptop-cli-1"),
            ("agy-busy", "laptop-cli-1"),
            ("claude-peer", "laptop-cli-1"),
        ] {
            Control::session_register(
                &pool,
                &ns,
                name,
                p1,
                &SessionOpts {
                    harness: "antigravity".into(),
                    machine_id: mid.into(),
                    channels: vec!["#payments-sync".into()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }

        let spawn_srv_on = |port: u16,
                            pool_c: deadpool_postgres::Pool,
                            store_c: Arc<BrainStore>,
                            emb_c: Arc<Embedder>,
                            ext_c: Arc<Extractor>,
                            dsn_c: String| async move {
            let (event_tx, _) = tokio::sync::broadcast::channel::<Value>(256);
            let (wake_tx, _) =
                tokio::sync::broadcast::channel::<crate::control::WakeStreamEvent>(256);
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            let state = AppState {
                port,
                pg_dsn: dsn_c,
                pool: pool_c,
                store: store_c,
                embedder: emb_c,
                extractor: ext_c,
                channel_notify: Arc::new(Notify::new()),
                event_tx,
                wake_tx,
                wake_streams_by_principal: Arc::new(Mutex::new(HashMap::new())),
                shutdown_rx,
                warm_proven: Arc::new(AtomicBool::new(true)),
                embed_configured: Arc::new(AtomicBool::new(true)),
                setup_reason: Arc::new(Mutex::new(String::new())),
                ns_cache: Arc::new(Mutex::new(None)),
                mcp_sessions: Arc::new(Mutex::new(HashMap::new())),
                mcp_semaphore: Arc::new(Semaphore::new(16)),
                spawner: crate::spawner::HeadlessSpawner::new(),
                copilot: crate::copilot::CopilotEngine::new(),
                slack: Default::default(),
                started_at: Instant::now(),
                last_activity_epoch_secs: Arc::new(AtomicU64::new(unix_epoch_secs())),
            };
            let app = Router::new()
                .route("/wake/stream", get(wake_stream_handler))
                .route("/wake/poll", get(wake_poll_handler))
                .route("/wake/ack", post(wake_ack_handler))
                .fallback(any(api_post_handler))
                .with_state(state);
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .unwrap();
            let addr = listener.local_addr().unwrap();
            let mut rx_stop = shutdown_tx.subscribe();
            let handle = tokio::spawn(async move {
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = rx_stop.changed().await;
                    })
                    .await;
            });
            (addr.port(), format!("http://{}", addr), shutdown_tx, handle)
        };

        struct RecordingBackend {
            calls: StdMutex<Vec<(WakeWireEvent, String, &'static str)>>,
            busy_remaining: StdMutex<u32>,
        }
        impl WakeBackend for RecordingBackend {
            fn name(&self) -> &'static str {
                "mock"
            }
            fn ring(
                &self,
                event: &WakeWireEvent,
                doorbell: &str,
                _sessions: &[Value],
                _local_machine_id: &str,
            ) -> WakeDeliveryOutcome {
                let out = if event.session == "agy-headless" {
                    WakeDeliveryOutcome::NoTerminal
                } else if event.session == "agy-busy" {
                    let mut rem = self.busy_remaining.lock().unwrap();
                    if *rem > 0 {
                        *rem -= 1;
                        WakeDeliveryOutcome::Busy
                    } else {
                        WakeDeliveryOutcome::Rang
                    }
                } else {
                    WakeDeliveryOutcome::Rang
                };
                self.calls
                    .lock()
                    .unwrap()
                    .push((event.clone(), doorbell.to_string(), out.as_str()));
                out
            }
        }

        let (srv_port, base, srv_stop1, srv_handle1) = spawn_srv_on(
            0,
            pool.clone(),
            store.clone(),
            embedder.clone(),
            extractor.clone(),
            pg_dsn.clone(),
        )
        .await;

        let backend = Arc::new(RecordingBackend {
            calls: StdMutex::new(Vec::new()),
            busy_remaining: StdMutex::new(2),
        });
        let (cli_stop_tx, cli_stop_rx) = tokio::sync::watch::channel(false);
        let mut cli_cfg = WakeClientConfig::new(base.clone(), tok.clone(), "laptop-cli-1".into());
        cli_cfg.namespace = Some(ns.clone());
        cli_cfg.heartbeat_timeout = Duration::from_secs(5);
        cli_cfg.min_backoff = Duration::from_millis(50);
        cli_cfg.max_backoff = Duration::from_millis(250);
        cli_cfg.busy_retry_interval = Duration::from_millis(80);
        cli_cfg.busy_retry_max_interval = Duration::from_millis(150);
        cli_cfg.busy_retry_max_age = Duration::from_secs(5);
        let backend_dyn: Arc<dyn WakeBackend> = backend.clone();
        let cli_handle = tokio::spawn(async move {
            let _ = run_http_wake_daemon(cli_cfg, backend_dyn, cli_stop_rx).await;
        });

        // Allow SSE connection to establish
        tokio::time::sleep(Duration::from_millis(250)).await;

        let http = reqwest::Client::new();
        let secret = "CLI_SECRET_DO_NOT_LEAK_44291";
        let pub1 = http
            .post(format!("{}/channel/publish", base))
            .bearer_auth(&tok)
            .json(&json!({
                "namespace": ns,
                "channel": "#payments-sync",
                "sender_session": "claude-peer",
                "intent": "review_request",
                "content": format!("Review PR ({})", secret),
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(pub1.status(), StatusCode::OK);

        // Wait until agy-m1 (rang), agy-headless (no_terminal), AND agy-busy (busy x2 -> rang on retry 3!) complete
        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        loop {
            let calls = backend.calls.lock().unwrap();
            let busy_rang = calls
                .iter()
                .any(|(e, _, out)| e.session == "agy-busy" && *out == "rang");
            let m1_rang = calls
                .iter()
                .any(|(e, _, out)| e.session == "agy-m1" && *out == "rang");
            let headless_nt = calls
                .iter()
                .any(|(e, _, out)| e.session == "agy-headless" && *out == "no_terminal");
            if busy_rang && m1_rang && headless_nt {
                break;
            }
            drop(calls);
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for SSE wake + busy-then-idle retry delivery"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Small settle so final POST /wake/ack commits
        tokio::time::sleep(Duration::from_millis(150)).await;

        let mut seen_event_ids_stage1 = HashSet::new();
        {
            let calls = backend.calls.lock().unwrap();
            let busy_calls: Vec<&str> = calls
                .iter()
                .filter(|(e, _, _)| e.session == "agy-busy")
                .map(|(_, _, out)| *out)
                .collect();
            assert_eq!(
                busy_calls,
                vec!["busy", "busy", "rang"],
                "Must-Fix #2: busy wake must be retried until terminal goes idle"
            );
            for (ev, doorbell, _) in calls.iter() {
                seen_event_ids_stage1.insert(ev.event_id);
                assert!(
                    !doorbell.contains(secret),
                    "Test I FAILED: doorbell contained secret message text: {doorbell}"
                );
                assert!(doorbell.contains("poll and process via memnos MCP"));
            }
            assert_eq!(seen_event_ids_stage1.len(), 3);
            let c = pool.get().await.unwrap();
            for (ev, _, _) in calls.iter() {
                let row = c
                    .query_one(
                        "SELECT outcome FROM memnos_control.wake_events WHERE id = $1",
                        &[&ev.event_id],
                    )
                    .await
                    .unwrap();
                let outcome: String = row.get(0);
                if ev.session == "agy-headless" {
                    assert_eq!(
                        outcome, "no_terminal",
                        "Condition 3: headless session must ack no_terminal"
                    );
                } else {
                    assert_eq!(outcome, "rang");
                }
            }
        }

        // 3) Graceful server reload (`event: reconnect`) + restart on SAME port -> Last-Event-ID resume
        let _ = srv_stop1.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), srv_handle1).await;
        let (_port2, base2, srv_stop2, srv_handle2) = spawn_srv_on(
            srv_port,
            pool.clone(),
            store.clone(),
            embedder.clone(),
            extractor.clone(),
            pg_dsn.clone(),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        let pub2 = http
            .post(format!("{}/inbox/send", base2))
            .bearer_auth(&tok)
            .json(&json!({
                "namespace": ns,
                "from_session": "claude-peer",
                "to_session": "agy-m1",
                "content": "Post-reload direct wake",
                "priority": "urgent",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(pub2.status(), StatusCode::OK);

        let deadline2 = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let uniq_now: HashSet<i64> = backend
                .calls
                .lock()
                .unwrap()
                .iter()
                .map(|(e, _, _)| e.event_id)
                .collect();
            if uniq_now.len() >= 4 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline2,
                "timed out waiting for post-restart SSE wake delivery"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        {
            let calls = backend.calls.lock().unwrap();
            // 1 agy-m1 + 1 agy-headless + 3 agy-busy attempts (busy, busy, rang) + 1 post-restart agy-m1 = 6 calls, 4 unique event IDs
            assert_eq!(calls.len(), 6, "zero duplicate wakes across server reload");
            let uniq_ids: HashSet<i64> = calls.iter().map(|(e, _, _)| e.event_id).collect();
            assert_eq!(uniq_ids.len(), 4);
        }

        let _ = cli_stop_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), cli_handle).await;

        // 4) Proxy returning 502 on `/wake/stream` -> automatic `/wake/poll` fallback + `/wake/ack`
        let upstream_base = base2.clone();
        let proxy_client = reqwest::Client::new();
        let proxy_app = Router::new()
            .route(
                "/wake/stream",
                get(|| async { (StatusCode::BAD_GATEWAY, "proxy blocks sse") }),
            )
            .fallback(any(move |req: axum::http::Request<axum::body::Body>| {
                let up = upstream_base.clone();
                let cl = proxy_client.clone();
                async move {
                    let method = req.method().clone();
                    let pq = req
                        .uri()
                        .path_and_query()
                        .map(|x| x.as_str().to_string())
                        .unwrap_or_else(|| "/".to_string());
                    let auth = req
                        .headers()
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    let ct = req
                        .headers()
                        .get(axum::http::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    let body = axum::body::to_bytes(req.into_body(), 1024 * 1024)
                        .await
                        .unwrap_or_default();
                    let mut rb = cl.request(method, format!("{}{}", up, pq)).body(body.to_vec());
                    if let Some(a) = auth {
                        rb = rb.header("Authorization", a);
                    }
                    if let Some(c) = ct {
                        rb = rb.header("Content-Type", c);
                    }
                    let resp = rb.send().await.unwrap();
                    let status = resp.status();
                    let bytes = resp.bytes().await.unwrap_or_default();
                    (status, bytes)
                }
            }));
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_base = format!("http://{}", proxy_listener.local_addr().unwrap());
        let (proxy_stop_tx, mut proxy_stop_rx) = tokio::sync::watch::channel(false);
        let proxy_handle = tokio::spawn(async move {
            let _ = axum::serve(proxy_listener, proxy_app)
                .with_graceful_shutdown(async move {
                    let _ = proxy_stop_rx.changed().await;
                })
                .await;
        });

        let last_seen_id = backend
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|(e, _, _)| e.event_id)
            .max()
            .unwrap_or(0);
        let fallback_backend = Arc::new(RecordingBackend {
            calls: StdMutex::new(Vec::new()),
            busy_remaining: StdMutex::new(0),
        });
        let (fb_stop_tx, fb_stop_rx) = tokio::sync::watch::channel(false);
        let mut fb_cfg = WakeClientConfig::new(proxy_base, tok.clone(), "laptop-cli-1".into());
        fb_cfg.namespace = Some(ns.clone());
        fb_cfg.initial_cursor = last_seen_id;
        fb_cfg.poll_fallback_threshold = 2;
        fb_cfg.poll_timeout_secs = 2;
        fb_cfg.min_backoff = Duration::from_millis(30);
        fb_cfg.max_backoff = Duration::from_millis(80);
        let fb_dyn: Arc<dyn WakeBackend> = fallback_backend.clone();
        let fb_handle = tokio::spawn(async move {
            let _ = run_http_wake_daemon(fb_cfg, fb_dyn, fb_stop_rx).await;
        });

        // Publish a direct message while SSE is 502-blocked; `/wake/poll` fallback must pick it up & ack
        let pub3 = http
            .post(format!("{}/inbox/send", base2))
            .bearer_auth(&tok)
            .json(&json!({
                "namespace": ns,
                "from_session": "claude-peer",
                "to_session": "agy-m1",
                "content": "Delivered over /wake/poll fallback",
                "priority": "urgent",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(pub3.status(), StatusCode::OK);

        let deadline3 = tokio::time::Instant::now() + Duration::from_secs(6);
        loop {
            if !fallback_backend.calls.lock().unwrap().is_empty() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline3,
                "timed out waiting for /wake/poll fallback delivery"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        {
            let calls = fallback_backend.calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            let ev_id = calls[0].0.event_id;
            let c = pool.get().await.unwrap();
            let outcome: String = c
                .query_one(
                    "SELECT outcome FROM memnos_control.wake_events WHERE id = $1",
                    &[&ev_id],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(outcome, "rang", "/wake/poll fallback must persist ack outcome");
        }

        let _ = fb_stop_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), fb_handle).await;
        let _ = proxy_stop_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), proxy_handle).await;
        let _ = srv_stop2.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), srv_handle2).await;

        let c = pool.get().await.unwrap();
        let _ = c
            .execute(
                "DELETE FROM memnos_control.wake_events WHERE namespace = $1",
                &[&ns],
            )
            .await;
        let _ = Control::delete_namespace(&pool, &ns, false).await;
        c.batch_execute(&format!("DROP SCHEMA {} CASCADE", schema))
            .await
            .unwrap();
    }

    #[test]
    fn optimize_window_matching_and_midnight_wrap() {
        assert!(is_within_optimize_window(None, 14, 30));
        assert!(is_within_optimize_window(Some(""), 14, 30));
        // Standard off-peak window 02:00-05:00
        assert!(is_within_optimize_window(Some("02:00-05:00"), 2, 0));
        assert!(is_within_optimize_window(Some("02:00-05:00"), 4, 59));
        assert!(!is_within_optimize_window(Some("02:00-05:00"), 5, 0));
        assert!(!is_within_optimize_window(Some("02:00-05:00"), 1, 59));
        // Midnight-wrapping window 23:00-04:00
        assert!(is_within_optimize_window(Some("23:00-04:00"), 23, 30));
        assert!(is_within_optimize_window(Some("23:00-04:00"), 0, 15));
        assert!(is_within_optimize_window(Some("23:00-04:00"), 3, 59));
        assert!(!is_within_optimize_window(Some("23:00-04:00"), 4, 0));
        assert!(!is_within_optimize_window(Some("23:00-04:00"), 12, 0));
        // Malformed windows fail closed (never accidentally run outside window)
        assert!(!is_within_optimize_window(Some("bad-window"), 3, 0));
        assert!(!is_within_optimize_window(Some("25:00-05:00"), 3, 0));
    }

    /// PR #255 Finding (3) negative test: background optimizer MUST abort before any destructive
    /// mutation when the verified backup step fails, leaving all candidate rows untouched.
    #[tokio::test]
    #[ignore]
    async fn runtime_background_optimizer_aborts_when_backup_fails() {
        let Ok(pg_dsn) = env::var("MEMNOS_TEST_DSN") else {
            return;
        };
        let pool = crate::db::build_pool(&pg_dsn, 4).unwrap();
        let schema = format!("tenant_bg_opt_guard_{}", std::process::id());
        let emb = Arc::new(Embedder::synthetic_for_test(384, "test"));
        let ext = Arc::new(Extractor::from_env(None));
        let st = BrainStore::new(pool.clone(), Some(&schema), emb, ext).unwrap();
        st.init_schema().await.unwrap();

        let ns = "proj:bg-opt-guard";
        let c = pool.get().await.unwrap();
        let mut v = vec![0.0f32; 384];
        v[0] = 1.0;
        let v_lit = format!("[{}]", v.iter().map(|x| format!("{x:.6}")).collect::<Vec<_>>().join(","));
        let v_lit_str = v_lit.as_str();
        c.execute(
            &format!(
                "INSERT INTO {schema}.semantic(namespace, kind, statement, subject_entity, predicate, object, source_speaker, created_at, salience, restatements, embedding)
                 VALUES
                   ($1, 'fact', 'AcmeApp uses Postgres 16.', 'AcmeApp', 'uses', 'Postgres 16', 'user', now() - interval '2 days', 0.5, 0, $2::text::vector(384)),
                   ($1, 'fact', 'AcmeApp uses Postgres 16.', 'AcmeApp', 'uses', 'Postgres 16', 'user', now() - interval '1 day', 0.5, 0, $2::text::vector(384))"
            ),
            &[&ns, &v_lit_str],
        )
        .await
        .unwrap();
        drop(c);

        let opts = crate::store::OptimizeOpts {
            dry_run: false,
            batch_limit: 50,
            cold_days: 90,
            chatter_min_age_days: 7,
            duplicate_cos_dist: 0.04,
            run_graph_and_episodes: false,
            run_vacuum: false,
        };
        let err = run_background_optimize_pass(&st, Some(ns), &opts, None, || async {
            Err("simulated pg_dump failure".to_string())
        })
        .await
        .unwrap_err();
        assert!(
            err.contains("verified backup failed"),
            "expected backup-failure abort, got: {err}"
        );

        // Candidate row MUST remain live and untouched
        let conn = pool.get().await.unwrap();
        let live_n: i64 = conn
            .query_one(
                &format!("SELECT count(*)::bigint AS n FROM {schema}.semantic WHERE namespace=$1 AND expired_at IS NULL"),
                &[&ns],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(live_n, 2, "failed background backup must leave DB completely untouched");

        conn.batch_execute(&format!("DROP SCHEMA {} CASCADE", schema)).await.unwrap();
    }

    /// Slack setup is admin-only, and even the admin never gets a token back.
    #[tokio::test]
    async fn slack_workspace_api_is_admin_only() {
        let Ok(pg_dsn) = env::var("MEMNOS_TEST_DSN") else {
            return;
        };
        let pool = crate::db::build_pool(&pg_dsn, 4).unwrap();
        Control::init(&pool).await.unwrap();
        let id = std::process::id();
        let (mut tokens, mut pids) = (vec![], vec![]);
        for (name, kind) in [("slack-test-admin", "admin"), ("slack-test-agent", "agent")] {
            let pid = Control::create_principal(&pool, &format!("{name}-{id}"), kind).await.unwrap();
            tokens.push(Control::mint_token(&pool, pid, None, Some(1)).await.unwrap());
            pids.push(pid);
        }
        let reader = Control::create_principal(&pool, &format!("slack-test-reader-{id}"), "agent").await.unwrap();
        Control::grant(&pool, reader, "*", true, false).await.unwrap();
        tokens.push(Control::mint_token(&pool, reader, None, Some(1)).await.unwrap());
        pids.push(reader);
        // A stored token must never come back out of `status`.
        env::set_var("MEMNOS_SECRET_KEY", crate::vault::Vault::keygen());
        let c = pool.get().await.unwrap();
        crate::vault::Vault::set(&c, crate::slack::BOT_TOKEN_SECRET, "xoxb-FAKE-stored", None).await.unwrap();
        let db = pool.clone();
        let emb = Arc::new(Embedder::synthetic_for_test(384, "test"));
        let ext = Arc::new(Extractor::from_env(None));
        let store = Arc::new(BrainStore::new(pool.clone(), None, emb.clone(), ext.clone()).unwrap());
        let (event_tx, _) = tokio::sync::broadcast::channel::<Value>(8);
        let (wake_tx, _) = tokio::sync::broadcast::channel::<crate::control::WakeStreamEvent>(8);
        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let state = AppState {
            port: 0,
            pg_dsn: String::new(),
            pool,
            store,
            embedder: emb,
            extractor: ext,
            channel_notify: Arc::new(Notify::new()),
            event_tx,
            wake_tx,
            wake_streams_by_principal: Arc::new(Mutex::new(HashMap::new())),
            shutdown_rx,
            warm_proven: Arc::new(AtomicBool::new(true)),
            embed_configured: Arc::new(AtomicBool::new(true)),
            setup_reason: Arc::new(Mutex::new(String::new())),
            ns_cache: Arc::new(Mutex::new(None)),
            mcp_sessions: Arc::new(Mutex::new(HashMap::new())),
            mcp_semaphore: Arc::new(Semaphore::new(4)),
            spawner: crate::spawner::HeadlessSpawner::new(),
            copilot: crate::copilot::CopilotEngine::new(),
            slack: Default::default(),
            started_at: Instant::now(),
            last_activity_epoch_secs: Arc::new(AtomicU64::new(unix_epoch_secs())),
        };
        let app = Router::new()
            .route("/workspace/api/*sub", any(workspace_api_handler))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/workspace/api/slack", listener.local_addr().unwrap());
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = reqwest::Client::new();
        for (method, path) in [
            (reqwest::Method::GET, "status"),
            (reqwest::Method::GET, "discover"),
            (reqwest::Method::POST, "configure"),
            (reqwest::Method::POST, "start"),
            (reqwest::Method::POST, "stop"),
            (reqwest::Method::POST, "disconnect"),
            (reqwest::Method::POST, "oauth/start"),
            (reqwest::Method::GET, "oauth/poll"),
            (reqwest::Method::POST, "oauth/cancel"),
            (reqwest::Method::POST, "oauth/complete"),
            (reqwest::Method::POST, "sync-channels"),
        ] {
            let r = client
                .request(method, format!("{base}/{path}"))
                .bearer_auth(&tokens[1])
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), reqwest::StatusCode::FORBIDDEN, "{path}");
        }
        for (method, path) in [(reqwest::Method::GET, "status"), (reqwest::Method::POST, "configure")] {
            let r = client.request(method, format!("{base}/{path}")).bearer_auth(&tokens[2]).send().await.unwrap();
            assert_eq!(r.status(), reqwest::StatusCode::FORBIDDEN, "read-only admin: {path}");
        }
        let r = client.get(format!("{base}/status")).bearer_auth(&tokens[0]).send().await.unwrap();
        assert_eq!(r.status(), reqwest::StatusCode::OK);
        let body = r.text().await.unwrap();
        assert!(body.contains("\"has_bot_token\":true") && !body.contains("xoxb-FAKE"), "{body}");
        crate::vault::Vault::delete(&c, crate::slack::BOT_TOKEN_SECRET).await.unwrap();
        for pid in pids {
            Control::delete_principal(&db, pid, 0).await.unwrap();
        }
        srv.abort();
    }

    #[tokio::test]
    async fn mcp_http_query_profile_resolution_and_validation() {
        let prev_profile = env::var_os("MEMNOS_MCP_PROFILE");
        env::remove_var("MEMNOS_MCP_PROFILE");

        // Lazy pool (never opens a PG connection on GET /mcp or invalid ?profile= 400s)
        let pool = crate::db::build_pool("postgresql://memnos:ci@127.0.0.1:1/memnos", 1).unwrap();
        let emb = Arc::new(Embedder::synthetic_for_test(384, "test"));
        let ext = Arc::new(Extractor::from_env(None));
        let store = Arc::new(BrainStore::new(pool.clone(), None, emb.clone(), ext.clone()).unwrap());
        let (event_tx, _) = tokio::sync::broadcast::channel::<Value>(8);
        let (wake_tx, _) = tokio::sync::broadcast::channel::<crate::control::WakeStreamEvent>(8);
        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let state = AppState {
            port: 0,
            pg_dsn: String::new(),
            pool,
            store,
            embedder: emb,
            extractor: ext,
            channel_notify: Arc::new(Notify::new()),
            event_tx,
            wake_tx,
            wake_streams_by_principal: Arc::new(Mutex::new(HashMap::new())),
            shutdown_rx,
            warm_proven: Arc::new(AtomicBool::new(true)),
            embed_configured: Arc::new(AtomicBool::new(true)),
            setup_reason: Arc::new(Mutex::new(String::new())),
            ns_cache: Arc::new(Mutex::new(None)),
            mcp_sessions: Arc::new(Mutex::new(HashMap::new())),
            mcp_semaphore: Arc::new(Semaphore::new(4)),
            spawner: crate::spawner::HeadlessSpawner::new(),
            copilot: crate::copilot::CopilotEngine::new(),
            slack: Default::default(),
            started_at: Instant::now(),
            last_activity_epoch_secs: Arc::new(AtomicU64::new(unix_epoch_secs())),
        };
        let app = Router::new()
            .route("/mcp", any(mcp_http_handler))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();
        let base = format!("http://{}", addr);

        // Bare GET /mcp defaults to "full"
        let r_default = client.get(format!("{}/mcp", base)).send().await.unwrap();
        assert_eq!(r_default.status(), StatusCode::OK);
        let body_default: Value = r_default.json().await.unwrap();
        assert_eq!(body_default["profile"], "full");

        // ?profile=core and ?profile=collab resolve cleanly
        for p in ["core", "collab", "full"] {
            let r = client
                .get(format!("{}/mcp?profile={}", base, p))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
            let body: Value = r.json().await.unwrap();
            assert_eq!(body["profile"], p);
        }

        // Unknown ?profile= returns 400 on both GET and POST (hard error, never silent fallback)
        let r_bad_get = client
            .get(format!("{}/mcp?profile=bogus", base))
            .send()
            .await
            .unwrap();
        assert_eq!(r_bad_get.status(), StatusCode::BAD_REQUEST);
        let bad_body: Value = r_bad_get.json().await.unwrap();
        assert!(bad_body["error"]
            .as_str()
            .unwrap_or("")
            .contains("unknown MCP profile"));

        let r_bad_post = client
            .post(format!("{}/mcp?profile=bogus", base))
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r_bad_post.status(), StatusCode::BAD_REQUEST);

        // DELETE session teardown succeeds cleanly even with invalid query profile
        let r_del = client
            .delete(format!("{}/mcp?profile=bogus", base))
            .send()
            .await
            .unwrap();
        assert_eq!(r_del.status(), StatusCode::NO_CONTENT);

        srv.abort();
        match prev_profile {
            Some(v) => env::set_var("MEMNOS_MCP_PROFILE", v),
            None => env::remove_var("MEMNOS_MCP_PROFILE"),
        }
    }
}
