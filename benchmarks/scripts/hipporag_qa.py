#!/usr/bin/env python3
"""Answer accuracy (EM / F1) on HippoRAG's multi-hop questions: does better retrieval become better answers?

  hipporag_qa.py DATA_DIR RUNS_DIR --key-file FILE [--n 300] [--seed 1] [--cap-usd 2] [--smoke N] [--out qa.json]

For a seeded sample of questions per dataset, each system's top-5 passages (HippoRAG's QA protocol reads the top 5) go to one fixed reader (DeepSeek,
temperature 0, the same prompt for every system); the answer is scored against the gold answer and its aliases with SQuAD-style EM and F1.
Systems: closed-book (no passages), BM25, AIKOQL's reranker alone (entity linking off), AIKOQL default, AIKOQL strong tier (when its run exists)
and the gold passages (an upper bound). The AIKOQL rankings are the real server's, dumped by hipporag_aikoql.py --dump-ranked into RUNS_DIR as
<dataset>-alone / -default / -strong .ranked.json.

The reader is NOT HippoRAG's (they use Llama-3.3-70B with a chain-of-thought prompt), so absolute EM / F1 are not comparable with their paper; the
paired differences between the systems here are. Closed-book shows how much of the answer the reader already knows (these sets are public).
Replies are cached on disk and the spend is capped; DeepSeek is only called off-peak unless --allow-peak. The key is read from --key-file, never printed.
"""
import argparse, json, os, random, re, string, sys
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from math import comb
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from hipporag_compare import gold_of
from qa_bench import Deepseek

TOPK = 5
INSTRUCTION = ("Answer the question. Reply with only the answer, as short as possible (a name, a date, a number or a short phrase), with no explanation. "
               "Use the passages when they help; if they do not contain the answer, answer from your own knowledge.")


def normalize(s):
    s = s.lower()
    s = "".join(c for c in s if c not in set(string.punctuation))
    s = re.sub(r"\b(a|an|the)\b", " ", s)
    return " ".join(s.split())


def f1(pred, gold):
    p, g = normalize(pred).split(), normalize(gold).split()
    common = Counter(p) & Counter(g)
    n = sum(common.values())
    if not p or not g:
        return float(p == g)
    if n == 0:
        return 0.0
    pr, rc = n / len(p), n / len(g)
    return 2 * pr * rc / (pr + rc)


def score(pred, golds):
    return (float(any(normalize(pred) == normalize(g) for g in golds)), max(f1(pred, g) for g in golds))


def self_check():
    assert normalize("The  Beatles!") == "beatles"
    assert score("The Beatles", ["Beatles"]) == (1.0, 1.0)
    assert score("20 March 851", ["March 20, 851"])[0] == 0.0  # EM is strict; F1 gives the partial credit
    assert abs(score("20 March 851", ["March 20, 851"])[1] - 1.0) < 1e-9
    assert score("Paris", ["London"]) == (0.0, 0.0)
    assert score("", ["x"]) == (0.0, 0.0)
    assert score("Marvel Comics", ["superhero roles as the Marvel Comics"])[1] > 0.5


def sign_p(g, l):
    n = g + l
    return min(1.0, 2 * sum(comb(n, i) for i in range(min(g, l) + 1)) / 2 ** n) if n else 1.0


def boot_ci(diffs, seed=7, B=2000):
    rng = random.Random(seed)
    n = len(diffs)
    means = sorted(sum(diffs[rng.randrange(n)] for _ in range(n)) / n for _ in range(B))
    return means[int(0.025 * B)], means[int(0.975 * B)]


