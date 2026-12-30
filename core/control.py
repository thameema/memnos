"""Production control plane: identity, token auth, namespace ACL, audit, usage ledger.

Server-side identity (never client-trusted): a Bearer token resolves to a principal,
whose namespace GRANTS clamp every read/write. Tokens are stored as SHA-256 hashes
(high-entropy random tokens — no bcrypt needed). Every operation is audited; every
LLM op is metered. All in the same Postgres (one ACID engine = the governance moat).
"""
from __future__ import annotations

import hashlib
import json
import logging
import os
import re
import secrets

logger = logging.getLogger(__name__)

# suggest-on-mismatch (issue #20, Part B) thresholds — TUNABLE, env-overridable. Kept
# conservative so the advisory never fires on noise, but a genuine strong match surfaces.
#   MIN_ENTITIES: a write must carry at least this many proper-noun TOKENS to be eligible
#     (avoids nudging on tiny/keyword-free writes).
#   DOMINANCE: the OTHER namespace must cover at least this share of those tokens.
SUGGEST_MIN_ENTITIES = int(os.environ.get("MEMNOS_SUGGEST_MIN_ENTITIES", "2"))
SUGGEST_DOMINANCE = float(os.environ.get("MEMNOS_SUGGEST_DOMINANCE", "0.6"))

# namespace registry backfill (issue #41 fix A follow-up): rows scanned per keyset chunk
# per source table. Bounds each individual query's cost regardless of table size, so a
# huge pre-existing table means more batches, not one query holding the connection (and
# its statement_timeout exemption) for the duration of a full scan.
NAMESPACE_BACKFILL_BATCH = int(os.environ.get("MEMNOS_NAMESPACE_BACKFILL_BATCH", "50000"))

CONTROL_DDL = """
CREATE SCHEMA IF NOT EXISTS memnos_control;
CREATE TABLE IF NOT EXISTS memnos_control.principals(
    id bigserial PRIMARY KEY, name text UNIQUE NOT NULL, kind text NOT NULL DEFAULT 'user',
    created_at timestamptz NOT NULL DEFAULT now());
CREATE TABLE IF NOT EXISTS memnos_control.api_tokens(
    id bigserial PRIMARY KEY, principal_id bigint NOT NULL REFERENCES memnos_control.principals(id),
    token_hash text UNIQUE NOT NULL, label text, created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz, revoked boolean NOT NULL DEFAULT false);
ALTER TABLE memnos_control.api_tokens ADD COLUMN IF NOT EXISTS hint text;  -- 'mnk_XXXX…YYYY' (non-secret) so tokens are identifiable
CREATE INDEX IF NOT EXISTS tok_hash ON memnos_control.api_tokens(token_hash);
CREATE TABLE IF NOT EXISTS memnos_control.grants(
    principal_id bigint NOT NULL REFERENCES memnos_control.principals(id),
    namespace text NOT NULL, can_read boolean NOT NULL DEFAULT true, can_write boolean NOT NULL DEFAULT true,
    UNIQUE(principal_id, namespace));
-- ROLE-BASED GRANTS (issue #81, epic #70 item 4): roles/groups as grantable subjects,
-- layered OVER the `grants` table above -- never modifies it. A principal's EFFECTIVE
-- access is the union of its own direct grants (`grants`) and the grants of every role
-- it's a member of (`role_grants` via `role_members`) -- see effective_namespaces()
-- below, the single resolver authorize()/readable_namespaces()/writable_namespaces()/
-- is_admin() all call so role support composes everywhere instead of being
-- re-implemented per call site. Two NEW tables rather than a nullable role_id column on
-- `grants` (which would require relaxing grants.principal_id's NOT NULL -- exactly the
-- schema-breaking change issue #81 rules out): `grants` and every existing grant row is
-- completely untouched.
CREATE TABLE IF NOT EXISTS memnos_control.roles(
    id bigserial PRIMARY KEY, name text UNIQUE NOT NULL, description text,
    created_by bigint REFERENCES memnos_control.principals(id),
    created_at timestamptz NOT NULL DEFAULT now());
-- role membership: which principals hold which role. Same join-table shape as `bindings`.
CREATE TABLE IF NOT EXISTS memnos_control.role_members(
    role_id bigint NOT NULL REFERENCES memnos_control.roles(id),
    principal_id bigint NOT NULL REFERENCES memnos_control.principals(id),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE(role_id, principal_id));
CREATE INDEX IF NOT EXISTS role_members_principal ON memnos_control.role_members(principal_id);
-- role grants: same shape as `grants` (can_read/can_write, exact/prefix-'*'/'*' wildcard
-- matching reused VERBATIM by authorize() via effective_namespaces()) -- just keyed by
-- role_id instead of principal_id, so "architects can write to standards" is one row
-- instead of one row per architect.
CREATE TABLE IF NOT EXISTS memnos_control.role_grants(
    role_id bigint NOT NULL REFERENCES memnos_control.roles(id),
    namespace text NOT NULL, can_read boolean NOT NULL DEFAULT true, can_write boolean NOT NULL DEFAULT true,
    UNIQUE(role_id, namespace));
CREATE TABLE IF NOT EXISTS memnos_control.audit_log(
    id bigserial PRIMARY KEY, ts timestamptz NOT NULL DEFAULT now(), principal_id bigint,
    action text NOT NULL, namespace text, ok boolean NOT NULL, detail jsonb);
ALTER TABLE memnos_control.audit_log ADD COLUMN IF NOT EXISTS latency_ms int;
ALTER TABLE memnos_control.audit_log ADD COLUMN IF NOT EXISTS result_count int;
ALTER TABLE memnos_control.audit_log ADD COLUMN IF NOT EXISTS status int;
CREATE INDEX IF NOT EXISTS audit_ts ON memnos_control.audit_log(ts);
CREATE TABLE IF NOT EXISTS memnos_control.usage_ledger(
    id bigserial PRIMARY KEY, ts timestamptz NOT NULL DEFAULT now(), principal_id bigint,
    namespace text, op text, model text, tokens_in int DEFAULT 0, tokens_out int DEFAULT 0,
    cost_usd numeric(12,6) DEFAULT 0);
CREATE INDEX IF NOT EXISTS usage_ts ON memnos_control.usage_ledger(ts);
-- quality canary: track recall accuracy over time (does it stay good as data grows?)
CREATE TABLE IF NOT EXISTS memnos_control.eval_runs(
    id bigserial PRIMARY KEY, ts timestamptz NOT NULL DEFAULT now(), eval text NOT NULL,
    metric text NOT NULL, value numeric, n int, detail jsonb);
CREATE INDEX IF NOT EXISTS eval_ts ON memnos_control.eval_runs(ts);
-- user/agent feedback: was a recalled memory actually helpful? (the true quality signal)
CREATE TABLE IF NOT EXISTS memnos_control.feedback(
    id bigserial PRIMARY KEY, ts timestamptz NOT NULL DEFAULT now(), principal_id bigint,
    namespace text, query text, helpful boolean, note text);
-- namespace registry: namespaces are explicit, user-created objects (via the UI/CLI) OR
-- auto-registered the first time they receive data (see auto_registered below). Lets the
-- console list/create/delete them, and (issue #41) lets readable_namespaces() resolve
-- wildcard grants against this small table instead of DISTINCT-scanning the data tables.
CREATE TABLE IF NOT EXISTS memnos_control.namespaces(
    name text PRIMARY KEY, created_by bigint REFERENCES memnos_control.principals(id),
    created_at timestamptz NOT NULL DEFAULT now(), description text);
-- namespace KIND (0.1.6): 'memory' (default, conversational) or 'knowledge' (curated
-- reference corpus meant to GROUND other namespaces' recall via namespace_links).
ALTER TABLE memnos_control.namespaces ADD COLUMN IF NOT EXISTS kind text NOT NULL DEFAULT 'memory';
-- AUTO-REGISTRATION (issue #41): true when this row was created by the write path's
-- first-touch upsert (core/store.py insert_raw_turn), false when created explicitly via
-- create_namespace() (UI/CLI). Keeps the registry a COMPLETE index of every namespace that
-- has data (so wildcard-grant expansion never needs a data-table scan) while preserving
-- the UI's "discovered" pill (ui/app.js) for namespaces nobody explicitly registered.
ALTER TABLE memnos_control.namespaces ADD COLUMN IF NOT EXISTS auto_registered boolean NOT NULL DEFAULT false;
-- SAME-ROOT INHERITANCE OPT-OUT (issue #85, epic #70 Mechanism A): true (default) means
-- this namespace automatically also consults its ':'-prefix ancestors' PINNED CONSTRAINTS
-- at recall/enforce time (customer:example:widgets -> customer:example -> customer) —
-- implicit and safe because the user owns the whole subtree, but each ancestor is still
-- gated by the caller's own read grant on it (see Control.effective_ancestors /
-- memnos_server.py's grounded-recall branch), same as an explicit namespace_links target.
-- Set false to opt a namespace OUT of automatic ancestor consultation entirely (all
-- levels at once — this is a property of the CONSULTING namespace, not a per-ancestor
-- edge, so there is no separate table here). Missing row (namespace never registered)
-- MUST read as true, not false — see Control.namespace_inherits_ancestors's COALESCE.
ALTER TABLE memnos_control.namespaces ADD COLUMN IF NOT EXISTS inherit_ancestors boolean NOT NULL DEFAULT true;
-- BACKFILL COMPLETION MARKER: a singleton row (id is always `true`, enforced by the CHECK)
-- inserted once _run_namespace_registry_backfill has scanned tenant_memnos.* to
-- completion. Deliberately NOT derived from whether any auto_registered row exists --
-- a deployment where every namespace was already explicitly registered before this PR
-- would never produce one via ON CONFLICT DO NOTHING, which would make the "has it run"
-- guard below true forever and re-scan tenant_memnos.* on every single boot.
CREATE TABLE IF NOT EXISTS memnos_control.namespace_registry_backfill(
    id boolean PRIMARY KEY DEFAULT true CHECK (id),
    completed_at timestamptz NOT NULL DEFAULT now());
-- ENTITY GRAPH CLEANUP V1 COMPLETION MARKER (issue #159): singleton row inserted once
-- Control.run_entity_graph_cleanup_once has swept pre-0.1.59 literal/junk entities and
-- merged case/identity aliases across tenant_memnos.entities on upgrade or server boot.
CREATE TABLE IF NOT EXISTS memnos_control.entity_graph_cleanup_v1(
    id boolean PRIMARY KEY DEFAULT true CHECK (id),
    completed_at timestamptz NOT NULL DEFAULT now(),
    stats jsonb);
-- GROUNDED RECALL links (0.1.6): recall on src_ns ALSO searches dst_ns — but only if the
-- CALLING principal holds a read grant on dst_ns (link = policy, grant = permission;
-- BOTH required). Skipped links are surfaced in the /recall response (links_skipped).
CREATE TABLE IF NOT EXISTS memnos_control.namespace_links(
    src_ns text NOT NULL, dst_ns text NOT NULL,
    created_by bigint REFERENCES memnos_control.principals(id),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE(src_ns, dst_ns));
-- LINK KIND (issue #85): taxonomy for explicit namespace_links edges, distinct from the
-- automatic same-root walk-up (Mechanism A, above — that mechanism has NO row here at
-- all; it's derived purely from ':'-prefix string structure at query time, gated by
-- inherit_ancestors + the caller's grant, never stored as an edge). Default 'link' is
-- deliberately the ONLY value every EXISTING row gets on this migration — it names what
-- these rows have always meant ("recall on src also searches dst", i.e. grounding), not
-- a retroactive relabeling to 'governed_by'/'inherits'. Callers may pass kind='inherits'
-- or kind='governed_by' when creating a NEW link to record explicit cross-root
-- inheritance/governance intent for humans reading `namespace links` — informational only
-- today (no runtime behavior currently branches on kind; #83's constraint_overrides is
-- the actual precedence mechanism and intentionally stays a separate table/concept, see
-- its own DDL comment). Kept open (no CHECK) — same as namespaces.kind above; validated at
-- the application layer in Control.link_namespaces instead.
ALTER TABLE memnos_control.namespace_links ADD COLUMN IF NOT EXISTS kind text NOT NULL DEFAULT 'link';
-- COPY PROVENANCE (issue #85 item 5): one row per copy_memories_from / `namespace
-- copy|move` call — an APPEND-ONLY event log, not an edge. Deliberately NOT folded into
-- namespace_links: that table's UNIQUE(src_ns,dst_ns) + ON CONFLICT DO NOTHING models a
-- single deduped policy edge, but a copy is a repeatable point-in-time EVENT (the same
-- src->dst pair can be copied more than once, each at its own timestamp) — reusing
-- namespace_links would silently collapse repeat copies into one row and lose exactly the
-- history this exists to capture. This is intentionally ONLY provenance (who copied what,
-- from where, when) — no staleness signal is computed from it. The live-link paths
-- (Mechanism A/B above) need no staleness signal by design (nothing ever goes stale when
-- the read is live); a one-time snapshot's staleness is a distinct, NOT-yet-built feature
-- this table is a prerequisite for, not a replacement for building it now.
CREATE TABLE IF NOT EXISTS memnos_control.namespace_copy_provenance(
    id bigserial PRIMARY KEY,
    dst_ns text NOT NULL,
    src_ns text NOT NULL,
    mode text NOT NULL,
    copied_by bigint REFERENCES memnos_control.principals(id),
    copied_at timestamptz NOT NULL DEFAULT now());
CREATE INDEX IF NOT EXISTS namespace_copy_provenance_dst ON memnos_control.namespace_copy_provenance(dst_ns);
-- ENFORCED CONSTRAINTS (issue #28): ask/block-level constraints only. advise-level
-- constraints (the default, and everything #27's `/memnos constraint` writes) are plain
-- memory_type='constraint' pinned memories in the TENANT schema — see
-- core/store.py:pinned_constraints(). Only ask/block need a row HERE, in the control
-- plane, because only those need a cheap, LLM-free, DB-free lookup on the PreToolUse hot
-- path: a SessionStart hook caches this table's active rows for the session's namespace to
-- a local file; PreToolUse matches against that cache with no server/DB/LLM round-trip on
-- the common (no-match/allow) case. tool_matcher is NOT NULL (enforced in code at write
-- time, not just this constraint) because a prose rule can't be matched to a structured
-- tool call deterministically without an LLM, and enforcement is LLM-free by design — a
-- --enforce ask|block with no --tool is REJECTED at `constraint add`, never silently
-- downgraded (a silently-inert guardrail is worse than an error).
CREATE TABLE IF NOT EXISTS memnos_control.constraint_enforcement(
    id bigserial PRIMARY KEY,
    namespace text NOT NULL,
    rule_text text NOT NULL,
    enforce_level text NOT NULL CHECK (enforce_level IN ('ask','block')),
    tool_matcher text NOT NULL,
    created_by bigint REFERENCES memnos_control.principals(id),
    created_at timestamptz NOT NULL DEFAULT now(),
    active boolean NOT NULL DEFAULT true);
CREATE INDEX IF NOT EXISTS constraint_enforcement_ns ON memnos_control.constraint_enforcement(namespace) WHERE active;
-- CONSTRAINT PRECEDENCE OVERRIDES (issue #83, epic #70 item 2): an explicit edge
-- letting a CHILD namespace's pinned constraint deterministically WIN a precedence
-- conflict against a same-`constraint_subject` constraint in an ANCESTOR namespace,
-- reversing the default (ancestor wins — see BrainStore.resolve_constraint_precedence).
-- "Ancestor" is PURE ':'-prefix string comparison between two namespaces already
-- present in one recall's pin set (epic #70 Mechanism A) — deliberately NOT
-- `namespace_links` above, whose meaning is "recall here also searches there" (grounded
-- recall), an unrelated concept. Overloading it would silently turn every EXISTING
-- grounding link into a precedence relationship the day this feature ships — an install
-- that linked a project namespace to a shared reference corpus would find its own
-- project constraints suppressed on next boot with no config change of its own. Epic
-- #70 warns about exactly this ("implicit cross-root governance is opaque and
-- dangerous") and calls for a NEW, explicit table — this is it. Never auto-created:
-- only `constraint override add` (CLI, admin-only) inserts a row (epic #70 Mechanism B:
-- "explicit, always visible, deliberate act").
CREATE TABLE IF NOT EXISTS memnos_control.constraint_overrides(
    id bigserial PRIMARY KEY,
    child_namespace text NOT NULL,
    parent_namespace text NOT NULL,
    created_by bigint REFERENCES memnos_control.principals(id),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE(child_namespace, parent_namespace));
-- encrypted secret vault: AES-256-GCM ciphertext only (plaintext NEVER stored).
-- Referenced as value-refs (secret://name); resolved at use-time, never logged.
CREATE TABLE IF NOT EXISTS memnos_control.secrets(
    name text PRIMARY KEY, nonce bytea NOT NULL, ciphertext bytea NOT NULL, description text,
    created_at timestamptz NOT NULL DEFAULT now(), updated_at timestamptz NOT NULL DEFAULT now());
-- namespace pub/sub: cursor-based feed (poll) + optional webhook. cursor = last raw_turn
-- id delivered for the namespace; subscribe starts at the current max so feed yields only
-- NEW memories. Replaces the old Redis/ArcadeDB subscription records on one PG engine.
CREATE TABLE IF NOT EXISTS memnos_control.subscriptions(
    id bigserial PRIMARY KEY,
    principal_id bigint NOT NULL REFERENCES memnos_control.principals(id),
    namespace text NOT NULL,
    webhook text,
    cursor bigint NOT NULL DEFAULT 0,
    created_at timestamptz NOT NULL DEFAULT now(),
    last_polled_at timestamptz);
CREATE INDEX IF NOT EXISTS subs_ns ON memnos_control.subscriptions(namespace);
ALTER TABLE memnos_control.subscriptions ADD COLUMN IF NOT EXISTS delivery_failures int NOT NULL DEFAULT 0;
ALTER TABLE memnos_control.subscriptions ADD COLUMN IF NOT EXISTS active boolean NOT NULL DEFAULT true;
ALTER TABLE memnos_control.subscriptions ADD COLUMN IF NOT EXISTS last_delivery_at timestamptz;
-- corpus registry: tracks ingested architecture docs (LLD/HLD/ADR). Their extracted
-- normative constraints (SHALL/MUST/...) live as kind='constraint' semantic facts so
-- corpus_check can hybrid-search them against a code snippet.
CREATE TABLE IF NOT EXISTS memnos_control.corpus_sources(
    id bigserial PRIMARY KEY, namespace text NOT NULL, name text NOT NULL,
    kind text, git_sha text, constraint_count int NOT NULL DEFAULT 0,
    ingested_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE(namespace, name));
-- APPROVED DEVIATION LOG (issue #106): an explicit, audited exception to a corpus
-- constraint — "the architect signed off on breaking this rule, here's why, here's how
-- long it's good for" — recorded instead of silently ignoring a corpus_check hit.
-- constraint_id references a {tenant}.semantic row (kind='constraint') by id, but
-- DELIBERATELY carries no FK: ingest_constraints() (core/store.py) DELETEs and
-- re-inserts every constraint row for a source on re-ingest, so a constraint's id is
-- NOT stable across re-ingests of the same doc. An FK would make every re-ingest of a
-- source with a live deviation fail outright; instead a deviation whose constraint_id
-- no longer exists simply stops matching anything in corpus_check's per-candidate
-- lookup (silently inert, not an error) — see BrainStore.corpus_check(). `until` is the
-- same optional dotted-numeric version string ingest_constraints()'s `since`/`until`
-- use (NULL = the deviation never expires on its own); it is INDEPENDENT of the
-- constraint's own constraint_since/constraint_until window (core/schema.sql) — a
-- deviation can outlive the constraint's own nominal expiry (grace period) or expire
-- before it (approval revoked early by a later, shorter-lived deviation not modeled
-- here — corpus_check always uses the most recently created row for a constraint_id).
CREATE TABLE IF NOT EXISTS memnos_control.corpus_deviations(
    id bigserial PRIMARY KEY,
    namespace text NOT NULL,
    constraint_id bigint NOT NULL,
    rationale text NOT NULL,
    approved_by text NOT NULL,
    until text,
    created_by bigint REFERENCES memnos_control.principals(id),
    created_at timestamptz NOT NULL DEFAULT now());
CREATE INDEX IF NOT EXISTS corpus_deviations_lookup
    ON memnos_control.corpus_deviations(namespace, constraint_id, created_at DESC);
-- namespace BINDING registry (issue #20, Part A): the dir/repo -> namespace map lives
-- HERE (scoped to the principal), not in a per-machine local file the server never sees.
-- key_type: 'repo' = host-agnostic, key = normalized git remote origin URL (resolves the
-- SAME on every machine); 'host_repo'/'host_path' = host-scoped, key + host_id pins a repo
-- or absolute path to ONE machine. Follows the user across reinstalls + machines.
CREATE TABLE IF NOT EXISTS memnos_control.bindings(
    id bigserial PRIMARY KEY,
    principal_id bigint NOT NULL REFERENCES memnos_control.principals(id),
    key_type text NOT NULL CHECK (key_type IN ('repo','host_repo','host_path')),
    key text NOT NULL,
    namespace text NOT NULL,
    host_id text,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE(principal_id, key_type, key, host_id));
CREATE INDEX IF NOT EXISTS bindings_principal ON memnos_control.bindings(principal_id);
-- host registry (issue #20, A3): the principal's machines, so the UI can show
-- "Work laptop" vs "Dev laptop" and scope a binding to one host or "all hosts".
-- machine_id is re-derivable from sanitize(hostname) (no opaque UUID).
CREATE TABLE IF NOT EXISTS memnos_control.hosts(
    id bigserial PRIMARY KEY,
    principal_id bigint NOT NULL REFERENCES memnos_control.principals(id),
    machine_id text NOT NULL,
    friendly_name text,
    last_seen timestamptz NOT NULL DEFAULT now(),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE(principal_id, machine_id));
-- deferred suggest-on-mismatch nudges (issue #20, Part B3): the ASYNC write path
-- (Claude Code Stop hook, async:true) extracts facts in a background worker, so the
-- suggestion can't ride the immediate /remember response. The worker drops an UNDELIVERED
-- nudge here; the next SessionStart hook reads + delivers it ("recent writes to A look
-- like B — bind it?"). Advisory ONLY — never moves a write. One open nudge per
-- (principal, write_ns, suggested_ns); a repeat write just refreshes its count/turn.
CREATE TABLE IF NOT EXISTS memnos_control.ns_nudges(
    id bigserial PRIMARY KEY,
    principal_id bigint NOT NULL REFERENCES memnos_control.principals(id),
    write_ns text NOT NULL,
    suggested_ns text NOT NULL,
    reason text,
    hits int NOT NULL DEFAULT 1,
    last_turn_id bigint,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    delivered_at timestamptz,
    UNIQUE(principal_id, write_ns, suggested_ns));
CREATE INDEX IF NOT EXISTS ns_nudges_pending
    ON memnos_control.ns_nudges(principal_id) WHERE delivered_at IS NULL;
-- agent coordination leases (issue #26): at most one unexpired+unreleased holder per (namespace,key).
-- Partial index on released_at IS NULL (immutable predicate); expiry check enforced in acquire logic.
CREATE TABLE IF NOT EXISTS memnos_control.leases(
    id           bigserial PRIMARY KEY,
    namespace    text NOT NULL,
    key          text NOT NULL,
    holder_id    text NOT NULL,
    principal_id bigint REFERENCES memnos_control.principals(id),
    acquired_at  timestamptz NOT NULL DEFAULT now(),
    expires_at   timestamptz NOT NULL,
    released_at  timestamptz
);
CREATE UNIQUE INDEX IF NOT EXISTS leases_active
    ON memnos_control.leases(namespace, key) WHERE released_at IS NULL;
-- Named session registry + channel pub/sub bus (issue #231).
CREATE TABLE IF NOT EXISTS memnos_control.agent_sessions(
    id                bigserial PRIMARY KEY,
    namespace         text NOT NULL,
    name              text NOT NULL,
    principal_id      bigint NOT NULL REFERENCES memnos_control.principals(id),
    harness           text NOT NULL DEFAULT '',
    model             text NOT NULL DEFAULT '',
    role              text NOT NULL DEFAULT '',
    host              text NOT NULL DEFAULT '',
    cwd               text NOT NULL DEFAULT '',
    status            text NOT NULL DEFAULT 'active',
    current_task      text NOT NULL DEFAULT '',
    metadata          jsonb NOT NULL DEFAULT '{}'::jsonb,
    registered_at     timestamptz NOT NULL DEFAULT now(),
    last_heartbeat_at timestamptz NOT NULL DEFAULT now(),
    expires_at        timestamptz NOT NULL,
    UNIQUE(namespace, name)
);
CREATE INDEX IF NOT EXISTS agent_sessions_ns_exp
    ON memnos_control.agent_sessions(namespace, expires_at DESC);
-- optional webhook push for this session's channel/inbox events (reuses the same
-- at-least-once delivery model as the namespace subscriptions above). No separate cursor
-- needed: channel_poll() already advances each subscription's own cursor on delivery, and
-- inbox_list(mark_read=True) already tracks pending/read per message — delivering via
-- webhook just calls the same two functions /channel/wait already polls with.
ALTER TABLE memnos_control.agent_sessions ADD COLUMN IF NOT EXISTS webhook text;
ALTER TABLE memnos_control.agent_sessions ADD COLUMN IF NOT EXISTS webhook_failures int NOT NULL DEFAULT 0;
ALTER TABLE memnos_control.agent_sessions ADD COLUMN IF NOT EXISTS webhook_active boolean NOT NULL DEFAULT true;
-- HMAC signing secret for this session's webhook deliveries (X-Memnos-Signature header),
-- so the receiver can reject forged POSTs from anyone who discovers the webhook URL.
-- Only ever returned to the registering principal (session_register's own response);
-- session_list strips it before exposing sessions to peers.
ALTER TABLE memnos_control.agent_sessions ADD COLUMN IF NOT EXISTS webhook_secret text;
ALTER TABLE memnos_control.agent_sessions ADD COLUMN IF NOT EXISTS machine_id text NOT NULL DEFAULT '';
ALTER TABLE memnos_control.agent_sessions ADD COLUMN IF NOT EXISTS pid bigint;
ALTER TABLE memnos_control.agent_sessions ADD COLUMN IF NOT EXISTS tty text NOT NULL DEFAULT '';
ALTER TABLE memnos_control.agent_sessions ADD COLUMN IF NOT EXISTS run_state text NOT NULL DEFAULT 'idle';
CREATE TABLE IF NOT EXISTS memnos_control.channel_messages(
    id             bigserial PRIMARY KEY,
    namespace      text NOT NULL,
    channel        text NOT NULL,
    sender_session text NOT NULL,
    principal_id   bigint NOT NULL REFERENCES memnos_control.principals(id),
    intent         text NOT NULL DEFAULT 'message',
    content        text NOT NULL,
    metadata       jsonb NOT NULL DEFAULT '{}'::jsonb,
    created_at     timestamptz NOT NULL DEFAULT now(),
    recalled_at    timestamptz,
    recall_reason  text NOT NULL DEFAULT ''
);
ALTER TABLE memnos_control.channel_messages ADD COLUMN IF NOT EXISTS claimable boolean NOT NULL DEFAULT false;
ALTER TABLE memnos_control.channel_messages ADD COLUMN IF NOT EXISTS claim_status text NOT NULL DEFAULT 'none';
ALTER TABLE memnos_control.channel_messages ADD COLUMN IF NOT EXISTS claimed_by text;
ALTER TABLE memnos_control.channel_messages ADD COLUMN IF NOT EXISTS claimed_by_ns text;
ALTER TABLE memnos_control.channel_messages ADD COLUMN IF NOT EXISTS claimed_at timestamptz;
ALTER TABLE memnos_control.channel_messages ADD COLUMN IF NOT EXISTS claim_lease_until timestamptz;
ALTER TABLE memnos_control.channel_messages ADD COLUMN IF NOT EXISTS claim_attempts int NOT NULL DEFAULT 0;
ALTER TABLE memnos_control.channel_messages ADD COLUMN IF NOT EXISTS resolution text NOT NULL DEFAULT '';
CREATE INDEX IF NOT EXISTS channel_messages_ns_ch_id
    ON memnos_control.channel_messages(namespace, channel, id);
CREATE INDEX IF NOT EXISTS channel_messages_ch_id
    ON memnos_control.channel_messages(channel, id);
CREATE INDEX IF NOT EXISTS channel_messages_ns_id
    ON memnos_control.channel_messages(namespace, id);
-- Email-style per-agent inbox queue (issue #231): fire-and-forget send, in-queue replace,
-- recall, read/act lifecycle.
CREATE TABLE IF NOT EXISTS memnos_control.agent_inbox (
    id                BIGSERIAL PRIMARY KEY,
    namespace         TEXT NOT NULL,
    to_session        TEXT NOT NULL,
    from_session      TEXT NOT NULL,
    principal_id      BIGINT NOT NULL REFERENCES memnos_control.principals(id),
    subject           TEXT NOT NULL DEFAULT '',
    content           TEXT NOT NULL,
    intent            TEXT NOT NULL DEFAULT 'task',
    priority          TEXT NOT NULL DEFAULT 'normal',
    status            TEXT NOT NULL DEFAULT 'pending',
    thread_key        TEXT NOT NULL DEFAULT '',
    replaces_id       BIGINT REFERENCES memnos_control.agent_inbox(id),
    superseded_by_id  BIGINT REFERENCES memnos_control.agent_inbox(id),
    in_reply_to       BIGINT REFERENCES memnos_control.agent_inbox(id),
    resolution        TEXT NOT NULL DEFAULT '',
    recall_reason     TEXT NOT NULL DEFAULT '',
    metadata          JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    read_at           TIMESTAMPTZ,
    acted_at          TIMESTAMPTZ,
    recalled_at       TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS agent_inbox_ns_to_status_idx
    ON memnos_control.agent_inbox(namespace, to_session, status, id);
CREATE TABLE IF NOT EXISTS memnos_control.channel_subscriptions(
    id             bigserial PRIMARY KEY,
    namespace      text NOT NULL,
    session_name   text NOT NULL,
    principal_id   bigint NOT NULL REFERENCES memnos_control.principals(id),
    channel        text NOT NULL,
    cursor         bigint NOT NULL DEFAULT 0,
    created_at     timestamptz NOT NULL DEFAULT now(),
    last_polled_at timestamptz,
    UNIQUE(namespace, session_name, channel)
);
CREATE INDEX IF NOT EXISTS channel_subs_ns_session
    ON memnos_control.channel_subscriptions(namespace, session_name);
CREATE TABLE IF NOT EXISTS memnos_control.channel_catalog (
    namespace       TEXT NOT NULL,
    channel         TEXT NOT NULL,
    kind            TEXT NOT NULL DEFAULT 'topic',
    description     TEXT NOT NULL DEFAULT '',
    what_you_get    TEXT NOT NULL DEFAULT '',
    intents         TEXT[] NOT NULL DEFAULT '{}',
    owner_session   TEXT NOT NULL DEFAULT '',
    principal_id    BIGINT REFERENCES memnos_control.principals(id),
    metadata        JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (namespace, channel)
);
ALTER TABLE memnos_control.channel_catalog ADD COLUMN IF NOT EXISTS global_topic boolean NOT NULL DEFAULT false;
-- `memnos namespace reconcile` resume watermark (issue #155): the keyset cursor of the
-- last COMMITTED chunk, written in the same transaction as that chunk's mutations.
-- core/reconcile.py also issues this same CREATE (RUNS_DDL) itself, because the CLI can
-- run against a database no upgraded server has booted on yet. Keep the two identical.
CREATE TABLE IF NOT EXISTS memnos_control.namespace_reconcile_runs(
    tenant_schema      text NOT NULL,
    namespace          text NOT NULL,
    cursor_observed_at timestamptz,
    cursor_id          bigint,
    facts_scanned      bigint NOT NULL DEFAULT 0,
    deduped            bigint NOT NULL DEFAULT 0,
    closed             bigint NOT NULL DEFAULT 0,
    chunks             bigint NOT NULL DEFAULT 0,
    started_at         timestamptz NOT NULL DEFAULT now(),
    updated_at         timestamptz NOT NULL DEFAULT now(),
    finished_at        timestamptz,
    PRIMARY KEY (tenant_schema, namespace)
);
"""

