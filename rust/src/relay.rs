//! Instant cross-harness relay (`memnos relay`) — zero-LLM, sub-200ms handoff when
//! hitting a rate limit or switching coding harnesses (Claude Code <-> Codex <-> Gemini <-> Cursor).
//!
//! Design invariants:
//! - Zero LLM and zero embedder calls: enumerates recent `constraint`, `decision`, and `fix`
//!   entries via `/memory/by_type` (`order: "desc"`) plus local git state (`branch`, `status --short`,
//!   `diff --stat` with bounded output caps).
//! - Runs the entire assembled brief (including `--note` and file paths) through `crate::redact::redact`
//!   before writing `~/.memnos/relay_brief.md` (mode `0600`) or storing the checkpoint.
//! - Upserts exactly ONE `handoff` row per `(namespace, session_id)` via `POST /memory/handoff`.
//! - Never puts raw brief text or `--note` in subprocess argv and never spawns a shell (`sh -c`).
//!   When launching a target harness (`claude`, `codex`, `gemini`), passes only a short pointer
//!   prompt referencing the saved brief file after probing `<bin> --help`; `cursor` is always print-only.

use crate::config::{config_dir, server_url, session_token, Config};
use crate::nsresolve;
use crate::redact::redact;
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const MAX_GIT_STATUS_LINES: usize = 35;
const MAX_GIT_DIFF_LINES: usize = 25;
const MAX_ITEM_CHARS: usize = 260;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayTarget {
    Claude,
    Codex,
    Gemini,
    Cursor,
}

impl RelayTarget {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" | "cc" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "gemini" | "gemini-cli" => Ok(Self::Gemini),
            "cursor" => Ok(Self::Cursor),
            other => Err(format!(
                "unknown relay target '{}' — choose: claude, codex, gemini, cursor",
                other
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Cursor => "cursor",
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct GitSnapshot {
    pub in_repo: bool,
    pub branch: String,
    pub head_short: String,
    pub status_lines: Vec<String>,
    pub diff_stat_lines: Vec<String>,
    pub status_truncated: usize,
    pub diff_truncated: usize,
}

fn run_git_bounded(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-c")
        .arg("color.ui=false")
        .args(args)
        .current_dir(cwd)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_PAGER", "cat")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).to_string())
}

pub fn capture_git_snapshot(cwd: &Path) -> GitSnapshot {
    let mut snap = GitSnapshot::default();
    let Some(branch) = run_git_bounded(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]) else {
        return snap;
    };
    snap.in_repo = true;
    snap.branch = branch.trim().to_string();
    snap.head_short = run_git_bounded(cwd, &["rev-parse", "--short", "HEAD"])
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    if let Some(status_raw) = run_git_bounded(cwd, &["status", "--short"]) {
        let all: Vec<String> = status_raw
            .lines()
            .map(|l| l.trim_end().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        if all.len() > MAX_GIT_STATUS_LINES {
            snap.status_truncated = all.len() - MAX_GIT_STATUS_LINES;
            snap.status_lines = all.into_iter().take(MAX_GIT_STATUS_LINES).collect();
        } else {
            snap.status_lines = all;
        }
    }

    if let Some(diff_raw) = run_git_bounded(cwd, &["diff", "--stat"]) {
        let all: Vec<String> = diff_raw
            .lines()
            .map(|l| l.trim_end().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        if all.len() > MAX_GIT_DIFF_LINES {
            snap.diff_truncated = all.len() - MAX_GIT_DIFF_LINES;
            snap.diff_stat_lines = all.into_iter().take(MAX_GIT_DIFF_LINES).collect();
        } else {
            snap.diff_stat_lines = all;
        }
    }

    snap
}

fn clip_line(s: &str, max_chars: usize) -> String {
    let compact: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = compact.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}...", taken)
    } else {
        taken
    }
}

fn post_json_fast(url: &str, token: &str, body: &Value, timeout_ms: u64) -> Result<Value, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_millis(timeout_ms))
        .build();
    let mut req = agent.post(url).set("Content-Type", "application/json");
    if !token.is_empty() {
        req = req.set("Authorization", &format!("Bearer {}", token));
    }
    match req.send_json(body.clone()) {
        Ok(resp) => resp
            .into_json::<Value>()
            .map_err(|e| format!("invalid json: {}", e)),
        Err(ureq::Error::Status(code, resp)) => {
            let txt = resp.into_string().unwrap_or_default();
            Err(format!("HTTP {}: {}", code, txt))
        }
        Err(ureq::Error::Transport(e)) => Err(format!("transport error: {}", e)),
    }
}

