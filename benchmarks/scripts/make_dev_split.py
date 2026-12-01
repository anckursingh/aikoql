#!/usr/bin/env python3
"""A dev split for choosing fixes, disjoint from the HippoRAG test questions the comparison is reported on.

  make_dev_split.py HOTPOT.parquet TWIKI_DEV.parquet MUSIQUE_DEV.jsonl HIPPORAG_DIR OUT_DIR [--n 500] [--seed 0]

Per dataset: N questions from the official dev release that are NOT in HippoRAG's 1,000 (matched by id, or by question text for
HotpotQA) and, for HotpotQA, not among the questions the entity tagger trained on (the first 500 of the seeded shuffle that
rag_baselines.py / graph_ppr.py use). Written in HippoRAG's own file format (<name>.json, <name>_corpus.json), so
hipporag_compare.py and ner_dump read them unchanged; the corpus is every candidate passage of the chosen questions.
"""
import argparse, json, random
import pyarrow.parquet as pq


def pairs(d):
    return list(zip(d["title"], d["sent_id"])) if isinstance(d, dict) else d


def main():
    ap = argparse.ArgumentParser()
    for x in ("hotpot", "twiki", "musique", "hippo", "out"):
        ap.add_argument(x)
    ap.add_argument("--n", type=int, default=500); ap.add_argument("--seed", type=int, default=0)
    a = ap.parse_args()
    import os
    os.makedirs(a.out, exist_ok=True)

    # HotpotQA: the distractor validation split, minus HippoRAG's questions and the tagger's training questions
    rows = pq.read_table(a.hotpot).to_pylist(); random.Random(0).shuffle(rows)
    trained = {r["question"] for r in rows[:500]}
    hip = {q["question"] for q in json.load(open(f"{a.hippo}/hotpotqa.json"))}
    pool = sorted((r for r in rows if r["question"] not in hip and r["question"] not in trained), key=lambda r: r["id"])
    qs = random.Random(a.seed).sample(pool, a.n)
    out_q, corpus, seen = [], [], set()
    for r in qs:
        ctx = [[t, list(s)] for t, s in zip(r["context"]["title"], r["context"]["sentences"])]
        out_q.append({"_id": r["id"], "question": r["question"], "answer": r["answer"], "type": r["type"], "context": ctx,
                      "supporting_facts": [[t, int(i)] for t, i in zip(r["supporting_facts"]["title"], r["supporting_facts"]["sent_id"])]})
        for t, s in ctx:
            if t not in seen:
                seen.add(t); corpus.append({"title": t, "text": " ".join(s)})
    json.dump(out_q, open(f"{a.out}/hotpotqa.json", "w")); json.dump(corpus, open(f"{a.out}/hotpotqa_corpus.json", "w"))
    print("hotpotqa", len(out_q), len(corpus), "(pool", len(pool), ")")

    # 2WikiMultiHopQA: the dev release, minus HippoRAG's ids
    t2 = pq.read_table(a.twiki).to_pylist()
    hip = {q["_id"] for q in json.load(open(f"{a.hippo}/2wikimultihopqa.json"))}
    pool = sorted((r for r in t2 if r["id"] not in hip), key=lambda r: r["id"])
    qs = random.Random(a.seed).sample(pool, a.n)
    out_q, corpus, seen = [], [], set()
    for r in qs:
        c = r["context"]; ctx = [[t, list(s)] for t, s in zip(c["title"], c["sentences"])]
        out_q.append({"_id": r["id"], "question": r["question"], "answer": r["answer"], "type": r["type"], "context": ctx,
                      "supporting_facts": [[t, int(i)] for t, i in pairs(r["supporting_facts"])]})
        for t, s in ctx:
            if t not in seen:
                seen.add(t); corpus.append({"title": t, "text": " ".join(s)})
    json.dump(out_q, open(f"{a.out}/2wikimultihopqa.json", "w")); json.dump(corpus, open(f"{a.out}/2wikimultihopqa_corpus.json", "w"))
    print("2wikimultihopqa", len(out_q), len(corpus), "(pool", len(pool), ")")

    # MuSiQue: the answerable dev release, minus HippoRAG's ids
    m = [json.loads(l) for l in open(a.musique)]
    hip = {q["id"] for q in json.load(open(f"{a.hippo}/musique.json"))}
    pool = sorted((r for r in m if r["id"] not in hip and r.get("answerable", True)), key=lambda r: r["id"])
    qs = random.Random(a.seed).sample(pool, min(a.n, len(pool)))
    corpus, seen = [], set()
    for r in qs:
        for p in r["paragraphs"]:
            k = (p["title"].strip(), p["paragraph_text"].strip())
            if k not in seen:
                seen.add(k); corpus.append({"title": p["title"], "text": p["paragraph_text"]})
    json.dump(qs, open(f"{a.out}/musique.json", "w")); json.dump(corpus, open(f"{a.out}/musique_corpus.json", "w"))
    print("musique", len(qs), len(corpus), "(pool", len(pool), ")")
    for d in ("hotpotqa", "2wikimultihopqa", "musique"):
        q = json.load(open(f"{a.out}/{d}.json")); c = json.load(open(f"{a.out}/{d}_corpus.json"))
        json.dump({"texts": [f"{e['title']}. {e['text']}" for e in c], "questions": [x["question"] for x in q]}, open(f"{a.out}/{d}.ner-in.json", "w"))


if __name__ == "__main__":
    main()