# Pseudo-namespace convention for secret-resolve authorization (issue #114, "Secret
# Shield"): POST /secret/resolve authorizes a request for secret NAME by calling
# Control.authorize(conn, principal_id, f"{SECRET_NS_PREFIX}NAME") -- i.e. it reuses the
# EXACT SAME grants table + CLI (`memnos grant add <principal> secret:NAME`) as real
# memory namespaces. Zero schema changes: `secret:NAME` (exact) or `secret:*` (broad,
# via authorize()'s existing ':*' prefix-wildcard matching) is just another row in
# memnos_control.grants. NOT to be confused with core/vault.py's REF_PREFIX
# ("secret://NAME") -- that's a VALUE reference substituted into config at resolve
# time; this is a NAMESPACE string checked by authorize(), never touched by Vault.
#
# Real costs of reusing the namespace string space (documented, not fully solved --
# would need a schema change to fully separate, which issue #114 rules out):
#   1. Pseudo-namespaces are indistinguishable, at the string level, from a real memory
#      namespace that happens to start with "secret:". An admin who ever registers an
#      actual memory namespace under that prefix (nothing stops them -- create_namespace
#      has no reserved-prefix check) would collide with this convention: a grant meant
#      for that memory namespace would ALSO authorize secret-resolve calls whose name
#      matches the suffix, and vice versa. Treat "secret:" as reserved by operator
#      convention; not enforced.
#   2. Pseudo-namespaces still show up wherever a principal's grants are listed/expanded
#      as raw ACL rows -- authorized_namespaces() (CLI `whoami`/`grant ls`),
#      effective_namespaces() (role-inherited grants), and the wildcard-expansion inputs
#      to readable_namespaces()/writable_namespaces() (a '*' or 'secret:*' grant makes an
#      exact "secret:NAME" grant enumerable there too). We do NOT filter those: they are
#      the ENFORCEMENT path authorize() depends on, and no namespace starting with
#      "secret:" is ever written to tenant_memnos.raw_turns/semantic (Vault storage is a
#      completely separate table), so a pseudo-namespace surfacing in a wide-recall fan-out
#      or a `whoami` grant listing yields zero memory rows -- never a plaintext leak, just
#      a cosmetic namespace-shaped string. We DO filter the two admin-facing namespace
#      CENSUS queries below (list_namespaces, namespace_prune_candidates) so a secret
#      grant never masquerades as a real (browsable/prunable) memory namespace in the
#      console or CLI -- see the `secret:` exclusion in both queries' grants UNION branch.
#      Without that filter, `memnos namespace prune --empty` would treat a `secret:NAME`
#      grant as an "empty" namespace candidate and delete_namespace() would silently
#      revoke it (delete_namespace unconditionally deletes matching grants rows).
#   3. '*' matches every namespace per authorize()'s existing semantics, INCLUDING every
#      "secret:NAME" pseudo-namespace. Granting a new, narrower `secret:NAME` scope to a
#      new token does not revoke or narrow any existing '*'-admin principal's ability to
#      resolve that (or any other) secret -- narrower grants are strictly additive, never
#      a retroactive reduction of an existing admin token's blast radius.
SECRET_NS_PREFIX = "secret:"


def _hash(token: str) -> str:
    return hashlib.sha256(token.encode()).hexdigest()


class SessionConflict(ValueError):
    """session name held by another principal (HTTP 409)."""


