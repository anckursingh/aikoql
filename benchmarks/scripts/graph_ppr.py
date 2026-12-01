#!/usr/bin/env python3
"""Items 7 and 8 of docs/RETRIEVAL-ASSESSMENT.md: an LLM-built graph with personalised PageRank, and node embeddings.

  graph_ppr.py HOTPOT.parquet --key-file FILE [--n 500] [--cap-usd 3] [--cache FILE]

Same 500 HotpotQA questions and pooled corpus as rag_baselines.py. DeepSeek extracts entities and relations from every
paragraph (HippoRAG-style) and the entities of every question. Baseline: hybrid top 30 re-scored by the L-6 cross-encoder
(the shipped reranker). Variants, each judged against that baseline (gate: +3 points bridge all@10 for item 7;
item 8 is kept only if it adds at least +1 point all@5 over item 7):
  ppr        pool = hybrid top 30 + top 10 by PPR from the question's entities and the baseline's top 5 paragraphs
  ppr-rrf    the baseline order fused by reciprocal rank with the PPR order
  node-emb   pool + the 10 paragraphs nearest (cosine) to the seeds in a DeepWalk-style node embedding (item 8)
Extraction waits for DeepSeek off-peak hours and stops at --cap-usd; replies are cached.
"""
import argparse, json, os, random, re, sys
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import numpy as np
import rag_baselines as rb
import pyarrow.parquet as pq
from qa_bench import Deepseek

EXTRACT = """Extract the entities and relations from this passage. Reply with JSON only, no prose:
{{"entities": ["full entity name", ...], "relations": [["subject", "relation", "object"], ...]}}
Use the names as written, at most 10 entities and 8 relations.

Passage:
{text}"""
QUERY = """List the named entities (people, places, works, organisations, events) mentioned in this question. Reply with a JSON list of strings only.

Question: {q}"""


def norm(s):
    return re.sub(r"\s+", " ", re.sub(r"[^\w\s]", " ", s.lower())).strip()


def parse(txt, key=None):
    m = re.search(r"\{.*\}|\[.*\]", txt, re.S)
    try:
        d = json.loads(m.group(0)) if m else None
    except Exception:
        return None
    return d.get(key, []) if key and isinstance(d, dict) else d


def build_graph(texts, extracted):
    """Nodes: entities (by normalised name) and paragraphs. Edges: paragraph-entity, and subject-object per relation."""
    ent_id, edges = {}, defaultdict(float)
    n_par = len(texts)

    def eid(name):
        k = norm(name)
        if len(k) < 2:
            return None
        return ent_id.setdefault(k, n_par + len(ent_id))

    for p, ex in enumerate(extracted):
        for e in ex.get("entities", []):
            if isinstance(e, str) and (i := eid(e)) is not None:
                edges[(p, i)] += 1
        for r in ex.get("relations", []):
            if isinstance(r, list) and len(r) == 3 and all(isinstance(x, str) for x in r):
                a, b = eid(r[0]), eid(r[2])
                if a is not None and b is not None and a != b:
                    edges[(a, b)] += 1
    return ent_id, edges, n_par + len(ent_id)


def adjacency(edges, n):
    import scipy.sparse as sp
    r, c, v = zip(*[(a, b, w) for (a, b), w in edges.items()]) if edges else ([], [], [])
    a = sp.coo_matrix((v, (r, c)), shape=(n, n)).tocsr()
    return (a + a.T).tocsr()


def ppr(adj, seeds, alpha=0.5, iters=20):
    deg = np.asarray(adj.sum(1)).ravel()
    deg[deg == 0] = 1
    p0 = np.zeros(adj.shape[0])
    for s, w in seeds.items():
        p0[s] += w
    if p0.sum() == 0:
        return p0
    p0 /= p0.sum()
    p = p0.copy()
    for _ in range(iters):
        p = alpha * p0 + (1 - alpha) * (adj.T @ (p / deg))
    return p


