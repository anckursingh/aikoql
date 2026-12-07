#!/usr/bin/env python3
"""Semantic-type truth for source columns: a seeded sample of columns to label, label files, and scoring.

  ontology_semtypes.py sample --data NAME=DBS_DIR=TRUTH.json [...] --per-split N --seed S --out SAMPLE.json
  ontology_semtypes.py score --truth LABELS.jsonl --pred LABELS.jsonl [--split SAMPLE.json:dev|heldout]

The sample draws columns from each dataset's dev and held-out databases (the split named in its truth file;
hard-negative copies are never drawn), each with its declared type, counts and up to 8 distinct values in
first-seen order, cut to 64 characters. Labels are JSON lines {dataset, db, table, column, label}, label one of
VOCABULARY:

  email        an email address
  phone        a telephone number
  url          a web address or URI
  country      a country, as a name or a code
  region       a state, province or other subdivision, as a name or a code
  currency     a currency code, or an amount written with its currency
  unit         a quantity written with its unit, or a unit name or symbol
  date         a calendar date without a time of day
  timestamp    a date with a time of day
  identifier   a code or key that names one thing (numeric ids, SKUs, ISBNs, codes), not a quantity
  uuid         a UUID
  enumeration  a closed set of category or status values, named not counted
  boolean      two values meaning yes and no
  postal_code  a postal or ZIP code
  address      a street address or part of one (street, city line)
  none         anything else: free text, names of people or things, plain numbers and amounts

Each column gets the one label that fits its values and its name best; a column whose values contradict its
name is labelled by its values. Where two readings fit: a year alone is none; a city name alone is none, not
address; a short code that names one thing (a room, an office) is identifier, and a type or status code is
enumeration when it is words or letters and identifier when it is a number; a unit named only in the
column name is none; a nationality is country; a column with no values is labelled by its name. The data stays where it is (CC BY-SA): sample and labels are written outside
the repository.
"""
import argparse, collections, json, pathlib, random, sqlite3, sys

VOCABULARY = ("email", "phone", "url", "country", "region", "currency", "unit", "date", "timestamp", "identifier",
              "uuid", "enumeration", "boolean", "postal_code", "address", "none")
SPLITS = ("dev", "heldout")
MAX_VALUES = 8
MAX_CHARS = 64


class LabelError(ValueError):
    pass


def _q(name):
    return '"' + name.replace('"', '""') + '"'


def _text(v):
    if isinstance(v, bytes):
        return f"<blob {len(v)} bytes>"
    return str(v)[:MAX_CHARS]


def _columns(db_path):
    """Every column of every table: (table, column, declared type, rows, non_null, distinct, values)."""
    con = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    con.text_factory = lambda b: b.decode("utf-8", "replace")
    try:
        tables = [r[0] for r in con.execute(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name")]
        for t in tables:
            rows = con.execute(f"SELECT count(*) FROM {_q(t)}").fetchone()[0]
            for _, col, declared, *_ in con.execute(f"PRAGMA table_info({_q(t)})").fetchall():
                c = _q(col)
                non_null, distinct = con.execute(f"SELECT count({c}), count(DISTINCT {c}) FROM {_q(t)}").fetchone()
                try:
                    vals = con.execute(f"SELECT {c} FROM {_q(t)} WHERE {c} IS NOT NULL GROUP BY {c} "
                                       f"ORDER BY min(rowid) LIMIT {MAX_VALUES}").fetchall()
                except sqlite3.OperationalError:  # a WITHOUT ROWID table
                    vals = con.execute(f"SELECT {c} FROM {_q(t)} WHERE {c} IS NOT NULL GROUP BY {c} "
                                       f"LIMIT {MAX_VALUES}").fetchall()
                yield t, col, declared, rows, non_null, distinct, [_text(v[0]) for v in vals]
    finally:
        con.close()


def sample_columns(datasets, per_split, seed):
    """datasets: [(name, dbs_dir, truth)]. Returns {split: [column, ...]}, per_split columns per dataset and split."""
    out = {s: [] for s in SPLITS}
    for name, dbs, truth in datasets:
        dbs = pathlib.Path(dbs)
        for split in SPLITS:
            pool = []
            for case in sorted(c["case"] for c in truth["cases"] if c.get("split") == split):
                for t, col, declared, rows, non_null, distinct, values in _columns(dbs / f"{case}.sqlite"):
                    pool.append({"dataset": name, "db": case, "table": t, "column": col, "declared": declared,
                                 "rows": rows, "non_null": non_null, "distinct": distinct, "values": values})
            random.Random(f"{seed}:{name}:{split}").shuffle(pool)
            out[split].extend(pool[:per_split])
    return out


def load_labels(path):
    """{(dataset, db, table, column): label} from a JSON-lines file (two datasets may share a database name);
    refuses unknown labels and duplicates."""
    out = {}
    for n, line in enumerate(pathlib.Path(path).read_text().splitlines(), 1):
        if not line.strip():
            continue
        try:
            r = json.loads(line)
            key, label = (r["dataset"], r["db"], r["table"], r["column"]), r["label"]
        except (ValueError, KeyError, TypeError) as e:
            raise LabelError(f"{path} line {n}: {e}") from None
        if label not in VOCABULARY:
            raise LabelError(f"{path} line {n}: label {label!r} is not in the vocabulary")
        if key in out:
            raise LabelError(f"{path} line {n}: {key} labelled twice")
        out[key] = label
    return out


def score_labels(truth, got):
    """Exact-label accuracy over the truth's columns; a column with no prediction counts as wrong."""
    confusion = collections.defaultdict(collections.Counter)
    per = collections.defaultdict(lambda: {"tp": 0, "fp": 0, "fn": 0})
    correct = 0
    for key, want in truth.items():
        have = got.get(key, "(missing)")
        confusion[want][have] += 1
        if have == want:
            correct += 1
            per[want]["tp"] += 1
        else:
            per[want]["fn"] += 1
            if have in VOCABULARY:
                per[have]["fp"] += 1
    return {"total": len(truth), "correct": correct, "accuracy": correct / len(truth) if truth else None,
            "confusion": {k: dict(v) for k, v in sorted(confusion.items())}, "per_label": dict(sorted(per.items()))}


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("sample")
    s.add_argument("--data", action="append", required=True, help="NAME=DBS_DIR=TRUTH.json")
    s.add_argument("--per-split", type=int, default=100)
    s.add_argument("--seed", type=int, default=20261206)
    s.add_argument("--out", required=True)
    c = sub.add_parser("score")
    c.add_argument("--truth", required=True)
    c.add_argument("--pred", required=True)
    c.add_argument("--split", help="SAMPLE.json:dev|heldout - score only that split's columns")
    a = ap.parse_args(argv)
    if a.cmd == "sample":
        sets = []
        for d in a.data:
            name, dbs, truth = d.split("=", 2)
            sets.append((name, dbs, json.loads(pathlib.Path(truth).read_text())))
        pathlib.Path(a.out).write_text(json.dumps(sample_columns(sets, a.per_split, a.seed), indent=1) + "\n")
        return 0
    truth, got = load_labels(a.truth), load_labels(a.pred)
    if a.split:
        path, split = a.split.rsplit(":", 1)
        keep = {(r["dataset"], r["db"], r["table"], r["column"]) for r in json.loads(pathlib.Path(path).read_text())[split]}
        truth = {k: v for k, v in truth.items() if k in keep}
    print(json.dumps(score_labels(truth, got), indent=1))
    return 0


if __name__ == "__main__":
    sys.exit(main())
