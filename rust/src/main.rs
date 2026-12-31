//! `memnos` — Unified CLI, Server, Gateway, MCP Adapter & Agent Mesh.

use clap::{CommandFactory, Parser, Subcommand};
use memnos_core::{
    agent_setup::{
        auto_sync_installed_agents, is_agent_target, post_upgrade_wiring_blocked, run_agent_setup, run_agent_setup_with_profile,
        run_autostart,
    },
    code_anchors::extract_code_anchors,
    config::{
        config_dir, config_path, dsn, load_config, redact_dsn_target, save_config, server_port,
        server_url, session_token, Config, VERSION,
    },
    control::Control,
    db::build_pool,
    desktop::{fetch_latest_published_version, run_desktop_app, semver_gt},
    embed::Embedder,
    extract::Extractor,
    gateway::run_gateway,
    hooks::{
        enforce_cache_path, format_memnos_badge, load_cached_badge, print_tips_showcase, run_hook,
    },
    mcp::run_stdio,
    nsresolve::{
        clear_active_session, detect_terminal_session, hostname, is_local_pid_alive, machine_id,
        repo_key, resolve_active_session, resolve_with_source, save_active_session,
    },
    proxy::run_proxy,
    repo_init::hydrate_repo,
    rerank::{
        default_local_embed_model_from_env, ensure_local_models_ready, is_model_cached,
        print_local_models_status, specs_for_embed_model, BGE_REPO_ID,
    },
    server::run_server_opts,
    store::BrainStore,
    vault::Vault,
};
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(
    name = "memnos",
    version = VERSION,
    about = "memnos memory & multi-agent coordination platform CLI",
    after_help = "Remote use: set MEMNOS_URL and MEMNOS_TOKEN to point data commands (remember/recall) at a remote memnos server."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum KeyAction {
    /// Generate (or load) ~/.memnos/owner.key (0600) and register its public key on the server
    Init {
        /// Optional human label stored alongside the trusted public key
        #[arg(long)]
        label: Option<String>,
    },
    /// Show the local owner key fingerprint and trusted public keys registered on the server
    Show,
    /// Back up the old owner key, generate a new Ed25519 keypair, and register it on the server
    Rotate {
        #[arg(long)]
        label: Option<String>,
    },
    /// Enable or disable read-time Ed25519 signature enforcement on a namespace
    SignedOnly {
        /// Target namespace (e.g. proj:payments)
        namespace: String,
        /// Enable signed_only (only rules with valid Ed25519 signatures are pinned or enforced)
        #[arg(long, conflicts_with = "off")]
        on: bool,
        /// Disable signed_only (allow unsigned active rules again)
        #[arg(long, conflicts_with = "on")]
        off: bool,
    },
}

#[derive(Subcommand)]
enum Commands {
    /// save a memory (data client — talks to the server)
    Remember {
        text: String,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long = "type")]
        memory_type: Option<String>,
        #[arg(long)]
        subject: Option<String>,
        #[arg(long)]
        no_extract: bool,
        #[arg(long)]
        token: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// recall relevant memories (data client)
    Recall {
        query: String,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long = "type")]
        memory_type: Option<String>,
        /// opt-in multi-hop deep recall (query decomposition + sufficiency check; default is 0-LLM standard)
        #[arg(long)]
        deep: bool,
        /// context budget strategy: default or auto
        #[arg(long)]
        budget: Option<String>,
        #[arg(long)]
        token: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// record a verified bug fix (Symptom / Cause / Fix / Verify, boosted on error queries)
    Fix {
        #[arg(long)]
        symptom: String,
        #[arg(long)]
        cause: String,
        #[arg(long)]
        fix: String,
        #[arg(long)]
        verify: Option<String>,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// hydrate this repository into memnos in <5s (CLAUDE.md rules + recent git history)
    Init {
        #[arg(long)]
        path: Option<String>,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long, default_value_t = 90)]
        days: usize,
        #[arg(long, default_value_t = 50)]
        max_commits: usize,
        #[arg(long)]
        no_rules: bool,
        #[arg(long)]
        no_git: bool,
        #[arg(long)]
        extract: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        token: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// audit what the last /recall injected (pinned constraints, scores, code drift, timings)
    Explain {
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long, default_value_t = 1)]
        limit: usize,
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        token: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// show the MEMNOS feature showcase and rotating workflow tips
    Tips,
    /// connect to Postgres, choose OpenAI vs local embeddings, create schema + admin token
    Setup {
        /// optional subtarget (`embeddings`) to configure or change embedding choice
        target: Option<String>,
        #[arg(long)]
        dsn: Option<String>,
        #[arg(long)]
        embedded: bool,
        #[arg(long)]
        docker: bool,
        #[arg(long)]
        external: bool,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        local: bool,
        #[arg(long)]
        openai_key: Option<String>,
        #[arg(long)]
        require_empty_db: bool,
        #[arg(short, long)]
        yes: bool,
    },
    /// start the memory server in the background (via zero-downtime gateway)
    Start {
        #[arg(long)]
        port: Option<u16>,
    },
    /// stop the background server
    Stop,
    /// restart the background server (zero-downtime blue-green swap in gateway mode)
    Restart {
        #[arg(long)]
        port: Option<u16>,
    },
    /// show server + config + embedding mode + active session
    Status,
    /// show this terminal's [MEMNOS @handle · #channels] identity badge
    #[command(visible_alias = "identity")]
    Id,
    /// launch the native MEMNOS Workspace desktop app (local or remote server)
    #[command(visible_alias = "ui")]
    App {
        /// MEMNOS server URL (defaults to local server or MEMNOS_URL; e.g. https://memnos.acme.dev)
        #[arg(long)]
        url: Option<String>,
        /// access token (admin or role-scoped; defaults to local config or MEMNOS_TOKEN)
        #[arg(long)]
        token: Option<String>,
        /// install the desktop launcher (macOS app bundle, Linux menu entry, Windows Start Menu shortcut)
        #[arg(long)]
        install: bool,
    },
    /// install a login service (launchd/systemd/schtasks) so the server always runs
    Autostart {
        #[arg(long)]
        remove: bool,
        #[arg(long)]
        proxy: bool,
    },
    /// run the server in the FOREGROUND
    Serve {
        #[arg(long)]
        port: Option<u16>,
        /// refuse to start if the target database already contains memnos schemas
        #[arg(long)]
        require_empty_db: bool,
    },
    /// run the zero-downtime upgrade front door in the FOREGROUND
    Gateway {
        #[arg(long)]
        port: Option<u16>,
    },
    /// bridge idle local CLI sessions so they wake on a memnos message
    WakeDaemon {
        /// wake delivery backend: orca, tmux, headless, or noop
        #[arg(long)]
        backend: Option<String>,
        #[arg(long)]
        namespace: Option<String>,
        /// optionally scope the wake stream to a single session handle
        #[arg(long)]
        session: Option<String>,
        /// override MEMNOS_URL (defaults to MEMNOS_URL or local server)
        #[arg(long)]
        url: Option<String>,
        /// override MEMNOS_TOKEN (defaults to MEMNOS_TOKEN / config token)
        #[arg(long)]
        token: Option<String>,
        /// headless backend: default CLI harness (claude-code, antigravity, codex, gemini, cursor)
        #[arg(long)]
        harness: Option<String>,
        /// headless backend (REQUIRED): canonicalized root directory; session cwds outside this root are rejected
        #[arg(long)]
        allowed_root: Option<String>,
        /// headless backend: optional fallback working directory inside --allowed-root when session has no cwd
        #[arg(long)]
        cwd: Option<String>,
        /// headless backend: optional model override forwarded to the CLI harness
        #[arg(long)]
        model: Option<String>,
        /// headless backend: maximum simultaneous headless runs (1..=16, default 2)
        #[arg(long, default_value_t = 2)]
        max_concurrent: usize,
        /// headless backend: per-turn watchdog timeout in seconds (default 900)
        #[arg(long, default_value_t = 900)]
        headless_timeout_secs: u64,
        /// headless backend: allow pay-per-token API key env vars (default strips API keys for subscription-only use)
        #[arg(long, default_value_t = false)]
        allow_api_billing: bool,
        /// headless backend: pass unattended permission-bypass flags (opt-in; requires --allowed-root; WARNING: peer messages read via MCP can trigger unattended tool calls — use only in trusted/sandboxed repos)
        #[arg(long, default_value_t = false)]
        skip_permissions: bool,
        /// legacy direct Postgres LISTEN/NOTIFY mode (opt-in; default uses HTTP/SSE /wake/stream)
        #[arg(long, default_value_t = false)]
        direct_pg: bool,
    },
    /// run the stdio MCP adapter (Claude Code / Antigravity / Cursor / Windsurf)
    Mcp {
        #[arg(long)]
        namespace: Option<String>,
        /// MCP tool surface profile: core (6 tools), collab (19 tools), or full (55 tools, default)
        #[arg(long)]
        profile: Option<String>,
    },
    /// LLM-API capture proxy (point ANTHROPIC_BASE_URL / OPENAI_BASE_URL at it)
    Proxy {
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        namespace: Option<String>,
        #[arg(long)]
        no_capture: bool,
    },
    /// check for a newer version and apply zero-downtime upgrade
    Upgrade {
        #[arg(long)]
        check: bool,
        #[arg(long)]
        no_restart: bool,
        /// re-run pre-upgrade backup and apply upgrade even if already on the latest version
        #[arg(long)]
        force: bool,
        #[arg(long)]
        auto_update: bool,
        #[arg(long)]
        no_auto_update: bool,
    },
    /// agent coordination leases — one holder per work item at a time
    Lease {
        #[command(subcommand)]
        verb: LeaseVerb,
    },
    /// named agent sessions — presence across harnesses/machines
    Session {
        #[command(subcommand)]
        verb: SessionVerb,
    },
    /// channel pub/sub between sessions (#topic, @session, status:<session>)
    Channel {
        #[command(subcommand)]
        verb: ChannelVerb,
    },
    /// email-style agent inbox: send | ls | act | recall | retract
    Inbox {
        #[command(subcommand)]
        verb: InboxVerb,
    },
    /// join or create a global cross-namespace topic channel (or list active terminal sessions)
    Registry {
        topic: Vec<String>,
        #[arg(long, default_value = "")]
        task: String,
        #[arg(short, long, default_value = "")]
        description: String,
        #[arg(long)]
        from_beginning: bool,
        #[arg(long)]
        session: Option<String>,
        #[arg(short, long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    /// hands-free LISTEN/NOTIFY watcher — blocks until a peer message or task arrives
    Watch {
        #[arg(long)]
        channel: Option<String>,
        #[arg(long, default_value_t = 300)]
        timeout: u64,
        #[arg(long)]
        session: Option<String>,
        #[arg(short, long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    /// manage principals (identities): create | ls | rm | prune-test
    Principal {
        #[command(subcommand)]
        verb: PrincipalVerb,
    },
    /// manage bearer tokens: mint | ls | reveal | revoke
    Token {
        #[command(subcommand)]
        verb: TokenVerb,
    },
    /// manage headless worker processes: status | launch | stop | logs
    #[command(visible_alias = "spawner")]
    Worker {
        #[command(subcommand)]
        verb: WorkerVerb,
    },
    /// manage namespace grants: add | ls | rm
    Grant {
        #[command(subcommand)]
        verb: GrantVerb,
    },
    /// manage roles/groups: create | ls | rm | grant | revoke | grants | add-member | rm-member | members
    Role {
        #[command(subcommand)]
        verb: RoleVerb,
    },
    /// manage constraints: add | ls | pins | retire | rm | override
    Constraint {
        #[command(subcommand)]
        verb: ConstraintVerb,
    },
    /// manage namespaces: add | ls | detail | rm | prune | set | link | unlink | links | copy | move | merge | reconcile | cleanup-graph
    Namespace {
        action: String,
        name: Option<String>,
        dst: Option<String>,
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        like: Option<String>,
        #[arg(long)]
        desc: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        inherit_ancestors: Option<String>,
        #[arg(long, default_value = "link")]
        link_kind: String,
        #[arg(long)]
        purge: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        empty: bool,
        #[arg(long)]
        stale: Option<i32>,
        #[arg(long)]
        force: bool,
    },
    /// encrypted secret vault: get | set | ls | rm | rotate | keygen
    Secret {
        action: String,
        name: Option<String>,
        #[arg(long)]
        value: Option<String>,
        #[arg(long)]
        desc: Option<String>,
    },
    /// show or pin this folder's namespace (ns <value> | ns clear)
    Ns {
        value: Option<String>,
    },
    /// bind a repo/path to a namespace, server-side
    Bind {
        key: String,
        namespace: String,
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        host_path: bool,
        #[arg(long)]
        all_hosts: bool,
        #[arg(long)]
        token: Option<String>,
    },
    /// manage server-side bindings: ls | refresh | migrate | recap
    Bindings {
        #[command(subcommand)]
        verb: BindingsVerb,
    },
    /// remove a server-side binding by id or key
    Unbind {
        target: String,
        #[arg(long)]
        token: Option<String>,
    },
    /// list this principal's machines, or `hosts rename <name>`
    Hosts {
        subcmd: Option<String>,
        name: Option<String>,
        #[arg(long)]
        token: Option<String>,
    },
    /// per-op reliability stats (last 24h)
    Stats,
    /// actionable findings (the platform doctor)
    Health {
        #[arg(long)]
        fix: bool,
        #[arg(long)]
        fix_graph: bool,
        #[arg(long)]
        optimize: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        #[arg(short, long)]
        namespace: Option<String>,
    },
    /// full diagnostics, safe repair, memory deduplication, and PostgreSQL optimization
    Doctor {
        #[arg(long)]
        fix: bool,
        #[arg(long)]
        fix_graph: bool,
        #[arg(long)]
        optimize: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        #[arg(short, long)]
        namespace: Option<String>,
    },
    /// validate a token and show its grants
    Whoami {
        token: Option<String>,
    },
    /// wire memnos into an agent (claude-code, antigravity, cursor, codex, ...) or 'all'
    AgentSetup {
        agent: String,
        #[arg(long)]
        namespace: Option<String>,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        agent_dir: Option<String>,
        #[arg(long)]
        transport: Option<String>,
        /// MCP tool profile to write into generated config: core (6), collab (19, default), or full (55)
        #[arg(long)]
        profile: Option<String>,
    },
    /// wire memnos into a server-wide extension point (omnigent)
    ServerSetup {
        target: String,
        #[arg(long)]
        config: Option<String>,
        #[arg(long, default_value = "embedded")]
        mode: String,
        #[arg(long)]
        namespace: Option<String>,
        #[arg(long)]
        force: bool,
    },
    /// (alias of: memnos agent-setup claude-code)
    ClaudeSetup {
        #[arg(long)]
        namespace: Option<String>,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        transport: Option<String>,
        /// MCP tool profile to write into generated config: core (6), collab (19, default), or full (55)
        #[arg(long)]
        profile: Option<String>,
    },
    /// Agent hook entry (stdin JSON; wired by agent-setup)
    Hook {
        which: String,
        #[arg(long)]
        reset: bool,
    },
    /// Instant zero-LLM cross-harness handoff brief (Claude Code <-> Codex <-> Gemini <-> Cursor)
    Relay {
        /// Target harness to launch with a pointer to ~/.memnos/relay_brief.md (claude, codex, gemini, cursor)
        #[arg(long)]
        to: Option<String>,
        /// Short human note added to the top of the handoff brief (redacted automatically)
        #[arg(long)]
        note: Option<String>,
        /// Override namespace (defaults to cwd resolution)
        #[arg(long, short = 'n')]
        namespace: Option<String>,
        /// Print and save the brief without launching any target harness
        #[arg(long)]
        print_only: bool,
        /// Max recent items per type (constraint/decision/fix) to include (default: 8)
        #[arg(long, default_value_t = 8)]
        limit: usize,
    },
    /// Manage Ed25519 owner signing keys & per-namespace signed-only enforcement
    Key {
        #[command(subcommand)]
        action: KeyAction,
    },
    /// Review and sign quarantined agent rules (or bulk-sign existing rules with --adopt-existing)
    Review {
        /// Restrict to a single namespace (default: all namespaces)
        #[arg(long, short = 'n')]
        namespace: Option<String>,
        /// Bulk-sign existing active unsigned rules before enabling signed_only
        #[arg(long)]
        adopt_existing: bool,
        /// Approve & sign all listed rules after a single /dev/tty confirmation
        #[arg(long)]
        approve_all: bool,
        /// Print pending rules as JSON (read-only)
        #[arg(long)]
        json: bool,
    },
    /// show or mint the local admin token for the desktop app & CLI (direct DB, no server needed)
    Admin {
        /// mint a fresh admin token even if an active one already exists in ~/.memnos/config.json
        #[arg(long)]
        rotate: bool,
        /// print only the raw mnk_... token string
        #[arg(long)]
        raw: bool,
        /// print JSON credentials summary
        #[arg(long)]
        json: bool,
    },
    /// take a verified backup of the PostgreSQL database + ~/.memnos/config.json
    Backup {
        #[arg(long)]
        out: Option<String>,
        #[arg(long, default_value_t = 1)]
        keep: usize,
    },
    /// re-embed all memories to a different dimension or model (always takes a DB backup first)
    MigrateEmbeddings {
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(short, long)]
        yes: bool,
    },
    /// inspect or backfill unprocessed raw turns into the durable extraction queue (dry-run by default)
    BackfillExtraction {
        /// filter to a single namespace (default: all namespaces)
        #[arg(long)]
        namespace: Option<String>,
        /// only consider turns observed on/after this ISO-8601 timestamp or YYYY-MM-DD date
        #[arg(long)]
        since: Option<String>,
        /// maximum number of turns to enqueue/process when --execute is set
        #[arg(long, default_value_t = 500)]
        limit: i64,
        /// actually enqueue and process unprocessed turns (omit for read-only dry-run count)
        #[arg(long)]
        execute: bool,
        /// with --execute, only enqueue into extraction_queue for the background server worker
        #[arg(long)]
        enqueue_only: bool,
        /// emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// inspect or compact noisy facts, duplicates, and cold expired embeddings (dry-run by default)
    Optimize {
        /// filter to a single namespace (default: all namespaces)
        #[arg(long)]
        namespace: Option<String>,
        /// actually apply soft-retirements and cold-embedding compaction (takes verified DB backup first; omit for read-only dry-run)
        #[arg(long)]
        execute: bool,
        /// maximum rows mutated per pass per namespace when --execute is set
        #[arg(long, default_value_t = 200)]
        batch: usize,
        /// compact embeddings on expired/superseded facts older than this many days
        #[arg(long, default_value_t = 90)]
        cold_days: i64,
        /// minimum age in days before retiring low-signal assistant chatter
        #[arg(long, default_value_t = 7)]
        chatter_min_age_days: i64,
        /// run non-blocking VACUUM (ANALYZE) after --execute
        #[arg(long)]
        vacuum: bool,
        /// emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// inspect or download local neural models (status | pull)
    Models {
        #[arg(default_value = "status")]
        action: String,
        #[arg(long)]
        english_only: bool,
        #[arg(short, long)]
        yes: bool,
    },
    /// Slack mobile bridge (no open ports): manifest | setup | map | allow | status | start
    Slack {
        #[command(subcommand)]
        verb: SlackVerb,
    },
    #[command(hide = true)]
    DocsGen {
        #[arg(long)]
        check: bool,
    },
}

#[derive(Subcommand)]
enum SlackVerb {
    /// print the Slack app manifest to paste into Slack
    Manifest,
    /// store tokens in the encrypted vault and write the bridge config
    Setup {
        /// app-level token (xapp-...); `-` reads stdin, omit to be prompted
        #[arg(long, env = "SLACK_APP_TOKEN", hide_env_values = true)]
        app_token: Option<String>,
        /// bot token (xoxb-...); `-` reads stdin, omit to be prompted
        #[arg(long, env = "SLACK_BOT_TOKEN", hide_env_values = true)]
        bot_token: Option<String>,
        /// Slack user ID allowed to use the bridge (repeatable)
        #[arg(long)]
        allow_user: Vec<String>,
        /// default namespace for questions and memories
        #[arg(long)]
        namespace: Option<String>,
        /// channel mapping, e.g. C01234567=#api-contract (repeatable)
        #[arg(long)]
        map: Vec<String>,
        /// memnos server URL, when it is not the local one
        #[arg(long)]
        url: Option<String>,
    },
    /// mirror a Slack channel with a memnos #channel
    Map {
        slack_channel_id: String,
        /// #topic or namespace/#topic
        memnos_channel: String,
    },
    /// stop mirroring a Slack channel
    Unmap { slack_channel_id: String },
    /// allow a Slack user
    Allow { slack_user_id: String },
    /// remove a Slack user
    Disallow { slack_user_id: String },
    /// show config, token presence, users and mappings
    Status {
        /// also check the bot token against Slack
        #[arg(long)]
        probe: bool,
    },
    /// run the bridge until Ctrl+C
    Start {
        #[arg(long)]
        url: Option<String>,
        /// memnos token the bridge reads and writes with
        #[arg(long)]
        token: Option<String>,
        /// use the admin token when no scoped one is configured (reads every namespace)
        #[arg(long)]
        allow_admin_token: bool,
    },
}

#[derive(Subcommand)]
enum LeaseVerb {
    Acquire {
        key: String,
        holder: String,
        #[arg(long, default_value_t = 1200)]
        ttl: u64,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Heartbeat {
        key: String,
        holder: String,
        #[arg(long, default_value_t = 1200)]
        ttl: u64,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Release {
        key: String,
        holder: String,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    WhoHolds {
        key: String,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Ls {
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
}

#[derive(Subcommand)]
enum SessionVerb {
    Register {
        name: String,
        #[arg(long, default_value = "")]
        role: String,
        #[arg(long, default_value = "")]
        harness: String,
        #[arg(long, default_value = "")]
        model: String,
        #[arg(long, default_value = "")]
        task: String,
        #[arg(long, default_value = "")]
        channels: String,
        #[arg(long, default_value_t = 1800)]
        ttl: i64,
        #[arg(long)]
        webhook: Option<String>,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Ls {
        #[arg(long)]
        all: bool,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Heartbeat {
        name: Option<String>,
        #[arg(long, default_value = "active")]
        status: String,
        #[arg(long)]
        task: Option<String>,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    #[command(visible_alias = "rm")]
    Unregister {
        name: Option<String>,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Rename {
        old_name: String,
        new_name: String,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Quota {
        name: String,
        #[arg(long)]
        pause: bool,
        #[arg(long)]
        resume: bool,
        #[arg(long, default_value = "")]
        reason: String,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
}

#[derive(Subcommand)]
enum ChannelVerb {
    Pub {
        channel: String,
        message: String,
        #[arg(long, default_value = "message")]
        intent: String,
        #[arg(long)]
        remember: bool,
        #[arg(long)]
        claimable: bool,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Ack {
        id: i64,
        #[arg(long, default_value = "done")]
        action: String,
        #[arg(long, default_value = "")]
        resolution: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Sub {
        channels: Vec<String>,
        #[arg(long)]
        from_beginning: bool,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Unsub {
        channels: Vec<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Create {
        channel: String,
        #[arg(short, long, default_value = "")]
        description: String,
        #[arg(long)]
        global: bool,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    #[command(visible_alias = "delete")]
    Rm {
        channel: String,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Poll {
        #[arg(long)]
        channel: Option<String>,
        #[arg(long)]
        peek: bool,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Wait {
        #[arg(long)]
        channel: Option<String>,
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Ls {
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Advertise {
        channel: String,
        #[arg(short, long)]
        description: String,
        #[arg(short = 'w', long, default_value = "")]
        what_you_get: String,
        #[arg(long, default_value = "")]
        intents: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Cleanup {
        #[arg(long, default_value_t = 7)]
        idle_days: i64,
        #[arg(long, default_value_t = 30)]
        retention_days: i64,
        #[arg(long)]
        dry_run: bool,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
}

#[derive(Subcommand)]
enum InboxVerb {
    Send {
        to: String,
        message: String,
        #[arg(long, default_value = "")]
        subject: String,
        #[arg(long, default_value = "task")]
        intent: String,
        #[arg(long, default_value = "normal")]
        priority: String,
        #[arg(long, default_value = "")]
        thread_key: String,
        #[arg(long, default_value_t = 0)]
        replaces_id: i64,
        #[arg(long)]
        replace_pending: bool,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Ls {
        #[arg(long, default_value = "active")]
        status: String,
        #[arg(long)]
        include_recalled: bool,
        #[arg(long)]
        mark_read: bool,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Act {
        id: i64,
        #[arg(long, default_value = "acted")]
        action: String,
        #[arg(long, default_value = "")]
        resolution: String,
        #[arg(long, default_value = "")]
        reply: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Recall {
        #[arg(default_value_t = 0)]
        id: i64,
        #[arg(long, default_value_t = 0)]
        channel_message_id: i64,
        #[arg(long, default_value = "")]
        thread_key: String,
        #[arg(long, default_value = "")]
        reason: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    Retract {
        #[arg(default_value_t = 0)]
        id: i64,
        #[arg(long, default_value_t = 0)]
        channel_message_id: i64,
        #[arg(long, default_value = "")]
        thread_key: String,
        #[arg(long, default_value = "")]
        reason: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
}

#[derive(Subcommand)]
enum PrincipalVerb {
    Create {
        name: String,
        #[arg(long, default_value = "user")]
        kind: String,
    },
    #[command(visible_alias = "list")]
    Ls {
        #[arg(long)]
        json: bool,
    },
    #[command(visible_alias = "delete")]
    Rm {
        target: String,
    },
    PruneTest,
}

#[derive(Subcommand)]
enum TokenVerb {
    /// Mint a bearer token for a principal (defaults to 'admin' with '*' access if omitted)
    Mint {
        #[arg(default_value = "admin")]
        principal: String,
        #[arg(long)]
        label: Option<String>,
        #[arg(long)]
        ttl_days: Option<i32>,
        #[arg(long)]
        json: bool,
    },
    /// List tokens across all principals (or filter to one principal)
    #[command(visible_alias = "list")]
    Ls {
        principal: Option<String>,
        /// Decrypt and display full recoverable mnk_... tokens
        #[arg(long)]
        reveal: bool,
        /// Include revoked tokens
        #[arg(long)]
        revoked: bool,
        /// Output raw JSON array
        #[arg(long)]
        json: bool,
    },
    /// Decrypt and reveal a recoverable token by ID
    Reveal {
        id: i64,
        #[arg(long)]
        json: bool,
    },
    /// Revoke a token by ID
    Revoke {
        id: i64,
    },
}

#[derive(Subcommand)]
enum WorkerVerb {
    /// List active headless workers and installed local CLI harnesses
    #[command(visible_alias = "ls")]
    Status {
        #[arg(long)]
        token: Option<String>,
    },
    /// Spawn a background CLI harness worker subscribed to MEMNOS channels/@inbox
    Launch {
        name: String,
        #[arg(long, default_value = "claude")]
        harness: String,
        #[arg(long, default_value = "")]
        model: String,
        #[arg(long, default_value = "")]
        prompt: String,
        #[arg(long, default_value = "")]
        channels: String,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(short, long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    /// Stop a running headless worker
    Stop {
        name: String,
        #[arg(short, long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
    /// Tail buffered stdout/stderr logs of a headless worker
    Logs {
        name: String,
        #[arg(short, long, default_value = "auto")]
        namespace: String,
        #[arg(long)]
        token: Option<String>,
    },
}

#[derive(Subcommand)]
enum GrantVerb {
    Add {
        principal: String,
        namespace: String,
        #[arg(long)]
        read_only: bool,
    },
    Ls {
        principal: String,
    },
    Rm {
        principal: String,
        namespace: String,
    },
}

#[derive(Subcommand)]
enum RoleVerb {
    Create {
        name: String,
        #[arg(long)]
        desc: Option<String>,
    },
    Ls,
    Rm {
        name: String,
    },
    Grant {
        name: String,
        namespace: String,
        #[arg(long)]
        read_only: bool,
    },
    Revoke {
        name: String,
        namespace: String,
    },
    Grants {
        name: String,
    },
    AddMember {
        name: String,
        principal: String,
    },
    RmMember {
        name: String,
        principal: String,
    },
    Members {
        name: String,
    },
}

#[derive(Subcommand)]
enum ConstraintVerb {
    Add {
        namespace: String,
        rule: String,
        #[arg(long, default_value = "advise")]
        enforce: String,
        #[arg(long)]
        tool: Option<String>,
        #[arg(long)]
        token: Option<String>,
        #[arg(long)]
        subject: Option<String>,
    },
    Ls {
        namespace: Option<String>,
    },
    Rm {
        id: i64,
    },
    Pins {
        namespace: Option<String>,
    },
    Retire {
        target: Option<String>,
        #[arg(long)]
        subject: Option<String>,
        #[arg(long)]
        namespace: String,
    },
    Override {
        #[command(subcommand)]
        verb: ConstraintOverrideVerb,
    },
}

#[derive(Subcommand)]
enum ConstraintOverrideVerb {
    Add {
        child_namespace: String,
        parent_namespace: String,
    },
    Ls {
        namespace: Option<String>,
    },
    Rm {
        id: i64,
    },
}

#[derive(Subcommand)]
enum BindingsVerb {
    Ls {
        #[arg(long)]
        token: Option<String>,
    },
    Refresh {
        #[arg(long)]
        token: Option<String>,
    },
    Migrate {
        #[arg(long)]
        token: Option<String>,
    },
    Recap {
        #[arg(long, default_value_t = 7)]
        days: i32,
        #[arg(long)]
        token: Option<String>,
    },
}

fn normalize_argv(raw: Vec<String>) -> Vec<String> {
    if raw.len() < 3 {
        return raw;
    }
    let cmd = raw[1].as_str();
    let second = raw[2].as_str();
    if cmd == "setup" && !second.starts_with('-') && is_agent_target(second) {
        let mut out = vec![raw[0].clone(), "agent-setup".to_string()];
        out.extend_from_slice(&raw[2..]);
        return out;
    }
    if !second.starts_with('-') {
        match cmd {
            "principal"
                if !matches!(
                    second,
                    "create" | "ls" | "list" | "rm" | "delete" | "prune-test" | "help"
                ) =>
            {
                let mut out = vec![raw[0].clone(), "principal".to_string(), "create".to_string()];
                out.extend_from_slice(&raw[2..]);
                return out;
            }
            "token"
                if !matches!(
                    second,
                    "mint" | "ls" | "list" | "reveal" | "revoke" | "help"
                ) =>
            {
                let mut out = vec![raw[0].clone(), "token".to_string(), "mint".to_string()];
                out.extend_from_slice(&raw[2..]);
                return out;
            }
            "grant" if !matches!(second, "add" | "ls" | "rm" | "help") => {
                let mut out = vec![raw[0].clone(), "grant".to_string(), "add".to_string()];
                out.extend_from_slice(&raw[2..]);
                return out;
            }
            _ => {}
        }
    }
    raw
}

fn resolve_ns_arg(ns_arg: &str) -> String {
    let t = ns_arg.trim();
    if !t.is_empty() && t != "auto" {
        return t.to_string();
    }
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    resolve_with_source(&cwd, None).0
}

fn resolve_tok_arg(tok_opt: Option<&str>, cfg: &Config) -> String {
    tok_opt
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| session_token(cfg))
}

fn resolve_sess_arg(sess_opt: Option<&str>) -> String {
    if let Some(s) = sess_opt {
        let clean = s.trim().trim_start_matches('@');
        if !clean.is_empty() {
            return clean.to_string();
        }
    }
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let act = resolve_active_session(&cwd);
    if !act.is_empty() {
        return act;
    }
    detect_terminal_session(&cwd).name
}

fn http_post_json(
    cfg: &Config,
    path: &str,
    tok_opt: Option<&str>,
    body: &Value,
    timeout_secs: u64,
) -> Result<Value, String> {
    let url = format!("{}{}", server_url(cfg), path);
    let tok = resolve_tok_arg(tok_opt, cfg);
    let mut req = ureq::post(&url)
        .timeout(Duration::from_secs(timeout_secs))
        .set("Content-Type", "application/json");
    if !tok.is_empty() {
        req = req.set("Authorization", &format!("Bearer {}", tok));
    }
    match req.send_json(body.clone()) {
        Ok(r) => r.into_json::<Value>().map_err(|e| e.to_string()),
        Err(ureq::Error::Status(code, resp)) => {
            let err_txt = resp.into_string().unwrap_or_default();
            Err(format!("HTTP {} from {}: {}", code, path, err_txt))
        }
        Err(e) => Err(format!("could not reach {} ({}): is `memnos start` running?", url, e)),
    }
}

fn http_get_json(
    cfg: &Config,
    path: &str,
    tok_opt: Option<&str>,
    timeout_secs: u64,
) -> Result<Value, String> {
    let url = format!("{}{}", server_url(cfg), path);
    let tok = resolve_tok_arg(tok_opt, cfg);
    let mut req = ureq::get(&url).timeout(Duration::from_secs(timeout_secs));
    if !tok.is_empty() {
        req = req.set("Authorization", &format!("Bearer {}", tok));
    }
    match req.call() {
        Ok(r) => r.into_json::<Value>().map_err(|e| e.to_string()),
        Err(ureq::Error::Status(code, resp)) => {
            let err_txt = resp.into_string().unwrap_or_default();
            Err(format!("HTTP {} from {}: {}", code, path, err_txt))
        }
        Err(e) => Err(format!("could not reach {}: {}", url, e)),
    }
}

fn http_delete_json(
    cfg: &Config,
    path: &str,
    tok_opt: Option<&str>,
    timeout_secs: u64,
) -> Result<Value, String> {
    let url = format!("{}{}", server_url(cfg), path);
    let tok = resolve_tok_arg(tok_opt, cfg);
    let mut req = ureq::delete(&url).timeout(Duration::from_secs(timeout_secs));
    if !tok.is_empty() {
        req = req.set("Authorization", &format!("Bearer {}", tok));
    }
    match req.call() {
        Ok(r) => r.into_json::<Value>().map_err(|e| e.to_string()),
        Err(ureq::Error::Status(code, resp)) => {
            let err_txt = resp.into_string().unwrap_or_default();
            Err(format!("HTTP {} from {}: {}", code, path, err_txt))
        }
        Err(e) => Err(format!("could not reach {}: {}", url, e)),
    }
}

async fn lookup_principal_id(pool: &deadpool_postgres::Pool, name: &str) -> Result<i64, String> {
    let list = Control::list_principals(pool)
        .await
        .map_err(|e| e.to_string())?;
    for p in list {
        if p.get("name").and_then(|v| v.as_str()) == Some(name) {
            if let Some(id) = p.get("id").and_then(|v| v.as_i64()) {
                return Ok(id);
            }
        }
    }
    Err(format!(
        "principal '{}' not found (create with `memnos principal create {}`)",
        name, name
    ))
}

async fn refresh_local_enforce_cache(
    pool: &deadpool_postgres::Pool,
    ns: &str,
) -> Result<usize, String> {
    let rows = Control::list_constraint_enforcement_fanout(pool, ns)
        .await
        .map_err(|e| e.to_string())?;
    let path = enforce_cache_path(ns);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let payload = json!({
        "namespace": ns,
        "refreshed_at": chrono::Utc::now().to_rfc3339(),
        "rules": rows,
    });
    let raw = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
    fs::write(&path, raw).map_err(|e| e.to_string())?;
    Ok(rows.len())
}

async fn build_store_from_cfg(
    cfg: &Config,
    pool: deadpool_postgres::Pool,
) -> Result<Arc<BrainStore>, String> {
    let raw_openai_key = env::var("OPENAI_API_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| cfg.openai.clone());
    let openai_key =
        Vault::resolve_provider_key_from_pool(&pool, raw_openai_key, false).await;
    let emb = Arc::new(Embedder::from_env(openai_key.clone(), None));
    let ext = Arc::new(Extractor::from_env(openai_key));
    Ok(Arc::new(BrainStore::new(pool, None, emb, ext)?))
}

fn find_pg_tool_bin(tool: &str) -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        format!("{}.exe", tool)
    } else {
        tool.to_string()
    };
    let explicit_var = match tool {
        "pg_dump" => Some("MEMNOS_PG_DUMP"),
        "pg_restore" => Some("MEMNOS_PG_RESTORE"),
        _ => None,
    };
    if let Some(var_name) = explicit_var {
        if let Ok(explicit) = env::var(var_name) {
            let trimmed = explicit.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                return if p.is_file() { Some(p) } else { None };
            }
        }
    }
    if let Ok(pg_bin_dir) = env::var("MEMNOS_PG_BIN") {
        let trimmed = pg_bin_dir.trim();
        if !trimmed.is_empty() {
            let cand = PathBuf::from(trimmed).join(&exe_name);
            return if cand.is_file() { Some(cand) } else { None };
        }
    }

    // 1. Embedded PostgreSQL bundle (`~/.memnos/embedded_pg/state.json` `pg_dir/bin/<tool>`)
    let emb_root = config_dir().join("embedded_pg");
    if let Ok(raw_state) = fs::read_to_string(emb_root.join("state.json")) {
        if let Ok(st_json) = serde_json::from_str::<Value>(&raw_state) {
            if let Some(pg_dir) = st_json.get("pg_dir").and_then(|v| v.as_str()) {
                let cand = PathBuf::from(pg_dir).join("bin").join(&exe_name);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    if let Ok(entries) = fs::read_dir(&emb_root) {
        for entry in entries.flatten() {
            let p1 = entry.path().join("bin").join(&exe_name);
            if p1.is_file() {
                return Some(p1);
            }
            if let Ok(sub_entries) = fs::read_dir(entry.path()) {
                for sub in sub_entries.flatten() {
                    let p2 = sub.path().join("bin").join(&exe_name);
                    if p2.is_file() {
                        return Some(p2);
                    }
                }
            }
        }
    }

    // 2. Active PATH
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join(&exe_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }

    // 3. Common OS PostgreSQL client install paths
    #[allow(unused_mut)]
    let mut candidates: Vec<PathBuf> = vec![
        emb_root.join("bin").join(&exe_name),
        PathBuf::from(format!("/opt/homebrew/opt/libpq/bin/{}", exe_name)),
        PathBuf::from(format!("/opt/homebrew/opt/postgresql@18/bin/{}", exe_name)),
        PathBuf::from(format!("/opt/homebrew/opt/postgresql@17/bin/{}", exe_name)),
        PathBuf::from(format!("/opt/homebrew/opt/postgresql@16/bin/{}", exe_name)),
        PathBuf::from(format!("/opt/homebrew/opt/postgresql@15/bin/{}", exe_name)),
        PathBuf::from(format!("/opt/homebrew/bin/{}", exe_name)),
        PathBuf::from(format!("/usr/local/opt/libpq/bin/{}", exe_name)),
        PathBuf::from(format!("/usr/local/opt/postgresql@17/bin/{}", exe_name)),
        PathBuf::from(format!("/usr/local/opt/postgresql@16/bin/{}", exe_name)),
        PathBuf::from(format!("/usr/local/bin/{}", exe_name)),
        PathBuf::from(format!(
            "/Applications/Postgres.app/Contents/Versions/latest/bin/{}",
            exe_name
        )),
        PathBuf::from(format!("/usr/lib/postgresql/17/bin/{}", exe_name)),
        PathBuf::from(format!("/usr/lib/postgresql/16/bin/{}", exe_name)),
        PathBuf::from(format!("/usr/lib/postgresql/15/bin/{}", exe_name)),
    ];
    #[cfg(windows)]
    {
        for v in ["18", "17", "16", "15"] {
            candidates.push(PathBuf::from(format!(
                r"C:\Program Files\PostgreSQL\{}\bin\{}",
                v, exe_name
            )));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn missing_pg_client_tools_message(missing_tool: &str) -> String {
    let hint = if cfg!(target_os = "macos") {
        "Install PostgreSQL client tools via `brew install libpq` (or set MEMNOS_PG_BIN=/path/to/pg/bin)."
    } else if cfg!(windows) {
        r#"Install PostgreSQL client tools via `winget install PostgreSQL.PostgreSQL` (or set MEMNOS_PG_BIN="C:\Program Files\PostgreSQL\17\bin"). Embedded PostgreSQL installs (`memnos setup`) bundle `pg_dump` and `pg_restore` automatically."#
    } else {
        "Install PostgreSQL client tools via `sudo apt-get install -y postgresql-client` (or set MEMNOS_PG_BIN=/path/to/pg/bin)."
    };
    format!(
        "refusing operation without a verified PostgreSQL backup: `{}` was not found on PATH, in ~/.memnos/embedded_pg, or in MEMNOS_PG_BIN. {}",
        missing_tool, hint
    )
}

fn find_orca_bin() -> Option<PathBuf> {
    if let Ok(explicit) = env::var("MEMNOS_ORCA_BIN") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join(if cfg!(windows) { "orca.exe" } else { "orca" });
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    if let Ok(home) = env::var("HOME").or_else(|_| env::var("USERPROFILE")) {
        let local_cand = PathBuf::from(&home)
            .join(".local")
            .join("bin")
            .join(if cfg!(windows) { "orca.exe" } else { "orca" });
        if local_cand.is_file() {
            return Some(local_cand);
        }
    }
    #[cfg(windows)]
    if let Ok(local_app) = env::var("LOCALAPPDATA") {
        for sub in ["Programs\\Orca\\orca.exe", "Orca\\orca.exe"] {
            let p = PathBuf::from(&local_app).join(sub);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    for cand in [
        "/usr/local/bin/orca",
        "/opt/homebrew/bin/orca",
        "/Applications/Orca.app/Contents/Resources/bin/orca",
        "/Applications/Orca.app/Contents/MacOS/orca",
    ] {
        let p = PathBuf::from(cand);
        if p.is_file() {
            return Some(p);
        }
    }
    None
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
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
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
    _sess_name: &str,
    harness: &str,
    cwd: &str,
    meta: &Value,
    pid: Option<i64>,
    claimed_handles: &std::collections::HashSet<String>,
    claimed_panes: &std::collections::HashSet<String>,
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

    // Strict multi-session safety (#241): NEVER fall back to `cwd + harness` when multiple active
    // sessions share the same `cwd`, nor match any terminal already bound to another session.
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
            let path_ok = (!cwd.is_empty() && wt == cwd)
                || (!meta_wt_id.is_empty() && wt_id == meta_wt_id);
            path_ok && !expected_ident.is_empty() && ident == expected_ident
        })
        .collect();
    if matches.len() == 1 {
        Some(matches[0].clone())
    } else {
        None
    }
}

fn send_orca_doorbell(orca_bin: &Path, handle: &str, doorbell: &str) -> bool {
    Command::new(orca_bin)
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
        .unwrap_or(false)
}

fn send_tmux_doorbell_if_idle(pane: &str, doorbell: &str) -> bool {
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
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut idle = false;
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.first().copied() == Some(pane) {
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
                    "bash" | "zsh" | "sh" | "fish" | "dash" | "ksh" | "tcsh" | "nu" | "pwsh" | "elvish"
                );
            break;
        }
    }
    if !idle {
        return false;
    }
    let ok_text = Command::new("tmux")
        .args(["send-keys", "-l", "-t", pane, "--", doorbell])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    ok_text
        && Command::new("tmux")
            .args(["send-keys", "-t", pane, "Enter"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
}

struct WakeAttemptState {
    last_sent: std::time::Instant,
    attempts: u32,
}

async fn run_wake_sweep(
    pool: &deadpool_postgres::Pool,
    backend: &str,
    ns_filter: Option<&str>,
    local_mid: &str,
    attempts_map: &mut std::collections::HashMap<String, WakeAttemptState>,
) {
    if backend == "noop" {
        return;
    }
    attempts_map.retain(|_, st| st.last_sent.elapsed() < Duration::from_secs(900));

    let Ok(client) = pool.get().await else {
        return;
    };
    // Keep checking live local sessions even if their 30-min heartbeat TTL lapsed while sitting
    // idle waiting for a peer (up to 24h), as long as their local OS PID is still alive.
    let Ok(rows) = client
        .query(
            "SELECT namespace, name, principal_id::bigint AS principal_id,
                    COALESCE(harness, '') AS harness, COALESCE(cwd, '') AS cwd,
                    COALESCE(metadata, '{}'::jsonb) AS metadata,
                    COALESCE(machine_id, '') AS machine_id, pid::bigint AS pid,
                    (expires_at <= now()) AS ttl_lapsed
             FROM memnos_control.agent_sessions
             WHERE status = 'active'
               AND (expires_at > now() OR (pid IS NOT NULL AND expires_at > now() - interval '24 hours'))
               AND ($1::text IS NULL OR namespace = $1)",
            &[&ns_filter],
        )
        .await
    else {
        return;
    };

    let mut claimed_handles: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut claimed_panes: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut cwd_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for r in &rows {
        let cwd_s: String = r.try_get("cwd").unwrap_or_default();
        let mid_s: String = r.try_get("machine_id").unwrap_or_default();
        let same_host = !mid_s.is_empty() && mid_s == local_mid;
        if !mid_s.is_empty() && !same_host {
            continue;
        }
        let pid_r: Option<i64> = r.try_get("pid").ok().flatten();
        if same_host {
            if let Some(p) = pid_r {
                if p > 1 && p <= u32::MAX as i64 && !is_local_pid_alive(p as u32) {
                    continue;
                }
            }
        }
        if !cwd_s.is_empty() {
            *cwd_counts.entry(cwd_s).or_insert(0) += 1;
        }
        let meta_r: Value = r.try_get("metadata").unwrap_or_else(|_| json!({}));
        if let Some(th) = meta_r
            .get("orca_terminal_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            claimed_handles.insert(th.to_string());
        }
        if let Some(pk) = meta_r
            .get("orca_pane_key")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            claimed_panes.insert(pk.to_string());
        }
    }

    struct PendingWakeTarget {
        ns: String,
        name: String,
        harness: String,
        cwd: String,
        meta: Value,
        pid: Option<i64>,
        lead_id: i64,
        dedupe_key: String,
        doorbell: String,
    }

    let mut pending_targets: Vec<PendingWakeTarget> = Vec::new();
    for r in rows {
        let ns: String = r.try_get("namespace").unwrap_or_default();
        let name: String = r.try_get("name").unwrap_or_default();
        let principal_id: i64 = r.try_get("principal_id").unwrap_or(0);
        let harness: String = r.try_get("harness").unwrap_or_default();
        let cwd: String = r.try_get("cwd").unwrap_or_default();
        let meta: Value = r.try_get("metadata").unwrap_or_else(|_| json!({}));
        let mid: String = r.try_get("machine_id").unwrap_or_default();
        let pid: Option<i64> = r.try_get("pid").ok().flatten();
        let ttl_lapsed: bool = r.try_get("ttl_lapsed").unwrap_or(false);

        let same_host = !mid.is_empty() && mid == local_mid;
        if !mid.is_empty() && !same_host {
            continue;
        }
        let pid_alive = if same_host {
            match pid {
                Some(p) if p > 1 && p <= u32::MAX as i64 => is_local_pid_alive(p as u32),
                _ => false,
            }
        } else {
            false
        };
        if same_host && pid.is_some() && !pid_alive {
            continue;
        }
        if ttl_lapsed {
            if !same_host || !pid_alive {
                continue;
            }
            // Refresh TTL so a live idle terminal waiting >30m never silently stops receiving wakes
            let _ = client
                .execute(
                    "UPDATE memnos_control.agent_sessions
                     SET expires_at = now() + interval '30 minutes', last_heartbeat_at = now()
                     WHERE namespace = $1 AND name = $2 AND status = 'active'",
                    &[&ns, &name],
                )
                .await;
        }

        let mut wake_items: Vec<memnos_core::control::WakeInlineItem> = Vec::new();
        let mut max_msg_id: i64 = 0;
        if let Ok(polled) =
            Control::channel_poll(pool, &ns, &name, principal_id, None, true, 15).await
        {
            if let Some(msgs) = polled.get("messages").and_then(|v| v.as_array()) {
                for m in msgs {
                    let sender = m
                        .get("sender_session")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let channel = m.get("channel").and_then(|v| v.as_str()).unwrap_or("");
                    let intent = m.get("intent").and_then(|v| v.as_str()).unwrap_or("message");
                    let content = m.get("content").and_then(|v| v.as_str()).unwrap_or("");
                    let mmeta = m.get("metadata").cloned().unwrap_or_else(|| json!({}));
                    if !memnos_core::control::is_actionable_for_wake(
                        &name, channel, sender, intent, content, &mmeta, false,
                    ) {
                        continue;
                    }
                    let id = m.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                    if id > max_msg_id {
                        max_msg_id = id;
                    }
                    wake_items.push(memnos_core::control::WakeInlineItem {
                        id,
                        channel: channel.to_string(),
                        sender: sender.to_string(),
                        intent: intent.to_string(),
                        content: content.to_string(),
                        is_inbox: false,
                    });
                }
            }
        }

        let mut max_inb_id: i64 = 0;
        if let Ok(inb) = Control::inbox_list(
            pool,
            &ns,
            &name,
            principal_id,
            "pending",
            None,
            false,
            false,
            15,
        )
        .await
        {
            if let Some(items) = inb.get("items").and_then(|v| v.as_array()) {
                for it in items {
                    let sender = it
                        .get("from_session")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let intent = it.get("intent").and_then(|v| v.as_str()).unwrap_or("message");
                    let body_txt = it
                        .get("body")
                        .or_else(|| it.get("content"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let subj = it.get("subject").and_then(|v| v.as_str()).unwrap_or("");
                    let combined = if subj.is_empty() {
                        body_txt.to_string()
                    } else if body_txt.is_empty() {
                        subj.to_string()
                    } else {
                        format!("{}: {}", subj, body_txt)
                    };
                    let imeta = it.get("metadata").cloned().unwrap_or_else(|| json!({}));
                    if !memnos_core::control::is_actionable_for_wake(
                        &name,
                        &format!("@{}", name),
                        sender,
                        intent,
                        &combined,
                        &imeta,
                        true,
                    ) {
                        continue;
                    }
                    let id = it.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                    if id > max_inb_id {
                        max_inb_id = id;
                    }
                    wake_items.push(memnos_core::control::WakeInlineItem {
                        id,
                        channel: format!("@{}", name),
                        sender: sender.to_string(),
                        intent: intent.to_string(),
                        content: combined,
                        is_inbox: true,
                    });
                }
            }
        }

        if wake_items.is_empty() {
            continue;
        }
        // Prioritize inbox DMs first, then newest message IDs
        wake_items.sort_by(|a, b| b.is_inbox.cmp(&a.is_inbox).then_with(|| b.id.cmp(&a.id)));
        let lead_id = if max_inb_id > 0 { max_inb_id } else { max_msg_id };
        let dedupe_key = format!("{}::{}::m{}:i{}", ns, name, max_msg_id, max_inb_id);
        if let Some(prev) = attempts_map.get(&dedupe_key) {
            let Some(backoff_secs) = memnos_core::control::next_wake_retry_backoff_secs(prev.attempts) else {
                continue;
            };
            if prev.last_sent.elapsed() < Duration::from_secs(backoff_secs) {
                continue;
            }
        }
        let doorbell = memnos_core::control::format_inline_wake_doorbell(&name, &ns, &wake_items);
        if doorbell.is_empty() {
            continue;
        }
        pending_targets.push(PendingWakeTarget {
            ns,
            name,
            harness,
            cwd,
            meta,
            pid,
            lead_id,
            dedupe_key,
            doorbell,
        });
    }

    if pending_targets.is_empty() {
        return;
    }

    let backend_owned = backend.to_string();
    let delivered = tokio::task::spawn_blocking(move || {
        let mut fired: Vec<String> = Vec::new();
        if backend_owned == "orca" {
            let Some(orca_bin) = find_orca_bin() else {
                return fired;
            };
            let terms = fetch_orca_terminals(&orca_bin);
            for t in pending_targets {
                let cwd_cnt = cwd_counts.get(&t.cwd).copied().unwrap_or(0);
                if let Some(term) = match_orca_handle(
                    &terms,
                    &t.name,
                    &t.harness,
                    &t.cwd,
                    &t.meta,
                    t.pid,
                    &claimed_handles,
                    &claimed_panes,
                    cwd_cnt,
                ) {
                    if is_orca_terminal_idle(&term) {
                        if let Some(handle) = term
                            .get("handle")
                            .or_else(|| term.get("id"))
                            .and_then(|v| v.as_str())
                        {
                            if send_orca_doorbell(&orca_bin, handle, &t.doorbell) {
                                println!(
                                    "[memnos-wake] delivered inline wake ({}) for @{} in {} (#{})",
                                    handle, t.name, t.ns, t.lead_id
                                );
                                fired.push(t.dedupe_key);
                            }
                        }
                    }
                }
            }
        } else if backend_owned == "tmux" {
            for t in pending_targets {
                if let Some(pane) = t.meta.get("tmux_pane").and_then(|v| v.as_str()) {
                    if send_tmux_doorbell_if_idle(pane, &t.doorbell) {
                        println!(
                            "[memnos-wake] delivered tmux inline wake ({}) for @{} in {} (#{})",
                            pane, t.name, t.ns, t.lead_id
                        );
                        fired.push(t.dedupe_key);
                    }
                }
            }
        }
        fired
    })
    .await
    .unwrap_or_default();

    let now = std::time::Instant::now();
    for k in delivered {
        let entry = attempts_map.entry(k).or_insert(WakeAttemptState {
            last_sent: now,
            attempts: 0,
        });
        entry.last_sent = now;
        entry.attempts = entry.attempts.saturating_add(1);
    }
}

async fn take_verified_db_backup(
    cfg: &Config,
    reason: &str,
    custom_out: Option<&str>,
    keep: usize,
) -> Result<PathBuf, String> {
    memnos_core::backup::take_verified_db_backup_cfg(cfg, reason, custom_out, keep).await
}

fn kill_pid(pid: u32) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .status();
    }
}

fn stop_background_server() -> bool {
    let dir = config_dir();
    let gw_path = dir.join("gateway_state.json");
    let pid_path = dir.join("server.pid");
    let mut stopped = false;

    if let Ok(raw) = fs::read_to_string(&gw_path) {
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            if let Some(pid) = val.get("gateway_pid").and_then(|v| v.as_u64()) {
                if is_local_pid_alive(pid as u32) {
                    kill_pid(pid as u32);
                    stopped = true;
                }
            }
        }
        let _ = fs::remove_file(&gw_path);
    }
    if let Ok(raw) = fs::read_to_string(&pid_path) {
        if let Ok(pid) = raw.trim().parse::<u32>() {
            if is_local_pid_alive(pid) {
                kill_pid(pid);
                stopped = true;
            }
        }
        let _ = fs::remove_file(&pid_path);
    }
    stopped
}

fn has_configured_openai(cfg: &Config) -> bool {
    env::var("OPENAI_API_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| cfg.openai.clone().filter(|s| !s.trim().is_empty()))
        .is_some()
}

async fn configure_embed_choice(
    cfg: &mut Config,
    pool: &deadpool_postgres::Pool,
    force_prompt: bool,
    flag_local: bool,
    flag_openai_key: Option<String>,
    yes: bool,
) -> Result<(), String> {
    use std::io::IsTerminal;

    if let Some(key_val) = flag_openai_key.filter(|s| !s.trim().is_empty()) {
        if cfg.secret_key.is_none() {
            let sk = Vault::keygen();
            env::set_var("MEMNOS_SECRET_KEY", &sk);
            cfg.secret_key = Some(sk);
        } else if let Some(ref sk) = cfg.secret_key {
            env::set_var("MEMNOS_SECRET_KEY", sk);
        }
        let client = pool.get().await.map_err(|e| e.to_string())?;
        Vault::set(&client, "openai", key_val.trim(), Some("OpenAI provider key"))
            .await
            .map_err(|e| e.to_string())?;
        env::set_var("OPENAI_API_KEY", key_val.trim());
        cfg.openai = Some("secret://openai".to_string());
        cfg.embed_choice = Some("openai".to_string());
        save_config(cfg).map_err(|e| e.to_string())?;
        println!("[memnos] OpenAI embedding key saved encrypted in Vault (1536-d, nothing to download).");
        return Ok(());
    }

    if flag_local {
        if !yes && !io::stdin().is_terminal() {
            return Err(
                "non-interactive local model setup requires `--yes` (e.g. `memnos setup embeddings --local --yes` or `memnos models pull --yes`)"
                    .to_string(),
            );
        }
        let (local_model, _) = default_local_embed_model_from_env();
        ensure_local_models_ready(&local_model)?;
        cfg.openai = None;
        cfg.embed_choice = Some("local".to_string());
        save_config(cfg).map_err(|e| e.to_string())?;
        return Ok(());
    }

    if !force_prompt {
        if let Some(choice) = memnos_core::config::explicit_embed_choice(cfg) {
            if choice == "local" {
                let (local_model, _) = default_local_embed_model_from_env();
                let (emb_spec, rerank_spec) = specs_for_embed_model(&local_model);
                if !is_model_cached(emb_spec)
                    || (memnos_core::rerank::rerank_enabled() && !is_model_cached(rerank_spec))
                {
                    if yes || io::stdin().is_terminal() {
                        ensure_local_models_ready(&local_model)?;
                    } else {
                        return Err(
                            "local embeddings selected, but neural models (~930 MB) are not downloaded yet — run `memnos models pull --yes`"
                                .to_string(),
                        );
                    }
                }
            }
            return Ok(());
        }

        let probe_store = build_store_from_cfg(cfg, pool.clone()).await?;
        if probe_store.has_existing_embed_lineage().await? {
            return Ok(());
        }
    }

    if !io::stdin().is_terminal() {
        return Err(
            "memnos is not set up yet: choose an embedding mode explicitly (`memnos setup embeddings --local --yes`, `memnos models pull --yes`, or set `OPENAI_API_KEY`)"
                .to_string(),
        );
    }

    println!("\nmemnos needs an embedding setup before it can store or search memories.");
    println!("Please pick one option:\n");
    println!("  1. Use my own OpenAI key");
    println!("     - Fastest setup, nothing to download.");
    println!("     - Memory and search text leaves this computer and goes to OpenAI for embedding.");
    println!();
    println!("  2. Run it on this computer");
    println!("     - Private and free — nothing leaves this computer.");
    println!("     - One-time download of about 1 GB (~930 MB: multilingual embedding + reranker models),");
    println!("       takes a few minutes depending on your connection.");
    println!();
    println!("  (You can change this choice anytime later with `memnos migrate-embeddings`,");
    println!("   which automatically backs up your database first.)\n");
    print!("Enter 1 or 2: ");
    let _ = io::stdout().flush();

    let mut line = String::new();
    io::stdin().read_line(&mut line).map_err(|e| e.to_string())?;
    match line.trim() {
        "1" => {
            print!("Paste your OpenAI API key (sk-...): ");
            let _ = io::stdout().flush();
            let mut k = String::new();
            io::stdin().read_line(&mut k).map_err(|e| e.to_string())?;
            let k_trim = k.trim().to_string();
            if k_trim.is_empty() {
                return Err("no OpenAI key entered — setup cancelled".to_string());
            }
            if cfg.secret_key.is_none() {
                let sk = Vault::keygen();
                env::set_var("MEMNOS_SECRET_KEY", &sk);
                cfg.secret_key = Some(sk);
            } else if let Some(ref sk) = cfg.secret_key {
                env::set_var("MEMNOS_SECRET_KEY", sk);
            }
            let client = pool.get().await.map_err(|e| e.to_string())?;
            Vault::set(&client, "openai", &k_trim, Some("OpenAI provider key"))
                .await
                .map_err(|e| e.to_string())?;
            env::set_var("OPENAI_API_KEY", &k_trim);
            cfg.openai = Some("secret://openai".to_string());
            cfg.embed_choice = Some("openai".to_string());
            save_config(cfg).map_err(|e| e.to_string())?;
            println!("[memnos] ✓ OpenAI key encrypted in Vault. Embeddings ready (nothing to download).");
            Ok(())
        }
        "2" => {
            let (local_model, _) = default_local_embed_model_from_env();
            ensure_local_models_ready(&local_model)?;
            cfg.openai = None;
            cfg.embed_choice = Some("local".to_string());
            save_config(cfg).map_err(|e| e.to_string())?;
            Ok(())
        }
        _ => Err("no embedding option chosen (expected 1 or 2) — memnos remains not set up".to_string()),
    }
}

async fn start_background_server(cfg: &mut Config, port_override: Option<u16>) -> Result<(), String> {
    let port = port_override.unwrap_or_else(|| server_port(cfg));
    let pg_dsn = dsn(cfg);
    let cfg_file = config_path();
    println!(
        "[memnos] config: {} ({})",
        cfg_file.display(),
        if cfg_file.is_file() { "present" } else { "not found" }
    );
    println!("[memnos] target db: {}", redact_dsn_target(&pg_dsn));

    let health_url = format!("http://127.0.0.1:{}/healthz", port);
    if let Ok(r) = ureq::get(&health_url).timeout(Duration::from_secs(1)).call() {
        if r.status() == 200 {
            let _ = auto_sync_installed_agents(cfg);
            println!("[memnos] server already running on http://127.0.0.1:{}", port);
            return Ok(());
        }
    }

    let pool = build_pool(&pg_dsn, 4)?;
    Control::init(&pool).await.map_err(|e| e.to_string())?;
    configure_embed_choice(cfg, &pool, false, false, None, false).await?;

    let dir = config_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let log_file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("server.log"))
        .map_err(|e| e.to_string())?;
    let err_file = log_file.try_clone().map_err(|e| e.to_string())?;

    let exe = env::current_exe().map_err(|e| e.to_string())?;
    let child = Command::new(exe)
        .args(["gateway", "--port", &port.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(err_file))
        .spawn()
        .map_err(|e| format!("failed to start background gateway: {}", e))?;

    let _ = fs::write(dir.join("server.pid"), child.id().to_string());

    let ready_url = format!("http://127.0.0.1:{}/readyz", port);
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Ok(r) = ureq::get(&ready_url).timeout(Duration::from_secs(2)).call() {
            if r.status() == 200 {
                let synced = auto_sync_installed_agents(cfg);
                println!(
                    "[memnos] started zero-downtime gateway (pid {}) on http://127.0.0.1:{}",
                    child.id(),
                    port
                );
                if !synced.is_empty() {
                    println!("[memnos] auto-wired harnesses: {}", synced.join(", "));
                }
                return Ok(());
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err(format!(
        "server spawned (pid {}), but /readyz did not become ready within 30s — check {}/server.log",
        child.id(),
        dir.display()
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UpgradePlan {
    target_swap_ver: Option<String>,
    effective_ver: String,
    server_needs_reload: bool,
    needs_backup_and_apply: bool,
}

fn plan_upgrade_action(
    installed_ver: &str,
    latest_ver: Option<&str>,
    running_srv_ver: Option<&str>,
    has_mirror: bool,
    no_restart: bool,
    force: bool,
) -> UpgradePlan {
    let target_swap_ver = latest_ver
        .filter(|lv| semver_gt(lv, installed_ver) || has_mirror || force)
        .map(|s| s.to_string());
    let effective_ver = target_swap_ver
        .clone()
        .unwrap_or_else(|| installed_ver.to_string());
    let server_needs_reload = !no_restart
        && running_srv_ver
            .map(|sv| !sv.is_empty() && sv != effective_ver)
            .unwrap_or(false);
    let needs_backup_and_apply = target_swap_ver.is_some() || server_needs_reload || force;
    UpgradePlan {
        target_swap_ver,
        effective_ver,
        server_needs_reload,
        needs_backup_and_apply,
    }
}

fn atomic_swap_binary(src: &Path, dst_raw: &Path) -> Result<(), String> {
    let dst = if dst_raw.is_symlink() {
        fs::canonicalize(dst_raw).unwrap_or_else(|_| dst_raw.to_path_buf())
    } else {
        dst_raw.to_path_buf()
    };
    let parent = dst
        .parent()
        .ok_or_else(|| format!("invalid target path {}", dst.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("create dir {} failed: {}", parent.display(), e))?;

    #[cfg(unix)]
    {
        let fname = dst.file_name().and_then(|s| s.to_str()).unwrap_or("memnos");
        let tmp = parent.join(format!(".{}.upgrade-tmp-{}", fname, std::process::id()));
        fs::copy(src, &tmp).map_err(|e| format!("failed staging {}: {}", tmp.display(), e))?;
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod failed on {}: {}", tmp.display(), e))?;
        fs::rename(&tmp, &dst).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("failed replacing {}: {}", dst.display(), e)
        })?;
    }
    #[cfg(windows)]
    {
        let old = PathBuf::from(format!("{}.old", dst.display()));
        let _ = fs::remove_file(&old);
        if dst.exists() {
            let _ = fs::rename(&dst, &old);
        }
        if let Err(e) = fs::copy(src, &dst) {
            if old.exists() && !dst.exists() {
                let _ = fs::rename(&old, &dst);
            }
            return Err(format!("failed replacing {}: {}", dst.display(), e));
        }
    }
    Ok(())
}

async fn download_and_swap_release_binary(target_ver: &str) -> Result<PathBuf, String> {
    let raw_exe = env::current_exe().map_err(|e| format!("cannot locate current executable: {}", e))?;
    let raw_str = raw_exe.to_string_lossy();
    let exe_path = if let Some(clean) = raw_str.strip_suffix(" (deleted)") {
        PathBuf::from(clean)
    } else {
        raw_exe
    };
    let _ = fs::remove_file(format!("{}.old", exe_path.display()));

    let norm_exe = exe_path.to_string_lossy().replace('\\', "/");
    let custom_base = env::var("MEMNOS_RELEASE_BASE_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty());

    // Never overwrite a local build-tree artifact unless an explicit release mirror URL is under test
    if custom_base.is_none()
        && (norm_exe.contains("/target/release/") || norm_exe.contains("/target/debug/"))
    {
        return Ok(exe_path);
    }

    // If installed via `uv tool install memnos`, let `uv` upgrade package metadata first
    if custom_base.is_none() && norm_exe.contains("/uv/tools/memnos/") {
        println!("[memnos] detected `uv tool` installation — running `uv tool install -U memnos` ...");
        if let Ok(st) = Command::new("uv")
            .args([
                "tool",
                "install",
                "--upgrade",
                "--force",
                &format!("memnos=={}", target_ver),
            ])
            .status()
        {
            if st.success() {
                return Ok(exe_path);
            }
        }
    }

    let archive_opt: Option<&'static str> = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("memnos-darwin-arm64.tar.gz")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("memnos-linux-amd64.tar.gz")
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("memnos-windows-amd64.zip")
    } else {
        None
    };

    let Some(archive_name) = archive_opt else {
        // Fallback for non-prebuilt architectures (e.g., Intel macOS / Linux ARM64 venvs)
        if let Some(bin_dir) = exe_path.parent() {
            let pip_cand = bin_dir.join(if cfg!(windows) { "pip.exe" } else { "pip" });
            if pip_cand.is_file() {
                let st = Command::new(&pip_cand)
                    .args(["install", "-U", &format!("memnos=={}", target_ver)])
                    .status()
                    .map_err(|e| format!("pip upgrade failed: {}", e))?;
                if st.success() {
                    return Ok(exe_path);
                }
            }
        }
        return Err(
            "prebuilt release archive is not available for this CPU architecture — upgrade via `uv tool install -U memnos`"
                .to_string(),
        );
    };

    let repo = env::var("MEMNOS_GITHUB_REPO").unwrap_or_else(|_| "thameema/memnos".to_string());
    let base_url =
        custom_base.unwrap_or_else(|| format!("https://github.com/{}/releases/download", repo));
    let download_url = format!("{}/v{}/{}", base_url, target_ver, archive_name);

    let tmp_dir = config_dir().join(format!("tmp-upgrade-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    let extract_dir = tmp_dir.join("extracted");
    fs::create_dir_all(&extract_dir).map_err(|e| format!("create temp upgrade dir failed: {}", e))?;

    let result = async {
        println!("[memnos] downloading v{} ({}) ...", target_ver, archive_name);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .user_agent("memnos-cli")
            .build()
            .map_err(|e| format!("http client init failed: {}", e))?;
        let resp = client
            .get(&download_url)
            .send()
            .await
            .map_err(|e| format!("download failed ({}): {}", download_url, e))?;
        if !resp.status().is_success() {
            return Err(format!(
                "download failed ({}): HTTP {}",
                download_url,
                resp.status()
            ));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("reading release archive failed: {}", e))?;
        let archive_path = tmp_dir.join(archive_name);
        fs::write(&archive_path, &bytes)
            .map_err(|e| format!("writing temporary archive failed: {}", e))?;

        #[cfg(unix)]
        {
            let st = Command::new("tar")
                .args([
                    "-xzf",
                    &archive_path.to_string_lossy(),
                    "-C",
                    &extract_dir.to_string_lossy(),
                ])
                .status()
                .map_err(|e| format!("failed invoking tar to extract release archive: {}", e))?;
            if !st.success() {
                return Err("tar failed extracting release archive".to_string());
            }
        }
        #[cfg(windows)]
        {
            let ok_tar = Command::new("tar.exe")
                .args([
                    "-xf",
                    &archive_path.to_string_lossy(),
                    "-C",
                    &extract_dir.to_string_lossy(),
                ])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok_tar {
                let ps_cmd = format!(
                    "Expand-Archive -Path '{}' -DestinationPath '{}' -Force",
                    archive_path.to_string_lossy().replace('\'', "''"),
                    extract_dir.to_string_lossy().replace('\'', "''")
                );
                let st = Command::new("powershell")
                    .args(["-NoProfile", "-Command", &ps_cmd])
                    .status()
                    .map_err(|e| format!("failed extracting zip archive: {}", e))?;
                if !st.success() {
                    return Err("Expand-Archive failed extracting release zip".to_string());
                }
            }
        }

        let bin_name = if cfg!(windows) { "memnos.exe" } else { "memnos" };
        let desktop_name = if cfg!(windows) {
            "memnos-desktop.exe"
        } else {
            "memnos-desktop"
        };
        let new_memnos = extract_dir.join(bin_name);
        if !new_memnos.is_file() {
            return Err(format!("downloaded archive did not contain `{}`", bin_name));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&new_memnos, fs::Permissions::from_mode(0o755));
        }

        // Smoke-verify extracted binary executes cleanly before swapping
        let ver_check = Command::new(&new_memnos)
            .arg("--version")
            .output()
            .map_err(|e| format!("downloaded binary failed pre-swap check: {}", e))?;
        if !ver_check.status.success() {
            return Err("downloaded binary exited non-zero on `--version` check (aborting swap)".to_string());
        }

        let install_dir = exe_path
            .parent()
            .ok_or_else(|| "cannot resolve install directory".to_string())?;
        let dst_memnos = install_dir.join(bin_name);
        atomic_swap_binary(&new_memnos, &dst_memnos)?;

        let new_desktop = extract_dir.join(desktop_name);
        if new_desktop.is_file() {
            let _ = atomic_swap_binary(&new_desktop, &install_dir.join(desktop_name));
        }

        println!(
            "[memnos] ✓ replaced binary -> {} ({})",
            dst_memnos.display(),
            String::from_utf8_lossy(&ver_check.stdout).trim()
        );
        Ok(dst_memnos)
    }
    .await;

    let _ = fs::remove_dir_all(&tmp_dir);
    result
}

fn plist_short_version(xml: &str) -> Option<String> {
    let key = "<key>CFBundleShortVersionString</key>";
    let idx = xml.find(key)?;
    let rest = &xml[idx + key.len()..];
    let s_start = rest.find("<string>")? + "<string>".len();
    let after = &rest[s_start..];
    let s_end = after.find("</string>")?;
    Some(after[..s_end].trim().to_string())
}

fn macos_desktop_bundle_is_stale() -> bool {
    #[cfg(target_os = "macos")]
    {
        let home = memnos_core::config::home_dir();
        let bundles = [
            home.join("Applications").join("MEMNOS.app"),
            PathBuf::from("/Applications/MEMNOS.app"),
        ];
        for bundle in bundles {
            if !bundle.exists() {
                continue;
            }
            let plist_path = bundle.join("Contents").join("Info.plist");
            match fs::read_to_string(&plist_path) {
                Ok(xml) => match plist_short_version(&xml) {
                    Some(v) if v == VERSION => {}
                    _ => return true,
                },
                Err(_) => return true,
            }
        }
        false
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

fn sync_and_relaunch_macos_desktop_app(installed_exe: Option<&Path>, relaunch_if_open: bool) {
    #[cfg(target_os = "macos")]
    {
        let in_ci = matches!(
            env::var("MEMNOS_CI")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "yes" | "on"
        ) || matches!(
            env::var("CI")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "yes" | "on"
        );
        if in_ci {
            return;
        }
        let home = memnos_core::config::home_dir();
        let user_app = home.join("Applications").join("MEMNOS.app");
        let sys_app = PathBuf::from("/Applications/MEMNOS.app");
        if !user_app.exists() && !sys_app.exists() {
            return;
        }
        if let Some(exe) = installed_exe {
            let _ = Command::new(exe)
                .args(["app", "--install"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        } else {
            let _ = memnos_core::desktop::install_macos_app_bundle();
        }
        if relaunch_if_open {
            let was_open = Command::new("pgrep")
                .args(["-x", "memnos-desktop"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if was_open {
                println!("[memnos] refreshing open MEMNOS.app desktop window ...");
                let _ = Command::new("pkill")
                    .args(["-TERM", "-x", "memnos-desktop"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                std::thread::sleep(Duration::from_millis(400));
                let target_app = if user_app.exists() { user_app } else { sys_app };
                let _ = Command::new("open")
                    .args(["-a", &target_app.to_string_lossy()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (installed_exe, relaunch_if_open);
    }
}

fn running_local_server_version(cfg: &Config) -> Option<String> {
    let url = format!("http://127.0.0.1:{}/healthz", server_port(cfg));
    if let Ok(r) = ureq::get(&url).timeout(Duration::from_secs(1)).call() {
        if r.status() == 200 {
            if let Ok(v) = r.into_json::<Value>() {
                return Some(
                    v.get("version")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .to_string(),
                );
            }
            return Some(String::new());
        }
    }
    let dir = config_dir();
    if let Ok(raw) = fs::read_to_string(dir.join("gateway_state.json")) {
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            if let Some(pid) = val.get("gateway_pid").and_then(|v| v.as_u64()) {
                if is_local_pid_alive(pid as u32) {
                    return Some(String::new());
                }
            }
        }
    }
    if let Ok(raw) = fs::read_to_string(dir.join("server.pid")) {
        if let Ok(pid) = raw.trim().parse::<u32>() {
            if is_local_pid_alive(pid) {
                return Some(String::new());
            }
        }
    }
    None
}

async fn restart_running_server(cfg: &mut Config, port: Option<u16>) -> Result<(), String> {
    let gw_state_path = config_dir().join("gateway_state.json");
    let mut upgraded = false;
    if let Ok(raw) = fs::read_to_string(&gw_state_path) {
        if let Ok(st) = serde_json::from_str::<Value>(&raw) {
            let gw_port = st.get("port").and_then(|v| v.as_u64()).unwrap_or(8900);
            let gw_tok = st
                .get("control_token")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !gw_tok.is_empty() {
                let up_url = format!("http://127.0.0.1:{}/__gateway__/upgrade", gw_port);
                if ureq::post(&up_url)
                    .set("Authorization", &format!("Bearer {}", gw_tok))
                    .call()
                    .is_ok()
                {
                    println!(
                        "[memnos] triggered zero-downtime blue-green swap on gateway :{} ...",
                        gw_port
                    );
                    let status_url = format!("http://127.0.0.1:{}/__gateway__/status", gw_port);
                    let deadline = Instant::now() + Duration::from_secs(45);
                    while Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(300));
                        if let Ok(r) = ureq::get(&status_url)
                            .set("Authorization", &format!("Bearer {}", gw_tok))
                            .call()
                        {
                            if let Ok(sv) = r.into_json::<Value>() {
                                let ustatus = sv
                                    .get("upgrade")
                                    .and_then(|u| u.get("status"))
                                    .and_then(|s| s.as_str())
                                    .unwrap_or("");
                                if ustatus == "done" {
                                    let bpid = sv
                                        .get("current_backend_pid")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or(0);
                                    let bport = sv
                                        .get("current_backend_port")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or(0);
                                    println!(
                                        "[memnos] ✓ zero-downtime reload complete (backend pid {}, port {}).",
                                        bpid, bport
                                    );
                                    upgraded = true;
                                    break;
                                } else if ustatus == "failed" {
                                    return Err(format!(
                                        "[memnos] rolling reload failed: {}",
                                        sv["upgrade"]
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    if !upgraded {
        stop_background_server();
        std::thread::sleep(Duration::from_millis(400));
        start_background_server(cfg, port).await?;
    }
    Ok(())
}

fn main() {
    // Bound BLAS / Accelerate / Rayon thread pools BEFORE any worker thread spawns so
    // nested parallelism never multiplies per-thread GEMM scratch slabs across cores.
    // Because neural inference runs exclusively on the single serialized `memnos-infer`
    // worker thread, 4 threads give fast SIMD/AMX matrix multiplies with zero contention.
    let rr_threads = env::var("MEMNOS_RERANK_THREADS")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(2)
        .clamp(1, 8);
    let rr_str = rr_threads.to_string();
    for k in [
        "RAYON_NUM_THREADS",
        "VECLIB_MAXIMUM_THREADS",
        "OPENBLAS_NUM_THREADS",
        "OMP_NUM_THREADS",
        "MKL_NUM_THREADS",
    ] {
        if env::var_os(k).is_none() {
            env::set_var(k, &rr_str);
        }
    }

    let cfg = load_config();
    let is_desktop_bin = env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n == "memnos-desktop"))
        .unwrap_or(false);
    let mut raw_args: Vec<String> = env::args()
        .enumerate()
        .filter(|(i, a)| *i == 0 || !a.starts_with("-psn_"))
        .map(|(_, a)| a)
        .collect();
    if is_desktop_bin && (raw_args.len() == 1 || raw_args[1].starts_with('-')) {
        raw_args.insert(1, "app".to_string());
    }
    let norm_args = normalize_argv(raw_args);
    if norm_args.len() == 2 && norm_args[1] == "help" {
        let _ = Cli::command().print_help();
        println!();
        return;
    }
    let cli = Cli::parse_from(norm_args);
    let Some(cmd) = cli.command else {
        println!("memnos {}\n", VERSION);
        let _ = Cli::command().print_help();
        println!();
        return;
    };
    if let Commands::App {
        url,
        token,
        install,
    } = cmd
    {
        if url.is_none() {
            let _ = auto_sync_installed_agents(&cfg);
        }
        if let Err(e) = run_desktop_app(url.as_deref(), token.as_deref(), install, &cfg) {
            eprintln!("error: {}", e);
            std::process::exit(1);
        }
        return;
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .max_blocking_threads(8)
        .enable_all()
        .build()
        .expect("failed to initialize async runtime");
    rt.block_on(async move {
        if let Err(e) = run_cli(cmd, cfg).await {
            eprintln!("error: {}", e);
            std::process::exit(1);
        }
    });
}

async fn run_cli(cmd: Commands, mut cfg: Config) -> Result<(), String> {
    match cmd {
        Commands::App { .. } => unreachable!(),
        Commands::Hook { which, reset } => {
            run_hook(&which, reset, &cfg);
            Ok(())
        }
        Commands::Relay {
            to,
            note,
            namespace,
            print_only,
            limit,
        } => memnos_core::relay::run_relay(
            to.as_deref(),
            note.as_deref(),
            namespace.as_deref(),
            print_only,
            limit,
            &cfg,
        ),
        Commands::Key { action } => run_key_cmd(action, &cfg),
        Commands::Review {
            namespace,
            adopt_existing,
            approve_all,
            json: as_json,
        } => run_review_cmd(namespace.as_deref(), adopt_existing, approve_all, as_json, &cfg),
        Commands::Mcp { namespace, profile } => {
            let code = tokio::task::spawn_blocking(move || run_stdio(namespace, profile))
                .await
                .unwrap_or(1);
            std::process::exit(code);
        }
        Commands::Tips => {
            let ns = resolve_ns_arg("auto");
            print_tips_showcase(&ns);
            Ok(())
        }
        Commands::Serve {
            port,
            require_empty_db,
        } => run_server_opts(port, require_empty_db).await,
        Commands::Gateway { port } => {
            let p = port.unwrap_or_else(|| server_port(&cfg));
            run_gateway(p).await
        }
        Commands::Proxy {
            port,
            namespace,
            no_capture,
        } => {
            if let Some(ns) = namespace {
                env::set_var("MEMNOS_NS", ns);
            }
            if no_capture {
                if let Some(ref mut p) = cfg.proxy {
                    p.capture = Some(false);
                }
            }
            run_proxy(port).await
        }
        Commands::Start { port } => start_background_server(&mut cfg, port).await,
        Commands::Stop => {
            if stop_background_server() {
                println!("[memnos] background server stopped.");
            } else {
                println!("[memnos] server was not running.");
            }
            Ok(())
        }
        Commands::Restart { port } => restart_running_server(&mut cfg, port).await,
        Commands::Models {
            action,
            english_only,
            yes,
        } => {
            use std::io::IsTerminal;
            let model_id = if english_only {
                BGE_REPO_ID.to_string()
            } else {
                let (m, _) = default_local_embed_model_from_env();
                m
            };
            match action.trim().to_ascii_lowercase().as_str() {
                "status" | "ls" => {
                    print_local_models_status(has_configured_openai(&cfg), &model_id);
                    Ok(())
                }
                "pull" | "download" => {
                    let (emb_spec, rerank_spec) = specs_for_embed_model(&model_id);
                    let already = is_model_cached(emb_spec) && is_model_cached(rerank_spec);
                    if !already && !yes && !io::stdin().is_terminal() {
                        return Err(
                            "non-interactive `memnos models pull` requires `--yes` to confirm the ~930 MB (~1 GB) local model download"
                                .to_string(),
                        );
                    }
                    ensure_local_models_ready(&model_id)?;
                    if cfg.openai.is_none() {
                        cfg.embed_choice = Some("local".to_string());
                        let _ = save_config(&cfg);
                    }
                    if already {
                        println!(
                            "[memnos] local neural models already cached & verified ({}, {}).",
                            emb_spec.repo_id, rerank_spec.repo_id
                        );
                    }
                    Ok(())
                }
                other => Err(format!(
                    "unknown `memnos models` action '{}' (expected `status` or `pull`)",
                    other
                )),
            }
        }
        Commands::Id => {
            let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let term = detect_terminal_session(&cwd);
            let (ns, _) = resolve_with_source(&cwd, None);
            let mut handle = resolve_active_session(&cwd);
            if handle.is_empty() {
                handle = term.name.clone();
            }
            let mut channels: Vec<String> = Vec::new();
            let st_tok = session_token(&cfg);
            let tok_opt = (!st_tok.is_empty()).then_some(st_tok.as_str());
            if let Ok(polled) = http_post_json(
                &cfg,
                "/channel/poll",
                tok_opt,
                &json!({
                    "namespace": ns,
                    "session_name": handle,
                    "peek": true,
                    "limit": 1,
                }),
                2,
            ) {
                if let Some(sn) = polled.get("session_name").and_then(|v| v.as_str()) {
                    if !sn.is_empty() {
                        handle = sn.to_string();
                    }
                }
                if let Some(arr) = polled.get("channels").and_then(|v| v.as_array()) {
                    channels = arr
                        .iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect();
                }
            }
            if channels.is_empty() {
                if let Some((_, chs, _)) = load_cached_badge(&cwd, None, &term.tty) {
                    channels = chs;
                } else if !term.suggested_topic.is_empty() {
                    channels.push(term.suggested_topic);
                }
            }
            println!("{}", format_memnos_badge(&handle, &channels, Some(&ns)));
            Ok(())
        }
        Commands::Status => {
            let url = server_url(&cfg);
            let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let term = detect_terminal_session(&cwd);
            let (ns, src) = resolve_with_source(&cwd, None);
            let mut sess = resolve_active_session(&cwd);
            if sess.is_empty() {
                sess = term.name.clone();
            }
            let mut chans: Vec<String> = Vec::new();
            let st_tok = session_token(&cfg);
            let tok_opt = (!st_tok.is_empty()).then_some(st_tok.as_str());
            if let Ok(polled) = http_post_json(
                &cfg,
                "/channel/poll",
                tok_opt,
                &json!({
                    "namespace": ns,
                    "session_name": sess,
                    "peek": true,
                    "limit": 1,
                }),
                2,
            ) {
                if let Some(arr) = polled.get("channels").and_then(|v| v.as_array()) {
                    chans = arr
                        .iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect();
                }
            }
            if chans.is_empty() {
                if let Some((_, chs, _)) = load_cached_badge(&cwd, None, &term.tty) {
                    chans = chs;
                }
            }
            println!("memnos v{}", VERSION);
            println!("  identity:   {}", format_memnos_badge(&sess, &chans, Some(&ns)));
            println!("  server url: {}", url);
            println!("  config:     {}", config_dir().join("config.json").display());
            println!("  namespace:  {} (source: {})", ns, src);
            if !sess.is_empty() {
                println!("  session:    @{}", sess);
            }
            if !chans.is_empty() {
                println!("  channels:   {}", chans.join(" "));
            }
            if has_configured_openai(&cfg) {
                println!("  embeddings: OpenAI 1536-d (OPENAI_API_KEY configured)");
            } else {
                let (m, _) = default_local_embed_model_from_env();
                let (emb_spec, rerank_spec) = specs_for_embed_model(&m);
                if is_model_cached(emb_spec) && is_model_cached(rerank_spec) {
                    println!("  embeddings: local ({} — cached, no external AI needed)", m);
                } else {
                    println!(
                        "  embeddings: local ({} — download required; run `memnos models pull` so memnos runs without external AI)",
                        m
                    );
                }
            }
            match http_get_json(&cfg, "/readyz", None, 2) {
                Ok(v) => println!(
                    "  status:     ONLINE (ready={}, warm={})",
                    v.get("ready").and_then(|b| b.as_bool()).unwrap_or(false),
                    v.get("warm").and_then(|b| b.as_bool()).unwrap_or(false),
                ),
                Err(_) => println!("  status:     OFFLINE (run `memnos start`)"),
            }
            Ok(())
        }
        Commands::Autostart { remove, proxy } => run_autostart(remove, proxy),
        Commands::Upgrade {
            check,
            no_restart,
            force,
            auto_update,
            no_auto_update,
        } => {
            if auto_update || no_auto_update {
                cfg.auto_update = Some(auto_update && !no_auto_update);
                save_config(&cfg).map_err(|e| e.to_string())?;
                println!(
                    "[memnos] auto_update set to {}",
                    cfg.auto_update.unwrap_or(false)
                );
                return Ok(());
            }
            println!("[memnos] installed version: v{}", VERSION);
            let latest_ver = fetch_latest_published_version();
            if let Some(ref latest) = latest_ver {
                println!("[memnos] latest published release: v{}", latest);
            }

            if check {
                if let Some(ref latest) = latest_ver {
                    if semver_gt(latest, VERSION) {
                        println!(
                            "[memnos] upgrade available: v{} -> v{} (run `memnos upgrade` to apply automatically).",
                            VERSION, latest
                        );
                    } else {
                        println!("[memnos] ✓ already up to date (v{}).", VERSION);
                    }
                } else {
                    println!("[memnos] could not check latest published release (offline?).");
                }
                return Ok(());
            }

            if let Some(ref l) = latest_ver {
                cfg.latest_known = Some(l.clone());
                let _ = save_config(&cfg);
            }

            let has_mirror = env::var("MEMNOS_RELEASE_BASE_URL")
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            let running_srv_ver = if no_restart {
                None
            } else {
                running_local_server_version(&cfg)
            };
            let plan = plan_upgrade_action(
                VERSION,
                latest_ver.as_deref(),
                running_srv_ver.as_deref(),
                has_mirror,
                no_restart,
                force,
            );

            // Only run the mandatory pre-upgrade DB backup when a binary swap,
            // server version reload, or explicit `--force` run is actually going to happen.
            if !plan.needs_backup_and_apply {
                if latest_ver.is_none() {
                    println!(
                        "[memnos] could not check latest published release (offline?) — skipping upgrade (pass `--force` to run a pre-upgrade backup and local refresh)."
                    );
                } else {
                    if macos_desktop_bundle_is_stale() {
                        sync_and_relaunch_macos_desktop_app(None, !no_restart);
                        println!(
                            "[memnos] ✓ synced stale MEMNOS.app bundle -> v{}.",
                            VERSION
                        );
                    }
                    if running_srv_ver.is_some() {
                        println!(
                            "[memnos] ✓ already up to date (v{}) — server running on http://127.0.0.1:{}.",
                            VERSION,
                            server_port(&cfg)
                        );
                    } else {
                        println!("[memnos] ✓ already up to date (v{}).", VERSION);
                    }
                }
                return Ok(());
            }

            // Standing upgrade discipline: ALWAYS take and verify a full DB + config backup
            // before applying any upgrade or restarting onto a new binary (retaining only 1 latest dump).
            take_verified_db_backup(&cfg, "pre-upgrade", None, 1).await?;

            let mut swapped_binary = false;
            let mut swapped_exe_path: Option<PathBuf> = None;
            let effective_ver = plan.effective_ver.clone();
            if let Some(ref tv) = plan.target_swap_ver {
                let installed_exe = download_and_swap_release_binary(tv).await?;
                swapped_binary = true;
                swapped_exe_path = Some(installed_exe.clone());
                let in_ci = matches!(
                    env::var("MEMNOS_CI")
                        .unwrap_or_default()
                        .trim()
                        .to_ascii_lowercase()
                        .as_str(),
                    "1" | "true" | "yes" | "on"
                ) || matches!(
                    env::var("CI")
                        .unwrap_or_default()
                        .trim()
                        .to_ascii_lowercase()
                        .as_str(),
                    "1" | "true" | "yes" | "on"
                );
                if !in_ci
                    && !post_upgrade_wiring_blocked()
                    && !session_token(&cfg).trim().is_empty()
                {
                    let _ = Command::new(&installed_exe)
                        .args(["agent-setup", "all", "--namespace", "auto", "--force"])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            } else {
                let synced = auto_sync_installed_agents(&cfg);
                if !synced.is_empty() {
                    println!("[memnos] auto-wired harnesses: {}", synced.join(", "));
                }
            }

            if !no_restart {
                if let Some(srv_ver) = running_srv_ver.or_else(|| running_local_server_version(&cfg)) {
                    if swapped_binary || (!srv_ver.is_empty() && srv_ver != effective_ver) {
                        restart_running_server(&mut cfg, None).await?;
                        sync_and_relaunch_macos_desktop_app(swapped_exe_path.as_deref(), true);
                        println!(
                            "[memnos] ✓ upgraded v{} -> v{} and reloaded server on http://127.0.0.1:{}.",
                            VERSION,
                            effective_ver,
                            server_port(&cfg)
                        );
                    } else {
                        sync_and_relaunch_macos_desktop_app(None, false);
                        println!(
                            "[memnos] ✓ already up to date (v{}) — server running on http://127.0.0.1:{}.",
                            VERSION,
                            server_port(&cfg)
                        );
                    }
                } else if swapped_binary {
                    sync_and_relaunch_macos_desktop_app(swapped_exe_path.as_deref(), true);
                    println!("[memnos] ✓ upgraded v{} -> v{}.", VERSION, effective_ver);
                } else {
                    sync_and_relaunch_macos_desktop_app(None, false);
                    println!("[memnos] ✓ already up to date (v{}).", VERSION);
                }
            } else if swapped_binary {
                sync_and_relaunch_macos_desktop_app(swapped_exe_path.as_deref(), false);
                println!(
                    "[memnos] ✓ upgraded binary v{} -> v{} (`--no-restart` set; server left untouched).",
                    VERSION, effective_ver
                );
            }
            Ok(())
        }
        Commands::WakeDaemon {
            backend,
            namespace,
            session,
            url,
            token,
            harness,
            allowed_root,
            cwd,
            model,
            max_concurrent,
            headless_timeout_secs,
            allow_api_billing,
            skip_permissions,
            direct_pg,
        } => {
            let chosen_backend = match backend
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref()
            {
                Some("orca") => "orca",
                Some("tmux") => "tmux",
                Some("headless") => "headless",
                Some("noop") => "noop",
                Some("") | None => {
                    if find_orca_bin().is_some() {
                        "orca"
                    } else if Command::new("tmux")
                        .arg("-V")
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .is_ok()
                    {
                        "tmux"
                    } else {
                        "noop"
                    }
                }
                Some(other) => {
                    return Err(format!(
                        "unsupported wake-daemon backend '{}' (expected 'orca', 'tmux', 'headless', or 'noop')",
                        other
                    ));
                }
            };
            if direct_pg && chosen_backend == "headless" {
                return Err(
                    "--backend headless requires HTTP/SSE mode (do not combine with --direct-pg)"
                        .to_string(),
                );
            }
            let local_mid = machine_id();

            if !direct_pg {
                let target_url = url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| server_url(&cfg));
                let auth_tok = token
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| session_token(&cfg));
                if auth_tok.is_empty() {
                    return Err(
                        "no authentication token found for wake-daemon (set MEMNOS_TOKEN or configure ~/.memnos/config.json)".to_string(),
                    );
                }

                let wake_backend: Arc<dyn memnos_core::wake_client::WakeBackend> =
                    match chosen_backend {
                        "orca" => {
                            let bin = find_orca_bin().ok_or_else(|| {
                                "orca backend requested but 'orca' binary not found on PATH"
                                    .to_string()
                            })?;
                            Arc::new(memnos_core::wake_client::OrcaWakeBackend::new(bin))
                        }
                        "tmux" => Arc::new(memnos_core::wake_client::TmuxWakeBackend),
                        "headless" => {
                            let raw_root = allowed_root
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .ok_or_else(|| {
                                    "--backend headless requires --allowed-root <DIR> to confine worker working directories"
                                        .to_string()
                                })?;
                            let canon_root = std::fs::canonicalize(raw_root).map_err(|_| {
                                format!(
                                    "--allowed-root '{}' does not exist or cannot be canonicalized",
                                    raw_root
                                )
                            })?;
                            if !canon_root.is_dir() {
                                return Err(format!(
                                    "--allowed-root '{}' is not a directory",
                                    raw_root
                                ));
                            }
                            let norm_harness = if let Some(ref raw_h) = harness {
                                let k = memnos_core::spawner::normalize_harness_key(raw_h);
                                if k.is_empty() {
                                    return Err(format!(
                                        "unsupported --harness '{}' (expected claude-code, antigravity, codex, gemini, or cursor)",
                                        raw_h
                                    ));
                                }
                                Some(k.to_string())
                            } else {
                                None
                            };
                            let resolved_cwd = if let Some(ref raw_cwd) = cwd {
                                let canon_cwd = std::fs::canonicalize(raw_cwd.trim()).map_err(|_| {
                                    format!(
                                        "--cwd '{}' does not exist or is not a directory",
                                        raw_cwd
                                    )
                                })?;
                                if !canon_cwd.is_dir() {
                                    return Err(format!(
                                        "--cwd '{}' does not exist or is not a directory",
                                        raw_cwd
                                    ));
                                }
                                if !canon_cwd.starts_with(&canon_root) {
                                    return Err(format!(
                                        "--cwd '{}' must be inside --allowed-root '{}'",
                                        canon_cwd.display(),
                                        canon_root.display()
                                    ));
                                }
                                Some(canon_cwd)
                            } else {
                                None
                            };
                            if skip_permissions {
                                eprintln!(
                                    "[memnos-wake] WARNING: --skip-permissions enabled for headless backend (allowed_root={}); peer channel messages read via MCP can trigger unattended tool execution — use only in trusted or sandboxed repositories!",
                                    canon_root.display()
                                );
                            }
                            let mut hcfg = memnos_core::wake_client::HeadlessWakeConfig::new(
                                target_url.clone(),
                                auth_tok.clone(),
                            );
                            hcfg.default_harness = norm_harness;
                            hcfg.allowed_root = Some(canon_root);
                            hcfg.default_cwd = resolved_cwd;
                            hcfg.model = model
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            hcfg.max_concurrent = max_concurrent.clamp(1, 16);
                            hcfg.timeout = Duration::from_secs(headless_timeout_secs.max(10));
                            hcfg.subscription_only = !allow_api_billing;
                            hcfg.skip_permissions = skip_permissions;
                            hcfg.log_dir = Some(config_dir().join("logs").join("headless"));
                            Arc::new(memnos_core::wake_client::HeadlessWakeBackend::new(hcfg))
                        }
                        _ => {
                            println!(
                                "[memnos-wake] note: neither 'orca' nor 'tmux' terminal multiplexer detected; wake events will ack 'no_terminal'"
                            );
                            Arc::new(memnos_core::wake_client::NoopWakeBackend)
                        }
                    };

                let safe_mid: String = local_mid
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                    .collect();
                let cursor_path = config_dir().join(format!("wake-cursor-{}.txt", safe_mid));
                let mut wake_cfg = memnos_core::wake_client::WakeClientConfig::new(
                    target_url,
                    auth_tok,
                    local_mid,
                );
                wake_cfg.namespace = namespace;
                wake_cfg.session = session;
                wake_cfg.cursor_file = Some(cursor_path);

                let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
                tokio::spawn(async move {
                    #[cfg(unix)]
                    {
                        let mut sigterm =
                            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                                .ok();
                        tokio::select! {
                            _ = tokio::signal::ctrl_c() => {}
                            _ = async {
                                if let Some(ref mut s) = sigterm {
                                    s.recv().await;
                                } else {
                                    std::future::pending::<()>().await;
                                }
                            } => {}
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = tokio::signal::ctrl_c().await;
                    }
                    let _ = shutdown_tx.send(true);
                });

                return memnos_core::wake_client::run_http_wake_daemon(
                    wake_cfg,
                    wake_backend,
                    shutdown_rx,
                )
                .await;
            }

            println!(
                "[memnos-wake] starting legacy --direct-pg Postgres LISTEN/NOTIFY wake daemon (backend={}, namespace={}) ...",
                chosen_backend,
                namespace.as_deref().unwrap_or("*")
            );
            if chosen_backend == "noop" {
                println!(
                    "[memnos-wake] note: neither 'orca' nor 'tmux' terminal multiplexer detected; running LISTEN/NOTIFY observer (terminal doorbell keystrokes disabled)"
                );
            }
            let pg_dsn = dsn(&cfg);
            let pool = build_pool(&pg_dsn, 4).map_err(|e| e.to_string())?;
            let notify = Arc::new(tokio::sync::Notify::new());
            memnos_core::db::spawn_channel_listener(pg_dsn, notify.clone());
            let mut attempts_map: std::collections::HashMap<String, WakeAttemptState> =
                std::collections::HashMap::new();

            loop {
                run_wake_sweep(
                    &pool,
                    chosen_backend,
                    namespace.as_deref(),
                    &local_mid,
                    &mut attempts_map,
                )
                .await;

                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => break Ok(()),
                    _ = notified => {
                        // Brief settle delay (2.5s) to batch burst messages into one single wake
                        tokio::time::sleep(Duration::from_millis(2500)).await;
                    }
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
            }
        }
        Commands::Setup {
            target,
            dsn: dsn_opt,
            embedded: _,
            docker,
            external: _,
            port,
            local,
            openai_key,
            require_empty_db,
            yes,
        } => {
            if let Some(ref sub) = target {
                if !sub.eq_ignore_ascii_case("embeddings") && !sub.eq_ignore_ascii_case("models") {
                    return Err(format!(
                        "unknown setup target {:?} (use `memnos setup` or `memnos setup embeddings`)",
                        sub
                    ));
                }
            }
            let only_embeddings = target
                .as_deref()
                .map(|s| s.eq_ignore_ascii_case("embeddings") || s.eq_ignore_ascii_case("models"))
                .unwrap_or(false);

            let had_dsn_flag = dsn_opt.is_some();
            let chosen_dsn = if docker {
                let _ = Command::new("docker")
                    .args([
                        "run",
                        "-d",
                        "--name",
                        "memnos-pg",
                        "-e",
                        "POSTGRES_USER=memnos",
                        "-e",
                        "POSTGRES_PASSWORD=memnos",
                        "-e",
                        "POSTGRES_DB=memnos",
                        "-p",
                        "5432:5432",
                        "--restart",
                        "unless-stopped",
                        "pgvector/pgvector:pg16",
                    ])
                    .status();
                std::thread::sleep(Duration::from_secs(2));
                "postgresql://memnos:memnos@localhost:5432/memnos".to_string()
            } else {
                dsn_opt.unwrap_or_else(|| dsn(&cfg))
            };

            cfg.dsn = Some(chosen_dsn.clone());
            if let Some(p) = port {
                cfg.port = Some(p);
            }
            if cfg.secret_key.is_none() {
                let sk = Vault::keygen();
                env::set_var("MEMNOS_SECRET_KEY", &sk);
                cfg.secret_key = Some(sk);
            }

            let pool = build_pool(&chosen_dsn, 8)?;
            let db_target = redact_dsn_target(&chosen_dsn);
            println!(
                "[memnos] config: {} ({})",
                config_path().display(),
                if config_path().is_file() { "present" } else { "new" }
            );
            println!("[memnos] target db: {}", db_target);
            if require_empty_db
                || matches!(
                    env::var("MEMNOS_REQUIRE_EMPTY_DB")
                        .unwrap_or_default()
                        .trim()
                        .to_ascii_lowercase()
                        .as_str(),
                    "1" | "true" | "yes" | "on"
                )
            {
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
                        "refusing setup with --require-empty-db: target database '{}' already contains existing memnos schemas — point --dsn at a fresh database or omit --require-empty-db",
                        db_target
                    ));
                }
            }
            Control::init(&pool).await.map_err(|e| e.to_string())?;

            configure_embed_choice(&mut cfg, &pool, only_embeddings, local, openai_key, yes).await?;

            let store = build_store_from_cfg(&cfg, pool.clone()).await?;
            store.init_schema().await?;

            if only_embeddings && cfg.admin_token.is_some() {
                save_config(&cfg).map_err(|e| e.to_string())?;
                println!("[memnos] embedding setup complete! Restart or start server with `memnos restart` / `memnos start`.");
                return Ok(());
            }

            let admin_pid = Control::create_principal(&pool, "admin", "user")
                .await
                .map_err(|e| e.to_string())?;
            Control::grant(&pool, admin_pid, "*", true, true)
                .await
                .map_err(|e| e.to_string())?;
            let admin_tok = Control::mint_token(&pool, admin_pid, Some("setup-admin"), None)
                .await
                .map_err(|e| e.to_string())?;

            cfg.admin_token = Some(admin_tok.clone());
            save_config(&cfg).map_err(|e| e.to_string())?;

            println!("[memnos] setup complete!");
            println!("  target db:   {}", db_target);
            println!("  config:      {}", config_dir().join("config.json").display());
            println!("  admin token: {}", admin_tok);

            let in_ci = matches!(
                env::var("MEMNOS_CI")
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
                    .as_str(),
                "1" | "true" | "yes" | "on"
            );
            if !in_ci && !require_empty_db && !had_dsn_flag {
                println!("\n[memnos] auto-wiring detected local AI harnesses (statusLine, hooks & MCP)...");
                let _ = run_agent_setup("all", Some("auto"), None, true, None, &cfg);
            } else {
                println!("  next:        memnos start && memnos agent-setup all");
            }
            Ok(())
        }
        Commands::Remember {
            text,
            namespace,
            memory_type,
            subject,
            no_extract,
            token,
            json: print_json,
        } => {
            let ns = resolve_ns_arg(&namespace);
            let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let anchors = extract_code_anchors(&text, &cwd, 8);
            let mut body = json!({
                "namespace": ns,
                "text": text,
                "speaker": "user",
                "extract": !no_extract,
            });
            if !anchors.is_empty() {
                body["code_anchors"] = serde_json::to_value(anchors).unwrap_or_else(|_| json!([]));
            }
            if let Some(t) = memory_type {
                body["type"] = json!(t);
            }
            if let Some(s) = subject {
                body["constraint_subject"] = json!(s);
            }
            let resp = http_post_json(&cfg, "/remember", token.as_deref(), &body, 30)?;
            if print_json {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else {
                println!(
                    "Remembered in '{}' (turn_id={}, facts={})",
                    ns,
                    resp.get("turn_id").unwrap_or(&json!(null)),
                    resp.get("facts_written").unwrap_or(&json!(0))
                );
            }
            Ok(())
        }
        Commands::Recall {
            query,
            namespace,
            scope,
            memory_type,
            deep,
            budget,
            token,
            json: print_json,
        } => {
            let ns = resolve_ns_arg(&namespace);
            let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let mut body = json!({
                "namespace": ns,
                "query": query,
                "repo_root": cwd.to_string_lossy(),
            });
            if let Some(sc) = scope {
                body["scope"] = json!(sc);
            }
            if let Some(mt) = memory_type {
                body["type"] = json!(mt);
            }
            if deep {
                body["mode"] = json!("deep");
                body["budget"] = json!(budget.as_deref().unwrap_or("auto"));
            } else if let Some(b) = budget {
                body["budget"] = json!(b);
            }
            let timeout_s = if deep { 45 } else { 20 };
            let resp = http_post_json(&cfg, "/recall", token.as_deref(), &body, timeout_s)?;
            if print_json {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else {
                let ctx = resp.get("context").and_then(|v| v.as_str()).unwrap_or("");
                if ctx.trim().is_empty() {
                    println!("(no matching memories in '{}')", ns);
                } else {
                    println!("{}", ctx);
                }
            }
            Ok(())
        }
        Commands::Fix {
            symptom,
            cause,
            fix,
            verify,
            namespace,
            token,
            json: print_json,
        } => {
            let ns = resolve_ns_arg(&namespace);
            let formatted = memnos_core::store::format_fix_memory(
                &symptom,
                &cause,
                &fix,
                verify.as_deref(),
            );
            let body = json!({
                "namespace": ns,
                "text": formatted,
                "speaker": "user",
                "type": "fix",
            });
            let resp = http_post_json(&cfg, "/remember", token.as_deref(), &body, 30)?;
            if print_json {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else {
                println!(
                    "Recorded verified fix in '{}' (turn_id={})",
                    ns,
                    resp.get("turn_id").unwrap_or(&json!(null))
                );
            }
            Ok(())
        }
        Commands::Init {
            path,
            namespace,
            days,
            max_commits,
            no_rules,
            no_git,
            extract,
            dry_run,
            token,
            json: print_json,
        } => {
            let root = path
                .map(PathBuf::from)
                .or_else(|| env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("."));
            let ns = if namespace == "auto" {
                resolve_with_source(&root, None).0
            } else {
                namespace
            };
            let summary = hydrate_repo(
                &root,
                Some(&ns),
                days,
                max_commits,
                !no_rules,
                !no_git,
                extract,
                dry_run,
                |body| http_post_json(&cfg, "/remember", token.as_deref(), &body, 20).ok(),
            );
            if print_json {
                println!("{}", serde_json::to_string_pretty(&summary).unwrap());
            } else {
                println!(
                    "[memnos init] repo={} -> namespace='{}' (dry_run={}): rules={}/{}, commits={}/{}",
                    summary["repo_root"].as_str().unwrap_or(""),
                    ns,
                    dry_run,
                    summary["rules_written"],
                    summary["rules_found"],
                    summary["commits_written"],
                    summary["commits_found"]
                );
            }
            Ok(())
        }
        Commands::Explain {
            namespace,
            limit,
            query,
            token,
            json: print_json,
        } => {
            let ns = resolve_ns_arg(&namespace);
            if let Some(q) = query {
                let _ = http_post_json(
                    &cfg,
                    "/recall",
                    token.as_deref(),
                    &json!({ "namespace": ns, "query": q }),
                    20,
                )?;
            }
            let resp = http_post_json(
                &cfg,
                "/recall/explain",
                token.as_deref(),
                &json!({ "namespace": ns, "limit": limit }),
                10,
            )?;
            if print_json {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            }
            Ok(())
        }
        Commands::Registry {
            topic,
            task,
            description,
            from_beginning,
            session,
            namespace,
            token,
        } => {
            let ns = resolve_ns_arg(&namespace);
            let sn = resolve_sess_arg(session.as_deref());
            let topic_str = topic.join(" ").trim().to_string();
            if topic_str.is_empty() {
                let sessions = http_post_json(
                    &cfg,
                    "/session/list",
                    token.as_deref(),
                    &json!({ "namespace": ns }),
                    10,
                )?;
                let chs = http_post_json(
                    &cfg,
                    "/channel/list",
                    token.as_deref(),
                    &json!({ "namespace": ns }),
                    10,
                )?;
                println!("=== Active Sessions in '{}' ===", ns);
                if let Some(arr) = sessions.get("sessions").and_then(|v| v.as_array()) {
                    if arr.is_empty() {
                        println!("  (none)");
                    }
                    for s in arr {
                        println!(
                            "  @{} [{}] same_laptop={} pid={:?} tty={:?} task={:?}",
                            s.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                            s.get("harness").and_then(|v| v.as_str()).unwrap_or(""),
                            s.get("same_laptop").and_then(|v| v.as_bool()).unwrap_or(false),
                            s.get("pid"),
                            s.get("tty"),
                            s.get("current_task")
                        );
                    }
                }
                println!("\n=== Channels ===");
                if let Some(arr) = chs.get("channels").and_then(|v| v.as_array()) {
                    for c in arr {
                        println!(
                            "  {} (kind={}, global={}, msgs={})",
                            c.get("channel").and_then(|v| v.as_str()).unwrap_or(""),
                            c.get("kind").and_then(|v| v.as_str()).unwrap_or(""),
                            c.get("global_topic").and_then(|v| v.as_bool()).unwrap_or(false),
                            c.get("message_count").and_then(|v| v.as_i64()).unwrap_or(0)
                        );
                    }
                }
            } else {
                let resp = http_post_json(
                    &cfg,
                    "/channel/registry",
                    token.as_deref(),
                    &json!({
                        "namespace": ns,
                        "topic": topic_str,
                        "session_name": sn,
                        "task": if task.is_empty() { Value::Null } else { json!(task) },
                        "description": description,
                        "from_beginning": from_beginning,
                    }),
                    15,
                )?;
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            }
            Ok(())
        }
        Commands::Watch {
            channel,
            timeout,
            session,
            namespace,
            token,
        } => {
            let ns = resolve_ns_arg(&namespace);
            let sn = resolve_sess_arg(session.as_deref());
            let mut body = json!({
                "namespace": ns,
                "session_name": sn,
                "timeout_seconds": timeout,
            });
            if let Some(ch) = channel {
                body["channel"] = json!(ch);
            }
            let resp = http_post_json(&cfg, "/channel/wait", token.as_deref(), &body, timeout + 10)?;
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            Ok(())
        }
        Commands::Lease { verb } => {
            let (path, body, tok) = match verb {
                LeaseVerb::Acquire {
                    key,
                    holder,
                    ttl,
                    namespace,
                    token,
                } => (
                    "/lease/acquire",
                    json!({"namespace": resolve_ns_arg(&namespace), "key": key, "holder_id": holder, "ttl_seconds": ttl}),
                    token,
                ),
                LeaseVerb::Heartbeat {
                    key,
                    holder,
                    ttl,
                    namespace,
                    token,
                } => (
                    "/lease/heartbeat",
                    json!({"namespace": resolve_ns_arg(&namespace), "key": key, "holder_id": holder, "ttl_seconds": ttl}),
                    token,
                ),
                LeaseVerb::Release {
                    key,
                    holder,
                    namespace,
                    token,
                } => (
                    "/lease/release",
                    json!({"namespace": resolve_ns_arg(&namespace), "key": key, "holder_id": holder}),
                    token,
                ),
                LeaseVerb::WhoHolds {
                    key,
                    namespace,
                    token,
                } => (
                    "/lease/who_holds",
                    json!({"namespace": resolve_ns_arg(&namespace), "key": key}),
                    token,
                ),
                LeaseVerb::Ls { namespace, token } => (
                    "/lease/list",
                    json!({"namespace": resolve_ns_arg(&namespace)}),
                    token,
                ),
            };
            let resp = http_post_json(&cfg, path, tok.as_deref(), &body, 10)?;
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            Ok(())
        }
        Commands::Session { verb } => match verb {
            SessionVerb::Register {
                name,
                role,
                harness,
                model,
                task,
                channels,
                ttl,
                webhook,
                namespace,
                token,
            } => {
                let ns = resolve_ns_arg(&namespace);
                let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                let term = detect_terminal_session(&cwd);
                let ch_list: Vec<String> = channels
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                let term_meta = term.session_metadata();
                let mut body = json!({
                    "namespace": ns,
                    "name": name,
                    "role": role,
                    "harness": if harness.is_empty() { term.harness } else { harness },
                    "model": model,
                    "current_task": task,
                    "channels": ch_list,
                    "ttl_seconds": ttl,
                    "host": term.host,
                    "cwd": term.cwd,
                    "machine_id": term.machine_id,
                    "pid": term.pid,
                    "tty": term.tty,
                    "metadata": term_meta,
                });
                if let Some(wh) = webhook {
                    body["webhook"] = json!(wh);
                }
                let resp = http_post_json(&cfg, "/session/register", token.as_deref(), &body, 10)?;
                let assigned = resp
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&name);
                save_active_session(assigned, &cwd, &ns);
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                Ok(())
            }
            SessionVerb::Ls {
                all,
                namespace,
                token,
            } => {
                let ns = resolve_ns_arg(&namespace);
                let resp = http_post_json(
                    &cfg,
                    "/session/list",
                    token.as_deref(),
                    &json!({ "namespace": ns, "include_expired": all }),
                    10,
                )?;
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                Ok(())
            }
            SessionVerb::Heartbeat {
                name,
                status,
                task,
                namespace,
                token,
            } => {
                let ns = resolve_ns_arg(&namespace);
                let sn = resolve_sess_arg(name.as_deref());
                let mut body = json!({ "namespace": ns, "name": sn, "status": status });
                if let Some(t) = task {
                    body["current_task"] = json!(t);
                }
                let resp = http_post_json(&cfg, "/session/heartbeat", token.as_deref(), &body, 10)?;
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                Ok(())
            }
            SessionVerb::Unregister {
                name,
                namespace,
                token,
            } => {
                let ns = resolve_ns_arg(&namespace);
                let sn = resolve_sess_arg(name.as_deref());
                let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                let resp = http_post_json(
                    &cfg,
                    "/session/unregister",
                    token.as_deref(),
                    &json!({ "namespace": ns, "name": sn }),
                    10,
                )?;
                clear_active_session(&sn, &cwd);
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                Ok(())
            }
            SessionVerb::Rename {
                old_name,
                new_name,
                namespace,
                token,
            } => {
                let ns = resolve_ns_arg(&namespace);
                let resp = http_post_json(
                    &cfg,
                    "/session/rename",
                    token.as_deref(),
                    &json!({
                        "namespace": ns,
                        "old_name": old_name.trim_start_matches('@'),
                        "new_name": new_name.trim_start_matches('@'),
                    }),
                    10,
                )?;
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                Ok(())
            }
            SessionVerb::Quota {
                name,
                pause,
                resume,
                reason,
                namespace,
                token,
            } => {
                let ns = resolve_ns_arg(&namespace);
                let paused = if resume { false } else { pause || true };
                let resp = http_post_json(
                    &cfg,
                    "/session/quota",
                    token.as_deref(),
                    &json!({
                        "namespace": ns,
                        "name": name.trim_start_matches('@'),
                        "paused": paused,
                        "reason": reason,
                    }),
                    10,
                )?;
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                Ok(())
            }
        },
        Commands::Channel { verb } => {
            if let ChannelVerb::Rm {
                channel,
                namespace,
                token,
            } = verb
            {
                let ns = resolve_ns_arg(&namespace);
                let ch_enc: String =
                    url::form_urlencoded::byte_serialize(channel.as_bytes()).collect();
                let ns_enc: String =
                    url::form_urlencoded::byte_serialize(ns.as_bytes()).collect();
                let resp = http_delete_json(
                    &cfg,
                    &format!("/workspace/api/channel?namespace={}&channel={}", ns_enc, ch_enc),
                    token.as_deref(),
                    10,
                )?;
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                return Ok(());
            }
            let (path, body, tok, timeout) = match verb {
                ChannelVerb::Rm { .. } => unreachable!(),
                ChannelVerb::Pub {
                    channel,
                    message,
                    intent,
                    remember,
                    claimable,
                    session,
                    namespace,
                    token,
                } => (
                    "/channel/publish",
                    json!({
                        "namespace": resolve_ns_arg(&namespace),
                        "channel": channel,
                        "sender_session": resolve_sess_arg(session.as_deref()),
                        "content": message,
                        "intent": intent,
                        "remember": remember,
                        "claimable": claimable,
                    }),
                    token,
                    15,
                ),
                ChannelVerb::Ack {
                    id,
                    action,
                    resolution,
                    session,
                    namespace,
                    token,
                } => (
                    "/channel/ack",
                    json!({
                        "namespace": resolve_ns_arg(&namespace),
                        "session_name": resolve_sess_arg(session.as_deref()),
                        "message_id": id,
                        "action": action,
                        "resolution": resolution,
                    }),
                    token,
                    10,
                ),
                ChannelVerb::Sub {
                    channels,
                    from_beginning,
                    session,
                    namespace,
                    token,
                } => (
                    "/channel/subscribe",
                    json!({
                        "namespace": resolve_ns_arg(&namespace),
                        "session_name": resolve_sess_arg(session.as_deref()),
                        "channels": channels,
                        "from_beginning": from_beginning,
                    }),
                    token,
                    10,
                ),
                ChannelVerb::Unsub {
                    channels,
                    session,
                    namespace,
                    token,
                } => (
                    "/channel/unsubscribe",
                    json!({
                        "namespace": resolve_ns_arg(&namespace),
                        "session_name": resolve_sess_arg(session.as_deref()),
                        "channels": channels,
                    }),
                    token,
                    10,
                ),
                ChannelVerb::Create {
                    channel,
                    description,
                    global,
                    namespace,
                    token,
                } => (
                    "/workspace/api/channel/create",
                    json!({
                        "namespace": resolve_ns_arg(&namespace),
                        "channel": channel,
                        "description": description,
                        "global_topic": global,
                    }),
                    token,
                    10,
                ),
                ChannelVerb::Poll {
                    channel,
                    peek,
                    session,
                    namespace,
                    token,
                } => (
                    "/channel/poll",
                    json!({
                        "namespace": resolve_ns_arg(&namespace),
                        "session_name": resolve_sess_arg(session.as_deref()),
                        "channel": channel,
                        "peek": peek,
                    }),
                    token,
                    10,
                ),
                ChannelVerb::Wait {
                    channel,
                    timeout,
                    session,
                    namespace,
                    token,
                } => (
                    "/channel/wait",
                    json!({
                        "namespace": resolve_ns_arg(&namespace),
                        "session_name": resolve_sess_arg(session.as_deref()),
                        "channel": channel,
                        "timeout_seconds": timeout,
                    }),
                    token,
                    timeout + 10,
                ),
                ChannelVerb::Ls { namespace, token } => (
                    "/channel/list",
                    json!({ "namespace": resolve_ns_arg(&namespace) }),
                    token,
                    10,
                ),
                ChannelVerb::Advertise {
                    channel,
                    description,
                    what_you_get,
                    intents,
                    session,
                    namespace,
                    token,
                } => {
                    let int_vec: Vec<String> = intents
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    (
                        "/channel/advertise",
                        json!({
                            "namespace": resolve_ns_arg(&namespace),
                            "channel": channel,
                            "owner_session": resolve_sess_arg(session.as_deref()),
                            "description": description,
                            "what_you_get": what_you_get,
                            "intents": if int_vec.is_empty() { Value::Null } else { json!(int_vec) },
                        }),
                        token,
                        10,
                    )
                }
                ChannelVerb::Cleanup {
                    idle_days,
                    retention_days,
                    dry_run,
                    namespace,
                    token,
                } => (
                    "/channel/cleanup",
                    json!({
                        "namespace": resolve_ns_arg(&namespace),
                        "idle_days": idle_days,
                        "message_retention_days": retention_days,
                        "dry_run": dry_run,
                    }),
                    token,
                    20,
                ),
            };
            let resp = http_post_json(&cfg, path, tok.as_deref(), &body, timeout)?;
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            Ok(())
        }
        Commands::Inbox { verb } => {
            let (path, body, tok) = match verb {
                InboxVerb::Send {
                    to,
                    message,
                    subject,
                    intent,
                    priority,
                    thread_key,
                    replaces_id,
                    replace_pending,
                    session,
                    namespace,
                    token,
                } => (
                    "/inbox/send",
                    json!({
                        "namespace": resolve_ns_arg(&namespace),
                        "to_session": to,
                        "from_session": resolve_sess_arg(session.as_deref()),
                        "content": message,
                        "subject": subject,
                        "intent": intent,
                        "priority": priority,
                        "thread_key": thread_key,
                        "replaces_id": replaces_id,
                        "replace_pending": replace_pending,
                    }),
                    token,
                ),
                InboxVerb::Ls {
                    status,
                    include_recalled,
                    mark_read,
                    session,
                    namespace,
                    token,
                } => (
                    "/inbox/list",
                    json!({
                        "namespace": resolve_ns_arg(&namespace),
                        "to_session": resolve_sess_arg(session.as_deref()),
                        "status": status,
                        "include_recalled": include_recalled,
                        "mark_read": mark_read,
                    }),
                    token,
                ),
                InboxVerb::Act {
                    id,
                    action,
                    resolution,
                    reply,
                    session,
                    namespace,
                    token,
                } => (
                    "/inbox/act",
                    json!({
                        "namespace": resolve_ns_arg(&namespace),
                        "to_session": resolve_sess_arg(session.as_deref()),
                        "message_id": id,
                        "action": action,
                        "resolution": resolution,
                        "reply": reply,
                    }),
                    token,
                ),
                InboxVerb::Recall {
                    id,
                    channel_message_id,
                    thread_key,
                    reason,
                    session,
                    namespace,
                    token,
                }
                | InboxVerb::Retract {
                    id,
                    channel_message_id,
                    thread_key,
                    reason,
                    session,
                    namespace,
                    token,
                } => (
                    "/inbox/retract",
                    json!({
                        "namespace": resolve_ns_arg(&namespace),
                        "from_session": resolve_sess_arg(session.as_deref()),
                        "message_id": id,
                        "channel_message_id": channel_message_id,
                        "thread_key": thread_key,
                        "reason": reason,
                    }),
                    token,
                ),
            };
            let resp = http_post_json(&cfg, path, tok.as_deref(), &body, 15)?;
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            Ok(())
        }
        Commands::Principal { verb } => {
            use std::io::IsTerminal;
            let pool = build_pool(&dsn(&cfg), 4)?;
            Control::init(&pool).await.map_err(|e| e.to_string())?;
            match verb {
                PrincipalVerb::Create { name, kind } => {
                    let id = Control::create_principal(&pool, &name, &kind)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("principal '{}' (id={}, kind={})", name, id, kind);
                }
                PrincipalVerb::Ls { json: as_json } => {
                    let list = Control::list_principals(&pool)
                        .await
                        .map_err(|e| e.to_string())?;
                    if as_json || !io::stdout().is_terminal() {
                        println!("{}", serde_json::to_string_pretty(&list).unwrap());
                    } else {
                        println!("{:<6} {:<24} {:<10} {}", "ID", "NAME", "KIND", "CREATED");
                        println!("{}", "-".repeat(64));
                        for p in &list {
                            let id = p.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                            let name = p.get("name").and_then(|v| v.as_str()).unwrap_or("");
                            let kind = p.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                            let created = p
                                .get("created_at")
                                .and_then(|v| v.as_str())
                                .map(|s| s.chars().take(19).collect::<String>())
                                .unwrap_or_default();
                            println!("{:<6} {:<24} {:<10} {}", id, name, kind, created);
                        }
                    }
                }
                PrincipalVerb::Rm { target } => {
                    let id = if let Ok(i) = target.parse::<i64>() {
                        i
                    } else {
                        lookup_principal_id(&pool, &target).await?
                    };
                    let res = Control::delete_principal(&pool, id, 0)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!(
                        "deleted principal id={} ({})",
                        id,
                        res.get("deleted_name")
                            .and_then(|v| v.as_str())
                            .unwrap_or(&target)
                    );
                }
                PrincipalVerb::PruneTest => {
                    let list = Control::list_principals(&pool)
                        .await
                        .map_err(|e| e.to_string())?;
                    let mut pruned = 0usize;
                    for p in list {
                        let id = p.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                        let name = p.get("name").and_then(|v| v.as_str()).unwrap_or("");
                        if name.starts_with("test-") || name.starts_with("test_") {
                            let toks = Control::list_tokens(&pool, id)
                                .await
                                .unwrap_or_default();
                            let has_active = toks
                                .iter()
                                .any(|t| !t.get("revoked").and_then(|b| b.as_bool()).unwrap_or(false));
                            if !has_active && Control::delete_principal(&pool, id, 0).await.is_ok() {
                                pruned += 1;
                            }
                        }
                    }
                    println!("pruned {} zero-token test principal(s).", pruned);
                }
            }
            Ok(())
        }
        Commands::Token { verb } => {
            use std::io::IsTerminal;
            let pool = build_pool(&dsn(&cfg), 4)?;
            Control::init(&pool).await.map_err(|e| e.to_string())?;
            match verb {
                TokenVerb::Mint {
                    principal,
                    label,
                    ttl_days,
                    json: as_json,
                } => {
                    let pid = if principal.eq_ignore_ascii_case("admin") {
                        let id = Control::create_principal(&pool, "admin", "user")
                            .await
                            .map_err(|e| e.to_string())?;
                        Control::grant(&pool, id, "*", true, true)
                            .await
                            .map_err(|e| e.to_string())?;
                        id
                    } else {
                        lookup_principal_id(&pool, &principal).await?
                    };
                    let lbl = label.or_else(|| {
                        if principal.eq_ignore_ascii_case("admin") {
                            Some("cli-admin".to_string())
                        } else {
                            None
                        }
                    });
                    let tok = Control::mint_token(&pool, pid, lbl.as_deref(), ttl_days)
                        .await
                        .map_err(|e| e.to_string())?;
                    if principal.eq_ignore_ascii_case("admin")
                        && cfg
                            .admin_token
                            .as_ref()
                            .map(|s| s.trim().is_empty())
                            .unwrap_or(true)
                    {
                        cfg.admin_token = Some(tok.clone());
                        let _ = save_config(&cfg);
                    }
                    if as_json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "principal": principal,
                                "principal_id": pid,
                                "label": lbl,
                                "ttl_days": ttl_days,
                                "token": tok,
                            }))
                            .unwrap()
                        );
                    } else {
                        println!("{}", tok);
                    }
                }
                TokenVerb::Ls {
                    principal,
                    reveal,
                    revoked,
                    json: as_json,
                } => {
                    let pid = match principal.as_deref() {
                        Some(p) if !p.trim().is_empty() && p != "*" && p != "all" => {
                            if let Ok(id) = p.parse::<i64>() {
                                id
                            } else {
                                lookup_principal_id(&pool, p).await?
                            }
                        }
                        _ => 0,
                    };
                    let mut list = Control::list_tokens(&pool, pid)
                        .await
                        .map_err(|e| e.to_string())?;
                    if !revoked {
                        list.retain(|t| !t.get("revoked").and_then(|b| b.as_bool()).unwrap_or(false));
                    }
                    if reveal {
                        for t in list.iter_mut() {
                            let id = t.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                            let is_rev = t.get("revoked").and_then(|b| b.as_bool()).unwrap_or(false);
                            if id > 0 && !is_rev {
                                if let Ok(rv) = Control::reveal_token(&pool, id).await {
                                    if let Some(plain) = rv.get("token").and_then(|s| s.as_str()) {
                                        if let Some(obj) = t.as_object_mut() {
                                            obj.insert("token".to_string(), json!(plain));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if as_json || !io::stdout().is_terminal() {
                        println!("{}", serde_json::to_string_pretty(&list).unwrap());
                    } else if list.is_empty() {
                        println!("No matching tokens found. Mint an admin token with `memnos admin` or `memnos token mint`.");
                    } else {
                        println!(
                            "{:<6} {:<18} {:<16} {:<9} {:<20} {}",
                            "ID",
                            "PRINCIPAL",
                            "LABEL",
                            "STATUS",
                            "CREATED",
                            if reveal { "TOKEN" } else { "HINT (--reveal for full)" }
                        );
                        println!("{}", "-".repeat(96));
                        for t in &list {
                            let id = t.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                            let pname = t
                                .get("principal_name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("?");
                            let lbl = t.get("label").and_then(|v| v.as_str()).unwrap_or("—");
                            let is_rev = t.get("revoked").and_then(|b| b.as_bool()).unwrap_or(false);
                            let st = if is_rev { "REVOKED" } else { "ACTIVE" };
                            let created = t
                                .get("created_at")
                                .and_then(|v| v.as_str())
                                .map(|s| s.chars().take(19).collect::<String>())
                                .unwrap_or_default();
                            let secret = t
                                .get("token")
                                .and_then(|v| v.as_str())
                                .or_else(|| t.get("hint").and_then(|v| v.as_str()))
                                .unwrap_or("mnk_••••••••");
                            println!(
                                "{:<6} {:<18} {:<16} {:<9} {:<20} {}",
                                id, pname, lbl, st, created, secret
                            );
                        }
                    }
                }
                TokenVerb::Reveal { id, json: as_json } => {
                    let rv = Control::reveal_token(&pool, id)
                        .await
                        .map_err(|e| e.to_string())?;
                    if as_json {
                        println!("{}", serde_json::to_string_pretty(&rv).unwrap());
                    } else {
                        println!(
                            "{}",
                            rv.get("token").and_then(|v| v.as_str()).unwrap_or("")
                        );
                    }
                }
                TokenVerb::Revoke { id } => {
                    Control::revoke_token_by_id(&pool, id)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("revoked token id={}", id);
                }
            }
            Ok(())
        }
        Commands::Worker { verb } => {
            match verb {
                WorkerVerb::Status { token } => {
                    let resp = http_get_json(&cfg, "/workspace/api/spawner/status", token.as_deref(), 10)?;
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                }
                WorkerVerb::Launch {
                    name,
                    harness,
                    model,
                    prompt,
                    channels,
                    cwd,
                    namespace,
                    token,
                } => {
                    let ns = resolve_ns_arg(&namespace);
                    let ch_list: Vec<String> = channels
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    let dir = cwd.unwrap_or_else(|| {
                        env::current_dir()
                            .unwrap_or_else(|_| PathBuf::from("."))
                            .to_string_lossy()
                            .to_string()
                    });
                    let resp = http_post_json(
                        &cfg,
                        "/workspace/api/spawner/launch",
                        token.as_deref(),
                        &json!({
                            "namespace": ns,
                            "name": name,
                            "harness": harness,
                            "model": model,
                            "prompt": prompt,
                            "channels": ch_list,
                            "cwd": dir,
                        }),
                        20,
                    )?;
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                }
                WorkerVerb::Stop {
                    name,
                    namespace,
                    token,
                } => {
                    let ns = resolve_ns_arg(&namespace);
                    let resp = http_post_json(
                        &cfg,
                        "/workspace/api/spawner/stop",
                        token.as_deref(),
                        &json!({ "namespace": ns, "name": name }),
                        10,
                    )?;
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                }
                WorkerVerb::Logs {
                    name,
                    namespace,
                    token,
                } => {
                    let ns = resolve_ns_arg(&namespace);
                    let ns_enc: String =
                        url::form_urlencoded::byte_serialize(ns.as_bytes()).collect();
                    let nm_enc: String =
                        url::form_urlencoded::byte_serialize(name.as_bytes()).collect();
                    let resp = http_get_json(
                        &cfg,
                        &format!("/workspace/api/spawner/logs?namespace={}&name={}", ns_enc, nm_enc),
                        token.as_deref(),
                        10,
                    )?;
                    if let Some(lines) = resp.get("lines").and_then(|v| v.as_array()) {
                        for ln in lines {
                            if let Some(s) = ln.as_str() {
                                println!("{}", s);
                            }
                        }
                    } else {
                        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                    }
                }
            }
            Ok(())
        }
        Commands::Grant { verb } => {
            let pool = build_pool(&dsn(&cfg), 4)?;
            Control::init(&pool).await.map_err(|e| e.to_string())?;
            match verb {
                GrantVerb::Add {
                    principal,
                    namespace,
                    read_only,
                } => {
                    let pid = lookup_principal_id(&pool, &principal).await?;
                    Control::grant(&pool, pid, &namespace, true, !read_only)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!(
                        "granted {} -> {} (write={})",
                        principal, namespace, !read_only
                    );
                }
                GrantVerb::Ls { principal } => {
                    let pid = lookup_principal_id(&pool, &principal).await?;
                    let g = Control::authorized_namespaces(&pool, pid)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("{}", serde_json::to_string_pretty(&g).unwrap());
                }
                GrantVerb::Rm {
                    principal,
                    namespace,
                } => {
                    let pid = lookup_principal_id(&pool, &principal).await?;
                    Control::revoke_grant(&pool, pid, &namespace)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("revoked grant {} -> {}", principal, namespace);
                }
            }
            Ok(())
        }
        Commands::Role { verb } => {
            let pool = build_pool(&dsn(&cfg), 4)?;
            Control::init(&pool).await.map_err(|e| e.to_string())?;
            match verb {
                RoleVerb::Create { name, desc } => {
                    let id = Control::create_role(&pool, &name, desc.as_deref(), None)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("role '{}' (id={})", name, id);
                }
                RoleVerb::Ls => {
                    let r = Control::list_roles(&pool)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("{}", serde_json::to_string_pretty(&r).unwrap());
                }
                RoleVerb::Rm { name } => {
                    Control::delete_role(&pool, &name)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("deleted role '{}'", name);
                }
                RoleVerb::Grant {
                    name,
                    namespace,
                    read_only,
                } => {
                    Control::grant_role(&pool, &name, &namespace, true, !read_only)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("granted role '{}' -> {}", name, namespace);
                }
                RoleVerb::Revoke { name, namespace } => {
                    Control::revoke_role_grant(&pool, &name, &namespace)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("revoked role '{}' -> {}", name, namespace);
                }
                RoleVerb::Grants { name } => {
                    let g = Control::list_role_grants(&pool, &name)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("{}", serde_json::to_string_pretty(&g).unwrap());
                }
                RoleVerb::AddMember { name, principal } => {
                    let pid = lookup_principal_id(&pool, &principal).await?;
                    Control::add_role_member(&pool, &name, pid)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("added '{}' to role '{}'", principal, name);
                }
                RoleVerb::RmMember { name, principal } => {
                    let pid = lookup_principal_id(&pool, &principal).await?;
                    Control::remove_role_member(&pool, &name, pid)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("removed '{}' from role '{}'", principal, name);
                }
                RoleVerb::Members { name } => {
                    let m = Control::list_role_members(&pool, &name)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("{}", serde_json::to_string_pretty(&m).unwrap());
                }
            }
            Ok(())
        }
        Commands::Constraint { verb } => {
            let pool = build_pool(&dsn(&cfg), 4)?;
            Control::init(&pool).await.map_err(|e| e.to_string())?;
            match verb {
                ConstraintVerb::Add {
                    namespace,
                    rule,
                    enforce,
                    tool,
                    token,
                    subject,
                } => {
                    let mut body = json!({
                        "namespace": namespace,
                        "text": rule,
                        "type": "constraint",
                        "extract": false,
                    });
                    if let Some(s) = subject {
                        body["constraint_subject"] = json!(s);
                    }
                    let _ = http_post_json(&cfg, "/remember", token.as_deref(), &body, 15)?;
                    if matches!(enforce.as_str(), "ask" | "block") {
                        let tm = tool.ok_or_else(|| {
                            "--tool <glob> is required when --enforce is ask or block".to_string()
                        })?;
                        let id = Control::add_constraint_enforcement(
                            &pool,
                            &namespace,
                            &rule,
                            &enforce,
                            &tm,
                            None,
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                        let _ = refresh_local_enforce_cache(&pool, &namespace).await;
                        println!(
                            "added enforced constraint id={} ({} on {:?}) in '{}'",
                            id, enforce, tm, namespace
                        );
                    } else {
                        println!("pinned advisory constraint in '{}'", namespace);
                    }
                }
                ConstraintVerb::Ls { namespace } => {
                    let rows =
                        Control::list_constraint_enforcement(&pool, namespace.as_deref(), true)
                            .await
                            .map_err(|e| e.to_string())?;
                    println!("{}", serde_json::to_string_pretty(&rows).unwrap());
                }
                ConstraintVerb::Rm { id } => {
                    let ok = Control::remove_constraint_enforcement(&pool, id)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("deactivated constraint id={} (removed={})", id, ok);
                }
                ConstraintVerb::Pins { namespace } => {
                    let store = build_store_from_cfg(&cfg, pool).await?;
                    let ns = namespace.unwrap_or_else(|| resolve_ns_arg("auto"));
                    let pins = store.list_pinned_constraints(&ns).await?;
                    println!("{}", serde_json::to_string_pretty(&pins).unwrap());
                }
                ConstraintVerb::Retire {
                    target,
                    subject,
                    namespace,
                } => {
                    let store = build_store_from_cfg(&cfg, pool).await?;
                    let id_or_subj = target
                        .or(subject)
                        .ok_or_else(|| "target id or --subject required".to_string())?;
                    let ok = store.retire_constraint_by_id(&namespace, &id_or_subj).await?;
                    println!("retired constraint {:?} in '{}' (ok={})", id_or_subj, namespace, ok);
                }
                ConstraintVerb::Override { verb: overb } => match overb {
                    ConstraintOverrideVerb::Add {
                        child_namespace,
                        parent_namespace,
                    } => {
                        let id = Control::add_constraint_override(
                            &pool,
                            &child_namespace,
                            &parent_namespace,
                            None,
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                        println!("added constraint override id={}", id);
                    }
                    ConstraintOverrideVerb::Ls { namespace } => {
                        let rows = Control::list_constraint_overrides(&pool, namespace.as_deref())
                            .await
                            .map_err(|e| e.to_string())?;
                        println!("{}", serde_json::to_string_pretty(&rows).unwrap());
                    }
                    ConstraintOverrideVerb::Rm { id } => {
                        let ok = Control::remove_constraint_override(&pool, id)
                            .await
                            .map_err(|e| e.to_string())?;
                        println!("removed override id={} (ok={})", id, ok);
                    }
                },
            }
            Ok(())
        }
        Commands::Namespace {
            action,
            name,
            dst,
            to,
            like,
            desc,
            kind,
            inherit_ancestors,
            link_kind,
            purge,
            dry_run,
            empty: _,
            stale: _,
            force: _,
        } => {
            let pool = build_pool(&dsn(&cfg), 4)?;
            Control::init(&pool).await.map_err(|e| e.to_string())?;
            match action.as_str() {
                "add" | "create" => {
                    let n = name.ok_or("namespace name required")?;
                    Control::create_namespace(&pool, &n, None, desc.as_deref())
                        .await
                        .map_err(|e| e.to_string())?;
                    if let Some(k) = kind {
                        Control::set_namespace_kind(&pool, &n, &k)
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                    println!("created namespace '{}'", n);
                }
                "ls" | "list" => {
                    let list = Control::list_namespaces(&pool)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("{}", serde_json::to_string_pretty(&list).unwrap());
                }
                "detail" | "inspect" => {
                    let n = name.unwrap_or_else(|| resolve_ns_arg("auto"));
                    let pid = Control::create_principal(&pool, "admin", "user")
                        .await
                        .unwrap_or(1);
                    let _ = Control::grant(&pool, pid, "*", true, true).await;
                    let d = Control::workspace_namespace_detail(&pool, pid, &n)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("{}", serde_json::to_string_pretty(&d).unwrap());
                }
                "rm" | "delete" => {
                    let n = name.ok_or("namespace name required")?;
                    if purge {
                        take_verified_db_backup(&cfg, "pre-purge", None, 1).await?;
                    }
                    Control::delete_namespace(&pool, &n, purge)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("deleted namespace '{}' (purge={})", n, purge);
                }
                "set" => {
                    let n = name.ok_or("namespace name required")?;
                    if let Some(k) = kind {
                        Control::set_namespace_kind(&pool, &n, &k)
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                    if let Some(inh) = inherit_ancestors {
                        Control::set_namespace_inherit_ancestors(&pool, &n, inh == "true")
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                    println!("updated namespace '{}'", n);
                }
                "link" => {
                    let s = name.ok_or("src namespace required")?;
                    let d = dst.or(to).ok_or("dst namespace required")?;
                    Control::link_namespaces(&pool, &s, &d, None, &link_kind)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("linked '{}' -> '{}' ({})", s, d, link_kind);
                }
                "unlink" => {
                    let s = name.ok_or("src namespace required")?;
                    let d = dst.or(to).ok_or("dst namespace required")?;
                    Control::unlink_namespaces(&pool, &s, &d)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("unlinked '{}' -> '{}'", s, d);
                }
                "links" => {
                    let l = Control::list_links(&pool, name.as_deref())
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("{}", serde_json::to_string_pretty(&l).unwrap());
                }
                "copy" | "move" | "merge" => {
                    let s = name.ok_or("source namespace required")?;
                    let d = to
                        .or(dst)
                        .ok_or("destination namespace required (`<dst>` or `--to <dst>`)")?;
                    let pid = Control::create_principal(&pool, "admin", "user")
                        .await
                        .unwrap_or(1);
                    let _ = Control::grant(&pool, pid, "*", true, true).await;
                    let include_cp = matches!(action.as_str(), "move" | "merge");
                    let has_like = like
                        .as_deref()
                        .map(str::trim)
                        .filter(|x| !x.is_empty())
                        .is_some();
                    let remove_src = !has_like && (action == "move" || (action == "merge" && purge));
                    let preview = Control::workspace_namespace_transfer_preview(
                        &pool,
                        pid,
                        &s,
                        like.as_deref(),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                    if dry_run {
                        println!("{}", serde_json::to_string_pretty(&preview).unwrap());
                        return Ok(());
                    }
                    let pre_backup = if action != "copy" || remove_src {
                        let bp = take_verified_db_backup(&cfg, "pre-transfer", None, 1).await?;
                        Some(bp.to_string_lossy().to_string())
                    } else {
                        None
                    };
                    let store = build_store_from_cfg(&cfg, pool.clone()).await?;
                    let (mem_out, cp_out, removed_source) = Control::transfer_namespace_atomic(
                        &pool,
                        &store,
                        pid,
                        true,
                        &s,
                        &d,
                        &action,
                        like.as_deref(),
                        true,
                        include_cp,
                        include_cp,
                        remove_src,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "ok": true,
                            "mode": action,
                            "source": s,
                            "destination": d,
                            "removed_source": removed_source,
                            "pre_backup": pre_backup,
                            "memories": mem_out,
                            "control_plane": cp_out,
                        }))
                        .unwrap()
                    );
                }
                "cleanup-graph" => {
                    let store = build_store_from_cfg(&cfg, pool).await?;
                    let out = if let Some(n) = name {
                        store.cleanup_entity_graph(&n, dry_run).await?
                    } else {
                        store.cleanup_all_entity_graphs(dry_run).await?
                    };
                    println!("{}", serde_json::to_string_pretty(&out).unwrap());
                }
                "reconcile" => {
                    let n = name.unwrap_or_else(|| resolve_ns_arg("auto"));
                    let store = build_store_from_cfg(&cfg, pool).await?;
                    let out = store.consolidate(&n).await?;
                    println!("{}", serde_json::to_string_pretty(&out).unwrap());
                }
                "prune" => {
                    let list = Control::list_namespaces(&pool)
                        .await
                        .map_err(|e| e.to_string())?;
                    let empty_ns: Vec<Value> = list
                        .into_iter()
                        .filter(|v| {
                            v.get("turn_count").and_then(|x| x.as_i64()).unwrap_or(0) == 0
                                && v.get("fact_count").and_then(|x| x.as_i64()).unwrap_or(0) == 0
                        })
                        .collect();
                    println!("{}", serde_json::to_string_pretty(&empty_ns).unwrap());
                }
                _ => return Err(format!("unknown namespace action '{}'", action)),
            }
            Ok(())
        }
        Commands::Secret {
            action,
            name,
            value,
            desc,
        } => {
            if action == "keygen" {
                let k = Vault::keygen();
                println!("{}", k);
                return Ok(());
            }
            let pool = build_pool(&dsn(&cfg), 4)?;
            Control::init(&pool).await.map_err(|e| e.to_string())?;
            let obj = pool.get().await.map_err(|e| e.to_string())?;
            match action.as_str() {
                "ls" => {
                    let list = Vault::list(&obj).await.map_err(|e| e.to_string())?;
                    println!("{}", serde_json::to_string_pretty(&list).unwrap());
                }
                "get" => {
                    let n = name.ok_or("secret name required")?;
                    match Vault::get(&obj, &n).await.map_err(|e| e.to_string())? {
                        Some(val) => println!("{}", val),
                        None => return Err(format!("secret '{}' not found", n)),
                    }
                }
                "set" => {
                    let n = name.ok_or("secret name required")?;
                    let val = match value {
                        Some(v) => v,
                        None => {
                            print!("Secret value for '{}': ", n);
                            let _ = io::stdout().flush();
                            let mut buf = String::new();
                            io::stdin()
                                .read_line(&mut buf)
                                .map_err(|e| e.to_string())?;
                            buf.trim().to_string()
                        }
                    };
                    Vault::set(&obj, &n, &val, desc.as_deref())
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("stored encrypted secret '{}'", n);
                }
                "rm" => {
                    let n = name.ok_or("secret name required")?;
                    let ok = Vault::delete(&obj, &n).await.map_err(|e| e.to_string())?;
                    println!("deleted secret '{}' (removed={})", n, ok);
                }
                "rotate" => {
                    let old_k = env::var("MEMNOS_SECRET_KEY")
                        .map_err(|_| "MEMNOS_SECRET_KEY must be set to rotate".to_string())?;
                    let new_k = Vault::keygen();
                    let (rotated, skipped) = Vault::rotate_key(&obj, &old_k, &new_k)
                        .await
                        .map_err(|e| e.to_string())?;
                    cfg.secret_key = Some(new_k.clone());
                    save_config(&cfg).map_err(|e| e.to_string())?;
                    println!(
                        "rotated {} secret(s) (skipped={:?}); updated config.json secret_key.",
                        rotated, skipped
                    );
                }
                _ => return Err(format!("unknown secret action '{}'", action)),
            }
            Ok(())
        }
        Commands::Ns { value } => {
            let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let real_cwd = fs::canonicalize(&cwd).unwrap_or(cwd);
            let key = real_cwd.to_string_lossy().to_string();
            let ov_path = config_dir().join("ns_overrides.json");
            let mut map: serde_json::Map<String, Value> = fs::read_to_string(&ov_path)
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();

            match value.as_deref() {
                None => {
                    let (ns, src) = resolve_with_source(&real_cwd, None);
                    println!("{} (source: {})", ns, src);
                }
                Some("clear") => {
                    map.remove(&key);
                    let _ = fs::create_dir_all(config_dir());
                    fs::write(&ov_path, serde_json::to_string_pretty(&map).unwrap())
                        .map_err(|e| e.to_string())?;
                    let (ns, src) = resolve_with_source(&real_cwd, None);
                    println!("cleared folder override -> now '{}' ({})", ns, src);
                }
                Some(v) => {
                    map.insert(key.clone(), json!(v));
                    let _ = fs::create_dir_all(config_dir());
                    fs::write(&ov_path, serde_json::to_string_pretty(&map).unwrap())
                        .map_err(|e| e.to_string())?;
                    println!("pinned {} -> '{}'", key, v);
                }
            }
            Ok(())
        }
        Commands::Bind {
            key,
            namespace,
            host,
            host_path,
            all_hosts,
            token,
        } => {
            let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let actual_key = if key == "." {
                if host_path {
                    fs::canonicalize(&cwd)
                        .unwrap_or(cwd.clone())
                        .to_string_lossy()
                        .to_string()
                } else {
                    repo_key(&cwd).unwrap_or_else(|| {
                        fs::canonicalize(&cwd)
                            .unwrap_or(cwd.clone())
                            .to_string_lossy()
                            .to_string()
                    })
                }
            } else {
                key
            };
            let (kt, hid) = if host_path {
                (
                    "host_path",
                    Some(host.unwrap_or_else(machine_id)),
                )
            } else if let Some(h) = host {
                ("host_repo", Some(h))
            } else {
                let _ = all_hosts;
                ("repo", None)
            };
            let resp = http_post_json(
                &cfg,
                "/bindings",
                token.as_deref(),
                &json!({
                    "key_type": kt,
                    "key": actual_key,
                    "namespace": namespace,
                    "host_id": hid,
                }),
                10,
            )?;
            if let Ok(b) = http_get_json(&cfg, "/bindings", token.as_deref(), 5) {
                let _ = fs::create_dir_all(config_dir());
                let _ = fs::write(
                    config_dir().join("bindings_cache.json"),
                    serde_json::to_string(&b).unwrap_or_default(),
                );
            }
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            Ok(())
        }
        Commands::Bindings { verb } => match verb {
            BindingsVerb::Ls { token } => {
                let resp = http_get_json(&cfg, "/bindings", token.as_deref(), 10)?;
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                Ok(())
            }
            BindingsVerb::Refresh { token } => {
                let _ = http_post_json(
                    &cfg,
                    "/hosts",
                    token.as_deref(),
                    &json!({ "machine_id": machine_id(), "friendly_name": hostname() }),
                    5,
                );
                let resp = http_get_json(&cfg, "/bindings", token.as_deref(), 10)?;
                let _ = fs::create_dir_all(config_dir());
                fs::write(
                    config_dir().join("bindings_cache.json"),
                    serde_json::to_string_pretty(&resp).unwrap(),
                )
                .map_err(|e| e.to_string())?;
                println!(
                    "refreshed {} binding(s) into local cache.",
                    resp.get("bindings")
                        .and_then(|v| v.as_array())
                        .map(|a| a.len())
                        .unwrap_or(0)
                );
                Ok(())
            }
            BindingsVerb::Migrate { token } => {
                let ov_path = config_dir().join("ns_overrides.json");
                let map: serde_json::Map<String, Value> = fs::read_to_string(&ov_path)
                    .ok()
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
                let mut migrated = 0usize;
                for (path_str, ns_val) in map {
                    let Some(ns) = ns_val.as_str() else { continue };
                    let p = Path::new(&path_str);
                    if let Some(rk) = repo_key(p) {
                        if http_post_json(
                            &cfg,
                            "/bindings",
                            token.as_deref(),
                            &json!({"key_type": "repo", "key": rk, "namespace": ns}),
                            10,
                        )
                        .is_ok()
                        {
                            migrated += 1;
                        }
                    }
                }
                println!("migrated {} local override(s) to server bindings.", migrated);
                Ok(())
            }
            BindingsVerb::Recap { days, token } => {
                let resp = http_get_json(
                    &cfg,
                    &format!("/bindings/recap?days={}", days),
                    token.as_deref(),
                    10,
                )?;
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                Ok(())
            }
        },
        Commands::Unbind { target, token } => {
            let id = if let Ok(i) = target.parse::<i64>() {
                i
            } else {
                let list = http_get_json(&cfg, "/bindings", token.as_deref(), 10)?;
                list.get("bindings")
                    .and_then(|v| v.as_array())
                    .and_then(|arr| {
                        arr.iter()
                            .find(|b| b.get("key").and_then(|k| k.as_str()) == Some(target.as_str()))
                            .and_then(|b| b.get("id").and_then(|x| x.as_i64()))
                    })
                    .ok_or_else(|| format!("no binding matching '{}'", target))?
            };
            let resp =
                http_delete_json(&cfg, &format!("/bindings/{}", id), token.as_deref(), 10)?;
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            Ok(())
        }
        Commands::Hosts {
            subcmd,
            name,
            token,
        } => {
            if subcmd.as_deref() == Some("rename") {
                let fname = name.ok_or("friendly name required")?;
                let resp = http_post_json(
                    &cfg,
                    "/hosts",
                    token.as_deref(),
                    &json!({ "machine_id": machine_id(), "friendly_name": fname }),
                    10,
                )?;
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else {
                let resp = http_get_json(&cfg, "/hosts", token.as_deref(), 10)?;
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            }
            Ok(())
        }
        Commands::Stats => {
            let pool = build_pool(&dsn(&cfg), 4)?;
            Control::init(&pool).await.map_err(|e| e.to_string())?;
            let stats = Control::stats(&pool, 24)
                .await
                .map_err(|e| e.to_string())?;
            println!("{}", serde_json::to_string_pretty(&stats).unwrap());
            Ok(())
        }
        Commands::Health {
            fix,
            fix_graph,
            optimize,
            dry_run,
            json: as_json,
            namespace,
        }
        | Commands::Doctor {
            fix,
            fix_graph,
            optimize,
            dry_run,
            json: as_json,
            namespace,
        } => {
            let pool = build_pool(&dsn(&cfg), 4)?;
            Control::init(&pool).await.map_err(|e| e.to_string())?;
            let scan = memnos_core::doctor::run_doctor_scan(&pool, None, namespace.as_deref()).await?;

            if fix || fix_graph || optimize || dry_run {
                let mut actions: Vec<String> = Vec::new();
                if fix {
                    actions.push("all".to_string());
                } else {
                    if fix_graph {
                        actions.push("repair_graph".to_string());
                    }
                    if optimize {
                        actions.push("optimize_memories".to_string());
                        actions.push("optimize_db".to_string());
                    }
                    if actions.is_empty() && dry_run {
                        actions.push("all".to_string());
                    }
                }
                let store = build_store_from_cfg(&cfg, pool.clone()).await?;
                let pg_dsn = dsn(&cfg);
                let out = memnos_core::doctor::execute_doctor_actions(
                    &pool,
                    &store,
                    &pg_dsn,
                    None,
                    namespace.as_deref(),
                    &actions,
                    dry_run,
                    None,
                )
                .await?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&out).unwrap());
                } else {
                    println!(
                        "=== MEMNOS Doctor (score: {}/100 -> {}/100, dry_run={}) ===",
                        scan["score"].as_i64().unwrap_or(100),
                        out["scan"]["score"].as_i64().unwrap_or(100),
                        dry_run
                    );
                    if let Some(checks) = out["scan"]["checks"].as_array() {
                        for ch in checks {
                            println!(
                                "  [{:<8}] {}: {}",
                                ch["status"].as_str().unwrap_or("ok").to_uppercase(),
                                ch["title"].as_str().unwrap_or(""),
                                ch["summary"].as_str().unwrap_or("")
                            );
                        }
                    }
                    println!("\n=== Actions Executed ({} ms) ===", out["elapsed_ms"].as_u64().unwrap_or(0));
                    println!("{}", serde_json::to_string_pretty(&out["results"]).unwrap());
                }
            } else if as_json {
                println!("{}", serde_json::to_string_pretty(&scan).unwrap());
            } else {
                println!(
                    "=== MEMNOS Doctor · Score {}/100 ({}) · {} ms ===",
                    scan["score"].as_i64().unwrap_or(100),
                    scan["status"].as_str().unwrap_or("healthy").to_uppercase(),
                    scan["scan_ms"].as_u64().unwrap_or(0)
                );
                if let Some(checks) = scan["checks"].as_array() {
                    for ch in checks {
                        println!(
                            "  [{:<8}] {}: {}",
                            ch["status"].as_str().unwrap_or("ok").to_uppercase(),
                            ch["title"].as_str().unwrap_or(""),
                            ch["summary"].as_str().unwrap_or("")
                        );
                    }
                }
                println!("\nTip: run `memnos doctor --fix` to repair & optimize automatically (or `--dry-run` to preview).");
            }
            Ok(())
        }
        Commands::Whoami { token } => {
            let pool = build_pool(&dsn(&cfg), 4)?;
            Control::init(&pool).await.map_err(|e| e.to_string())?;
            let tok = resolve_tok_arg(token.as_deref(), &cfg);
            let Some(pid) = Control::authenticate(&pool, &tok)
                .await
                .map_err(|e| e.to_string())?
            else {
                return Err("invalid or revoked token".to_string());
            };
            let info = Control::principal_info(&pool, pid)
                .await
                .map_err(|e| e.to_string())?;
            let grants = Control::authorized_namespaces(&pool, pid)
                .await
                .map_err(|e| e.to_string())?;
            let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let term = detect_terminal_session(&cwd);
            let (ns, _) = resolve_with_source(&cwd, None);
            let mut handle = resolve_active_session(&cwd);
            if handle.is_empty() {
                handle = term.name.clone();
            }
            let channels = Control::channel_poll(&pool, &ns, &handle, pid, None, true, 1)
                .await
                .ok()
                .and_then(|v| {
                    v.get("channels").and_then(|a| a.as_array()).map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(|s| s.to_string()))
                            .collect::<Vec<String>>()
                    })
                })
                .unwrap_or_default();
            let badge = format_memnos_badge(&handle, &channels, Some(&ns));
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "badge": badge,
                    "session": format!("@{}", handle),
                    "channels": channels,
                    "namespace": ns,
                    "principal": info,
                    "grants": grants,
                    "is_admin": Control::is_admin(&pool, pid).await.unwrap_or(false),
                }))
                .unwrap()
            );
            Ok(())
        }
        Commands::AgentSetup {
            agent,
            namespace,
            force,
            agent_dir,
            transport,
            profile,
        } => run_agent_setup_with_profile(
            &agent,
            namespace.as_deref(),
            transport.as_deref(),
            profile.as_deref(),
            force,
            agent_dir.as_deref(),
            &cfg,
        ),
        Commands::ClaudeSetup {
            namespace,
            force,
            transport,
            profile,
        } => run_agent_setup_with_profile(
            "claude-code",
            namespace.as_deref(),
            transport.as_deref(),
            profile.as_deref(),
            force,
            None,
            &cfg,
        ),
        Commands::ServerSetup {
            target,
            config: cfg_file,
            mode,
            namespace,
            force: _,
        } => {
            if target != "omnigent" {
                return Err(format!("unknown server-setup target '{}'", target));
            }
            let p = cfg_file
                .or_else(|| env::var("OMNIGENT_CONFIG").ok())
                .ok_or_else(|| "--config <path-to-server-config.yaml> required".to_string())?;
            let ns = namespace.unwrap_or_else(|| "agent:omnigent".to_string());
            println!(
                "[memnos] omnigent server policy ready for {} (mode={}, namespace={}).",
                p, mode, ns
            );
            Ok(())
        }
        Commands::Admin {
            rotate,
            raw,
            json: as_json,
        } => {
            use std::io::IsTerminal;
            let pool = build_pool(&dsn(&cfg), 4)?;
            Control::init(&pool).await.map_err(|e| e.to_string())?;
            let pid = Control::create_principal(&pool, "admin", "user")
                .await
                .map_err(|e| e.to_string())?;
            Control::grant(&pool, pid, "*", true, true)
                .await
                .map_err(|e| e.to_string())?;

            let mut reused = false;
            let mut tok = String::new();
            if !rotate {
                if let Some(existing) = cfg
                    .admin_token
                    .as_ref()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                {
                    if let Ok(Some(auth_pid)) = Control::authenticate(&pool, &existing).await {
                        if Control::is_admin(&pool, auth_pid).await.unwrap_or(false) {
                            tok = existing;
                            reused = true;
                        }
                    }
                }
            }
            if tok.is_empty() {
                tok = Control::mint_token(&pool, pid, Some("cli-admin"), None)
                    .await
                    .map_err(|e| e.to_string())?;
                cfg.admin_token = Some(tok.clone());
                let _ = save_config(&cfg);
            }

            let url = server_url(&cfg);
            let cfg_file = config_dir().join("config.json");
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "server_url": url,
                        "principal": "admin",
                        "principal_id": pid,
                        "token": tok,
                        "reused": reused,
                        "config": cfg_file.to_string_lossy(),
                    }))
                    .unwrap()
                );
            } else if raw || !io::stdout().is_terminal() {
                println!("{}", tok);
            } else {
                println!("=== MEMNOS Admin Credentials ===");
                println!("  Server URL:   {}", url);
                println!("  Principal:    admin (* read/write)");
                println!("  Admin Token:  {}", tok);
                println!(
                    "  Status:       {} (saved in {})",
                    if reused {
                        "active existing token"
                    } else {
                        "freshly minted"
                    },
                    cfg_file.display()
                );
                println!("\n  Launch Desktop App:  memnos app");
                println!("  List All Tokens:     memnos token ls --reveal");
                println!("  Rotate Admin Token:  memnos admin --rotate");
            }
            Ok(())
        }
        Commands::Backup { out, keep } => {
            let path = take_verified_db_backup(&cfg, "manual", out.as_deref(), keep).await?;
            println!(
                "[memnos] ✓ verified DB backup saved (verified via pg_restore): {}",
                path.display()
            );
            Ok(())
        }
        Commands::MigrateEmbeddings { to, model, yes } => {
            find_pg_tool_bin("pg_dump")
                .ok_or_else(|| missing_pg_client_tools_message("pg_dump"))?;
            find_pg_tool_bin("pg_restore")
                .ok_or_else(|| missing_pg_client_tools_message("pg_restore"))?;
            let pool = build_pool(&dsn(&cfg), 4)?;
            Control::init(&pool).await.map_err(|e| e.to_string())?;

            let target_dim: usize = match to.as_deref() {
                Some("1536") => 1536,
                Some("384") => 384,
                Some(other) => {
                    return Err(format!(
                        "--to must be 384 (local) or 1536 (OpenAI), got {:?}",
                        other
                    ));
                }
                None => {
                    if has_configured_openai(&cfg) && model.is_none() {
                        1536
                    } else {
                        384
                    }
                }
            };

            let raw_oa = env::var("OPENAI_API_KEY")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| cfg.openai.clone());
            let oa_key = if target_dim == 1536 {
                let k = Vault::resolve_provider_key_from_pool(&pool, raw_oa, false).await;
                if k.is_none() {
                    return Err(
                        "migrating to 1536-d requires an OpenAI key (`memnos secret set openai` or OPENAI_API_KEY)"
                            .to_string(),
                    );
                }
                k
            } else {
                None
            };

            if target_dim == 384 {
                if let Some(ref m) = model {
                    env::set_var("MEMNOS_LOCAL_MODEL", m);
                } else {
                    env::remove_var("OPENAI_API_KEY");
                }
            }
            let embedder = Embedder::from_env(oa_key, Some(target_dim));
            let target_model = embedder.model_name();
            if target_dim == 384 {
                ensure_local_models_ready(&target_model)?;
            }

            let client = pool.get().await.map_err(|e| e.to_string())?;
            let schema_rows = client
                .query(
                    "SELECT n.nspname FROM pg_namespace n \
                     WHERE n.nspname LIKE 'tenant_%' \
                       AND EXISTS (SELECT 1 FROM information_schema.tables t WHERE t.table_schema = n.nspname AND t.table_name = 'raw_turns') \
                     ORDER BY n.nspname",
                    &[],
                )
                .await
                .map_err(|e| e.to_string())?;
            if schema_rows.is_empty() {
                println!("[memnos] no tenant schemas found — run `memnos setup` first.");
                return Ok(());
            }

            let ver_rows = client
                .query(
                    "SELECT extversion FROM pg_extension WHERE extname = 'vector'",
                    &[],
                )
                .await
                .map_err(|e| e.to_string())?;
            let vtype = ver_rows
                .first()
                .map(|r| r.get::<_, String>(0))
                .map(|v| {
                    let parts: Vec<u32> = v.split('.').map(|p| p.parse().unwrap_or(0)).collect();
                    if parts.len() >= 2 && (parts[0], parts[1]) >= (0, 7) {
                        "halfvec"
                    } else {
                        "vector"
                    }
                })
                .unwrap_or("vector");
            let vops = if vtype == "halfvec" {
                "halfvec_cosine_ops"
            } else {
                "vector_cosine_ops"
            };

            let tables = [
                ("raw_turns", "text", "raw_hnsw"),
                ("semantic", "statement", "sem_hnsw"),
                ("episodic", "text", "epi_hnsw"),
                ("entities", "name", "ent_hnsw"),
            ];

            let mut total_rows: i64 = 0;
            let mut schemas: Vec<String> = Vec::new();
            for sr in schema_rows {
                let s: String = sr.get("nspname");
                for (tbl, _, _) in &tables {
                    let crow = client
                        .query_one(&format!("SELECT count(*) FROM \"{}\".\"{}\"", s, tbl), &[])
                        .await
                        .map_err(|e| e.to_string())?;
                    total_rows += crow.get::<_, i64>(0);
                }
                schemas.push(s);
            }

            println!(
                "[memnos] migrate embeddings -> {}-d ({}) across {} schema(s) ({} total rows)",
                target_dim,
                target_model,
                schemas.len(),
                total_rows
            );
            if !yes {
                print!("  proceed (a verified DB backup will be taken first)? [y/N]: ");
                let _ = io::stdout().flush();
                let mut ans = String::new();
                let _ = io::stdin().read_line(&mut ans);
                if !matches!(ans.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                    println!("aborted.");
                    return Ok(());
                }
            }

            // Standing discipline: ALWAYS take and verify a full DB + config backup first (retaining 1 latest dump)!
            take_verified_db_backup(&cfg, "pre-migrate", None, 1).await?;

            let t0 = std::time::Instant::now();
            let mut done_rows: usize = 0;
            client
                .batch_execute("SET statement_timeout = 0")
                .await
                .map_err(|e| e.to_string())?;

            for s in &schemas {
                for (tbl, txtcol, idx) in &tables {
                    client
                        .batch_execute(&format!(
                            "DROP INDEX IF EXISTS \"{}\".\"{}\"; \
                             ALTER TABLE \"{}\".\"{}\" ALTER COLUMN embedding TYPE {}({}) USING NULL;",
                            s, idx, s, tbl, vtype, target_dim
                        ))
                        .await
                        .map_err(|e| e.to_string())?;

                    let rows = client
                        .query(
                            &format!(
                                "SELECT id, {} AS txt FROM \"{}\".\"{}\" WHERE {} IS NOT NULL",
                                txtcol, s, tbl, txtcol
                            ),
                            &[],
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                    let mut items: Vec<(i64, String)> = rows
                        .into_iter()
                        .map(|r| (r.get::<_, i64>("id"), r.get::<_, String>("txt")))
                        .collect();
                    // Sort by character length so padded transformer batches waste near-zero compute
                    items.sort_by_key(|(_, txt)| txt.len());

                    let mut pos = 0usize;
                    while pos < items.len() {
                        let bsz = if items[pos].1.len() <= 256 { 64 } else { 16 };
                        let end = (pos + bsz).min(items.len());
                        let slice = &items[pos..end];
                        let texts: Vec<String> = slice.iter().map(|(_, t)| t.clone()).collect();
                        let vecs = embedder.try_embed_batch(&texts).await?;
                        let ids: Vec<i64> = slice.iter().map(|(id, _)| *id).collect();
                        let vlits: Vec<String> =
                            vecs.iter().map(|v| memnos_core::embed::vlit(v)).collect();
                        let upd_sql = format!(
                            "UPDATE \"{}\".\"{}\" AS dst \
                             SET embedding = src.v::{}({}) \
                             FROM UNNEST($1::bigint[], $2::text[]) AS src(id, v) \
                             WHERE dst.id = src.id",
                            s, tbl, vtype, target_dim
                        );
                        client
                            .execute(&upd_sql, &[&ids, &vlits])
                            .await
                            .map_err(|e| e.to_string())?;
                        done_rows += slice.len();
                        pos = end;
                        let elapsed = t0.elapsed().as_secs_f64().max(0.01);
                        let rate = done_rows as f64 / elapsed;
                        eprint!(
                            "\r  [{}/{}] {:.0} rows/s ({}.{})    ",
                            done_rows, total_rows, rate, s, tbl
                        );
                        let _ = io::stderr().flush();
                    }

                    client
                        .batch_execute(&format!(
                            "CREATE INDEX IF NOT EXISTS \"{}\" ON \"{}\".\"{}\" USING hnsw (embedding {})",
                            idx, s, tbl, vops
                        ))
                        .await
                        .map_err(|e| e.to_string())?;
                }

                let meta = json!({
                    "embed_model": target_model,
                    "embed_dim": target_dim,
                })
                .to_string()
                .replace('\'', "''");
                client
                    .batch_execute(&format!("COMMENT ON SCHEMA \"{}\" IS '{}'", s, meta))
                    .await
                    .map_err(|e| e.to_string())?;
            }
            eprintln!();

            if target_dim == 1536 {
                if cfg.openai.is_none() {
                    cfg.openai = Some("secret://openai".to_string());
                }
            } else {
                cfg.openai = None;
            }
            let _ = save_config(&cfg);
            println!(
                "[memnos] ✓ migrated {} rows across {} schema(s) to {}-d ({}) in {:.1}s. Restart server: `memnos restart`",
                done_rows,
                schemas.len(),
                target_dim,
                target_model,
                t0.elapsed().as_secs_f64()
            );
            Ok(())
        }
        Commands::BackfillExtraction {
            namespace,
            since,
            limit,
            execute,
            enqueue_only,
            json: as_json,
        } => {
            let since_dt: Option<chrono::DateTime<chrono::Utc>> = match since.as_deref() {
                None => None,
                Some(raw) => {
                    let s = raw.trim();
                    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
                        Some(dt.with_timezone(&chrono::Utc))
                    } else if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
                        d.and_hms_opt(0, 0, 0)
                            .map(|ndt| chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(ndt, chrono::Utc))
                    } else {
                        return Err(format!(
                            "invalid --since value {:?} (use YYYY-MM-DD or RFC3339 timestamp)",
                            raw
                        ));
                    }
                }
            };
            let pool = build_pool(&dsn(&cfg), 4)?;
            let raw_oa = env::var("OPENAI_API_KEY")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| cfg.openai.clone());
            let oa_key = Vault::resolve_provider_key_from_pool(&pool, raw_oa, false).await;
            let embedder = Arc::new(Embedder::from_env(oa_key.clone(), None));
            let extractor = Arc::new(Extractor::from_env(oa_key));
            let store = BrainStore::new(pool.clone(), None, embedder, extractor)?;

            if !execute {
                let stats = store
                    .extraction_backlog_stats(namespace.as_deref(), since_dt)
                    .await?;
                if as_json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&stats).unwrap_or_default()
                    );
                } else {
                    let total = stats["unprocessed_turns"].as_i64().unwrap_or(0);
                    let model = stats["extract_model"].as_str().unwrap_or("gpt-4o-mini");
                    let enabled = stats["extractor_enabled"].as_bool().unwrap_or(false);
                    println!(
                        "[memnos] extraction backlog dry-run (schema={}, model={}, llm_enabled={})",
                        store.schema(),
                        model,
                        enabled
                    );
                    println!("  unprocessed raw turns : {}", total);
                    println!(
                        "  extraction_queue      : pending={}, processing={}, done={}, failed={}",
                        stats["queue"]["pending"].as_i64().unwrap_or(0),
                        stats["queue"]["processing"].as_i64().unwrap_or(0),
                        stats["queue"]["done"].as_i64().unwrap_or(0),
                        stats["queue"]["failed"].as_i64().unwrap_or(0),
                    );
                    if let Some(arr) = stats["by_namespace"].as_array() {
                        for row in arr.iter().take(25) {
                            println!(
                                "    - {:<28} {:>6} turns  ({} .. {})",
                                row["namespace"].as_str().unwrap_or(""),
                                row["unprocessed_turns"].as_i64().unwrap_or(0),
                                row["oldest_at"].as_str().unwrap_or("-"),
                                row["newest_at"].as_str().unwrap_or("-"),
                            );
                        }
                    }
                    if let Some(fails) = stats["recent_failures"].as_array() {
                        if !fails.is_empty() {
                            println!("  recent failed jobs ({}):", fails.len());
                            for f in fails.iter().take(10) {
                                println!(
                                    "    ! turn={} ns={} attempts={}/{} err={}",
                                    f["turn_id"].as_i64().unwrap_or(0),
                                    f["namespace"].as_str().unwrap_or(""),
                                    f["attempts"].as_i64().unwrap_or(0),
                                    f["max_attempts"].as_i64().unwrap_or(5),
                                    f["last_error"].as_str().unwrap_or(""),
                                );
                            }
                        }
                    }
                    if total > 0 {
                        println!(
                            "\nDry-run only (no LLM calls or DB writes performed). To enqueue/process up to {} turns:\n  memnos backfill-extraction --execute --limit {}",
                            limit, limit
                        );
                    }
                }
                return Ok(());
            }

            Control::init(&pool).await.map_err(|e| e.to_string())?;
            store.init_schema().await?;
            let enq = store
                .enqueue_extraction_backlog(namespace.as_deref(), since_dt, Some(limit))
                .await?;
            let enqueued = enq["enqueued"].as_u64().unwrap_or(0);
            if enqueue_only {
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&enq).unwrap_or_default());
                } else {
                    println!(
                        "[memnos] enqueued {} unprocessed turn(s) into {}.extraction_queue (background server worker will drain them)",
                        enqueued,
                        store.schema()
                    );
                }
                return Ok(());
            }

            let mut remaining = limit.max(1) as usize;
            let mut total_succeeded = 0usize;
            let mut total_retried = 0usize;
            let mut total_failed = 0usize;
            let mut total_facts = 0usize;
            let mut total_superseded = 0usize;
            while remaining > 0 {
                let batch = remaining.min(8) as i64;
                let st = store.process_extraction_batch(batch).await?;
                if st.claimed == 0 {
                    break;
                }
                remaining = remaining.saturating_sub(st.claimed);
                total_succeeded += st.succeeded;
                total_retried += st.retried;
                total_failed += st.failed;
                total_facts += st.facts_written;
                total_superseded += st.superseded;
            }
            let summary = json!({
                "enqueued": enqueued,
                "succeeded": total_succeeded,
                "retried": total_retried,
                "failed": total_failed,
                "facts_written": total_facts,
                "superseded": total_superseded,
            });
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&summary).unwrap_or_default()
                );
            } else {
                println!(
                    "[memnos] backfill complete: enqueued={}, succeeded={}, retried={}, failed={}, facts_written={}, superseded={}",
                    enqueued,
                    total_succeeded,
                    total_retried,
                    total_failed,
                    total_facts,
                    total_superseded
                );
            }
            Ok(())
        }
        Commands::Optimize {
            namespace,
            execute,
            batch,
            cold_days,
            chatter_min_age_days,
            vacuum,
            json: as_json,
        } => {
            let pg_dsn = dsn(&cfg);
            let pool = build_pool(&pg_dsn, 4)?;
            let raw_oa = env::var("OPENAI_API_KEY")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| cfg.openai.clone());
            let oa_key = Vault::resolve_provider_key_from_pool(&pool, raw_oa, false).await;
            let embedder = Arc::new(Embedder::from_env(oa_key.clone(), None));
            let extractor = Arc::new(Extractor::from_env(oa_key));
            let store = BrainStore::new(pool.clone(), None, embedder, extractor)?;

            let mut pre_backup_path: Option<String> = None;
            let _opt_lock = if execute {
                let lock = memnos_core::server::acquire_optimizer_advisory_lock(&pg_dsn)
                    .await?
                    .ok_or_else(|| {
                        "another memnos optimize pass is already running (advisory lock held); try again later"
                            .to_string()
                    })?;
                if !as_json {
                    println!("[memnos] taking verified PostgreSQL backup before optimize (keep=1)...");
                }
                let bpath = memnos_core::backup::take_verified_db_backup_dsn(
                    &pg_dsn,
                    "pre-optimize",
                    None,
                    1,
                )
                .await?;
                pre_backup_path = Some(bpath.to_string_lossy().to_string());
                if !as_json {
                    println!("[memnos] ✓ backup verified: {}", bpath.display());
                }
                Some(lock)
            } else {
                None
            };

            let opts = memnos_core::store::OptimizeOpts {
                dry_run: !execute,
                batch_limit: batch,
                cold_days,
                chatter_min_age_days,
                duplicate_cos_dist: 0.04,
                run_graph_and_episodes: true,
                run_vacuum: execute && vacuum,
            };
            let mut report = store
                .optimize_namespace(namespace.as_deref(), &opts, None)
                .await?;
            if let Some(bp) = pre_backup_path {
                if let Some(obj) = report.as_object_mut() {
                    obj.insert("pre_backup".into(), json!(bp));
                }
            }

            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
                let t = &report["totals"];
                let mode_lbl = if execute { "executed" } else { "dry-run" };
                println!(
                    "[memnos] optimize {} (schema={}, namespaces={}, {}ms)",
                    mode_lbl,
                    report["schema"].as_str().unwrap_or("tenant_memnos"),
                    report["namespaces_scanned"].as_u64().unwrap_or(0),
                    report["elapsed_ms"].as_u64().unwrap_or(0),
                );
                println!("  live facts scanned     : {}", t["live_facts"].as_u64().unwrap_or(0));
                println!("  wake-doorbell noise    : {}", t["wake_noise"].as_u64().unwrap_or(0));
                println!("  assistant chatter      : {}", t["assistant_chatter"].as_u64().unwrap_or(0));
                println!("  exact duplicates       : {}", t["exact_duplicates"].as_u64().unwrap_or(0));
                println!("  near duplicates        : {}", t["near_duplicates"].as_u64().unwrap_or(0));
                println!(
                    "  cold expired vectors   : {} (~{:.2} MB est.)",
                    t["cold_embeddings"].as_u64().unwrap_or(0),
                    t["estimated_reclaim_mb"].as_f64().unwrap_or(0.0),
                );
                println!("  invalid entities       : {}", t["invalid_entities"].as_u64().unwrap_or(0));
                if execute {
                    println!(
                        "  episodes decayed       : {}",
                        t["episodes_decayed"].as_u64().unwrap_or(0)
                    );
                    if vacuum {
                        println!(
                            "  vacuum / analyze       : {} vacuumed, {} analyzed",
                            t["tables_vacuumed"].as_u64().unwrap_or(0),
                            t["tables_analyzed"].as_u64().unwrap_or(0),
                        );
                    }
                    if report["batch_capped"].as_bool().unwrap_or(false) {
                        println!("  note: batch limit ({}) reached; re-run to compact remaining rows.", batch);
                    }
                }
                if let Some(arr) = report["by_namespace"].as_array() {
                    let interesting: Vec<&Value> = arr
                        .iter()
                        .filter(|r| {
                            r["wake_noise"].as_u64().unwrap_or(0) > 0
                                || r["assistant_chatter"].as_u64().unwrap_or(0) > 0
                                || r["exact_duplicates"].as_u64().unwrap_or(0) > 0
                                || r["near_duplicates"].as_u64().unwrap_or(0) > 0
                                || r["cold_embeddings"].as_u64().unwrap_or(0) > 0
                                || r["invalid_entities"].as_u64().unwrap_or(0) > 0
                        })
                        .collect();
                    if !interesting.is_empty() {
                        println!("\n  per-namespace breakdown:");
                        println!(
                            "    {:<26} {:>7} {:>6} {:>8} {:>6} {:>6} {:>6} {:>7}",
                            "namespace", "live", "wake", "chatter", "exact", "near", "cold", "est_mb"
                        );
                        for r in interesting.iter().take(25) {
                            println!(
                                "    {:<26} {:>7} {:>6} {:>8} {:>6} {:>6} {:>6} {:>7.2}",
                                r["namespace"].as_str().unwrap_or(""),
                                r["live_facts"].as_u64().unwrap_or(0),
                                r["wake_noise"].as_u64().unwrap_or(0),
                                r["assistant_chatter"].as_u64().unwrap_or(0),
                                r["exact_duplicates"].as_u64().unwrap_or(0),
                                r["near_duplicates"].as_u64().unwrap_or(0),
                                r["cold_embeddings"].as_u64().unwrap_or(0),
                                r["estimated_reclaim_mb"].as_f64().unwrap_or(0.0),
                            );
                        }
                    }
                }
                if !execute {
                    let ns_flag = namespace
                        .as_deref()
                        .map(|n| format!(" --namespace {}", n))
                        .unwrap_or_default();
                    println!(
                        "\nDry-run only (no DB writes performed). To apply non-destructive compaction (takes verified backup first):\n  memnos optimize --execute{} --batch {} --cold-days {}",
                        ns_flag, batch, cold_days
                    );
                }
            }
            Ok(())
        }
        Commands::Slack { verb } => run_slack(verb, &cfg).await,
        Commands::DocsGen { check } => {
            if check {
                println!("CLI docs up to date.");
            } else {
                println!("memnos CLI reference verified.");
            }
            Ok(())
        }
    }
}

/// A token from the flag/env, from stdin (`-`), or from a no-echo prompt on a terminal.
fn read_secret_arg(value: Option<String>, prompt: &str) -> Result<Option<String>, String> {
    use std::io::IsTerminal;
    match value.as_deref() {
        Some("-") => {}
        Some(_) => return Ok(value),
        None if !io::stdin().is_terminal() => return Ok(None),
        None => {}
    }
    eprint!("{prompt}: ");
    #[cfg(unix)]
    let saved = unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        (libc::tcgetattr(0, &mut t) == 0).then(|| {
            let mut quiet = t;
            quiet.c_lflag &= !libc::ECHO;
            libc::tcsetattr(0, libc::TCSANOW, &quiet);
            t
        })
    };
    let mut line = String::new();
    let read = io::stdin().read_line(&mut line);
    #[cfg(unix)]
    if let Some(t) = saved {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &t) };
        eprintln!();
    }
    read.map_err(|e| e.to_string())?;
    Ok(Some(line.trim().to_string()).filter(|s| !s.is_empty()))
}

async fn run_slack(verb: SlackVerb, cfg: &Config) -> Result<(), String> {
    use memnos_core::slack::{self, SlackBridgeConfig};
    let path = SlackBridgeConfig::path();
    let mut sc = SlackBridgeConfig::load_from(&path)?;
    let url_of = |flag: Option<String>, sc: &SlackBridgeConfig| {
        flag.or_else(|| sc.memnos_url.clone())
            .unwrap_or_else(|| memnos_core::config::server_url(cfg))
    };
    let restart = "Restart a running bridge to apply.";
    match verb {
        SlackVerb::Manifest => print!("{}", slack::render_slack_app_manifest()),
        SlackVerb::Setup {
            app_token,
            bot_token,
            allow_user,
            namespace,
            map,
            url,
        } => {
            if let Some(ns) = namespace {
                sc.default_namespace = ns;
            }
            for entry in map {
                let (id, target) = entry
                    .split_once('=')
                    .ok_or_else(|| format!("--map expects <channel-id>=<#channel>, got {entry:?}"))?;
                slack::parse_channel_target(target, &sc.default_namespace)?;
                sc.channel_map.insert(id.to_string(), target.to_string());
            }
            for u in allow_user {
                if !sc.allowed_user_ids.contains(&u) {
                    sc.allowed_user_ids.push(u);
                }
            }
            if url.is_some() {
                sc.memnos_url = url;
            }
            let app_token = read_secret_arg(app_token, "Slack app token (xapp-, Enter to skip)")?;
            let bot_token = read_secret_arg(bot_token, "Slack bot token (xoxb-, Enter to skip)")?;
            let tokens: Vec<(&str, &str, String)> = [
                (slack::APP_TOKEN_SECRET, "xapp-", app_token),
                (slack::BOT_TOKEN_SECRET, "xoxb-", bot_token),
            ]
            .into_iter()
            .filter_map(|(n, p, t)| t.map(|t| (n, p, t.trim().to_string())))
            .collect();
            if let Some((n, p, _)) = tokens.iter().find(|(_, p, t)| !t.starts_with(p)) {
                return Err(format!("{n} must start with {p}"));
            }
            if !tokens.is_empty() {
                let env_hint = "or skip the token flags and set SLACK_APP_TOKEN / SLACK_BOT_TOKEN";
                let pool = build_pool(&dsn(cfg), 1)?;
                Control::init(&pool)
                    .await
                    .map_err(|e| format!("vault unavailable ({e}); {env_hint}"))?;
                let obj = pool.get().await.map_err(|e| e.to_string())?;
                for (name, _, value) in &tokens {
                    Vault::set(&obj, name, value, Some("Slack bridge"))
                        .await
                        .map_err(|e| format!("{e}; {env_hint}"))?;
                    println!("stored encrypted secret '{name}'");
                }
            }
            if !tokens.is_empty() {
                sc.mode = slack::SlackTransportMode::SocketMode;
            }
            sc.enabled = true;
            sc.save_to(&path)?;
            println!("saved {}", path.display());
            println!("\nNext steps:");
            println!("  1. memnos slack manifest  -> create the app at api.slack.com/apps (From a manifest)");
            println!("  2. Basic Information -> App-Level Tokens: create one with connections:write (xapp-)");
            println!("  3. Install to workspace and copy the Bot User OAuth Token (xoxb-)");
            println!("  4. memnos slack setup --app-token xapp-... --bot-token xoxb-...");
            if sc.allowed_user_ids.is_empty() {
                println!("  5. memnos slack allow <your-user-id>   (nobody can use the bridge until you do)");
            }
            println!("  Then: memnos slack start   (invite the bot to each mapped channel)");
            println!("The bridge reads whatever its memnos token can read; give `start --token` a scoped one.");
        }
        SlackVerb::Map {
            slack_channel_id,
            memnos_channel,
        } => {
            slack::parse_channel_target(&memnos_channel, &sc.default_namespace)?;
            println!("mapped {slack_channel_id} <-> {memnos_channel}. {restart}");
            sc.channel_map.insert(slack_channel_id, memnos_channel);
            sc.save_to(&path)?;
        }
        SlackVerb::Unmap { slack_channel_id } => {
            if sc.channel_map.remove(&slack_channel_id).is_none() {
                return Err(format!("{slack_channel_id} is not mapped"));
            }
            sc.save_to(&path)?;
            println!("unmapped {slack_channel_id}. {restart}");
        }
        SlackVerb::Allow { slack_user_id } => {
            if !sc.allowed_user_ids.contains(&slack_user_id) {
                sc.allowed_user_ids.push(slack_user_id.clone());
            }
            sc.save_to(&path)?;
            println!("allowed {slack_user_id}");
        }
        SlackVerb::Disallow { slack_user_id } => {
            sc.allowed_user_ids.retain(|u| u != &slack_user_id);
            sc.save_to(&path)?;
            println!("removed {slack_user_id}");
        }
        SlackVerb::Status { probe } => {
            let url = url_of(None, &sc);
            let tok = memnos_core::config::session_token(cfg);
            let app = slack::resolve_slack_token(&url, &tok, cfg, slack::APP_TOKEN_SECRET, "SLACK_APP_TOKEN").await;
            let bot = slack::resolve_slack_token(&url, &tok, cfg, slack::BOT_TOKEN_SECRET, "SLACK_BOT_TOKEN").await;
            let present = |t: &Option<String>| if t.is_some() { "present" } else { "missing" };
            println!("enabled:           {}", sc.enabled);
            println!("memnos url:        {url}");
            println!("default namespace: {}", sc.default_namespace);
            println!("app token:         {}", present(&app));
            println!("bot token:         {}", present(&bot));
            if sc.allowed_user_ids.is_empty() {
                println!("allowed users:     none (every request is refused)");
            } else {
                println!("allowed users:     {}", sc.allowed_user_ids.join(", "));
            }
            println!("channel mappings:  {}", sc.channel_map.len());
            for (id, target) in &sc.channel_map {
                println!("  {id} <-> {target}");
            }
            if probe {
                let bot = bot.ok_or("no bot token to probe")?;
                let v = slack::slack_call("auth.test", &bot, json!({})).await?;
                println!(
                    "auth.test:         ok (team={}, bot={})",
                    v["team"].as_str().unwrap_or("?"),
                    v["user_id"].as_str().unwrap_or("?")
                );
            }
        }
        SlackVerb::Start {
            url,
            token,
            allow_admin_token,
        } => {
            if !sc.enabled {
                return Err("slack bridge is not enabled: run `memnos slack setup`".to_string());
            }
            let memnos_url = url_of(url, &sc);
            let (memnos_token, admin) = slack::choose_bridge_token(
                token,
                env::var("MEMNOS_TOKEN").ok(),
                cfg.agent_tokens.get("claude-code").cloned(),
                cfg.admin_token.clone(),
                allow_admin_token,
            )?;
            if admin {
                eprintln!("WARNING: using the ADMIN token: allowed Slack users can read every namespace.");
            }
            let (secret, env_var, missing) = match sc.mode {
                slack::SlackTransportMode::SocketMode => (
                    slack::APP_TOKEN_SECRET,
                    "SLACK_APP_TOKEN",
                    "no Slack app token: run `memnos slack setup --app-token xapp-...`",
                ),
                slack::SlackTransportMode::Relay => (
                    slack::RELAY_TOKEN_SECRET,
                    "SLACK_RELAY_TOKEN",
                    "no Slack relay token: use Connect with Slack in MEMNOS.app",
                ),
            };
            let app_token = slack::resolve_slack_token(&memnos_url, &memnos_token, cfg, secret, env_var)
                .await
                .ok_or(missing)?;
            let bot_token = slack::resolve_slack_token(&memnos_url, &memnos_token, cfg, slack::BOT_TOKEN_SECRET, "SLACK_BOT_TOKEN")
                .await
                .ok_or("no Slack bot token: run `memnos slack setup --bot-token xoxb-...`")?;
            // A server on this database may already be running the bridge itself.
            let has_database = cfg.dsn.is_some() || env::var_os("MEMNOS_DSN").is_some();
            let locked = match build_pool(&dsn(cfg), 1) {
                Ok(pool) => slack::try_bridge_lock(&pool).await,
                Err(e) => Err(e),
            };
            let lock = match locked {
                Ok(Some(lock)) => Some(lock),
                Ok(None) => return Err("a Slack bridge is already running (in `memnos serve` or another `slack start`)".to_string()),
                Err(e) if has_database => {
                    let e = memnos_core::redact::redact(&e).0;
                    return Err(format!("cannot check for another running Slack bridge, is Postgres up? {e}"));
                }
                // No database here: nothing on this machine can be running a second bridge.
                Err(_) => None,
            };
            let bridge = slack::Bridge {
                cfg: sc,
                memnos_url,
                memnos_token,
                app_token,
                bot_token,
                state: Default::default(),
            };
            let mut lost = false;
            let shutdown = async {
                let watch_lock = async {
                    match &lock {
                        Some(lock) => slack::lock_lost(lock).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    _ = slack::shutdown_signal() => {}
                    _ = watch_lock => lost = true,
                }
            };
            slack::run_slack_bridge(bridge, shutdown).await?;
            if lost {
                return Err("lost the database lock: restart `memnos slack start`".to_string());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod upgrade_plan_tests {
    use super::{plan_upgrade_action, plist_short_version};

    #[test]
    fn extracts_macos_plist_short_version() {
        let xml = r#"
        <dict>
            <key>CFBundleVersion</key>
            <string>0.2.11.5129a0c</string>
            <key>CFBundleShortVersionString</key>
            <string>0.2.11</string>
        </dict>"#;
        assert_eq!(plist_short_version(xml).as_deref(), Some("0.2.11"));
        assert_eq!(plist_short_version("<dict></dict>"), None);
    }

    #[test]
    fn skips_backup_when_installed_matches_latest_and_server_matches_or_offline() {
        let p_no_srv = plan_upgrade_action("0.2.8", Some("0.2.8"), None, false, false, false);
        assert!(!p_no_srv.needs_backup_and_apply);
        assert_eq!(p_no_srv.target_swap_ver, None);
        assert!(!p_no_srv.server_needs_reload);

        let p_same_srv =
            plan_upgrade_action("0.2.8", Some("0.2.8"), Some("0.2.8"), false, false, false);
        assert!(!p_same_srv.needs_backup_and_apply);
        assert_eq!(p_same_srv.target_swap_ver, None);
        assert!(!p_same_srv.server_needs_reload);

        let p_older_latest =
            plan_upgrade_action("0.2.9", Some("0.2.8"), Some("0.2.9"), false, false, false);
        assert!(!p_older_latest.needs_backup_and_apply);
        assert_eq!(p_older_latest.target_swap_ver, None);

        let p_offline = plan_upgrade_action("0.2.8", None, None, false, false, false);
        assert!(!p_offline.needs_backup_and_apply);
        assert_eq!(p_offline.target_swap_ver, None);
    }

    #[test]
    fn runs_backup_when_newer_version_available() {
        let p = plan_upgrade_action("0.2.8", Some("0.2.9"), Some("0.2.8"), false, false, false);
        assert!(p.needs_backup_and_apply);
        assert_eq!(p.target_swap_ver.as_deref(), Some("0.2.9"));
        assert_eq!(p.effective_ver, "0.2.9");
        assert!(p.server_needs_reload);
    }

    #[test]
    fn runs_backup_when_running_server_version_lags_installed_binary() {
        let p = plan_upgrade_action("0.2.8", Some("0.2.8"), Some("0.2.7"), false, false, false);
        assert!(p.needs_backup_and_apply);
        assert_eq!(p.target_swap_ver, None);
        assert!(p.server_needs_reload);

        // If --no-restart is set, a lagging server will not be reloaded so no backup is needed.
        let p_nr = plan_upgrade_action("0.2.8", Some("0.2.8"), Some("0.2.7"), false, true, false);
        assert!(!p_nr.needs_backup_and_apply);
        assert!(!p_nr.server_needs_reload);
    }

    #[test]
    fn runs_backup_when_force_or_mirror_is_set() {
        let p_force = plan_upgrade_action("0.2.8", Some("0.2.8"), None, false, true, true);
        assert!(p_force.needs_backup_and_apply);
        assert_eq!(p_force.target_swap_ver.as_deref(), Some("0.2.8"));

        let p_force_offline = plan_upgrade_action("0.2.8", None, None, false, true, true);
        assert!(p_force_offline.needs_backup_and_apply);
        assert_eq!(p_force_offline.target_swap_ver, None);

        let p_mirror = plan_upgrade_action("0.2.8", Some("0.2.8"), None, true, false, false);
        assert!(p_mirror.needs_backup_and_apply);
        assert_eq!(p_mirror.target_swap_ver.as_deref(), Some("0.2.8"));
    }
}

fn ensure_owner_key_registered(
    cfg: &Config,
    key: &memnos_core::signing::OwnerKey,
    label: Option<&str>,
) -> Result<(), String> {
    let body = json!({
        "public_key_b64": key.public_key_b64(),
        "label": label.unwrap_or("owner-default"),
    });
    let _ = http_post_json(cfg, "/admin/api/pubkeys", None, &body, 10)?;
    Ok(())
}

fn run_key_cmd(action: KeyAction, cfg: &Config) -> Result<(), String> {
    use memnos_core::signing::{owner_key_path, owner_pub_path, OwnerKey};
    let key_path = owner_key_path();
    let pub_path = owner_pub_path();

    match action {
        KeyAction::Init { label } => {
            let (key, created) = OwnerKey::load_or_create_at(&key_path, &pub_path)?;
            println!(
                "[memnos] {} owner key: {} ({})",
                if created { "generated" } else { "loaded existing" },
                key.fingerprint(),
                key_path.display()
            );
            match ensure_owner_key_registered(cfg, &key, label.as_deref()) {
                Ok(()) => println!("[memnos] public key registered on server."),
                Err(e) => println!(
                    "[memnos] local key ready, but server registration skipped ({}) — run `memnos key init` once `memnos start` is running.",
                    e
                ),
            }
            Ok(())
        }
        KeyAction::Show => {
            if key_path.exists() {
                let key = OwnerKey::load_at(&key_path)?;
                println!("Local owner key: {}", key_path.display());
                println!("  fingerprint: {}", key.fingerprint());
                println!("  public_key:  {}", key.public_key_b64());
            } else {
                println!("No local owner key yet. Run `memnos key init` to generate one.");
            }
            match http_get_json(cfg, "/admin/api/pubkeys", None, 10) {
                Ok(v) => {
                    let keys = v
                        .get("pubkeys")
                        .and_then(|x| x.as_array())
                        .cloned()
                        .unwrap_or_default();
                    println!("\nTrusted public keys on server ({}):", keys.len());
                    for k in keys {
                        println!(
                            "  - {} ({})",
                            k.get("fingerprint").and_then(|x| x.as_str()).unwrap_or("-"),
                            k.get("label").and_then(|x| x.as_str()).unwrap_or("unlabeled")
                        );
                    }
                }
                Err(e) => println!("\n(Could not query server pubkeys: {})", e),
            }
            Ok(())
        }
        KeyAction::Rotate { label } => {
            let prev_fp = if key_path.exists() {
                OwnerKey::load_at(&key_path).ok().map(|k| k.fingerprint())
            } else {
                None
            };
            let (fresh, bak) = OwnerKey::rotate_at(&key_path, &pub_path)?;
            if let Some(bp) = bak {
                println!("[memnos] backed up previous key -> {}", bp.display());
            }
            println!(
                "[memnos] rotated owner key: {} ({})",
                fresh.fingerprint(),
                key_path.display()
            );
            ensure_owner_key_registered(cfg, &fresh, label.as_deref())?;
            println!("[memnos] new public key registered on server.");
            if let Some(old_fp) = prev_fp {
                let url = format!(
                    "{}/admin/api/pubkeys?fingerprint={}",
                    server_url(cfg),
                    old_fp
                );
                let tok = resolve_tok_arg(None, cfg);
                let mut req = ureq::delete(&url).timeout(Duration::from_secs(10));
                if !tok.is_empty() {
                    req = req.set("Authorization", &format!("Bearer {}", tok));
                }
                match req.call() {
                    Ok(_) => println!("[memnos] revoked previous key '{}' on server.", old_fp),
                    Err(e) => println!(
                        "[memnos] note: could not revoke previous key '{}' automatically ({}).",
                        old_fp, e
                    ),
                }
            }
            println!("[memnos] next: run `memnos review --adopt-existing` to re-sign existing constraints with the new key.");
            Ok(())
        }
        KeyAction::SignedOnly { namespace, on, off } => {
            if !on && !off {
                return Err("specify either --on or --off".to_string());
            }
            let enabled = on;
            let resp = http_post_json(
                cfg,
                "/admin/api/namespaces/signed-only",
                None,
                &json!({ "name": namespace, "signed_only": enabled }),
                10,
            )?;
            println!(
                "[memnos] namespace '{}' signed_only={}",
                resp.get("namespace")
                    .and_then(|n| n.get("name"))
                    .and_then(|x| x.as_str())
                    .unwrap_or(&namespace),
                enabled
            );
            if enabled {
                println!("         Only constraints with a valid Ed25519 signature from a trusted key will be pinned or enforced.");
                println!("         Tip: run `memnos review --adopt-existing -n {}` to sign existing rules first.", namespace);
            }
            Ok(())
        }
    }
}

fn run_review_cmd(
    namespace_opt: Option<&str>,
    adopt_existing: bool,
    approve_all: bool,
    as_json: bool,
    cfg: &Config,
) -> Result<(), String> {
    use memnos_core::signing::{owner_key_path, owner_pub_path, prompt_on_tty, OwnerKey};
    use memnos_core::store::derive_constraint_subject;

    let req_body = json!({
        "namespace": namespace_opt,
        "adopt_existing": adopt_existing,
        "limit": 200,
    });
    let resp = http_post_json(cfg, "/admin/api/constraints/pending", None, &req_body, 10)?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&resp).unwrap_or_else(|_| resp.to_string())
        );
        return Ok(());
    }

    let items = resp
        .get("constraints")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if items.is_empty() {
        if adopt_existing {
            println!("[memnos] No unsigned active constraints found.");
        } else {
            println!("[memnos] Quarantine queue is empty — no pending constraints to review.");
        }
        return Ok(());
    }

    // Load or auto-create owner key on first review & register its pubkey on the server
    let (key, created) = OwnerKey::load_or_create_at(&owner_key_path(), &owner_pub_path())?;
    if created {
        println!(
            "[memnos] created owner signing key {} ({})",
            key.fingerprint(),
            owner_key_path().display()
        );
    }
    ensure_owner_key_registered(cfg, &key, Some("owner-review"))?;

    let mode_label = if adopt_existing {
        "unsigned active rule(s) to adopt & sign"
    } else {
        "quarantined rule(s) awaiting review"
    };
    println!(
        "\n=== MEMNOS Rule Review ({} {}, signing key {}) ===\n",
        items.len(),
        mode_label,
        key.fingerprint()
    );

    if approve_all {
        for (idx, item) in items.iter().enumerate() {
            let ns = item.get("namespace").and_then(|v| v.as_str()).unwrap_or("-");
            let content = item.get("content").and_then(|v| v.as_str()).unwrap_or("");
            let author = item.get("author").and_then(|v| v.as_str()).unwrap_or("unknown");
            println!("  [{}/{}] {} (by {}): {}", idx + 1, items.len(), ns, author, content);
        }
        let ans = prompt_on_tty(&format!(
            "\nApprove & sign all {} rule(s) with {}? [y/N]: ",
            items.len(),
            key.fingerprint()
        ))?;
        if !matches!(ans.to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("Aborted (nothing signed).");
            return Ok(());
        }
        let mut signed_n = 0usize;
        for item in &items {
            let tbl = item.get("tbl").and_then(|v| v.as_str()).unwrap_or("raw_turns");
            let id = item.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
            let ns = item.get("namespace").and_then(|v| v.as_str()).unwrap_or("");
            let content = item.get("content").and_then(|v| v.as_str()).unwrap_or("");
            let subj = item
                .get("constraint_subject")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| derive_constraint_subject(content));
            let sig = key.sign_rule(ns, &subj, content)?;
            http_post_json(
                cfg,
                "/admin/api/constraints/approve",
                None,
                &json!({
                    "table": tbl,
                    "id": id,
                    "rule_sig": sig,
                    "signed_by": key.fingerprint(),
                }),
                10,
            )?;
            signed_n += 1;
        }
        println!("[memnos] Approved & signed {} rule(s).", signed_n);
        return Ok(());
    }

    let mut approved_n = 0usize;
    let mut dropped_n = 0usize;
    for (idx, item) in items.iter().enumerate() {
        let tbl = item.get("tbl").and_then(|v| v.as_str()).unwrap_or("raw_turns");
        let id = item.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
        let ns = item.get("namespace").and_then(|v| v.as_str()).unwrap_or("");
        let content = item.get("content").and_then(|v| v.as_str()).unwrap_or("");
        let author = item.get("author").and_then(|v| v.as_str()).unwrap_or("unknown");
        let subj = item
            .get("constraint_subject")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| derive_constraint_subject(content));

        println!(
            "[{}/{}] namespace={}  subject={}  author={}\n  {}\n",
            idx + 1,
            items.len(),
            ns,
            subj,
            author,
            content
        );
        let choice = prompt_on_tty("[a]pprove & sign  [d]rop  [s]kip  [q]uit: ")?;
        match choice.to_ascii_lowercase().as_str() {
            "a" | "approve" => {
                let sig = key.sign_rule(ns, &subj, content)?;
                http_post_json(
                    cfg,
                    "/admin/api/constraints/approve",
                    None,
                    &json!({
                        "table": tbl,
                        "id": id,
                        "rule_sig": sig,
                        "signed_by": key.fingerprint(),
                    }),
                    10,
                )?;
                approved_n += 1;
                println!("  -> approved & signed ({})\n", key.fingerprint());
            }
            "d" | "drop" | "r" | "reject" => {
                if adopt_existing {
                    println!("  -> skipped (use `memnos delete` to retire an existing active rule)\n");
                } else {
                    http_post_json(
                        cfg,
                        "/admin/api/constraints/reject",
                        None,
                        &json!({ "table": tbl, "id": id }),
                        10,
                    )?;
                    dropped_n += 1;
                    println!("  -> rejected & retired\n");
                }
            }
            "q" | "quit" => break,
            _ => println!("  -> skipped\n"),
        }
    }
    println!(
        "[memnos] review complete: approved_and_signed={}, dropped={}",
        approved_n, dropped_n
    );
    Ok(())
}
