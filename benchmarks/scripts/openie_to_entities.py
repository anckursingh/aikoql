#!/usr/bin/env python3
"""HippoRAG's own LLM extraction (its repo's outputs/<dataset>/openie_results_ner_*.json) as an --entities file for hipporag_compare.py.

  openie_to_entities.py OPENIE.json CORPUS.json TAGGER_ENTITIES.json OUT.json [--mode ner|triples|both]

Passages are matched to the corpus by (title, text). Paragraph entities are the LLM's NER list (ner), the subject and object of
its triples (triples: the nodes HippoRAG's own graph is built from), or both. The question side is copied from the tagger's file,
so a comparison of the two entity files isolates how the PASSAGES are extracted.
"""
import argparse, ast, json


def main():
    ap = argparse.ArgumentParser()
    for x in ("openie", "corpus", "tagger", "out"):
        ap.add_argument(x)
    ap.add_argument("--mode", choices=["ner", "triples", "both"], default="both")
    a = ap.parse_args()
    docs = json.load(open(a.openie))["docs"]
    corpus = json.load(open(a.corpus))
    by_key = {(d["title"].strip(), d["text"].strip()): d for d in docs}
    out, missing = [], 0
    for e in corpus:
        d = by_key.get((e["title"].strip(), e["text"].strip()))
        if d is None:
            missing += 1; out.append([]); continue
        ents = []
        if a.mode in ("ner", "both"):
            ents += ast.literal_eval(d["extracted_entities"]) if isinstance(d["extracted_entities"], str) else d["extracted_entities"]
        if a.mode in ("triples", "both"):
            tr = ast.literal_eval(d["extracted_triples"]) if isinstance(d["extracted_triples"], str) else d["extracted_triples"]
            ents += [x for t in tr if isinstance(t, (list, tuple)) and len(t) == 3 for x in (t[0], t[2])]
        out.append(sorted({x for x in ents if isinstance(x, str)}))
    t = json.load(open(a.tagger))
    json.dump({"paragraphs": out, "queries": t["queries"]}, open(a.out, "w"))
    print(f"{len(corpus)} passages, {missing} not matched; mean {sum(map(len, out)) / len(out):.1f} entities per passage")


if __name__ == "__main__":
    main()
