//! Native Desktop Workspace Launcher & Bundle Installer (`memnos app` / `MEMNOS.app`).
//!
//! Launches the single-process native `memnos-desktop` workspace application and builds
//! the macOS `MEMNOS.app` bundle (with Retina `AppIcon.icns`) without any browser or WebView
//! dependencies in `memnos`.

use crate::agent_setup::{
    canonical_agent_name, detect_installed_agents, inspect_installed_agent_wiring,
    memnos_cli_available, run_agent_setup_with_profile, SUPPORTED_AGENTS,
};
use crate::config::{
    config_dir, home_dir, load_config, server_port, session_token, Config, BUILD_SHA, VERSION,
};
use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct DesktopPrefs {
    #[serde(default)]
    pub remote_url: String,
    #[serde(default)]
    pub remote_token: String,
    #[serde(default)]
    pub last_mode_remote: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppTarget {
    pub url: String,
    pub token: String,
    pub explicit_url: bool,
}

pub fn load_desktop_prefs() -> Option<DesktopPrefs> {
    let path = config_dir().join("desktop_prefs.json");
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<DesktopPrefs>(&raw).ok()
}

// ---- Desktop IPC: runs on the user's machine, never on the MEMNOS server ----

fn harness_label(id: &str) -> &str {
    match id {
        "claude-code" => "Claude Code",
        "antigravity" => "Antigravity",
        "cursor" => "Cursor",
        "codex" => "Codex",
        "windsurf" => "Windsurf",
        "gemini-cli" => "Gemini CLI",
        "claude-desktop" => "Claude Desktop",
        "zed" => "Zed",
        "omnigent" => "Omnigent",
        "hermes" => "Hermes",
        "openclaw" => "OpenClaw",
        other => other,
    }
}

pub fn harnesses_scan() -> Value {
    let (detected, unwired) = inspect_installed_agent_wiring();
    let harnesses: Vec<Value> = SUPPORTED_AGENTS
        .iter()
        .map(|&id| {
            let installed = detected.contains(&id);
            json!({
                "id": id,
                "label": harness_label(id),
                "installed": installed,
                "wired": installed && !unwired.contains(&id),
            })
        })
        .collect();
    json!({ "cli_in_path": memnos_cli_available(), "harnesses": harnesses })
}

#[derive(Debug, Default, Deserialize)]
struct WireRequest {
    #[serde(default)]
    targets: Vec<String>,
    url: Option<String>,
    token: Option<String>,
    namespace: Option<String>,
}

/// These values are written into shell hook commands, so only a safe alphabet is accepted.
fn checked(value: Option<String>, what: &str, extra: &str) -> Result<Option<String>, String> {
    let Some(v) = value.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if v.chars()
        .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
    {
        Ok(Some(v))
    } else {
        Err(format!("{} contains unsupported characters", what))
    }
}

fn wire_config(mut cfg: Config, req: &WireRequest) -> Result<Config, String> {
    let url = checked(req.url.clone(), "server URL", ":/.-_[]")?;
    let token = checked(req.token.clone(), "token", "._-")?;
    let Some(url) = url else { return Ok(cfg) };
    let url = url.trim_end_matches('/').to_string();
    if !url::Url::parse(&url).is_ok_and(|u| matches!(u.scheme(), "http" | "https")) {
        return Err("server URL must be http(s)".to_string());
    }
    // Local servers keep the config's own agent token rather than the UI's (admin) token,
    // unless the config has none.
    if !is_loopback_url(&url) || session_token(&cfg).is_empty() {
        cfg.token_override = Some(token.ok_or("an access token is required for this server")?);
    }
    cfg.url_override = Some(url);
    Ok(cfg)
}

fn harnesses_wire(payload: &Value) -> Result<Value, String> {
    let req: WireRequest = serde_json::from_value(payload.clone()).map_err(|e| e.to_string())?;
    let namespace = checked(req.namespace.clone(), "namespace", ":_./-")?;
    let cfg = wire_config(load_config(), &req)?;
    let detected = detect_installed_agents();
    let mut results = Vec::new();
    for target in &req.targets {
        let outcome = match canonical_agent_name(target).filter(|n| detected.contains(n)) {
            Some(name) => run_agent_setup_with_profile(
                name,
                namespace.as_deref(),
                None,
                None,
                true,
                None,
                &cfg,
            ),
            None => Err("not detected on this machine".to_string()),
        };
        results.push(json!({ "id": target, "ok": outcome.is_ok(), "error": outcome.err() }));
    }
    let mut out = harnesses_scan();
    out["results"] = Value::Array(results);
    Ok(out)
}

/// A Local connect only flips the mode, so the saved remote server survives the round trip.
fn merge_desktop_prefs(old: DesktopPrefs, new: DesktopPrefs) -> DesktopPrefs {
    if new.last_mode_remote {
        new
    } else {
        DesktopPrefs {
            last_mode_remote: false,
            ..old
        }
    }
}

fn write_private_file(path: &Path, body: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let _ = fs::remove_file(&tmp);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(&tmp)?.write_all(body.as_bytes())?;
    fs::rename(&tmp, path)
}

fn save_desktop_prefs(payload: &Value) -> Result<Value, String> {
    let new: DesktopPrefs = serde_json::from_value(payload.clone()).map_err(|e| e.to_string())?;
    let merged = merge_desktop_prefs(load_desktop_prefs().unwrap_or_default(), new);
    let body = serde_json::to_string_pretty(&merged).map_err(|e| e.to_string())?;
    write_private_file(&config_dir().join("desktop_prefs.json"), &body)
        .map_err(|e| e.to_string())?;
    Ok(json!({ "ok": true }))
}

// ---- Updates: keep the `memnos` CLI and the desktop app on the same version ----

fn parse_semver_tuple(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next().unwrap_or(trimmed);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    Some((major, minor, patch))
}

pub fn semver_gt(candidate: &str, current: &str) -> bool {
    match (parse_semver_tuple(candidate), parse_semver_tuple(current)) {
        (Some(c), Some(cur)) => c > cur,
        _ => false,
    }
}

pub fn fetch_latest_published_version() -> Option<String> {
    if let Ok(explicit) = env::var("MEMNOS_VERSION") {
        let clean = explicit.trim().trim_start_matches(['v', 'V']).to_string();
        if !clean.is_empty() {
            return Some(clean);
        }
    }
    let repo = env::var("MEMNOS_GITHUB_REPO").unwrap_or_else(|_| "thameema/memnos".to_string());
    let gh_api = format!("https://api.github.com/repos/{}/releases/latest", repo);
    if let Ok(r) = ureq::get(&gh_api)
        .set("User-Agent", "memnos-cli")
        .set("Accept", "application/vnd.github+json")
        .timeout(std::time::Duration::from_secs(4))
        .call()
    {
        if let Ok(v) = r.into_json::<Value>() {
            if let Some(tag) = v.get("tag_name").and_then(|s| s.as_str()) {
                let clean = tag.trim().trim_start_matches(['v', 'V']).to_string();
                if !clean.is_empty() {
                    return Some(clean);
                }
            }
        }
    }
    if let Ok(r) = ureq::get("https://pypi.org/pypi/memnos/json")
        .timeout(std::time::Duration::from_secs(4))
        .call()
    {
        if let Ok(v) = r.into_json::<Value>() {
            if let Some(latest) = v
                .get("info")
                .and_then(|i| i.get("version"))
                .and_then(|s| s.as_str())
            {
                let clean = latest.trim().trim_start_matches(['v', 'V']).to_string();
                if !clean.is_empty() {
                    return Some(clean);
                }
            }
        }
    }
    None
}

const UPDATE_CACHE_SECS: u64 = 6 * 60 * 60;

#[derive(Debug, Default, Deserialize, Serialize)]
struct UpdateCache {
    checked_at: u64,
    latest: String,
}

/// The CLI the user actually runs; the copy inside an app bundle is only the last resort.
pub(crate) fn installed_cli() -> Option<PathBuf> {
    let name = if cfg!(windows) { "memnos.exe" } else { "memnos" };
    let home = home_dir();
    let mut dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|p| env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.push(home.join(".local").join("bin"));
    #[cfg(unix)]
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    #[cfg(windows)]
    if let Ok(local) = env::var("LOCALAPPDATA") {
        dirs.push(PathBuf::from(local).join("Memnos").join("bin"));
    }
    dirs.push(home.join(".memnos").join("bin"));
    if let Some(dir) = env::current_exe().ok().as_deref().and_then(Path::parent) {
        dirs.push(dir.to_path_buf());
    }
    first_cli(dirs, name)
}

/// A copy inside an app bundle only wins when nothing else exists.
fn first_cli(dirs: Vec<PathBuf>, name: &str) -> Option<PathBuf> {
    let found: Vec<PathBuf> = dirs
        .into_iter()
        .map(|d| d.join(name))
        .filter(|p| p.is_file())
        .collect();
    let bundled = |p: &&PathBuf| p.to_string_lossy().contains(".app/");
    found.iter().find(|p| !bundled(p)).or(found.first()).cloned()
}

fn cli_version(cli: &Path) -> Option<String> {
    let out = Command::new(cli).arg("--version").output().ok()?;
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .find(|w| parse_semver_tuple(w).is_some())
        .map(|w| w.trim_start_matches(['v', 'V']).to_string())
}

fn latest_version_cached() -> Option<String> {
    let path = config_dir().join("update_check.json");
    let cache: UpdateCache = fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if !cache.latest.is_empty() && now.saturating_sub(cache.checked_at) < UPDATE_CACHE_SECS {
        return Some(cache.latest);
    }
    // Offline: fall back to the stale answer and try again next launch.
    let Some(latest) = fetch_latest_published_version() else {
        return Some(cache.latest).filter(|l| !l.is_empty());
    };
    let fresh = UpdateCache {
        checked_at: now,
        latest: latest.clone(),
    };
    if let Ok(body) = serde_json::to_string(&fresh) {
        let _ = write_private_file(&path, &body);
    }
    Some(latest)
}

fn update_status(current: &str, cli: Option<&str>, latest: Option<&str>) -> Value {
    let newer = latest.is_some_and(|l| {
        semver_gt(l, current) || cli.is_some_and(|c| semver_gt(l, c))
    });
    json!({
        "current_version": current,
        "cli_version": cli,
        "latest_version": latest,
        "update_available": newer,
        "cli_mismatch": cli.is_some_and(|c| c != current),
    })
}

pub fn check_update() -> Value {
    let cli = installed_cli().as_deref().and_then(cli_version);
    update_status(VERSION, cli.as_deref(), latest_version_cached().as_deref())
}

#[derive(Debug, PartialEq)]
enum UpdateStep {
    Upgrade,
    InstallApp,
    Nothing,
}

fn plan_update(current: &str, cli: &str, latest: Option<&str>) -> UpdateStep {
    if latest.is_some_and(|l| semver_gt(l, cli)) || semver_gt(current, cli) {
        UpdateStep::Upgrade
    } else if semver_gt(cli, current) {
        UpdateStep::InstallApp
    } else {
        UpdateStep::Nothing
    }
}

/// Output goes to a file, not a pipe: on macOS `upgrade` closes this app while it is still running.
fn run_logged(cli: &Path, args: &[&str]) -> Result<(), String> {
    let log = config_dir().join("update.log");
    fs::create_dir_all(config_dir()).map_err(|e| e.to_string())?;
    let out = fs::File::create(&log).map_err(|e| e.to_string())?;
    let err = out.try_clone().map_err(|e| e.to_string())?;
    let ok = Command::new(cli)
        .args(args)
        .env("MEMNOS_SKIP_AUTO_WIRE", "1")
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .status()
        .map_err(|e| e.to_string())?
        .success();
    if ok {
        Ok(())
    } else {
        Err(format!("update failed, details in {}", log.display()))
    }
}

/// Reopen the app bundle once this process has exited. Returns false when not running from one.
fn relaunch_app_bundle() -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    let Some(bundle) = env::current_exe().ok().and_then(|exe| {
        exe.ancestors()
            .find(|a| a.extension().is_some_and(|x| x == "app"))
            .map(Path::to_path_buf)
    }) else {
        return false;
    };
    let spawned = Command::new("/bin/sh")
        .args(["-c", "sleep 1; open -n \"$0\""])
        .arg(bundle)
        .spawn()
        .is_ok();
    if spawned {
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(500));
            std::process::exit(0);
        });
    }
    spawned
}

