#!/usr/bin/env python3
"""LoCoMo End-to-End Benchmark directly against the shipping `memnos` HTTP server.

Exercises the EXACT shipping single-binary `memnos` HTTP endpoints
(`POST /remember`, `POST /episode/segment`, `POST /consolidate`, `POST /recall`)
so accuracy, Retrieval Hit@Context, recall latency (`p50`/`p95` ms), and retrieved
context tokens all reflect the real production engine with zero query-time LLM calls.

True LoCoMo category map (matching the official LoCoMo paper / dataset):
  1 = multi_hop, 2 = temporal, 3 = open_domain, 4 = single_hop, 5 = adversarial (excluded)

Usage:
    python3 benchmarks/locomo_v029_http.py \
        --url http://127.0.0.1:18917 \
        --token "$ADMIN_TOKEN" \
        --sample-ids 0,1,2 \
        --answer-model gpt-4o-mini \
        --judge-model gpt-4o \
        --max-chars 10000 \
        --out benchmarks/results/locomo-dev-s012.json
"""
from __future__ import annotations

import argparse
import json
import os
import re
import statistics
import time
import urllib.error
import urllib.request
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor, as_completed
from datetime import datetime, timedelta, timezone

LOCOMO_URL = "https://raw.githubusercontent.com/snap-research/locomo/main/data/locomo10.json"
CATEGORY_MAP = {1: "multi_hop", 2: "temporal", 3: "open_domain", 4: "single_hop", 5: "adversarial"}
_GPT5 = ("gpt-5", "gpt-5-mini", "gpt-5-codex")

# Exact baseline prompt from LOCKED_BASELINE.md / v0.2.9 (used for clean ablation with --prompt-mode baseline)
BASELINE_SYS = (
    "Use the retrieved memories as your primary evidence and reason over them "
    "to answer. It is fine to make a small, well-supported inference from the "
    "memories. Give your best concise answer (a short phrase). Only say "
    "'Not mentioned' if there is truly no relevant information."
)
# Neutral domain-agnostic prompt (zero dataset literals or section-tag hints)
NEUTRAL_SYS = (
    "Use the retrieved memories as your primary evidence and reason carefully over them "
    "to answer. Pay attention to timestamps and relative time offsets when answering date "
    "questions. Include all distinct relevant items concisely when a question asks for a list "
    "or multiple items. It is fine to make a concise, well-supported inference from the memories. "
    "Only say 'Not mentioned' if there is truly no relevant information."
)
JUDGE_PROMPT = (
    "Question: {q}\nReference answer: {exp}\nModel answer: {pred}\n"
    "Does the model answer convey the same key information as the reference "
    "(ignore wording/format; for list answers it must cover all items)? "
    "Reply with ONLY the word YES or NO."
)

_MONTHS = {
    "january": 1, "february": 2, "march": 3, "april": 4, "may": 5, "june": 6,
    "july": 7, "august": 8, "september": 9, "october": 10, "november": 11, "december": 12,
}
_LOCOMO_DT_RE = re.compile(
    r"(?:(\d{1,2}):(\d{2})\s*(am|pm)\s+on\s+)?(\d{1,2})\s+([A-Za-z]+),?\s+(\d{4})",
    re.IGNORECASE,
)


def parse_locomo_dt(dt_str: str, fallback: datetime) -> datetime:
    m = _LOCOMO_DT_RE.search(dt_str or "")
    if not m:
        return fallback
    hh = int(m.group(1)) if m.group(1) else 12
    mm = int(m.group(2)) if m.group(2) else 0
    ampm = (m.group(3) or "").lower()
    if ampm == "pm" and hh < 12:
        hh += 12
    elif ampm == "am" and hh == 12:
        hh = 0
    day = int(m.group(4))
    mon = _MONTHS.get(m.group(5).lower(), 1)
    yr = int(m.group(6))
    try:
        return datetime(yr, mon, day, hh, mm, 0, tzinfo=timezone.utc)
    except ValueError:
        return fallback


