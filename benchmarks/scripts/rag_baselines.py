#!/usr/bin/env python3
"""Baselines for AIKOQL's memory retrieval: BM25, dense, hybrid RRF and a graph-RAG-lite, on the same data.

Two retrieval tasks, scored without an LLM judge:

  lme      LongMemEval-S (Wu et al. 2024): per question, a haystack of ~50 chat sessions; find the evidence sessions.
           Items are the user turns, collapsed to sessions in rank order, exactly as longmemeval.py does for AIKOQL.
           Metrics: recall_any@k, recall_all@k, NDCG@k, k in {5, 10}.
  hotpot   HotpotQA distractor validation (Yang et al. 2018), pooled: the paragraphs of N questions form ONE corpus
           and each question must find its two supporting paragraphs in it (the harder, HippoRAG-style setting).
           Metrics: recall_all@2, recall_all@5, recall_any@5 (both gold paragraphs in the top k), by question type.

Systems (all use all-MiniLM-L6-v2 for dense, the same model AIKOQL uses by default):
  bm25     Okapi BM25 over lowercase word tokens
  dense    cosine similarity of embeddings
  hybrid   reciprocal rank fusion (k=60) of bm25 and dense: the usual "hybrid RAG"
  graph    GraphRAG-lite, no LLM: capitalised-phrase entities link passages; personalised PageRank from the
           query's entities and the dense top hits; fused with dense. It is NOT Microsoft GraphRAG (no LLM
           extraction, no community summaries), it is the cheap structural idea behind HippoRAG.
  aikoql   (hotpot only here) memory_store / memory_search over MCP stdio; LongMemEval uses longmemeval.py.

  rag_baselines.py subset  LME.json OUT.json --n 120 --seed 0        stratified subset of LongMemEval questions
  rag_baselines.py lme     SUBSET.json --out F.json
  rag_baselines.py hotpot  VAL.parquet --n 500 --out F.json [--aikoql BINARY]
"""
import argparse, json, math, os, random, re, shutil, subprocess, sys, tempfile, time
from collections import defaultdict
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))

TOK = re.compile(r"[a-z0-9]+")


def toks(t):
    return TOK.findall(t.lower())


_model = None
_ce = None


def embed(texts):
    global _model
    import numpy as np
    from sentence_transformers import SentenceTransformer
    if _model is None:
        _model = SentenceTransformer("sentence-transformers/all-MiniLM-L6-v2", device="cpu")
    return np.asarray(_model.encode(texts, batch_size=64, normalize_embeddings=True, show_progress_bar=False))


def rrf(rank_lists, k=60):
    s = defaultdict(float)
    for rl in rank_lists:
        for r, i in enumerate(rl):
            s[i] += 1.0 / (k + r + 1)
    return sorted(s, key=lambda i: -s[i])


ENT = re.compile(r"\b(?:[A-Z][\w'’.-]+(?:\s+(?:of|the|de|von|van|and|&)\s+|\s+)?)+")


def entities(text):
    out = set()
    for m in ENT.findall(text):
        e = m.strip().strip(".,;:()").lower()
        if len(e) > 2 and e not in {"the", "this", "that", "what", "who", "which", "when", "where", "how", "was", "were", "are"}:
            out.add(e)
    return out