fn desktop_version_ok(found: Option<&str>, expected: &str) -> Result<(), String> {
    match found {
        Some(v) if v == expected => Ok(()),
        _ => Err(format!(
            "the desktop app is {} but the command line is v{}; reinstall MEMNOS to update the desktop app",
            found.map_or_else(|| "missing".to_string(), |v| format!("v{}", v)),
            expected
        )),
    }
}

/// Outside macOS nothing rebuilds the app, so check what actually sits beside the CLI.
fn verify_desktop_beside(cli: &Path) -> Result<(), String> {
    if cfg!(target_os = "macos") {
        return Ok(());
    }
    let cli = fs::canonicalize(cli).unwrap_or_else(|_| cli.to_path_buf());
    let name = if cfg!(windows) { "memnos-desktop.exe" } else { "memnos-desktop" };
    let expected = cli_version(&cli).ok_or("could not read the `memnos` version")?;
    desktop_version_ok(cli_version(&cli.with_file_name(name)).as_deref(), &expected)
}

fn run_update() -> Result<Value, String> {
    let cli = installed_cli().ok_or("the `memnos` command was not found")?;
    let have = cli_version(&cli).ok_or("could not read the `memnos` version")?;
    match plan_update(VERSION, &have, latest_version_cached().as_deref()) {
        UpdateStep::Upgrade => run_logged(&cli, &["upgrade"])?,
        UpdateStep::InstallApp => run_logged(&cli, &["app", "--install"])?,
        UpdateStep::Nothing => return Ok(json!({ "message": "Already up to date." })),
    }
    verify_desktop_beside(&cli)?;
    let message = if relaunch_app_bundle() {
        "Updated. Restarting…"
    } else {
        "Updated. Quit and reopen MEMNOS to finish."
    };
    Ok(json!({ "message": message }))
}

/// Single dispatcher shared by the native webview bridge and the Linux loopback routes.
pub fn desktop_ipc(action: &str, payload: &Value) -> Value {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // Reads stay lock-free so a slow update check never stalls the harness list.
    let _guard = matches!(action, "harnesses_wire" | "save_desktop_prefs" | "run_update")
        .then(|| LOCK.lock().unwrap_or_else(|e| e.into_inner()));
    let out = match action {
        "harnesses_scan" => Ok(harnesses_scan()),
        "harnesses_wire" => harnesses_wire(payload),
        "save_desktop_prefs" => save_desktop_prefs(payload),
        "check_update" => Ok(check_update()),
        "run_update" => run_update(),
        "open_external_url" => open_external_url(payload),
        _ => Err("unknown desktop action".to_string()),
    };
    out.unwrap_or_else(|e| json!({ "error": e }))
}

