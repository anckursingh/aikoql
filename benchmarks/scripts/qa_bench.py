#!/usr/bin/env python3
"""LongMemEval QA accuracy: does better retrieval become a better answer? Same reader and judge for every system.

  qa_bench.py DATA.json --binary AIKOQL --key-file FILE [--per-type 20] [--types knowledge-update,temporal-reasoning]
                        [--cap-usd 5] [--out qa.json]

Per question the haystack's user turns go into (a) an in-memory hybrid / hybrid+cross-encoder index
(rag_baselines.Index) and (b) AIKOQL (memory_store, then memory_search). Each system's top 5 turns, each with its
session date, go to the reader (DeepSeek) with the question date; a second call judges the answer against the gold
answer. Reader and judge are the same fixed model for all systems, temperature 0.

Cost control: the DeepSeek price halves off-peak (peak = 01-04 and 06-10 UTC, Mon-Fri). Before each call the script
waits for off-peak unless --allow-peak, prices every call at the rate in force, and stops at --cap-usd.
Replies are cached on disk, so a rerun costs nothing. The key is read from --key-file and never printed or stored.
AIKOQL's supersede / valid-time features are NOT exercised: this measures retrieval -> answer, not those features.
"""
import argparse, hashlib, json, os, random, shutil, sys, tempfile, threading, time, urllib.request
from datetime import datetime, timezone
from math import comb
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import rag_baselines as rb
from longmemeval import Mcp, unfence

MODEL = "deepseek-flash"
# USD per 1M tokens: (cache hit, cache miss, output) at peak; off-peak is half (api-docs.deepseek.com/quick_start/pricing)
PEAK = {"deepseek-flash": (0.006, 0.30, 1.20)}
TOPK = 5


def is_peak(now=None):
    now = now or datetime.now(timezone.utc)
    return now.weekday() < 5 and (1 <= now.hour < 4 or 6 <= now.hour < 10)  # Chinese public holidays ignored: conservative


class Deepseek:
    def __init__(self, key, cap, allow_peak, cache_path):
        self.key, self.cap, self.allow_peak = key, cap, allow_peak
        self.spent, self.calls = 0.0, 0
        self.lock = threading.Lock()  # chat() may be called from several threads
        self.cache_path = cache_path
        self.cache = json.loads(Path(cache_path).read_text()) if Path(cache_path).exists() else {}

    def chat(self, prompt, max_tokens=300):
        h = hashlib.sha256(f"{MODEL}\n{prompt}".encode()).hexdigest()
        if h in self.cache:
            return self.cache[h]
        while is_peak() and not self.allow_peak:
            print("peak hours (UTC): waiting for off-peak", file=sys.stderr)
            time.sleep(600)
        if self.spent >= self.cap:
            raise SystemExit(f"spend cap ${self.cap} reached after {self.calls} calls (${self.spent:.3f})")
        body = json.dumps({"model": MODEL, "messages": [{"role": "user", "content": prompt}], "temperature": 0,
                           "max_tokens": max_tokens, "stream": False, "thinking": {"type": "disabled"}}).encode()
        req = urllib.request.Request("https://api.deepseek.com/chat/completions", body,
                                     {"Content-Type": "application/json", "Authorization": f"Bearer {self.key}"})
        for attempt in range(4):
            try:
                r = json.load(urllib.request.urlopen(req, timeout=120))
                break
            except Exception as e:  # retry transient failures; never echo the request (it carries the key)
                if attempt == 3:
                    raise SystemExit(f"DeepSeek call failed: {type(e).__name__}")
                time.sleep(5 * (attempt + 1))
        u = r.get("usage", {})
        hit, miss = u.get("prompt_cache_hit_tokens", 0), u.get("prompt_cache_miss_tokens", u.get("prompt_tokens", 0))
        p_hit, p_miss, p_out = PEAK[MODEL]
        f = 1.0 if is_peak() else 0.5
        cost = f * (hit * p_hit + miss * p_miss + u.get("completion_tokens", 0) * p_out) / 1e6
        text = (r["choices"][0]["message"].get("content") or "").strip()
        if not text:  # a reasoning model can spend the whole budget thinking; an empty reply must not read as "no"
            raise SystemExit(f"empty reply (finish_reason {r['choices'][0].get('finish_reason')}); raise max_tokens")
        with self.lock:
            self.spent += cost
            self.calls += 1
            self.cache[h] = text
            if self.calls % 25 == 0:
                Path(self.cache_path).write_text(json.dumps(self.cache))
        return text

    def flush(self):
        with self.lock:
            Path(self.cache_path).write_text(json.dumps(self.cache))


READER = """You answer questions about a user from notes of their past conversations. Each note is one user message with its date.
Today is {today}. Use only the notes; if they do not contain the answer, say "I don't know". When notes conflict, the most recent one is current.
Answer in one short sentence.

Notes:
{notes}

Question: {q}
Answer:"""
JUDGE = """Question: {q}
Gold answer: {gold}
Model answer: {pred}
Does the model answer give the same information as the gold answer (a different wording, or extra detail that does not contradict it, is fine)? Reply with only "yes" or "no"."""


