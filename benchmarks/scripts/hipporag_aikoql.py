#!/usr/bin/env python3
"""HippoRAG's multi-hop data through AIKOQL itself: store the corpus as memories, ask each question with memory_search, score
passage recall@2/5/10 with HippoRAG's metric (the same gold and recall code as hipporag_compare.py).

  hipporag_aikoql.py DATA_DIR DATASET --binary AIKOQL [--limit N] [--out FILE]
Models and switches come from the environment the server inherits (AIKOQL_MODEL_DIR, AIKOQL_ENTITY_MODEL=none, AIKOQL_DEVICE ...).
"""
import argparse, json, os, re, shutil, sys, tempfile, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from hipporag_compare import gold_of
from longmemeval import Mcp, unfence
from rag_baselines import wait_idle


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("data_dir"); ap.add_argument("dataset", choices=["musique", "2wikimultihopqa", "hotpotqa"])
    ap.add_argument("--binary", required=True); ap.add_argument("--limit", type=int); ap.add_argument("--out")
    ap.add_argument("--dump-ranked", help="write each variant's top-10 passage indices per question (for paired tests and the QA run)")
    ap.add_argument("--mmr-lambdas", default="", help="comma list (\"default\" = the server's own rule): the corpus is stored once and queried once per value")
    a = ap.parse_args()
    qs = json.load(open(f"{a.data_dir}/{a.dataset}.json")); corpus = json.load(open(f"{a.data_dir}/{a.dataset}_corpus.json"))
    if a.limit:
        qs = qs[:a.limit]
    texts = [f"{e['title']}. {e['text']}" for e in corpus]
    by_title = {e["title"]: i for i, e in enumerate(corpus)}
    by_key = {(e["title"].strip(), e["text"].strip()): i for i, e in enumerate(corpus)}
    work = tempfile.mkdtemp(prefix="aikoql-hippo-")
    m = Mcp(a.binary, os.path.join(work, "db"), os.path.join(work, "memory"))
    rec = {2: 0.0, 5: 0.0, 10: 0.0}; ms = []; sem = 0; ranked_by = set(); graph = None
    try:
        t0 = time.time()
        for i, t in enumerate(texts):
            m.tool("memory_store", {"subject": "h", "name": f"p{i}", "description": "", "content": t, "trust": "user"})
        wait_idle(m)
        print(f"{a.dataset}: {len(texts)} passages stored in {time.time() - t0:.0f}s", file=sys.stderr, flush=True)
        variants = {}; dump = {}
        for lam in (a.mmr_lambdas.split(",") if a.mmr_lambdas else ["default"]):
            rec, ms, sem, graph, ranked_by, per_q = {2: 0.0, 5: 0.0, 10: 0.0}, [], 0, None, set(), []
            for qi, q in enumerate(qs):
                g = gold_of(a.dataset, q, by_title, by_key)
                t1 = time.time()
                args = {"subject": "h", "query": q["question"], "max_results": 10, "wait_for_freshness_ms": 120000}
                if lam != "default":
                    args["mmr_lambda"] = float(lam)
                r = m.tool("memory_search", args)
                ms.append((time.time() - t1) * 1000); sem += bool(r.get("semantic")); ranked_by.add(str(r.get("reranked_by")))
                graph = r.get("entity_graph") or graph
                fence = r.get("fence", {})
                ranked = [int(n[1:]) for n in (unfence(h["name"], fence) for h in r.get("results", [])) if re.fullmatch(r"p\d+", n)]
                per_q.append(ranked[:10])
                for k in rec:
                    rec[k] += len(g & set(ranked[:k])) / len(g)
                if (qi + 1) % 100 == 0:
                    print(f"  mmr_lambda {lam}: {qi + 1}/{len(qs)}", file=sys.stderr, flush=True)
            N = len(qs); ms.sort()
            out = {f"R@{k}": round(100 * v / N, 1) for k, v in rec.items()}
            dump[lam] = per_q
            variants[lam] = {**out, "median_ms": round(ms[len(ms) // 2]), "semantic": sem, "reranked_by": sorted(ranked_by), "entity_graph": graph}
            print(f"\n{a.dataset} through AIKOQL, mmr_lambda {lam} ({N} questions, {len(texts)} passages): R@2 {out['R@2']}  R@5 {out['R@5']}  R@10 {out['R@10']}"
                  f" | median {ms[len(ms) // 2]:.0f} ms | semantic {sem}/{N} | reranked_by {sorted(ranked_by)} | entity_graph {graph}")
    finally:
        m.close(); shutil.rmtree(work, ignore_errors=True)
    first = next(iter(variants.values()))
    if a.dump_ranked:
        json.dump({"dataset": a.dataset, "ids": [q.get("id") or q.get("_id") for q in qs], "ranked": dump}, open(a.dump_ranked, "w"))
    if a.out:
        json.dump({"dataset": a.dataset, "questions": len(qs), "passages": len(texts), **{k: first[k] for k in ("R@2", "R@5", "R@10", "median_ms", "entity_graph")},
                   "variants": variants}, open(a.out, "w"))

if __name__ == "__main__":
    main()