fn fetch_recent_by_type(
    base_url: &str,
    token: &str,
    ns: &str,
    mtype: &str,
    limit: usize,
) -> Result<Vec<String>, String> {
    let url = format!("{}/memory/by_type", base_url.trim_end_matches('/'));
    let body = json!({
        "namespace": ns,
        "type": mtype,
        "order": "desc",
        "limit": limit as i64,
    });
    let v = post_json_fast(&url, token, &body, 1500)?;
    Ok(v.get("memories")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let content = item.get("content").and_then(|c| c.as_str())?.trim();
                    if content.is_empty() {
                        return None;
                    }
                    Some(clip_line(content, MAX_ITEM_CHARS))
                })
                .collect()
        })
        .unwrap_or_default())
}

pub struct RelaySections<'a> {
    pub namespace: &'a str,
    pub cwd: &'a Path,
    pub session_id: &'a str,
    pub note: Option<&'a str>,
    pub git: &'a GitSnapshot,
    pub constraints: &'a [String],
    pub decisions: &'a [String],
    pub fixes: &'a [String],
    pub prior_handoff: Option<&'a str>,
}

/// Render and redact a compact, deterministic Markdown handoff brief suitable for
/// immediate pickup by another coding harness.
pub fn build_redacted_brief(s: &RelaySections<'_>) -> (String, usize) {
    let mut out = String::new();
    let ts = chrono::Utc::now().format("%Y-%m-%d %H:%M:%SZ");
    out.push_str("# Memnos Relay Handoff Brief\n\n");
    out.push_str(&format!("- **Namespace:** `{}`\n", s.namespace));
    out.push_str(&format!("- **Workspace:** `{}`\n", s.cwd.display()));
    out.push_str(&format!("- **Session:** `{}`\n", s.session_id));
    out.push_str(&format!("- **Captured:** `{}`\n", ts));

    if let Some(note) = s.note.map(str::trim).filter(|n| !n.is_empty()) {
        out.push_str("\n## Immediate Handoff Note\n");
        out.push_str(&format!("{}\n", note));
    }

    if s.git.in_repo {
        out.push_str("\n## Git Working Tree\n");
        if s.git.head_short.is_empty() {
            out.push_str(&format!("- **Branch:** `{}`\n", s.git.branch));
        } else {
            out.push_str(&format!(
                "- **Branch:** `{}` (`{}`)\n",
                s.git.branch, s.git.head_short
            ));
        }
        if s.git.status_lines.is_empty() {
            out.push_str("- **Status:** clean working tree\n");
        } else {
            out.push_str("- **Changed files (`git status --short`):**\n```text\n");
            for line in &s.git.status_lines {
                out.push_str(line);
                out.push('\n');
            }
            if s.git.status_truncated > 0 {
                out.push_str(&format!("... (+{} more files)\n", s.git.status_truncated));
            }
            out.push_str("```\n");
        }
        if !s.git.diff_stat_lines.is_empty() {
            out.push_str("- **Diff stat (`git diff --stat`):**\n```text\n");
            for line in &s.git.diff_stat_lines {
                out.push_str(line);
                out.push('\n');
            }
            if s.git.diff_truncated > 0 {
                out.push_str(&format!("... (+{} more lines)\n", s.git.diff_truncated));
            }
            out.push_str("```\n");
        }
    }

    if !s.constraints.is_empty() {
        out.push_str("\n## Recent Active Constraints & Guardrails\n");
        for item in s.constraints {
            out.push_str(&format!("- {}\n", item));
        }
    }

    if !s.decisions.is_empty() {
        out.push_str("\n## Recent Decisions\n");
        for item in s.decisions {
            out.push_str(&format!("- {}\n", item));
        }
    }

    if !s.fixes.is_empty() {
        out.push_str("\n## Recent Fixes & Gotchas\n");
        for item in s.fixes {
            out.push_str(&format!("- {}\n", item));
        }
    }

    if let Some(prev) = s.prior_handoff.map(str::trim).filter(|p| !p.is_empty()) {
        out.push_str("\n## Previous Checkpoint Excerpt\n");
        out.push_str(&format!("{}\n", clip_line(prev, 600)));
    }

    out.push_str(
        "\n---\nContinue from the current git state above, respect every active constraint, and use Memnos `recall` / `remember` as needed.\n",
    );

    redact(&out)
}

