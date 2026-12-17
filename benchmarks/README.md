# memnos benchmarks

## v0.2.9 Single-Binary Engine, Latency & Security Benchmarks

Conversational QA benchmarks alone don't measure the engineering properties that govern daily coding-agent workflows: **MCP tool-surface token overhead, live 6-arm hybrid recall latency with zero query-time LLMs, zero-LLM session handoff speed, bounded `PreCompact` hook latency on large transcripts, and read-time cryptographic rule enforcement.**

`benchmarks/v029_engine_bench.py` runs 5 live end-to-end suites directly against the shipping `memnos v0.2.9` binary + PostgreSQL 16 + `pgvector` at **$0 LLM cost** (`MEMNOS_EMBED_CHOICE=local` with `intfloat/multilingual-e5-small` + `cross-encoder/mmarco-mMiniLMv2-L12-H384-v1`, 0 query-time LLM calls, 0 external API calls).

**Latest run** (`2026-12-16`, `memnos 0.2.9`, `Darwin arm64`, 14 cores) — raw verified artifact in [`results/v0.2.9-engine-bench.json`](results/v0.2.9-engine-bench.json):

| Suite | Metric | Measured Result (`v0.2.9`) |
| :--- | :--- | :--- |
| **1. MCP Tool Profiles (`tools/list` stdio)** | `core` profile (`6` tools) | **`2,351 B` (~587 tokens) — `-86.0%`** vs `full` (`55` tools, ~4,191 tokens) |
| | `collab` profile (`19` tools) | **`7,087 B` (~1,771 tokens) — `-57.7%`** vs `full` |
| **2. 6-Arm Local-Neural Hybrid Recall** | Server total (`n=60`, `0` query-time LLMs) | **`p50 = 164.0 ms`**, **`p95 = 194.0 ms`** (`min 115 ms`, `max 259 ms`) |
| | Wall HTTP round-trip (`n=60`) | **`p50 = 171.9 ms`**, **`p95 = 214.7 ms`** |
| | Mean returned context & pin accuracy | **`414.9` est. tokens** (`1,659.5` chars), **`60/60 (100.0%)`** pinned constraints |
| **3. Zero-LLM `memnos relay`** | End-to-end CLI wall time (`n=20`) | **`p50 = 138.0 ms`**, **`p95 = 198.3 ms`**, **`100%`** secret redaction, `0` LLMs |
| **4. Bounded `PreCompact` Hook** | `256 KB` JSONL transcript (`n=10`) | **`p50 = 191.7 ms`**, `100%` exit 0 + silent stdout |
| | `1 MB` JSONL transcript (`n=10`) | **`p50 = 189.9 ms`**, `100%` exit 0 + silent stdout |
| | `5 MB` JSONL transcript (`n=10`, 20× size) | **`p50 = 192.1 ms`** — flat **O(1)** tail-seek latency |
| **5. Rule Quarantine & Ed25519 Signed Rules** | Quarantine, 403 guards, read-time SQL-injection drop | **`5/5 (100%) PASS`** — unsigned/injected rules dropped before recall |
| | `signed_only` Ed25519 verify + recall (`n=20`) | **`p50 = 7.44 ms`**, **`p95 = 12.80 ms`** |

> **Security verification catch:** Suite 5's direct Postgres SQL-injection probe (inserting an unsigned `memory_type='constraint'` row into a `signed_only=true` namespace while bypassing the API) initially exposed a read-time leak where non-pin recall arms (`ann_fts`, `ent_arm`, `tl_arm`) could still surface injected constraint rows outside `pinned_constraints`. All non-pin recall arms now exclude `memory_type = 'constraint'` at the SQL layer so constraints can only enter recall through verified `pinned_constraints`.

### Reproduce the `v0.2.9` Engine Suite ($0, no API key)