/// The project's site and repository. The path is checked after parsing, so dot segments
/// (`..`, `%2e%2e`) cannot climb out of the repository.
fn project_url(url: &str) -> bool {
    let under = |base: &str| url.strip_prefix(base).is_some_and(|r| r.is_empty() || r.starts_with('/'));
    let lower = url.to_ascii_lowercase();
    // Encoded dots and separators could be decoded further down the line.
    !["%2e", "%2f", "%5c"].iter().any(|e| lower.contains(e))
        && (under("https://memnos.net")
            || (under("https://github.com/thameema/memnos")
                && url::Url::parse(url).is_ok_and(|u| {
                    u.path() == "/thameema/memnos" || u.path().starts_with("/thameema/memnos/")
                })))
}

/// Only Slack's own site, the Slack relay's sign-in page and the project's pages, and only URL
/// characters: the value comes from the web view. `relay` is an explicitly configured self-hosted relay.
fn allowed_external_url(url: &str, relay: Option<&str>) -> bool {
    let own = relay.and_then(|r| url::Url::parse(r).ok()).filter(|r| {
        r.scheme() == "https"
            || (r.scheme() == "http" && matches!(r.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")))
    });
    let own = own.map(|r| format!("{}/oauth/start?", r.origin().ascii_serialization()));
    // The configured prefix is trusted as is (an IPv6 host has brackets); the rest is checked.
    let rest = own.as_deref().and_then(|p| url.strip_prefix(p));
    url.len() <= 8000
        && (project_url(url)
            || url.starts_with("https://api.slack.com/")
            || url.starts_with(&format!("{}/oauth/start?", crate::slack::DEFAULT_RELAY_URL))
            || rest.is_some())
        && rest.unwrap_or(url).bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~:/?#=&%+".contains(&b))
}

fn open_external_url(payload: &Value) -> Result<Value, String> {
    let url = payload["url"].as_str().unwrap_or("");
    if !allowed_external_url(url, std::env::var(crate::slack::RELAY_URL_ENV).ok().as_deref()) {
        return Err("that link is not allowed".to_string());
    }
    // One argument, never a shell.
    #[cfg(target_os = "macos")]
    let mut cmd = Command::new("open");
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut cmd = Command::new("xdg-open");
    let mut child = cmd.arg(url).spawn().map_err(|e| format!("could not open the browser: {e}"))?;
    std::thread::spawn(move || child.wait());
    Ok(json!({ "ok": true }))
}

// ---- Loopback studio (Linux): same UI and IPC over 127.0.0.1 ----

pub struct Studio {
    pub port: u16,
    /// One-time launch key: it is visible in the browser's process arguments.
    pub ticket: std::sync::Mutex<Option<String>>,
    pub session: String,
    pub nonce: String,
    pub boot_js: String,
    pub html: &'static [u8],
    pub css: &'static [u8],
    pub js: &'static [u8],
    pub cli: &'static [u8],
}

pub const STUDIO_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self' data:; connect-src 'self' http: https: ws: wss:; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

fn reply(ctype: &str, body: impl Into<Body>) -> Response {
    (
        [
            (header::CONTENT_TYPE, ctype),
            (header::CONTENT_SECURITY_POLICY, STUDIO_CSP),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (
                header::HeaderName::from_static("cross-origin-resource-policy"),
                "same-origin",
            ),
        ],
        body.into(),
    )
        .into_response()
}

/// UID owning the client end of a 127.0.0.1 connection, from `/proc/net/tcp` content.
#[cfg(any(test, target_os = "linux"))]
fn loopback_peer_uid(proc_net_tcp: &str, peer_port: u16, server_port: u16) -> Option<u32> {
    let ip = u32::from_ne_bytes([127, 0, 0, 1]);
    let local = format!("{:08X}:{:04X}", ip, peer_port);
    let remote = format!("{:08X}:{:04X}", ip, server_port);
    proc_net_tcp.lines().find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        // sl local remote state queues timer retransmits uid ...; 01 = established
        (f.get(1) == Some(&local.as_str())
            && f.get(2) == Some(&remote.as_str())
            && f.get(3) == Some(&"01"))
        .then(|| f.get(7)?.parse().ok())
        .flatten()
    })
}

/// Fails closed. Retries because `/proc/net/tcp` can skip rows while the table changes.
#[cfg(target_os = "linux")]
pub fn peer_is_current_user(peer: std::net::SocketAddr, server_port: u16) -> bool {
    let me = unsafe { libc::geteuid() };
    peer.ip() == std::net::Ipv4Addr::LOCALHOST
        && (0..3).any(|_| {
            fs::read_to_string("/proc/net/tcp")
                .is_ok_and(|t| loopback_peer_uid(&t, peer.port(), server_port) == Some(me))
        })
}

