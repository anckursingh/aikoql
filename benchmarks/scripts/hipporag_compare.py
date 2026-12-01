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
    ap.add_argument("--embed-model", help="sentence-transformers embedder for the dense leg (default all-MiniLM-L6-v2): bge-small-en-v1.5, bge-base-en-v1.5, gte-base ...")
    ap.add_argument("--train-titles", help="JSON list of titles of the passages the entity tagger trained on; also reports the questions with none of them as gold")
    a = ap.parse_args()
    qs = json.load(open(f"{a.data_dir}/{a.dataset}.json")); corpus = json.load(open(f"{a.data_dir}/{a.dataset}_corpus.json"))
    texts = [f"{e['title']}. {e['text']}" for e in corpus]
    by_title = {e["title"]: i for i, e in enumerate(corpus)}
    by_key = {(e["title"].strip(), e["text"].strip()): i for i, e in enumerate(corpus)}
    ents = json.load(open(a.entities)); assert len(ents["paragraphs"]) == len(texts) and len(ents["queries"]) == len(qs)
    qs, qents = (qs[:a.limit], ents["queries"][:a.limit]) if a.limit else (qs, ents["queries"])
    print(f"{a.dataset}: {len(qs)} questions, {len(texts)} passages", file=sys.stderr, flush=True)
    if a.embed_model:
        from sentence_transformers import SentenceTransformer
        rb._model = SentenceTransformer(a.embed_model, device="cpu")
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

    train = set(json.load(open(a.train_titles))) if a.train_titles else set()
    res = defaultdict(lambda: {"R@2": 0.0, "R@5": 0.0, "R@10": 0.0, "all@5": 0.0, "all@10": 0.0})
    per_q = defaultdict(list)
    unseen = defaultdict(lambda: {"R@2": 0.0, "R@5": 0.0, "R@10": 0.0, "n": 0})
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
        def keep(k):  # the reranker's best k stay in place; the walk's fusion orders everything below them
            return ppr_order[:k] + [i for i in pool_rrf if i not in set(ppr_order[:k])]
        systems = {"bm25": [int(i) for i in ix.bm25(question, 10)], "dense": [int(i) for i in ix.dense(question, 10)],
                   "hybrid": base[:10], "hybrid+rerank": order, "AIKOQL (rerank + entity walk)": keep(5),
                   "walk, reranker top 3 kept": keep(3), "walk, reranker top 2 kept": keep(2), "walk fused into everything": keep(0)}
        def promote(k0, n):  # the reranker's best k0 stay; then the walk's n best finds (never a seed); then the rest in the shipped order
            head = ppr_order[:k0]
            finds = [i for i in walk if i not in set(order[:SEEDS]) and i not in set(head)][:n]
            return head + finds + [i for i in keep(5) if i not in set(head) and i not in set(finds)]
        for k0, n in ((3, 2), (2, 3), (2, 2), (3, 1), (1, 4)):
            systems[f"promote: reranker top {k0}, then {n} walk finds"] = promote(k0, n)
        # the reranker's ceiling: with a strong embedder the cross-encoder can lower recall, so also try the embedder without it
        # and the two scores fused, each with the walk behind the same rank-4 slot
        def walk_from(seed_list):
            s2 = defaultdict(float)
            for e in qents[qi]:
                if norm(e) in ent_id:
                    s2[ent_id[norm(e)]] += 1.0
            for p in seed_list[:SEEDS]:
                s2[p] += 0.5
            return [int(i) for i in np.argsort(-ppr(adj, s2)[:len(texts)])[:WALK_LIST]]

        def with_walk(ranked, k0=3, n=1):
            w = walk_from(ranked)
            head = ranked[:k0]
            finds = [i for i in w if i not in set(ranked[:SEEDS]) and i not in set(head)][:n]
            return head + finds + [i for i in ranked if i not in set(head) and i not in set(finds)]
        def with_walk_fused(ranked, k0=3):
            # the reranker path's shape without a reranker: top k0, the walk's best find, the next two as they were, then the rest
            # in the fusion of the first stage's order and the walk's
            w = walk_from(ranked)
            head = ranked[:k0]
            finds = [i for i in w if i not in set(ranked[:SEEDS]) and i not in set(head)][:1]
            tail = ranked[k0:SEEDS] + rb.rrf([ranked, w])
            seen = set(head) | set(finds)
            return head + finds + [i for i in dict.fromkeys(tail) if i not in seen]
        dense_order = [int(i) for i in np.argsort(-ix.dense_scores(question))[:30]]
        fused_order = rb.rrf([dense_order, order])[:30]  # the embedder's order and the cross-encoder's, reciprocal-rank fused
        systems["dense + walk (no reranker)"] = with_walk(dense_order)
        systems["dense + walk, fused tail (no reranker)"] = with_walk_fused(dense_order)
        # keyword leg weight: reciprocal-rank fusion of the embedder's top 100 and BM25's top 100, the keyword list counted by w
        dense100 = [int(i) for i in np.argsort(-ix.dense_scores(question))[:100]]
        bm25_100 = [int(i) for i in ix.bm25(question, 100)]

        def weighted_rrf(w):
            sc = defaultdict(float)
            for r, i in enumerate(dense100):
                sc[i] += 1.0 / (61 + r)
            for r, i in enumerate(bm25_100):
                sc[i] += w / (61 + r)
            return sorted(sc, key=lambda i: -sc[i])[:30]
        for w in (0.25, 0.5, 1.0):
            systems[f"keyword weight {w}, no walk (no reranker)"] = weighted_rrf(w)[:10]
            systems[f"keyword weight {w} + walk (no reranker)"] = with_walk(weighted_rrf(w))
            systems[f"keyword weight {w} + walk, fused tail (no reranker)"] = with_walk_fused(weighted_rrf(w))
        systems["dense and reranker fused"] = fused_order[:10]
        systems["dense and reranker fused + walk"] = with_walk(fused_order)
        gold_titles = {corpus[i]["title"] for i in g}
        for name, ranked in systems.items():
            r = res[name]
            for k in (2, 5, 10):
                r[f"R@{k}"] += len(g & set(ranked[:k])) / len(g)
            r["all@5"] += g <= set(ranked[:5]); r["all@10"] += g <= set(ranked[:10])
            per_q[name].append([len(g & set(ranked[:k])) / len(g) for k in (2, 5, 10)])
            if train and not (gold_titles & train):
                u = unseen[name]
                for k in (2, 5, 10):
                    u[f"R@{k}"] += len(g & set(ranked[:k])) / len(g)
                u["n"] += 1 if name == "bm25" else 0
        if (qi + 1) % 100 == 0:
            print(f"  {qi + 1}/{len(qs)}", file=sys.stderr, flush=True)
    N = len(qs); out = {k: {m: round(100 * v / N, 1) for m, v in r.items()} for k, r in res.items()}
    print(f"\n{a.dataset} ({N} questions, {len(texts)} passages): passage recall, HippoRAG's metric")
    for name, r in out.items():
        print(f"  {name:32} R@2 {r['R@2']:5.1f}  R@5 {r['R@5']:5.1f}  R@10 {r['R@10']:5.1f} | all gold in top 5 {r['all@5']:5.1f}, top 10 {r['all@10']:5.1f}")
    n_unseen = unseen["bm25"]["n"] if train else 0
    if n_unseen:
        print(f"\n  only the {n_unseen} questions with no gold passage the tagger trained on:")
        for name, u in unseen.items():
            print(f"  {name:32} R@2 {100 * u['R@2'] / n_unseen:5.1f}  R@5 {100 * u['R@5'] / n_unseen:5.1f}  R@10 {100 * u['R@10'] / n_unseen:5.1f}")
    if a.out:
        json.dump({"dataset": a.dataset, "questions": N, "passages": len(texts), "results": out,
                   "unseen_questions": n_unseen, "per_question_R_at_2_5_10": per_q}, open(a.out, "w"))


if __name__ == "__main__":
    main()
