#!/usr/bin/env python3
"""Re-grade any saved LoCoMo prediction JSON using the verbatim open-source
Mem0 / EverMemOS / MIRIX `ACCURACY_PROMPT` (`gpt-4o-mini`, temperature=0.0,
JSON `{"label": "CORRECT" | "WRONG"}`) for exact judge-matched apples-to-apples
comparison alongside our strict `gpt-4o` judge.

Usage:
    export OPENAI_API_KEY=sk-...
    python3 benchmarks/regrade_judge.py \
        benchmarks/results/locomo-v0.2.11-zero-llm-4omini.json \
        benchmarks/results/locomo-v0.2.11-zero-llm-41.json
"""
from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import sys
import time
import urllib.error
import urllib.request
from collections import defaultdict

# Verbatim open-source LoCoMo LLM-as-a-Judge prompt used by Mem0, MIRIX, and EverMemOS.
MEM0_ACCURACY_PROMPT = """
Your task is to label an answer to a question as 'CORRECT' or 'WRONG'. You will be given the following data:
    (1) a question (posed by one user to another user),
    (2) a 'gold' (ground truth) answer,
    (3) a generated answer
which you will score as CORRECT/WRONG.

The point of the question is to ask about something one user should know about the other user based on their prior conversations.
The gold answer will usually be a concise and short answer that includes the referenced topic, for example:
Question: Do you remember what I got the last time I went to Hawaii?
Gold answer: A shell necklace
The generated answer might be much longer, but you should be generous with your grading - as long as it touches on the same topic as the gold answer, it should be counted as CORRECT.

For time related questions, the gold answer will be a specific date, month, year, etc. The generated answer might be much longer or use relative time references (like "last Tuesday" or "next month"), but you should be generous with your grading - as long as it refers to the same date or time period as the gold answer, it should be counted as CORRECT. Even if the format differs (e.g., "May 7th" vs "7 May"), consider it CORRECT if it's the same date.

Now it's time for the real question:
Question: {question}
Gold answer: {gold_answer}
Generated answer: {generated_answer}

First, provide a short (one sentence) explanation of your reasoning, then finish with CORRECT or WRONG.
Do NOT include both CORRECT and WRONG in your response, or it will break the evaluation script.

Just return the label CORRECT or WRONG in a json format with the key as "label".
"""


def judge_one(api_key: str, model: str, q: str, gold: str, pred: str) -> int:
    url = "https://api.openai.com/v1/chat/completions"
    body = json.dumps({
        "model": model,
        "temperature": 0.0,
        "response_format": {"type": "json_object"},
        "messages": [
            {
                "role": "user",
                "content": MEM0_ACCURACY_PROMPT.format(
                    question=q, gold_answer=gold, generated_answer=pred
                ),
            }
        ],
    }).encode("utf-8")
    for attempt in range(5):
        req = urllib.request.Request(
            url,
            data=body,
            headers={
                "Authorization": f"Bearer {api_key}",
                "Content-Type": "application/json",
            },
            method="POST",
        )
        try:
            with urllib.request.urlopen(req, timeout=45) as resp:
                data = json.loads(resp.read().decode("utf-8"))
                content = data["choices"][0]["message"]["content"]
                label = str(json.loads(content).get("label", "")).strip().upper()
                return 1 if label == "CORRECT" else 0
        except Exception:
            if attempt == 4:
                raise
            time.sleep(1.5 * (attempt + 1))
    return 0


def regrade_file(path: str, api_key: str, model: str, workers: int, write_back: bool) -> dict:
    with open(path, "r", encoding="utf-8") as f:
        doc = json.load(f)
    preds = doc["predictions"]
    t0 = time.perf_counter()

    def _task(idx_p):
        idx, p = idx_p
        ok = judge_one(api_key, model, str(p["question"]), str(p["reference"]), str(p["prediction"]))
        return idx, ok

    results = [0] * len(preds)
    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as ex:
        for idx, ok in ex.map(_task, enumerate(preds)):
            results[idx] = ok

    for p, ok in zip(preds, results):
        p["mem0_judge_pass"] = ok

    tot = len(preds)
    ok_tot = sum(results)
    by_cat = defaultdict(list)
    for p, ok in zip(preds, results):
        by_cat[p["category"]].append(ok)

    dev = [ok for p, ok in zip(preds, results) if p["sample_id"] in (0, 1, 2)]
    hold = [ok for p, ok in zip(preds, results) if p["sample_id"] not in (0, 1, 2)]

    summary = {
        "judge_model": model,
        "judge_protocol": "mem0_evermemos_verbatim_accuracy_prompt",
        "overall_pct": round(100.0 * ok_tot / tot, 2),
        "correct": ok_tot,
        "total": tot,
        "dev_s0_s2_pct": round(100.0 * sum(dev) / len(dev), 2) if dev else 0.0,
        "holdout_s3_s9_pct": round(100.0 * sum(hold) / len(hold), 2) if hold else 0.0,
        "by_category": {
            c: {
                "correct": sum(v),
                "total": len(v),
                "pct": round(100.0 * sum(v) / len(v), 2),
            }
            for c, v in sorted(by_cat.items())
        },
        "elapsed_s": round(time.perf_counter() - t0, 1),
    }

    if write_back:
        doc["mem0_judge_summary"] = summary
        with open(path, "w", encoding="utf-8") as f:
            json.dump(doc, f, indent=2)

    print(f"\n=== {path} ===")
    strict_ok = sum(p["judge_pass"] for p in preds)
    print(f"Strict gpt-4o judge     : {strict_ok}/{tot} ({100.0 * strict_ok / tot:.2f}%)")
    print(f"Mem0/EverMemOS ({model}): {ok_tot}/{tot} ({summary['overall_pct']:.2f}%) | Dev {summary['dev_s0_s2_pct']:.2f}% | Holdout {summary['holdout_s3_s9_pct']:.2f}% [{summary['elapsed_s']}s]")
    for c in ["single_hop", "multi_hop", "temporal", "open_domain"]:
        if c in summary["by_category"]:
            r = summary["by_category"][c]
            print(f"  {c:12s}: {r['correct']:4d}/{r['total']:4d} ({r['pct']:5.2f}%)")
    return summary


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("files", nargs="+")
    ap.add_argument("--model", default="gpt-4o-mini")
    ap.add_argument("--workers", type=int, default=24)
    ap.add_argument("--write-back", action="store_true")
    args = ap.parse_args()
    api_key = os.environ.get("OPENAI_API_KEY", "").strip()
    if not api_key:
        sys.exit("OPENAI_API_KEY is required")
    for p in args.files:
        regrade_file(p, api_key, args.model, args.workers, args.write_back)


if __name__ == "__main__":
    main()