pub async fn studio_handle(studio: std::sync::Arc<Studio>, req: Request<Body>) -> Response {
    let cookie = format!("memnos_studio_{}={}", studio.port, studio.session);
    // Scoped so no borrow of the body is held across an await (the future must stay `Send`).
    let (host_ok, has_cookie, bearer_ok, same_origin_fetch) = {
        let head = |name: header::HeaderName| {
            req.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
        };
        (
            head(header::HOST) == format!("127.0.0.1:{}", studio.port),
            head(header::COOKIE).split(';').any(|c| c.trim() == cookie),
            head(header::AUTHORIZATION) == format!("Bearer {}", studio.nonce),
            // Ports do not separate sites: another localhost page is "same-site" and carries cookies.
            matches!(
                head(header::HeaderName::from_static("sec-fetch-site")),
                "" | "same-origin" | "none"
            ),
        )
    };
    // Exact Host match defeats DNS rebinding.
    if !host_ok {
        return StatusCode::FORBIDDEN.into_response();
    }
    let path = req.uri().path().to_string();
    match path.as_str() {
        "/admin/app.css" => reply("text/css; charset=utf-8", studio.css),
        "/admin/app.js" => reply("application/javascript; charset=utf-8", studio.js),
        "/admin/cli-reference.json" => reply("application/json; charset=utf-8", studio.cli),
        "/" | "/index.html" => {
            let key = req.uri().query().and_then(|q| q.strip_prefix("k="));
            let mut ticket = studio.ticket.lock().unwrap_or_else(|e| e.into_inner());
            if key.is_some() && key == ticket.as_deref() {
                *ticket = None;
                return (
                    StatusCode::SEE_OTHER,
                    [
                        (header::LOCATION, "/".to_string()),
                        (
                            header::SET_COOKIE,
                            format!("{}; Path=/; HttpOnly; SameSite=Strict", cookie),
                        ),
                    ],
                )
                    .into_response();
            }
            if !has_cookie {
                return StatusCode::FORBIDDEN.into_response();
            }
            let html = String::from_utf8_lossy(studio.html).replacen(
                "<script src=\"/admin/app.js",
                "<script src=\"/boot.js\"></script>\n  <script src=\"/admin/app.js",
                1,
            );
            reply("text/html; charset=utf-8", html)
        }
        "/boot.js" if has_cookie && same_origin_fetch => reply(
            "application/javascript; charset=utf-8",
            studio.boot_js.clone(),
        ),
        p if p.starts_with("/desktop-ipc/") => {
            if req.method() != Method::POST || !bearer_ok {
                return StatusCode::FORBIDDEN.into_response();
            }
            let action = p["/desktop-ipc/".len()..].to_string();
            let Ok(bytes) = axum::body::to_bytes(req.into_body(), 64 * 1024).await else {
                return StatusCode::PAYLOAD_TOO_LARGE.into_response();
            };
            let payload: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let out = tokio::task::spawn_blocking(move || desktop_ipc(&action, &payload))
                .await
                .unwrap_or_else(|e| json!({ "error": e.to_string() }));
            reply("application/json; charset=utf-8", out.to_string())
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

pub fn same_origin(a: &str, b: &str) -> bool {
    let Ok(ua) = url::Url::parse(a.trim()) else {
        return false;
    };
    let Ok(ub) = url::Url::parse(b.trim()) else {
        return false;
    };
    if !matches!(ua.scheme(), "http" | "https") || !matches!(ub.scheme(), "http" | "https") {
        return false;
    }
    ua.origin() == ub.origin()
}

pub fn is_loopback_url(u: &str) -> bool {
    let Ok(parsed) = url::Url::parse(u.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    matches!(
        parsed.host_str(),
        Some("127.0.0.1" | "localhost" | "[::1]" | "::1")
    )
}

pub fn resolve_app_target_with_prefs(
    url_opt: Option<&str>,
    token_opt: Option<&str>,
    cfg: &Config,
    prefs: Option<&DesktopPrefs>,
) -> AppTarget {
    let env_url = env::var("MEMNOS_URL").ok();
    resolve_app_target_inner(url_opt, env_url.as_deref(), token_opt, cfg, prefs)
}

fn resolve_app_target_inner(
    url_opt: Option<&str>,
    env_url_opt: Option<&str>,
    token_opt: Option<&str>,
    cfg: &Config,
    prefs: Option<&DesktopPrefs>,
) -> AppTarget {
    let cli_url = url_opt
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty());
    let env_url = env_url_opt
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty());
    let pref_url = prefs
        .filter(|p| p.last_mode_remote)
        .map(|p| p.remote_url.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty());

    let (base_url, explicit_url) = if let Some(u) = cli_url {
        (u, true)
    } else if let Some(u) = env_url {
        (u, true)
    } else if let Some(u) = pref_url {
        (u, true)
    } else {
        (format!("http://127.0.0.1:{}", server_port(cfg)), false)
    };

    let tok = if let Some(explicit) = token_opt.map(str::trim).filter(|s| !s.is_empty()) {
        explicit.to_string()
    } else if is_loopback_url(&base_url) {
        cfg.admin_token
            .as_ref()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| session_token(cfg))
    } else if let Some(p) = prefs {
        let pt = p.remote_token.trim();
        let pu = p.remote_url.trim();
        if !pt.is_empty() && !pu.is_empty() && same_origin(&base_url, pu) {
            pt.to_string()
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    AppTarget {
        url: base_url,
        token: tok,
        explicit_url,
    }
}

pub fn resolve_app_target_detailed(
    url_opt: Option<&str>,
    token_opt: Option<&str>,
    cfg: &Config,
) -> AppTarget {
    let prefs = load_desktop_prefs();
    resolve_app_target_with_prefs(url_opt, token_opt, cfg, prefs.as_ref())
}

pub fn resolve_app_target(
    url_opt: Option<&str>,
    token_opt: Option<&str>,
    cfg: &Config,
) -> (String, String) {
    let target = resolve_app_target_with_prefs(url_opt, token_opt, cfg, None);
    (target.url, target.token)
}

fn seg_dist(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let vx = bx - ax;
    let vy = by - ay;
    let wx = px - ax;
    let wy = py - ay;
    let len2 = vx * vx + vy * vy;
    let t = if len2 > 0.0 {
        ((wx * vx + wy * vy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = px - (ax + t * vx);
    let dy = py - (ay + t * vy);
    (dx * dx + dy * dy).sqrt()
}

/// Renders the MEMNOS rounded-squircle brand icon (`M` monogram over Aubergine -> Violet -> Magenta)
/// into an 8-bit RGBA buffer of `size * size * 4` bytes. Used both for window `IconData` on
/// macOS/Windows/Linux and for generating macOS Retina `AppIcon.icns`.
pub fn render_memnos_brand_rgba(size: u32) -> Vec<u8> {
    let n = size as usize;
    let mut buf = vec![0u8; n * n * 4];
    let inv = 1.0 / (size as f32);
    let aa = 1.35 * inv;

    for y in 0..size {
        for x in 0..size {
            let u = (x as f32 + 0.5) * inv;
            let v = (y as f32 + 0.5) * inv;

            let cx = (u - 0.5).abs();
            let cy = (v - 0.5).abs();
            let half = 0.412_f32;
            let r = 0.185_f32;
            let qx = cx - (half - r);
            let qy = cy - (half - r);
            let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
            let inside = qx.max(qy).min(0.0);
            let d_bg = outside + inside - r;

            let bg_alpha = ((aa - d_bg) / (2.0 * aa)).clamp(0.0, 1.0);
            if bg_alpha <= 0.0 {
                continue;
            }

            let t = ((u - 0.09) * 0.58 + (v - 0.09) * 0.62).clamp(0.0, 1.0);
            let (mut rr, mut gg, mut bb) = if t < 0.52 {
                let k = t / 0.52;
                (
                    124.0 + (184.0 - 124.0) * k,
                    92.0 + (50.0 - 92.0) * k,
                    255.0 + (229.0 - 255.0) * k,
                )
            } else {
                let k = (t - 0.52) / 0.48;
                (
                    184.0 + (236.0 - 184.0) * k,
                    50.0 + (72.0 - 50.0) * k,
                    229.0 + (153.0 - 229.0) * k,
                )
            };

            let rim = (1.0 - ((u - 0.28).powi(2) + (v - 0.18).powi(2)).sqrt() * 2.1).clamp(0.0, 1.0);
            rr = (rr + rim * 22.0).min(255.0);
            gg = (gg + rim * 22.0).min(255.0);
            bb = (bb + rim * 22.0).min(255.0);

            let stroke = 0.052_f32;
            let d1 = seg_dist(u, v, 0.275, 0.285, 0.275, 0.715) - stroke;
            let d2 = seg_dist(u, v, 0.725, 0.285, 0.725, 0.715) - stroke;
            let d3 = seg_dist(u, v, 0.275, 0.285, 0.500, 0.560) - stroke * 0.94;
            let d4 = seg_dist(u, v, 0.725, 0.285, 0.500, 0.560) - stroke * 0.94;
            let d_m = d1.min(d2).min(d3).min(d4);

            let m_alpha = ((aa - d_m) / (2.0 * aa)).clamp(0.0, 1.0);
            rr = rr * (1.0 - m_alpha) + 255.0 * m_alpha;
            gg = gg * (1.0 - m_alpha) + 255.0 * m_alpha;
            bb = bb * (1.0 - m_alpha) + 255.0 * m_alpha;

            let idx = ((y * size + x) * 4) as usize;
            buf[idx] = rr.round() as u8;
            buf[idx + 1] = gg.round() as u8;
            buf[idx + 2] = bb.round() as u8;
            buf[idx + 3] = (bg_alpha * 255.0).round() as u8;
        }
    }
    buf
}

#[cfg(any(test, not(target_os = "windows")))]
fn crc32_png(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xffff_ffff;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xedb8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

#[cfg(any(test, not(target_os = "windows")))]
fn encode_uncompressed_rgba_png(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(((w * 4 + 1) * h) as usize);
    for y in 0..h {
        raw.push(0u8);
        let row_start = (y * w * 4) as usize;
        raw.extend_from_slice(&rgba[row_start..row_start + (w * 4) as usize]);
    }

    let mut z = Vec::with_capacity(raw.len() + 64);
    z.extend_from_slice(&[0x78, 0x01]);
    let chunks: Vec<&[u8]> = raw.chunks(65_535).collect();
    for (i, ch) in chunks.iter().enumerate() {
        let last = if i + 1 == chunks.len() { 1u8 } else { 0u8 };
        z.push(last);
        let len = ch.len() as u16;
        z.extend_from_slice(&len.to_le_bytes());
        z.extend_from_slice(&(!len).to_le_bytes());
        z.extend_from_slice(ch);
    }
    let mut s1: u32 = 1;
    let mut s2: u32 = 0;
    for &b in &raw {
        s1 = (s1 + b as u32) % 65_521;
        s2 = (s2 + s1) % 65_521;
    }
    let adler = (s2 << 16) | s1;
    z.extend_from_slice(&adler.to_be_bytes());

    fn push_chunk(out: &mut Vec<u8>, tag: &[u8; 4], payload: &[u8]) {
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(tag);
        out.extend_from_slice(payload);
        let c = crc32_png(&out[start..]);
        out.extend_from_slice(&c.to_be_bytes());
    }

    let mut png = Vec::with_capacity(z.len() + 128);
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    push_chunk(&mut png, b"IHDR", &ihdr);
    push_chunk(&mut png, b"IDAT", &z);
    push_chunk(&mut png, b"IEND", &[]);
    png
}

#[cfg(target_os = "macos")]
fn build_macos_icns(resources_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(resources_dir).map_err(|e| e.to_string())?;
    let tmp_root = env::temp_dir().join(format!("memnos-icon-{}", std::process::id()));
    let iconset = tmp_root.join("AppIcon.iconset");
    let _ = fs::remove_dir_all(&tmp_root);
    fs::create_dir_all(&iconset).map_err(|e| e.to_string())?;

    let master_rgba = render_memnos_brand_rgba(1024);
    let master_png = encode_uncompressed_rgba_png(1024, 1024, &master_rgba);
    let master_path = iconset.join("icon_512x512@2x.png");
    fs::write(&master_path, &master_png).map_err(|e| e.to_string())?;

    for (px, filename) in [
        (16u32, "icon_16x16.png"),
        (32, "icon_16x16@2x.png"),
        (32, "icon_32x32.png"),
        (64, "icon_32x32@2x.png"),
        (128, "icon_128x128.png"),
        (256, "icon_128x128@2x.png"),
        (256, "icon_256x256.png"),
        (512, "icon_256x256@2x.png"),
        (512, "icon_512x512.png"),
    ] {
        let out = iconset.join(filename);
        let status = Command::new("/usr/bin/sips")
            .args([
                "-z",
                &px.to_string(),
                &px.to_string(),
                &master_path.to_string_lossy(),
                "--out",
                &out.to_string_lossy(),
            ])
            .output();
        if status.map(|o| !o.status.success()).unwrap_or(true) {
            let rgba = render_memnos_brand_rgba(px);
            let png = encode_uncompressed_rgba_png(px, px, &rgba);
            let _ = fs::write(&out, png);
        }
    }

    let icns_out = resources_dir.join("AppIcon.icns");
    let res = Command::new("/usr/bin/iconutil")
        .args([
            "-c",
            "icns",
            &iconset.to_string_lossy(),
            "-o",
            &icns_out.to_string_lossy(),
        ])
        .output()
        .map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&tmp_root);
    if !res.status.success() {
        return Err(format!(
            "iconutil failed: {}",
            String::from_utf8_lossy(&res.stderr)
        ));
    }
    Ok(())
}

pub fn find_desktop_binary() -> Result<PathBuf, String> {
    let bin_name = if cfg!(windows) {
        "memnos-desktop.exe"
    } else {
        "memnos-desktop"
    };

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = env::current_exe() {
        if let Ok(canon) = fs::canonicalize(&exe) {
            if let Some(dir) = canon.parent() {
                candidates.push(dir.join(bin_name));
            }
        }
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(bin_name));
        }
    }
    let home = home_dir();
    candidates.push(home.join(".memnos").join("bin").join(bin_name));
    candidates.push(home.join(".local").join("bin").join(bin_name));

    #[cfg(target_os = "macos")]
    {
        candidates.push(
            home.join("Applications")
                .join("MEMNOS.app")
                .join("Contents")
                .join("MacOS")
                .join("memnos-desktop"),
        );
        candidates.push(PathBuf::from(
            "/Applications/MEMNOS.app/Contents/MacOS/memnos-desktop",
        ));
    }

    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            candidates.push(dir.join(bin_name));
        }
    }

    for cand in candidates {
        if cand.is_file() {
            return Ok(fs::canonicalize(&cand).unwrap_or(cand));
        }
    }

    Err(format!(
        "`{}` binary not found alongside `memnos` or in ~/.memnos/bin — install or build the desktop package first",
        bin_name
    ))
}

/// Render the macOS `MEMNOS.app/Contents/Info.plist` XML, including App Transport Security
/// (`NSAllowsArbitraryLoads` ONLY — never paired with `NSAllowsLocalNetworking`, because
/// macOS 10.12+ ignores `NSAllowsArbitraryLoads` whenever `NSAllowsLocalNetworking` is set,
/// which blocks Tailscale/CGNAT `100.64.0.0/10` and non-LAN `http://` servers) plus
/// `NSLocalNetworkUsageDescription` for macOS 15+ Local Network Privacy.
pub fn render_macos_info_plist(bundle_build_ver: &str, short_ver: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDisplayName</key>
    <string>MEMNOS</string>
    <key>CFBundleName</key>
    <string>MEMNOS</string>
    <key>CFBundleIdentifier</key>
    <string>ai.memnos.desktop</string>
    <key>CFBundleVersion</key>
    <string>{}</string>
    <key>CFBundleShortVersionString</key>
    <string>{}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleExecutable</key>
    <string>memnos-desktop</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIconName</key>
    <string>AppIcon</string>
    <key>LSMinimumSystemVersion</key>
    <string>12.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSAppTransportSecurity</key>
    <dict>
        <key>NSAllowsArbitraryLoads</key>
        <true/>
    </dict>
    <key>NSLocalNetworkUsageDescription</key>
    <string>MEMNOS connects to local and LAN/Tailscale MEMNOS servers you configure.</string>
</dict>
</plist>
"#,
        bundle_build_ver, short_ver
    )
}

#[cfg(target_os = "macos")]
pub fn install_macos_app_bundle() -> Result<PathBuf, String> {
    let src_bin = find_desktop_binary()?;
    let sys_apps = PathBuf::from("/Applications");
    let user_apps = home_dir().join("Applications");

    let write_bundle = |apps_dir: &Path| -> Result<PathBuf, String> {
        let bundle = apps_dir.join("MEMNOS.app");
        let contents = bundle.join("Contents");
        let macos_dir = contents.join("MacOS");
        let resources_dir = contents.join("Resources");
        fs::create_dir_all(&macos_dir).map_err(|e| e.to_string())?;
        build_macos_icns(&resources_dir)?;

        let bundle_build_ver = if BUILD_SHA.is_empty() {
            VERSION.to_string()
        } else {
            format!("{}.{}", VERSION, BUILD_SHA)
        };
        let plist = render_macos_info_plist(&bundle_build_ver, VERSION);
        fs::write(contents.join("Info.plist"), plist).map_err(|e| e.to_string())?;

        let launcher = macos_dir.join("memnos-desktop");
        let same_inode = fs::canonicalize(&launcher)
            .ok()
            .map(|p| p == src_bin)
            .unwrap_or(false);

        if !same_inode {
            let launcher_tmp = macos_dir.join("memnos-desktop.new");
            fs::copy(&src_bin, &launcher_tmp).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&launcher_tmp, fs::Permissions::from_mode(0o755));
            }
            let _ = Command::new("codesign")
                .args(["-s", "-", "-f", &launcher_tmp.to_string_lossy()])
                .output();
            fs::rename(&launcher_tmp, &launcher).map_err(|e| e.to_string())?;
        }
        if let Some(sib_dir) = src_bin.parent() {
            let sib_cli = sib_dir.join("memnos");
            if sib_cli.is_file() {
                let dst_cli = macos_dir.join("memnos");
                let same_cli = fs::canonicalize(&dst_cli)
                    .ok()
                    .map(|p| p == sib_cli)
                    .unwrap_or(false);
                if !same_cli {
                    let cli_tmp = macos_dir.join("memnos.new");
                    if fs::copy(&sib_cli, &cli_tmp).is_ok() {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            let _ = fs::set_permissions(&cli_tmp, fs::Permissions::from_mode(0o755));
                        }
                        let _ = Command::new("codesign")
                            .args(["-s", "-", "-f", &cli_tmp.to_string_lossy()])
                            .output();
                        let _ = fs::rename(&cli_tmp, &dst_cli);
                    }
                }
            }
        }

        let _ = Command::new("codesign")
            .args(["-s", "-", "-f", "--deep", &bundle.to_string_lossy()])
            .output();
        let _ = Command::new("/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister")
            .args(["-f", &bundle.to_string_lossy()])
            .output();
        let _ = Command::new("touch")
            .arg(&bundle.to_string_lossy().to_string())
            .output();
        Ok(bundle)
    };

    // Packaging stages the bundle elsewhere without touching installed apps.
    if let Some(dir) = env::var_os("MEMNOS_APP_DIR") {
        return write_bundle(Path::new(&dir));
    }

    let primary = write_bundle(&user_apps)?;
    let _ = write_bundle(&sys_apps);
    Ok(primary)
}

