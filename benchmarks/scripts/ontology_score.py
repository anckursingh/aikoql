#!/usr/bin/env python3
"""Score predicted foreign-key edges against ground truth.

    python3 benchmarks/scripts/ontology_score.py --truth T.json --predictions P.json [--threshold 0.5] [--out R.json]

Truth:       {"dataset", "sha256", "cases": [{"case", "split": dev|heldout|hardneg, "edges": [EDGE]}]}
Predictions: {"dataset_sha256", "config"?, "cases": [{"case", "edges": [EDGE + "score"?], "error"?}],
              "annotations"?: [{"case", "edge": EDGE, "category"}]}
EDGE:        {"child", "child_cols": [..], "parent", "parent_cols": [..]}; child -> parent, direction matters.
             A predicted edge may carry "cardinality" (one_to_one | many_to_one); a prediction case may carry
             "junctions": [table].
Facts (--facts, from ontology_link_facts.py): {"dataset_sha256", "cases": [{"case", "edges": [EDGE + "cardinality"],
             "junctions": [table]}]}, the same edges as the truth. Decoys (--decoys): the hard-negative builder's
             {case: [{"kind", "table", "column", "mimics"}]}.

Scorer v2 adds "links", per split and over all: direction (found pairs the right way round vs reversed),
composite edges as their own precision/recall, and with facts cardinality accuracy over found edges and junction
tables as a set; with decoys, the share of decoy columns predicted as a child column (the hard-negative
false-positive rate). Every v1 number is unchanged.

Identifiers match after lowercasing and stripping one or more layers of "", ``, [], ''. A dotted name is one
identifier. A composite key is the set of its (child col, parent col) pairs. Duplicates count once. A metric whose
denominator is zero is null. Bad input is a named error and exit 2; nothing is skipped. The results carry only
identifiers, counts and a redacted config: never data values, error text or unknown fields.
"""
import argparse, json, math, re, sys

CATEGORIES = (
    "schema_metadata_missing", "insufficient_profile_coverage", "lexical_ambiguity", "semantic_model_error",
    "bad_evidence_aggregation", "calibration_error", "source_data_quality", "mapping_error",
    "ontology_version_mismatch", "query_planner_error", "authorization_visibility", "ground_truth_ambiguity",
)
SPLITS = ("dev", "heldout", "hardneg")
QUOTES = (('"', '"'), ("`", "`"), ("[", "]"), ("'", "'"))
SECRET_KEY = re.compile(r"pass|secret|token|key|credential", re.I)
# greedy to the last "@": a password may hold "@" or "/", and over-redacting a results file costs nothing
URL_PASSWORD = re.compile(r"(\w[\w+.-]*://[^/:@\s]*:)\S*@")
KV_PASSWORD = re.compile(r"\b((?:ssl)?(?:password|passwd|pwd)\s*=\s*)('[^']*'|\"[^\"]*\"|[^\s&;]*)", re.I)


class ScoreError(Exception):
    pass


def redact(config):
    if isinstance(config, dict):
        return {k: "***" if SECRET_KEY.search(str(k)) else redact(v) for k, v in config.items()}
    if isinstance(config, list):
        return [redact(v) for v in config]
    if isinstance(config, str):
        return KV_PASSWORD.sub(r"\1***", URL_PASSWORD.sub(r"\1***@", config))
    return config


def _norm(s, where):
    if not isinstance(s, str):
        raise ScoreError(f"{where}: an identifier must be text, got {type(s).__name__}")
    s = s.strip().lower()
    while len(s) >= 2 and (s[0], s[-1]) in QUOTES:
        s = s[1:-1].strip()
    if not s:
        raise ScoreError(f"{where}: an identifier is empty")
    return s


def _field(obj, name, kind, where):
    if not isinstance(obj, dict):
        raise ScoreError(f"{where}: expected an object, got {type(obj).__name__}")
    if name not in obj:
        raise ScoreError(f"{where}: missing {name}")
    v = obj[name]
    if not isinstance(v, kind) or isinstance(v, bool):
        raise ScoreError(f"{where}: {name} must be {getattr(kind, '__name__', 'text')}")
    return v


