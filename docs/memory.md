# memnos Governed Shared Memory Engine

> Persistent, auditable, token-efficient long-term memory for AI agents — built on a single PostgreSQL + pgvector database with hybrid recall, cross-encoder reranking, pinned ancestor rules, and zero LLM calls at query time.

Canonical URL: https://memnos.net/memory.md · Index: https://memnos.net/llms.txt

---

## Architecture Highlights

- **Single database, zero sprawl:** Vectors (`pgvector` HNSW), full-text search, bi-temporal facts (`valid_from` / `valid_to`), entity/relation graph, episodes, secret vault, and coordination state all live inside one PostgreSQL 16 database (embedded automatically or your own managed Postgres).
- **No LLM at recall time:** Retrieval fuses semantic embeddings, lexical search, Reciprocal Rank Fusion (RRF), temporal recency, and a local cross-encoder reranker — keeping recall fast, deterministic, and free of per-query LLM billing.
- **Server-signed provenance:** Every write is authenticated by a scoped bearer token (`mnk_...`), attributed to the verified principal by the server (never client-spoofable), and recorded in an audit log.

---

## Memory Types & Governance

| Type | Purpose |
|---|---|
| `fact` | Durable atomic facts extracted from conversations or stored directly |
| `decision` | Architectural and product choices (protected from automated noise compaction) |
| `fix` | Structured `Symptom / Cause / Fix / Verify` debugging knowledge with git blob anchors (`record_fix`) |
| `incident` | Production outages and root causes (protected from compaction) |
| `constraint` | Pinned rules (`[rules]`) that always inject into recall and support ancestor namespace inheritance (`proj` → `proj:*`) |
| `handoff` | Clean session checkpoints (branch, done, blockers, next step) so fresh sessions resume without `--resume` |
| `skill` | Reusable procedures and workflows |

### Key Governance Capabilities
- **Hierarchical Namespace ACLs:** Separate `org:acme:backend`, `proj:payments-sync`, and `user:alice` cleanly. Ancestor namespaces (e.g., `proj`) can share read-only pinned `[rules]` across every child `proj:*` workspace automatically.
- **Contradiction & Staleness Reconciliation (`reconcile_claim`):** Verify whether a local note or assumption is still current against newer superseding facts in memnos.
- **Architecture Corpus Checks (`corpus_ingest` / `corpus_check`):** Turn RFC-2119 rules (`MUST` / `SHALL` / `SHOULD`) from ADRs and design docs into searchable constraints you can check against code snippets or PR diffs in CI — deterministically, with no LLM.
- **AES-256-GCM Secret Vault & Ingest Redaction:** Store secrets encrypted with master-key rotation while automatically scrubbing credential patterns before text enters memory.

---

## Low-Token Recall & Zero-`--resume` Fresh Sessions (v0.2.8)

Long `--resume` conversations degrade quality and burn tokens. memnos makes fresh sessions effortless:

1. **Token-budgeted compact injection:** Hook recall enforces a configurable token budget, groups results cleanly (`[rules]`, `[facts]`, `[recent]`), deduplicates across `(namespace, full_text)` with `YYYY-MM-DD` dates, and filters wrapper noise before capture.
2. **Non-sliding 2-hour delta window:** Within an active session, memnos tracks already-injected facts and sends only *new* deltas on subsequent turns while always keeping pinned `[rules]` visible.
3. **Wake turn optimization (`pins_only`):** Automated wake turns skip redundant broad recall and inject only pinned constraints.
4. **Handoff checkpoints:** Save a `handoff` memory before exiting any session; open a brand-new session and pull the latest handoff in one call.

---

## Verified Accuracy, Latency & Security Benchmarks (v0.2.11)

- **Full 10-Conversation LoCoMo (`n = 1,540`, `5,882/5,882` turns, 0 errors, 0 query-time LLMs):**
  - `mode: "standard"` + `gpt-4o-mini`: **87.27%** (verbatim Mem0/EverMemOS judge) / **73.83%** (strict `gpt-4o`), **95.06% Hit@Context** (`95.06%` dev · `95.06%` holdout).
  - `mode: "standard"` + `gpt-4.1`: **92.21%** (verbatim Mem0/EverMemOS judge) / **82.99%** (strict `gpt-4o`), **95.00% Hit@Context**.
  - Opt-in `mode: "deep"` (`memnos recall --deep` / MCP `mode: "deep"`) + `gpt-4.1`: **92.14%** overall, lifting Open-Domain reasoning **+5.2 pp** (`75.0% → 80.2%`).
- **Default Local-Neural Latency & Security (`$0` local suite, 0 query-time LLMs):**
  - 6-arm local recall (`n = 60`): **`p50 = 164.0 ms`**, `60/60 (100%)` pinned-constraint recall.
  - `memnos relay`: **`p50 = 127.5 ms`**, `100%` secret redaction.
  - Bounded `PreCompact` hook: flat O(1) `161–202 ms` across `256 KB`, `1 MB`, and `5 MB` logs.
  - Rule Quarantine & Ed25519 Signed Rules: **`5/5 (100%) PASS`**, including read-time drop of directly SQL-injected unsigned rows.

Full interactive tables: https://memnos.net/benchmarks.html · Raw prediction JSONs: https://github.com/thameema/memnos/tree/master/benchmarks/results

---

## Self-Maintaining Storage & Verified Backups

- **`memnos optimize` (`--dry-run` / `--execute`):** Deterministically compacts wake noise, chatter, exact/near duplicates, and cold expired embeddings while **protecting** `decision`, `fix`, `incident`, and `preference` memories.
- **Opt-in idle/off-peak background optimizer:** Protected by a dedicated non-pooled PostgreSQL advisory lock, 24-hour cadence, bounded `VACUUM` timeouts, and an automatic pre-compaction verified database backup.
- **Mandatory verified backups (`keep=1`):** `memnos backup` and `memnos upgrade` run `pg_dump -Fc` + `pg_restore --list` verification before pruning previous dumps, ensuring a valid restore point is always on disk without unbounded growth.

See [Agent Quickstart](https://memnos.net/start.md) to get started in under 5 minutes.
