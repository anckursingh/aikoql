#!/usr/bin/env python3
"""Entities for every paragraph and question of graph_ppr.py's corpus from a local NER model, in --entities-file format.

  ner_extract.py HOTPOT.parquet --model dslim/bert-base-NER --out ents.json [--n 500] [--split 0]
  ner_extract.py HOTPOT.parquet --gliner urchade/gliner_small-v2.1 --out ents.json   (zero-shot labels)
"""
import argparse, json, random, time
import pyarrow.parquet as pq

LABELS = ["person", "organisation", "location", "work of art", "event", "product", "film", "album", "book"]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("data")
    ap.add_argument("--model")
    ap.add_argument("--gliner")
    ap.add_argument("--out", required=True)
    ap.add_argument("--n", type=int, default=500)
    ap.add_argument("--split", type=int, default=0)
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
    if a.gliner:
        from gliner import GLiNER
        m = GLiNER.from_pretrained(a.gliner)
        ner = lambda t: sorted({e["text"] for e in m.predict_entities(t[:2500], LABELS, threshold=0.4)})
    else:
        from transformers import pipeline
        p = pipeline("token-classification", model=a.model, aggregation_strategy="simple", device="cpu")
        ner = lambda t: sorted({e["word"].strip() for e in p(t[:2500])})
    t0 = time.time()
    paras = [ner(t) for t in texts]
    dt = time.time() - t0
    json.dump({"paragraphs": paras, "queries": [ner(q["question"]) for q in qs]}, open(a.out, "w"))
    print(f"{len(texts)} paragraphs in {dt:.0f}s = {1000 * dt / len(texts):.0f} ms each; mean {sum(map(len, paras)) / len(paras):.1f} entities")


if __name__ == "__main__":
    main()