def _key(e, where):
    child, parent = (_norm(_field(e, f, str, where), f"{where}.{f}") for f in ("child", "parent"))
    cols = [_field(e, f, list, where) for f in ("child_cols", "parent_cols")]
    if not cols[0] or len(cols[0]) != len(cols[1]):
        raise ScoreError(f"{where}: child_cols and parent_cols must be non-empty and the same length")
    pairs = tuple(sorted(zip((_norm(c, f"{where}.child_cols") for c in cols[0]),
                             (_norm(c, f"{where}.parent_cols") for c in cols[1]))))
    return child, parent, pairs


def _reverse(k):
    return k[1], k[0], tuple(sorted((p, c) for c, p in k[2]))


def _edge(k):
    return {"child": k[0], "child_cols": [c for c, _ in k[2]], "parent": k[1], "parent_cols": [p for _, p in k[2]]}


def _ratio(a, b):
    return a / b if b else None


def _prf(tp, fp, fn):
    p, r = _ratio(tp, tp + fp), _ratio(tp, tp + fn)
    f1 = None if p is None or r is None else (2 * p * r / (p + r) if p + r else 0.0)
    return {"tp": tp, "fp": fp, "fn": fn, "precision": p, "recall": r, "f1": f1}


def _cases(doc, where, field="edges", kind=list):
    cases = _field(doc, "cases", list, where)
    out = {}
    for i, c in enumerate(cases):
        name = _field(c, "case", str, f"{where}.cases[{i}]")
        if name in out:
            raise ScoreError(f"{where}: case {name} appears twice")
        _field(c, field, kind, f"{where}.cases[{name}]")
        out[name] = c
    return out


def _matched(truth, predictions, field, kind):
    sha = _field(truth, "sha256", str, "truth")
    if _field(predictions, "dataset_sha256", str, "predictions") != sha:
        raise ScoreError("predictions: dataset_sha256 does not match the truth's sha256")
    tcases, pcases = _cases(truth, "truth", field, kind), _cases(predictions, "predictions", field, kind)
    extra, missing = sorted(set(pcases) - set(tcases)), sorted(set(tcases) - set(pcases))
    if extra:
        raise ScoreError(f"predictions: case {extra[0]} is not in the truth")
    if missing:
        raise ScoreError(f"predictions: case {missing[0]} is missing")
    return sha, tcases, pcases


def _split(tc, name):
    split = _field(tc, "split", str, f"truth.cases[{name}]")
    if split not in SPLITS:
        raise ScoreError(f"truth.cases[{name}]: split must be one of {', '.join(SPLITS)}")
    return split


def _summary(truth, predictions, sha, per_case, threshold=None):
    def total(rows):
        return _prf(*(sum(r[x] for r in rows) for x in ("tp", "fp", "fn")))

    macro = {}
    for m in ("precision", "recall", "f1"):
        vals = [r[m] for r in per_case if r[m] is not None]
        macro[m], macro[f"{m}_cases"] = (sum(vals) / len(vals) if vals else None), len(vals)
    return {
        "scorer_version": 2,
        "dataset": truth.get("dataset") if isinstance(truth.get("dataset"), str) else None,
        "dataset_sha256": sha,
        "config": redact(predictions.get("config") or {}),
        "threshold": threshold,
        "micro": total(per_case),
        "macro": macro,
        "splits": {s: total([r for r in per_case if r["split"] == s]) for s in SPLITS if any(r["split"] == s for r in per_case)},
        "cases": per_case,
    }


def _table_keys(keys, where):
    """{table: [cols]} -> {normalized table: frozenset of normalized cols, or None for no key}."""
    out = {}
    for t, cols in keys.items():
        nt = _norm(t, where)
        if nt in out:
            raise ScoreError(f"{where}: table {nt} appears twice")
        if not isinstance(cols, list):
            raise ScoreError(f"{where}[{nt}]: a key must be a list of columns")
        nc = [_norm(c, f"{where}[{nt}]") for c in cols]
        if len(set(nc)) != len(nc):
            raise ScoreError(f"{where}[{nt}]: a column appears twice")
        out[nt] = frozenset(nc) or None
    return out


