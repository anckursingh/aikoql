#!/usr/bin/env python3
"""Item 7 without an LLM: can a graph or a second retrieval round, built locally, match the LLM-graph gain?

  graph_free.py HOTPOT.parquet [--n 500]

Same 500 questions, pooled corpus and baseline as graph_ppr.py (hybrid top 30 re-scored by the L-6 cross-encoder). Variants:
  knn-ppr      PPR over a paragraph graph whose edges are each paragraph's 5 nearest neighbours by embedding (no entities)
  knn-ppr-rrf  baseline order fused by reciprocal rank with that PPR order
  hop2         second hybrid query = question + the baseline's top paragraph; its top 10 join the pool; reranked
  hop2-rrf     baseline order fused with the hop2 hybrid order
No external calls; every variant uses only models AIKOQL can already load.
"""
import argparse, os, random, sys
from collections import defaultdict
from math import comb

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import numpy as np
import pyarrow.parquet as pq
import rag_baselines as rb
from graph_ppr import adjacency, ppr

K_NN = 5


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("data")
    ap.add_argument("--n", type=int, default=500)
    a = ap.parse_args()
    rows = pq.read_table(a.data).to_pylist()
    random.Random(0).shuffle(rows)
    qs = rows[:a.n]
    idx, texts = {}, []
    for q in qs:
        for t, s in zip(q["context"]["title"], q["context"]["sentences"]):
            if t not in idx:
                idx[t] = len(texts)
                texts.append(f"{t}. " + " ".join(s))
    ix = rb.Index(texts)
    n = len(texts)
    sim = ix.emb @ ix.emb.T
    np.fill_diagonal(sim, -1)
    edges = {}
    for i in range(n):
        for j in np.argsort(-sim[i])[:K_NN]:
            edges[(i, int(j))] = float(sim[i, j])
    adj = adjacency(edges, n)
    del sim
    from sentence_transformers import CrossEncoder
    ce = CrossEncoder("cross-encoder/ms-marco-MiniLM-L-6-v2", device="cpu", max_length=256)

    def rerank(q, cand):
        sc = ce.predict([(q, texts[i]) for i in cand], batch_size=50, show_progress_bar=False)
        return [cand[j] for j in np.argsort(-sc)]

    flags = defaultdict(lambda: defaultdict(list))
    stats = defaultdict(lambda: [0, 0, 0, 0, 0, 0])
    for qi, q in enumerate(qs):
        g = {idx[t] for t in set(q["supporting_facts"]["title"])}
        base = list(ix.hybrid(q["question"], 30))
        ob = rerank(q["question"], base)
        top5 = set(ob[:5])
        p = ppr(adj, {i: 1.0 for i in ob[:5]})
        pr = list(np.argsort(-p)[:30])
        pool_k = base + [i for i in [i for i in pr if i not in top5][:10] if i not in set(base)]
        h2 = list(ix.hybrid(q["question"] + " " + texts[ob[0]], 30))
        pool_h = base + [i for i in [i for i in h2 if i not in top5][:10] if i not in set(base)]
        variants = {"baseline (rerank pool 30)": ob, "knn-ppr": rerank(q["question"], pool_k),
                    "knn-ppr-rrf": rb.rrf([ob, pr])[:30], "hop2": rerank(q["question"], pool_h),
                    "hop2-rrf": rb.rrf([ob, h2])[:30]}
        pools = {"baseline (rerank pool 30)": set(base), "knn-ppr": set(pool_k), "knn-ppr-rrf": set(rb.rrf([ob, pr])[:30]),
                 "hop2": set(pool_h), "hop2-rrf": set(rb.rrf([ob, h2])[:30])}
        for name, order in variants.items():
            st = stats[name]
            a5, a10 = g <= set(order[:5]), g <= set(order[:10])
            st[0] += a5; st[1] += a10; st[2] += g <= pools[name]
            flags[name]["all@5"].append(a5); flags[name]["all@10"].append(a10)
            flags[name]["bridge all@10"].append(a10 if q["type"] == "bridge" else None)
            if q["type"] == "bridge":
                st[3] += 1; st[4] += a5; st[5] += a10
        if (qi + 1) % 100 == 0:
            print(f"  {qi + 1}/{len(qs)}", file=sys.stderr, flush=True)
    N = len(qs)
    for name, st in stats.items():
        print(f"{name:28} pool-has-both {100 * st[2] / N:5.1f} | all@5 {100 * st[0] / N:5.1f} all@10 {100 * st[1] / N:5.1f} | "
              f"bridge all@5 {100 * st[4] / st[3]:5.1f} all@10 {100 * st[5] / st[3]:5.1f}")
    base = flags["baseline (rerank pool 30)"]
    for name in list(stats)[1:]:
        for m in ("all@5", "all@10", "bridge all@10"):
            pairs = [(x, y) for x, y in zip(flags[name][m], base[m]) if x is not None]
            g_ = sum(1 for x, y in pairs if x and not y); l_ = sum(1 for x, y in pairs if y and not x); n_ = g_ + l_
            p = min(1.0, 2 * sum(comb(n_, i) for i in range(min(g_, l_) + 1)) / 2 ** n_) if n_ else 1.0
            print(f"paired {name} vs baseline on {m}: gained {g_} lost {l_} p={p:.4f}")


if __name__ == "__main__":
    main()
