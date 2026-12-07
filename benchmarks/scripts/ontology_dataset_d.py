#!/usr/bin/env python3
"""Dataset D: the entities, properties, terms and synonyms read from schema files, scored against truth labels.

  ontology_dataset_d.py score --truth TRUTH.jsonl --pred PRED.jsonl --manifest MANIFEST.json --split dev|heldout

Truth and prediction are JSON lines, one record each, as the schema_files_predict example writes them:

  {"input": FILE, "kind": "entity", "entity": NAME}
  {"input": FILE, "kind": "property", "entity": NAME, "property": NAME}
  {"input": FILE, "kind": "term", "name": NAME, "term": "lower-case words"}
  {"input": "FILE_A|FILE_B", "kind": "synonym", "a": NAME, "b": NAME}

Truth may hold other kinds (notes); they are ignored. The manifest maps "<split>/<file>" to each input's licence
and hash. Only the named split is scored, and every input the prediction names must belong to it, so a run over
the wrong files fails instead of scoring. Held-out is scored once, at the end, never while tuning.

Entities and properties: precision, recall and F1 over exact names. Terms: of the truth's names, how many the
prediction reads as the same words. Synonyms: unordered pairs whose names differ (ignoring case and separators),
listed as found, missed and extra, never folded into a score.
"""
import argparse, json, re, sys

SPLITS = ("dev", "heldout")


class ScoreError(ValueError):
    pass


def load(path):
    out = []
    with open(path, encoding="utf-8") as f:
        for n, line in enumerate(f, 1):
            if line.strip():
                try:
                    out.append(json.loads(line))
                except json.JSONDecodeError as e:
                    raise ScoreError(f"{path}:{n}: not JSON: {e}") from e
    return out


def split_inputs(manifest, split):
    """The file names of one split."""
    if split not in SPLITS:
        raise ScoreError(f"split must be one of {SPLITS}")
    return {k.split("/", 1)[1] for k in manifest if k.startswith(split + "/")}


def inputs_of(record):
    return record.get("input", "").split("|")


def _squash(name):
    return re.sub(r"[\W_]+", "", name).lower()


def keyed(records, inputs):
    """Records of the given inputs, as sets and maps keyed for scoring."""
    ent, prop, term, syn = set(), set(), {}, set()
    for r in records:
        if not set(inputs_of(r)) <= inputs:
            continue
        k = r.get("kind")
        if k == "entity":
            ent.add((r["input"], r["entity"]))
        elif k == "property":
            prop.add((r["input"], r["entity"], r["property"]))
        elif k == "term":
            term[(r["input"], r["name"])] = r["term"]
        elif k == "synonym":
            fa, fb = inputs_of(r)
            if _squash(r["a"]) != _squash(r["b"]):
                syn.add(frozenset([(fa, r["a"]), (fb, r["b"])]))
    return ent, prop, term, syn


def prf(truth, pred):
    tp = len(truth & pred)
    p = tp / len(pred) if pred else 0.0
    r = tp / len(truth) if truth else 0.0
    return {"truth": len(truth), "pred": len(pred), "matched": tp, "precision": round(p, 4), "recall": round(r, 4),
            "f1": round(2 * p * r / (p + r), 4) if p + r else 0.0}


def score(truth, pred, inputs):
    stray = sorted({i for r in pred for i in inputs_of(r)} - inputs)
    if stray:
        raise ScoreError(f"the prediction names inputs outside the split: {stray}")
    te, tp, tt, ts = keyed(truth, inputs)
    pe, pp, pt, ps = keyed(pred, inputs)
    exact = sum(pt.get(k) == v for k, v in tt.items())
    pairs = lambda s: sorted(sorted(f"{f}:{n}" for f, n in p) for p in s)
    return {
        "inputs": sorted(inputs),
        "entity": prf(te, pe),
        "property": prf(tp, pp),
        "term": {"truth": len(tt), "exact": exact, "accuracy": round(exact / len(tt), 4) if tt else 0.0,
                 "missing": sum(k not in pt for k in tt),
                 "wrong": sorted(f"{k[0]}:{k[1]} -> {pt[k]!r} (truth {v!r})" for k, v in tt.items()
                                 if k in pt and pt[k] != v)},
        "synonym": {"found": pairs(ts & ps), "missed": pairs(ts - ps), "extra": pairs(ps - ts)},
        "entity_misses": sorted(f"{i}:{e}" for i, e in te - pe),
        "entity_extras": sorted(f"{i}:{e}" for i, e in pe - te),
        "property_misses": sorted(f"{i}:{e}.{p}" for i, e, p in tp - pp),
        "property_extras": sorted(f"{i}:{e}.{p}" for i, e, p in pp - tp),
    }


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("score")
    s.add_argument("--truth", required=True)
    s.add_argument("--pred", required=True)
    s.add_argument("--manifest", required=True)
    s.add_argument("--split", required=True, choices=SPLITS)
    a = ap.parse_args(argv)
    try:
        with open(a.manifest, encoding="utf-8") as f:
            inputs = split_inputs(json.load(f), a.split)
        out = score(load(a.truth), load(a.pred), inputs)
    except (ScoreError, OSError) as e:
        print(f"error: {e}", file=sys.stderr)
        return 2
    out["split"] = a.split
    print(json.dumps(out, indent=1))
    return 0


if __name__ == "__main__":
    sys.exit(main())