def score_keys(truth, predictions):
    """Truth cases carry "keys": {table: [cols]} (every table, [] for none) and optionally "ambiguous": [table]
    (tables with several right keys, whose predictions are not scored); predictions carry "keys" too, where an
    omitted table means no key. A key is its column set: found (tp), wrong or on a keyless table (fp), and a true key not
    found (fn); a wrong key is both an fp and an fn."""
    sha, tcases, pcases = _matched(truth, predictions, "keys", dict)
    per_case = []
    for name in sorted(tcases):
        tc, pc = tcases[name], pcases[name]
        split = _split(tc, name)
        tk = _table_keys(tc["keys"], f"truth.cases[{name}].keys")
        pk = _table_keys(pc["keys"], f"predictions.cases[{name}].keys")
        ambiguous = tc.get("ambiguous", [])
        if not isinstance(ambiguous, list):
            raise ScoreError(f"truth.cases[{name}].ambiguous must be a list")
        for t in ambiguous:  # more than one right key: whatever is predicted there is not scored
            pk.pop(_norm(t, f"truth.cases[{name}].ambiguous"), None)
        unknown = sorted(set(pk) - set(tk))
        if unknown:
            raise ScoreError(f"predictions.cases[{name}].keys: table {unknown[0]} is not in the truth")
        tp = fp = fn = 0
        errors = []
        for t in sorted(tk):
            want, got = tk[t], pk.get(t)
            if got and got == want:
                tp += 1
                continue
            if got:
                fp += 1
                errors.append({"kind": "fp", "table": t, "shape": "wrong_columns" if want else "keyless",
                               "columns": sorted(got)})
            if want:
                fn += 1
                errors.append({"kind": "fn", "table": t, "shape": "wrong_columns" if got else "missed",
                               "columns": sorted(want)})
        row = _prf(tp, fp, fn)
        row.update(case=name, split=split, errors=errors, harness_failed="error" in pc)
        per_case.append(row)
    return _summary(truth, predictions, sha, per_case)


def _pair(x, where):
    if not isinstance(x, list) or len(x) != 2:
        raise ScoreError(f"{where}: a merge must be a list of two containers")
    a, b = (_norm(c, where) for c in x)
    if a == b:
        raise ScoreError(f"{where}: a container cannot merge with itself")
    return tuple(sorted((a, b)))


def score_merges(truth, predictions):
    """Truth and prediction cases carry "merges": [[container, container]]: two containers that are one concept.
    A pair is unordered and counts once; found (tp), predicted but not true (fp), true but not found (fn)."""
    sha, tcases, pcases = _matched(truth, predictions, "merges", list)
    per_case = []
    for name in sorted(tcases):
        tc, pc = tcases[name], pcases[name]
        split = _split(tc, name)
        want = {_pair(x, f"truth.cases[{name}].merges[{j}]") for j, x in enumerate(tc["merges"])}
        got_all = [_pair(x, f"predictions.cases[{name}].merges[{j}]") for j, x in enumerate(pc["merges"])]
        got = set(got_all)
        errors = [{"kind": k, "shape": shape, "pair": list(x)}
                  for k, shape, xs in (("fn", "missed", want - got), ("fp", "unmatched", got - want)) for x in sorted(xs)]
        row = _prf(len(got & want), len(got - want), len(want - got))
        row.update(case=name, split=split, duplicates=len(got_all) - len(got), errors=errors,
                   harness_failed="error" in pc)
        per_case.append(row)
    return _summary(truth, predictions, sha, per_case)


CARDINALITIES = ("one_to_one", "many_to_one")


def _tables_list(x, where):
    if not isinstance(x, list):
        raise ScoreError(f"{where} must be a list of tables")
    return {_norm(t, where) for t in x}


def _facts(facts, sha, tcases, tkeys_of):
    """{case: ({edge key: cardinality}, {junction table})}, checked against the truth."""
    if _field(facts, "dataset_sha256", str, "facts") != sha:
        raise ScoreError("facts: dataset_sha256 does not match the truth's sha256")
    fcases = _cases(facts, "facts")
    if set(fcases) != set(tcases):
        raise ScoreError("facts: the cases are not the truth's cases")
    out = {}
    for name, fc in fcases.items():
        card = {}
        for j, e in enumerate(fc["edges"]):
            where = f"facts.cases[{name}].edges[{j}]"
            c = _field(e, "cardinality", str, where)
            if c not in CARDINALITIES:
                raise ScoreError(f"{where}: cardinality must be one of {', '.join(CARDINALITIES)}")
            card[_key(e, where)] = c
        if set(card) != tkeys_of[name]:
            raise ScoreError(f"facts.cases[{name}]: the edges are not the truth's edges")
        out[name] = (card, _tables_list(fc.get("junctions", []), f"facts.cases[{name}].junctions"))
    return out