class Control:
    """Operates over a pooled connection (passed per call) so it's stateless + poolable."""

    @staticmethod
    def init(conn):
        with conn.cursor() as c:
            c.execute(CONTROL_DDL)               # DDL failures must still crash boot
            c.execute("""ALTER TABLE memnos_control.channel_messages
                         ADD COLUMN IF NOT EXISTS recalled_at TIMESTAMPTZ,
                         ADD COLUMN IF NOT EXISTS recall_reason TEXT NOT NULL DEFAULT ''""")
            c.execute("""UPDATE memnos_control.channel_catalog SET global_topic = true
                         WHERE kind = 'topic' AND channel LIKE '#%' AND channel <> '#general'
                           AND channel IN (
                               SELECT channel FROM memnos_control.channel_catalog
                               WHERE channel LIKE '#%' AND channel <> '#general'
                               GROUP BY channel HAVING count(DISTINCT namespace) > 1
                           )""")
            if Control._namespace_registry_needs_backfill(c):
                # This wraps the WHOLE backfill call -- the paginated scan across both
                # tables plus the final marker-row INSERT -- not just the marker row.
                # Any statement in there (a chunk INSERT, lock contention, a connection
                # blip, the marker row itself) can transiently fail, and it's
                # self-healing either way: log and continue rather than crash boot over
                # it -- the next restart just redoes the (already-safe, idempotent) scan.
                # Narrowing this to just the marker-row INSERT would let a mid-scan
                # failure crash server boot -- exactly the round-1 finding this broad
                # scope exists to close.
                try:
                    Control._run_namespace_registry_backfill(c)
                except Exception:
                    logger.error("namespace registry backfill failed; namespace "
                                 "registry may be incomplete until this succeeds, so "
                                 "wildcard-grant wide recall may silently omit "
                                 "namespaces until the next restart retries it",
                                 exc_info=True)

    @staticmethod
    def _namespace_registry_needs_backfill(c) -> bool:
        """Guard for _run_namespace_registry_backfill: true only before the backfill has
        ever completed (tracked by the namespace_registry_backfill marker row, set
        unconditionally at the end of a successful run — see that method) AND once the
        tenant schema actually exists (fresh install: create_schema() may not have run
        yet — nothing to backfill). Split from the backfill itself so tests can invoke
        the backfill directly regardless of this database's global guard state."""
        c.execute("""
            SELECT NOT EXISTS(SELECT 1 FROM memnos_control.namespace_registry_backfill)
                   AND to_regclass('tenant_memnos.raw_turns') IS NOT NULL AS need_backfill""")
        return c.fetchone()["need_backfill"]

    @staticmethod
    def _run_namespace_registry_backfill(c):
        """One-time (per-database, ever) seed of memnos_control.namespaces from data that
        predates issue #41's auto-registration (core/store.py insert_raw_turn now
        registers a namespace on its first write, but namespaces written BEFORE that
        change exist only in tenant_memnos.raw_turns/semantic, not the registry). Runs at
        server boot, never on the recall hot path — gated by
        _namespace_registry_needs_backfill() so it runs AT MOST ONCE ever, not on every
        restart (the marker row is set unconditionally below, regardless of whether any
        namespace actually needed inserting).

        This used to be the same unbounded DISTINCT-scan-under-UNION query
        readable_namespaces() ran on every wide recall — i.e. exactly the full-table-scan
        pattern this issue exists to get off a 15s-statement_timeout connection, just
        moved to boot instead of request time. Two changes fix that: (1) exempted from
        this connection's statement_timeout for the duration (restored after, same
        reasoning as create_schema()'s DDL exemption in memnos_server.py); (2) paginated
        via keyset chunks on each table's bigserial id, so a single query is never itself
        the failure point on a huge pre-existing table — a bigger table just means more
        (small, bounded) batches, not one query holding a snapshot/locks for minutes."""
        c.execute("SELECT setting FROM pg_settings WHERE name = 'statement_timeout'")
        prior_timeout_ms = int(c.fetchone()["setting"])
        c.execute("SET statement_timeout = 0")
        try:
            for table in ("raw_turns", "semantic"):
                c.execute(f"SELECT max(id) AS max_id FROM tenant_memnos.{table}")
                max_id = c.fetchone()["max_id"]
                start = 0
                while max_id is not None and start < max_id:
                    end = start + NAMESPACE_BACKFILL_BATCH
                    c.execute(
                        f"INSERT INTO memnos_control.namespaces(name, auto_registered) "
                        f"SELECT DISTINCT namespace, true FROM tenant_memnos.{table} "
                        f"WHERE id > %s AND id <= %s "
                        f"ON CONFLICT (name) DO NOTHING",
                        (start, end))
                    start = end
            c.execute(
                "INSERT INTO memnos_control.namespace_registry_backfill DEFAULT VALUES "
                "ON CONFLICT (id) DO NOTHING")
        finally:
            c.execute(f"SET statement_timeout = {prior_timeout_ms}")

    @staticmethod
    def entity_graph_needs_cleanup(conn, schema: str = "tenant_memnos") -> bool:
        """True if the one-time v1 entity-graph cleanup has not yet completed and the
        tenant entities table exists."""
        with conn.cursor() as c:
            c.execute(
                "SELECT NOT EXISTS(SELECT 1 FROM memnos_control.entity_graph_cleanup_v1) "
                "AND to_regclass(%s) IS NOT NULL AS need_cleanup",
                (f"{schema}.entities",),
            )
            return bool(c.fetchone()["need_cleanup"])

    @staticmethod
    def run_entity_graph_cleanup_once(
        conn,
        schema: str = "tenant_memnos",
        *,
        user_name: str | None = None,
        embed_fn=None,
        embed_limit: int = 0,
        force: bool = False,
    ) -> dict | None:
        """Run `BrainStore.cleanup_all_entity_graphs` across `schema` once per database
        (tracked by `memnos_control.entity_graph_cleanup_v1`), or unconditionally when
        `force=True`. Returns the aggregate cleanup stats dict if executed, or `None` if
        already completed."""
        from core.store import BrainStore
        if not force and not Control.entity_graph_needs_cleanup(conn, schema):
            return None
        if not user_name:
            with conn.cursor() as c:
                c.execute(
                    "SELECT name FROM memnos_control.principals "
                    "WHERE kind='user' ORDER BY id ASC LIMIT 1"
                )
                row = c.fetchone()
                user_name = (row["name"] if row else None) or (os.environ.get("USER") or "user").split()[0]
        with conn.cursor() as c:
            c.execute("SELECT setting FROM pg_settings WHERE name = 'statement_timeout'")
            prior_timeout_ms = int(c.fetchone()["setting"])
            c.execute("SET statement_timeout = 0")
        try:
            bs = BrainStore(conn=conn)
            stats = bs.cleanup_all_entity_graphs(
                schema,
                user_name=user_name,
                embed_fn=embed_fn,
                embed_limit=embed_limit,
                dry_run=False,
            )
            summary = {k: v for k, v in stats.items() if k != "cleaned_namespaces"}
            with conn.cursor() as c:
                c.execute(
                    "INSERT INTO memnos_control.entity_graph_cleanup_v1(id, completed_at, stats) "
                    "VALUES (true, now(), %s::jsonb) "
                    "ON CONFLICT (id) DO UPDATE SET completed_at = now(), stats = EXCLUDED.stats",
                    (json.dumps(summary),),
                )
            Control.audit(conn, None, "entity_graph_cleanup", "-", True, detail=summary)
            return stats
        finally:
            with conn.cursor() as c:
                c.execute(f"SET statement_timeout = {prior_timeout_ms}")

    # --- namespace pub/sub (cursor feed + optional webhook) -----------------
    @staticmethod
    def subscribe(conn, principal_id, namespace, webhook=None):
        """Create a subscription. Cursor starts at the namespace's current max raw_turn id,
        so the feed delivers only memories written AFTER subscribing."""
        with conn.cursor() as c:
            c.execute("SELECT COALESCE(max(id),0) AS m FROM tenant_memnos.raw_turns WHERE namespace=%s",
                      (namespace,))
            cur = c.fetchone()["m"]
            c.execute("INSERT INTO memnos_control.subscriptions(principal_id,namespace,webhook,cursor) "
                      "VALUES(%s,%s,%s,%s) RETURNING id", (principal_id, namespace, webhook, cur))
            sid = c.fetchone()["id"]
        return {"subscription_id": sid, "namespace": namespace, "cursor": cur, "webhook": webhook}

    @staticmethod
    def feed(conn, principal_id, subscription_id, namespace, *, limit=50):
        """Poll new memories since the subscription cursor; advance the cursor. Returns
        None if the subscription doesn't exist or isn't owned by this principal/namespace."""
        with conn.cursor() as c:
            c.execute("SELECT id, principal_id, namespace, cursor FROM memnos_control.subscriptions WHERE id=%s",
                      (subscription_id,))
            sub = c.fetchone()
            if not sub or sub["principal_id"] != principal_id or sub["namespace"] != namespace:
                return None
            c.execute("SELECT id, speaker, text AS content, observed_at FROM tenant_memnos.raw_turns "
                      "WHERE namespace=%s AND id > %s ORDER BY id LIMIT %s",
                      (namespace, sub["cursor"], limit))
            items = c.fetchall()
            newcur = items[-1]["id"] if items else sub["cursor"]
            c.execute("UPDATE memnos_control.subscriptions SET cursor=%s, last_polled_at=now() WHERE id=%s",
                      (newcur, subscription_id))
        return {"subscription_id": subscription_id, "items": items, "cursor": newcur}

    # --- corpus registry ----------------------------------------------------
    @staticmethod
    def corpus_record(conn, namespace, name, kind, git_sha, count):
        """Upsert a corpus source row (re-ingesting the same name updates count + sha)."""
        with conn.cursor() as c:
            c.execute("""INSERT INTO memnos_control.corpus_sources(namespace,name,kind,git_sha,constraint_count)
                         VALUES(%s,%s,%s,%s,%s)
                         ON CONFLICT (namespace,name) DO UPDATE
                         SET kind=EXCLUDED.kind, git_sha=EXCLUDED.git_sha,
                             constraint_count=EXCLUDED.constraint_count, ingested_at=now()
                         RETURNING id""", (namespace, name, kind, git_sha, count))
            return c.fetchone()["id"]

    @staticmethod
    def corpus_list(conn, namespace):
        with conn.cursor() as c:
            c.execute("SELECT id, name, kind, git_sha, constraint_count, ingested_at "
                      "FROM memnos_control.corpus_sources WHERE namespace=%s ORDER BY name", (namespace,))
            return c.fetchall()

    # --- approved-deviation log (issue #106) --------------------------------
    @staticmethod
    def corpus_deviation_record(conn, namespace, constraint_id, rationale, approved_by,
                                 until=None, created_by=None):
        """Insert an approved-deviation row. Caller (memnos_server.py) must already have
        verified `constraint_id` exists, is kind='constraint', and belongs to `namespace`
        — this just records the decision, no FK (see corpus_deviations' DDL comment)."""
        with conn.cursor() as c:
            c.execute("""INSERT INTO memnos_control.corpus_deviations
                         (namespace, constraint_id, rationale, approved_by, until, created_by)
                         VALUES(%s,%s,%s,%s,%s,%s)
                         RETURNING id, namespace, constraint_id, rationale, approved_by, until, created_at""",
                      (namespace, constraint_id, rationale, approved_by, until, created_by))
            return c.fetchone()

    @staticmethod
    def corpus_descendants(conn, namespace):
        """issue #107 — DESCENDANT namespaces (':'-prefix children/grandchildren/...,
        SAME direction Control.namespace_ancestors walks in reverse) that already have
        their OWN ingested corpus docs. Drives the propagation-alert event fired from
        /corpus/ingest: when an org-level namespace's constraints are added/updated,
        every project namespace underneath it that has its own corpus (and therefore
        presumably relies on `corpus_check`/`corpus_check_diff` gating its own code) is a
        plausible audience for "a rule above you just changed — go re-check."

        Pure prefix match (`namespace LIKE namespace || ':%'`), same semantics as
        BrainStore._is_ancestor_ns — no recursive CTE needed since ':' segments are
        already a flat, closed-form hierarchy. One row per descendant namespace with at
        least one corpus_sources row, carrying how many docs it holds."""
        with conn.cursor() as c:
            c.execute("SELECT namespace, count(*) AS docs "
                      "FROM memnos_control.corpus_sources "
                      "WHERE namespace LIKE %s ESCAPE '\\' "
                      "GROUP BY namespace ORDER BY namespace",
                      (namespace.replace("\\", "\\\\").replace("%", "\\%").replace("_", "\\_") + ":%",))
            return c.fetchall()

    # --- namespace binding registry (issue #20, Part A) --------------------
    @staticmethod
    def upsert_binding(conn, principal_id, key_type, key, namespace, host_id=None):
        """Insert (or update the namespace of) a binding, scoped to the principal.
        Conflict target is (principal_id, key_type, key, host_id) — re-binding the same
        key just changes the namespace. Returns the row. Audited."""
        if key_type not in ("repo", "host_repo", "host_path"):
            raise ValueError("key_type must be 'repo', 'host_repo', or 'host_path'")
        with conn.cursor() as c:
            # NULL host_id can't use a UNIQUE constraint conflict target reliably (NULLs
            # are distinct in SQL), so split: repo (host-agnostic) has host_id NULL and we
            # match on the partial key; host-scoped always has a host_id.
            if host_id is None:
                c.execute("SELECT id FROM memnos_control.bindings "
                          "WHERE principal_id=%s AND key_type=%s AND key=%s AND host_id IS NULL",
                          (principal_id, key_type, key))
                ex = c.fetchone()
                if ex:
                    c.execute("UPDATE memnos_control.bindings SET namespace=%s, updated_at=now() "
                              "WHERE id=%s RETURNING *", (namespace, ex["id"]))
                else:
                    c.execute("INSERT INTO memnos_control.bindings"
                              "(principal_id,key_type,key,namespace,host_id) VALUES(%s,%s,%s,%s,NULL) "
                              "RETURNING *", (principal_id, key_type, key, namespace))
            else:
                c.execute("INSERT INTO memnos_control.bindings"
                          "(principal_id,key_type,key,namespace,host_id) VALUES(%s,%s,%s,%s,%s) "
                          "ON CONFLICT (principal_id,key_type,key,host_id) "
                          "DO UPDATE SET namespace=EXCLUDED.namespace, updated_at=now() RETURNING *",
                          (principal_id, key_type, key, namespace, host_id))
            row = c.fetchone()
        Control.audit(conn, principal_id, "bind", namespace, True,
                      {"key_type": key_type, "key": key, "host_id": host_id})
        return row

    @staticmethod
    def list_bindings(conn, principal_id):
        with conn.cursor() as c:
            c.execute("SELECT id, key_type, key, namespace, host_id, created_at, updated_at "
                      "FROM memnos_control.bindings WHERE principal_id=%s "
                      "ORDER BY key_type, key", (principal_id,))
            return c.fetchall()

    @staticmethod
    def delete_binding(conn, principal_id, binding_id) -> bool:
        """Delete one of the principal's OWN bindings (scoped by principal_id, so a
        principal can never delete another's). Returns False if not theirs / not found."""
        with conn.cursor() as c:
            c.execute("DELETE FROM memnos_control.bindings WHERE id=%s AND principal_id=%s",
                      (binding_id, principal_id))
            ok = c.rowcount > 0
        if ok:
            Control.audit(conn, principal_id, "unbind", None, True, {"binding_id": binding_id})
        return ok

    @staticmethod
    def resolve_binding(conn, principal_id, repo_key=None, host_id=None, path_key=None):
        """Server-side resolution helper (optional convenience; the client resolver works
        off its local cache). Best match in priority order: repo (host-agnostic) ->
        host_repo (this host + repo) -> host_path (this host + path). Returns the binding
        row or None."""
        with conn.cursor() as c:
            if repo_key:
                c.execute("SELECT * FROM memnos_control.bindings WHERE principal_id=%s "
                          "AND key_type='repo' AND key=%s LIMIT 1", (principal_id, repo_key))
                r = c.fetchone()
                if r:
                    return r
            if host_id and repo_key:
                c.execute("SELECT * FROM memnos_control.bindings WHERE principal_id=%s "
                          "AND key_type='host_repo' AND key=%s AND host_id=%s LIMIT 1",
                          (principal_id, repo_key, host_id))
                r = c.fetchone()
                if r:
                    return r
            if host_id and path_key:
                c.execute("SELECT * FROM memnos_control.bindings WHERE principal_id=%s "
                          "AND key_type='host_path' AND key=%s AND host_id=%s LIMIT 1",
                          (principal_id, path_key, host_id))
                r = c.fetchone()
                if r:
                    return r
        return None

    # --- suggest-on-mismatch (issue #20, Part B) ---------------------------
    @staticmethod
    def suggest_namespace(conn, principal_id, write_ns, entity_names, *,
                          schema="tenant_memnos", min_entities=None, dominance=None,
                          max_candidate_ns=12):
        """NON-BLOCKING advisory: do the write's extracted entities look like they belong
        to a DIFFERENT namespace than the one it landed in? SUGGEST, NEVER auto-route — the
        write already landed in write_ns; this only returns a hint the client surfaces.

        Cheap + bounded:
          - entity_names is the small set the extractor produced for THIS write (<= a
            handful); we lower-case + dedupe and cap it.
          - one indexed query over `entities` (UNIQUE(namespace,name), ns b-tree) counts,
            per namespace, how many of those names already exist as entities — limited to
            the principal's OWN writable namespaces (bounded set) MINUS write_ns.
          - if some OTHER namespace contains a DOMINANT share of these entities AND the
            write's own namespace contains few of them, return a suggestion.

        Returns {"namespace": <other>, "reason": "..."} or None. No heavy scan: it touches
        only the entities table by (namespace,name), both indexed.
        """
        if min_entities is None:
            min_entities = SUGGEST_MIN_ENTITIES
        if dominance is None:
            dominance = SUGGEST_DOMINANCE
        # TOKEN normalization — the write's NER yields per-word proper-noun TOKENS
        # ("Project", "Zephyr"), but stored entities may be PHRASES ("Project Zephyr",
        # from a fact subject) OR tokens (from the encoder). Exact lower(name) equality
        # therefore misses the common case. We compare on lowercased word TOKENS on BOTH
        # sides: each stored entity name contributes its constituent tokens, and the write
        # contributes its tokens; a stored phrase "Project Zephyr" then matches the write
        # tokens {project, zephyr}. Two-char+ tokens only (drops noise like "a"/"to").
        def _toks(s):
            return [w for w in re.findall(r"[a-z0-9]{2,}", (s or "").lower())]
        want = set()
        for n in (entity_names or []):
            want.update(_toks(n))
        want = sorted(want)
        if len(want) < min_entities:
            return None
        # the principal's writable namespaces (can_write, direct OR role-inherited --
        # issue #81), excluding the write target.
        writable = [g["namespace"] for g in Control.effective_namespaces(conn, principal_id)
                    if g.get("can_write")]

        def covered(ns):
            for p in writable:
                if p == "*" or p == ns:
                    return True
                if p.endswith(":*") and ns.startswith(p[:-1]):
                    return True
            return False

        # CANDIDATE SELECTION BY RELEVANCE, then cap. Earlier code did `SELECT DISTINCT
        # namespace` (arbitrary order) and truncated to max_candidate_ns BEFORE checking
        # which namespaces actually hold the query's entities — so with more than the cap's
        # worth of entity-namespaces, the matching one could be silently dropped (past the
        # cut) → cand_hits empty → None. Instead, pre-filter in SQL to namespaces that
        # contain ≥1 of the want-TOKENS as a whole word (Postgres \m..\M word boundaries,
        # so 'zephyr' matches the phrase entity 'Project Zephyr' but not 'zephyrant'),
        # RANK by how many matching entity rows each has, and only THEN cap. The cap now
        # bounds the expensive per-name token step over RELEVANT namespaces, never blindly
        # truncates an unordered list.
        token_re = r"\m(" + "|".join(re.escape(t) for t in want) + r")\M"
        with conn.cursor() as c:
            c.execute(f"SELECT namespace, count(*) AS m FROM {schema}.entities "
                      f"WHERE name ~* %s GROUP BY namespace ORDER BY m DESC, namespace",
                      (token_re,))
            ranked = [r["namespace"] for r in c.fetchall()]
        cand = [ns for ns in ranked if ns != write_ns and covered(ns)][:max_candidate_ns]
        if not cand:
            return None
        # Pull the candidate + write namespaces' entity names (bounded: candidate set is
        # capped, names are short) and intersect on TOKENS in Python. One indexed query
        # (namespace b-tree) per side; no per-row scan beyond these namespaces.
        wantset = set(want)

        def _ns_token_hits(namespaces):
            """{namespace: count of distinct want-tokens its entity names cover}."""
            if not namespaces:
                return {}
            with conn.cursor() as c:
                c.execute(f"SELECT namespace, name FROM {schema}.entities "
                          f"WHERE namespace = ANY(%s)", (list(namespaces),))
                rows = c.fetchall()
            hits = {}
            for r in rows:
                covered_toks = {t for t in _toks(r["name"]) if t in wantset}
                if covered_toks:
                    hits.setdefault(r["namespace"], set()).update(covered_toks)
            return {ns: len(ts) for ns, ts in hits.items()}

        own = _ns_token_hits([write_ns]).get(write_ns, 0)
        cand_hits = _ns_token_hits(cand)
        if not cand_hits:
            return None
        other_ns = max(cand_hits, key=cand_hits.get)
        other_n = cand_hits[other_ns]
        total = len(want)
        # DOMINANCE: the other ns holds a strong majority of these entity tokens, the write's
        # own ns holds clearly fewer, and the other ns out-covers the write's own.
        if (other_n / total) >= dominance and other_n > own:
            return {"namespace": other_ns,
                    "reason": f"{other_n} of these {total} entities are mostly in {other_ns}"}
        return None

    # --- deferred nudges (issue #20, Part B3 — async write path) ------------
    @staticmethod
    def record_nudge(conn, principal_id, write_ns, suggested_ns, reason, *, turn_id=None):
        """Persist (or refresh) an UNDELIVERED suggest-on-mismatch nudge from the async
        ingest worker. Idempotent per (principal, write_ns, suggested_ns): a repeat write to
        the same mismatched pair bumps `hits` and re-opens the nudge (clears delivered_at) so
        a persistent pattern resurfaces, rather than spamming a row per write. Advisory only.
        Best-effort: callers wrap in try/except so a write never fails on the nudge."""
        with conn.cursor() as c:
            c.execute("INSERT INTO memnos_control.ns_nudges"
                      "(principal_id, write_ns, suggested_ns, reason, last_turn_id) "
                      "VALUES(%s,%s,%s,%s,%s) "
                      "ON CONFLICT (principal_id, write_ns, suggested_ns) DO UPDATE SET "
                      "  hits = memnos_control.ns_nudges.hits + 1, "
                      "  reason = EXCLUDED.reason, last_turn_id = EXCLUDED.last_turn_id, "
                      "  updated_at = now(), delivered_at = NULL",
                      (principal_id, write_ns, suggested_ns, reason, turn_id))

    @staticmethod
    def take_pending_nudges(conn, principal_id, *, limit=10):
        """Return the principal's UNDELIVERED nudges and mark them delivered in the SAME
        transaction (at-most-once display — fine for an advisory). Newest first. Used by the
        SessionStart hook to surface 'recent writes to A look like B — bind it?' once."""
        with conn.cursor() as c:
            c.execute("UPDATE memnos_control.ns_nudges SET delivered_at = now() "
                      "WHERE id IN (SELECT id FROM memnos_control.ns_nudges "
                      "             WHERE principal_id=%s AND delivered_at IS NULL "
                      "             ORDER BY updated_at DESC LIMIT %s) "
                      "RETURNING write_ns, suggested_ns, reason, hits, last_turn_id",
                      (principal_id, limit))
            return c.fetchall()

    @staticmethod
    def write_recap(conn, principal_id, *, days=7, limit=20):
        """Per-namespace WRITE count for this principal over the last `days` (issue #20,
        Part B periodic recap). Counts successful write actions in the audit log. Cheap:
        one indexed (audit_ts) aggregate. Returns [{namespace, writes}] desc."""
        with conn.cursor() as c:
            c.execute("SELECT namespace, count(*) AS writes FROM memnos_control.audit_log "
                      "WHERE principal_id=%s AND ok AND namespace IS NOT NULL "
                      "AND action IN ('remember','memory/write','memory_write') "
                      "AND ts > now() - (%s::int || ' days')::interval "
                      "GROUP BY namespace ORDER BY writes DESC LIMIT %s",
                      (principal_id, days, limit))
            return c.fetchall()

    # --- host registry (issue #20, A3) -------------------------------------
    @staticmethod
    def upsert_host(conn, principal_id, machine_id, friendly_name=None):
        """Register this machine (or bump last_seen / rename). friendly_name is only
        overwritten when a non-None value is supplied, so a plain check-in keeps the
        existing name. Returns the row."""
        with conn.cursor() as c:
            c.execute("INSERT INTO memnos_control.hosts(principal_id,machine_id,friendly_name) "
                      "VALUES(%s,%s,%s) ON CONFLICT (principal_id,machine_id) DO UPDATE "
                      "SET last_seen=now(), "
                      "    friendly_name=COALESCE(EXCLUDED.friendly_name, memnos_control.hosts.friendly_name) "
                      "RETURNING id, machine_id, friendly_name, last_seen, created_at",
                      (principal_id, machine_id, friendly_name))
            return c.fetchone()

    @staticmethod
    def list_hosts(conn, principal_id):
        with conn.cursor() as c:
            c.execute("SELECT id, machine_id, friendly_name, last_seen, created_at "
                      "FROM memnos_control.hosts WHERE principal_id=%s ORDER BY last_seen DESC",
                      (principal_id,))
            return c.fetchall()

    @staticmethod
    def deliver_pending(conn, post_fn, *, batch=50, max_failures=5, conn_factory=None):
        """WEBHOOK PUSH — for each active webhook subscription, POST the memories written
        since its cursor, then advance the cursor (at-least-once). `post_fn(url, payload)`
        must raise on non-2xx; injected so tests use a fake and prod uses real HTTP. On
        failure the cursor is NOT advanced (retried next tick) and a failure counter
        increments; after `max_failures` the subscription is deactivated. Returns per-sub
        results. Idempotent to run from both the background pusher and the admin endpoint.

        `conn_factory` (pooled callers, e.g. POOL.connection): each DB step uses its own
        short-lived connection so NO pool slot is held across the webhook POSTs (network,
        up to several seconds each) — the held-conn-across-network anti-pattern. With
        conn_factory set, `conn` may be None."""
        import contextlib
        cf = conn_factory if conn_factory is not None else (lambda: contextlib.nullcontext(conn))
        with cf() as cx, cx.cursor() as c:
            c.execute("SELECT id, namespace, webhook, cursor, delivery_failures "
                      "FROM memnos_control.subscriptions "
                      "WHERE webhook IS NOT NULL AND active=true ORDER BY id")
            subs = c.fetchall()
        results = []
        for sub in subs:
            with cf() as cx, cx.cursor() as c:
                c.execute("SELECT id, speaker, text AS content, observed_at "
                          "FROM tenant_memnos.raw_turns WHERE namespace=%s AND id > %s "
                          "ORDER BY id LIMIT %s", (sub["namespace"], sub["cursor"], batch))
                items = c.fetchall()
            if not items:
                continue
            payload = {"subscription_id": sub["id"], "namespace": sub["namespace"],
                       "events": [{"id": i["id"], "speaker": i["speaker"], "content": i["content"],
                                   "observed_at": i["observed_at"].isoformat() if i["observed_at"] else None}
                                  for i in items]}
            try:
                post_fn(sub["webhook"], payload)              # network — NO conn held when pooled
                newcur = items[-1]["id"]
                with cf() as cx, cx.cursor() as c:
                    c.execute("UPDATE memnos_control.subscriptions "
                              "SET cursor=%s, delivery_failures=0, last_delivery_at=now() WHERE id=%s",
                              (newcur, sub["id"]))
                results.append({"subscription_id": sub["id"], "delivered": len(items), "cursor": newcur})
            except Exception as e:
                fails = sub["delivery_failures"] + 1
                still = fails < max_failures
                with cf() as cx, cx.cursor() as c:
                    c.execute("UPDATE memnos_control.subscriptions SET delivery_failures=%s, active=%s WHERE id=%s",
                              (fails, still, sub["id"]))
                results.append({"subscription_id": sub["id"], "error": str(e)[:200],
                                "failures": fails, "active": still})
        return results

    @staticmethod
    def deliver_pending_sessions(conn, post_fn, *, batch=50, max_failures=5, conn_factory=None):
        """WEBHOOK PUSH for named-session channel/inbox events — the push-side counterpart to
        /channel/wait. For each session with an active webhook, POST any new channel messages
        plus pending inbox items, at-least-once: channel_poll(peek=True)/inbox_list(mark_read=
        False) read without consuming, post_fn runs, and only on success do cursors advance /
        items get marked read — a failed POST leaves them pending so the NEXT tick retries the
        same batch, instead of the cursor already having moved before delivery was even
        attempted. A failed POST still increments webhook_failures (so a persistently-broken
        endpoint gets deactivated); after `max_failures` the webhook is deactivated
        (webhook_active=false) rather than deleted, so re-running `session register` (not
        heartbeat, which never touches webhook state) re-arms it once the subscriber is back.
        shortcut: the "commit" step re-polls rather than advancing to the exact ids already
        posted, so a message arriving in the gap between the peek and the commit rides along
        marked delivered without its own POST — narrow, and no worse than the race already
        inherent to any poll-then-mark design; upgrade to id-scoped commits if that gap matters.

        `conn_factory` (pooled callers, e.g. POOL.connection): each DB step uses its own
        short-lived connection so no pool slot is held across the webhook POSTs."""
        import contextlib
        cf = conn_factory if conn_factory is not None else (lambda: contextlib.nullcontext(conn))
        with cf() as cx, cx.cursor() as c:
            c.execute("""SELECT namespace, name, principal_id, webhook, webhook_secret, webhook_failures
                         FROM memnos_control.agent_sessions
                         WHERE webhook IS NOT NULL AND webhook_active=true
                           AND status != 'offline' AND expires_at > now() ORDER BY id""")
            sessions = c.fetchall()
        results = []
        for s in sessions:
            ns, name, pid, url = s["namespace"], s["name"], s["principal_id"], s["webhook"]
            try:
                with cf() as cx:
                    polled = Control.channel_poll(cx, ns, name, pid, peek=True, limit=batch)
                    inbox = Control.inbox_list(cx, ns, name, pid, status="pending",
                                               mark_read=False, limit=batch)["items"]
                if not polled["count"] and not inbox:
                    continue
                payload = {"session_name": name, "namespace": ns,
                           "channel_messages": polled["messages"], "inbox_items": inbox}
                post_fn(url, payload, s["webhook_secret"])      # network — no conn held when pooled
                with cf() as cx:   # delivery succeeded -- now commit: advance cursors, mark read
                    Control.channel_poll(cx, ns, name, pid, limit=batch)
                    Control.inbox_list(cx, ns, name, pid, status="pending", mark_read=True, limit=batch)
                with cf() as cx, cx.cursor() as c:
                    c.execute("UPDATE memnos_control.agent_sessions "
                              "SET webhook_failures=0 WHERE namespace=%s AND name=%s", (ns, name))
                results.append({"session_name": name, "delivered": polled["count"] + len(inbox)})
            except Exception as e:
                fails = s["webhook_failures"] + 1
                still_active = fails < max_failures
                with cf() as cx, cx.cursor() as c:
                    c.execute("UPDATE memnos_control.agent_sessions "
                              "SET webhook_failures=%s, webhook_active=%s WHERE namespace=%s AND name=%s",
                              (fails, still_active, ns, name))
                results.append({"session_name": name, "error": str(e)[:200],
                                "failures": fails, "active": still_active})
        return results

    @staticmethod
    def list_subscriptions(conn, principal_id):
        with conn.cursor() as c:
            c.execute("SELECT id, namespace, webhook, cursor, active, delivery_failures, "
                      "created_at, last_polled_at, last_delivery_at "
                      "FROM memnos_control.subscriptions WHERE principal_id=%s ORDER BY id", (principal_id,))
            return c.fetchall()

    @staticmethod
    def unsubscribe(conn, principal_id, subscription_id) -> bool:
        with conn.cursor() as c:
            c.execute("DELETE FROM memnos_control.subscriptions WHERE id=%s AND principal_id=%s",
                      (subscription_id, principal_id))
            return c.rowcount > 0

    # --- agent coordination leases (issue #26) --------------------------------

    @staticmethod
    def lease_acquire(conn, namespace, key, holder_id, principal_id, ttl_seconds=1200):
        """Atomic acquire. Returns {granted, holder_id, expires_at}.
        granted=True  → caller now holds the lease.
        granted=False → another unexpired holder has it; caller should back off."""
        with conn.cursor() as c:
            c.execute("""
                INSERT INTO memnos_control.leases(namespace,key,holder_id,principal_id,expires_at)
                VALUES (%s,%s,%s,%s, now() + (%s * interval '1 second'))
                ON CONFLICT (namespace,key) WHERE released_at IS NULL
                DO UPDATE SET
                    holder_id    = EXCLUDED.holder_id,
                    principal_id = EXCLUDED.principal_id,
                    acquired_at  = now(),
                    expires_at   = EXCLUDED.expires_at
                WHERE memnos_control.leases.expires_at <= now()
                RETURNING holder_id, expires_at
            """, (namespace, key, holder_id, principal_id, ttl_seconds))
            row = c.fetchone()
        if row:
            return {"granted": True, "holder_id": row["holder_id"],
                    "expires_at": row["expires_at"].isoformat()}
        # Lease is held and unexpired — read who holds it
        with conn.cursor() as c:
            c.execute("""
                SELECT holder_id, expires_at FROM memnos_control.leases
                WHERE namespace=%s AND key=%s AND released_at IS NULL AND expires_at > now()
            """, (namespace, key))
            cur = c.fetchone()
        if cur:
            return {"granted": False, "holder_id": cur["holder_id"],
                    "expires_at": cur["expires_at"].isoformat()}
        # Edge: expired between our two reads — tell caller to retry immediately
        return {"granted": False, "holder_id": None, "expires_at": None, "retry": True}

    @staticmethod
    def lease_heartbeat(conn, namespace, key, holder_id, ttl_seconds=1200):
        """Extend the expiry of a held lease. Returns {renewed, expires_at}."""
        with conn.cursor() as c:
            c.execute("""
                UPDATE memnos_control.leases
                SET expires_at = now() + (%s * interval '1 second')
                WHERE namespace=%s AND key=%s AND holder_id=%s
                  AND released_at IS NULL AND expires_at > now()
                RETURNING expires_at
            """, (ttl_seconds, namespace, key, holder_id))
            row = c.fetchone()
        if not row:
            return {"renewed": False}
        return {"renewed": True, "expires_at": row["expires_at"].isoformat()}

    @staticmethod
    def lease_release(conn, namespace, key, holder_id):
        """Release a held lease. Returns {released: bool}."""
        with conn.cursor() as c:
            c.execute("""
                UPDATE memnos_control.leases SET released_at = now()
                WHERE namespace=%s AND key=%s AND holder_id=%s AND released_at IS NULL
                RETURNING id
            """, (namespace, key, holder_id))
            row = c.fetchone()
        return {"released": bool(row)}

    @staticmethod
    def lease_who_holds(conn, namespace, key):
        """Return current unexpired holder info, or {held: False}."""
        with conn.cursor() as c:
            c.execute("""
                SELECT holder_id, acquired_at, expires_at FROM memnos_control.leases
                WHERE namespace=%s AND key=%s AND released_at IS NULL AND expires_at > now()
            """, (namespace, key))
            row = c.fetchone()
        if not row:
            return {"held": False, "holder_id": None}
        return {"held": True, "holder_id": row["holder_id"],
                "acquired_at": row["acquired_at"].isoformat(),
                "expires_at": row["expires_at"].isoformat()}

    @staticmethod
    def lease_list(conn, namespace):
        """List all active (unexpired, unreleased) leases in a namespace."""
        with conn.cursor() as c:
            c.execute("""
                SELECT key, holder_id, acquired_at, expires_at FROM memnos_control.leases
                WHERE namespace=%s AND released_at IS NULL AND expires_at > now()
                ORDER BY acquired_at
            """, (namespace,))
            rows = c.fetchall()
        return [{"key": r["key"], "holder_id": r["holder_id"],
                 "acquired_at": r["acquired_at"].isoformat(),
                 "expires_at": r["expires_at"].isoformat()} for r in rows]


    # --- named sessions + channel pub/sub (issue #231) ------------------------

    INTENTS = ("message", "status", "task", "review_request", "critique", "question",
               "answer", "handoff", "done")
    _NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")
    # does message m match subscription s? exact | `prefix*` | `*` (all but other sessions'
    # direct inboxes); a session never sees its own posts except in its own @inbox.
    # For global_topic channels (registered via /channel/registry or shared #topic channels),
    # matches across namespaces when the subscribing principal has read permission on m.namespace.
    _SUB_MATCH = """(
        m.namespace = s.namespace
        OR (
            m.channel = s.channel
            AND m.channel LIKE '#%%'
            AND m.channel <> '#general'
            AND EXISTS (
                SELECT 1 FROM memnos_control.channel_catalog cc
                WHERE cc.channel = m.channel AND cc.global_topic = true
            )
            AND (
                m.principal_id = s.principal_id
                OR EXISTS (
                    SELECT 1 FROM memnos_control.grants g
                    WHERE g.principal_id = s.principal_id AND g.can_read = true
                      AND (g.namespace = '*' OR g.namespace = m.namespace
                           OR (right(g.namespace, 2) = ':*'
                               AND starts_with(m.namespace, left(g.namespace, length(g.namespace) - 1))))
                )
            )
        )
    ) AND m.id > s.cursor AND (
        m.channel = s.channel
        OR (s.channel = '*' AND (m.channel NOT LIKE '@%%' OR m.channel = '@' || s.session_name))
        OR (s.channel <> '*' AND right(s.channel, 1) = '*'
            AND starts_with(m.channel, left(s.channel, length(s.channel) - 1))))
        AND (m.sender_session <> s.session_name OR m.channel = '@' || s.session_name)
        AND m.recalled_at IS NULL
        AND (NOT m.claimable OR m.claim_status = 'pending'
             OR (m.claim_status = 'claimed' AND m.claim_lease_until < now() AND m.claim_attempts < 3)
             OR (m.claimed_by = s.session_name AND m.claimed_by_ns = s.namespace))"""

    @staticmethod
    def _local_machine_info() -> tuple[str, str]:
        import socket
        host = socket.gethostname() or "unknown"
        mid = re.sub(r"-+", "-", re.sub(r"[^a-z0-9]+", "-", host.lower())).strip("-") or "unknown"
        return mid, host

    @staticmethod
    def is_local_process_alive(pid) -> bool:
        if not pid:
            return False
        try:
            p = int(pid)
            if p <= 1:
                return False
            if os.name == "nt":
                import ctypes
                kernel32 = ctypes.windll.kernel32
                handle = kernel32.OpenProcess(0x1000, False, p)
                if not handle:
                    return False
                try:
                    exit_code = ctypes.c_ulong()
                    if kernel32.GetExitCodeProcess(handle, ctypes.byref(exit_code)):
                        return exit_code.value == 259
                    return True
                finally:
                    kernel32.CloseHandle(handle)
            os.kill(p, 0)
            return True
        except ProcessLookupError:
            return False
        except PermissionError:
            return True
        except Exception:
            return False

    @staticmethod
    def reap_dead_local_sessions(conn, namespace=None) -> list[str]:
        """For sessions registered on THIS laptop (`machine_id` or `host` matches local machine)
        with a recorded `pid`, check `os.kill(pid, 0)`. If the OS process no longer exists,
        immediately mark the session `offline` and release any uncompleted tasks it claimed."""
        local_mid, local_host = Control._local_machine_info()
        reaped = []
        with conn.cursor() as c:
            c.execute(
                """SELECT id, namespace, name, pid, machine_id, host
                   FROM memnos_control.agent_sessions
                   WHERE status <> 'offline' AND expires_at > now() AND pid IS NOT NULL
                     AND (%s::text IS NULL OR namespace = %s)""",
                (namespace, namespace),
            )
            rows = c.fetchall()
            for r in rows:
                r_mid = (r.get("machine_id") or "").lower()
                r_host = (r.get("host") or "").lower()
                same_laptop = bool(
                    (r_mid and r_mid == local_mid)
                    or (r_host and r_host in (local_host.lower(), local_mid))
                )
                if same_laptop and not Control.is_local_process_alive(r["pid"]):
                    c.execute(
                        "UPDATE memnos_control.agent_sessions SET status='offline', expires_at=now() WHERE id=%s",
                        (r["id"],),
                    )
                    c.execute(
                        """UPDATE memnos_control.channel_messages
                           SET claim_status='pending', claimed_by=NULL, claimed_by_ns=NULL, claim_lease_until=NULL
                           WHERE claimable=true AND claim_status='claimed'
                             AND claimed_by=%s AND claimed_by_ns=%s""",
                        (r["name"], r["namespace"]),
                    )
                    reaped.append(f"{r['namespace']}/{r['name']}")
        return reaped

    @staticmethod
    def _slug(name, what="name"):
        n = str(name or "").strip().lstrip("@")
        if not Control._NAME_RE.match(n):
            raise ValueError(f"{what} must match [A-Za-z0-9][A-Za-z0-9._-]{{0,63}}")
        return n

    @staticmethod
    def _channel(ch, *, allow_wild=True):
        c = str(ch or "").strip()
        if c and c[0] not in "#@*" and not c.startswith("status:"):
            c = "#" + c
        ok = (re.fullmatch(r"[#@][A-Za-z0-9._-]{1,64}", c)
              or re.fullmatch(r"status:[A-Za-z0-9._-]{1,64}", c)
              or (allow_wild and re.fullmatch(r"\*|status:\*", c)))
        if not ok:
            raise ValueError(f"invalid channel {ch!r} (use #topic, @session, status:<session>"
                             + (", status:*, *" if allow_wild else "") + ")")
        return c

    WILDCARD_ADS = [
        {
            "channel": "status:*",
            "kind": "wildcard",
            "description": "All peer session status feeds in this namespace.",
            "what_you_get": "Every heartbeat task transition and status update (intent='status') across all active sessions.",
            "intents": ["status", "done"],
        },
        {
            "channel": "*",
            "kind": "wildcard",
            "description": "All topic (#...) and status (status:...) channels in this namespace.",
            "what_you_get": "Every broadcast/topic message and status update (excludes other sessions' private @<session> direct inboxes).",
            "intents": ["message", "status", "task", "review_request", "critique", "question", "answer", "handoff", "done"],
        },
    ]

    @staticmethod
    def _channel_kind(ch):
        if ch in ("*", "status:*"):
            return "wildcard"
        if ch.startswith("@"):
            return "direct"
        if ch.startswith("status:"):
            return "status"
        return "topic"

    @staticmethod
    def _default_channel_ad(ch, *, role="", harness="", owner_session=""):
        kind = Control._channel_kind(ch)
        if ch == "#general":
            return (kind, "Default namespace-wide broadcast channel for all sessions.",
                    "Broadcast announcements, shared context, questions, and cross-agent coordination updates.",
                    ["message", "status", "question", "answer", "handoff", "done"])
        if kind == "direct":
            n = ch[1:]
            who = f" (role={role}, harness={harness})" if role or harness else ""
            return (kind, f"Direct 1-to-1 inbox for session '{n}'{who}.",
                    f"Direct tasks, review requests, critiques, questions, handoffs, and replies addressed to @{n}.",
                    ["task", "review_request", "critique", "question", "answer", "handoff", "message"])
        if kind == "status":
            n = ch[len("status:"):]
            return (kind, f"Live heartbeat & task feed for session '{n}'.",
                    f"Automatic status transitions and current_task announcements whenever '{n}' updates its task.",
                    ["status", "done"])
        if kind == "wildcard":
            ad = next(a for a in Control.WILDCARD_ADS if a["channel"] == ch)
            return (kind, ad["description"], ad["what_you_get"], list(ad["intents"]))
        return (kind, f"Topic channel {ch} for multi-agent coordination.",
                f"Messages, review requests, critiques, tasks, and decisions published to {ch}.",
                ["message", "task", "review_request", "critique", "question", "answer", "handoff", "done"])

    @staticmethod
    def channel_advertise(conn, namespace, channel, principal_id, *, owner_session="", description="",
                          what_you_get="", intents=None, metadata=None):
        """Upsert a channel's catalog entry. Blank fields get defaults on first insert and are
        left untouched on later calls."""
        from psycopg.types.json import Jsonb
        ch = Control._channel(channel)
        owner = Control._slug(owner_session, "owner_session") if owner_session else ""
        kind, d_desc, d_wyg, d_int = Control._default_channel_ad(ch, owner_session=owner)
        intents = [str(i) for i in (intents or [])]
        bad = [i for i in intents if i not in Control.INTENTS]
        if bad:
            raise ValueError(f"unknown intents {bad}; use {', '.join(Control.INTENTS)}")
        Control._bound("description", description, 2000)
        Control._bound("what_you_get", what_you_get, 2000)
        Control._bound_meta(metadata)
        with conn.cursor() as c:
            if owner:
                Control._verify_session_owner(c, namespace, owner, principal_id, claim_if_missing=True)
            if ch.startswith(("@", "status:")):
                Control._verify_session_owner(c, namespace, ch.split(":", 1)[1] if ":" in ch else ch[1:], principal_id)
            c.execute("""
                INSERT INTO memnos_control.channel_catalog(namespace,channel,kind,description,what_you_get,
                    intents,owner_session,principal_id,metadata)
                VALUES (%s,%s,%s,%s,%s,%s,%s,%s,%s)
                ON CONFLICT (namespace,channel) DO UPDATE SET
                    description  = CASE WHEN %s <> '' THEN EXCLUDED.description  ELSE memnos_control.channel_catalog.description END,
                    what_you_get = CASE WHEN %s <> '' THEN EXCLUDED.what_you_get ELSE memnos_control.channel_catalog.what_you_get END,
                    intents      = CASE WHEN cardinality(%s::text[]) > 0 THEN EXCLUDED.intents ELSE memnos_control.channel_catalog.intents END,
                    owner_session= CASE WHEN %s <> '' THEN EXCLUDED.owner_session ELSE memnos_control.channel_catalog.owner_session END,
                    metadata     = CASE WHEN %s::jsonb <> '{}'::jsonb THEN EXCLUDED.metadata ELSE memnos_control.channel_catalog.metadata END,
                    updated_at   = now()
                RETURNING *
            """, (namespace, ch, kind, description or d_desc, what_you_get or d_wyg, intents or d_int,
                  owner, principal_id, Jsonb(metadata or {}),
                  description or "", what_you_get or "", intents, owner, Jsonb(metadata or {})))
            row = c.fetchone()
            c.execute("SELECT name FROM memnos_control.principals WHERE id=%s", (principal_id,))
            row["author"] = (c.fetchone() or {}).get("name")
        return Control._iso(row)

    @staticmethod
    def _ensure_catalog(c, namespace, channels, principal_id):
        for ch in channels:
            if ch in ("*", "status:*"):
                continue
            kind, d, w, i = Control._default_channel_ad(ch)
            c.execute("""INSERT INTO memnos_control.channel_catalog(namespace,channel,kind,description,
                             what_you_get,intents,principal_id)
                         VALUES (%s,%s,%s,%s,%s,%s,%s) ON CONFLICT DO NOTHING""",
                      (namespace, ch, kind, d, w, i, principal_id))

    @staticmethod
    def discover(conn, namespace):
        return {"namespace": namespace, "active_sessions": Control.session_list(conn, namespace),
                "channels": Control.channel_list(conn, namespace),
                "wildcard_subscriptions": Control.WILDCARD_ADS}

    @staticmethod
    def _sub_rows(c, namespace, session, principal_id, channels, from_beginning=False, new_from_beginning=False):
        insert_zero = bool(from_beginning or new_from_beginning)
        for ch in channels:
            c.execute("""
                INSERT INTO memnos_control.channel_subscriptions(namespace,session_name,principal_id,channel,cursor)
                VALUES (%s,%s,%s,%s, CASE WHEN %s THEN 0 ELSE
                    (SELECT COALESCE(MAX(id),0) FROM memnos_control.channel_messages WHERE namespace=%s) END)
                ON CONFLICT (namespace,session_name,channel) DO UPDATE
                    SET cursor = CASE WHEN %s THEN 0 ELSE memnos_control.channel_subscriptions.cursor END
                    WHERE memnos_control.channel_subscriptions.principal_id = EXCLUDED.principal_id
            """, (namespace, session, principal_id, ch, insert_zero, namespace, from_beginning))

    @staticmethod
    def _verify_session_owner(c, namespace, session_name, principal_id, *, claim_if_missing=False):
        """Session names (and their @direct channel / agent_inbox) belong to the registering
        principal until explicitly unregistered (status='offline') or reaped by channel_cleanup;
        heartbeat expiry alone does NOT release them. Raises SessionConflict if owned by another."""
        c.execute("SELECT principal_id, status FROM memnos_control.agent_sessions "
                  "WHERE namespace=%s AND name=%s", (namespace, session_name))
        row = c.fetchone()
        if row and row["principal_id"] != principal_id and row["status"] != "offline":
            raise SessionConflict(f"session '{session_name}' is owned by another principal")
        if claim_if_missing and (not row or (row["principal_id"] != principal_id)):
            # placeholder claim: owned but inactive (expires_at=now) until a real register
            c.execute("""INSERT INTO memnos_control.agent_sessions(namespace,name,principal_id,expires_at)
                         VALUES (%s,%s,%s,now())
                         ON CONFLICT (namespace,name) DO UPDATE SET principal_id=EXCLUDED.principal_id,
                             status='active', expires_at=now(), registered_at=now(), last_heartbeat_at=now()
                         WHERE memnos_control.agent_sessions.status='offline'""",
                      (namespace, session_name, principal_id))
            c.execute("""DELETE FROM memnos_control.channel_subscriptions
                         WHERE namespace=%s AND session_name=%s AND principal_id<>%s""",
                      (namespace, session_name, principal_id))
        return row

    @staticmethod
    def _bound(what, val, n):
        if len(str(val or "")) > n:
            raise ValueError(f"{what} too long (max {n} chars)")
        return val

    @staticmethod
    def _bound_meta(metadata):
        if len(json.dumps(metadata or {})) > 65536:
            raise ValueError("metadata too large (max 65536 bytes)")

    @staticmethod
    def _bound_channels(channels):
        if len(channels or []) > 50:
            raise ValueError("too many channels (max 50)")

    @staticmethod
    def _iso(row):
        return {k: (v.isoformat() if hasattr(v, "isoformat") else v) for k, v in row.items()}

    _UNSET = object()   # sentinel: "caller didn't mention this field, leave it as-is"

    @staticmethod
    def session_register(conn, namespace, name, principal_id, *, harness="", model="", role="",
                         host="", cwd="", status="active", current_task="", metadata=None,
                         channels=None, channel_ads=None, ttl_seconds=1800, webhook=_UNSET,
                         machine_id="", pid=None, tty="", run_state="idle"):
        """Upsert a named session. A different principal may not take over a non-offline name,
        even after heartbeat expiry (raises SessionConflict); only unregister/channel_cleanup frees it."""
        import secrets as _secrets
        from psycopg.types.json import Jsonb
        name = Control._slug(name, "session name")
        Control._bound_channels(channels)
        meta = dict(metadata or {})
        Control._bound_meta(meta)
        if not machine_id and isinstance(meta.get("machine_id"), str):
            machine_id = meta["machine_id"]
        if pid is None and meta.get("pid") is not None:
            try:
                pid = int(meta["pid"])
            except Exception:
                pid = None
        if not tty and isinstance(meta.get("tty"), str):
            tty = meta["tty"]
        # Human-readable auto-naming disambiguation: if auto_named=True and another live terminal
        # (different pid or tty) already holds `name`, append -2, -3, ... so two terminals in the
        # same project get clean names (`claude-memnos`, `claude-memnos-2`) without colliding.
        if meta.get("auto_named"):
            Control.reap_dead_local_sessions(conn, namespace)
            base_name = name[:56]
            with conn.cursor() as c:
                for idx in range(1, 20):
                    cand = base_name if idx == 1 else f"{base_name}-{idx}"
                    c.execute(
                        """SELECT principal_id, status, expires_at > now() AS live, pid, tty
                           FROM memnos_control.agent_sessions
                           WHERE namespace=%s AND name=%s""",
                        (namespace, cand),
                    )
                    existing = c.fetchone()
                    if not existing or existing["status"] == "offline":
                        name = cand
                        break
                    if existing["principal_id"] == principal_id:
                        same_proc = (
                            (pid and existing.get("pid") == int(pid))
                            or (tty and existing.get("tty") == tty)
                            or not existing.get("live")
                        )
                        if same_proc:
                            name = cand
                            break
        explicit_chans = [f"@{name}"] + [Control._channel(x) for x in (channels or [])]
        touch_webhook = webhook is not Control._UNSET
        wh = webhook if touch_webhook else None
        webhook_secret = _secrets.token_hex(32) if wh else None
        webhook_set_sql = ("webhook=EXCLUDED.webhook, webhook_failures=0, webhook_active=true, "
                            "webhook_secret=EXCLUDED.webhook_secret") if touch_webhook else (
                            "webhook=memnos_control.agent_sessions.webhook, "
                            "webhook_secret=memnos_control.agent_sessions.webhook_secret")
        with conn.cursor() as c:
            c.execute(f"""
                INSERT INTO memnos_control.agent_sessions(namespace,name,principal_id,harness,model,role,
                    host,cwd,status,current_task,metadata,expires_at,webhook,webhook_secret,
                    machine_id,pid,tty,run_state)
                VALUES (%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s, now() + (%s * interval '1 second'), %s, %s,
                        %s,%s,%s,%s)
                ON CONFLICT (namespace,name) DO UPDATE SET
                    principal_id=EXCLUDED.principal_id, harness=EXCLUDED.harness, model=EXCLUDED.model,
                    role=EXCLUDED.role, host=EXCLUDED.host, cwd=EXCLUDED.cwd, status=EXCLUDED.status,
                    current_task=EXCLUDED.current_task, metadata=EXCLUDED.metadata,
                    registered_at=now(), last_heartbeat_at=now(), expires_at=EXCLUDED.expires_at,
                    machine_id=CASE WHEN EXCLUDED.machine_id <> '' THEN EXCLUDED.machine_id ELSE memnos_control.agent_sessions.machine_id END,
                    pid=COALESCE(EXCLUDED.pid, memnos_control.agent_sessions.pid),
                    tty=CASE WHEN EXCLUDED.tty <> '' THEN EXCLUDED.tty ELSE memnos_control.agent_sessions.tty END,
                    run_state=COALESCE(EXCLUDED.run_state, memnos_control.agent_sessions.run_state),
                    {webhook_set_sql}
                WHERE memnos_control.agent_sessions.principal_id = EXCLUDED.principal_id
                   OR memnos_control.agent_sessions.status = 'offline'
                RETURNING *
            """, (namespace, name, principal_id, harness, model, role, host, cwd, status,
                  current_task, Jsonb(meta), max(1, int(ttl_seconds)), wh, webhook_secret,
                  str(machine_id or ""), int(pid) if pid is not None else None, str(tty or ""), str(run_state or "idle")))
            row = c.fetchone()
            if not row:
                raise SessionConflict(f"session name '{name}' is held by another principal")
            # takeover: the previous owner's subscriptions (and cursors) don't carry over
            c.execute("""DELETE FROM memnos_control.channel_subscriptions
                         WHERE namespace=%s AND session_name=%s AND principal_id<>%s""",
                      (namespace, name, principal_id))
            Control._sub_rows(c, namespace, name, principal_id, explicit_chans, new_from_beginning=True)
            Control._sub_rows(c, namespace, name, principal_id, ["#general"])
            c.execute("""SELECT channel FROM memnos_control.channel_subscriptions
                         WHERE namespace=%s AND session_name=%s ORDER BY channel""", (namespace, name))
            subs = [r["channel"] for r in c.fetchall()]
        out = Control._iso(row)
        out["subscribed_channels"] = subs
        ads = {k if k in ("*", "status:*") else Control._channel(k): v for k, v in (channel_ads or {}).items()}
        Control.channel_advertise(conn, namespace, f"@{name}", principal_id, owner_session=name,
                                  description=Control._default_channel_ad(f"@{name}", role=role, harness=harness)[1])
        Control.channel_advertise(conn, namespace, f"status:{name}", principal_id, owner_session=name)
        Control.channel_advertise(conn, namespace, "#general", principal_id)
        for ch in dict.fromkeys(Control._channel(x) for x in (channels or [])):
            ad = ads.get(ch)
            ad = {"description": ad} if isinstance(ad, str) else (ad or {})
            Control.channel_advertise(conn, namespace, ch, principal_id, owner_session=name,
                                      description=ad.get("description", ""),
                                      what_you_get=ad.get("what_you_get", ""), intents=ad.get("intents"))
        out["direct_channel"] = f"@{name}"
        out["status_channel"] = f"status:{name}"
        out["peers"] = [x for x in Control.session_list(conn, namespace) if x["name"] != name]
        out["available_channels"] = Control.channel_list(conn, namespace)
        return out

    @staticmethod
    def session_heartbeat(conn, namespace, name, principal_id, *, status=None, current_task=None,
                          metadata=None, ttl_seconds=1800, publish_status=True,
                          machine_id=None, pid=None, tty=None, run_state=None):
        """Refresh liveness; returns the session dict, or None if not registered to this principal."""
        from psycopg.types.json import Jsonb
        name = Control._slug(name, "session name")
        with conn.cursor() as c:
            c.execute("""SELECT current_task FROM memnos_control.agent_sessions
                         WHERE namespace=%s AND name=%s AND principal_id=%s""",
                      (namespace, name, principal_id))
            prev = c.fetchone()
            if not prev:
                return None
            c.execute("""
                UPDATE memnos_control.agent_sessions SET
                    last_heartbeat_at=now(), expires_at=now() + (%s * interval '1 second'),
                    status=COALESCE(%s, status), current_task=COALESCE(%s, current_task),
                    metadata=COALESCE(%s, metadata),
                    machine_id=COALESCE(%s, machine_id),
                    pid=COALESCE(%s, pid),
                    tty=COALESCE(%s, tty),
                    run_state=COALESCE(%s, run_state)
                WHERE namespace=%s AND name=%s AND principal_id=%s RETURNING *
            """, (max(1, int(ttl_seconds)), status, current_task,
                  Jsonb(metadata) if metadata is not None else None,
                  machine_id, int(pid) if pid is not None else None, tty, run_state,
                  namespace, name, principal_id))
            row = c.fetchone()
            # Extend lease on any tasks currently claimed by this live session
            c.execute(
                """UPDATE memnos_control.channel_messages
                   SET claim_lease_until = GREATEST(claim_lease_until, now() + interval '15 minutes')
                   WHERE claimable=true AND claim_status='claimed' AND claimed_by=%s AND claimed_by_ns=%s""",
                (name, namespace),
            )
        if publish_status and current_task and current_task != prev["current_task"]:
            Control.channel_publish(conn, namespace, f"status:{name}", name, principal_id,
                                    current_task, intent="status", metadata={"status": row["status"]})
        return Control._iso(row)

    @staticmethod
    def session_list(conn, namespace, *, include_expired=False, role=None, harness=None):
        Control.reap_dead_local_sessions(conn, namespace)
        local_mid, local_host = Control._local_machine_info()
        with conn.cursor() as c:
            c.execute(f"""
                SELECT a.*, p.name AS author, (a.expires_at > now() AND a.status <> 'offline') AS active,
                  COALESCE((SELECT array_agg(s.channel ORDER BY s.channel)
                            FROM memnos_control.channel_subscriptions s
                            WHERE s.namespace=a.namespace AND s.session_name=a.name), '{{}}') AS channels,
                  (SELECT count(DISTINCT m.id) FROM memnos_control.channel_subscriptions s
                   JOIN memnos_control.channel_messages m ON {Control._SUB_MATCH}
                   WHERE s.namespace=a.namespace AND s.session_name=a.name) AS unread
                FROM memnos_control.agent_sessions a
                JOIN memnos_control.principals p ON p.id = a.principal_id
                WHERE a.namespace=%s
                  AND (%s OR (a.expires_at > now() AND a.status <> 'offline'))
                  AND (%s::text IS NULL OR a.role=%s) AND (%s::text IS NULL OR a.harness=%s)
                ORDER BY a.name
            """, (namespace, include_expired, role, role, harness, harness))
            out = []
            for r in c.fetchall():
                row = Control._iso(r)
                row.pop("webhook_secret", None)   # never expose another session's signing secret
                # the URL itself may embed a bearer token/query secret -- peers only need to know
                # push is configured, not where it points
                row["has_webhook"] = bool(row.pop("webhook", None))
                r_mid = (row.get("machine_id") or "").lower()
                r_host = (row.get("host") or "").lower()
                same_laptop = bool(
                    (r_mid and r_mid == local_mid)
                    or (r_host and r_host in (local_host.lower(), local_mid))
                )
                row["same_laptop"] = same_laptop
                row["pid_alive"] = (Control.is_local_process_alive(row.get("pid"))
                                    if (same_laptop and row.get("pid")) else None)
                out.append({**row, "direct_channel": f"@{r['name']}", "status_channel": f"status:{r['name']}"})
            return out

    @staticmethod
    def session_unregister(conn, namespace, name, principal_id):
        name = Control._slug(name, "session name")
        with conn.cursor() as c:
            c.execute("""UPDATE memnos_control.agent_sessions SET status='offline', expires_at=now()
                         WHERE namespace=%s AND name=%s AND principal_id=%s RETURNING id""",
                      (namespace, name, principal_id))
            unreg = bool(c.fetchone())
            if unreg:
                c.execute(
                    """UPDATE memnos_control.channel_messages
                       SET claim_status='pending', claimed_by=NULL, claimed_by_ns=NULL, claim_lease_until=NULL
                       WHERE claimable=true AND claim_status='claimed'
                         AND claimed_by=%s AND claimed_by_ns=%s""",
                    (name, namespace),
                )
            return {"unregistered": unreg}

    @staticmethod
    def channel_subscribe(conn, namespace, session_name, principal_id, channels, *,
                          from_beginning=False, description="", what_you_get=""):
        session = Control._slug(session_name, "session name")
        chans = [Control._channel(x) for x in (channels or [])]
        if not chans:
            raise ValueError("channels required")
        Control._bound_channels(chans)
        Control._bound("description", description, 2000)
        Control._bound("what_you_get", what_you_get, 2000)
        for ch in chans:
            if ch.startswith("@") and ch != f"@{session}":
                raise ValueError(f"session '{session}' cannot subscribe to another session's direct channel '{ch}'")
        with conn.cursor() as c:
            Control._verify_session_owner(c, namespace, session, principal_id, claim_if_missing=True)
            Control._sub_rows(c, namespace, session, principal_id, chans, from_beginning)
            Control._ensure_catalog(c, namespace, chans, principal_id)
            c.execute("""SELECT channel FROM memnos_control.channel_subscriptions
                         WHERE namespace=%s AND session_name=%s AND principal_id=%s ORDER BY channel""",
                      (namespace, session, principal_id))
            res = {"session_name": session, "subscribed_channels": [r["channel"] for r in c.fetchall()]}
        if description or what_you_get:
            for ch in chans:
                if ch not in ("*", "status:*"):
                    Control.channel_advertise(conn, namespace, ch, principal_id,
                                              description=description, what_you_get=what_you_get)
        return res

    @staticmethod
    def channel_unsubscribe(conn, namespace, session_name, principal_id, channels):
        session = Control._slug(session_name, "session name")
        Control._bound_channels(channels)
        chans = [Control._channel(x) for x in (channels or [])]
        with conn.cursor() as c:
            c.execute("""DELETE FROM memnos_control.channel_subscriptions
                         WHERE namespace=%s AND session_name=%s AND principal_id=%s AND channel = ANY(%s)""",
                      (namespace, session, principal_id, chans))
            return {"session_name": session, "unsubscribed": c.rowcount}

    @staticmethod
    def channel_publish(conn, namespace, channel, sender_session, principal_id, content, *,
                        intent="message", metadata=None, description="", what_you_get="",
                        claimable=False):
        from psycopg.types.json import Jsonb
        channel = Control._channel(channel, allow_wild=False)
        sender = Control._slug(sender_session, "sender_session")
        if not str(content or "").strip():
            raise ValueError("content required")
        if intent not in Control.INTENTS:
            raise ValueError(f"intent must be one of {', '.join(Control.INTENTS)}")
        Control._bound_meta(metadata)
        Control._bound("description", description, 2000)
        Control._bound("what_you_get", what_you_get, 2000)
        if channel.startswith("status:") and channel != f"status:{sender}":
            raise ValueError(f"session '{sender}' cannot publish to another session's status channel '{channel}'")
        is_claimable = bool(claimable)
        claim_st = "pending" if is_claimable else "none"
        with conn.cursor() as c:
            Control._verify_session_owner(c, namespace, sender, principal_id, claim_if_missing=True)
            Control._ensure_catalog(c, namespace, [channel], principal_id)
            c.execute("""
                INSERT INTO memnos_control.channel_messages(namespace,channel,sender_session,principal_id,
                                                            intent,content,metadata,claimable,claim_status)
                VALUES (%s,%s,%s,%s,%s,%s,%s,%s,%s) RETURNING id, created_at
            """, (namespace, channel, sender, principal_id, intent, content, Jsonb(metadata or {}),
                  is_claimable, claim_st))
            m = c.fetchone()
            # publishing is proof of life: slide a live session's expiry forward
            c.execute("""UPDATE memnos_control.agent_sessions SET last_heartbeat_at=now(),
                             expires_at = GREATEST(expires_at, now() + interval '30 minutes')
                         WHERE namespace=%s AND name=%s AND principal_id=%s
                           AND status <> 'offline' AND expires_at > now()""",
                      (namespace, sender, principal_id))
            c.execute("SELECT pg_notify('memnos_channel', %s)", (namespace,))
            # If this is a global topic channel, also wake listeners waiting in other namespaces
            if channel.startswith("#") and channel != "#general":
                c.execute(
                    """SELECT DISTINCT s.namespace FROM memnos_control.channel_subscriptions s
                       WHERE s.channel=%s AND s.namespace <> %s
                         AND EXISTS (SELECT 1 FROM memnos_control.channel_catalog cc
                                     WHERE cc.channel=%s AND cc.global_topic=true)""",
                    (channel, namespace, channel),
                )
                for r_ns in c.fetchall():
                    c.execute("SELECT pg_notify('memnos_channel', %s)", (r_ns["namespace"],))
            c.execute("SELECT name FROM memnos_control.principals WHERE id=%s", (principal_id,))
            author = (c.fetchone() or {}).get("name")
        if description or what_you_get:
            Control.channel_advertise(conn, namespace, channel, principal_id,
                                      description=description, what_you_get=what_you_get)
        return {"id": m["id"], "namespace": namespace, "channel": channel, "sender_session": sender,
                "author": author, "intent": intent, "content": content, "metadata": metadata or {},
                "claimable": is_claimable, "claim_status": claim_st,
                "created_at": m["created_at"].isoformat()}

    @staticmethod
    def resolve_session_for_cwd(conn, namespace, host, cwd):
        """Most recently heartbeating live session registered from this (host, cwd), or None."""
        with conn.cursor() as c:
            c.execute("""SELECT name FROM memnos_control.agent_sessions
                         WHERE namespace=%s AND host=%s AND cwd=%s AND status != 'offline'
                           AND expires_at > now() ORDER BY last_heartbeat_at DESC LIMIT 1""",
                      (namespace, host, cwd))
            row = c.fetchone()
        return row["name"] if row else None

    @staticmethod
    def channel_poll(conn, namespace, session_name, principal_id, *, channel=None, peek=False, limit=50):
        """Unread messages for a session's subscriptions (own subs only). An explicit `channel`
        the session isn't subscribed to is auto-subscribed from the beginning. peek=True never
        advances cursors. For `claimable=True` task messages, atomically claims the task on
        delivery (`FOR UPDATE SKIP LOCKED` / conditional UPDATE) so no two sessions ever
        duplicate the same job."""
        session = Control._slug(session_name, "session name")
        limit = max(1, min(int(limit), 500))
        ch = Control._channel(channel) if channel else None
        args = [namespace, session, principal_id]
        if ch and ch.startswith("@") and ch != f"@{session}":
            raise ValueError(f"session '{session}' cannot poll another session's direct channel '{ch}'")
        with conn.cursor() as c:
            try:
                Control._verify_session_owner(c, namespace, session, principal_id)
            except SessionConflict:
                return {"session_name": session, "messages": [], "count": 0}
            target_ch = ch or f"@{session}"
            c.execute("""SELECT 1 FROM memnos_control.channel_subscriptions
                         WHERE namespace=%s AND session_name=%s AND principal_id=%s AND channel=%s""",
                      args + [target_ch])
            if not c.fetchone():
                Control._sub_rows(c, namespace, session, principal_id, [target_ch], from_beginning=True)
            c.execute(f"""
                SELECT s.id AS sub_id, m.id, m.namespace AS origin_namespace, m.channel,
                       m.sender_session, m.intent, m.content, m.metadata, m.created_at,
                       m.claimable, m.claim_status, m.claimed_by, m.claimed_by_ns,
                       p.name AS author
                FROM memnos_control.channel_subscriptions s
                JOIN memnos_control.channel_messages m ON {Control._SUB_MATCH}
                LEFT JOIN memnos_control.principals p ON p.id = m.principal_id
                WHERE s.namespace=%s AND s.session_name=%s AND s.principal_id=%s
                  {"AND s.channel=%s" if ch else ""}
                ORDER BY m.id LIMIT %s
            """, args + ([ch] if ch else []) + [limit])
            rows = c.fetchall()
            delivered_rows = []
            if not peek:
                top = {}
                for r in rows:
                    top[r["sub_id"]] = max(top.get(r["sub_id"], 0), r["id"])
                    if r.get("claimable"):
                        c.execute(
                            """UPDATE memnos_control.channel_messages
                               SET claim_status = 'claimed',
                                   claimed_by = %s,
                                   claimed_by_ns = %s,
                                   claimed_at = now(),
                                   claim_lease_until = now() + interval '15 minutes',
                                   claim_attempts = claim_attempts + 1
                               WHERE id = %s
                                 AND claimable = true
                                 AND (
                                     claim_status = 'pending'
                                     OR (claim_status = 'claimed' AND claim_lease_until < now() AND claim_attempts < 3)
                                     OR (claimed_by = %s AND claimed_by_ns = %s)
                                 )
                               RETURNING claim_status, claimed_by, claimed_by_ns, claim_attempts""",
                            (session, namespace, r["id"], session, namespace),
                        )
                        claimed = c.fetchone()
                        if not claimed:
                            continue
                        r = {**r, **claimed}
                    delivered_rows.append(r)
                for sid, mx in top.items():
                    c.execute("""UPDATE memnos_control.channel_subscriptions
                                 SET cursor=%s, last_polled_at=now() WHERE id=%s""", (mx, sid))
            else:
                delivered_rows = rows
        seen, msgs = set(), []
        for r in delivered_rows:   # a message matching two overlapping subs (e.g. #x and *) is returned once
            if r["id"] not in seen:
                seen.add(r["id"])
                msgs.append(Control._iso({k: v for k, v in r.items() if k != "sub_id"}))
        with conn.cursor() as c:
            c.execute("""SELECT channel FROM memnos_control.channel_subscriptions
                         WHERE namespace=%s AND session_name=%s AND principal_id=%s AND channel LIKE '#%%'
                         ORDER BY channel""", (namespace, session, principal_id))
            topics = [r["channel"] for r in c.fetchall()]
        return {"session_name": session, "channels": topics, "messages": msgs, "count": len(msgs)}

    @staticmethod
    def channel_advance(conn, namespace, session_name, principal_id, upto_id):
        """Move a session's cursors without delivering or claiming anything (peek-only
        observers). Clamped to the newest existing message id so a bogus value cannot mute it."""
        session = Control._slug(session_name, "session name")
        with conn.cursor() as c:
            c.execute("""UPDATE memnos_control.channel_subscriptions
                         SET cursor = GREATEST(cursor, LEAST(%s::bigint,
                                 (SELECT COALESCE(MAX(id),0) FROM memnos_control.channel_messages))),
                             last_polled_at = now()
                         WHERE namespace=%s AND session_name=%s AND principal_id=%s""",
                      (int(upto_id), namespace, session, principal_id))

    @staticmethod
    def channel_ack(conn, namespace, session_name, principal_id, message_id, *,
                    action="done", resolution=""):
        """Acknowledge completion (or release) of a claimed channel task message."""
        session = Control._slug(session_name, "session name")
        if action not in ("done", "acted", "release"):
            raise ValueError("action must be 'done', 'acted', or 'release'")
        Control._bound("resolution", resolution, 4000)
        with conn.cursor() as c:
            Control._verify_session_owner(c, namespace, session, principal_id)
            if action == "release":
                c.execute(
                    """UPDATE memnos_control.channel_messages
                       SET claim_status='pending', claimed_by=NULL, claimed_by_ns=NULL,
                           claim_lease_until=NULL, resolution=%s
                       WHERE id=%s AND claimable=true AND claimed_by=%s
                       RETURNING id, channel, claim_status""",
                    (resolution or "", int(message_id), session),
                )
            else:
                c.execute(
                    """UPDATE memnos_control.channel_messages
                       SET claim_status='done', claim_lease_until=NULL, resolution=%s
                       WHERE id=%s AND claimable=true AND (claimed_by=%s OR claimed_by IS NULL)
                       RETURNING id, channel, claim_status, resolution""",
                    (resolution or "", int(message_id), session),
                )
            row = c.fetchone()
            if not row:
                raise ValueError(f"claimable message #{message_id} not found or claimed by another session")
        return {"ok": True, "id": row["id"], "channel": row["channel"],
                "claim_status": row["claim_status"], "resolution": resolution or ""}

    @staticmethod
    def _edit_distance_1_or_2(a: str, b: str) -> int:
        if a == b:
            return 0
        if abs(len(a) - len(b)) > 2:
            return 99
        dp = list(range(len(b) + 1))
        for i, ca in enumerate(a, 1):
            new_dp = [i]
            for j, cb in enumerate(b, 1):
                cost = 0 if ca == cb else 1
                new_dp.append(min(new_dp[-1] + 1, dp[j] + 1, dp[j - 1] + cost))
            dp = new_dp
        return dp[-1]

    @staticmethod
    def channel_registry(conn, namespace, topic, session_name, principal_id, *,
                         description="", what_you_get="", task=None, from_beginning=False,
                         harness="", role="", host="", cwd="", machine_id="", pid=None, tty=""):
        """Unified `/memnos registry <topic>` entry point:
        1. Ensures `session_name` is registered and active in `namespace`.
        2. Checks across all namespaces readable by `principal_id` whether `#<topic>` already exists.
           - If it exists: marks it `global_topic=true` across namespaces and subscribes `session_name`.
           - If it does not exist: creates `#<topic>` with `global_topic=true` and subscribes `session_name`.
        3. Optionally publishes a competing-consumer `claimable=True` task to `#<topic>`.
        """
        raw_topic = str(topic or "").strip()
        if raw_topic and not re.fullmatch(r"#?[A-Za-z0-9._-]{1,64}", raw_topic):
            slug = re.sub(r"[^A-Za-z0-9._-]+", "-", raw_topic.lstrip("#").lower()).strip("-")[:60]
            if slug:
                if not description:
                    description = f"Topic channel: {raw_topic}"
                topic = "#" + slug
        ch = Control._channel(topic, allow_wild=False)
        if not ch.startswith("#"):
            raise ValueError("registry topic must be a #topic channel (not @direct or status:)")
        session = Control._slug(session_name, "session name")
        readable = set(Control.readable_namespaces(conn, principal_id) or [namespace])
        readable.add(namespace)
        readable_list = sorted(readable)

        # Ensure the session is registered and heartbeated
        Control.session_register(
            conn, namespace, session, principal_id,
            harness=harness, role=role, host=host, cwd=cwd,
            machine_id=machine_id, pid=pid, tty=tty,
        )

        with conn.cursor() as c:
            c.execute(
                """SELECT DISTINCT channel, namespace FROM memnos_control.channel_catalog
                   WHERE channel LIKE '#%%' AND namespace = ANY(%s)
                   UNION
                   SELECT DISTINCT channel, namespace FROM memnos_control.channel_messages
                   WHERE channel LIKE '#%%' AND namespace = ANY(%s)""",
                (readable_list, readable_list),
            )
            existing_rows = c.fetchall()

        existing_chans = {r["channel"] for r in existing_rows}
        existed = ch in existing_chans
        similar = []
        if not existed:
            for ech in sorted(existing_chans):
                if ech != "#general" and 1 <= Control._edit_distance_1_or_2(ch.lower(), ech.lower()) <= 2:
                    similar.append(ech)

        # Advertise in current namespace and mark global_topic=true across all catalog entries for ch
        Control.channel_advertise(
            conn, namespace, ch, principal_id,
            owner_session=session, description=description, what_you_get=what_you_get,
        )
        with conn.cursor() as c:
            c.execute(
                "UPDATE memnos_control.channel_catalog SET global_topic = true WHERE channel = %s AND namespace = ANY(%s)",
                (ch, readable_list),
            )
            # Subscribe session_name to ch. If from_beginning is False and existing messages exist,
            # set cursor to global max(id) only on first subscription; if existed and joining to collaborate,
            # keep existing cursor or start from recent.
            c.execute(
                """SELECT cursor FROM memnos_control.channel_subscriptions
                   WHERE namespace=%s AND session_name=%s AND channel=%s""",
                (namespace, session, ch),
            )
            sub_row = c.fetchone()
            if not sub_row:
                c.execute(
                    """INSERT INTO memnos_control.channel_subscriptions(namespace, session_name, principal_id, channel, cursor)
                       VALUES (%s, %s, %s, %s, CASE WHEN %s THEN 0 ELSE
                           COALESCE((SELECT MAX(id) FROM memnos_control.channel_messages
                                     WHERE channel=%s AND namespace = ANY(%s) AND NOT claimable), 0) END)
                       ON CONFLICT (namespace, session_name, channel) DO NOTHING""",
                    (namespace, session, principal_id, ch, bool(from_beginning), ch, readable_list),
                )
            elif from_beginning:
                c.execute(
                    """UPDATE memnos_control.channel_subscriptions SET cursor=0
                       WHERE namespace=%s AND session_name=%s AND channel=%s""",
                    (namespace, session, ch),
                )
            c.execute(
                """SELECT DISTINCT s.session_name, s.namespace, a.harness, a.host, a.tty, a.pid,
                          (a.expires_at > now() AND a.status <> 'offline') AS active
                   FROM memnos_control.channel_subscriptions s
                   LEFT JOIN memnos_control.agent_sessions a
                     ON a.namespace = s.namespace AND a.name = s.session_name
                   WHERE s.channel = %s AND s.namespace = ANY(%s)
                   ORDER BY s.session_name""",
                (ch, readable_list),
            )
            subscribers = [dict(r) for r in c.fetchall()]

        published_task = None
        if task and str(task).strip():
            published_task = Control.channel_publish(
                conn, namespace, ch, session, principal_id, str(task).strip(),
                intent="task", claimable=True,
            )

        return {
            "channel": ch,
            "action": "subscribed_existing" if existed else "created_and_subscribed",
            "existed": existed,
            "global_topic": True,
            "namespace": namespace,
            "session_name": session,
            "subscribers": subscribers,
            "similar_channels": similar,
            "published_task": published_task,
        }

    @staticmethod
    def channel_list(conn, namespace):
        with conn.cursor() as c:
            c.execute("""
                SELECT u.ch AS channel, cc.kind, cc.description, cc.what_you_get, cc.intents,
                       COALESCE(cc.owner_session,'') AS owner_session,
                       COALESCE(mc.n,0) AS message_count, mc.last_at AS last_message_at,
                       COALESCE(sc.subs, '{}') AS subscribers, COALESCE(mc.pubs, '{}') AS publishers
                FROM (SELECT channel AS ch FROM memnos_control.channel_catalog WHERE namespace=%s
                      UNION SELECT channel FROM memnos_control.channel_messages WHERE namespace=%s
                      UNION SELECT channel FROM memnos_control.channel_subscriptions WHERE namespace=%s) u
                LEFT JOIN memnos_control.channel_catalog cc ON cc.namespace=%s AND cc.channel=u.ch
                LEFT JOIN (SELECT channel, count(*) n, max(created_at) last_at,
                                  array_agg(DISTINCT sender_session ORDER BY sender_session) pubs
                           FROM memnos_control.channel_messages WHERE namespace=%s GROUP BY channel) mc
                       ON mc.channel = u.ch
                LEFT JOIN (SELECT channel, array_agg(session_name ORDER BY session_name) subs
                           FROM memnos_control.channel_subscriptions WHERE namespace=%s GROUP BY channel) sc
                       ON sc.channel = u.ch
                WHERE u.ch NOT IN ('*', 'status:*')
                ORDER BY u.ch
            """, (namespace,) * 6)
            rows = c.fetchall()
        out = []
        for r in rows:
            r = Control._iso(r)
            kind, d, w, i = Control._default_channel_ad(r["channel"], owner_session=r["owner_session"])
            r["kind"] = r["kind"] or kind
            r["description"] = r["description"] or d
            r["what_you_get"] = r["what_you_get"] or w
            r["intents"] = r["intents"] or i
            out.append(r)
        return out

    # --- email-style agent inbox queue (issue #231) ---------------------------

    _PRIORITIES = ("urgent", "high", "normal", "low")
    _INBOX_LIVE = ("pending", "read", "in_progress")

    @staticmethod
    def _inbox_foreign(c, namespace, to_s, principal_id):
        """True if to_s's inbox is not this principal's: the session is registered to another
        principal (even if heartbeat-expired, unless offline), or it is unregistered but already
        holds items from another principal (blocked until its owner registers it)."""
        c.execute("""SELECT principal_id, status FROM memnos_control.agent_sessions
                     WHERE namespace=%s AND name=%s""", (namespace, to_s))
        row = c.fetchone()
        if row and row["status"] != "offline":
            return row["principal_id"] != principal_id
        if row and row["principal_id"] == principal_id:
            return False
        c.execute("""SELECT 1 FROM memnos_control.agent_inbox
                     WHERE namespace=%s AND to_session=%s AND principal_id <> %s LIMIT 1""",
                  (namespace, to_s, principal_id))
        return bool(c.fetchone())

    @staticmethod
    def inbox_send(conn, namespace, to_session, from_session, principal_id, content, *,
                   subject="", intent="task", priority="normal", thread_key="", replaces_id=None,
                   replace_pending=False, in_reply_to=None, metadata=None):
        """Fire-and-forget enqueue into @to_session's inbox. replaces_id / (thread_key +
        replace_pending) supersede the caller's own not-yet-acted prior items."""
        from psycopg.types.json import Jsonb
        to_s = Control._slug(to_session, "to_session")
        from_s = Control._slug(from_session, "from_session")
        content = str(content or "")
        if not 1 <= len(content) <= 32000:
            raise ValueError("content must be 1..32000 chars")
        if intent not in Control.INTENTS:
            raise ValueError(f"intent must be one of {', '.join(Control.INTENTS)}")
        if priority not in Control._PRIORITIES:
            raise ValueError(f"priority must be one of {', '.join(Control._PRIORITIES)}")
        thread_key = str(thread_key or "")
        Control._bound("subject", subject, 500)
        Control._bound("thread_key", thread_key, 128)
        Control._bound_meta(metadata)
        with conn.cursor() as c:
            Control._verify_session_owner(c, namespace, from_s, principal_id, claim_if_missing=True)
            c.execute("""
                INSERT INTO memnos_control.agent_inbox(namespace,to_session,from_session,principal_id,
                    subject,content,intent,priority,thread_key,replaces_id,in_reply_to,metadata)
                VALUES (%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s) RETURNING *
            """, (namespace, to_s, from_s, principal_id, str(subject or ""), content, intent, priority,
                  thread_key, replaces_id, in_reply_to, Jsonb(metadata or {})))
            item = c.fetchone()
            conds, args = [], []
            if replaces_id is not None:
                conds.append("id=%s")
                args.append(replaces_id)
            if thread_key and replace_pending:
                conds.append("(thread_key=%s AND to_session=%s)")
                args += [thread_key, to_s]
            superseded = []
            if conds:
                c.execute(f"""UPDATE memnos_control.agent_inbox
                              SET status='superseded', superseded_by_id=%s, updated_at=now()
                              WHERE namespace=%s AND from_session=%s AND principal_id=%s
                                AND status IN ('pending','read','in_progress') AND id <> %s
                                AND ({' OR '.join(conds)}) RETURNING id""",
                          [item["id"], namespace, from_s, principal_id, item["id"]] + args)
                superseded = sorted(r["id"] for r in c.fetchall())
            c.execute("SELECT pg_notify('memnos_channel', %s)",
                      (json.dumps({"namespace": namespace, "channel": f"@{to_s}", "inbox_id": item["id"]}),))
            c.execute("SELECT name FROM memnos_control.principals WHERE id=%s", (principal_id,))
            author = (c.fetchone() or {}).get("name")
        out = Control._iso(item)
        out["author"] = author
        out["superseded_ids"] = superseded
        return out

    @staticmethod
    def inbox_recall(conn, namespace, principal_id, *, message_id=None, channel_message_id=None,
                     thread_key="", from_session="", reason=""):
        """Sender-side recall of an inbox item (by id, or thread_key + from_session) and/or a
        pub/sub channel message. Already-acted items cannot be recalled."""
        thread_key = str(thread_key or "")
        if message_id is None and channel_message_id is None and not thread_key:
            raise ValueError("message_id, channel_message_id or thread_key required")
        reason = str(Control._bound("reason", reason or "", 2000))
        Control._bound("thread_key", thread_key, 128)
        out = {}
        with conn.cursor() as c:
            if message_id is not None or thread_key:
                if message_id is not None:
                    where, args = "id=%s", [message_id]
                else:
                    where, args = "thread_key=%s AND from_session=%s", [
                        thread_key, Control._slug(from_session, "from_session")]
                c.execute(f"""SELECT * FROM memnos_control.agent_inbox
                              WHERE namespace=%s AND principal_id=%s AND {where} ORDER BY id""",
                          [namespace, principal_id] + args)
                rows = c.fetchall()
                if not rows:
                    raise ValueError("inbox message not found or not owned by caller")
                acted = [r for r in rows if r["status"] == "acted"]
                if message_id is not None and acted:
                    out = {"recalled": False, "already_acted": True, "item": Control._iso(acted[0])}
                else:
                    c.execute("""UPDATE memnos_control.agent_inbox
                                 SET status='recalled', recalled_at=now(), recall_reason=%s, updated_at=now()
                                 WHERE id = ANY(%s) AND status IN ('pending','read','in_progress')
                                 RETURNING *""", (reason, [r["id"] for r in rows]))
                    done = sorted(c.fetchall(), key=lambda r: r["id"])
                    out = {"recalled": bool(done), "already_acted": bool(acted) and not done}
                    if message_id is not None:
                        out["item"] = Control._iso(done[0] if done else rows[0])
                    else:
                        out["recalled_ids"] = [r["id"] for r in done]
            if channel_message_id is not None:
                c.execute("""UPDATE memnos_control.channel_messages SET recalled_at=now(), recall_reason=%s
                             WHERE id=%s AND namespace=%s AND principal_id=%s RETURNING id""",
                          (reason, channel_message_id, namespace, principal_id))
                ok = bool(c.fetchone())
                if out:
                    out["channel_message_id"], out["channel_recalled"] = int(channel_message_id), ok
                else:
                    out = {"recalled": ok, "channel_message_id": int(channel_message_id)}
        return out

    inbox_retract = inbox_recall

    @staticmethod
    def inbox_list(conn, namespace, to_session, principal_id, *, status="active", priority=None,
                   include_recalled=False, mark_read=False, limit=50):
        to_s = Control._slug(to_session, "to_session")
        empty = {"to_session": to_s, "items": [], "count": 0}
        limit = max(1, min(int(limit), 500))
        live = list(Control._INBOX_LIVE)
        if status == "active":
            cond, sargs = "i.status = ANY(%s)", [live]
        elif status == "all":
            cond, sargs = ("TRUE", []) if include_recalled else ("i.status NOT IN ('recalled','superseded')", [])
        elif status in live + ["acted", "recalled", "superseded"]:
            cond, sargs = "i.status = %s", [status]
        else:
            raise ValueError("status must be active|pending|read|in_progress|acted|recalled|superseded|all")
        if priority is not None and priority not in Control._PRIORITIES:
            raise ValueError(f"priority must be one of {', '.join(Control._PRIORITIES)}")
        with conn.cursor() as c:
            if Control._inbox_foreign(c, namespace, to_s, principal_id):
                return empty
            Control._verify_session_owner(c, namespace, to_s, principal_id, claim_if_missing=True)
            c.execute(f"""
                SELECT i.*, p.name AS author FROM memnos_control.agent_inbox i
                LEFT JOIN memnos_control.principals p ON p.id = i.principal_id
                WHERE i.namespace=%s AND i.to_session=%s AND {cond}
                  {"AND i.priority=%s" if priority else ""}
                ORDER BY CASE i.priority WHEN 'urgent' THEN 1 WHEN 'high' THEN 2 WHEN 'normal' THEN 3 ELSE 4 END,
                         i.id ASC LIMIT %s
            """, [namespace, to_s] + sargs + ([priority] if priority else []) + [limit])
            rows = c.fetchall()
            if mark_read:
                ids = [r["id"] for r in rows if r["status"] == "pending"]
                if ids:
                    c.execute("""UPDATE memnos_control.agent_inbox
                                 SET status='read', read_at=now(), updated_at=now()
                                 WHERE id = ANY(%s) AND status='pending'""", (ids,))
                    for r in rows:
                        if r["id"] in ids:
                            r["status"] = "read"
        items = [Control._iso(r) for r in rows]
        return {"to_session": to_s, "items": items, "count": len(items)}

    @staticmethod
    def inbox_act(conn, namespace, to_session, principal_id, message_id, *, action="acted",
                  resolution="", reply=""):
        to_s = Control._slug(to_session, "to_session")
        action = "acted" if action == "done" else action
        if action not in ("read", "in_progress", "acted"):
            raise ValueError("action must be read|in_progress|acted|done")
        Control._bound("resolution", resolution, 4000)
        with conn.cursor() as c:
            if Control._inbox_foreign(c, namespace, to_s, principal_id):
                raise ValueError("inbox message not found")
            Control._verify_session_owner(c, namespace, to_s, principal_id, claim_if_missing=True)
            c.execute("""SELECT * FROM memnos_control.agent_inbox
                         WHERE id=%s AND namespace=%s AND to_session=%s""", (message_id, namespace, to_s))
            row = c.fetchone()
            if not row:
                raise ValueError("inbox message not found")
            if row["status"] in ("recalled", "superseded"):
                return {"ok": False, "cancelled": True, "status": row["status"],
                        "recall_reason": row["recall_reason"], "superseded_by_id": row["superseded_by_id"],
                        "item": Control._iso(row)}
            c.execute("""UPDATE memnos_control.agent_inbox
                         SET status=%s, resolution=%s, read_at=COALESCE(read_at, now()),
                             acted_at=CASE WHEN %s = 'acted' THEN now() ELSE acted_at END, updated_at=now()
                         WHERE id=%s RETURNING *""",
                      (action, resolution or row["resolution"], action, row["id"]))
            updated = c.fetchone()
        out = {"ok": True, "cancelled": False, "item": Control._iso(updated)}
        if reply:
            out["reply_item"] = Control.inbox_send(
                conn, namespace, row["from_session"], to_s, principal_id, reply,
                subject=(f"Re: {row['subject']}" if row["subject"] else ""), intent="answer",
                thread_key=row["thread_key"], in_reply_to=row["id"])
        return out

    @staticmethod
    def channel_cleanup(conn, namespace, *, idle_days=7, message_retention_days=30, dry_run=False):
        """Reap idle subscriptions, abandoned sessions, old channel messages, terminal/expired
        inbox items and orphaned catalog channels. dry_run runs the same deletes in a
        rolled-back transaction, so counts are exact (including cascading orphans)."""
        idle_days = max(1, min(int(idle_days), 3650))
        keep = max(1, min(int(message_retention_days), 3650))
        out = {}
        with conn.transaction(force_rollback=bool(dry_run)), conn.cursor() as c:
            c.execute("""DELETE FROM memnos_control.channel_subscriptions s
                         WHERE s.namespace=%s
                           AND COALESCE(s.last_polled_at, s.created_at) < now() - (%s * interval '1 day')
                           AND NOT EXISTS (SELECT 1 FROM memnos_control.agent_sessions a
                                           WHERE a.namespace=s.namespace AND a.name=s.session_name
                                             AND a.status <> 'offline'
                                             AND a.last_heartbeat_at >= now() - (%s * interval '1 day'))""",
                      (namespace, idle_days, idle_days))
            out["unsubscribed"] = c.rowcount
            c.execute("""DELETE FROM memnos_control.agent_sessions
                         WHERE namespace=%s AND (status = 'offline'
                               OR last_heartbeat_at < now() - (%s * interval '1 day'))""",
                      (namespace, idle_days))
            out["sessions_reaped"] = c.rowcount
            c.execute("""DELETE FROM memnos_control.channel_messages
                         WHERE namespace=%s AND (created_at < now() - (%s * interval '1 day')
                               OR (recalled_at IS NOT NULL AND recalled_at < now() - interval '1 day'))""",
                      (namespace, keep))
            out["channel_messages_pruned"] = c.rowcount
            c.execute("""SELECT id FROM memnos_control.agent_inbox
                         WHERE namespace=%s AND ((status IN ('acted','recalled','superseded')
                                  AND updated_at < now() - (%s * interval '1 day'))
                               OR created_at < now() - (%s * interval '2 day'))""", (namespace, keep, keep))
            ids = [r["id"] for r in c.fetchall()]
            if ids:   # self-referencing FKs have no ON DELETE: detach first
                c.execute("""UPDATE memnos_control.agent_inbox SET
                                 replaces_id = CASE WHEN replaces_id = ANY(%s) THEN NULL ELSE replaces_id END,
                                 superseded_by_id = CASE WHEN superseded_by_id = ANY(%s) THEN NULL ELSE superseded_by_id END,
                                 in_reply_to = CASE WHEN in_reply_to = ANY(%s) THEN NULL ELSE in_reply_to END
                             WHERE replaces_id = ANY(%s) OR superseded_by_id = ANY(%s) OR in_reply_to = ANY(%s)""",
                          [ids] * 6)
                c.execute("DELETE FROM memnos_control.agent_inbox WHERE id = ANY(%s)", (ids,))
            out["inbox_items_pruned"] = len(ids)
            c.execute("""DELETE FROM memnos_control.channel_catalog cc
                         WHERE cc.namespace=%s AND cc.channel <> '#general'
                           AND cc.updated_at < now() - (%s * interval '1 day')
                           AND NOT EXISTS (SELECT 1 FROM memnos_control.channel_subscriptions s
                                           WHERE s.namespace=cc.namespace AND s.channel=cc.channel)
                           AND NOT EXISTS (SELECT 1 FROM memnos_control.channel_messages m
                                           WHERE m.namespace=cc.namespace AND m.channel=cc.channel)
                           AND (cc.kind NOT IN ('direct','status') OR NOT EXISTS (
                                SELECT 1 FROM memnos_control.agent_sessions a
                                WHERE a.namespace=cc.namespace
                                  AND a.name = CASE WHEN cc.channel LIKE '@%%' THEN substr(cc.channel, 2)
                                                    ELSE substr(cc.channel, 8) END))""",
                      (namespace, idle_days))
            out["catalog_channels_pruned"] = c.rowcount
        return {"namespace": namespace, "dry_run": bool(dry_run), "idle_days": idle_days,
                "message_retention_days": keep, "unsubscribed": out["unsubscribed"],
                "sessions_reaped": out["sessions_reaped"],
                "channel_messages_pruned": out["channel_messages_pruned"],
                "inbox_items_pruned": out["inbox_items_pruned"],
                "catalog_channels_pruned": out["catalog_channels_pruned"]}

    @staticmethod
    def entity_dossier_candidates(conn, schema, namespace, min_mentions=3) -> list[dict]:
        """Return entities with at least min_mentions mentions in the given namespace,
        ordered by mention count descending (issue #23). Used by the /consolidate
        handler to decide which entities to generate dossiers for.
        Returns: list of {"entity_id": int, "name": str, "mention_count": int}."""
        with conn.cursor() as c:
            c.execute(
                f"SELECT e.id AS entity_id, e.name, count(m.memory_id) AS mention_count "
                f"FROM {schema}.entities e "
                f"JOIN {schema}.mentions m ON m.entity_id = e.id "
                f"WHERE e.namespace=%s "
                f"GROUP BY e.id, e.name "
                f"HAVING count(m.memory_id) >= %s "
                f"ORDER BY mention_count DESC",
                (namespace, min_mentions))
            rows = c.fetchall()
        return [{"entity_id": r["entity_id"], "name": r["name"],
                 "mention_count": int(r["mention_count"])} for r in rows]

    # --- identity / tokens (admin) ----------------------------------------
    @staticmethod
    def create_principal(conn, name, kind="user") -> int:
        with conn.cursor() as c:
            c.execute("INSERT INTO memnos_control.principals(name,kind) VALUES(%s,%s) "
                      "ON CONFLICT (name) DO UPDATE SET kind=EXCLUDED.kind RETURNING id", (name, kind))
            return c.fetchone()["id"]

    @staticmethod
    def mint_token(conn, principal_id, label=None, ttl_days=None) -> str:
        token = "mnk_" + secrets.token_urlsafe(32)
        hint = token[:8] + "…" + token[-4:]   # non-secret: 8 of 43 random chars → identifiable, not brute-forceable
        with conn.cursor() as c:
            c.execute("INSERT INTO memnos_control.api_tokens(principal_id,token_hash,label,hint,expires_at) "
                      "VALUES(%s,%s,%s,%s, CASE WHEN %s::int IS NULL THEN NULL "
                      "ELSE now()+(%s::int||' days')::interval END)",
                      (principal_id, _hash(token), label, hint, ttl_days, ttl_days))
        return token   # plaintext returned ONCE; only the hash is stored

    @staticmethod
    def grant(conn, principal_id, namespace, can_read=True, can_write=True):
        with conn.cursor() as c:
            c.execute("INSERT INTO memnos_control.grants(principal_id,namespace,can_read,can_write) "
                      "VALUES(%s,%s,%s,%s) ON CONFLICT (principal_id,namespace) "
                      "DO UPDATE SET can_read=EXCLUDED.can_read, can_write=EXCLUDED.can_write",
                      (principal_id, namespace, can_read, can_write))

    @staticmethod
    def revoke_token(conn, token):
        with conn.cursor() as c:
            c.execute("UPDATE memnos_control.api_tokens SET revoked=true WHERE token_hash=%s", (_hash(token),))

    # --- auth + ACL (hot path) --------------------------------------------
    @staticmethod
    def authenticate(conn, token):
        """Bearer token -> principal_id (or None). Checks revoked + expiry."""
        if not token:
            return None
        with conn.cursor() as c:
            c.execute("SELECT principal_id FROM memnos_control.api_tokens "
                      "WHERE token_hash=%s AND NOT revoked AND (expires_at IS NULL OR expires_at>now())",
                      (_hash(token),))
            r = c.fetchone()
            return r["principal_id"] if r else None

    @staticmethod
    def principal_info(conn, principal_id):
        """Name + kind of a principal — the server stamps `author_principal` on every
        write from this (token-derived) identity, never from the request body."""
        if principal_id is None:
            return None
        with conn.cursor() as c:
            c.execute("SELECT name, kind FROM memnos_control.principals WHERE id=%s", (principal_id,))
            return c.fetchone()

    @staticmethod
    def authorize(conn, principal_id, namespace, write=False) -> bool:
        """A grant on the exact namespace, a parent prefix ('team:eng:*'), or '*' (admin) --
        from the principal's own direct grant OR any role it's a member of (issue #81,
        resolved via effective_namespaces())."""
        col = "can_write" if write else "can_read"
        for g in Control.effective_namespaces(conn, principal_id):
            if not g[col]:
                continue
            gns = g["namespace"]
            if gns == "*" or gns == namespace:
                return True
            if gns.endswith(":*") and namespace.startswith(gns[:-1]):
                return True
        return False

    @staticmethod
    def authorized_namespaces(conn, principal_id):
        """This principal's OWN DIRECT grants only (memnos_control.grants) -- the
        management accessor backing the admin API's GET /admin/grants and `memnos grant
        ls`. Deliberately does NOT blend in role-inherited grants: its paired mutator
        revoke_grant() only deletes from `grants`, so a row here is always exactly what a
        `grant rm` on this principal can remove. For the ENFORCEMENT-path view that
        includes role-inherited access (what a principal can actually do), see
        effective_namespaces()."""
        with conn.cursor() as c:
            c.execute("SELECT namespace, can_read, can_write FROM memnos_control.grants WHERE principal_id=%s",
                      (principal_id,))
            return c.fetchall()

    @staticmethod
    def effective_namespaces(conn, principal_id):
        """ALL namespace ACL entries visible to this principal: its own direct grants
        (memnos_control.grants) UNIONED with the grants of every role it's a member of
        (memnos_control.role_grants via role_members) -- issue #81. This is the
        ENFORCEMENT-path resolver: authorize(), readable_namespaces(),
        writable_namespaces(), and is_admin() all call this (never `grants` directly) so
        role support composes everywhere for free instead of being re-implemented per
        call site.

        Aggregated per namespace (bool_or) so a namespace granted BOTH directly (e.g.
        read-only) and via a role (e.g. read+write) yields ONE row with the union of
        permissions -- a direct grant and a role grant on the same namespace compose
        additively, never conflict.

        NOT the same as authorized_namespaces() -- see that method's docstring for why
        the management accessor stays direct-grants-only."""
        with conn.cursor() as c:
            c.execute("""
                SELECT namespace, bool_or(can_read) AS can_read, bool_or(can_write) AS can_write
                FROM (
                    SELECT namespace, can_read, can_write
                    FROM memnos_control.grants WHERE principal_id=%s
                    UNION ALL
                    SELECT rg.namespace, rg.can_read, rg.can_write
                    FROM memnos_control.role_grants rg
                    JOIN memnos_control.role_members rm ON rm.role_id = rg.role_id
                    WHERE rm.principal_id = %s
                ) x
                GROUP BY namespace
            """, (principal_id, principal_id))
            return c.fetchall()

    @staticmethod
    def writable_namespaces(conn, principal_id, limit=10):
        """Concrete namespaces this principal may WRITE to, capped at `limit`.
        Exact grants are included directly (even if the namespace has no data yet).
        Wildcard grants ('*' or 'prefix:*') are expanded against existing namespaces.
        Used to populate the suggestion in write-403 responses.

        NOTE: still does the DISTINCT-scan readable_namespaces() used to do before issue
        #41 fix A. Deliberately not converted to the memnos_control.namespaces registry in
        that fix — this only runs on a write-403 (cold path), not on every wide recall, so
        it wasn't the timeout source and touching it wasn't needed to close the issue.

        Uses effective_namespaces() (issue #81) so a role's write grant (direct or
        wildcard) is included, not just the principal's own direct grants."""
        grants = [g for g in Control.effective_namespaces(conn, principal_id) if g["can_write"]]
        if not grants:
            return []
        result = set()
        wildcard_patterns = []
        for g in grants:
            ns = g["namespace"]
            if ns == "*" or ns.endswith(":*"):
                wildcard_patterns.append(ns)
            else:
                result.add(ns)
        if wildcard_patterns:
            with conn.cursor() as c:
                c.execute("SELECT DISTINCT namespace FROM tenant_memnos.raw_turns "
                          "UNION SELECT DISTINCT namespace FROM tenant_memnos.semantic")
                existing = [r["namespace"] for r in c.fetchall()]
            for ns in existing:
                for p in wildcard_patterns:
                    if p == "*" or (p.endswith(":*") and ns.startswith(p[:-1])):
                        result.add(ns)
                        break
        return sorted(result)[:limit]

    @staticmethod
    def readable_namespaces(conn, principal_id, exclude=None, limit=None):
        """Concrete namespaces this principal may READ, optionally capped at `limit`.
        Exact grants are included directly (even if the namespace has no data yet).
        Wildcard grants ('*' or 'prefix:*') are expanded against existing namespaces.
        Pass exclude=<namespace> to omit the current query namespace from the result
        (used to populate other_readable_namespaces in /recall scope metadata).
        limit=None means no cap (backward-compatible default for wide recall).

        This is the fan-out driver for WIDE recall (memnos_server.py: `nss =
        readable_namespaces(...)` feeds recall_wide_fetch/namespaces_searched directly),
        not just a display hint — so the wildcard-expansion source below must stay a
        COMPLETE index of every namespace that has data.

        issue #41 fix A: wildcard grants used to expand against two full-table DISTINCT
        scans over tenant_memnos.raw_turns/semantic, which blew the 15s statement_timeout
        cold/under load on every wide recall for a wildcard-grant principal (e.g. the
        admin '*' token). memnos_control.namespaces is now kept COMPLETE as a side effect
        of every write (core/store.py insert_raw_turn upserts it on a namespace's first
        turn) plus a one-time boot-time backfill for pre-existing data (Control.init ->
        _run_namespace_registry_backfill) — so wildcard expansion reads that small registry
        table instead of scanning the data tables. See memnos_control.namespaces' DDL
        comment (CONTROL_DDL, near auto_registered) for how completeness is maintained.

        NOTE: writable_namespaces() just above still does the old DISTINCT-scan — it is
        deliberately NOT touched by issue #41 (out of scope for this fix; write-403
        suggestions are a much colder path than every wide recall).

        Uses effective_namespaces() (issue #81) so a role's read grant (direct or
        wildcard) is included in the wide-recall fan-out, not just the principal's own
        direct grants."""
        grants = [g for g in Control.effective_namespaces(conn, principal_id) if g["can_read"]]
        if not grants:
            return []
        result = set()
        wildcard_patterns = []
        for g in grants:
            ns = g["namespace"]
            if ns == "*" or ns.endswith(":*"):
                wildcard_patterns.append(ns)
            else:
                result.add(ns)
        if wildcard_patterns:
            with conn.cursor() as c:
                c.execute("SELECT name FROM memnos_control.namespaces")
                existing = [r["name"] for r in c.fetchall()]
            for ns in existing:
                for p in wildcard_patterns:
                    if p == "*" or (p.endswith(":*") and ns.startswith(p[:-1])):
                        result.add(ns)
                        break
        if exclude is not None:
            result.discard(exclude)
        out = sorted(result)
        return out[:limit] if limit is not None else out

    @staticmethod
    def is_admin(conn, principal_id) -> bool:
        """Admin = holds the '*' grant, directly OR via a role membership (issue #81) --
        kept consistent with authorize(), which already resolves role grants. Gates the
        management console endpoints. Role management is direct-DB access (same trust
        boundary as `memnos grant add <p> '*'`), so this adds no new privilege-escalation
        path."""
        if principal_id is None:
            return False
        with conn.cursor() as c:
            c.execute("""
                SELECT 1 FROM memnos_control.grants
                WHERE principal_id=%s AND namespace='*' AND can_read
                UNION ALL
                SELECT 1 FROM memnos_control.role_grants rg
                JOIN memnos_control.role_members rm ON rm.role_id = rg.role_id
                WHERE rm.principal_id=%s AND rg.namespace='*' AND rg.can_read
                LIMIT 1
            """, (principal_id, principal_id))
            return c.fetchone() is not None

    # --- namespace registry (explicit, user-created) ----------------------
    @staticmethod
    def create_namespace(conn, name, created_by=None, description=None):
        """Register a namespace + grant its creator read/write. Idempotent on name.
        Explicit registration always claims/reclaims auto_registered=false — even if a
        write already auto-registered this name first, an admin explicitly creating it
        afterward should clear the UI's "discovered" pill (ui/app.js)."""
        with conn.cursor() as c:
            c.execute("INSERT INTO memnos_control.namespaces(name,created_by,description,auto_registered) "
                      "VALUES(%s,%s,%s,false) ON CONFLICT (name) DO UPDATE "
                      "SET description=EXCLUDED.description, auto_registered=false",
                      (name, created_by, description))
        if created_by is not None:
            Control.grant(conn, created_by, name)

    @staticmethod
    def set_namespace_kind(conn, name, kind):
        """Set a namespace's kind: 'memory' (default) or 'knowledge' (a curated corpus
        that grounds other namespaces via links). Registers the namespace if needed."""
        if kind not in ("memory", "knowledge"):
            raise ValueError("kind must be 'memory' or 'knowledge'")
        with conn.cursor() as c:
            c.execute("INSERT INTO memnos_control.namespaces(name, kind) VALUES(%s,%s) "
                      "ON CONFLICT (name) DO UPDATE SET kind=EXCLUDED.kind", (name, kind))

    @staticmethod
    def set_namespace_inherit_ancestors(conn, name, inherit: bool):
        """Opt a namespace in/out of Mechanism A's automatic same-root ancestor
        consultation (issue #85). Registers the namespace if needed, same pattern as
        set_namespace_kind."""
        with conn.cursor() as c:
            c.execute("INSERT INTO memnos_control.namespaces(name, inherit_ancestors) VALUES(%s,%s) "
                      "ON CONFLICT (name) DO UPDATE SET inherit_ancestors=EXCLUDED.inherit_ancestors",
                      (name, bool(inherit)))

    _LINK_KINDS = ("link", "inherits", "governed_by")

    @staticmethod
    def link_namespaces(conn, src, dst, created_by=None, kind="link"):
        """Declare that recall on `src` should also be GROUNDED in `dst` (policy only —
        each caller still needs a read grant on `dst` for the fan-out to happen). `kind`
        (issue #85) is informational taxonomy only — every existing caller keeps getting
        the default 'link' (today's grounding semantics); 'inherits'/'governed_by' let a
        NEW explicit cross-root link record intent for humans reading `namespace links`.
        No runtime behavior currently branches on kind."""
        if src == dst:
            raise ValueError("src and dst must differ")
        if kind not in Control._LINK_KINDS:
            raise ValueError(f"kind must be one of {Control._LINK_KINDS}")
        with conn.cursor() as c:
            c.execute("INSERT INTO memnos_control.namespace_links(src_ns,dst_ns,created_by,kind) "
                      "VALUES(%s,%s,%s,%s) ON CONFLICT (src_ns,dst_ns) DO NOTHING", (src, dst, created_by, kind))

    @staticmethod
    def unlink_namespaces(conn, src, dst) -> bool:
        with conn.cursor() as c:
            c.execute("DELETE FROM memnos_control.namespace_links WHERE src_ns=%s AND dst_ns=%s",
                      (src, dst))
            return c.rowcount > 0

    @staticmethod
    def linked_namespaces(conn, src):
        """The dst namespaces linked FROM `src` (recall fan-out targets), stable order.
        Single-hop by design (issue #85): a link is an explicit, deliberate act per pair;
        the epic's framing never demanded transitive closure for explicit cross-root
        links, unlike Mechanism A's same-root walk-up (which IS multi-level, but derived
        from ':'-prefix structure, not from chasing this table recursively)."""
        with conn.cursor() as c:
            c.execute("SELECT dst_ns FROM memnos_control.namespace_links WHERE src_ns=%s "
                      "ORDER BY dst_ns", (src,))
            return [r["dst_ns"] for r in c.fetchall()]

    @staticmethod
    def list_links(conn, src=None):
        with conn.cursor() as c:
            if src:
                c.execute("SELECT l.src_ns, l.dst_ns, l.kind, l.created_at, p.name AS created_by "
                          "FROM memnos_control.namespace_links l "
                          "LEFT JOIN memnos_control.principals p ON p.id=l.created_by "
                          "WHERE l.src_ns=%s ORDER BY l.dst_ns", (src,))
            else:
                c.execute("SELECT l.src_ns, l.dst_ns, l.kind, l.created_at, p.name AS created_by "
                          "FROM memnos_control.namespace_links l "
                          "LEFT JOIN memnos_control.principals p ON p.id=l.created_by "
                          "ORDER BY l.src_ns, l.dst_ns")
            return c.fetchall()

    # --- same-root automatic ancestor inheritance (issue #85, epic #70 Mechanism A) -----
    @staticmethod
    def namespace_ancestors(ns):
        """Pure string derivation of `ns`'s ':'-prefix ancestors, NEAREST-FIRST, ALL
        levels (multi-hop is free here — it's a closed-form split, not a graph walk):
        'customer:example:widgets' -> ['customer:example', 'customer']. No DB access, no
        recursion needed. Deliberately prefix-only: 'customer:a:widgets' and
        'customer:b:widgets' share a leaf segment but NEITHER is a prefix of the other,
        so this never treats them as related (issue #85 acceptance criterion)."""
        parts = (ns or "").split(":")
        return [":".join(parts[:i]) for i in range(len(parts) - 1, 0, -1)]

    @staticmethod
    def namespace_inherits_ancestors(conn, ns) -> bool:
        """The opt-out flag (namespaces.inherit_ancestors), COALESCE-safe: a namespace
        with NO registry row (never explicitly registered, e.g. one that only exists via
        grants/data) has never opted out, so missing-row MUST read as True, matching how
        list_namespaces() already treats a missing kind as its default via COALESCE."""
        with conn.cursor() as c:
            c.execute("SELECT inherit_ancestors FROM memnos_control.namespaces WHERE name=%s", (ns,))
            row = c.fetchone()
            return True if row is None else bool(row["inherit_ancestors"])

    @staticmethod
    def effective_ancestors(conn, ns):
        """Mechanism A's actual consultation list: [] if `ns` opted out (a property of
        the CONSULTING namespace — opting out suppresses ALL levels at once, there is no
        per-ancestor-pair opt-out), else every same-root ancestor, nearest-first.

        Checks namespace_ancestors() FIRST (pure string, no DB) and short-circuits on []
        before ever querying the opt-out flag: a single-segment namespace has nothing to
        inherit regardless of that flag's value, so there is no reason to pay a DB round
        trip (or be exposed to a failure on memnos_control.namespaces) for a namespace
        that could never have anything to consult anyway."""
        anc = Control.namespace_ancestors(ns)
        if not anc:
            return []
        if not Control.namespace_inherits_ancestors(conn, ns):
            return []
        return anc

    @staticmethod
    def list_namespaces(conn):
        """ALL real namespaces: the explicit registry UNION any namespace that has data
        (raw_turns/semantic) or a concrete grant — so implicitly-created namespaces (e.g.
        from hooks) still show. `registered` flags whether a human explicitly created it
        (create_namespace, via the UI/CLI) as opposed to it only being present because a
        write auto-registered it (auto_registered=true) — that distinction drives the
        "discovered" pill in ui/app.js, so a namespace that only self-registered on write
        must still read as unregistered here even though it now has a memnos_control.
        namespaces row (issue #41 made every namespace with data get one).

        issue #114: the grants-sourced branch below excludes `secret:`-prefixed rows --
        those are secret-resolve pseudo-namespace grants (SECRET_NS_PREFIX, see the module
        docstring above Control), not real memory namespaces, and must never appear here
        as a browsable/creatable-looking namespace in the console or `memnos namespace ls`
        (they have no data and never will -- Vault storage is a separate table)."""
        with conn.cursor() as c:
            c.execute("""
                WITH names AS (
                    SELECT name FROM memnos_control.namespaces
                    UNION SELECT DISTINCT namespace FROM tenant_memnos.raw_turns
                    UNION SELECT DISTINCT namespace FROM tenant_memnos.semantic
                    UNION SELECT DISTINCT namespace FROM memnos_control.grants
                      WHERE namespace <> '*' AND namespace NOT LIKE '%*'
                        AND namespace NOT LIKE 'secret:%'
                )
                SELECT nm.name, n.description, n.created_at, p.name AS created_by,
                  COALESCE(n.kind, 'memory') AS kind,
                  COALESCE(n.inherit_ancestors, true) AS inherit_ancestors,
                  COALESCE(rt.cnt,0) AS turns, COALESCE(sm.cnt,0) AS facts,
                  (n.name IS NOT NULL AND NOT COALESCE(n.auto_registered, false)) AS registered
                FROM names nm
                LEFT JOIN memnos_control.namespaces n ON n.name=nm.name
                LEFT JOIN memnos_control.principals p ON p.id=n.created_by
                LEFT JOIN (SELECT namespace, count(*) cnt FROM tenant_memnos.raw_turns GROUP BY namespace) rt
                  ON rt.namespace=nm.name
                LEFT JOIN (SELECT namespace, count(*) cnt FROM tenant_memnos.semantic GROUP BY namespace) sm
                  ON sm.namespace=nm.name
                ORDER BY turns DESC, nm.name""")
            return c.fetchall()

    @staticmethod
    def namespace_prune_candidates(conn, empty=True, stale_days=None, stale_max_facts=20):
        """Candidates for `memnos namespace prune` (issue #30): the same universe as
        list_namespaces, filtered to `empty` (0 turns AND 0 facts — safe, no data to lose)
        and/or `stale_days` (last write older than N days AND a small (<=stale_max_facts)
        fact count — holds SOME data, caller must gate deletion behind --force). Each row
        also carries `bound`: True if a bindings row currently routes some repo/host to
        this namespace — delete_namespace() always revokes grants (even without
        purge_data), so deleting a bound namespace would 403 that binding's next write;
        the caller should skip these unless the user explicitly forces past them.

        issue #114: same `secret:`-prefix exclusion as list_namespaces() (see that
        docstring, and SECRET_NS_PREFIX above Control) -- WITHOUT it, a `secret:NAME`
        pseudo-namespace grant would look exactly like an empty, safe-to-delete memory
        namespace (0 turns, 0 facts) and `memnos namespace prune --empty` would silently
        revoke a live secret-resolve grant via delete_namespace()'s unconditional
        `DELETE FROM grants WHERE namespace=...`."""
        with conn.cursor() as c:
            c.execute("""
                WITH names AS (
                    SELECT name FROM memnos_control.namespaces
                    UNION SELECT DISTINCT namespace FROM tenant_memnos.raw_turns
                    UNION SELECT DISTINCT namespace FROM tenant_memnos.semantic
                    UNION SELECT DISTINCT namespace FROM memnos_control.grants
                      WHERE namespace <> '*' AND namespace NOT LIKE '%%*'
                        AND namespace NOT LIKE 'secret:%%'
                ), stats AS (
                    SELECT nm.name,
                      COALESCE(rt.cnt,0) AS turns, COALESCE(sm.cnt,0) AS facts,
                      GREATEST(rt.last, sm.last) AS last_write,
                      EXISTS(SELECT 1 FROM memnos_control.bindings b WHERE b.namespace=nm.name) AS bound
                    FROM names nm
                    LEFT JOIN (SELECT namespace, count(*) cnt, max(observed_at) last
                               FROM tenant_memnos.raw_turns GROUP BY namespace) rt ON rt.namespace=nm.name
                    LEFT JOIN (SELECT namespace, count(*) cnt, max(created_at) last
                               FROM tenant_memnos.semantic GROUP BY namespace) sm ON sm.namespace=nm.name
                )
                SELECT name, turns, facts, last_write, bound,
                  (turns=0 AND facts=0) AS is_empty,
                  (%(stale_days)s::int IS NOT NULL AND last_write IS NOT NULL
                   AND facts <= %(stale_max_facts)s
                   AND last_write < now() - (%(stale_days)s::int || ' days')::interval) AS is_stale
                FROM stats
                WHERE (%(empty)s AND turns=0 AND facts=0)
                   OR (%(stale_days)s::int IS NOT NULL AND last_write IS NOT NULL
                       AND facts <= %(stale_max_facts)s
                       AND last_write < now() - (%(stale_days)s::int || ' days')::interval)
                ORDER BY name""",
                {"empty": empty, "stale_days": stale_days, "stale_max_facts": stale_max_facts})
            return c.fetchall()

    @staticmethod
    def delete_namespace(conn, name, purge_data=False):
        """Remove registry row + all grants on it; optionally purge its memory rows."""
        with conn.cursor() as c:
            c.execute("DELETE FROM memnos_control.namespaces WHERE name=%s", (name,))
            c.execute("DELETE FROM memnos_control.grants WHERE namespace=%s", (name,))
            c.execute("DELETE FROM memnos_control.namespace_links WHERE src_ns=%s OR dst_ns=%s",
                      (name, name))
            if purge_data:
                c.execute("DELETE FROM tenant_memnos.mentions m USING tenant_memnos.entities e "
                          "WHERE m.entity_id=e.id AND e.namespace=%s", (name,))
                for t in ("edges", "entities", "semantic", "episodic", "raw_turns"):
                    c.execute(f"DELETE FROM tenant_memnos.{t} WHERE namespace=%s", (name,))

    # --- enforced constraints (issue #28) -----------------------------------
    @staticmethod
    def add_constraint_enforcement(conn, namespace, rule_text, enforce_level, tool_matcher,
                                   created_by=None):
        """Register an ask/block enforcement rule (control-plane only — the pinned advisory
        memory, if any, is written separately via the normal /remember path). Raises
        ValueError on a level/matcher combination that can never be evaluated deterministically
        — reject, don't silently write an inert rule the caller believes is enforced."""
        if enforce_level not in ("ask", "block"):
            raise ValueError("enforce_level must be 'ask' or 'block' — 'advise' constraints are "
                             "plain pinned memories (memnos remember <rule> --type constraint), "
                             "not control-plane rows")
        if not tool_matcher:
            raise ValueError("--tool is required for --enforce ask|block: a prose rule can't be "
                             "matched to a tool call deterministically without an LLM, and "
                             "enforcement is LLM-free by design")
        with conn.cursor() as c:
            c.execute("INSERT INTO memnos_control.constraint_enforcement"
                      "(namespace,rule_text,enforce_level,tool_matcher,created_by) "
                      "VALUES(%s,%s,%s,%s,%s) RETURNING id",
                      (namespace, rule_text, enforce_level, tool_matcher, created_by))
            return c.fetchone()["id"]

    @staticmethod
    def list_constraint_enforcement(conn, namespace=None, active_only=True):
        with conn.cursor() as c:
            q = ("SELECT id, namespace, rule_text, enforce_level, tool_matcher, created_at, active "
                 "FROM memnos_control.constraint_enforcement WHERE true")
            params = []
            if namespace:
                q += " AND namespace=%s"; params.append(namespace)
            if active_only:
                q += " AND active"
            q += " ORDER BY namespace, id"
            c.execute(q, params)
            return c.fetchall()

    @staticmethod
    def remove_constraint_enforcement(conn, row_id) -> bool:
        """Soft-delete (active=false) rather than DELETE — keeps a governance trail of what
        WAS enforced, matching the audit-everything design goal."""
        with conn.cursor() as c:
            c.execute("UPDATE memnos_control.constraint_enforcement SET active=false "
                      "WHERE id=%s AND active", (row_id,))
            return c.rowcount > 0

    @staticmethod
    def list_constraint_enforcement_fanout(conn, ns):
        """issue #85 item 4: the REAL set of active ask/block rules that govern `ns` —
        its own rows PLUS Mechanism A's same-root ancestors PLUS Mechanism B's explicit
        namespace_links targets. Before this, `_refresh_enforce_cache` (memnos_cli.py)
        called list_constraint_enforcement(namespace=ns) directly, an EXACT-namespace
        filter — so an ask/block rule written on a parent or linked namespace was
        invisible to the PreToolUse hook's cache and to `hook status`'s loaded-count,
        even though the SAME rule's advisory (pinned-memory) form already flows correctly
        through /recall via pin_nss. This closes that gap.

        No grant/authorize() gate here (unlike the /recall grounded-recall branch): this
        runs from `_refresh_enforce_cache`, which has no principal/token context at all —
        it's a direct-DSN, single-trusted-config CLI path, same trust model as every other
        `memnos namespace`/`hook status` verb that talks straight to Postgres.

        Dedup by id (a rule could in principle be reachable via both an ancestor AND a
        link — e.g. ns links to its own parent). Order: own rules first, then ancestors
        nearest-first, then links — informational only; the PreToolUse matcher doesn't
        care about order, it just needs a level match."""
        seen_ids, out = set(), []
        for src_ns in [ns] + Control.effective_ancestors(conn, ns) + Control.linked_namespaces(conn, ns):
            for r in Control.list_constraint_enforcement(conn, namespace=src_ns):
                if r["id"] in seen_ids:
                    continue
                seen_ids.add(r["id"])
                out.append(r)
        return out

    # --- copy provenance (issue #85 item 5) ---------------------------------
    @staticmethod
    def record_namespace_copy(conn, dst_ns, src_ns, mode, copied_by=None):
        """One append-only row per copy_memories_from / `namespace copy|move` call.
        Provenance only — no staleness signal is computed here (see the DDL comment on
        namespace_copy_provenance for why that's deliberately out of scope for this PR)."""
        with conn.cursor() as c:
            c.execute("INSERT INTO memnos_control.namespace_copy_provenance"
                      "(dst_ns,src_ns,mode,copied_by) VALUES(%s,%s,%s,%s) RETURNING id",
                      (dst_ns, src_ns, mode, copied_by))
            return c.fetchone()["id"]

    @staticmethod
    def list_namespace_copy_provenance(conn, ns=None):
        """Provenance rows touching `ns` (as either side), newest first; all rows if ns
        is None."""
        with conn.cursor() as c:
            if ns:
                c.execute("SELECT id, dst_ns, src_ns, mode, copied_by, copied_at "
                          "FROM memnos_control.namespace_copy_provenance "
                          "WHERE dst_ns=%s OR src_ns=%s ORDER BY copied_at DESC", (ns, ns))
            else:
                c.execute("SELECT id, dst_ns, src_ns, mode, copied_by, copied_at "
                          "FROM memnos_control.namespace_copy_provenance ORDER BY copied_at DESC")
            return c.fetchall()

    # --- constraint precedence overrides (issue #83) ------------------------
    @staticmethod
    def add_constraint_override(conn, child_namespace, parent_namespace, created_by=None):
        """Declare that CHILD wins a precedence conflict against PARENT instead of the
        default (parent wins — see BrainStore.resolve_constraint_precedence). Raises
        ValueError unless child is genuinely a ':'-prefix descendant of parent — an
        override between unrelated namespaces has no default to reverse, so it can
        never mean anything to the precedence algorithm; reject it rather than accept
        a row that silently never fires."""
        if not child_namespace or not parent_namespace:
            raise ValueError("child_namespace and parent_namespace are both required")
        if not child_namespace.startswith(parent_namespace + ":"):
            raise ValueError(f"{child_namespace!r} is not a ':'-prefix descendant of "
                             f"{parent_namespace!r} — override edges only apply between "
                             "namespaces that are already in a default parent/child "
                             "precedence relationship")
        with conn.cursor() as c:
            c.execute("INSERT INTO memnos_control.constraint_overrides"
                      "(child_namespace,parent_namespace,created_by) VALUES(%s,%s,%s) "
                      "ON CONFLICT (child_namespace,parent_namespace) DO NOTHING RETURNING id",
                      (child_namespace, parent_namespace, created_by))
            row = c.fetchone()
            if row:
                return row["id"]
            c.execute("SELECT id FROM memnos_control.constraint_overrides "
                      "WHERE child_namespace=%s AND parent_namespace=%s",
                      (child_namespace, parent_namespace))
            return c.fetchone()["id"]

    @staticmethod
    def list_constraint_overrides(conn, namespace=None):
        with conn.cursor() as c:
            if namespace:
                c.execute("SELECT id, child_namespace, parent_namespace, created_at "
                          "FROM memnos_control.constraint_overrides "
                          "WHERE child_namespace=%s OR parent_namespace=%s ORDER BY id",
                          (namespace, namespace))
            else:
                c.execute("SELECT id, child_namespace, parent_namespace, created_at "
                          "FROM memnos_control.constraint_overrides ORDER BY id")
            return c.fetchall()

    @staticmethod
    def remove_constraint_override(conn, row_id) -> bool:
        with conn.cursor() as c:
            c.execute("DELETE FROM memnos_control.constraint_overrides WHERE id=%s", (row_id,))
            return c.rowcount > 0

    @staticmethod
    def get_constraint_overrides(conn, namespaces) -> set:
        """Resolve override edges touching ANY of `namespaces` into a plain
        {(child_namespace, parent_namespace), ...} set — pure data handed to
        BrainStore.resolve_constraint_precedence. Keeps every memnos_control SQL
        statement inside Control; BrainStore never queries memnos_control directly for
        this (the one pre-existing exception — the namespace-registry upsert in
        insert_raw_turn — is a narrow, unrelated, already-established case)."""
        nss = list(namespaces or [])
        if not nss:
            return set()
        with conn.cursor() as c:
            c.execute("SELECT child_namespace, parent_namespace "
                      "FROM memnos_control.constraint_overrides "
                      "WHERE child_namespace = ANY(%s) OR parent_namespace = ANY(%s)",
                      (nss, nss))
            return {(r["child_namespace"], r["parent_namespace"]) for r in c.fetchall()}

    # --- listings for the console -----------------------------------------
    @staticmethod
    def list_principals(conn):
        with conn.cursor() as c:
            c.execute("""SELECT p.id, p.name, p.kind, p.created_at,
                  count(t.id) FILTER (WHERE NOT t.revoked) AS active_tokens
                FROM memnos_control.principals p
                LEFT JOIN memnos_control.api_tokens t ON t.principal_id=p.id
                GROUP BY p.id ORDER BY p.created_at""")
            return c.fetchall()

    @staticmethod
    def list_tokens(conn, principal_id):
        """Token METADATA only — the secret is never retrievable (only its hash is stored)."""
        with conn.cursor() as c:
            c.execute("SELECT id, label, hint, created_at, expires_at, revoked FROM memnos_control.api_tokens "
                      "WHERE principal_id=%s ORDER BY created_at DESC LIMIT 500", (principal_id,))
            return c.fetchall()

    @staticmethod
    def revoke_token_by_id(conn, token_id):
        with conn.cursor() as c:
            c.execute("UPDATE memnos_control.api_tokens SET revoked=true WHERE id=%s", (token_id,))

    @staticmethod
    def revoke_grant(conn, principal_id, namespace):
        with conn.cursor() as c:
            c.execute("DELETE FROM memnos_control.grants WHERE principal_id=%s AND namespace=%s",
                      (principal_id, namespace))

    # --- roles (issue #81) --------------------------------------------------
    @staticmethod
    def create_role(conn, name, description=None, created_by=None) -> int:
        """Register a role (idempotent on name — a repeat create just updates the
        description, same UPSERT shape as create_principal())."""
        with conn.cursor() as c:
            c.execute("INSERT INTO memnos_control.roles(name,description,created_by) "
                      "VALUES(%s,%s,%s) ON CONFLICT (name) DO UPDATE "
                      "SET description=COALESCE(EXCLUDED.description, memnos_control.roles.description) "
                      "RETURNING id", (name, description, created_by))
            return c.fetchone()["id"]

    @staticmethod
    def list_roles(conn):
        """All roles with member/grant counts, for `memnos role ls`."""
        with conn.cursor() as c:
            c.execute("""
                SELECT r.id, r.name, r.description, r.created_at, p.name AS created_by,
                  count(DISTINCT rm.principal_id) AS member_count,
                  count(DISTINCT rg.namespace) AS grant_count
                FROM memnos_control.roles r
                LEFT JOIN memnos_control.principals p ON p.id = r.created_by
                LEFT JOIN memnos_control.role_members rm ON rm.role_id = r.id
                LEFT JOIN memnos_control.role_grants rg ON rg.role_id = r.id
                GROUP BY r.id, p.name
                ORDER BY r.name""")
            return c.fetchall()

    @staticmethod
    def role_id(conn, name):
        """Role name -> id, or None if no such role."""
        with conn.cursor() as c:
            c.execute("SELECT id FROM memnos_control.roles WHERE name=%s", (name,))
            r = c.fetchone()
            return r["id"] if r else None

    @staticmethod
    def delete_role(conn, name) -> bool:
        """Delete a role and its grants + memberships. Explicit child-row deletes (no
        ON DELETE CASCADE — this codebase has no precedent for it; delete_namespace()
        follows the same explicit-multi-statement pattern) in dependency order:
        role_grants/role_members (reference roles.id) before roles itself."""
        rid = Control.role_id(conn, name)
        if rid is None:
            return False
        with conn.cursor() as c:
            c.execute("DELETE FROM memnos_control.role_grants WHERE role_id=%s", (rid,))
            c.execute("DELETE FROM memnos_control.role_members WHERE role_id=%s", (rid,))
            c.execute("DELETE FROM memnos_control.roles WHERE id=%s", (rid,))
        return True

    @staticmethod
    def grant_role(conn, role_name, namespace, can_read=True, can_write=True):
        """Grant a role access to a namespace — the exact/prefix('team:*')/'*' wildcard
        matching authorize() already applies to per-principal grants applies identically
        here once resolved through effective_namespaces() (issue #81)."""
        rid = Control.role_id(conn, role_name)
        if rid is None:
            raise ValueError(f"no role '{role_name}'")
        with conn.cursor() as c:
            c.execute("INSERT INTO memnos_control.role_grants(role_id,namespace,can_read,can_write) "
                      "VALUES(%s,%s,%s,%s) ON CONFLICT (role_id,namespace) "
                      "DO UPDATE SET can_read=EXCLUDED.can_read, can_write=EXCLUDED.can_write",
                      (rid, namespace, can_read, can_write))

    @staticmethod
    def revoke_role_grant(conn, role_name, namespace):
        rid = Control.role_id(conn, role_name)
        if rid is None:
            return
        with conn.cursor() as c:
            c.execute("DELETE FROM memnos_control.role_grants WHERE role_id=%s AND namespace=%s",
                      (rid, namespace))

    @staticmethod
    def list_role_grants(conn, role_name):
        rid = Control.role_id(conn, role_name)
        if rid is None:
            return []
        with conn.cursor() as c:
            c.execute("SELECT namespace, can_read, can_write FROM memnos_control.role_grants "
                      "WHERE role_id=%s ORDER BY namespace", (rid,))
            return c.fetchall()

    @staticmethod
    def add_role_member(conn, role_name, principal_id):
        rid = Control.role_id(conn, role_name)
        if rid is None:
            raise ValueError(f"no role '{role_name}'")
        with conn.cursor() as c:
            c.execute("INSERT INTO memnos_control.role_members(role_id,principal_id) "
                      "VALUES(%s,%s) ON CONFLICT (role_id,principal_id) DO NOTHING",
                      (rid, principal_id))

    @staticmethod
    def remove_role_member(conn, role_name, principal_id) -> bool:
        """Remove one principal's membership only — other members of the same role are
        untouched (issue #81: revoking one member's access must not affect the rest)."""
        rid = Control.role_id(conn, role_name)
        if rid is None:
            return False
        with conn.cursor() as c:
            c.execute("DELETE FROM memnos_control.role_members WHERE role_id=%s AND principal_id=%s",
                      (rid, principal_id))
            return c.rowcount > 0

    @staticmethod
    def list_role_members(conn, role_name):
        rid = Control.role_id(conn, role_name)
        if rid is None:
            return []
        with conn.cursor() as c:
            c.execute("SELECT p.id, p.name, p.kind FROM memnos_control.role_members rm "
                      "JOIN memnos_control.principals p ON p.id = rm.principal_id "
                      "WHERE rm.role_id=%s ORDER BY p.name", (rid,))
            return c.fetchall()

    @staticmethod
    def memory_feed(conn, limit=50, offset=0, namespace=None, memory_type=None):
        """ADMIN MEMORY FEED (0.1.6): the most recent memories (verbatim raw turns) across
        ALL namespaces, newest first, paginated — the console's live view of what the
        platform is remembering. Optional namespace / type filters. Admin-only at the
        endpoint (this is a cross-namespace read, so it must sit behind the '*' grant)."""
        limit = max(1, min(int(limit), 200))
        offset = max(0, int(offset))
        where, params = [], []
        if namespace:
            where.append("namespace=%s"); params.append(namespace)
        if memory_type:
            where.append("memory_type=%s"); params.append(memory_type)
        cond = ("WHERE " + " AND ".join(where)) if where else ""
        with conn.cursor() as c:
            c.execute(f"SELECT id, namespace, speaker, text AS content, memory_type AS type, "
                      f"author_principal AS author, observed_at "
                      f"FROM tenant_memnos.raw_turns {cond} "
                      f"ORDER BY id DESC LIMIT %s OFFSET %s", (*params, limit, offset))
            return c.fetchall()

    @staticmethod
    def recent_audit(conn, limit=50, offset=0):
        """Paginated audit page (newest first). limit clamped to 1..1000 and offset >= 0
        so a console (or a bad client) can never pull the whole log in one response."""
        limit = max(1, min(int(limit), 1000))
        offset = max(0, int(offset))
        with conn.cursor() as c:
            c.execute("SELECT ts, principal_id, action, namespace, ok, status, latency_ms, result_count "
                      "FROM memnos_control.audit_log ORDER BY ts DESC LIMIT %s OFFSET %s",
                      (limit, offset))
            return c.fetchall()

    @staticmethod
    def audit_total(conn) -> int:
        """APPROXIMATE audit row count from planner stats (pg_class.reltuples) — exact
        counts seq-scan a table that grows unbounded. Falls back to exact count only
        when the table has never been analyzed (reltuples = -1)."""
        with conn.cursor() as c:
            c.execute("SELECT reltuples::bigint AS n FROM pg_class "
                      "WHERE oid = 'memnos_control.audit_log'::regclass")
            n = c.fetchone()["n"]
            if n < 0:
                c.execute("SELECT count(*) AS n FROM memnos_control.audit_log")
                n = c.fetchone()["n"]
            return int(n)

    @staticmethod
    def usage_rollup(conn, hours=None):
        """Usage/cost rollup by op — all-time by default; pass hours for a window so the
        scan stays bounded (usage_ts index) on long-lived deployments."""
        win = "WHERE ts > now() - (%s||' hours')::interval" if hours else ""
        with conn.cursor() as c:
            c.execute("SELECT op, count(*) n, round(sum(cost_usd),4) cost, sum(tokens_in) tin, "
                      f"sum(tokens_out) tout FROM memnos_control.usage_ledger {win} "
                      "GROUP BY op ORDER BY cost DESC NULLS LAST",
                      ((hours,) if hours else None))
            return c.fetchall()

    @staticmethod
    def usage_summary(conn, period_days=30, namespace=None):
        """Richer usage summary: totals + breakdown by op, namespace, and day-by-day trend.

        Returns:
            {
                "total_usd": float,
                "total_tokens": int,
                "by_op": {op: {"n": int, "usd": float, "tokens_in": int, "tokens_out": int}},
                "by_namespace": {ns: {"n": int, "usd": float, "tokens": int}},
                "by_day": [{"date": "YYYY-MM-DD", "usd": float, "tokens": int}]  # newest first
            }
        """
        days = max(1, min(int(period_days), 365))
        where = "WHERE ts > now() - (%s || ' days')::interval"
        base = [days]
        if namespace:
            where += " AND namespace=%s"
            base = [days, namespace]

        with conn.cursor() as c:
            c.execute(
                f"SELECT COALESCE(sum(cost_usd), 0) AS total_usd, "
                f"COALESCE(sum(tokens_in + tokens_out), 0) AS total_tokens "
                f"FROM memnos_control.usage_ledger {where}", base)
            totals = c.fetchone()

            c.execute(
                f"SELECT op, count(*) AS n, COALESCE(sum(cost_usd), 0) AS usd, "
                f"COALESCE(sum(tokens_in), 0) AS tokens_in, "
                f"COALESCE(sum(tokens_out), 0) AS tokens_out "
                f"FROM memnos_control.usage_ledger {where} "
                f"GROUP BY op ORDER BY usd DESC NULLS LAST", base)
            by_op = {(r["op"] or ""): {"n": r["n"], "usd": float(r["usd"]),
                                        "tokens_in": r["tokens_in"],
                                        "tokens_out": r["tokens_out"]}
                     for r in c.fetchall()}

            c.execute(
                f"SELECT namespace, count(*) AS n, COALESCE(sum(cost_usd), 0) AS usd, "
                f"COALESCE(sum(tokens_in + tokens_out), 0) AS tokens "
                f"FROM memnos_control.usage_ledger {where} "
                f"GROUP BY namespace ORDER BY usd DESC NULLS LAST", base)
            by_namespace = {(r["namespace"] or ""): {"n": r["n"], "usd": float(r["usd"]),
                                                      "tokens": r["tokens"]}
                            for r in c.fetchall()}

            trend_days = min(days, 7)
            trend_where = "WHERE ts > now() - (%s || ' days')::interval"
            trend_base = [trend_days]
            if namespace:
                trend_where += " AND namespace=%s"
                trend_base = [trend_days, namespace]
            c.execute(
                f"SELECT date_trunc('day', ts)::date AS day, "
                f"COALESCE(sum(cost_usd), 0) AS usd, "
                f"COALESCE(sum(tokens_in + tokens_out), 0) AS tokens "
                f"FROM memnos_control.usage_ledger {trend_where} "
                f"GROUP BY day ORDER BY day DESC", trend_base)
            by_day = [{"date": str(r["day"]), "usd": float(r["usd"]), "tokens": r["tokens"]}
                      for r in c.fetchall()]

        return {
            "total_usd": float(totals["total_usd"]),
            "total_tokens": int(totals["total_tokens"]),
            "by_op": by_op,
            "by_namespace": by_namespace,
            "by_day": by_day,
        }

    @staticmethod
    def budget_status(conn, daily_usd=None, monthly_usd=None):
        """Check current spend against optional daily/monthly thresholds.

        Returns dict with daily_spend, monthly_spend, thresholds, and exceeded flags.
        Spend is computed from the usage_ledger using the usage_ts index.
        """
        with conn.cursor() as c:
            c.execute(
                "SELECT COALESCE(sum(cost_usd), 0) AS spend "
                "FROM memnos_control.usage_ledger "
                "WHERE ts > now() - interval '1 day'")
            daily_spend = float(c.fetchone()["spend"])

            c.execute(
                "SELECT COALESCE(sum(cost_usd), 0) AS spend "
                "FROM memnos_control.usage_ledger "
                "WHERE ts > now() - interval '30 days'")
            monthly_spend = float(c.fetchone()["spend"])

        daily_ok = daily_spend <= daily_usd if daily_usd is not None else True
        monthly_ok = monthly_spend <= monthly_usd if monthly_usd is not None else True
        return {
            "daily_spend_usd": round(daily_spend, 6),
            "monthly_spend_usd": round(monthly_spend, 6),
            "daily_limit_usd": daily_usd,
            "monthly_limit_usd": monthly_usd,
            "daily_ok": daily_ok,
            "monthly_ok": monthly_ok,
            "exceeded": not (daily_ok and monthly_ok),
        }

    # --- audit + usage ----------------------------------------------------
    @staticmethod
    def audit(conn, principal_id, action, namespace, ok, detail=None,
              latency_ms=None, result_count=None, status=None):
        with conn.cursor() as c:
            c.execute("INSERT INTO memnos_control.audit_log"
                      "(principal_id,action,namespace,ok,detail,latency_ms,result_count,status) "
                      "VALUES(%s,%s,%s,%s,%s,%s,%s,%s)",
                      (principal_id, action, namespace, ok, json.dumps(detail) if detail else None,
                       latency_ms, result_count, status))

    @staticmethod
    def stats(conn, hours=24):
        """Pilot reliability rollup from the audit log: volume, error rate, latency
        p50/p95, recall-empty rate — by op, over the last N hours."""
        with conn.cursor() as c:
            c.execute("""
                SELECT action,
                  count(*) AS calls,
                  -- reliability error = genuine server FAULT (5xx). 403 ACL denials are
                  -- governance working as designed (status NULL) and are excluded here;
                  -- they remain visible via `errors` and acl_denied_pct below.
                  round(100.0*avg((coalesce(status,0) >= 500)::int), 1) AS error_pct,
                  round(100.0*avg((NOT ok AND coalesce(status,0) < 500)::int), 1) AS acl_denied_pct,
                  percentile_disc(0.5) WITHIN GROUP (ORDER BY latency_ms) AS p50_ms,
                  percentile_disc(0.95) WITHIN GROUP (ORDER BY latency_ms) AS p95_ms,
                  round(100.0*avg(CASE WHEN action='recall' AND result_count=0 THEN 1
                                       WHEN action='recall' THEN 0 END), 1) AS recall_empty_pct
                FROM memnos_control.audit_log
                WHERE ts > now() - (%s||' hours')::interval
                GROUP BY action ORDER BY calls DESC""", (hours,))
            return c.fetchall()

    @staticmethod
    def secret_get(conn, name):
        """Return the ciphertext row for a named secret, or None if not found."""
        with conn.cursor() as c:
            c.execute("SELECT nonce, ciphertext FROM memnos_control.secrets WHERE name=%s", (name,))
            return c.fetchone()

    @staticmethod
    def record_usage(conn, principal_id, namespace, op, model, tin, tout, cost):
        with conn.cursor() as c:
            c.execute("INSERT INTO memnos_control.usage_ledger"
                      "(principal_id,namespace,op,model,tokens_in,tokens_out,cost_usd) "
                      "VALUES(%s,%s,%s,%s,%s,%s,%s)", (principal_id, namespace, op, model, tin, tout, cost))

    # --- quality canary + feedback + errors ------------------------------
    @staticmethod
    def record_eval(conn, eval_name, metric, value, n=None, detail=None):
        with conn.cursor() as c:
            c.execute("INSERT INTO memnos_control.eval_runs(eval,metric,value,n,detail) "
                      "VALUES(%s,%s,%s,%s,%s)",
                      (eval_name, metric, value, n, json.dumps(detail) if detail else None))

    @staticmethod
    def eval_trend(conn, eval_name, metric, limit=10):
        with conn.cursor() as c:
            c.execute("SELECT ts, value, n FROM memnos_control.eval_runs WHERE eval=%s AND metric=%s "
                      "ORDER BY ts DESC LIMIT %s", (eval_name, metric, limit))
            return c.fetchall()

    @staticmethod
    def record_feedback(conn, principal_id, namespace, query, helpful, note=None):
        with conn.cursor() as c:
            c.execute("INSERT INTO memnos_control.feedback(principal_id,namespace,query,helpful,note) "
                      "VALUES(%s,%s,%s,%s,%s)", (principal_id, namespace, query, helpful, note))

    @staticmethod
    def recent_errors(conn, hours=24, limit=20):
        with conn.cursor() as c:
            c.execute("SELECT ts, principal_id, action, namespace, status, latency_ms, detail "
                      "FROM memnos_control.audit_log WHERE NOT ok AND ts > now()-(%s||' hours')::interval "
                      "ORDER BY ts DESC LIMIT %s", (hours, limit))
            return c.fetchall()

    # --- RELIABILITY HEURISTIC: metrics -> actionable findings -----------
    @staticmethod
    def health(conn, hours=24):
        """Turn raw metrics into actionable findings (the 'doctor'). Thresholds chosen for
        a pilot — tune as you learn the platform's normal ranges."""
        findings = []  # (level, message)
        T = {"err_warn": 5, "err_crit": 20, "p95_warn": 2000, "p95_crit": 8000,
             "empty_warn": 25, "quality_warn": 0.70, "quality_crit": 0.50}
        for r in Control.stats(conn, hours):
            op, calls = r["action"], r["calls"]
            err = float(r["error_pct"] or 0); p95 = int(r["p95_ms"] or 0); empty = r["recall_empty_pct"]
            if err >= T["err_crit"]:
                findings.append(("CRITICAL", f"{op}: {err}% errors — inspect `errors`; auth/ACL or a bug"))
            elif err >= T["err_warn"]:
                findings.append(("WARN", f"{op}: {err}% errors over {hours}h — check `errors`"))
            if p95 >= T["p95_crit"]:
                findings.append(("CRITICAL", f"{op}: p95 {p95}ms — pool saturation/reranker/DB; scale or tune"))
            elif p95 >= T["p95_warn"]:
                findings.append(("WARN", f"{op}: p95 {p95}ms — watch reranker/pool; consider lighter reranker"))
            if op == "recall" and empty is not None and float(empty) >= T["empty_warn"]:
                findings.append(("WARN", f"recall returns nothing {empty}% of the time — ingest gaps or namespace mismatch"))
        # quality canary regression
        q = Control.eval_trend(conn, "stale_suppression", "rate", 1)
        if q:
            v = float(q[0]["value"] or 0)
            if v < T["quality_crit"]:
                findings.append(("CRITICAL", f"stale-suppression {v:.0%} — memory serving STALE as current; supersession broken"))
            elif v < T["quality_warn"]:
                findings.append(("WARN", f"stale-suppression {v:.0%} (target ~85%) — quality regressed, review consolidation"))
        else:
            findings.append(("INFO", "no quality-canary eval recorded yet — run `memnos_eval.py`"))
        # restart storms (uptime signal)
        with conn.cursor() as c:
            c.execute("SELECT count(*) n FROM memnos_control.audit_log WHERE action='server_start' "
                      "AND ts > now()-interval '1 hour'")
            starts = c.fetchone()["n"]
        if starts >= 5:
            findings.append(("CRITICAL", f"{starts} server restarts in 1h — crash loop; check /tmp/memnos_server.log"))
        if not findings:
            findings.append(("OK", "no issues detected"))
        return findings
