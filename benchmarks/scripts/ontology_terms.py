#!/usr/bin/env python3
"""Term-resolution truth from BIRD's column descriptions, and scoring.

  ontology_terms.py score --desc BIRD_DBS_DIR --dbs db1,db2 --pred PRED.tsv

Each BIRD database ships database_description/<table>.csv mapping an original column name to a readable one
(CC BY-SA; read in place, never copied into the repository). PRED.tsv holds `db<TAB>table<TAB>column<TAB>term<TAB>
expanded` lines, as the terms_predict example writes them. Score only development databases: the dictionary must
never be tuned on held-out ones.
"""
import argparse, csv, json, pathlib, re, sys


def words(s):
    return " ".join(re.findall(r"[^\W_]+", s.lower()))


def load_truth(root, dbs):
    """{(db, table, column): readable name as words} for the named databases; rows without a readable name are
    skipped."""
    out = {}
    for db in sorted(dbs):
        for f in sorted((pathlib.Path(root) / db / "database_description").glob("*.csv")):
            with open(f, newline="", encoding="utf-8-sig", errors="replace") as h:
                for row in csv.DictReader(h):
                    col, name = (row.get("original_column_name") or "").strip(), words(row.get("column_name") or "")
                    if col and name:
                        out[(db, f.stem, col)] = name
    return out


def score_terms(truth, pred):
    """pred: {key: (term, expanded)}. Exact matches over the truth, and how many expansions matched it."""
    exact = expanded = right = 0
    for k, want in truth.items():
        term, exp = pred.get(k, ("", False))
        exact += term == want
        if exp:
            expanded += 1
            right += term == want
    return {"total": len(truth), "exact": exact, "expanded": expanded, "expanded_right": right}


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("score")
    s.add_argument("--desc", required=True)
    s.add_argument("--dbs", required=True)
    s.add_argument("--pred", required=True)
    a = ap.parse_args(argv)
    truth = load_truth(a.desc, set(a.dbs.split(",")))
    pred = {}
    for line in pathlib.Path(a.pred).read_text().splitlines():
        db, table, col, term, exp = line.split("\t")
        pred[(db, table, col)] = (term, exp == "true")
    print(json.dumps(score_terms(truth, pred), indent=1))
    return 0


if __name__ == "__main__":
    sys.exit(main())
