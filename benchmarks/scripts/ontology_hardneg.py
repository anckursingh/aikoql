#!/usr/bin/env python3
"""Hard negatives: a copy of a (stripped) database with decoy columns that look like keys and are not.

make_hardneg(src, case, out, seed) -> (case, decoys)
    small_int:    an INTEGER column with a plain name (quantity, status_code, ...) whose values all fall inside some
                  parent's id range, so value overlap alone looks like a key.
    id_collision: a column named exactly <parent>_id whose values all lie outside that parent's ids, so the name
                  alone looks like a key.
The returned case is split "hardneg" and keeps only the genuine edges: any decoy predicted is a false positive.
Build hard negatives from dev databases only, never held-out ones. The same seed builds the same database.
"""
import os, random, shutil, sqlite3

from ontology_fk import _info, _key, _q, _tables

SMALL_NAMES = ("quantity", "status_code", "priority", "level", "rating")
DECOYS_PER_KIND = 2


def _has_rowid(con, t):
    try:
        con.execute(f"SELECT rowid FROM {_q(t)} LIMIT 1")
        return True
    except sqlite3.OperationalError:
        return False


def _fill(con, t, col, values):
    rowids = [r for (r,) in con.execute(f"SELECT rowid FROM {_q(t)} ORDER BY rowid")]
    con.execute(f"ALTER TABLE {_q(t)} ADD COLUMN {_q(col)} INTEGER")
    con.executemany(f"UPDATE {_q(t)} SET {_q(col)} = ? WHERE rowid = ?", [(values(), r) for r in rowids])


def _free(con, t, name):
    taken = {r[1].lower() for r in _info(con, t)}
    while name.lower() in taken:
        name += "_x"
    return name


def make_hardneg(src, case, out, seed):
    if os.path.exists(out):
        raise FileExistsError(out)
    shutil.copyfile(src, out)
    rng = random.Random(f"{seed}:{case['case']}")
    con = sqlite3.connect(out)
    try:
        tables = [t for t in _tables(con) if _has_rowid(con, t) and con.execute(f"SELECT 1 FROM {_q(t)} LIMIT 1").fetchone()]
        parents = []
        for t in tables:
            key = _key(_info(con, t))
            if len(key) == 1:
                lo, hi = con.execute(f"SELECT MIN({_q(key[0])}), MAX({_q(key[0])}) FROM {_q(t)} "
                                     f"WHERE typeof({_q(key[0])}) = 'integer'").fetchone()
                if lo is not None:
                    parents.append((t, lo, hi))
        decoys = []
        for kind in ("small_int", "id_collision"):
            for child in rng.sample(tables, min(DECOYS_PER_KIND, len(tables))) if parents else []:
                others = [p for p in parents if p[0] != child] or parents
                parent, lo, hi = rng.choice(others)
                if kind == "small_int":
                    col = _free(con, child, rng.choice(SMALL_NAMES))
                    _fill(con, child, col, lambda: rng.randint(lo, hi))
                else:
                    col = f"{parent}_id"
                    if col.lower() in {r[1].lower() for r in _info(con, child)}:
                        continue
                    _fill(con, child, col, lambda: hi + 900_000 + rng.randint(0, 99_999))
                decoys.append({"kind": kind, "table": child, "column": col, "mimics": parent})
        con.commit()
    except BaseException:
        con.close()
        os.remove(out)
        raise
    con.close()
    return {"case": f"{case['case']}__hardneg", "split": "hardneg", "edges": case["edges"]}, decoys