def deepwalk(adj, dim=64, walks=10, length=20, window=4, seed=0):
    """Random walks -> windowed co-occurrence -> positive PMI -> truncated SVD (the matrix DeepWalk/node2vec factorise)."""
    import scipy.sparse as sp
    from scipy.sparse.linalg import svds
    rng = np.random.default_rng(seed)
    n = adj.shape[0]
    indptr, indices, data = adj.indptr, adj.indices, adj.data
    rows, cols = [], []
    for s in range(n):
        if indptr[s] == indptr[s + 1]:
            continue
        for _ in range(walks):
            cur, path = s, [s]
            for _ in range(length):
                lo, hi = indptr[cur], indptr[cur + 1]
                if lo == hi:
                    break
                w = data[lo:hi]
                cur = indices[lo + rng.choice(hi - lo, p=w / w.sum())]
                path.append(cur)
            for i, a in enumerate(path):
                for b in path[i + 1:i + 1 + window]:
                    rows += [a, b]; cols += [b, a]
    c = sp.coo_matrix((np.ones(len(rows)), (rows, cols)), shape=(n, n)).tocsr()
    tot = c.sum()
    rs = np.asarray(c.sum(1)).ravel() + 1e-9
    c = c.tocoo()
    pmi = np.log(c.data * tot / (rs[c.row] * rs[c.col]))
    keep = pmi > 0
    m = sp.coo_matrix((pmi[keep], (c.row[keep], c.col[keep])), shape=(n, n)).tocsr()
    u, s, _ = svds(m, k=min(dim, n - 2))
    emb = u * np.sqrt(s)
    return emb / (np.linalg.norm(emb, axis=1, keepdims=True) + 1e-9)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("data")
    ap.add_argument("--key-file", required=True)
    ap.add_argument("--n", type=int, default=500)
    ap.add_argument("--cap-usd", type=float, default=3.0)
    ap.add_argument("--cache", default="graph-cache.json")
    ap.add_argument("--workers", type=int, default=8)
    ap.add_argument("--allow-peak", action="store_true")
    ap.add_argument("--graph", choices=["llm", "rule"], default="llm", help="rule: capitalised-phrase NER (rb.entities), no LLM calls")
    ap.add_argument("--query-ents", choices=["llm", "rule", "none"], default="llm",
                    help="seed entities of the question: llm (a DeepSeek call per query), rule (rule NER, no call), none (top-5 paragraphs only)")
    ap.add_argument("--no-relations", action="store_true", help="ablation: keep the LLM's entities, drop its relations")
    ap.add_argument("--entities-file", help='JSON {"paragraphs": [[entity,...]], "queries": [[...]]} replacing the extractor (see ner_extract.py)')
    ap.add_argument("--dump-entities", help="write the entities used, in the --entities-file format")
    ap.add_argument("--walk-add", type=int, default=10, help="memories the walk adds to the reranker's pool")
    ap.add_argument("--unseen-of", type=int, help="score only questions whose gold paragraphs are not among the paragraphs of questions [0, N) of the shuffle (what a model trained on those saw)")
    ap.add_argument("--seed-mode", choices=["entities", "facts", "both"], default="entities",
                    help="what starts the walk besides the top paragraphs: the question's entities, the extracted triples nearest the question (HippoRAG 2's idea; needs relations, so --graph llm), or both")
    ap.add_argument("--fact-k", type=int, default=5, help="triples taken for --seed-mode facts/both")
    ap.add_argument("--split", type=int, default=0, help="take questions [split, split+n) of the shuffle (held-out run: 500)")
    a = ap.parse_args()
    rows = pq.read_table(a.data).to_pylist()
    random.Random(0).shuffle(rows)
    qs = rows[a.split:a.split + a.n]
    idx, texts = {}, []
    for q in qs:
        for t, s in zip(q["context"]["title"], q["context"]["sentences"]):
            if t not in idx:
                idx[t] = len(texts)
                texts.append(f"{t}. " + " ".join(s))
    llm = Deepseek(Path(a.key_file).read_text().strip(), a.cap_usd, a.allow_peak, a.cache)
    print(f"{len(qs)} questions, {len(texts)} paragraphs; graph = {a.graph}", file=sys.stderr)

    def ext(t):
        d = parse(llm.chat(EXTRACT.format(text=t[:2500]), max_tokens=500))
        return d if isinstance(d, dict) else {}

    if a.entities_file:
        d = json.load(open(a.entities_file))
        extracted, qents = [{"entities": e} for e in d["paragraphs"]], d["queries"]
        assert len(extracted) == len(texts) and len(qents) == len(qs), "entities file does not match this corpus"
    elif a.graph == "rule":  # control: the same graph, PPR and fusion, entities from the rule-based NER and no relations
        extracted = [{"entities": sorted(rb.entities(t))} for t in texts]
        qents = [sorted(rb.entities(q["question"])) for q in qs]
    else:
        with ThreadPoolExecutor(a.workers) as pool:
            extracted = list(pool.map(ext, texts))
            qents = list(pool.map(lambda q: [e for e in (parse(llm.chat(QUERY.format(q=q["question"]), max_tokens=200)) or []) if isinstance(e, str)], qs))
    if a.query_ents != "llm":  # ablation: how much of the gain needs an LLM call at query time
        qents = [sorted(rb.entities(q["question"])) if a.query_ents == "rule" else [] for q in qs]
    if a.no_relations:
        extracted = [{"entities": e.get("entities", [])} for e in extracted]
    if a.dump_entities:
        json.dump({"paragraphs": [e.get("entities", []) for e in extracted], "queries": qents}, open(a.dump_entities, "w"))
    llm.flush()
    print(f"extraction: {llm.calls} fresh calls, ${llm.spent:.3f}; {sum(1 for e in extracted if e)} / {len(texts)} paragraphs parsed", file=sys.stderr)

    ent_id, edges, n = build_graph(texts, extracted)
    adj = adjacency(edges, n)
    print(f"graph: {len(ent_id)} entities, {len(edges)} edges", file=sys.stderr)
    emb = deepwalk(adj)

    ix = rb.Index(texts)
    from sentence_transformers import CrossEncoder
    ce = CrossEncoder("cross-encoder/ms-marco-MiniLM-L-6-v2", device="cpu", max_length=256)

    fact_nodes, fact_vecs, qvecs = [], None, None
    if a.seed_mode != "entities":
        for ex in extracted:
            for r in ex.get("relations", []):
                if isinstance(r, list) and len(r) == 3 and all(isinstance(x, str) for x in r):
                    sj, ob = norm(r[0]), norm(r[2])
                    if sj in ent_id and ob in ent_id:
                        fact_nodes.append((ent_id[sj], ent_id[ob], " ".join(r)))
        fact_vecs = rb.embed([t for _, _, t in fact_nodes])
        qvecs = rb.embed([q["question"] for q in qs])
        print(f"facts: {len(fact_nodes)} triples embedded for seeding", file=sys.stderr)

    def seeds_for(qi, base):
        s = defaultdict(float)
        if a.seed_mode in ("entities", "both"):
            for e in qents[qi]:
                k = norm(e)
                if k in ent_id:
                    s[ent_id[k]] += 1.0
        if a.seed_mode in ("facts", "both"):
            for j in np.argsort(-(fact_vecs @ qvecs[qi]))[:a.fact_k]:
                s[fact_nodes[j][0]] += 1.0
                s[fact_nodes[j][1]] += 1.0
        for p in base[:5]:
            s[p] += 0.5
        return s

    def rerank(q, cand):
        sc = ce.predict([(q, texts[i]) for i in cand], batch_size=50, show_progress_bar=False)
        return [cand[j] for j in np.argsort(-sc)]

    seen = {t for r in rows[:a.unseen_of] for t in r["context"]["title"]} if a.unseen_of else set()
    kept = [qi for qi, q in enumerate(qs) if not (seen & set(q["supporting_facts"]["title"]))]
    if a.unseen_of:
        print(f"unseen-of {a.unseen_of}: {len(kept)} of {len(qs)} questions have no gold paragraph the model trained on; {len(seen & set(idx))} of {len(idx)} pooled paragraphs were in its training set", file=sys.stderr)
    prec = defaultdict(lambda: [0.0, 0.0])  # system -> summed passage recall@2, @5 (the HippoRAG papers' metric: the share of gold paragraphs found)
    flags = defaultdict(lambda: defaultdict(list))  # variant -> metric -> per-question 0/1, for the paired test
    stats = defaultdict(lambda: [0, 0, 0, 0, 0, 0])  # all5, all10, pool-has-both, bridge n, bridge all5, bridge all10
    for qi, q in enumerate(qs):
        if qi not in kept:
            continue
        g = {idx[t] for t in set(q["supporting_facts"]["title"])}
        base = list(ix.hybrid(q["question"], 30))
        order_base = rerank(q["question"], base)
        s = seeds_for(qi, order_base)
        p = ppr(adj, s)
        ppr_top = [i for i in np.argsort(-p[:len(texts)]) if i not in set(order_base[:5])][:a.walk_add]
        pool_ppr = base + [i for i in ppr_top if i not in set(base)]
        rrf = rb.rrf([order_base, list(np.argsort(-p[:len(texts)])[:30])])[:30]
        sv = np.zeros(emb.shape[1])
        for node, w in s.items():
            sv += w * emb[node]
        sim = emb[:len(texts)] @ sv
        ne_top = [i for i in np.argsort(-sim) if i not in set(order_base[:5])][:10]
        pool_ne = base + [i for i in ne_top if i not in set(base)]
        ppr_order = rerank(q["question"], pool_ppr)
        pool_rrf = rb.rrf([ppr_order, list(np.argsort(-p[:len(texts)])[:30])])[:40]  # the shipped shape: expanded pool, reranked, fused with PPR
        keep5 = ppr_order[:5] + [i for i in pool_rrf if i not in set(ppr_order[:5])]  # reranker's top 5 untouched, the walk only reorders below
        variants = {"baseline (rerank pool 30)": order_base, "ppr": ppr_order,
                    "ppr-rrf": rrf, "ppr-pool-rrf": pool_rrf, "ppr-pool-keep5": keep5, "node-emb": rerank(q["question"], pool_ne)}
        pools = {"baseline (rerank pool 30)": set(base), "ppr": set(pool_ppr), "ppr-rrf": set(rrf),
                 "ppr-pool-rrf": set(pool_rrf), "ppr-pool-keep5": set(keep5), "node-emb": set(pool_ne)}
        for name, order in {**variants, "bm25": list(ix.bm25(q["question"], 10)), "dense": list(ix.dense(q["question"], 10)),
                            "hybrid": base[:10]}.items():
            prec[name][0] += len(g & set(order[:2])) / len(g)
            prec[name][1] += len(g & set(order[:5])) / len(g)
        for name, order in variants.items():
            st = stats[name]
            a5, a10 = g <= set(order[:5]), g <= set(order[:10])
            st[0] += a5; st[1] += a10; st[2] += g <= pools[name]
            flags[name]["all@5"].append(a5); flags[name]["all@10"].append(a10); flags[name]["all@2"].append(g <= set(order[:2]))
            flags[name]["bridge all@10"].append(a10 if q["type"] == "bridge" else None)
            if q["type"] == "bridge":
                st[3] += 1; st[4] += a5; st[5] += a10
        if (qi + 1) % 100 == 0:
            print(f"  {qi + 1}/{len(qs)}", file=sys.stderr, flush=True)
    N = len(kept)
    for name, st in stats.items():
        print(f"{name:28} pool-has-both {100 * st[2] / N:5.1f} | all@5 {100 * st[0] / N:5.1f} all@10 {100 * st[1] / N:5.1f} | "
              f"bridge all@5 {100 * st[4] / st[3]:5.1f} all@10 {100 * st[5] / st[3]:5.1f}")
    from math import comb
    print("passage recall (share of gold paragraphs in the top k, averaged over questions):")
    for name, (r2, r5) in prec.items():
        print(f"  {name:28} R@2 {100 * r2 / N:5.1f}  R@5 {100 * r5 / N:5.1f}")
    base = flags["baseline (rerank pool 30)"]
    for name in list(stats)[1:]:
        for m in ("all@2", "all@5", "all@10", "bridge all@10"):
            pairs = [(x, y) for x, y in zip(flags[name][m], base[m]) if x is not None]
            g_ = sum(1 for x, y in pairs if x and not y); l_ = sum(1 for x, y in pairs if y and not x); n_ = g_ + l_
            p = min(1.0, 2 * sum(comb(n_, i) for i in range(min(g_, l_) + 1)) / 2 ** n_) if n_ else 1.0
            print(f"paired {name} vs baseline on {m}: gained {g_} lost {l_} p={p:.4f}")
    print(f"DeepSeek: {llm.calls} fresh calls, ${llm.spent:.3f} (cap ${a.cap_usd})")


if __name__ == "__main__":
    main()