class Index:
    """One corpus: ranked retrieval by each system. Items are strings; results are item indices."""

    def __init__(self, items, titles=None):
        import numpy as np
        from rank_bm25 import BM25Okapi
        self.items = items
        self.bm = BM25Okapi([toks(t) or ["_"] for t in items])
        self.emb = embed(items)
        self.np = np
        # graph: passage <-> entity bipartite graph
        self.ents = [entities((titles[i] + ". " if titles else "") + t) for i, t in enumerate(items)]
        self.by_ent = defaultdict(list)
        for i, es in enumerate(self.ents):
            for e in es:
                self.by_ent[e].append(i)

    def bm25(self, q, k):
        s = self.bm.get_scores(toks(q) or ["_"])
        return list(self.np.argsort(-s)[:k])

    def dense_scores(self, q):
        return self.emb @ embed([q])[0]

    def dense(self, q, k):
        return list(self.np.argsort(-self.dense_scores(q))[:k])

    def hybrid(self, q, k):
        return rrf([self.bm25(q, 100), self.dense(q, 100)])[:k]

    def rerank(self, q, k, pool=int(os.environ.get("RERANK_POOL", 50))):
        """Hybrid top-`pool` re-scored by a cross-encoder (ms-marco-MiniLM-L-6-v2): the stage most RAG stacks add."""
        global _ce
        if _ce is None:
            from sentence_transformers import CrossEncoder
            _ce = CrossEncoder(os.environ.get("RERANK_MODEL", "cross-encoder/ms-marco-MiniLM-L-6-v2"), device="cpu", max_length=256)
        cand = self.hybrid(q, pool)
        sc = _ce.predict([(q, self.items[i]) for i in cand], batch_size=64, show_progress_bar=False)
        return [cand[j] for j in self.np.argsort(-sc)[:k]]

    def graph(self, q, k, seeds=5, alpha=0.5, iters=20):
        """Personalised PageRank over passage-entity links, seeded from the query's entities and the dense top hits."""
        ds = self.dense_scores(q)
        top = list(self.np.argsort(-ds)[:seeds])
        n = len(self.items)
        p = defaultdict(float)
        for i in top:
            p[i] += 1.0 / seeds
        qe = entities(q)
        hit = [i for e in qe for i in self.by_ent.get(e, [])]
        for i in hit:
            p[i] += 1.0 / max(1, len(hit)) if hit else 0
        z = sum(p.values()) or 1.0
        p = {i: v / z for i, v in p.items()}
        # passages with many entity neighbours spread thin: a hub entity (shared by many passages) is down-weighted
        r = dict(p)
        for _ in range(iters):
            nxt = defaultdict(float)
            for i, v in r.items():
                es = self.ents[i]
                if not es:
                    continue
                share = v * (1 - alpha) / len(es)
                for e in es:
                    nb = self.by_ent[e]
                    w = share / len(nb)
                    for j in nb:
                        nxt[j] += w
            for i, v in p.items():
                nxt[i] += alpha * v
            r = nxt
        graph_rank = sorted(r, key=lambda i: -r[i])[:100]
        return rrf([list(self.np.argsort(-ds)[:100]), graph_rank])[:k]


def ndcg(ranked, gold, k):
    dcg = sum(1 / math.log2(i + 2) for i, s in enumerate(ranked[:k]) if s in gold)
    idcg = sum(1 / math.log2(i + 2) for i in range(min(len(gold), k)))
    return dcg / idcg if idcg else 0.0


def pct(rows, key):
    return round(100 * sum(r[key] for r in rows) / len(rows), 1) if rows else None


def make_subset(a):
    data = [q for q in json.load(open(a.data)) if not q["question_id"].endswith("_abs")]
    by = defaultdict(list)
    for q in data:
        by[q["question_type"]].append(q)
    rnd = random.Random(a.seed)
    out = []
    types = sorted(by)
    per = a.n // len(types)
    for t in types:
        rnd.shuffle(by[t])
        out += by[t][:per]
    Path(a.out).write_text(json.dumps(out))
    print(f"{len(out)} questions, {per} per type: {types}")


SYSTEMS = ["bm25", "dense", "hybrid", "graph", "rerank"]


