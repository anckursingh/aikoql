#!/usr/bin/env python3
"""Why does an entity graph help a bridge question? Only if its two gold paragraphs share an entity node.

  entity_overlap.py HOTPOT.parquet ents.json [--n 500] [--split 0]
Reports, over bridge questions: share >= 1 entity; mean entity count per paragraph; the fraction of entities that are hubs
(appear in more than 30 paragraphs, which PPR spreads mass over uselessly).
"""
import argparse, json, random, re
from collections import Counter
import pyarrow.parquet as pq


def norm(s):
    return re.sub(r"\s+", " ", re.sub(r"[^\w\s]", " ", s.lower())).strip()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("data")
    ap.add_argument("ents")
    ap.add_argument("--n", type=int, default=500)
    ap.add_argument("--split", type=int, default=0)
    a = ap.parse_args()
    rows = pq.read_table(a.data).to_pylist()
    random.Random(0).shuffle(rows)
    qs = rows[a.split:a.split + a.n]
    idx, n = {}, 0
    for q in qs:
        for t in q["context"]["title"]:
            if t not in idx:
                idx[t] = n; n += 1
    d = json.load(open(a.ents))
    sets = [{norm(e) for e in es if len(norm(e)) > 1} for es in d["paragraphs"]]
    df = Counter(e for s in sets for e in s)
    b = [q for q in qs if q["type"] == "bridge"]
    def pair(q):
        t = sorted(set(q["supporting_facts"]["title"]))
        return t if len(t) == 2 else None
    share = sum(1 for q in b if (t := pair(q)) and sets[idx[t[0]]] & sets[idx[t[1]]])
    print(f"bridge n={len(b)}: gold pair shares an entity {100 * share / len(b):.1f}% | entities/paragraph {sum(map(len, sets)) / len(sets):.1f} | "
          f"hub entities (df>30) {sum(1 for c in df.values() if c > 30)} of {len(df)}")


if __name__ == "__main__":
    main()
