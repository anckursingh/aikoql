#!/usr/bin/env python3
"""Paired recall tests from the rankings hipporag_aikoql.py --dump-ranked saved: the same questions, the same corpus, per-question recall@2/5/10.

  hipporag_paired.py DATA_DIR RUNS_DIR

Per dataset (whichever of <dataset>-default / -alone / -strong / -norerank .ranked.json exist in RUNS_DIR) it prints each run's recall and exact sign
tests (the McNemar form on a recall that can be 0, 0.5 or 1: a question counts as better or worse when its recall differs):
  entity linking: default vs alone; mmr_lambda 1.0 and 0.7 vs the server's own rule (default tier and strong tier);
  strong tier vs default tier; no reranker vs the reranker alone; no reranker vs default.
"""
import json, os, sys
from math import comb
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from hipporag_compare import gold_of


def sign_p(g, l):
    n = g + l
    return min(1.0, 2 * sum(comb(n, i) for i in range(min(g, l) + 1)) / 2 ** n) if n else 1.0


def recalls(ranked, golds):
    return [[len(g & set(r[:k])) / len(g) for k in (2, 5, 10)] for r, g in zip(ranked, golds)]


def main():
    data_dir, runs = sys.argv[1], Path(sys.argv[2])
    for ds in ("hotpotqa", "musique", "2wikimultihopqa"):
        qs = json.load(open(f"{data_dir}/{ds}.json")); corpus = json.load(open(f"{data_dir}/{ds}_corpus.json"))
        by_title = {e["title"]: i for i, e in enumerate(corpus)}
        by_key = {(e["title"].strip(), e["text"].strip()): i for i, e in enumerate(corpus)}
        golds = [gold_of(ds, q, by_title, by_key) for q in qs]
        sys_ = {}
        for tier in ("default", "alone", "strong", "norerank"):
            f = runs / f"{ds}-{tier}.ranked.json"
            if f.exists():
                for lam, rk in json.load(open(f))["ranked"].items():
                    assert len(rk) == len(qs)
                    sys_[f"{tier}:{lam}"] = recalls(rk, golds)
        print(f"\n{ds} ({len(qs)} questions)   R@2 / R@5 / R@10")
        for name, r in sys_.items():
            print(f"  {name:16} " + " / ".join(f"{100 * sum(x[i] for x in r) / len(r):5.1f}" for i in range(3)))

        def pair(a, b, label):
            if a not in sys_ or b not in sys_:
                return
            out = []
            for i, k in enumerate((2, 5, 10)):
                g = sum(1 for x, y in zip(sys_[a], sys_[b]) if x[i] > y[i] + 1e-9); l = sum(1 for x, y in zip(sys_[a], sys_[b]) if y[i] > x[i] + 1e-9)
                out.append(f"R@{k} +{g}/-{l} p={sign_p(g, l):.4f}")
            print(f"  {label}: " + "; ".join(out))
        pair("default:default", "alone:default", "entity linking (default vs alone)")
        for tier in ("default", "strong"):
            for lam in ("1.0", "0.7"):
                pair(f"{tier}:{lam}", f"{tier}:default", f"{tier} tier, mmr_lambda {lam} vs the server's rule")
        pair("strong:default", "default:default", "strong tier vs default tier")
        pair("norerank:default", "alone:default", "no reranker (entity linking on) vs the reranker alone")
        pair("norerank:default", "default:default", "no reranker vs default")


if __name__ == "__main__":
    main()