def run_lme(a):
    qs = json.load(open(a.data))
    rows = {s: [] for s in SYSTEMS}
    t0 = time.time()
    for qi, q in enumerate(qs):
        items, sess = [], []
        for sid, session in zip(q["haystack_session_ids"], q["haystack_sessions"]):
            for turn in session:
                if turn["role"] == "user" and turn["content"].strip():
                    items.append(turn["content"])
                    sess.append(sid)
        ix = Index(items)
        gold = set(q["answer_session_ids"])
        for s in SYSTEMS:
            ranked = []
            for i in getattr(ix, s)(q["question"], 100):
                if sess[i] not in ranked:
                    ranked.append(sess[i])
            row = {"type": q["question_type"]}
            for k in (5, 10):
                top = set(ranked[:k])
                row[f"recall_any@{k}"] = float(bool(top & gold))
                row[f"recall_all@{k}"] = float(gold <= top)
                row[f"ndcg@{k}"] = ndcg(ranked, gold, k)
            rows[s].append(row)
        if (qi + 1) % 10 == 0:
            print(f"  {qi + 1}/{len(qs)} {time.time() - t0:.0f}s", file=sys.stderr, flush=True)
    summarize(rows, ["recall_any@5", "recall_any@10", "recall_all@5", "recall_all@10", "ndcg@10"], "type", a.out)


def run_hotpot(a):
    import pyarrow.parquet as pq
    rows_all = pq.read_table(a.data).to_pylist()
    rnd = random.Random(a.seed)
    rnd.shuffle(rows_all)
    qs = rows_all[a.split: a.split + a.n]
    titles, texts, idx = [], [], {}
    for q in qs:
        for t, sents in zip(q["context"]["title"], q["context"]["sentences"]):
            if t not in idx:
                idx[t] = len(texts)
                titles.append(t)
                texts.append(f"{t}. " + " ".join(sents))  # every system sees the same string, title included
    print(f"{len(qs)} questions, {len(texts)} pooled paragraphs", file=sys.stderr)
    ix = Index(texts)
    rows = {s: [] for s in SYSTEMS}
    for q in qs:
        gold = {idx[t] for t in set(q["supporting_facts"]["title"])}
        for s in SYSTEMS:
            ranked = [int(i) for i in getattr(ix, s)(q["question"], 10)]
            rows[s].append({"type": q["type"], **hot_metrics(ranked, gold)})
    for spec in filter(None, (a.aikoql_variants or "aikoql:").split(";")) if a.aikoql else []:
        name, _, env = spec.partition(":")
        old = {k: os.environ.get(k) for k in (e.split("=")[0] for e in env.split(",") if e)}
        for e in filter(None, env.split(",")):
            os.environ[e.split("=")[0]] = e.split("=")[1]
        try:
            rows[name] = run_aikoql_hotpot(a, qs, titles, texts, idx)
        finally:
            for k, v in old.items():
                os.environ.pop(k, None) if v is None else os.environ.__setitem__(k, v)
    summarize(rows, ["recall_all@2", "recall_all@5", "recall_any@5", "recall_all@10"], "type", a.out)


def hot_metrics(ranked, gold):
    return {"recall_all@2": float(gold <= set(ranked[:2])), "recall_all@5": float(gold <= set(ranked[:5])),
            "recall_any@5": float(bool(gold & set(ranked[:5]))), "recall_all@10": float(gold <= set(ranked[:10]))}


def wait_idle(m, quiet_s=6, limit_s=900):
    """Every store writes the memory and, later, its embedding: wait until the journal stops growing, so no query runs
    while embeddings are still being written (a query then silently falls back to keywords)."""
    last, still, t0 = -1, 0.0, time.time()
    while still < quiet_s and time.time() - t0 < limit_s:
        seq = m.tool("health", {}).get("journal_seq")
        still = still + 2 if seq == last else 0.0
        last = seq
        time.sleep(2)


