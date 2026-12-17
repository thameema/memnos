# memnos benchmarks

## v0.2.11 Single-Binary Engine, Latency & Security Benchmarks

Conversational QA benchmarks alone don't measure the engineering properties that govern daily coding-agent workflows: **MCP tool-surface token overhead, live 6-arm hybrid recall latency with zero query-time LLMs, zero-LLM session handoff speed, bounded `PreCompact` hook latency on large transcripts, and read-time cryptographic rule enforcement.**

`benchmarks/v029_engine_bench.py` runs 5 live end-to-end suites directly against the shipping `memnos v0.2.11` binary + PostgreSQL 16 + `pgvector` at **$0 LLM cost** (`MEMNOS_EMBED_CHOICE=local` with `intfloat/multilingual-e5-small` + `cross-encoder/mmarco-mMiniLMv2-L12-H384-v1`, 0 query-time LLM calls, 0 external API calls).

**Latest run** (`2026-12-17`, `memnos v0.2.11`, `Darwin arm64`, 14 cores) — raw verified artifact in [`results/v0.2.11-engine-bench.json`](results/v0.2.11-engine-bench.json):

| Suite | Metric | Measured Result (`v0.2.11`) |
| :--- | :--- | :--- |
| **1. MCP Tool Profiles (`tools/list` stdio)** | `core` profile (`6` tools) | **`2,579 B` (~644 tokens) — `-84.8%`** vs `full` (`55` tools, ~4,248 tokens) |
| | `collab` profile (`19` tools) | **`7,315 B` (~1,828 tokens) — `-57.0%`** vs `full` |
| **2. 6-Arm Local-Neural Hybrid Recall** | Server total (`n=60`, `0` query-time LLMs) | **`p50 = 164.0 ms`**, **`p95 = 214.0 ms`** (`min 125 ms`, `max 239 ms`) |
| | Wall HTTP round-trip (`n=60`) | **`p50 = 183.3 ms`**, **`p95 = 253.3 ms`** |
| | Mean returned context & pin accuracy | **`412.4` est. tokens** (`1,649.6` chars), **`60/60 (100.0%)`** pinned constraints |
| **3. Zero-LLM `memnos relay`** | End-to-end CLI wall time (`n=20`) | **`p50 = 127.5 ms`**, **`p95 = 177.9 ms`**, **`100%`** secret redaction, `0` LLMs |
| **4. Bounded `PreCompact` Hook** | `256 KB` JSONL transcript (`n=10`) | **`p50 = 198.1 ms`**, `100%` exit 0 + silent stdout |
| | `1 MB` JSONL transcript (`n=10`) | **`p50 = 160.8 ms`**, `100%` exit 0 + silent stdout |
| | `5 MB` JSONL transcript (`n=10`, 20× size) | **`p50 = 202.4 ms`** — flat **O(1)** tail-seek latency |
| **5. Rule Quarantine & Ed25519 Signed Rules** | Quarantine, 403 guards, read-time SQL-injection drop | **`5/5 (100%) PASS`** — unsigned/injected rules dropped before recall |
| | `signed_only` Ed25519 verify + recall (`n=20`) | **`p50 = 9.84 ms`**, **`p95 = 16.56 ms`** |

> **Security verification catch:** Suite 5's direct Postgres SQL-injection probe (inserting an unsigned `memory_type='constraint'` row into a `signed_only=true` namespace while bypassing the API) initially exposed a read-time leak where non-pin recall arms (`ann_fts`, `ent_arm`, `tl_arm`) could still surface injected constraint rows outside `pinned_constraints`. All non-pin recall arms now exclude `memory_type = 'constraint'` at the SQL layer so constraints can only enter recall through verified `pinned_constraints`.

### Reproduce the `v0.2.11` Engine Suite ($0, no API key)

```bash
# Start a local Postgres+pgvector instance and memnos server (local neural models)
python benchmarks/v029_engine_bench.py \
  --bin "$(which memnos)" \
  --url http://127.0.0.1:8900 \
  --token "$MEMNOS_TOKEN" \
  --dsn postgresql://memnos:...@127.0.0.1:5432/memnos \
  --out benchmarks/results/v0.2.11-engine-bench.json
```

---

## Conversational Memory Benchmarks — What a benchmark is (and what it isn't)

A **benchmark** is a fixed, public dataset of questions with known answers, run through a
memory system end-to-end, and scored by a judge. It measures one thing: **given a long
conversation, how often can the system recall the right fact to answer a question about it.**

A benchmark number is only meaningful with its **setup attached** — which dataset, which
models did the extraction / answering, and *who judged the answers*. The same answers can
score 44% or 88% depending only on how strict the judge's prompt is. So we publish the
**full configuration and the judge**, not just a headline. We deliberately do **not** put a
competitor comparison here: published numbers elsewhere use different datasets, different
judges, and are usually self-judged, so a side-by-side table would mislead more than inform.
We report *our* result, reproducibly, and let you run it yourself.

