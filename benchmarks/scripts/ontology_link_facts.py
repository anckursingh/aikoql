#!/usr/bin/env python3
"""Truth facts about foreign-key edges that the edge list alone does not hold, read from the prepared databases.

    python3 benchmarks/scripts/ontology_link_facts.py --truth T.json --dbs DIR --out FACTS.json

link_facts(truth, dbs) -> {"dataset_sha256", "cases": [{"case", "edges": [EDGE + "cardinality"], "junctions"}]}
    cardinality: one_to_one when the child's columns never repeat over its rows (a row with a null in them is no
                 reference), otherwise many_to_one. The stripped copies keep every row, so this is the full table.
    junctions:   tables whose primary key is exactly the union of two or more of their own reference groups.
The facts hold table and column names only, never a value. The scorer refuses facts built from other truth.
"""
import argparse, json, os, sqlite3, sys, urllib.parse

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from ontology_fk import _info, _key, _q  # noqa: E402


class FactsError(Exception):
    pass


def _ro(path):
    return "file:" + urllib.parse.quote(os.path.abspath(path)) + "?mode=ro"


def _real(con, table, cols):
    """The stored spelling of a table and its columns (the truth may differ in case)."""
    tables = {t.lower(): t for (t,) in con.execute("SELECT name FROM sqlite_master WHERE type='table'")}
    t = tables.get(table.lower())
    if t is None:
        raise FactsError(f"no table {table}")
    stored = {r[1].lower(): r[1] for r in _info(con, t)}
    missing = [c for c in cols if c.lower() not in stored]
    if missing:
        raise FactsError(f"no column {missing[0]} in {table}")
    return t, [stored[c.lower()] for c in cols]


def _cardinality(con, table, cols):
    t, cs = _real(con, table, cols)
    listed = ", ".join(_q(c) for c in cs)
    present = " AND ".join(f"{_q(c)} IS NOT NULL" for c in cs)
    repeat = con.execute(
        f"SELECT 1 FROM {_q(t)} WHERE {present} GROUP BY {listed} HAVING COUNT(*) > 1 LIMIT 1").fetchone()
    return "many_to_one" if repeat else "one_to_one"


def _junctions(con, edges):
    out = []
    for table in sorted({e["child"] for e in edges}):
        t, _ = _real(con, table, [])
        key = {c.lower() for c in _key(_info(con, t))}
        groups = {frozenset(c.lower() for c in e["child_cols"]) for e in edges if e["child"].lower() == table.lower()}
        inside = [g for g in groups if g <= key]
        if key and len(inside) >= 2 and frozenset().union(*inside) == key:
            out.append(table)
    return out


def link_facts(truth, dbs):
    cases = []
    for c in truth["cases"]:
        db = os.path.join(dbs, f"{c['case']}.sqlite")
        if not os.path.isfile(db):
            raise FactsError(f"no database for case {c['case']}")
        con = sqlite3.connect(_ro(db), uri=True)
        try:
            edges = [dict(e, cardinality=_cardinality(con, e["child"], e["child_cols"])) for e in c["edges"]]
            cases.append({"case": c["case"], "edges": edges, "junctions": _junctions(con, c["edges"])})
        except FactsError as e:
            raise FactsError(f"case {c['case']}: {e}") from None
        finally:
            con.close()
    return {"dataset_sha256": truth["sha256"], "cases": cases}


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--truth", required=True)
    ap.add_argument("--dbs", required=True)
    ap.add_argument("--out", required=True)
    a = ap.parse_args(argv)
    try:
        with open(a.truth, encoding="utf-8") as f:
            facts = link_facts(json.load(f), a.dbs)
    except (FactsError, ValueError, OSError, sqlite3.Error) as e:
        print(f"error: {e}", file=sys.stderr)
        return 2
    with open(a.out, "w", encoding="utf-8") as f:
        f.write(json.dumps(facts, sort_keys=True, indent=1) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
