//! `memnos-desktop` — Native Desktop Workspace Client (`MEMNOS.app`).
//!
//! Renders the full Slack-Aubergine Studio Workspace UI over the internal `memnos://localhost`
//! custom protocol (never loading an `http://` URL into the view, eliminating browser web
//! consoles, `http://127.0.0.1:8900` process labels, `ScreenTimeWebExtension`, and `AutoFill`)
//! while keeping the `memnos` CLI/server binary 100% headless.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use clap::Parser;
use memnos_core::{
    config::{load_config, server_url, session_token, BUILD_SHA, VERSION},
    desktop::{is_loopback_url, resolve_app_target_detailed},
};

const EMBED_HTML: &[u8] = include_bytes!("../../desktop_assets/index.html");
const EMBED_CSS: &[u8] = include_bytes!("../../desktop_assets/app.css");
const EMBED_JS: &[u8] = include_bytes!("../../desktop_assets/app.js");
const EMBED_CLI: &[u8] = include_bytes!("../../../docs/cli-reference.json");

#[derive(Parser, Debug)]
#[command(
    name = "memnos-desktop",
    version = VERSION,
    about = "MEMNOS Workspace — native desktop client for local and remote MEMNOS servers"
)]
struct DesktopArgs {
    /// MEMNOS server URL (defaults to local ~/.memnos/config.json or MEMNOS_URL)
    #[arg(long)]
    url: Option<String>,

    /// Access token (`mnk_...`; defaults to local config admin_token on loopback)
    #[arg(long)]
    token: Option<String>,

    /// Never open a window (Linux): print CLI guidance and exit
    #[arg(long)]
    headless: bool,
}