```bash
# Start a local Postgres+pgvector instance and memnos server (local neural models)
python benchmarks/v029_engine_bench.py \
  --memnos-bin "$(which memnos)" \
  --url http://127.0.0.1:8900 \
  --dsn postgresql://memnos:...@127.0.0.1:5432/memnos \
  --out benchmarks/results/v0.2.9-engine-bench.json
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

| Run (`build: 61707e5`, `budget: "auto"`, `max_chars=16000`) | Query LLMs | Single-Hop (841) *(Strict / Mem0)* | Multi-Hop (282) *(Strict / Mem0)* | Temporal (321) *(Strict / Mem0)* | Open-Domain (96) *(Strict / Mem0)* | **Overall — Strict `gpt-4o`** | **Overall — Mem0 `gpt-4o-mini` Judge** | Holdout `s3..s9` *(n=1,155, Mem0)* | Raw Predictions |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| **`v0.2.9` baseline** (`gpt-4o-mini`, `baseline` prompt, 961 tok) | **0** | 69.8% / — | 27.3% / — | 50.5% / — | 32.3% / — | **55.65%** | — | — | [`locomo-v0.2.9-http.json`](results/locomo-v0.2.9-http.json) |
| **Engine + 4× budget** (`gpt-4o-mini`, identical `baseline` prompt) | **0** | 79.6% / 88.5% | 36.9% / 70.6% | 70.4% / 72.6% | 35.4% / 41.7% | **67.08%** *(+11.4 pp)* | **78.96%** | 77.92% | [`locomo-v0.2.11-zero-llm-baseline-4omini.json`](results/locomo-v0.2.11-zero-llm-baseline-4omini.json) |
| **Zero-LLM `standard` + `gpt-4o-mini`** (`neutral` prompt) | **0** | 86.4% / 94.7% | 50.0% / 85.1% | 71.0% / 78.8% | 42.7% / 57.3% | **73.83%** *(+18.2 pp)* | **87.27%** *(Dev 90.4%)* | **86.23%** | [`locomo-v0.2.11-zero-llm-4omini.json`](results/locomo-v0.2.11-zero-llm-4omini.json) |
| **Zero-LLM `standard` + `gpt-4.1`** (`neutral` prompt) | **0** | **90.8% / 96.3%** | 63.1% / **90.8%** | **83.8% / 87.9%** | **69.8%** / 75.0% | **82.99%** *(+27.3 pp)* | **92.21%** *(Dev 94.8%)* | **91.34%** | [`locomo-v0.2.11-zero-llm-41.json`](results/locomo-v0.2.11-zero-llm-41.json) |
| **Opt-in `mode: "deep"` + `gpt-4.1`** (`neutral` prompt) | 1–2 | 89.9% / 96.2% | **63.5%** / 89.0% | 82.2% / **87.9%** | 66.7% / **80.2%** | **82.01%** | **92.14%** *(Dev 95.1%)* | **91.17%** | [`locomo-v0.2.11-deep-41.json`](results/locomo-v0.2.11-deep-41.json) |

#### Retrieval Recall Telemetry (`Hit@Context` across all 1,540 questions, `mode: "standard"`, 0 query-time LLMs)

Measured deterministically against LoCoMo gold evidence turn IDs (`source_ref`) before the answering LLM runs:

| Category (n) | **Hit@Context (ANY gold turn)** | **Hit@Context (ALL gold turns)** | Hit@Pool (ANY / ALL) |
| :--- | :---: | :---: | :---: |
| **Single-Hop** (`841`) | **97.38%** | **95.72%** | **97.62% / 95.96%** |
| **Temporal** (`321`) | **96.88%** | **95.02%** | **96.88% / 95.02%** |
| **Multi-Hop** (`282`) | **93.62%** | **54.61%** *(56.03% in `deep`)* | **93.62% / 56.03%** |
| **Open-Domain** (`96`) | **72.92%** | **52.08%** *(53.12% in `deep`)* | **72.92% / 52.08%** |
| **All 10 Conversations (`1,540`)** | **95.06%** *(Dev **95.06%** · Holdout **95.06%**)* | **85.32%** | **95.19% / 85.71%** |

> **Honest engineering & methodology notes:**
> 1. **Official LoCoMo category mapping corrected:** The earlier `v0.2.9` and `2026-06-09` tables swapped the four category labels relative to LoCoMo's integer schema (`1 = multi-hop [282]`, `2 = temporal [321]`, `3 = open-domain [96]`, `4 = single-hop [841]`). Every row above is aligned to the true LoCoMo categories.
> 2. **What moved the score (general-purpose engine upgrades, zero dataset hacks):**
>    - **Lexical FTS arm resurrection:** `websearch_to_tsquery` previously ANDed every word in multi-word natural-language questions, returning 0 FTS rows on the vast majority of conversational queries. Adding an AND-first + Unicode-preserving stemmed OR fallback restored full lexical recall across `semantic`, `raw_turns`, and `episodic`.
>    - **Historical `observed_at` + explicit `Conversation` extraction + 3-turn context window:** `POST /remember` now accepts historical `observed_at`, optional `source_ref`, and opt-in `profile: "conversation"` with prior-session coreference resolution and deterministic relative-date grounding.
>    - **Token-based predicate supersession:** Replaced substring cue matching in predicate supersession (eliminating false-positive supersessions on predicates like `encourages` / `delivered_to` / `manages_team`).
>    - **Zero-LLM Stage-2 expansion + opt-in balanced context budgeting (`budget: "auto"`):** Provenance-linked turns, `±1` adjacent session turns via indexed `LATERAL` lookup, predicate-sibling facts, 2nd-hop bridge entities, and chronologically deduplicated entity `[profile]` rollups (wrapped in untrusted `<memnos:peer_memory>` envelopes for peer-authored items) are scored into the cross-encoder rerank head alongside summarized session episodes (`~3,938` avg tokens vs `26k+` full conversation).
>    - **Opt-in `mode: "deep"` (`memnos recall --deep`, MCP `recall(mode="deep")`, Desktop Ask MEMNOS):** Adds parallel multi-query decomposition + a Round-2 sufficiency & missing-hop check. On LoCoMo, `mode: "deep"` lifted **Open-Domain by +5.2 pp** (`75.0% → 80.2%`, Mem0 judge) and Multi-Hop `Hit@ALL` (`54.6% → 56.0%`), while proving that **0-LLM `mode: "standard"`** already hits **92.21%** overall (`82.99%` strict `gpt-4o`) at 2.4× lower latency (`1,539 ms` vs `3,690 ms`) and `$0` query-time LLM cost.
> 3. **Dev vs. Holdout split:** Tuning used only conversations `s0..s2` (`n=385`); holdout `s3..s9` (`n=1,155`) was held out until final evaluation. On the fresh `61707e5` standard runs, `Hit@Context` is `94.81%–95.06%` dev vs `94.98%–95.06%` holdout (`95.06%` / `95.06%` on `gpt-4o-mini`), and QA accuracy tracks within `3.5–4.2 pp` under the Mem0 judge (`3.7–5.5 pp` under the strict `gpt-4o` judge — within sampling variance at `n=385`).
> 4. **Clean single-stretch provenance:** All `5,882/5,882` turns ingested with **0 errors** into one fresh PG16 database on `build: 61707e5`. Every prediction artifact records `build: 61707e5`, per-question `judge_pass` (strict `gpt-4o`), `mem0_judge_pass` (verbatim Mem0/EverMemOS `gpt-4o-mini`), and `hit_any_ctx` / `hit_all_ctx`.
> 5. **Zero-regression default/hook latency:** Verified on `build: 61707e5` in [`results/v0.2.11-engine-bench.json`](results/v0.2.11-engine-bench.json) — default local-neural recall keeps `max_cap = 16`, 0 query-time LLMs, and **5/5 (100%)** Ed25519/quarantine security checks passing.

### Legacy Python Reference Run (`2026-06-09`, n = 1,542)

Full 10 conversations (n = 1,542), reproduced **from scratch** with
`python benchmarks/locomo_eval.py --sample-ids 0,1,2,3,4,5,6,7,8,9` on the config below
(gpt-4o-mini extract · text-embedding-3-small 1536-d · gpt-5-mini answer · gpt-4o judge; category labels corrected to official LoCoMo schema).
Run date 2026-06-09, $1.81 — raw per-question predictions in
[`results/locomo-2026-06-09.json`](results/locomo-2026-06-09.json):

| judge | single-hop (841) | multi-hop (282) | temporal (321) | open-domain (96) | **overall** |
|-------|:---------:|:--------:|:--------:|:-----------:|:-----------:|
| gpt-4o | 68% (574/841) | 26% (72/282) | 57% (182/321) | 46% (44/96) | **57% (874/1542)** |

This is what the **one-command public reproduce actually produces** end-to-end, judged by
gpt-4o, via the same recall path production uses. The reranker runs on ONNX Runtime
(`fastembed`) — no torch — and produces the **same ranking** as the previous torch backend
(bit-identical ordering), so this is the same retrieval pipeline, lighter.

> **On variance, honestly.** Fact extraction + consolidation are LLM calls (gpt-4o-mini) and
> are not deterministic — independent from-scratch ingests of the same data scored **57%, 58%
> and 61%** under the same gpt-4o judge. So the reproducible figure is a **57–61% band**, not a
> single point; we publish the run whose predictions we can show you. The score is also
> judge-sensitive: on the *same answers*, a strict → lenient judge prompt sweeps roughly
> **44% → 57% → 85%**, which is why we always name the judge. We'd rather report a 57% you can
> rerun than a headline you can't.

### How it runs (no LLM at query time)

- **Write:** each conversation is ingested into a throwaway namespace — verbatim raw turns
  **plus** bi-temporal SPO facts extracted by `gpt-4o-mini`, with single-valued
  supersession; embeddings are `text-embedding-3-small` (1536-d).
- **Read:** hybrid retrieval (pgvector HNSW + BM25 via tsvector, fused with RRF) → a local
  cross-encoder rerank → quota (raw ⊕ facts) + a guaranteed timeline arm (temporal) + an
  entity-guarantee arm (aggregation). **No LLM is used at retrieval time.**
- **Answer:** the retrieved context block is handed to the answerer model (the *calling
  agent* in production; `gpt-5-mini` in this run).
- **Judge:** an LLM (gpt-4o) grades each answer against the gold answer (YES/NO same key
  information).

The benchmark and the shipping product run the **same engine** (`core` / `MemnosMemory`) —
there is no separate "benchmark build."

## Reproduce LoCoMo

Prerequisite: a running Postgres+pgvector and an `OPENAI_API_KEY` (the run calls OpenAI for
extraction, embeddings and answering). From the repo root:

**Option A — Against the shipping HTTP server (`benchmarks/locomo_v029_http.py`, 0 query-time LLMs):**

```bash
export OPENAI_API_KEY=sk-...
# Full 10 conversations with gpt-4o-mini answerer (73.25% overall, 95.26% Hit@Context):
python benchmarks/locomo_v029_http.py \
  --url http://127.0.0.1:8900 \
  --sample-ids 0,1,2,3,4,5,6,7,8,9 \
  --summarize-episodes \
  --budget auto --max-chars 16000 \
  --answer-model gpt-4o-mini --prompt-mode neutral \
  --out benchmarks/results/locomo-zero-llm-4omini.json

# Re-evaluate the same ingested DB with gpt-4.1 calling agent (82.21% overall) or baseline prompt (66.49%):
python benchmarks/locomo_v029_http.py \
  --url http://127.0.0.1:8900 \
  --sample-ids 0,1,2,3,4,5,6,7,8,9 \
  --skip-ingest --budget auto --max-chars 16000 \
  --answer-model gpt-4.1 --prompt-mode neutral \
  --out benchmarks/results/locomo-zero-llm-41.json
```

**Option B — Legacy Python reference driver (`benchmarks/locomo_eval.py`):**

```bash
export MEMNOS_DSN=postgresql://memnos:...@localhost:5432/memnos
export OPENAI_API_KEY=sk-...
python benchmarks/locomo_eval.py --sample-ids 0,1,2,3,4,5,6,7,8,9
```

Defaults match the locked config (`gpt-4o-mini` extract, `gpt-5-mini` answer, gpt-4o + claude
judges). It downloads LoCoMo, ingests into `locomo:<id>` namespaces, answers every QA pair,
and prints per-category and overall accuracy under each judge. See
[`LOCKED_BASELINE.md`](LOCKED_BASELINE.md) for the exact pinned configuration and notes.
