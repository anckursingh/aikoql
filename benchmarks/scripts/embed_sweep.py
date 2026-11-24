#!/usr/bin/env python3
"""How much does the embedding model matter? Dense and hybrid passage recall on a HotpotQA pool, one embedder at a time.

  embed_sweep.py HOTPOT.parquet --models sentence-transformers/all-MiniLM-L6-v2,BAAI/bge-small-en-v1.5 [--split 500 --n 1000]

Same questions and pooled corpus as graph_ppr.py. Reports passage recall@2/@5 (the share of gold paragraphs found, as the
HippoRAG papers do) and both-gold-in-the-top-5 for BM25, dense and hybrid (BM25 + dense by reciprocal rank). sentence-transformers
applies each model's own pooling; AIKOQL's candle embedder mean-pools only, so a CLS-pooled model needs engine work to use.
"""
import argparse, os, random, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import numpy as np
import pyarrow.parquet as pq
import rag_baselines as rb


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("data"); ap.add_argument("--models", required=True)
    ap.add_argument("--n", type=int, default=1000); ap.add_argument("--split", type=int, default=500)
    a = ap.parse_args()
    rows = pq.read_table(a.data).to_pylist(); random.Random(0).shuffle(rows); qs = rows[a.split:a.split + a.n]
    idx, texts = {}, []
    for q in qs:
        for t, s in zip(q["context"]["title"], q["context"]["sentences"]):
            if t not in idx:
                idx[t] = len(texts); texts.append(f"{t}. " + " ".join(s))
    print(f"{len(qs)} questions, {len(texts)} passages", flush=True)
    from sentence_transformers import SentenceTransformer
    for name in a.models.split(","):
        rb._model = SentenceTransformer(name, device="cpu")
        t0 = time.time(); ix = rb.Index(texts); enc = time.time() - t0
        acc = {k: [0.0, 0.0, 0.0] for k in ("bm25", "dense", "hybrid")}
        for q in qs:
            g = {idx[t] for t in set(q["supporting_facts"]["title"])}
            for k in acc:
                top = [int(i) for i in getattr(ix, k)(q["question"], 5)]
                acc[k][0] += len(g & set(top[:2])) / len(g); acc[k][1] += len(g & set(top[:5])) / len(g); acc[k][2] += g <= set(top[:5])
        N = len(qs)
        for k, (r2, r5, both) in acc.items():
            print(f"{name:42} {k:7} R@2 {100 * r2 / N:5.1f}  R@5 {100 * r5 / N:5.1f}  both@5 {100 * both / N:5.1f}   (index {enc:.0f}s)", flush=True)


if __name__ == "__main__":
    main()