pub fn render_linux_desktop_entry(exec: &str) -> String {
    let mut quoted = String::new();
    for c in exec.chars() {
        match c {
            '"' | '`' | '$' | '\\' => quoted.push('\\'),
            '%' => quoted.push('%'),
            _ => {}
        }
        quoted.push(c);
    }
    format!(
        "[Desktop Entry]\nType=Application\nName=MEMNOS\nComment=MEMNOS Workspace\nExec=\"{}\"\nIcon=memnos\nTerminal=false\nCategories=Development;\n",
        quoted
    )
}

pub fn render_windows_shortcut_script(target: &str, lnk: &str) -> String {
    let q = |s: &str| s.replace('\'', "''");
    format!(
        "$ErrorActionPreference='Stop'; $s=(New-Object -ComObject WScript.Shell).CreateShortcut('{}'); $s.TargetPath='{}'; $s.Description='MEMNOS Workspace'; $s.Save()",
        q(lnk),
        q(target)
    )
}

#[cfg(target_os = "macos")]
pub fn install_desktop_launcher() -> Result<PathBuf, String> {
    install_macos_app_bundle()
}

#[cfg(target_os = "windows")]
pub fn install_desktop_launcher() -> Result<PathBuf, String> {
    let bin = find_desktop_binary()?;
    let bin = bin.to_string_lossy();
    // canonicalize() yields a verbatim `\\?\` path, which shortcuts reject.
    let bin = bin.strip_prefix(r"\\?\").unwrap_or(&bin);
    let appdata = env::var("APPDATA").map_err(|_| "APPDATA is not set".to_string())?;
    let lnk = PathBuf::from(appdata)
        .join(r"Microsoft\Windows\Start Menu\Programs")
        .join("MEMNOS.lnk");
    let script = render_windows_shortcut_script(bin, &lnk.to_string_lossy());
    let ok = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .status()
        .map_err(|e| e.to_string())?
        .success();
    if ok {
        Ok(lnk)
    } else {
        Err("could not create the Start Menu shortcut".to_string())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn install_desktop_launcher() -> Result<PathBuf, String> {
    let bin = find_desktop_binary()?;
    let data = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home_dir().join(".local").join("share"));
    let icons = data.join("icons/hicolor/256x256/apps");
    let apps = data.join("applications");
    fs::create_dir_all(&icons).map_err(|e| e.to_string())?;
    fs::create_dir_all(&apps).map_err(|e| e.to_string())?;
    let png = encode_uncompressed_rgba_png(256, 256, &render_memnos_brand_rgba(256));
    fs::write(icons.join("memnos.png"), png).map_err(|e| e.to_string())?;
    let entry = apps.join("memnos.desktop");
    fs::write(&entry, render_linux_desktop_entry(&bin.to_string_lossy()))
        .map_err(|e| e.to_string())?;
    Ok(entry)
}

pub fn run_desktop_app(
    url_opt: Option<&str>,
    token_opt: Option<&str>,
    install_bundle: bool,
    cfg: &Config,
) -> Result<(), String> {
    if install_bundle {
        let path = install_desktop_launcher()?;
        println!("[memnos] installed desktop launcher -> {}", path.display());
        return Ok(());
    }

    let target = resolve_app_target_detailed(url_opt, token_opt, cfg);
    let base_url = target.url;
    let token = target.token;

    #[cfg(target_os = "macos")]
    {
        if let Ok(bundle) = install_macos_app_bundle() {
            let mut cmd = Command::new("open");
            cmd.arg("-a").arg(&bundle);
            if url_opt.is_some() || token_opt.is_some() {
                cmd.arg("--args");
                if let Some(u) = url_opt {
                    cmd.args(["--url", u]);
                }
                if let Some(t) = token_opt {
                    cmd.args(["--token", t]);
                }
            }
            if cmd.status().map(|s| s.success()).unwrap_or(false) {
                println!(
                    "[memnos] launched MEMNOS.app -> {} ({})",
                    base_url,
                    if token.is_empty() {
                        "connect screen"
                    } else {
                        "authenticated"
                    }
                );
                return Ok(());
            }
        }
    }

    let desktop_bin = find_desktop_binary()?;
    let mut cmd = Command::new(&desktop_bin);
    if let Some(u) = url_opt {
        cmd.args(["--url", u]);
    }
    if let Some(t) = token_opt {
        cmd.args(["--token", t]);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to launch {}: {}", desktop_bin.display(), e))?;
    println!("[memnos] launched MEMNOS desktop -> {}", base_url);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        is_loopback_url, merge_desktop_prefs, render_linux_desktop_entry, render_macos_info_plist,
        render_windows_shortcut_script, resolve_app_target, resolve_app_target_inner, same_origin,
        desktop_version_ok, first_cli, loopback_peer_uid, plan_update, semver_gt, studio_handle, update_status, wire_config, write_private_file, Body, DesktopPrefs, Request, Studio,
        UpdateStep, WireRequest,
    };
    use crate::config::Config;
    #[cfg(target_os = "linux")]
    use super::peer_is_current_user;

    #[test]
    fn test_macos_info_plist_enables_ats_and_local_network() {
        let xml = render_macos_info_plist("0.2.6.9766a99", "0.2.6");
        assert!(xml.contains("<key>NSAppTransportSecurity</key>"));
        assert!(xml.contains("<key>NSAllowsArbitraryLoads</key>"));
        // Apple ATS spec: NSAllowsLocalNetworking cancels NSAllowsArbitraryLoads on macOS 10.12+,
        // which breaks Tailscale/CGNAT (100.64.x.x) and remote http:// servers.
        assert!(!xml.contains("NSAllowsLocalNetworking"));
        assert!(xml.contains("<key>NSLocalNetworkUsageDescription</key>"));
        assert!(xml.contains("<string>0.2.6.9766a99</string>"));
    }

    #[test]
    fn test_wire_config_guards_url_and_token() {
        let req = |url: &str, token: &str| WireRequest {
            url: Some(url.to_string()),
            token: Some(token.to_string()),
            ..Default::default()
        };
        let cfg = wire_config(Config::default(), &req("https://memnos.example.com/", "mnk_a")).unwrap();
        assert_eq!(cfg.url_override.as_deref(), Some("https://memnos.example.com"));
        assert_eq!(cfg.token_override.as_deref(), Some("mnk_a"));

        let mut with_token = Config::default();
        with_token.admin_token = Some("mnk_local".to_string());
        let local = wire_config(with_token, &req("http://127.0.0.1:8900", "mnk_admin")).unwrap();
        assert_eq!(local.token_override, None);

        for (u, t) in [
            ("https://memnos.example.com", ""),
            ("https://a.com\" & calc", "mnk_a"),
            ("file:///etc/passwd", "mnk_a"),
            ("https://memnos.example.com", "x$(id)"),
        ] {
            assert!(wire_config(Config::default(), &req(u, t)).is_err(), "{u} {t}");
        }
    }

    #[test]
    fn test_local_connect_keeps_saved_remote_and_file_is_private() {
        let remote = DesktopPrefs {
            remote_url: "https://memnos.example.com".to_string(),
            remote_token: "mnk_r".to_string(),
            last_mode_remote: true,
        };
        let merged = merge_desktop_prefs(remote, DesktopPrefs::default());
        assert!(!merged.last_mode_remote);
        assert_eq!(merged.remote_token, "mnk_r");

        let dir = std::env::temp_dir().join(format!("memnos-prefs-test-{}", std::process::id()));
        let path = dir.join("desktop_prefs.json");
        write_private_file(&path, "{}").unwrap();
        write_private_file(&path, "{}").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn test_semver_and_update_payload() {
        assert!(semver_gt("v0.2.12", "0.2.11"));
        assert!(semver_gt("0.10.0", "0.9.9"));
        assert!(!semver_gt("0.2.11", "0.2.11"));
        assert!(!semver_gt("garbage", "0.2.11"));

        let same = update_status("0.2.11", Some("0.2.11"), Some("0.2.11"));
        assert_eq!(same["update_available"], false);
        assert_eq!(same["cli_mismatch"], false);
        let offline = update_status("0.2.11", None, None);
        assert_eq!(offline["update_available"], false);
        assert_eq!(offline["cli_mismatch"], false);
        let new = update_status("0.2.11", Some("0.2.12"), Some("0.2.12"));
        assert_eq!(new["update_available"], true);
        assert_eq!(new["cli_mismatch"], true);
        assert_eq!(new["latest_version"], "0.2.12");

        assert_eq!(plan_update("0.2.11", "0.2.11", Some("0.2.12")), UpdateStep::Upgrade);
        assert_eq!(plan_update("0.2.11", "0.2.12", Some("0.2.12")), UpdateStep::InstallApp);
        assert_eq!(plan_update("0.2.12", "0.2.11", None), UpdateStep::Upgrade);
        assert_eq!(plan_update("0.2.11", "0.2.11", Some("0.2.11")), UpdateStep::Nothing);
    }

    #[test]
    fn test_loopback_peer_uid_matches_only_the_established_client_row() {
        let ip = format!("{:08X}", u32::from_ne_bytes([127, 0, 0, 1]));
        let row = |l: u16, r: u16, st: &str, uid: u32| {
            format!("  0: {ip}:{l:04X} {ip}:{r:04X} {st} 00000000:00000000 00:00000000 00000000  {uid}        0 99 1\n")
        };
        let table = format!(
            "  sl  local_address rem_address st\n{}{}{}",
            row(4242, 50000, "01", 7), // server side of the connection, owned by us
            row(50000, 4242, "01", 1001),
            row(50001, 4242, "06", 0), // TIME_WAIT
        );
        assert_eq!(loopback_peer_uid(&table, 50000, 4242), Some(1001));
        assert_eq!(loopback_peer_uid(&table, 50001, 4242), None);
        assert_eq!(loopback_peer_uid(&table, 50002, 4242), None);
        assert_eq!(loopback_peer_uid("", 50000, 4242), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_peer_is_current_user_on_a_real_socket() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let (_accepted, peer) = server.accept().unwrap();
        assert!(peer_is_current_user(peer, port));
        assert!(!peer_is_current_user(peer, port.wrapping_add(1)));
        drop(client);
    }

    #[test]
    fn test_desktop_version_and_cli_choice() {
        assert!(desktop_version_ok(Some("0.2.12"), "0.2.12").is_ok());
        assert!(desktop_version_ok(Some("0.2.11"), "0.2.12").unwrap_err().contains("reinstall"));
        assert!(desktop_version_ok(None, "0.2.12").is_err());

        let dir = std::env::temp_dir().join(format!("memnos-cli-pick-{}", std::process::id()));
        let (bundle, user) = (dir.join("MEMNOS.app/Contents/MacOS"), dir.join("bin"));
        for d in [&bundle, &user] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("memnos"), "").unwrap();
        }
        let dirs = vec![bundle.clone(), user.clone()];
        assert_eq!(first_cli(dirs, "memnos"), Some(user.join("memnos")));
        assert_eq!(first_cli(vec![bundle.clone()], "memnos"), Some(bundle.join("memnos")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn test_launcher_rendering_escapes_paths() {
        let entry = render_linux_desktop_entry("/opt/a $b/memnos-desktop");
        assert!(entry.contains("Exec=\"/opt/a \\$b/memnos-desktop\""));
        assert!(entry.contains("Icon=memnos"));
        let ps = render_windows_shortcut_script("C:\\o'x\\memnos-desktop.exe", "a.lnk");
        assert!(ps.contains("o''x"));
    }

    #[tokio::test]
    async fn test_loopback_studio_requires_ticket_cookie_nonce_and_host() {
        let studio = std::sync::Arc::new(Studio {
            port: 4242,
            ticket: std::sync::Mutex::new(Some("t1".to_string())),
            session: "s1".to_string(),
            nonce: "n1".to_string(),
            boot_js: "secret".to_string(),
            html: b"<script src=\"/admin/app.js\"></script>",
            css: b"",
            js: b"",
            cli: b"{}",
        });
        let call = |method: &str, uri: &str, headers: &[(&str, &str)]| {
            let mut b = Request::builder().method(method).uri(uri);
            for (k, v) in headers {
                b = b.header(*k, *v);
            }
            let fut = studio_handle(studio.clone(), b.body(Body::empty()).unwrap());
            fn served_by_axum<T: Send>(t: T) -> T {
                t // the Linux router needs a `Send` future; assert it on every platform
            }
            served_by_axum(fut)
        };
        let host = ("host", "127.0.0.1:4242");
        let cookie = ("cookie", "memnos_studio_4242=s1");
        assert_eq!(call("GET", "/boot.js", &[host]).await.status(), 404);
        assert_eq!(call("GET", "/", &[host]).await.status(), 403);
        assert_eq!(call("GET", "/?k=t1", &[host]).await.status(), 303);
        assert_eq!(call("GET", "/?k=t1", &[host]).await.status(), 403, "ticket is one-time");
        assert_eq!(call("GET", "/boot.js", &[host, cookie]).await.status(), 200);
        for site in ["cross-site", "same-site"] {
            let r = call("GET", "/boot.js", &[host, cookie, ("sec-fetch-site", site)]).await;
            assert_eq!(r.status(), 404, "{site}");
        }
        for site in ["same-origin", "none"] {
            let r = call("GET", "/boot.js", &[host, cookie, ("sec-fetch-site", site)]).await;
            assert_eq!(r.status(), 200, "{site}");
            assert_eq!(r.headers()["cross-origin-resource-policy"], "same-origin");
            assert_eq!(r.headers()["x-content-type-options"], "nosniff");
        }
        assert_eq!(call("GET", "/", &[("host", "evil.example"), cookie]).await.status(), 403);
        assert_eq!(call("POST", "/desktop-ipc/nope", &[host, cookie]).await.status(), 403);
        let auth = ("authorization", "Bearer n1");
        assert_eq!(call("POST", "/desktop-ipc/nope", &[host, auth]).await.status(), 200);
    }

    #[test]
    fn external_urls_are_allowlisted() {
        use super::allowed_external_url;
        assert!(allowed_external_url(&crate::slack::render_slack_manifest_url(), None));
        assert!(allowed_external_url("https://relay.memnos.net/oauth/start?state=ab12", None));
        let own = Some("https://relay.example.test/");
        assert!(allowed_external_url("https://relay.example.test/oauth/start?state=ab", own));
        assert!(!allowed_external_url("https://relay.example.test/oauth/start?state=ab", None));
        assert!(!allowed_external_url("http://evil.example/oauth/start?state=ab", Some("http://evil.example")));
        let v6 = Some("http://[::1]:8787");
        assert!(allowed_external_url("http://[::1]:8787/oauth/start?state=ab", v6));
        assert!(!allowed_external_url("http://[::1]:8787/oauth/start?state=$(id)", v6));
        assert!(!allowed_external_url("http://[::1]:8787/oauth/start?state=ab", None));
        for bad in [
            "https://evil.com",
            "https://api.slack.com.evil.com/apps",
            "https://api.slack.com@evil.com/",
            "http://api.slack.com/apps",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://api.slack.com/a b",
            "https://api.slack.com/$(id)",
            "https://api.slack.com/\"|calc",
            "https://relay.memnos.net/other",
            "https://relay.memnos.net.evil.example/oauth/start?state=ab",
            "https://relay.memnos.net/oauth/start?state=$(id)",
            "https://evil.example/oauth/start?state=ab",
        ] {
            assert!(!allowed_external_url(bad, None), "{bad}");
        }
        for good in [
            "https://memnos.net",
            "https://memnos.net/",
            "https://memnos.net/docs?x=1#y",
            "https://github.com/thameema/memnos",
            "https://github.com/thameema/memnos/blob/master/README.md",
        ] {
            assert!(allowed_external_url(good, None), "{good}");
        }
        for bad in [
            "https://memnos.net.evil.com/",
            "https://memnos.network/",
            "https://memnos.net@evil.com/",
            "https://memnos.net:8443/",
            "http://memnos.net/",
            "https://memnos.net/a b",
            "https://memnos.net/$(id)",
            "https://github.com/other/repo",
            "https://github.com/thameema/memnos-evil",
            "https://github.com/thameema/memnos/../../other/repo",
            "https://github.com/thameema/memnos/%2e%2e/%2E%2E/other/repo",
            "https://github.com.evil.com/thameema/memnos",
            "https://github.com/thameema/memnos/..%2f..%2fother/repo",
            "https://github.com/thameema/memnos/..%5C..%5Cother/repo",
        ] {
            assert!(!allowed_external_url(bad, None), "{bad}");
        }
    }

    #[test]
    fn test_is_loopback_url_strict_hostname() {
        assert!(is_loopback_url("http://127.0.0.1:8900"));
        assert!(is_loopback_url("http://localhost:8900"));
        assert!(is_loopback_url("https://localhost:8443/workspace"));
        assert!(is_loopback_url("http://[::1]:8900"));
        assert!(is_loopback_url("  http://127.0.0.1:8900/  "));

        assert!(!is_loopback_url("http://localhost.evil.com:8900"));
        assert!(!is_loopback_url("http://127.0.0.1.evil.com"));
        assert!(!is_loopback_url("http://127.0.0.1@evil.com:8900"));
        assert!(!is_loopback_url("https://evil.com/http://127.0.0.1:8900"));
        assert!(!is_loopback_url("https://evil.com?next=http://localhost:8900"));
        assert!(!is_loopback_url("ftp://127.0.0.1:8900"));
        assert!(!is_loopback_url("javascript:alert(1)//http://localhost"));
        assert!(!is_loopback_url(""));
    }

    #[test]
    fn test_resolve_app_target_never_leaks_local_token_to_remote() {
        let mut cfg = Config::default();
        cfg.admin_token = Some("mnk_local_admin_secret".to_string());
        cfg.proxy_token = Some("mnk_local_session_secret".to_string());

        let (u_local, t_local) = resolve_app_target(Some("http://127.0.0.1:8900"), None, &cfg);
        assert_eq!(u_local, "http://127.0.0.1:8900");
        assert_eq!(t_local, "mnk_local_admin_secret");

        let (u_spoof, t_spoof) =
            resolve_app_target(Some("http://localhost.evil.com:8900"), None, &cfg);
        assert_eq!(u_spoof, "http://localhost.evil.com:8900");
        assert_eq!(t_spoof, "");

        let (u_path, t_path) =
            resolve_app_target(Some("https://evil.com/http://127.0.0.1:8900"), None, &cfg);
        assert_eq!(u_path, "https://evil.com/http://127.0.0.1:8900");
        assert_eq!(t_path, "");

        let (_, t_explicit) = resolve_app_target(
            Some("https://memnos.example.com"),
            Some("mnk_explicit_remote"),
            &cfg,
        );
        assert_eq!(t_explicit, "mnk_explicit_remote");
    }

    #[test]
    fn test_resolve_app_target_with_prefs_restores_remote_and_guards_origin() {
        let mut cfg = Config::default();
        cfg.admin_token = Some("mnk_local_admin_secret".to_string());

        let prefs = DesktopPrefs {
            remote_url: "http://100.64.0.10:8900/".to_string(),
            remote_token: "mnk_saved_remote_admin".to_string(),
            last_mode_remote: true,
        };

        // 1. Implicit Dock launch with last_mode_remote=true restores saved remote URL + token.
        let t_pref = resolve_app_target_inner(None, None, None, &cfg, Some(&prefs));
        assert_eq!(t_pref.url, "http://100.64.0.10:8900");
        assert_eq!(t_pref.token, "mnk_saved_remote_admin");
        assert!(t_pref.explicit_url);

        // 2. MEMNOS_URL matching the saved remote origin also picks up the origin-matched remote token.
        let t_env_match = resolve_app_target_inner(
            None,
            Some("http://100.64.0.10:8900"),
            None,
            &cfg,
            Some(&prefs),
        );
        assert_eq!(t_env_match.url, "http://100.64.0.10:8900");
        assert_eq!(t_env_match.token, "mnk_saved_remote_admin");
        assert!(t_env_match.explicit_url);

        // 3. Different or spoofed remote origin NEVER receives saved remote_token OR local token.
        let t_other = resolve_app_target_inner(
            Some("http://100.64.0.99:8900"),
            None,
            None,
            &cfg,
            Some(&prefs),
        );
        assert_eq!(t_other.url, "http://100.64.0.99:8900");
        assert_eq!(t_other.token, "");
        assert!(t_other.explicit_url);

        let t_spoof = resolve_app_target_inner(
            Some("http://100.64.0.10.evil.example:8900"),
            None,
            None,
            &cfg,
            Some(&prefs),
        );
        assert_eq!(t_spoof.token, "");

        // 4. Default loopback fallback (no --url, no MEMNOS_URL, last_mode_remote=false) is implicit.
        let prefs_local = DesktopPrefs {
            remote_url: "http://100.64.0.10:8900".to_string(),
            remote_token: "mnk_saved_remote_admin".to_string(),
            last_mode_remote: false,
        };
        let t_local = resolve_app_target_inner(None, None, None, &cfg, Some(&prefs_local));
        assert!(is_loopback_url(&t_local.url));
        assert_eq!(t_local.token, "mnk_local_admin_secret");
        assert!(!t_local.explicit_url);

        assert!(same_origin(
            "http://100.64.0.10:8900",
            "http://100.64.0.10:8900/workspace"
        ));
        assert!(!same_origin(
            "http://100.64.0.10:8900",
            "https://100.64.0.10:8900"
        ));
    }
}