def main():
    self_check()
    ap = argparse.ArgumentParser()
    ap.add_argument("data_dir"); ap.add_argument("runs_dir"); ap.add_argument("--key-file", required=True)
    ap.add_argument("--n", type=int, default=300); ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--datasets", default="hotpotqa,musique,2wikimultihopqa")
    ap.add_argument("--cap-usd", type=float, default=2.0); ap.add_argument("--allow-peak", action="store_true")
    ap.add_argument("--smoke", type=int, default=0, help="only this many questions of the first dataset, print the answers, then stop")
    ap.add_argument("--cache", default="hipporag-qa-cache.json"); ap.add_argument("--out", default="hipporag-qa.json")
    ap.add_argument("--threads", type=int, default=8)
    a = ap.parse_args()
    from rank_bm25 import BM25Okapi
    from rag_baselines import toks
    llm = Deepseek(Path(a.key_file).read_text().strip(), a.cap_usd, a.allow_peak, a.cache)
    rows, per_ds = [], {}
    for ds in a.datasets.split(","):
        qs = json.load(open(f"{a.data_dir}/{ds}.json")); corpus = json.load(open(f"{a.data_dir}/{ds}_corpus.json"))
        texts = [f"{e['title']}: {e['text']}" for e in corpus]
        by_title = {e["title"]: i for i, e in enumerate(corpus)}
        by_key = {(e["title"].strip(), e["text"].strip()): i for i, e in enumerate(corpus)}
        idx = sorted(random.Random(a.seed).sample(range(len(qs)), min(a.n, len(qs))))
        if a.smoke:
            idx = idx[:a.smoke]
        bm = BM25Okapi([toks(t) or ["_"] for t in texts])
        ranked = {}
        for name, variant in (("alone", "alone"), ("default", "default"), ("strong", "strong")):
            f = Path(a.runs_dir) / f"{ds}-{variant}.ranked.json"
            if f.exists():
                d = json.load(open(f)); ranked[name] = d["ranked"]["default"]
                assert len(ranked[name]) == len(qs), f"{f}: {len(ranked[name])} rankings for {len(qs)} questions"
        systems = ["closed", "bm25", *ranked, "gold"]
        tasks = []
        for qi in idx:
            q = qs[qi]; golds = [q["answer"]] + [x for x in (q.get("answer_aliases") or []) if x]
            for s in systems:
                if s == "closed":
                    picks = []
                elif s == "bm25":
                    picks = list(bm.get_scores(toks(q["question"]) or ["_"]).argsort()[::-1][:TOPK])
                elif s == "gold":
                    picks = sorted(gold_of(ds, q, by_title, by_key))
                else:
                    picks = ranked[s][qi][:TOPK]
                notes = "\n".join(f"[{j + 1}] {texts[p]}" for j, p in enumerate(picks)) or "(none)"
                tasks.append((ds, qi, s, golds, f"{INSTRUCTION}\n\nPassages:\n{notes}\n\nQuestion: {q['question']}\nAnswer:"))
        print(f"{ds}: {len(idx)} questions x {len(systems)} systems {systems}", file=sys.stderr)

        def ask(t):
            return t, llm.chat(t[4], max_tokens=40)
        with ThreadPoolExecutor(a.threads) as ex:
            for (d_, qi, s, golds, _), pred in ex.map(ask, tasks):
                em, f = score(pred, golds)
                rows.append({"dataset": d_, "q": qi, "system": s, "pred": pred[:120], "gold": golds[0], "em": em, "f1": f})
        llm.flush()
        per_ds[ds] = systems
        print(f"  spent so far ${llm.spent:.3f} ({llm.calls} fresh calls)", file=sys.stderr)
        if a.smoke:
            for r in rows[:60]:
                print(f"  {r['system']:8} EM {r['em']:.0f} F1 {r['f1']:.2f} | {r['pred']!r} vs {r['gold']!r}")
            return
    Path(a.out).write_text(json.dumps({"n": a.n, "seed": a.seed, "spent_usd": round(llm.spent, 4), "rows": rows}, indent=1))
    print(f"\nreader deepseek-flash, top-{TOPK} passages, {a.n} questions per dataset (seed {a.seed}); ${llm.spent:.3f} fresh spend (cap ${a.cap_usd})")
    for ds in list(per_ds) + ["all"]:
        print(f"\n{ds}" if ds != "all" else "\nall three pooled")
        for s in dict.fromkeys(r["system"] for r in rows):
            rs = [r for r in rows if r["system"] == s and (ds == "all" or r["dataset"] == ds)]
            if rs:
                print(f"  {s:8} n={len(rs):4d}  EM {100 * sum(r['em'] for r in rs) / len(rs):5.1f}   F1 {100 * sum(r['f1'] for r in rs) / len(rs):5.1f}")
        for x, y in (("default", "alone"), ("default", "bm25"), ("alone", "bm25"), ("strong", "default"), ("default", "closed"), ("gold", "default")):
            ax = {(r["dataset"], r["q"]): r for r in rows if r["system"] == x and (ds == "all" or r["dataset"] == ds)}
            ay = {(r["dataset"], r["q"]): r for r in rows if r["system"] == y and (ds == "all" or r["dataset"] == ds)}
            keys = sorted(set(ax) & set(ay))
            if not keys:
                continue
            g = sum(1 for k in keys if ax[k]["em"] > ay[k]["em"]); l = sum(1 for k in keys if ay[k]["em"] > ax[k]["em"])
            d = [ax[k]["f1"] - ay[k]["f1"] for k in keys]; lo, hi = boot_ci(d)
            print(f"  {x} vs {y}: EM better on {g}, worse on {l}, p={sign_p(g, l):.4f}; F1 diff {100 * sum(d) / len(d):+.1f} (95% CI {100 * lo:+.1f}..{100 * hi:+.1f})")


if __name__ == "__main__":
    main()