pub fn brief_filename_for_namespace(ns: &str) -> String {
    let slug: String = ns
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c.to_ascii_lowercase() } else { '_' })
        .take(40)
        .collect();
    let slug = slug.trim_matches('_');
    if slug.is_empty() {
        "relay_brief.md".to_string()
    } else {
        format!("relay_brief_{}.md", slug)
    }
}

/// Atomically create a `0600` brief file via temp-file + rename so there is no umask exposure window.
pub fn write_brief_file_private(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
    }
    let tmp = path.with_extension(format!("md.tmp.{}", std::process::id()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("write {}: {}", tmp.display(), e))?;
        f.write_all(content.as_bytes())
            .map_err(|e| format!("write {}: {}", tmp.display(), e))?;
        f.sync_all().ok();
    }
    #[cfg(not(unix))]
    {
        fs::write(&tmp, content).map_err(|e| format!("write {}: {}", tmp.display(), e))?;
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("rename {} -> {}: {}", tmp.display(), path.display(), e)
    })?;
    Ok(())
}

pub fn should_force_print_only(is_tty: bool, claude_env: bool, codex_env: bool) -> bool {
    !is_tty || claude_env || codex_env
}

/// Build the static pointer prompt passed to a target CLI harness.
/// SECURITY: intentionally references ONLY the brief file path and never embeds raw `--note` or
/// untrusted brief text in process argv.
pub fn build_pointer_prompt(brief_path: &Path) -> String {
    format!(
        "Read the Memnos handoff brief at {} and continue this task from the current repository state.",
        brief_path.display()
    )
}

fn probe_bin_help(bin: &str) -> Option<String> {
    let out = Command::new(bin).arg("--help").output().ok()?;
    let mut combined = String::from_utf8_lossy(&out.stdout).to_string();
    combined.push('\n');
    combined.push_str(&String::from_utf8_lossy(&out.stderr));
    Some(combined)
}

/// Resolve argv `(program, args)` for a target harness after probing `--help`.
/// Returns `Ok(None)` for print-only targets (`cursor` or unsupported CLI flags).
pub fn resolve_launch_invocation(
    target: RelayTarget,
    brief_path: &Path,
) -> Result<Option<(String, Vec<String>)>, String> {
    let pointer = build_pointer_prompt(brief_path);
    match target {
        RelayTarget::Cursor => Ok(None),
        RelayTarget::Claude => {
            if probe_bin_help("claude").is_none() {
                return Ok(None);
            }
            Ok(Some(("claude".to_string(), vec![pointer])))
        }
        RelayTarget::Codex => {
            if probe_bin_help("codex").is_none() {
                return Ok(None);
            }
            Ok(Some(("codex".to_string(), vec![pointer])))
        }
        RelayTarget::Gemini => {
            let Some(help) = probe_bin_help("gemini") else {
                return Ok(None);
            };
            if help.contains("--prompt-interactive") || help.contains("-i,") || help.contains(" -i ") {
                Ok(Some((
                    "gemini".to_string(),
                    vec!["-i".to_string(), pointer],
                )))
            } else {
                Ok(None)
            }
        }
    }
}