def _decoys(decoys, tcases):
    if not isinstance(decoys, dict):
        raise ScoreError("decoys must map each case to its decoys")
    out = {}
    for name, ds in decoys.items():
        if name not in tcases:
            raise ScoreError(f"decoys: case {name} is not in the truth")
        if not isinstance(ds, list):
            raise ScoreError(f"decoys[{name}] must be a list")
        out[name] = [(_field(d, "kind", str, f"decoys[{name}][{i}]"),
                      _norm(_field(d, "table", str, f"decoys[{name}][{i}]"), f"decoys[{name}][{i}].table"),
                      _norm(_field(d, "column", str, f"decoys[{name}][{i}]"), f"decoys[{name}][{i}].column"))
                     for i, d in enumerate(ds)]
    return out


def _link_row(tkeys, pkeys, pcard, pjunctions, fact, decoys):
    reversed_ = sum(1 for k in pkeys - tkeys if _reverse(k) in tkeys)
    tc, pc = {k for k in tkeys if len(k[2]) > 1}, {k for k in pkeys if len(k[2]) > 1}
    row = {"direction": {"right": len(pkeys & tkeys), "reversed": reversed_},
           "composite": {"tp": len(pc & tc), "fp": len(pc - tc), "fn": len(tc - pc)}}
    if fact is not None:
        card, junctions = fact
        found = pkeys & tkeys
        row["cardinality"] = {"right": sum(1 for k in found if pcard.get(k) == card[k]),
                              "wrong": sum(1 for k in found if pcard.get(k) not in (None, card[k])),
                              "missing": sum(1 for k in found if k not in pcard)}
        row["junctions"] = {"tp": len(pjunctions & junctions), "fp": len(pjunctions - junctions),
                            "fn": len(junctions - pjunctions)}
    if decoys is not None:
        by_kind = {}
        for kind, table, col in decoys:
            hit = any(k[0] == table and col in (c for c, _ in k[2]) for k in pkeys)
            b = by_kind.setdefault(kind, {"total": 0, "predicted": 0})
            b["total"] += 1
            b["predicted"] += hit
        row["decoys"] = by_kind
    return row


def _links(rows):
    """Sum per-case link rows into the reported block."""
    if not rows:
        return {}
    out = {}
    right = sum(r["direction"]["right"] for r in rows)
    rev = sum(r["direction"]["reversed"] for r in rows)
    out["direction"] = {"right": right, "reversed": rev, "accuracy": _ratio(right, right + rev)}
    out["composite"] = _prf(*(sum(r["composite"][x] for r in rows) for x in ("tp", "fp", "fn")))
    if any("cardinality" in r for r in rows):
        c = {x: sum(r["cardinality"][x] for r in rows if "cardinality" in r) for x in ("right", "wrong", "missing")}
        c["accuracy"] = _ratio(c["right"], c["right"] + c["wrong"] + c["missing"])
        out["cardinality"] = c
        out["junctions"] = _prf(*(sum(r["junctions"][x] for r in rows if "junctions" in r) for x in ("tp", "fp", "fn")))
    if any("decoys" in r for r in rows):
        by_kind = {}
        for r in rows:
            for kind, b in r.get("decoys", {}).items():
                t = by_kind.setdefault(kind, {"total": 0, "predicted": 0})
                t["total"] += b["total"]
                t["predicted"] += b["predicted"]
        total = sum(b["total"] for b in by_kind.values())
        hit = sum(b["predicted"] for b in by_kind.values())
        out["decoys"] = {"total": total, "predicted": hit, "fp_rate": _ratio(hit, total),
                         "by_kind": dict(sorted(by_kind.items()))}
    return out


