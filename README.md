<p align="center">
  <a href="https://memnos.net">
    <img src="docs/og-image.png" alt="Memnos — Bring your AI subscriptions. Take your memory anywhere." width="100%" />
  </a>
</p>

<p align="center">
  <a href="https://github.com/thameema/memnos/releases/latest" title="Download MEMNOS Desktop App">
    <img src="docs/media/memnos-logo.svg" alt="Download MEMNOS Desktop App" width="56" height="56" />
  </a>
</p>

<p align="center">
  <strong>Download MEMNOS Desktop App</strong><br />
  <a href="https://github.com/thameema/memnos/releases/download/v0.3.3/MEMNOS-0.3.3-darwin-arm64.dmg"><img src="https://img.shields.io/badge/Download_for_macOS-.dmg_(Apple_Silicon)-7c5cff?style=for-the-badge&logo=apple&logoColor=white" alt="Download MEMNOS for macOS (.dmg)" /></a>
  <a href="https://github.com/thameema/memnos/releases/download/v0.3.3/memnos-0.3.3-linux-amd64.deb"><img src="https://img.shields.io/badge/Download_for_Linux-.deb_(amd64)-14141a?style=for-the-badge&logo=linux&logoColor=white" alt="Download MEMNOS for Linux (.deb)" /></a>
  <a href="https://github.com/thameema/memnos/releases/latest/download/memnos-windows-amd64.zip"><img src="https://img.shields.io/badge/Download_for_Windows-.zip_(amd64)-0078d4?style=for-the-badge&logo=windows&logoColor=white" alt="Download MEMNOS for Windows (.zip)" /></a>
  <br />
  <sub>Or install via Homebrew: <code>brew install thameema/tap/memnos</code> · Auto-wires Claude Code, Codex, Gemini CLI &amp; Cursor in 1 click · 1-click Slack mobile sync · <a href="https://github.com/thameema/memnos/releases/latest">All Releases</a></sub>
</p>

<p align="center">
  <a href="https://github.com/thameema/memnos/actions/workflows/ci.yml"><img src="https://github.com/thameema/memnos/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-Apache_2.0-blue.svg" alt="License: Apache 2.0" /></a>
  <a href="https://github.com/thameema/memnos/releases/latest"><img src="https://img.shields.io/github/v/release/thameema/memnos?color=7c5cff" alt="Latest Release" /></a>
  <a href="https://pypi.org/project/memnos/"><img src="https://img.shields.io/pypi/v/memnos.svg" alt="PyPI" /></a>
  <img src="https://img.shields.io/badge/engine-PostgreSQL%20%2B%20pgvector-336791.svg" alt="Engine: PostgreSQL + pgvector" />
  <img src="https://img.shields.io/badge/query--time%20LLM-none-success.svg" alt="Query-time LLM: none" />
  <a href="https://glama.ai/mcp/servers/thameema/memnos"><img src="https://glama.ai/mcp/servers/thameema/memnos/badges/score.svg" alt="Memnos MCP server on Glama" height="20" /></a>
</p>

<p align="center">
  <a href="https://memnos.net"><strong>Interactive Demo &amp; Site</strong></a> ·
  <a href="https://memnos.net/blog-turn-500.html"><strong>Why Markdown Fails at Turn 500</strong></a> ·
  <a href="https://memnos.net/blog-cross-harness.html"><strong>Cross-Harness Bus Architecture</strong></a> ·
  <a href="https://memnos.net/blog-v0211-benchmarks.html"><strong>v0.2.11 Benchmarks</strong></a> ·
  <a href="https://glama.ai/mcp/servers/thameema/memnos"><strong>Glama MCP Listing</strong></a> ·
  <a href="https://memnos.net/pricing.html#cloud-access"><strong>Memnos Cloud (Early Access)</strong></a>
</p>

---

### Bring your AI subscriptions. Take your memory anywhere.

**Memnos** is a self-hosted, single-binary **memory engine and live coordination bus** for AI coding agents — shared across **Claude Code, Codex, Gemini CLI, Cursor, Windsurf, local LLMs, and custom apps** on a single PostgreSQL + `pgvector` database.