def notes_for(picks, dates):
    return "\n".join(f"[{dates[sid]}] {text}" for sid, text in picks)


def mcnemar_p(a, b):
    g = sum(1 for x, y in zip(a, b) if x and not y)
    l = sum(1 for x, y in zip(a, b) if y and not x)
    n = g + l
    return g, l, (min(1.0, 2 * sum(comb(n, i) for i in range(min(g, l) + 1)) / 2 ** n) if n else 1.0)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("data")
    ap.add_argument("--binary", required=True)
    ap.add_argument("--key-file", required=True)
    ap.add_argument("--per-type", type=int, default=20)
    ap.add_argument("--types", default="knowledge-update,temporal-reasoning")
    ap.add_argument("--cap-usd", type=float, default=5.0)
    ap.add_argument("--allow-peak", action="store_true")
    ap.add_argument("--cache", default="qa-cache.json")
    ap.add_argument("--out", default="qa.json")
    a = ap.parse_args()
    key = Path(a.key_file).read_text().strip()
    llm = Deepseek(key, a.cap_usd, a.allow_peak, a.cache)
    data = [q for q in json.load(open(a.data)) if not q["question_id"].endswith("_abs")]
    qs = []
    for t in a.types.split(","):
        qs += sorted((q for q in data if q["question_type"] == t), key=lambda q: q["question_id"])[:a.per_type]
    work = tempfile.mkdtemp(prefix="aikoql-qa-")
    mcp = Mcp(a.binary, os.path.join(work, "db"), os.path.join(work, "memory"))
    rows = []
    try:
        for qi, q in enumerate(qs):
            subject = f"qa-{q['question_id']}"
            texts, meta, dates = [], [], dict(zip(q["haystack_session_ids"], q["haystack_dates"]))
            for sid, session in zip(q["haystack_session_ids"], q["haystack_sessions"]):
                for ti, turn in enumerate(session):
                    if turn["role"] == "user" and turn["content"].strip():
                        texts.append(turn["content"]); meta.append((sid, ti))
                        mcp.tool("memory_store", {"subject": subject, "name": f"s-{sid}-t{ti}",
                                                  "description": turn["content"][:200], "content": turn["content"]})
            mcp.wait_idle()
            ix = rb.Index(texts)
            by_name = {f"s-{sid}-t{ti}": i for i, (sid, ti) in enumerate(meta)}
            hits = mcp.tool("memory_search", {"subject": subject, "query": q["question"], "max_results": TOPK,
                                              "wait_for_freshness_ms": 60000})
            fence = hits.get("fence", {})
            ak = [by_name[unfence(h["name"], fence)] for h in hits.get("results", []) if unfence(h["name"], fence) in by_name]
            systems = {"hybrid": list(ix.hybrid(q["question"], TOPK)), "hybrid+rerank": list(ix.rerank(q["question"], TOPK, pool=30)),
                       "aikoql": ak[:TOPK]}
            row = {"id": q["question_id"], "type": q["question_type"], "semantic": hits.get("semantic"),
                   "reranked_by": hits.get("reranked_by")}
            for name, idxs in systems.items():
                picks = [(meta[i][0], texts[i]) for i in idxs]
                pred = llm.chat(READER.format(today=q["question_date"], notes=notes_for(picks, dates), q=q["question"]))
                verdict = llm.chat(JUDGE.format(q=q["question"], gold=q["answer"], pred=pred), max_tokens=200)
                row[name] = verdict.lower().startswith("yes")
                row[f"{name}_answer"] = pred[:200]
            rows.append(row)
            print(f"[{qi + 1}/{len(qs)}] {q['question_type'][:10]} " + " ".join(f"{s}={'Y' if row[s] else 'n'}" for s in systems)
                  + f"  ${llm.spent:.3f}", file=sys.stderr, flush=True)
            Path(a.out).write_text(json.dumps({"model": MODEL, "spent_usd": round(llm.spent, 4), "rows": rows}, indent=1))
    finally:
        llm.flush()
        mcp.close()
        shutil.rmtree(work, ignore_errors=True)
    names = ["hybrid", "hybrid+rerank", "aikoql"]
    print(f"\nreader/judge {MODEL}; {llm.calls} fresh calls, ${llm.spent:.3f} (cap ${a.cap_usd})")
    print(f"semantic leg ran on {sum(1 for r in rows if r['semantic'])}/{len(rows)}; reranked_by {sorted({str(r['reranked_by']) for r in rows})}")
    for t in [None] + sorted({r["type"] for r in rows}):
        rs = [r for r in rows if t is None or r["type"] == t]
        print(f"{t or 'overall':22} n={len(rs):3d} " + "  ".join(f"{n} {100 * sum(r[n] for r in rs) / len(rs):.1f}" for n in names))
    for x, y in (("hybrid+rerank", "hybrid"), ("aikoql", "hybrid"), ("aikoql", "hybrid+rerank")):
        g, l, p = mcnemar_p([r[x] for r in rows], [r[y] for r in rows])
        print(f"{x} vs {y}: gained {g} lost {l} p={p:.3f}")


if __name__ == "__main__":
    main()