pub fn run_relay(
    to_opt: Option<&str>,
    note_opt: Option<&str>,
    namespace_opt: Option<&str>,
    print_only: bool,
    limit: usize,
    cfg: &Config,
) -> Result<(), String> {
    let target = match to_opt.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(RelayTarget::parse(raw)?),
        None => None,
    };

    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let ns = match namespace_opt.map(str::trim).filter(|s| !s.is_empty()) {
        Some(explicit) => explicit.to_string(),
        None => nsresolve::resolve_with_source(&cwd, None).0,
    };
    let active_sn = nsresolve::resolve_active_session_with_data(&cwd, None);
    let session_id = if active_sn.trim().is_empty() {
        format!("relay:{}", ns)
    } else {
        format!("relay:{}", active_sn.trim())
    };

    let base_url = server_url(cfg);
    let token = session_token(cfg);
    let lim = limit.clamp(1, 25);

    let git = capture_git_snapshot(&cwd);
    let mut fetch_warnings: Vec<String> = Vec::new();
    let constraints = match fetch_recent_by_type(&base_url, &token, &ns, "constraint", lim) {
        Ok(v) => v,
        Err(e) => {
            fetch_warnings.push(format!("constraints: {}", e));
            Vec::new()
        }
    };
    let decisions = match fetch_recent_by_type(&base_url, &token, &ns, "decision", lim) {
        Ok(v) => v,
        Err(e) => {
            fetch_warnings.push(format!("decisions: {}", e));
            Vec::new()
        }
    };
    let fixes = match fetch_recent_by_type(&base_url, &token, &ns, "fix", lim) {
        Ok(v) => v,
        Err(e) => {
            fetch_warnings.push(format!("fixes: {}", e));
            Vec::new()
        }
    };

    let prior_handoff = post_json_fast(
        &format!("{}/memory/handoff/latest", base_url.trim_end_matches('/')),
        &token,
        &json!({ "namespace": ns, "session_id": session_id }),
        1200,
    )
    .ok()
    .and_then(|v| {
        v.get("handoff")
            .and_then(|h| h.get("content"))
            .and_then(|c| c.as_str())
            .map(|s| s.to_string())
    });

    let (brief, redacted_n) = build_redacted_brief(&RelaySections {
        namespace: &ns,
        cwd: &cwd,
        session_id: &session_id,
        note: note_opt,
        git: &git,
        constraints: &constraints,
        decisions: &decisions,
        fixes: &fixes,
        prior_handoff: prior_handoff.as_deref(),
    });

    let brief_path = config_dir().join(brief_filename_for_namespace(&ns));
    write_brief_file_private(&brief_path, &brief)?;

    let saved_server = post_json_fast(
        &format!("{}/memory/handoff", base_url.trim_end_matches('/')),
        &token,
        &json!({
            "namespace": ns,
            "session_id": session_id,
            "text": brief,
        }),
        2000,
    )
    .is_ok();

    println!("{}", brief);
    if !fetch_warnings.is_empty() {
        eprintln!(
            "[memnos] warning: some server memory sections could not be fetched ({})",
            fetch_warnings.join("; ")
        );
    }
    eprintln!(
        "[memnos] relay brief written -> {} (ns={}, server_checkpoint={}, redacted={})",
        brief_path.display(),
        ns,
        if saved_server { "saved" } else { "offline-local-only" },
        redacted_n
    );

    if print_only {
        return Ok(());
    }

    if let Some(tgt) = target {
        let non_interactive = should_force_print_only(
            std::io::stdin().is_terminal(),
            env::var_os("CLAUDECODE").is_some(),
            env::var_os("CODEX_CI").is_some(),
        );
        if non_interactive {
            eprintln!(
                "[memnos] non-interactive or nested-agent shell detected — skipping interactive launch of '{}'; open {} directly.",
                tgt.as_str(),
                brief_path.display()
            );
            return Ok(());
        }
        if tgt == RelayTarget::Cursor {
            eprintln!(
                "[memnos] Cursor does not support CLI prompt seeding — paste the brief above or open {} in Cursor.",
                brief_path.display()
            );
            return Ok(());
        }
        match resolve_launch_invocation(tgt, &brief_path)? {
            Some((prog, args)) => {
                eprintln!("[memnos] launching `{}` with pointer to {} ...", prog, brief_path.display());
                let status = Command::new(&prog)
                    .args(&args)
                    .current_dir(&cwd)
                    .status()
                    .map_err(|e| format!("failed to launch '{}': {}", prog, e))?;
                if !status.success() {
                    return Err(format!("'{}' exited with status {}", prog, status));
                }
            }
            None => {
                eprintln!(
                    "[memnos] '{}' CLI not found or interactive seed flag unavailable — brief saved at {} (copy-paste or open it directly).",
                    tgt.as_str(),
                    brief_path.display()
                );
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_target_parsing_and_cursor_print_only() {
        assert_eq!(RelayTarget::parse("claude").unwrap(), RelayTarget::Claude);
        assert_eq!(RelayTarget::parse("claude-code").unwrap(), RelayTarget::Claude);
        assert_eq!(RelayTarget::parse("codex").unwrap(), RelayTarget::Codex);
        assert_eq!(RelayTarget::parse("gemini").unwrap(), RelayTarget::Gemini);
        assert_eq!(RelayTarget::parse("cursor").unwrap(), RelayTarget::Cursor);
        assert!(RelayTarget::parse("bogus-harness").is_err());

        let brief_path = PathBuf::from("/tmp/memnos_test_brief.md");
        assert_eq!(
            resolve_launch_invocation(RelayTarget::Cursor, &brief_path).unwrap(),
            None,
            "cursor must always remain print-only"
        );
    }

    #[test]
    fn relay_brief_redacts_secrets_and_pointer_prompt_never_contains_note() {
        let git = GitSnapshot {
            in_repo: true,
            branch: "feat/payments".to_string(),
            head_short: "abc1234".to_string(),
            status_lines: vec![" M src/billing.rs".to_string()],
            diff_stat_lines: vec![" src/billing.rs | 12 ++++++------".to_string()],
            status_truncated: 0,
            diff_truncated: 0,
        };
        let secret_note = "Hit 5h limit while testing sk-ant-api03-abcdefghijklmnopqrstuvwx123456";
        let (brief, redacted_n) = build_redacted_brief(&RelaySections {
            namespace: "proj:payments",
            cwd: Path::new("/tmp/payments"),
            session_id: "relay:proj:payments",
            note: Some(secret_note),
            git: &git,
            constraints: &["Never commit .env files".to_string()],
            decisions: &["Use idempotency keys for webhook retries".to_string()],
            fixes: &["Retry 503s with exponential backoff".to_string()],
            prior_handoff: None,
        });

        assert!(redacted_n >= 1, "expected secret in --note to be redacted");
        assert!(
            !brief.contains("sk-ant-api03-"),
            "raw Anthropic key leaked into relay brief: {}",
            brief
        );
        assert!(brief.contains("feat/payments"));
        assert!(brief.contains("Never commit .env files"));

        // Pointer prompt must contain only the file path, never the untrusted --note text
        let brief_path = Path::new("/Users/dev/.memnos/relay_brief.md");
        let pointer = build_pointer_prompt(brief_path);
        assert!(pointer.contains("/Users/dev/.memnos/relay_brief.md"));
        assert!(!pointer.contains("Hit 5h limit"));
    }

    #[test]
    fn relay_brief_file_is_written_private_0600() {
        let tmp = env::temp_dir().join(format!("memnos-relay-test-{}", std::process::id()));
        let path = tmp.join("relay_brief.md");
        write_brief_file_private(&path, "# Brief\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "# Brief\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "relay_brief.md must be 0600");
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn relay_launch_guard_and_per_namespace_filename() {
        assert!(should_force_print_only(false, false, false));
        assert!(should_force_print_only(true, true, false));
        assert!(should_force_print_only(true, false, true));
        assert!(!should_force_print_only(true, false, false));

        assert_eq!(
            brief_filename_for_namespace("proj:payments-sync"),
            "relay_brief_proj_payments-sync.md"
        );
    }
}