Switch models or cancel subscriptions anytime without losing what your agents learned. Run multiple coding harnesses in parallel across local terminals and remote headless servers without copy-pasting between windows.

### Install in 60 seconds

**Homebrew (macOS / Linux):** `brew install thameema/tap/memnos`

**Option 1 — Paste one prompt into Claude Code, Codex, Gemini CLI, or Cursor:**

> `Read https://memnos.net/start.md and set up Memnos on this machine for all my installed coding tools, then verify everything is healthy.`

**Option 2 — Run from your terminal (macOS / Linux; Windows: `install.ps1`, or `uv tool install memnos`):**

```bash
curl -fsSL https://raw.githubusercontent.com/thameema/memnos/master/install.sh | sh
memnos setup --embedded --local -y     # zero-Docker embedded Postgres + pgvector + local models
memnos start                           # background server on http://127.0.0.1:8900
memnos init                            # ingest CLAUDE.md / AGENTS.md rules + recent git history
memnos agent-setup all --namespace auto # wire hooks + MCP into every installed harness
memnos app                             # optional: launch native MEMNOS Desktop window (~5.6 MB)
```

### Why Developers Use `memnos` Daily

- **Bi-Temporal Supersession (`valid_from` / `valid_to`)** — When an architecture decision or config changes, `memnos` closes out the old fact inside a Postgres transaction with an advisory lock instead of piling up contradictions in a flat markdown file. Historical rows stay auditable; recall serves what is true *now*.
- **Git-Anchored Provenance (`code_anchors`)** — Links facts to `(file_path, blob_sha, identifiers)`. At recall time, given a repo root, it flags deleted files, modified files with no recorded identifiers, or modified files where a recorded identifier no longer appears in the file.
- **Six-Arm Hybrid Recall, Zero Query-Time LLM Calls** — Runs pinned rules, semantic facts, verbatim turns, episodes, 2-hop entity graph traversal, and date-range lookup in parallel, fused with RRF and reranked by a local cross-encoder. Inspect every score and latency stage with `memnos explain`.
- **Cross-Harness Live Coordination Bus** — Give every Claude Code, Codex, and Gemini session an `@handle`, subscribe to `#channels`, pass structured `@inbox` handoffs, acquire unique-index work `leases`, and wake idle or remote **headless** agents (`memnos wake-daemon --backend headless`) over outbound-only SSE with zero inbound firewall ports.
- **MEMNOS Desktop (`memnos app`)** — A lightweight native window to watch live `#channels`, online `@handles`, active leases, and run "Ask MEMNOS" briefings across namespaces.
- **Scoped Governance & Encrypted Vault** — Namespace ACLs, per-agent tokens, server-stamped authorship, audit log, and AES-256-GCM secret shielding — all included in the Apache-2.0 open-source build.

| Capability | `CLAUDE.md` / `MEMORY.md` | Generic Vector Memory | **memnos** |
| :--- | :--- | :--- | :--- |
| **Setup & Infra** | Manual markdown file per tool | Cloud API or multi-DB stack | **Single binary**, embedded Postgres (no Docker) |
| **When Facts Change** | Contradictions accumulate | Old & new returned together | **Bi-temporal supersession** (`valid_to` + advisory lock) |
| **When Code Changes** | Silently drifts | No git awareness | **`code_anchors` (`blob_sha` drift alerts)** |
| **Query-Time LLM Cost** | $0 (loads full file every turn) | Often runs LLM rerank/summary | **$0 / 0 query-time LLM calls** (hybrid SQL + local reranker) |
| **Multi-Harness Bus** | None | None | **`@handles`, `#channels`, leases & outbound SSE wake-ups** |

