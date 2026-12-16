#!/usr/bin/env python3
"""LoCoMo End-to-End Benchmark directly against the shipping `memnos` HTTP server (v0.2.9+).

Unlike the legacy Python-only `locomo_eval.py`, this driver exercises the EXACT shipping
single-binary `memnos` HTTP endpoints (`POST /remember`, `POST /consolidate`, `POST /recall`)
so accuracy, recall latency (`p50`/`p95` ms), and retrieved context tokens all reflect the
real production engine with zero query-time LLM calls.

Default locked config:
- Engine: shipping `memnos` single binary (OpenAI `text-embedding-3-small` 1536-d +
  `gpt-4o-mini` write-time SPO extraction + 6-arm hybrid Postgres HNSW/tsvector/RRF +
  local cross-encoder rerank; 0 LLM calls at query time)
- Answerer: `gpt-5-mini` (configurable via `--answer-model`, e.g. `gpt-4o-mini` or `gpt-5-mini`)
- Judge: `gpt-4o` (same YES/NO prompt as `LOCKED_BASELINE.md`)

Usage:
    python3 benchmarks/locomo_v029_http.py \
        --url http://127.0.0.1:18909 \
        --token "$ADMIN_TOKEN" \
        --sample-ids 0,1,2,3,4,5,6,7,8,9 \
        --out benchmarks/results/locomo-v0.2.9.json
"""
from __future__ import annotations

import argparse
import json
import os
import statistics
import time
import urllib.error
import urllib.request
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor, as_completed
from datetime import datetime, timezone

LOCOMO_URL = "https://raw.githubusercontent.com/snap-research/locomo/main/data/locomo10.json"
CATEGORY_MAP = {1: "single_hop", 2: "multi_hop", 3: "temporal", 4: "open_domain", 5: "adversarial"}
_GPT5 = ("gpt-5", "gpt-5-mini", "gpt-5-codex")

RELAXED_SYS = (
    "Use the retrieved memories as your primary evidence and reason over them "
    "to answer. It is fine to make a small, well-supported inference from the "
    "memories. Give your best concise answer (a short phrase). Only say "
    "'Not mentioned' if there is truly no relevant information."
)
JUDGE_PROMPT = (
    "Question: {q}\nReference answer: {exp}\nModel answer: {pred}\n"
    "Does the model answer convey the same key information as the reference "
    "(ignore wording/format; for list answers it must cover all items)? "
    "Reply with ONLY the word YES or NO."
)


def pct(vals: list[float], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((p / 100.0) * (len(s) - 1)))))
    return round(s[idx], 2)


def http_json(url: str, token: str | None = None, body: dict | None = None, timeout: int = 60) -> dict:
    data = json.dumps(body).encode("utf-8") if body is not None else None
    headers = {"User-Agent": "memnos-locomo-bench/0.2.9"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=headers, method="POST" if data is not None else "GET")
    for attempt in range(4):
        try:
            with urllib.request.urlopen(req, timeout=timeout) as r:
                return json.loads(r.read().decode("utf-8"))
        except urllib.error.HTTPError as e:
            err_body = e.read().decode("utf-8", errors="replace")
            if e.code in (429, 500, 502, 503, 504) and attempt < 3:
                time.sleep(1.5 * (attempt + 1))
                continue
            raise RuntimeError(f"HTTP {e.code} {url}: {err_body[:300]}") from e
        except Exception:
            if attempt < 3:
                time.sleep(1.0 * (attempt + 1))
                continue
            raise


def openai_chat(api_key: str, model: str, messages: list[dict], max_tokens: int = 120) -> tuple[str, dict]:
    payload: dict = {"model": model, "messages": messages}
    if model in _GPT5 or model.startswith("gpt-5"):
        payload["max_completion_tokens"] = max(1200, max_tokens)
    else:
        payload["temperature"] = 0
        payload["max_tokens"] = max_tokens
    resp = http_json("https://api.openai.com/v1/chat/completions", token=api_key, body=payload, timeout=90)
    txt = (resp["choices"][0]["message"].get("content") or "").strip()
    return txt, resp.get("usage") or {}


def load_locomo(cache_path: str) -> list[dict]:
    if os.path.isfile(cache_path):
        with open(cache_path, "r", encoding="utf-8") as f:
            return json.load(f)
    os.makedirs(os.path.dirname(os.path.abspath(cache_path)), exist_ok=True)
    data = http_json(LOCOMO_URL, timeout=60)
    with open(cache_path, "w", encoding="utf-8") as f:
        json.dump(data, f)
    return data


