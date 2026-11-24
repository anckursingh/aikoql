#!/usr/bin/env python3
"""AIKOQL against HippoRAG on HippoRAG's own multi-hop data: MuSiQue, 2WikiMultiHopQA, HotpotQA.

  hipporag_compare.py DATA_DIR DATASET --entities FILE [--limit N] [--out FILE]

DATA_DIR holds HippoRAG's reproduce/dataset files (github.com/OSU-NLP-Group/HippoRAG): <name>.json (1,000 questions) and
<name>_corpus.json (every candidate passage of those questions: 11,656 / 6,119 / 9,811). Passage recall@k is HippoRAG's own
metric (src/hipporag/evaluation/retrieval_eval.py): per question |top-k ∩ gold| / |gold|, averaged. Systems, all over the same
string per passage ("title. text"): BM25, dense (all-MiniLM-L6-v2), hybrid (their reciprocal-rank fusion), hybrid top 30
re-scored by the L-6 cross-encoder, and AIKOQL's shipped shape: that plus the entity walk (entities from the Rust tagger,
`ner_dump`; 5 memories added to the pool; the reranker's top 5 kept in place). No LLM is called.
"""
import argparse, json, os, sys
from collections import defaultdict

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import numpy as np
import rag_baselines as rb
from graph_ppr import adjacency, build_graph, norm, ppr

WALK_ADD, WALK_LIST, SEEDS = 5, 30, 5


def gold_of(dataset, q, by_title, by_key):
    if dataset == "musique":
        return {by_key[(p["title"].strip(), p["paragraph_text"].strip())] for p in q["paragraphs"] if p.get("is_supporting")}
    sf = q["supporting_facts"]  # [[title, sentence]] in HippoRAG's files; the original 2Wiki release has {"title": [...], "sent_id": [...]}
    return {by_title[t] for t in (sf["title"] if isinstance(sf, dict) else [t for t, _ in sf])}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("data_dir"); ap.add_argument("dataset", choices=["musique", "2wikimultihopqa", "hotpotqa"])
    ap.add_argument("--entities", required=True, help='{"paragraphs": [[entity]], "queries": [[entity]]} in corpus / question order')
    ap.add_argument("--limit", type=int); ap.add_argument("--out")
    a = ap.parse_args()
    qs = json.load(open(f"{a.data_dir}/{a.dataset}.json")); corpus = json.load(open(f"{a.data_dir}/{a.dataset}_corpus.json"))
    texts = [f"{e['title']}. {e['text']}" for e in corpus]
    by_title = {e["title"]: i for i, e in enumerate(corpus)}
    by_key = {(e["title"].strip(), e["text"].strip()): i for i, e in enumerate(corpus)}
    ents = json.load(open(a.entities)); assert len(ents["paragraphs"]) == len(texts) and len(ents["queries"]) == len(qs)
    qs, qents = (qs[:a.limit], ents["queries"][:a.limit]) if a.limit else (qs, ents["queries"])
    print(f"{a.dataset}: {len(qs)} questions, {len(texts)} passages", file=sys.stderr, flush=True)
    ix = rb.Index(texts)
    ent_id, edges, n = build_graph(texts, [{"entities": e} for e in ents["paragraphs"]])
    adj = adjacency(edges, n)
    from sentence_transformers import CrossEncoder
    ce = CrossEncoder("cross-encoder/ms-marco-MiniLM-L-6-v2", device="cpu", max_length=256)
    ce_cache = {}

    def logits(qi, q, cand):
        need = [i for i in cand if (qi, i) not in ce_cache]
        if need:
            for i, s in zip(need, ce.predict([(q, texts[i]) for i in need], batch_size=50, show_progress_bar=False)):
                ce_cache[(qi, i)] = float(s)
        return sorted(cand, key=lambda i: -ce_cache[(qi, i)])

    res = defaultdict(lambda: {"R@2": 0.0, "R@5": 0.0, "R@10": 0.0, "all@5": 0.0, "all@10": 0.0})
    for qi, q in enumerate(qs):
        g = gold_of(a.dataset, q, by_title, by_key); question = q["question"]
        base = [int(i) for i in ix.hybrid(question, 30)]
        order = logits(qi, question, base)
        s = defaultdict(float)
        for e in qents[qi]:
            if norm(e) in ent_id:
                s[ent_id[norm(e)]] += 1.0
        for p in order[:SEEDS]:
            s[p] += 0.5
        pr = ppr(adj, s)
        walk = [int(i) for i in np.argsort(-pr[:len(texts)])[:WALK_LIST]]
        extra = [i for i in [i for i in walk if i not in set(order[:SEEDS])][:WALK_ADD] if i not in set(base)]
        ppr_order = logits(qi, question, base + extra)
        pool_rrf = rb.rrf([ppr_order, walk])[:40]
        keep5 = ppr_order[:5] + [i for i in pool_rrf if i not in set(ppr_order[:5])]
        systems = {"bm25": [int(i) for i in ix.bm25(question, 10)], "dense": [int(i) for i in ix.dense(question, 10)],
                   "hybrid": base[:10], "hybrid+rerank": order, "AIKOQL (rerank + entity walk)": keep5}
        for name, ranked in systems.items():
            r = res[name]
            for k in (2, 5, 10):
                r[f"R@{k}"] += len(g & set(ranked[:k])) / len(g)
            r["all@5"] += g <= set(ranked[:5]); r["all@10"] += g <= set(ranked[:10])
        if (qi + 1) % 100 == 0:
            print(f"  {qi + 1}/{len(qs)}", file=sys.stderr, flush=True)
    N = len(qs); out = {k: {m: round(100 * v / N, 1) for m, v in r.items()} for k, r in res.items()}
    print(f"\n{a.dataset} ({N} questions, {len(texts)} passages): passage recall, HippoRAG's metric")
    for name, r in out.items():
        print(f"  {name:32} R@2 {r['R@2']:5.1f}  R@5 {r['R@5']:5.1f}  R@10 {r['R@10']:5.1f} | all gold in top 5 {r['all@5']:5.1f}, top 10 {r['all@10']:5.1f}")
    if a.out:
        json.dump({"dataset": a.dataset, "questions": N, "passages": len(texts), "results": out}, open(a.out, "w"), indent=1)


if __name__ == "__main__":
    main()