def pct(vals: list[float], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((p / 100.0) * (len(s) - 1)))))
    return round(s[idx], 2)


def http_json(url: str, token: str | None = None, body: dict | None = None, timeout: int = 90) -> dict:
    data = json.dumps(body).encode("utf-8") if body is not None else None
    headers = {"User-Agent": "memnos-locomo-bench/0.2.10"}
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


def openai_chat(api_key: str, model: str, messages: list[dict], max_tokens: int = 180) -> tuple[str, dict]:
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


def ingest_sample(
    base_url: str,
    token: str,
    idx: int,
    sample: dict,
    ns: str,
    session_workers: int,
    summarize_episodes: bool,
) -> tuple[dict, dict[int, str]]:
    """Ingest sequentially WITHIN each session (so prior-turn coreference & timestamps are exact),
    while parallelizing across sessions of a conversation."""
    conv = sample["conversation"]
    sess_keys = sorted(
        [k for k in conv if k.startswith("session_") and not k.endswith("_date_time")],
        key=lambda k: int(k.split("_")[1]) if k.split("_")[1].isdigit() else 0,
    )
    base_fallback = datetime(2023, 1, 1, 12, 0, 0, tzinfo=timezone.utc)
    sessions = []
    for si, sk in enumerate(sess_keys):
        dt_str = str(conv.get(f"{sk}_date_time", "")).strip()
        sess_dt = parse_locomo_dt(dt_str, base_fallback + timedelta(days=14 * si))
        items = conv.get(sk)
        if not isinstance(items, list):
            continue
        sess_turns = []
        for ti, t in enumerate(items):
            if not isinstance(t, dict) or not t.get("text"):
                continue
            spk = str(t.get("speaker", "user")).strip() or "user"
            dia_id = str(t.get("dia_id", "")).strip()
            ts_iso = (sess_dt + timedelta(seconds=ti * 30)).strftime("%Y-%m-%dT%H:%M:%SZ")
            body_text = str(t["text"]).strip()
            cap = str(t.get("blip_caption") or "").strip()
            if cap:
                body_text = f"{body_text} [shared photo: {cap}]"
            txt = f"[{dt_str}] {spk}: {body_text}" if dt_str else f"{spk}: {body_text}"
            sess_turns.append((sk, spk, dia_id, ts_iso, txt))
        if sess_turns:
            sessions.append((sk, sess_turns))

    total_turns = sum(len(st) for _, st in sessions)
    t0 = time.perf_counter()
    done = 0
    errors = 0
    facts_written = 0
    zero_fact_turns = 0
    turn_id_to_dia: dict[int, str] = {}

    def _ingest_session(sess_item):
        sk, sturns = sess_item
        s_done = 0
        s_err = 0
        s_facts = 0
        s_zero = 0
        s_map: dict[int, str] = {}
        for _, spk, dia_id, ts_iso, txt in sturns:
            res = None
            last_err = None
            for attempt in range(4):
                try:
                    res = http_json(
                        base_url.rstrip("/") + "/remember",
                        token=token,
                        body={
                            "namespace": ns,
                            "session_id": sk,
                            "speaker": spk,
                            "text": txt,
                            "observed_at": ts_iso,
                            "source_ref": dia_id or None,
                            "profile": "conversation",
                            "extract": True,
                            "async": False,
                        },
                        timeout=90,
                    )
                    break
                except Exception as e:
                    last_err = e
                    if attempt < 3:
                        time.sleep(1.5 * (attempt + 1))
            if res is not None:
                s_done += 1
                fw = int(res.get("facts_written") or 0)
                s_facts += fw
                if fw == 0:
                    s_zero += 1
                tid = res.get("turn_id")
                if tid is not None and dia_id:
                    s_map[int(tid)] = dia_id
            else:
                s_err += 1
                if s_err <= 2:
                    print(f"[{idx}/{sk}] ingest err: {last_err}", flush=True)
        return s_done, s_err, s_facts, s_zero, s_map

    with ThreadPoolExecutor(max_workers=session_workers) as ex:
        futs = [ex.submit(_ingest_session, s) for s in sessions]
        for fut in as_completed(futs):
            d_n, e_n, f_n, z_n, m = fut.result()
            done += d_n
            errors += e_n
            facts_written += f_n
            zero_fact_turns += z_n
            turn_id_to_dia.update(m)

    # Segment ALL sessions into episodes (paginating until episodes == 0) + consolidate
    total_episodes = 0
    for _ in range(10):
        try:
            er = http_json(
                base_url.rstrip("/") + "/episode/segment",
                token=token,
                body={"namespace": ns, "max_episodes": 100, "summarize": summarize_episodes},
                timeout=240,
            )
            ep_n = int(er.get("episodes") or 0)
            total_episodes += ep_n
            if ep_n == 0:
                break
        except Exception as e:
            print(f"[{idx}] episode/segment err: {e}", flush=True)
            break

    try:
        http_json(base_url.rstrip("/") + "/consolidate", token=token, body={"namespace": ns}, timeout=120)
    except Exception:
        pass

    elapsed_s = round(time.perf_counter() - t0, 1)
    print(
        f"[{idx}] ingested {done}/{total_turns} turns (err={errors}, facts={facts_written}, "
        f"zero_fact={zero_fact_turns}, episodes={total_episodes}) in {elapsed_s}s -> {ns}",
        flush=True,
    )
    stats = {
        "turns_total": total_turns,
        "turns_ingested": done,
        "errors": errors,
        "facts_written": facts_written,
        "facts_per_turn": round(facts_written / max(1, done), 2),
        "zero_fact_turns": zero_fact_turns,
        "episodes": total_episodes,
        "elapsed_s": elapsed_s,
    }
    return stats, turn_id_to_dia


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
    budget_mode: str,
    recall_mode: str,
    prompt_mode: str,
    turn_id_to_dia: dict[int, str],
    retrieval_only: bool,
) -> list[dict]:
    qa_list = [qa for qa in sample.get("qa", []) if qa.get("category") != 5]
    sys_prompt = BASELINE_SYS if prompt_mode == "baseline" else NEUTRAL_SYS

    def _run_one(qi_qa):
        qi, qa = qi_qa
        q = str(qa["question"])
        exp = str(qa.get("answer", ""))
        cat = CATEGORY_MAP.get(qa.get("category"), "unknown")
        gold_ev = [str(e).strip() for e in (qa.get("evidence") or []) if str(e).strip()]

        body = {
            "namespace": ns,
            "query": q,
            "max_chars": max_chars,
            "compact": False,
        }
        if budget_mode:
            body["budget"] = budget_mode
        if recall_mode and recall_mode != "standard":
            body["mode"] = recall_mode

        t0 = time.perf_counter()
        rec = http_json(base_url.rstrip("/") + "/recall", token=token, body=body, timeout=60)
        recall_ms = (time.perf_counter() - t0) * 1000.0
        ctx = rec.get("context", "")
        srv_ms = (rec.get("timings_ms") or {}).get("total_ms")
        arms = rec.get("arms") or {}

        # Measure exact Retrieval Hit@Context via rendered injected_keys -> source_ref / source_turn_ids
        injected = set(rec.get("injected_keys") or [])
        mems = rec.get("memories") or []
        ctx_dia_ids: set[str] = set()
        pool_dia_ids: set[str] = set()
        for m in mems:
            kind = m.get("kind")
            mid = m.get("id")
            key = f"{kind}:{mid}"
            in_ctx = (not injected) or (key in injected)
            dids: set[str] = set()
            if kind == "turn":
                sref = m.get("source_ref")
                if sref:
                    dids.add(str(sref))
                elif mid is not None and int(mid) in turn_id_to_dia:
                    dids.add(turn_id_to_dia[int(mid)])
            elif kind == "fact":
                for tid in (m.get("source_turn_ids") or []):
                    if int(tid) in turn_id_to_dia:
                        dids.add(turn_id_to_dia[int(tid)])
            pool_dia_ids.update(dids)
            if in_ctx:
                ctx_dia_ids.update(dids)

        ev_set = set(gold_ev)
        hit_any_ctx = int(bool(ev_set & ctx_dia_ids)) if ev_set else 0
        hit_all_ctx = int(ev_set.issubset(ctx_dia_ids)) if ev_set else 0
        hit_any_pool = int(bool(ev_set & pool_dia_ids)) if ev_set else 0
        hit_all_pool = int(ev_set.issubset(pool_dia_ids)) if ev_set else 0

        if retrieval_only:
            pred, ans_usage, ok = "", {}, 0
        else:
            pred, ans_usage = openai_chat(
                api_key,
                answer_model,
                [
                    {"role": "system", "content": sys_prompt},
                    {"role": "user", "content": f"Memories:\n{ctx}\n\nQuestion: {q}\nAnswer:"},
                ],
                max_tokens=300,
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
            "gold_evidence": gold_ev,
            "hit_any_ctx": hit_any_ctx,
            "hit_all_ctx": hit_all_ctx,
            "hit_any_pool": hit_any_pool,
            "hit_all_pool": hit_all_pool,
            "recall_wall_ms": round(recall_ms, 2),
            "recall_server_ms": srv_ms,
            "context_chars": len(ctx),
            "context_est_tokens": round(len(ctx) / 4.0, 1),
            "answer_prompt_tokens": ans_usage.get("prompt_tokens", 0),
            "arms": arms,
        }

    rows = []
    with ThreadPoolExecutor(max_workers=workers) as ex:
        futs = [ex.submit(_run_one, (qi, qa)) for qi, qa in enumerate(qa_list)]
        for fut in as_completed(futs):
            rows.append(fut.result())
    rows.sort(key=lambda r: r["qa_index"])
    hits = sum(r["judge_pass"] for r in rows)
    h_any = sum(r["hit_any_ctx"] for r in rows)
    h_all = sum(r["hit_all_ctx"] for r in rows)
    p50 = pct([r["recall_wall_ms"] for r in rows], 50)
    p95 = pct([r["recall_wall_ms"] for r in rows], 95)
    print(
        f"[{idx}] QA {hits}/{len(rows)} ({100.0*hits/max(1,len(rows)):.1f}%) | "
        f"Hit@Ctx any={100.0*h_any/max(1,len(rows)):.1f}% all={100.0*h_all/max(1,len(rows)):.1f}% | "
        f"recall p50={p50}ms p95={p95}ms",
        flush=True,
    )
    return rows


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--url", required=True)
    ap.add_argument("--token", required=True)
    ap.add_argument("--sample-ids", default="0,1,2,3,4,5,6,7,8,9")
    ap.add_argument("--ns-prefix", default="locomo_sota")
    ap.add_argument("--answer-model", default="gpt-4o-mini")
    ap.add_argument("--judge-model", default="gpt-4o")
    ap.add_argument("--max-chars", type=int, default=10000)
    ap.add_argument("--budget", default="auto")
    ap.add_argument("--recall-mode", default="standard", choices=["standard", "deep"])
    ap.add_argument("--prompt-mode", default="neutral", choices=["baseline", "neutral"])
    ap.add_argument("--session-workers", type=int, default=6)
    ap.add_argument("--eval-workers", type=int, default=10)
    ap.add_argument("--summarize-episodes", action="store_true")
    ap.add_argument("--skip-ingest", action="store_true")
    ap.add_argument("--retrieval-only", action="store_true")
    ap.add_argument("--cache", default="/tmp/locomo10.json")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    api_key = os.environ.get("OPENAI_API_KEY", "").strip()
    if not api_key and not args.retrieval_only:
        raise SystemExit("OPENAI_API_KEY required")

    health = http_json(args.url.rstrip("/") + "/healthz", token=args.token, timeout=10)
    dataset = load_locomo(args.cache)
    sids = [int(x.strip()) for x in args.sample_ids.split(",") if x.strip()]

    t_start = time.perf_counter()
    ingest_stats = {}
    all_rows = []
    map_cache_path = os.path.join(os.path.dirname(os.path.abspath(args.cache)), f"{args.ns_prefix}_tid_map.json")
    saved_maps: dict[str, dict[str, str]] = {}
    if os.path.isfile(map_cache_path):
        try:
            saved_maps = json.load(open(map_cache_path, "r", encoding="utf-8"))
        except Exception:
            saved_maps = {}
    for idx in sids:
        ns = f"{args.ns_prefix}:s{idx}"
        tid_map: dict[int, str] = {}
        if not args.skip_ingest:
            st, tid_map = ingest_sample(
                args.url,
                args.token,
                idx,
                dataset[idx],
                ns,
                args.session_workers,
                args.summarize_episodes,
            )
            ingest_stats[str(idx)] = st
            saved_maps[str(idx)] = {str(k): v for k, v in tid_map.items()}
            with open(map_cache_path, "w", encoding="utf-8") as mf:
                json.dump(saved_maps, mf)
        else:
            tid_map = {int(k): v for k, v in saved_maps.get(str(idx), {}).items()}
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
            args.budget,
            args.recall_mode,
            args.prompt_mode,
            tid_map,
            args.retrieval_only,
        )
        all_rows.extend(rows)

    by_cat = defaultdict(lambda: [0, 0, 0, 0])  # [qa_ok, total, hit_any_ctx, hit_all_ctx]
    for r in all_rows:
        c = by_cat[r["category"]]
        c[0] += r["judge_pass"]
        c[1] += 1
        c[2] += r["hit_any_ctx"]
        c[3] += r["hit_all_ctx"]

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
            "extractor": "gpt-4o-mini (Conversation profile + 3-turn context window)",
            "embeddings": "text-embedding-3-small (1536-d)",
            "query_time_llm_calls": "1-2 (decompose + sufficiency check)" if args.recall_mode == "deep" else 0,
            "recall_mode": args.recall_mode,
            "prompt_mode": args.prompt_mode,
            "answer_model": args.answer_model,
            "judge_model": args.judge_model,
            "max_chars": args.max_chars,
            "budget": args.budget,
            "summarize_episodes": args.summarize_episodes,
        },
        "overall": {
            "correct": total_ok,
            "total": total_n,
            "accuracy_pct": round(100.0 * total_ok / max(1, total_n), 2),
            "hit_any_ctx_pct": round(100.0 * sum(r["hit_any_ctx"] for r in all_rows) / max(1, total_n), 2),
            "hit_all_ctx_pct": round(100.0 * sum(r["hit_all_ctx"] for r in all_rows) / max(1, total_n), 2),
            "hit_any_pool_pct": round(100.0 * sum(r["hit_any_pool"] for r in all_rows) / max(1, total_n), 2),
            "hit_all_pool_pct": round(100.0 * sum(r["hit_all_pool"] for r in all_rows) / max(1, total_n), 2),
        },
        "by_category": {
            cat: {
                "correct": ok,
                "total": n,
                "accuracy_pct": round(100.0 * ok / max(1, n), 2),
                "hit_any_ctx_pct": round(100.0 * ha / max(1, n), 2),
                "hit_all_ctx_pct": round(100.0 * hl / max(1, n), 2),
            }
            for cat, (ok, n, ha, hl) in sorted(by_cat.items())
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

    print("\n=== LoCoMo Summary ===")
    print(json.dumps({k: v for k, v in summary.items() if k != "predictions"}, indent=2))
    print(f"Saved full predictions -> {args.out}")


if __name__ == "__main__":
    main()