def ingest_sample(base_url: str, token: str, idx: int, sample: dict, ns: str, workers: int) -> dict:
    conv = sample["conversation"]
    sess_keys = sorted(
        [k for k in conv if k.startswith("session_") and not k.endswith("_date_time")],
        key=lambda k: int(k.split("_")[1]) if k.split("_")[1].isdigit() else 0,
    )
    turns = []
    for sk in sess_keys:
        dt_str = str(conv.get(f"{sk}_date_time", "")).strip()
        items = conv.get(sk)
        if not isinstance(items, list):
            continue
        for t in items:
            if not isinstance(t, dict) or not t.get("text"):
                continue
            spk = str(t.get("speaker", "user")).strip() or "user"
            txt = f"[{dt_str}] {spk}: {t['text']}" if dt_str else f"{spk}: {t['text']}"
            turns.append((sk, spk, txt))

    t0 = time.perf_counter()
    done = 0
    errors = 0

    def _send(item):
        sk, spk, txt = item
        http_json(
            base_url.rstrip("/") + "/remember",
            token=token,
            body={
                "namespace": ns,
                "session_id": sk,
                "speaker": spk,
                "text": txt,
                "extract": True,
                "async": False,
            },
            timeout=60,
        )

    with ThreadPoolExecutor(max_workers=workers) as ex:
        futs = [ex.submit(_send, item) for item in turns]
        for fut in as_completed(futs):
            try:
                fut.result()
                done += 1
            except Exception as e:
                errors += 1
                if errors <= 3:
                    print(f"[{idx}] ingest err: {e}", flush=True)

    # Trigger consolidation / episode segmentation if supported
    try:
        http_json(base_url.rstrip("/") + "/episode/segment", token=token, body={"namespace": ns}, timeout=60)
    except Exception:
        pass

    elapsed_s = round(time.perf_counter() - t0, 1)
    print(f"[{idx}] ingested {done}/{len(turns)} turns (err={errors}) in {elapsed_s}s -> {ns}", flush=True)
    return {"turns_total": len(turns), "turns_ingested": done, "errors": errors, "elapsed_s": elapsed_s}