def run_aikoql_hotpot(a, qs, titles, texts, idx):
    from longmemeval import Mcp, unfence
    work = tempfile.mkdtemp(prefix="aikoql-hotpot-")
    m = Mcp(a.aikoql, os.path.join(work, "db"), os.path.join(work, "memory"))
    out = []
    try:
        for i, (t, x) in enumerate(zip(titles, texts)):
            m.tool("memory_store", {"subject": "hotpot", "name": f"p{i}", "description": "", "content": x})
        wait_idle(m)
        for q in qs:
            t0 = time.time()
            hits = m.tool("memory_search", {"subject": "hotpot", "query": q["question"], "max_results": 10,
                                            "wait_for_freshness_ms": 120000})
            ms = round((time.time() - t0) * 1000)
            fence = hits.get("fence", {})
            ranked = []
            for h in hits.get("results", []):
                nm = unfence(h["name"], fence)
                if re.fullmatch(r"p\d+", nm):
                    ranked.append(int(nm[1:]))
            gold = {idx[t] for t in set(q["supporting_facts"]["title"])}
            out.append({"type": q["type"], "ms": ms, "semantic": hits.get("semantic"),
                        "reranked_by": hits.get("reranked_by"), **hot_metrics(ranked, gold)})
        sem = sum(1 for r in out if r["semantic"])
        med = sorted(r["ms"] for r in out)[len(out) // 2]
        print(f"  aikoql: {sem}/{len(out)} queries ran the semantic leg, reranked by "
              f"{sorted({str(r['reranked_by']) for r in out})}, median {med} ms", file=sys.stderr, flush=True)
    finally:
        m.close()
        shutil.rmtree(work, ignore_errors=True)
    return out


def summarize(rows, keys, group, out):
    res = {}
    for s, rs in rows.items():
        res[s] = {"overall": {k: pct(rs, k) for k in keys} | {"n": len(rs)}}
        for t in sorted({r[group] for r in rs}):
            sub = [r for r in rs if r[group] == t]
            res[s][t] = {k: pct(sub, k) for k in keys} | {"n": len(sub)}
    for t in ["overall"] + sorted({r[group] for rs in rows.values() for r in rs}):
        print(f"\n{t}")
        print(f"  {'system':8} " + " ".join(f"{k:>14}" for k in keys) + "      n")
        for s in res:
            if t in res[s]:
                print(f"  {s:8} " + " ".join(f"{res[s][t][k]:14.1f}" for k in keys) + f"  {res[s][t]['n']:5d}")
    ref = "hybrid" if "hybrid" in rows else None
    key = keys[1] if len(keys) > 1 else keys[0]
    if ref:
        print(f"\npaired exact McNemar against {ref} on {key} (b = ref only right, c = system only right):")
        for sname, rs in rows.items():
            if sname == ref:
                continue
            b = sum(1 for x, y in zip(rows[ref], rs) if x[key] and not y[key])
            c = sum(1 for x, y in zip(rows[ref], rs) if y[key] and not x[key])
            n = b + c
            p = min(1.0, 2 * sum(math.comb(n, i) for i in range(0, min(b, c) + 1)) / 2 ** n) if n else 1.0
            print(f"  {sname:10} b={b:3d} c={c:3d}  p={p:.3f}")
    if out:
        Path(out).write_text(json.dumps({"results": res, "rows": rows}, indent=1))


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("subset"); s.add_argument("data"); s.add_argument("out"); s.add_argument("--n", type=int, default=120); s.add_argument("--seed", type=int, default=0)
    l = sub.add_parser("lme"); l.add_argument("data"); l.add_argument("--out")
    h = sub.add_parser("hotpot"); h.add_argument("data"); h.add_argument("--n", type=int, default=500); h.add_argument("--seed", type=int, default=0)
    h.add_argument("--split", type=int, default=0, help="first question of the shuffle (500 = the held-out half of the entity-model study)")
    h.add_argument("--out"); h.add_argument("--aikoql")
    h.add_argument("--aikoql-variants", help="name:ENV=1,ENV2=1;name2:... one AIKOQL server per variant")
    a = ap.parse_args()
    {"subset": make_subset, "lme": run_lme, "hotpot": run_hotpot}[a.cmd](a)


if __name__ == "__main__":
    main()
