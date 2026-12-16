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

### Shipping `v0.2.9` Single-Binary HTTP Run (`2026-12-16`, n = 1,540)

Full 10 conversations (**5,882/5,882 turns, 0 errors**) reproduced **from scratch** directly against the shipping `memnos 0.2.9` HTTP server (`POST /remember` + `POST /episode/segment` + `POST /recall`) with `benchmarks/locomo_v029_http.py` (`gpt-4o-mini` extract · `text-embedding-3-small` 1536-d · local ONNX cross-encoder rerank · **0 query-time LLM calls** · `gpt-4o-mini` answer · `gpt-4o` judge; note `gpt-5-mini` from the earlier run was deprecated by OpenAI). Raw per-question predictions in [`results/locomo-v0.2.9-http.json`](results/locomo-v0.2.9-http.json):

| judge | single-hop | multi-hop | temporal | open-domain | **overall** | avg context | `/recall` p50 (12 workers) |
|-------|:---------:|:--------:|:--------:|:-----------:|:-----------:|:-----------:|:--------------------------:|
| gpt-4o | 27.3% (77/282) | 50.5% (162/321) | 32.3% (31/96) | 69.8% (587/841) | **55.7% (857/1540)** | **961 tok** (`p95 1,156`) | **784 ms** *(incl. OpenAI embed RTT)* |

> **Honest engineering notes:** (1) Answering used `gpt-4o-mini` (non-reasoning) because `gpt-5-mini` was deprecated — even so, `open-domain` rose to `69.8%` and `single-hop` to `27.3%`, with `<1k` mean retrieved tokens (vs `26k+` full-conversation context). (2) `temporal` (`32.3%`) reflects that `POST /remember` stamps `observed_at = now()` on HTTP writes (session dates were embedded in text rather than passed as historical `observed_at` timestamps as in the legacy Python driver below).

### Legacy Python Reference Run (`2026-06-09`, n = 1,542)

Full 10 conversations (n = 1,542), reproduced **from scratch** with
`python benchmarks/locomo_eval.py --sample-ids 0,1,2,3,4,5,6,7,8,9` on the config below
(gpt-4o-mini extract · text-embedding-3-small 1536-d · gpt-5-mini answer · gpt-4o judge).
Run date 2026-06-09, $1.81 — raw per-question predictions in
[`results/locomo-2026-06-09.json`](results/locomo-2026-06-09.json):

| judge | single-hop | multi-hop | temporal | open-domain | **overall** |
|-------|:---------:|:--------:|:--------:|:-----------:|:-----------:|
| gpt-4o | 26% (72/282) | 57% (182/321) | 46% (44/96) | 68% (574/841) | **57% (874/1542)** |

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

**Option A — Against the shipping `v0.2.9+` HTTP server (`benchmarks/locomo_v029_http.py`):**

```bash
export OPENAI_API_KEY=sk-...
python benchmarks/locomo_v029_http.py \
  --url http://127.0.0.1:8900 \
  --sample-ids 0,1,2,3,4,5,6,7,8,9 \
  --out benchmarks/results/locomo-v0.2.9.json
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