def score(truth, predictions, threshold=None, facts=None, decoys=None):
    if threshold is not None and not (isinstance(threshold, (int, float)) and 0 <= threshold <= 1):
        raise ScoreError("threshold must be a number from 0 to 1")
    sha, tcases, pcases = _matched(truth, predictions, "edges", list)
    notes = {}
    for i, a in enumerate(predictions.get("annotations") or []):
        where = f"predictions.annotations[{i}]"
        cat = _field(a, "category", str, where)
        if cat not in CATEGORIES:
            raise ScoreError(f"{where}: unknown category {cat!r}")
        notes[(_field(a, "case", str, where), _key(_field(a, "edge", dict, where), f"{where}.edge"))] = cat

    tkeys_of = {name: {_key(e, f"truth.cases[{name}].edges[{j}]") for j, e in enumerate(tc["edges"])}
                for name, tc in tcases.items()}
    fact_of = _facts(facts, sha, tcases, tkeys_of) if facts is not None else None
    decoys_of = _decoys(decoys, tcases) if decoys is not None else None
    per_case, used, link_rows = [], set(), []
    for name in sorted(tcases):
        tc, pc = tcases[name], pcases[name]
        split = _split(tc, name)
        tkeys = tkeys_of[name]
        pkeys, seen, pcard = set(), 0, {}
        pjunctions = _tables_list(pc.get("junctions", []), f"predictions.cases[{name}].junctions")
        for j, e in enumerate(pc["edges"]):
            where = f"predictions.cases[{name}].edges[{j}]"
            k = _key(e, where)
            s = e.get("score") if isinstance(e, dict) else None
            if s is not None and (isinstance(s, bool) or not isinstance(s, (int, float)) or math.isnan(s) or not 0 <= s <= 1):
                raise ScoreError(f"{where}: score must be a number from 0 to 1")
            if threshold is not None and s is not None and s < threshold:
                continue
            seen += 1
            pkeys.add(k)
            if "cardinality" in e:
                if e["cardinality"] not in CARDINALITIES:
                    raise ScoreError(f"{where}: cardinality must be one of {', '.join(CARDINALITIES)}")
                pcard[k] = e["cardinality"]
        errors = []
        for kind, mine, other in (("fp", pkeys - tkeys, tkeys), ("fn", tkeys - pkeys, pkeys)):
            tables = {(k[0], k[1]) for k in other}
            for k in mine:
                shape = "reversed" if _reverse(k) in other else "wrong_columns" if (k[0], k[1]) in tables else "unmatched"
                cat = notes.get((name, k))
                if cat:
                    used.add((name, k))
                errors.append({"kind": kind, "shape": shape, "edge": _edge(k), "category": cat})
        errors.sort(key=lambda e: (e["kind"], e["shape"], json.dumps(e["edge"], sort_keys=True)))
        row = _prf(len(pkeys & tkeys), len(pkeys - tkeys), len(tkeys - pkeys))
        row.update(case=name, split=split, duplicates=seen - len(pkeys), errors=errors,
                   harness_failed="error" in pc)
        per_case.append(row)
        link = _link_row(tkeys, pkeys, pcard, pjunctions, fact_of[name] if fact_of else None,
                         decoys_of.get(name, []) if decoys_of is not None else None)
        link_rows.append((split, link))

    stray = sorted(set(notes) - used, key=repr)
    if stray:
        raise ScoreError(f"predictions.annotations: annotation for case {stray[0][0]} names an edge that is no error")

    out = _summary(truth, predictions, sha, per_case, threshold)
    out["links"] = {"all": _links([r for _, r in link_rows]),
                    **{s: _links([r for sp, r in link_rows if sp == s]) for s in SPLITS
                       if any(sp == s for sp, _ in link_rows)}}
    return out


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--truth", required=True)
    ap.add_argument("--predictions", required=True)
    ap.add_argument("--threshold", type=float)
    ap.add_argument("--facts")
    ap.add_argument("--decoys")
    ap.add_argument("--out")
    a = ap.parse_args(argv)
    try:
        with open(a.truth, encoding="utf-8") as f:
            truth = json.load(f)
        with open(a.predictions, encoding="utf-8") as f:
            preds = json.load(f)
        extra = {}
        for name in ("facts", "decoys"):
            if getattr(a, name):
                with open(getattr(a, name), encoding="utf-8") as f:
                    extra[name] = json.load(f)
        result = score(truth, preds, a.threshold, **extra)
    except (ScoreError, ValueError, OSError) as e:
        print(f"error: {e}", file=sys.stderr)
        return 2
    text = json.dumps(result, sort_keys=True, indent=2, ensure_ascii=False) + "\n"
    if a.out:
        with open(a.out, "w", encoding="utf-8") as f:
            f.write(text)
    else:
        sys.stdout.write(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