def eval_sample(
    base_url: str,
    token: str,
    api_key: str,
    idx: int,
    sample: dict,
    ns: str,
    answer_model: str,
    judge_model: str,
    workers: int,
    max_chars: int,
) -> list[dict]:
    qa_list = [qa for qa in sample.get("qa", []) if qa.get("category") != 5]

    def _run_one(qi_qa):
        qi, qa = qi_qa
        q = str(qa["question"])
        exp = str(qa.get("answer", ""))
        cat = CATEGORY_MAP.get(qa.get("category"), "unknown")

        t0 = time.perf_counter()
        rec = http_json(
            base_url.rstrip("/") + "/recall",
            token=token,
            body={"namespace": ns, "query": q, "max_chars": max_chars, "compact": False},
            timeout=30,
        )
        recall_ms = (time.perf_counter() - t0) * 1000.0
        ctx = rec.get("context", "")
        srv_ms = (rec.get("timings_ms") or {}).get("total_ms")

        pred, ans_usage = openai_chat(
            api_key,
            answer_model,
            [
                {"role": "system", "content": RELAXED_SYS},
                {"role": "user", "content": f"Memories:\n{ctx}\n\nQuestion: {q}\nAnswer:"},
            ],
            max_tokens=120,
        )
        j_txt, _ = openai_chat(
            api_key,
            judge_model,
            [{"role": "user", "content": JUDGE_PROMPT.format(q=q, exp=exp, pred=pred)}],
            max_tokens=4,
        )
        ok = 1 if j_txt.upper().startswith("YES") else 0
        return {
            "sample_id": idx,
            "qa_index": qi,
            "category": cat,
            "question": q,
            "reference": exp,
            "prediction": pred,
            "judge_pass": ok,
            "recall_wall_ms": round(recall_ms, 2),
            "recall_server_ms": srv_ms,
            "context_chars": len(ctx),
            "context_est_tokens": round(len(ctx) / 4.0, 1),
            "answer_prompt_tokens": ans_usage.get("prompt_tokens", 0),
        }

    rows = []
    with ThreadPoolExecutor(max_workers=workers) as ex:
        futs = [ex.submit(_run_one, (qi, qa)) for qi, qa in enumerate(qa_list)]
        for fut in as_completed(futs):
            rows.append(fut.result())
    rows.sort(key=lambda r: r["qa_index"])
    hits = sum(r["judge_pass"] for r in rows)
    p50 = pct([r["recall_wall_ms"] for r in rows], 50)
    p95 = pct([r["recall_wall_ms"] for r in rows], 95)
    print(f"[{idx}] scored {hits}/{len(rows)} ({100.0*hits/max(1,len(rows)):.1f}%) | recall p50={p50}ms p95={p95}ms", flush=True)
    return rows


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--url", required=True)
    ap.add_argument("--token", required=True)
    ap.add_argument("--sample-ids", default="0,1,2,3,4,5,6,7,8,9")
    ap.add_argument("--answer-model", default="gpt-4o-mini")
    ap.add_argument("--judge-model", default="gpt-4o")
    ap.add_argument("--max-chars", type=int, default=6000)
    ap.add_argument("--ingest-workers", type=int, default=6)
    ap.add_argument("--eval-workers", type=int, default=8)
    ap.add_argument("--skip-ingest", action="store_true")
    ap.add_argument("--cache", default="/tmp/locomo10.json")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    api_key = os.environ.get("OPENAI_API_KEY", "").strip()
    if not api_key:
        cfg_p = os.path.expanduser("~/.memnos/config.json")
        if os.path.isfile(cfg_p):
            api_key = (json.load(open(cfg_p)).get("openai") or "").strip()
    if not api_key:
        raise SystemExit("OPENAI_API_KEY required")

    health = http_json(args.url.rstrip("/") + "/healthz", token=args.token, timeout=10)
    dataset = load_locomo(args.cache)
    sids = [int(x.strip()) for x in args.sample_ids.split(",") if x.strip()]

    t_start = time.perf_counter()
    ingest_stats = {}
    all_rows = []
    for idx in sids:
        ns = f"locomo_v029:s{idx}"
        if not args.skip_ingest:
            ingest_stats[str(idx)] = ingest_sample(args.url, args.token, idx, dataset[idx], ns, args.ingest_workers)
        rows = eval_sample(
            args.url,
            args.token,
            api_key,
            idx,
            dataset[idx],
            ns,
            args.answer_model,
            args.judge_model,
            args.eval_workers,
            args.max_chars,
        )
        all_rows.extend(rows)

    by_cat = defaultdict(lambda: [0, 0])
    for r in all_rows:
        by_cat[r["category"]][0] += r["judge_pass"]
        by_cat[r["category"]][1] += 1

    total_ok = sum(r["judge_pass"] for r in all_rows)
    total_n = len(all_rows)
    wall_lat = [r["recall_wall_ms"] for r in all_rows]
    srv_lat = [float(r["recall_server_ms"]) for r in all_rows if r.get("recall_server_ms") is not None]
    ctx_tok = [r["context_est_tokens"] for r in all_rows]

    summary = {
        "memnos_health": health,
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "sample_ids": sids,
        "config": {
            "extractor": "gpt-4o-mini (via memnos /remember)",
            "embeddings": "text-embedding-3-small (1536-d)",
            "query_time_llm_calls": 0,
            "answer_model": args.answer_model,
            "judge_model": args.judge_model,
            "max_chars": args.max_chars,
        },
        "overall": {
            "correct": total_ok,
            "total": total_n,
            "accuracy_pct": round(100.0 * total_ok / max(1, total_n), 2),
        },
        "by_category": {
            cat: {
                "correct": ok,
                "total": n,
                "accuracy_pct": round(100.0 * ok / max(1, n), 2),
            }
            for cat, (ok, n) in sorted(by_cat.items())
        },
        "recall_latency_ms": {
            "wall_p50": pct(wall_lat, 50),
            "wall_p95": pct(wall_lat, 95),
            "wall_mean": round(statistics.mean(wall_lat), 2) if wall_lat else 0.0,
            "server_p50": pct(srv_lat, 50) if srv_lat else None,
            "server_p95": pct(srv_lat, 95) if srv_lat else None,
        },
        "context_tokens": {
            "mean_est_tokens": round(statistics.mean(ctx_tok), 1) if ctx_tok else 0.0,
            "p95_est_tokens": pct(ctx_tok, 95),
        },
        "elapsed_s": round(time.perf_counter() - t_start, 1),
        "ingest_stats": ingest_stats,
        "predictions": all_rows,
    }

    os.makedirs(os.path.dirname(os.path.abspath(args.out)), exist_ok=True)
    with open(args.out, "w", encoding="utf-8") as f:
        json.dump(summary, f, indent=2)

    print("\n=== LoCoMo v0.2.9 Summary ===")
    print(json.dumps({k: v for k, v in summary.items() if k != "predictions"}, indent=2))
    print(f"Saved full predictions -> {args.out}")


if __name__ == "__main__":
    main()