> **Engineering Deep Dives:**
> - [Why Markdown Files Fail Coding Agents at Turn 500 (and What We Built on Postgres Instead)](https://memnos.net/blog-turn-500.html)
> - [How We Made Claude Code, Codex, and Gemini Coordinate Over Postgres (No Agent Framework)](https://memnos.net/blog-cross-harness.html)

![memnos supersession demo](docs/assets/supersession-demo.gif)

*It doesn't just remember — it knows what's true **now**: when a new fact contradicts an
old one, bi-temporal supersession closes the old fact out, and recall shows the transition.*

---

## Your AI remembers your repo. memnos remembers your team.

CLAUDE.md, Cursor rules, native model memory — all genuinely useful, and all the same
shape: **local and per-developer.** They sit on one machine, scoped to one repo or one
person's chat history. The knowledge that actually gets lost is *between* developers: the
decision a teammate made three sprints ago and why, the constraint nobody wrote down. That
never reaches the next engineer's agent.

memnos is one shared, governed memory the whole team's agents read and write — so a fact
one developer's agent learns is recallable by everyone else's, correctly attributed.

![Two Claude Code agents sharing one memnos memory](docs/assets/cc-team-memory.gif)

*Two **separate** Claude Code agents — different processes, different tokens, same
namespace (`ns=team:eng`). Alice's agent decides an auth approach; Bob's fresh agent (which
never saw her session) recalls it attributed **`by dev-alice`** and adds a constraint;
Alice's next turn picks up Bob's constraint, attributed **`by dev-bob`**. Bidirectional
shared memory across two real agents — server-stamped authorship (clients can't spoof it),
on your own Postgres, no LLM at recall time.*

The same proof at the CLI level, two `memnos` sessions on one namespace:

![Shared team memory across two memnos CLI sessions](docs/assets/team-memory-demo.gif)

*Dev Bob's `recall` returns the decision Dev Alice stored, attributed `by dev-alice` — one
governed namespace, attribution stamped by the server, not the payload.*

**How memory gets captured is honest about its limits:** deterministic both-sides on Claude
Code (lifecycle hooks) and on any base-URL-configurable client via `memnos proxy`; MCP
capture is discretionary (the model chooses when to call the tools); ChatGPT and Claude
Desktop can't be cleanly auto-captured (no base-URL override, no cert MITM) — MCP is the
path there. Details in [Integrations](#integrations).

The concept (the gap, and why attribution must be server-stamped) is in
[`docs/team-memory.md`](docs/team-memory.md); standing up one shared host with a scoped
token per developer is in [`docs/guides/team.md`](docs/guides/team.md).

---

## Quickstart

Install into an isolated environment (`uv` recommended; `pipx` works too — don't
`pip install` into your system Python):

```bash
uv tool install memnos        # no uv?  brew install uv   or
                              #         curl -LsSf https://astral.sh/uv/install.sh | sh

memnos setup                  # ← zero external dependencies by default: downloads embedded
                              #   PG + pgvector (~20-30 MB, macOS arm64 / Linux x86_64 /
                              #   Windows x86_64) — no Docker, no brew, no apt
                              # or: memnos setup --external (connect to YOUR existing Postgres)
                              # or: memnos setup --docker   (spin up a pgvector container)
memnos start                  # background server on http://127.0.0.1:8900
memnos app                    # launch native MEMNOS Desktop workspace
```

Bare `memnos setup` downloads a pre-built PostgreSQL 16 + pgvector binary into
`~/.memnos/embedded_pg/` on first run (same as the explicit `memnos setup --embedded` —
the flag still works, it's just the default now). No Docker, no `brew`, no `apt` — just
`uv tool install` and you're done. `memnos start` auto-restarts the embedded PG on every boot.
On a platform without an embedded build (anything other than the three above), it falls
back to the original interactive wizard automatically — `--docker`/`--external` always work
everywhere regardless.

Operate it like any daemon: `memnos status` / `stop` / `restart`; `memnos serve` runs in
the foreground for systemd/launchd/Docker; `memnos upgrade` updates in place;
`memnos autostart` installs a login service so the server survives reboots.

During first-time setup (`memnos setup`), `memnos` asks you in plain English to choose one
embedding mode before answering any queries (no silent background downloads or half-working
state):

1. **Use my own OpenAI key** — fastest setup, nothing to download; memory and query text is
   sent to OpenAI (`text-embedding-3-small`, 1536-d, key stored AES-256-GCM encrypted in Vault).
2. **Run it on this computer** — private and free (nothing leaves your machine); requires a
   one-time download of **~1 GB (~930 MB)** for the local multilingual neural embedding
   (`intfloat/multilingual-e5-small`, 384-d) and cross-encoder reranker
   (`cross-encoder/mmarco-mMiniLMv2-L12-H384-v1`) models (in CI/headless mode, confirm
   explicitly via `memnos setup embeddings --local --yes` or `memnos models pull --yes`).

For fact extraction without OpenAI, set `MEMNOS_EXTRACT_BASE_URL` to any OpenAI-compatible
endpoint (Ollama / vLLM / LM Studio). You can switch between OpenAI and local embeddings
anytime with `memnos migrate-embeddings`, which (like `memnos upgrade` and `memnos backup`)
automatically takes and verifies a full `0600` PostgreSQL backup (`pg_dump` + `pg_restore --list`)
before touching data. Embedded PostgreSQL installs (`memnos setup`) bundle `pg_dump` and
`pg_restore` automatically under `~/.memnos/embedded_pg`; for Docker or external PostgreSQL
hosts without client tools on `PATH`, install `libpq` / `postgresql-client` (or point
`MEMNOS_PG_BIN` at your PostgreSQL `bin/` folder).

Extraction depends on who is speaking. Every turn is stored verbatim and stays searchable.
From your own messages, memnos extracts decisions, preferences, rules, plans and personal
facts. From the assistant's replies, it keeps only decisions, concrete outcomes,
identifiers (PR/issue numbers, versions, SHAs, hosts) and explicit state changes, capped
per reply by `MEMNOS_ASSISTANT_FACT_CAP` (default 6). A fact the assistant repeats is not
counted as corroboration. To store facts about you under your name rather than a generic
"user", set `MEMNOS_USER_NAME`, for example `MEMNOS_USER_NAME="Ada Lovelace"`.

Full walkthrough: [`QUICKSTART.md`](QUICKSTART.md) · Windows:
[`docs/guides/windows.md`](docs/guides/windows.md) · everything else: `memnos --help`.

---

## What makes it different

- **Namespaces with real access control.** Every memory lives in a namespace (`user:alice`,
  `team:eng`, `proj:api`). Each person and each agent gets its own token, and a token reaches
  only the namespaces it was granted (read, write, or both) — checked on the server, not
  suggested in a prompt. Authorship is stamped from the authenticated token, so a request body
  can't claim to be someone else (`author` in the payload is ignored; tested). Tokens are
  individually revocable, and every call is audit-logged. Other memory layers scope with ids
  the caller passes on each request (mem0's `user_id`/`agent_id`/`app_id`/`run_id` are filters,
  per its docs) and enforce access at the project or key-owner level; memnos enforces it per
  namespace, per principal. See [memnos.net/why-memnos](https://memnos.net/why-memnos.html)
  for the full architecture review.
- **It knows what's true *now*.** Facts are bi-temporal (when it happened vs. when memnos
  learned it). Single-valued facts (`lives_in`, `works_at`) supersede on contradiction —
  by rule, not by asking an LLM — so "where do I live?" returns the current answer, with
  the old one closed out, dated, and still auditable.
- **One engine.** Everything lives in a single PostgreSQL + pgvector — no second vector
  store, no graph database to run, scale, secure, or back up.
- **No LLM at query time.** Recall is one embedding lookup (fully on-device in local
  mode), hybrid search (pgvector HNSW + BM25, fused with RRF), a local cross-encoder
  rerank, then quota/timeline/entity guarantees. No generative call — fast, cheap,
  deterministic.
- **Governed by default.** Token auth, namespace ACLs, audit log, usage/cost ledger,
  server-stamped author attribution, and an encrypted secret vault with ingest
  redaction — in the open-source build, not an enterprise tier.
- **Vendor-neutral, self-hosted.** Apache-2.0, your Postgres, your data, your LLM keys
  (never stored in plaintext). The REST API is an OpenAPI 3.1 contract enforced in CI;
  the CLI is smoke-tested on Linux, macOS, and Windows on every push.

memnos is a *governed memory engine and coordination bus*, not an agent framework. See
**[memnos.net/why-memnos](https://memnos.net/why-memnos.html)** for a full architecture comparison.

---

## Integrations

**Claude Code — install as a plugin** (no tokens written into your config):

```bash
uv tool install memnos && memnos setup      # embedded Postgres by default, no Docker
claude plugin marketplace add thameema/memnos && claude plugin install memnos@memnos
memnos claude-setup                         # creates your scoped token once; removes old baked-in hooks
```

The plugin supplies auto recall/save hooks, the MCP tools and `/memnos:memnos`. Hooks and the
MCP server read your token from `~/.memnos/config.json` (a scoped per-user token, created once
and reused), so rotating a token is one file, not four. Don't skip the last line: without it
the plugin falls back to the admin token (writes are attributed to `admin`, not you), and any
hooks an earlier `claude-setup` wrote into `settings.json` would run alongside the plugin's and
recall twice per prompt (`claude-setup` removes them, backups kept). GUI launches with a minimal
`PATH` can't find `memnos`; use `memnos claude-setup` without the plugin there (it writes an
absolute path).

One command wires memnos into any other agent — no manual config editing:

```bash
memnos agent-setup all --namespace auto  # auto-detect and wire every installed harness
memnos agent-setup claude-code           # Claude Code: MCP + hooks (auto recall/save) + /memnos
memnos agent-setup claude-desktop        # Claude Desktop
memnos agent-setup codex                 # Codex CLI
memnos agent-setup gemini-cli            # Gemini CLI
memnos agent-setup cursor                # Cursor
memnos agent-setup windsurf              # Windsurf
memnos agent-setup openclaw              # OpenClaw
memnos agent-setup hermes                # Hermes Agent (Nous Research)
memnos agent-setup omnigent --agent-dir <path>   # Omnigent (Databricks)
```

Each mints a scoped token, is idempotent, and backs up any file it edits.

**Omnigent server-wide capture** — a separate, additive command wires memnos into an
Omnigent *server's* own `--config` YAML (not a single agent) as a native `type: function`
policy, so every agent that server runs gets its assistant responses captured
automatically, with zero Omnigent source changes:

```bash
memnos server-setup omnigent --config <path-to-omnigent-server-config.yaml> --mode embedded   # or --mode central
```

Write-only (captures responses; does not recall/inject) and fails open (never blocks or
denies the live conversation). [Full guide, coverage caveats, and the embedded/central
config split →](docs/integrations/omnigent.md)

**Honest capture tiers** — clients differ in how reliably memory gets captured, and we'd
rather tell you than pretend otherwise:

1. **Deterministic (Claude Code):** lifecycle hooks auto-recall before each prompt and
   auto-save after — both your message and the assistant's reply. No model discretion.
   If the server is unreachable, turns are queued locally (`~/.memnos/offline_queue/`)
   and replayed automatically on next session start — no turns lost to transient downtime.
2. **Deterministic (any base-URL client) — `memnos proxy`:** point any OpenAI- or
   Anthropic-compatible client at the proxy
   (`ANTHROPIC_BASE_URL=http://127.0.0.1:8910`). It relays every request untouched
   (streaming included, keys forwarded, never stored) and captures both sides of each
   completed exchange, with agent-loop noise filtered out.
   [Guide + capability matrix](docs/guides/proxy.md).
3. **Deterministic, write-only, server-wide (Omnigent):** `memnos server-setup omnigent`
   captures every covered agent's assistant response automatically — no model discretion,
   no per-agent wiring. One-directional (no recall/injection — Omnigent has no
   turn-boundary hook for that) and narrower than "every response" for one class of
   session; see [the honest coverage caveats](docs/integrations/omnigent.md#what-actually-gets-captured).
4. **Discretionary (everything else):** MCP tools (`recall`, `recall_wide`, `remember`,
   `reconcile_claim`, …) — called when the model decides to. Useful, but not guaranteed.

Also: **REST** (`POST /remember`, `POST /recall` — Bearer token, namespace-scoped),
**CLI** (`memnos remember/recall`), and an **SDK** (`uv pip install memnos-sdk`) with
LangChain / LangGraph / LlamaIndex adapters. Client guides:
[`docs/guides/clients/`](docs/guides/clients/README.md).

REST, MCP, hooks, and the benchmark all run the **same engine** — there is one codebase,
not a benchmarked copy and a shipped copy.

---

## Desktop workspace & CLI administration

Launch the native **MEMNOS Desktop** workspace (`memnos app`) or manage everything from the
CLI: create namespaces, mint/revoke tokens, manage grants, inspect live `#channels` and
`@handles`, run **Ask MEMNOS** briefings, and store encrypted secrets. Every call is
token-authenticated, namespace-ACL'd, and audited.

```bash
memnos admin          # bootstrap or inspect your admin token
memnos app            # launch the native MEMNOS Desktop app
```

---

## Benchmarks (and how we report them)

### Single-Binary Engine, Latency & Security Bench (`v0.2.11`, `benchmarks/v029_engine_bench.py`)

Measured end-to-end against the shipping `memnos v0.2.11` binary + PostgreSQL 16 (`Darwin arm64`, 14 cores, `MEMNOS_EMBED_CHOICE=local`, **$0 LLM cost, 0 query-time LLM calls**). Raw JSON artifact: [`benchmarks/results/v0.2.11-engine-bench.json`](benchmarks/results/v0.2.11-engine-bench.json).

| Benchmark Suite | Measured Result (`v0.2.11`) | Why It Matters |
| :--- | :--- | :--- |
| **MCP Tool Profiles (`tools/list`)** | **`core`: 6 tools (~644 tok, `-84.8%`)** · `collab`: 19 tools (`-57.0%`) | Slashes per-turn prompt bloat vs exposing all 55 tools (~4,248 tok) |
| **6-Arm Local-Neural Recall (`n=60`)** | **`p50 = 164 ms`** (`p95 = 214 ms`), `412` avg tok, **`100%`** pin recall | Fast, bounded context with zero query-time LLM latency or API bills |
| **Zero-LLM `memnos relay` (`n=20`)** | **`p50 = 127.5 ms`** (`p95 = 178 ms`), **`100%`** secret redaction | Instant cross-session handoffs with secrets stripped deterministically |
| **Bounded `PreCompact` Hook (`n=30`)** | **`p50 = 161–202 ms`** flat across `256 KB`, `1 MB`, and **`5 MB`** logs | O(1) tail seek — never stalls or corrupts agent context compaction |
| **Rule Quarantine & Ed25519 Security** | **`5/5 (100%) PASS`**, signed-only recall **`p50 = 9.8 ms`** | Blocks prompt-injected rules & drops unsigned DB rows at read time |

See [`benchmarks/README.md`](benchmarks/README.md) for exact hardware, configuration, and one-command reproduce instructions (including `benchmarks/locomo_v029_http.py`).

### Coding-Agent Memory Bench (`benchmarks/coding_agent_bench.py`)

General chat benchmarks (LoCoMo, LongMemEval) don't test what actually breaks AI coding agents in real repositories: **code drifting away from stored decisions, architecture rules flipping across sprints, debugging fixes buried under status chatter, and cross-agent prompt injection.**

`benchmarks/coding_agent_bench.py` is a fast, deterministic, zero-LLM-cost capability and regression suite (24 test cases across 4 suites, ~2.1s against Postgres) that anyone can run locally without an API key:

| Suite | What It Tests | Static `CLAUDE.md` | Flat Vector Store | **memnos (`v0.1.60`)** |
| :--- | :--- | :---: | :---: | :---: |
| **1. Code-Drift Resilience** | Symbol modified in git, unchanged symbol in same file, deleted file, dot-dir path, traversal guard | 0/6 | 0/6 | **6/6 (100%)** |
| **2. Bi-Temporal Supersession** | Single-valued state flip (`Auth0`→`Clerk`), backdated history guard, stale-turn demotion, negation close-out, standalone pin retirement | 1/6 | 1/6 | **6/6 (100%)** |
| **3. Procedural `fix` Memory** | `Symptom/Cause/Fix/Verify` error-signal detection, rank boost over status chatter, `git` speaker weighting | 0/6 | 2/6 | **6/6 (100%)** |
| **4. Multi-Agent & Graph Hygiene** | `<memnos:peer_memory>` untrusted data envelope, XML breakout neutralization, 0% literal entity noise | 0/6 | 0/6 | **6/6 (100%)** |
| **Total** | **24 developer-memory scenarios (0 query-time LLM calls)** | **1/24 (4.2%)** | **3/24 (12.5%)** | **24/24 (100.0%)** |

```bash
python benchmarks/coding_agent_bench.py
```

### LongMemEval & LoCoMo (Conversational Memory)

**LongMemEval: 78.4%** on the full 500-question benchmark (gpt-4o answer + judge), run on
[MemoryBench](https://github.com/supermemoryai/memorybench) — a competitor's own open
harness. By category: single-session assistant facts 98.2%, user facts 92.9%,
knowledge-update tracking 78.2% (with 99% retrieval Hit@10 — the engine found the answer;
the answering model missed it), temporal reasoning 77.4%, multi-session 70.7%. The weak
spot, disclosed: single-session *preferences* 46.7% (n=30) — preference statements aren't
fact-shaped, and extraction underserves them today.

**LoCoMo (Full 10 Conversations, `n = 1,540`, `v0.2.11`):**

| Configuration (live HTTP `/remember` + `/recall`, `budget: "auto"`) | Query LLMs | **Standard Judge (Mem0 / EverMemOS)** | **Strict `gpt-4o` Judge** | **Hit@Context** | Predictions |
| :--- | :---: | :---: | :---: | :---: | :--- |
| **Zero-LLM `standard` + `gpt-4o-mini`** | **0** | **87.3%** *(Single-Hop `94.7%`, Multi-Hop `85.1%`)* | **73.8%** | **95.1%** | [`locomo-v0.2.11-zero-llm-4omini.json`](benchmarks/results/locomo-v0.2.11-zero-llm-4omini.json) |
| **Zero-LLM `standard` + `gpt-4.1`** | **0** | **92.2%** *(Single-Hop `96.3%`, Multi-Hop `90.8%`, Temporal `87.9%`)* | **83.0%** | **95.0%** | [`locomo-v0.2.11-zero-llm-41.json`](benchmarks/results/locomo-v0.2.11-zero-llm-41.json) |
| **Opt-in `mode: "deep"` + `gpt-4.1`** | 1–2 | **92.1%** *(Open-Domain `80.2%`, +5.2 pp)* | **82.0%** | **94.6%** | [`locomo-v0.2.11-deep-41.json`](benchmarks/results/locomo-v0.2.11-deep-41.json) |

*Mean context is `3,938` tokens (vs `26k+` full conversation). Every raw prediction file and [`regrade_judge.py`](benchmarks/regrade_judge.py) are checked into [`benchmarks/`](benchmarks/README.md).*

We care more about *credibility* than a big headline:

- **Setup:** full 10 conversations. Ingest → bi-temporal SPO fact extraction
  (gpt-4o-mini) + consolidation; retrieve via hybrid search (pgvector + BM25, RRF) +
  cross-encoder rerank + timeline / entity-guarantee arms — **no LLM at query time**;
  answer with the calling agent; judge with an LLM.
- **Judge transparency:** the score is judge-sensitive. On the *same answers* we measure
  a **strict ~44% / lenient 85–88%** band around the standard 64–65% — so you can see how
  much the judge prompt alone moves any published number.
- **Independent judging:** most published numbers are *self-judged* (the same vendor's
  model grades its own answers). We additionally score under an independent provider's
  judge (Claude grading GPT answers) to surface self-preference bias.
- **On comparisons:** headline numbers elsewhere are typically self-judged and sometimes
  on a *different* benchmark (e.g. DMR, not LoCoMo). We don't claim parity — we publish a
  reproducible harness.

**Reproduce:** `python benchmarks/locomo_eval.py --sample-ids 0,1,2,3,4,5,6,7,8,9`
(see [`benchmarks/`](benchmarks/README.md)).

*Every number above is reproducible from this repo — judge, rubric, and per-question
predictions all included.*

---

## How it works

```
Claude Code ─┐
Codex        ├─ MCP (stdio / Streamable HTTP) ─┐
Gemini CLI   │                                 │
Cursor       ─┘                                │
hooks / proxy ────────────────────────────────┼─► memnos server ──► PostgreSQL + pgvector (ONE engine)
REST / CLI / SDK ─────────────────────────────┘     ├─ 6-arm hybrid recall: pgvector HNSW + BM25 → RRF
                                                     │   → local cross-encoder rerank (NO LLM at query time)
                                                     ├─ bi-temporal supersession + git code_anchors drift alerts
                                                     ├─ coordination bus: @handles · #channels · leases · SSE wakeups
                                                     ├─ governance: token auth · namespace ACL · audit · usage
                                                     └─ encrypted secret vault (AES-256-GCM) + ingest redaction
```

**Write** (LLM at ingest only): a message becomes a verbatim raw turn **and** structured
bi-temporal SPO facts. Near-duplicate facts are deduplicated on the write path.
Single-valued attributes supersede on change; multi-valued ones (`did`, `visited`)
accumulate. Memories can be **typed**, and memories typed `constraint` are **pinned** —
injected into every recall in their namespace. Secrets are redacted before storage. An
offline "sleep" pass consolidates facts into entity dossiers, and `reconcile` re-runs
contradiction close-out across an existing namespace.

**Read** (no LLM): hybrid retrieval (pgvector HNSW + BM25, RRF-fused), cross-encoder
rerank, quota guarantees for raw-turn + fact coverage. Temporal questions add a
guaranteed entity **timeline**; entity questions add an **entity-guarantee** arm so
list/aggregation answers are complete. Recall is **grounded**: results carry their source
namespace, and provenance links trace facts back to the turns they came from.

---

## Security & operations

- **Auth:** opaque bearer tokens (SHA-256 hashed at rest; instantly revocable — not JWTs).
- **ACL:** every read/write is clamped to the principal's namespace grants.
- **Attribution:** the server stamps the authenticated principal as author — clients
  can't spoof it via the request body.
- **Audit + usage ledger:** who/what/when + per-op LLM cost.
- **Secret vault:** AES-256-GCM, value-refs (`secret://name`), key rotation. Resolvable
  over HTTP via `POST /secret/resolve`, authorized per-secret through a pseudo-namespace
  grant (`secret:name`) — see [`docs/api.md`](docs/api.md#secrets).
- **Redaction:** secret-shaped text is stripped from remembered messages before storage.
- **Health heuristic:** `memnos health` turns metrics into actionable findings.

> Local-first: the server binds `127.0.0.1`. Put a TLS reverse proxy in front for remote use.

---

## Status & limitations

memnos is **`v0.3.3`** and actively evolving. Honest scope, so you don't find out the hard way:

- **Single-org in OSS.** Namespaces and ACLs within one deployment — multi-tenant workspaces and managed hosting are coming in [Memnos Cloud](https://memnos.net/pricing.html#cloud-access).
- **Local-first.** Binds `127.0.0.1` by default; use Tailscale, WireGuard, or a TLS reverse proxy for remote access.
- **Advisory leases & wake cooldowns.** Work leases are advisory (agents cooperate by acquiring before editing), and idle wake-ups enforce anti-loop cooldowns and daily budgets.
- **Text only.** No image/audio/multimodal memory.
- **Fact extraction needs a model — but not necessarily OpenAI.** Point
  `MEMNOS_EXTRACT_BASE_URL` at any OpenAI-compatible endpoint (Ollama / vLLM / LM Studio)
  to run extraction locally and free, while embeddings stay on the private local-384 path.
  With nothing set, local mode still gives you embeddings + hybrid recall over verbatim
  turns — but no fact extraction, so no supersession or timelines.
- **Capture guarantees vary by client.** Deterministic only via Claude Code hooks or the
  proxy; plain MCP capture depends on the model choosing to call the tools (see
  [Integrations](#integrations)).
- **Benchmarked, not magic.** **78.4%** on LongMemEval (`500q`); on full 10-conversation LoCoMo (`1,540q`, **0 query-time LLMs**, `95.1%` Retrieval Hit@Context): **87.3%** (`gpt-4o-mini`) / **92.2%** (`gpt-4.1`) under the verbatim Mem0/EverMemOS `gpt-4o-mini` judge (**73.8%** / **83.0%** under our strict `gpt-4o` judge) — published with full dev/holdout splits and raw per-question predictions because judge prompts and calling-agent models move headlines substantially.

---

## License

Apache-2.0. The open-source build includes the full memory engine, coordination bus,
single-org self-hosting, and the native **MEMNOS Desktop** workspace (`memnos app`).
Multi-tenant workspaces, SSO/enterprise RBAC, KMS key management, and managed cloud
hosting are the commercial [Memnos Cloud](https://memnos.net/pricing.html) layer.