fn boot_script(base_url: &str, token: &str, explicit_url: bool, ipc: serde_json::Value) -> String {
    use serde_json::json;

    let local_cfg = load_config();
    let local_url = server_url(&local_cfg).trim_end_matches('/').to_string();
    let local_tok = if is_loopback_url(&local_url) {
        local_cfg
            .admin_token
            .as_ref()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| session_token(&local_cfg))
    } else {
        String::new()
    };

    format!(
        "window.__MEMNOS_UI__ = {}; window.__MEMNOS_BOOT__ = {};",
        json!({
            "version": VERSION,
            "build": BUILD_SHA,
        }),
        json!({
            "url": base_url,
            "token": token,
            "explicit_url": explicit_url,
            "local_url": local_url,
            "local_token": local_tok,
            "desktop": true,
            "ipc": ipc,
            "app_version": VERSION,
            "app_build": BUILD_SHA,
        })
    )
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn launch_studio_window(base_url: &str, token: &str, explicit_url: bool) -> Result<(), String> {
    use memnos_core::desktop::desktop_ipc;
    use muda::{Menu, PredefinedMenuItem, Submenu};
    use tao::{
        dpi::LogicalSize,
        event::{Event, WindowEvent},
        event_loop::{ControlFlow, EventLoopBuilder},
        window::{Icon, WindowBuilder},
    };
    use wry::{
        dpi::{LogicalPosition as WryLogicalPos, LogicalSize as WryLogicalSize},
        http::Response as HttpResponse,
        Rect, WebViewBuilder,
    };

    let boot_script = boot_script(
        base_url,
        token,
        explicit_url,
        serde_json::json!({ "mode": "wry" }),
    );

    let event_loop = EventLoopBuilder::<String>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let menu_bar = Menu::new();
    let app_m = Submenu::new("MEMNOS", true);
    let _ = app_m.append_items(&[
        // Explicit versions: the bundle's build string would otherwise appear in About.
        &PredefinedMenuItem::about(
            None,
            Some(muda::AboutMetadata {
                name: Some("MEMNOS".into()),
                version: Some(VERSION.into()),
                short_version: Some(String::new()),
                ..Default::default()
            }),
        ),
        &PredefinedMenuItem::separator(),
        &PredefinedMenuItem::services(None),
        &PredefinedMenuItem::separator(),
        &PredefinedMenuItem::hide(None),
        &PredefinedMenuItem::hide_others(None),
        &PredefinedMenuItem::show_all(None),
        &PredefinedMenuItem::separator(),
        &PredefinedMenuItem::quit(None),
    ]);
    let edit_m = Submenu::new("Edit", true);
    let _ = edit_m.append_items(&[
        &PredefinedMenuItem::undo(None),
        &PredefinedMenuItem::redo(None),
        &PredefinedMenuItem::separator(),
        &PredefinedMenuItem::cut(None),
        &PredefinedMenuItem::copy(None),
        &PredefinedMenuItem::paste(None),
        &PredefinedMenuItem::select_all(None),
    ]);
    let win_m = Submenu::new("Window", true);
    let _ = win_m.append_items(&[
        &PredefinedMenuItem::minimize(None),
        &PredefinedMenuItem::maximize(None),
        &PredefinedMenuItem::separator(),
        &PredefinedMenuItem::close_window(None),
    ]);
    let _ = menu_bar.append_items(&[&app_m, &edit_m, &win_m]);
    #[cfg(target_os = "macos")]
    menu_bar.init_for_nsapp();

    let rgba64 = memnos_core::desktop::render_memnos_brand_rgba(64);
    let win_icon = Icon::from_rgba(rgba64, 64, 64).ok();

    let mut wb = WindowBuilder::new()
        .with_title(format!(
            "MEMNOS v{} · {}",
            VERSION,
            base_url
                .trim_start_matches("http://")
                .trim_start_matches("https://")
        ))
        .with_inner_size(LogicalSize::new(1420.0, 880.0))
        .with_min_inner_size(LogicalSize::new(920.0, 580.0));
    if let Some(ic) = win_icon {
        wb = wb.with_window_icon(Some(ic));
    }

    let window = wb
        .build(&event_loop)
        .map_err(|e| format!("window creation failed: {}", e))?;

    #[cfg(target_os = "windows")]
    unsafe {
        use tao::platform::windows::WindowExtWindows;
        let _ = menu_bar.init_for_hwnd(window.hwnd() as isize);
    }

    let sf = window.scale_factor();
    let init_logical = window.inner_size().to_logical::<f64>(sf);
    let init_bounds = Rect {
        position: WryLogicalPos::new(0.0, 0.0).into(),
        size: WryLogicalSize::new(init_logical.width, init_logical.height).into(),
    };

    // Always boot via custom `memnos://localhost/` protocol (never `http://...`), preventing
    // `http://127.0.0.1:8900` process labels and `ScreenTimeWebExtension` in Activity Monitor.
    let start_url = if cfg!(target_os = "windows") {
        "http://memnos.localhost/index.html"
    } else {
        "memnos://localhost/index.html"
    };

    let webview = WebViewBuilder::new()
        .with_bounds(init_bounds)
        .with_background_color((248, 250, 252, 255))
        .with_autoplay(false)
        .with_back_forward_navigation_gestures(false)
        .with_initialization_script(&boot_script)
        .with_ipc_handler(move |req| {
            // Only the embedded page may drive local wiring.
            let origin = req.uri().to_string();
            if !(origin.starts_with("memnos://localhost/")
                || origin.starts_with("http://memnos.localhost/"))
            {
                return;
            }
            let Ok(msg) = serde_json::from_str::<serde_json::Value>(req.body()) else {
                return;
            };
            let Some(id) = msg["id"].as_u64() else { return };
            let proxy = proxy.clone();
            std::thread::spawn(move || {
                let out = desktop_ipc(msg["action"].as_str().unwrap_or(""), &msg["payload"]);
                let _ = proxy.send_event(format!("window.__memnosIpcReply({},{});", id, out));
            });
        })
        // The init script carries tokens: never let the view leave the embedded page.
        .with_navigation_handler(|uri| {
            uri.starts_with("memnos://localhost/") || uri.starts_with("http://memnos.localhost/")
        })
        .with_custom_protocol("memnos".into(), |_id, req| {
            let path = req.uri().path();
            let (ctype, bytes): (&str, &[u8]) = match path {
                "/admin/app.css" | "/app.css" => ("text/css; charset=utf-8", EMBED_CSS),
                "/admin/app.js" | "/app.js" => ("application/javascript; charset=utf-8", EMBED_JS),
                "/admin/cli-reference.json" | "/cli-reference.json" => {
                    ("application/json; charset=utf-8", EMBED_CLI)
                }
                _ => ("text/html; charset=utf-8", EMBED_HTML),
            };
            HttpResponse::builder()
                .header("Content-Type", ctype)
                .header(
                    "Content-Security-Policy",
                    "default-src 'self' memnos:; script-src 'self' memnos:; style-src 'self' memnos: 'unsafe-inline'; img-src 'self' memnos: data:; font-src 'self' memnos: data:; connect-src http: https: ws: wss: memnos:; object-src 'none'; base-uri 'none'; form-action 'none'",
                )
                .header("Access-Control-Allow-Origin", "*")
                .header("Cache-Control", "no-store")
                .body(std::borrow::Cow::Borrowed(bytes))
                .unwrap()
        })
        .with_url(start_url)
        .build_as_child(&window)
        .map_err(|e| format!("desktop renderer creation failed: {}", e))?;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(js) => {
                let _ = webview.evaluate_script(&js);
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                *control_flow = ControlFlow::Exit;
            }
            Event::WindowEvent {
                event: WindowEvent::Resized(phys_size),
                ..
            } => {
                let scale = window.scale_factor();
                let logical = phys_size.to_logical::<f64>(scale);
                let _ = webview.set_bounds(Rect {
                    position: WryLogicalPos::new(0.0, 0.0).into(),
                    size: WryLogicalSize::new(logical.width, logical.height).into(),
                });
            }
            Event::WindowEvent {
                event:
                    WindowEvent::ScaleFactorChanged {
                        scale_factor,
                        new_inner_size,
                    },
                ..
            } => {
                let logical = new_inner_size.to_logical::<f64>(scale_factor);
                let _ = webview.set_bounds(Rect {
                    position: WryLogicalPos::new(0.0, 0.0).into(),
                    size: WryLogicalSize::new(logical.width, logical.height).into(),
                });
            }
            _ => {}
        }
    });
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn launch_studio_window(base_url: &str, token: &str, explicit_url: bool) -> Result<(), String> {
    use memnos_core::desktop::{studio_handle, Studio};
    use rand::{distributions::Alphanumeric, Rng};

    let has_display = ["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()));
    if !has_display {
        print_cli_guidance(base_url);
        return Ok(());
    }
    let secret = || -> String {
        rand::thread_rng()
            .sample_iter(&Alphanumeric)
            .take(40)
            .map(char::from)
            .collect()
    };
    let (ticket, nonce) = (secret(), secret());
    let boot_js = boot_script(
        base_url,
        token,
        explicit_url,
        serde_json::json!({ "mode": "http", "nonce": nonce }),
    );
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let url = format!("http://127.0.0.1:{}/?k={}", port, ticket);
        let studio = std::sync::Arc::new(Studio {
            port,
            ticket: std::sync::Mutex::new(Some(ticket)),
            session: secret(),
            nonce,
            boot_js,
            html: EMBED_HTML,
            css: EMBED_CSS,
            js: EMBED_JS,
            cli: EMBED_CLI,
        });
        let app = axum::Router::new()
            .fallback(move |req: axum::extract::Request| studio_handle(studio.clone(), req));
        // The launch URL is visible in process arguments, so refuse other local users outright.
        #[cfg(target_os = "linux")]
        let app = app.layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| async move {
                use axum::{extract::ConnectInfo, http::StatusCode, response::IntoResponse};
                let ours = req
                    .extensions()
                    .get::<ConnectInfo<std::net::SocketAddr>>()
                    .is_some_and(|c| memnos_core::desktop::peer_is_current_user(c.0, port));
                if ours {
                    next.run(req).await
                } else {
                    StatusCode::FORBIDDEN.into_response()
                }
            },
        ));
        open_app_window(&url);
        // shortcut: runs until interrupted, one process per launch; add an idle exit if they pile up.
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await.map_err(|e| e.to_string())
    })
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn open_app_window(url: &str) {
    use std::process::{Command, Stdio};
    let spawn = |bin: &str, arg: String| {
        Command::new(bin)
            .arg(arg)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    };
    let opened = [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "microsoft-edge",
        "brave-browser",
    ]
    .iter()
    .any(|b| spawn(b, format!("--app={}", url)))
        || spawn("xdg-open", url.to_string());
    if !opened {
        eprintln!("[memnos-desktop] open this address in a browser on this machine: {}", url);
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn print_cli_guidance(base_url: &str) {
    eprintln!(
        "[memnos-desktop] no graphical display (or --headless); manage {} via the `memnos` CLI (`memnos status`, `memnos admin`, `memnos doctor`)",
        base_url
    );
}

fn main() {
    #[cfg(target_os = "windows")]
    if std::env::args().any(|a| matches!(a.as_str(), "--help" | "-h" | "--version" | "-V")) {
        extern "system" {
            fn AttachConsole(dwProcessId: u32) -> i32;
        }
        unsafe {
            let _ = AttachConsole(0xFFFF_FFFF);
        }
    }

    let cleaned_argv: Vec<String> = std::env::args()
        .filter(|a| !a.starts_with("-psn_"))
        .collect();
    let args = DesktopArgs::parse_from(cleaned_argv);

    let cfg = load_config();
    let target = resolve_app_target_detailed(args.url.as_deref(), args.token.as_deref(), &cfg);

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    if args.headless {
        print_cli_guidance(&target.url);
        return;
    }

    if let Err(e) = launch_studio_window(&target.url, &target.token, target.explicit_url) {
        eprintln!("error: {}", e);
        std::process::exit(1);
    }
}