## The dataset — LoCoMo

[LoCoMo](https://github.com/snap-research/locomo) is a long-conversation memory benchmark:
10 multi-session conversations and **1,542** QA pairs across four scored question types —
**single-hop** (one fact), **multi-hop** (connect several facts), **temporal** (reason about
dates/order) and **open-domain** (world knowledge grounded in the conversation). A 5th
"adversarial / unanswerable" category is excluded from scoring.

## Latest result

### Full 10-Conversation Single-Stretch HTTP Runs (`2026-12-17`, build `61707e5`, n = 1,540, `5,882/5,882` turns, 0 errors)

All runs below executed in **one continuous stretch from a fresh, empty PostgreSQL 16 + `pgvector` database** against the shipping `memnos` HTTP server (`POST /remember` + `POST /episode/segment` + `POST /consolidate` + `POST /recall`, `build: 61707e5`) via [`locomo_v029_http.py`](locomo_v029_http.py). Ingest used `gpt-4o-mini` (`Conversation` profile + 3-turn coreference window) and `text-embedding-3-small` (1536-d) with local ONNX cross-encoder reranking.

Every run is dual-graded and published transparently under **both** judges:
1. **Strict `gpt-4o` judge** — our conservative internal bar (penalizes partial/wording mismatches).
2. **Verbatim Mem0 / EverMemOS `gpt-4o-mini` judge** ([`regrade_judge.py`](regrade_judge.py)) — the exact open-source `ACCURACY_PROMPT` used by published LoCoMo leaderboards, enabling direct judge-matched comparison.

| Configuration (`v0.2.11`, `budget: "auto"`, `max_chars=16000`) | Query LLMs | Single-Hop (841) *(Mem0 / Strict)* | Multi-Hop (282) *(Mem0 / Strict)* | Temporal (321) *(Mem0 / Strict)* | Open-Domain (96) *(Mem0 / Strict)* | **Overall — Mem0 `gpt-4o-mini` Judge** | **Overall — Strict `gpt-4o`** | Holdout `s3..s9` *(n=1,155, Mem0)* | Raw Predictions |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| **Zero-LLM `standard` + `gpt-4o-mini`** | **0** | 94.7% / 86.4% | 85.1% / 50.0% | 78.8% / 71.0% | 57.3% / 42.7% | **87.27%** *(Dev 90.4%)* | **73.83%** | **86.23%** | [`locomo-v0.2.11-zero-llm-4omini.json`](results/locomo-v0.2.11-zero-llm-4omini.json) |
| **Zero-LLM `standard` + `gpt-4.1`** | **0** | **96.3% / 90.8%** | **90.8%** / 63.1% | **87.9% / 83.8%** | 75.0% / **69.8%** | **92.21%** *(Dev 94.8%)* | **82.99%** | **91.34%** | [`locomo-v0.2.11-zero-llm-41.json`](results/locomo-v0.2.11-zero-llm-41.json) |
| **Opt-in `mode: "deep"` + `gpt-4.1`** | 1–2 | 96.2% / 89.9% | 89.0% / **63.5%** | **87.9%** / 82.2% | **80.2%** / 66.7% | **92.14%** *(Dev 95.1%)* | **82.01%** | **91.17%** | [`locomo-v0.2.11-deep-41.json`](results/locomo-v0.2.11-deep-41.json) |

#### Retrieval Recall Telemetry (`Hit@Context` across all 1,540 questions, `mode: "standard"`, 0 query-time LLMs)

Measured deterministically against LoCoMo gold evidence turn IDs (`source_ref`) before the answering LLM runs:

| Category (n) | **Hit@Context (ANY gold turn)** | **Hit@Context (ALL gold turns)** | Hit@Pool (ANY / ALL) |
| :--- | :---: | :---: | :---: |
| **Single-Hop** (`841`) | **97.38%** | **95.72%** | **97.62% / 95.96%** |
| **Temporal** (`321`) | **96.88%** | **95.02%** | **96.88% / 95.02%** |
| **Multi-Hop** (`282`) | **93.62%** | **54.61%** *(56.03% in `deep`)* | **93.62% / 56.03%** |
| **Open-Domain** (`96`) | **72.92%** | **52.08%** *(53.12% in `deep`)* | **72.92% / 52.08%** |
| **All 10 Conversations (`1,540`)** | **95.06%** *(Dev **95.06%** · Holdout **95.06%**)* | **85.32%** | **95.19% / 85.71%** |

> **Engineering & methodology notes:**
> 1. **Official LoCoMo categories:** Aligned to the official LoCoMo integer schema (`1 = multi-hop [282]`, `2 = temporal [321]`, `3 = open-domain [96]`, `4 = single-hop [841]`).
> 2. **Core retrieval architecture (`v0.2.11`, zero query-time LLMs by default):**
>    - **Resilient lexical + vector hybrid search:** AND-first FTS with Unicode-preserving stemmed OR fallback (`ts_rank_cd`) across `semantic`, `raw_turns`, and `episodic`, fused with `pgvector` HNSW via RRF.
>    - **Historical write fidelity:** `POST /remember` supports historical `observed_at`, optional `source_ref`, opt-in `profile: "conversation"` with 3-turn prior-session coreference resolution, and word-boundary relative-date grounding.
>    - **Token-based predicate supersession:** Clean token/phrase matching prevents false-positive overwrites on multi-valued predicates.
>    - **Zero-LLM Stage-2 expansion + balanced context budgeting (`budget: "auto"`):** Provenance-linked turns, `±1` adjacent session turns via indexed `LATERAL` lookup, predicate-sibling facts, 2nd-hop bridge entities, and chronologically deduplicated entity `[profile]` rollups (wrapped in untrusted `<memnos:peer_memory>` envelopes for peer-authored items) are scored into the cross-encoder rerank head alongside 4-way parallel summarized session episodes (`~3,938` avg tokens vs `26k+` full conversation).
>    - **Opt-in `mode: "deep"` (`memnos recall --deep`, MCP `recall(mode="deep")`, Desktop Ask MEMNOS):** Adds parallel multi-query decomposition + a Round-2 sufficiency & missing-hop check, lifting Open-Domain accuracy by **+5.2 pp** (`75.0% → 80.2%`, Mem0 judge) while keeping default `mode: "standard"` at **0 query-time LLM calls** and 2.4× lower latency (`1,539 ms` vs `3,690 ms`).
> 3. **Dev vs. Holdout validation:** Development used only conversations `s0..s2` (`n=385`); holdout `s3..s9` (`n=1,155`) was held out until final evaluation (`95.06%` Hit@Context on `gpt-4o-mini`; `91.34%` on `gpt-4.1` and `86.23%` on `gpt-4o-mini` under the Mem0 judge).
> 4. **Clean provenance:** All `5,882/5,882` turns ingested with **0 errors** into one fresh PG16 database on `build: 61707e5`. Every prediction artifact records per-question `judge_pass` (strict `gpt-4o`), `mem0_judge_pass` (verbatim Mem0/EverMemOS `gpt-4o-mini`), and `hit_any_ctx` / `hit_all_ctx`.

### How it runs (no LLM at query time)

- **Write:** each conversation is ingested into a throwaway namespace — verbatim raw turns
  **plus** bi-temporal SPO facts extracted by `gpt-4o-mini`, with single-valued
  supersession; embeddings are `text-embedding-3-small` (1536-d).
- **Read:** hybrid retrieval (`pgvector` HNSW + FTS via `tsvector`, fused with RRF) → Stage-2
  provenance/neighbor/sibling expansion → local ONNX cross-encoder rerank → section-balanced
  context assembly. **No LLM is used at retrieval time in default `mode: "standard"`.**
- **Answer:** the retrieved context block is handed to the answerer model (the *calling
  agent* in production: `gpt-4o-mini` or `gpt-4.1`).
- **Judge:** graded transparently under both the verbatim open-source Mem0 / EverMemOS
  `gpt-4o-mini` judge (`benchmarks/regrade_judge.py`) and our strict `gpt-4o` judge.

The benchmark and the shipping product run the **same single binary** — there is no separate
"benchmark build."

## Reproduce LoCoMo

Prerequisite: a running Postgres+pgvector and an `OPENAI_API_KEY`. From the repo root:

```bash
export OPENAI_API_KEY=sk-...
# Full 10 conversations with gpt-4o-mini (87.27% Mem0 judge / 73.83% strict, 0 query LLMs):
python benchmarks/locomo_v029_http.py \
  --url http://127.0.0.1:8900 \
  --token "$MEMNOS_TOKEN" \
  --sample-ids 0,1,2,3,4,5,6,7,8,9 \
  --summarize-episodes \
  --budget auto --max-chars 16000 \
  --answer-model gpt-4o-mini --prompt-mode neutral \
  --out benchmarks/results/locomo-zero-llm-4omini.json

# Re-evaluate the same ingested DB with gpt-4.1 (92.21% Mem0 judge / 82.99% strict, 0 query LLMs):
python benchmarks/locomo_v029_http.py \
  --url http://127.0.0.1:8900 \
  --token "$MEMNOS_TOKEN" \
  --sample-ids 0,1,2,3,4,5,6,7,8,9 \
  --skip-ingest --budget auto --max-chars 16000 \
  --answer-model gpt-4.1 --prompt-mode neutral \
  --out benchmarks/results/locomo-zero-llm-41.json

# Dual-grade with verbatim Mem0 / EverMemOS gpt-4o-mini judge:
python benchmarks/regrade_judge.py --write-back \
  benchmarks/results/locomo-zero-llm-4omini.json \
  benchmarks/results/locomo-zero-llm-41.json
```
