#!/usr/bin/env python3
"""Ground truth from the foreign keys a SQLite database declares, and a copy of it with every key removed.

extract_truth(db) -> (edges, dropped)
    edges:   [{"child", "child_cols", "parent", "parent_cols"}], the stored names, one per declared key (duplicates once).
    dropped: declared keys that point nowhere, each with a reason, so a noisy dataset is counted, never silently lost.
strip(src, dst)
    Rebuilds every table in a new file with the same columns, types, NOT NULL, defaults, primary and unique keys,
    indexes and rows, and no REFERENCES. Views and triggers are not copied. The source is opened read-only.
"""
import os, re, sqlite3, urllib.parse


def _q(name):
    return '"' + name.replace('"', '""') + '"'


def _ro(path):
    return "file:" + urllib.parse.quote(os.path.abspath(path)) + "?mode=ro"


def _tables(con, schema="main"):
    return [t for (t,) in con.execute(
        f"SELECT name FROM {schema}.sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name")]


def _info(con, table, schema="main"):
    return con.execute(f"PRAGMA {schema}.table_info({_q(table)})").fetchall()


def _key(info):
    return [r[1] for r in sorted((r for r in info if r[5]), key=lambda r: r[5])]


def extract_truth(db):
    con = sqlite3.connect(_ro(db), uri=True)
    try:
        tables = _tables(con)
        by_lower = {t.lower(): t for t in tables}
        info = {t: _info(con, t) for t in tables}
        edges, dropped = {}, []
        for child in tables:
            # SQLite refuses a key whose child column is missing, so only the parent side can dangle
            child_cols = {r[1].lower(): r[1] for r in info[child]}
            groups = {}
            for row in con.execute(f"PRAGMA foreign_key_list({_q(child)})"):
                groups.setdefault(row[0], []).append(row)
            for rows in groups.values():
                rows.sort(key=lambda r: r[1])  # SQLite returns seq order today but does not document it
                parent_raw, frm, to = rows[0][2], [r[3] for r in rows], [r[4] for r in rows]
                raw = {"child": child, "child_cols": frm, "parent": parent_raw, "parent_cols": [c for c in to if c is not None]}
                parent = by_lower.get(parent_raw.lower())
                if parent is None:
                    dropped.append({**raw, "reason": "missing_parent_table"})
                    continue
                parent_cols = {r[1].lower(): r[1] for r in info[parent]}
                if any(c is None for c in to):
                    to = _key(info[parent])
                    if not to:
                        dropped.append({**raw, "reason": "parent_has_no_key"})
                        continue
                    if len(to) != len(frm):
                        dropped.append({**raw, "reason": "key_length_mismatch"})
                        continue
                elif any(c.lower() not in parent_cols for c in to):
                    dropped.append({**raw, "reason": "missing_parent_column"})
                    continue
                e = (child, tuple(child_cols[c.lower()] for c in frm), parent, tuple(parent_cols[c.lower()] for c in to))
                edges[e] = None
        out = [{"child": c, "child_cols": list(cc), "parent": p, "parent_cols": list(pc)} for c, cc, p, pc in sorted(edges)]
        return out, dropped
    finally:
        con.close()


def _uniques(con, table, schema="main"):
    """Column lists of the table's unique constraints and unique indexes, partial ones excluded (not a key)."""
    out = []
    for _, name, unique, origin, partial in con.execute(f"PRAGMA {schema}.index_list({_q(table)})"):
        if unique and origin != "pk" and not partial:
            cols = [r[2] for r in sorted(con.execute(f"PRAGMA {schema}.index_info({_q(name)})"))]
            if cols not in out:
                out.append(cols)
    return out


def extract_keys(db):
    """Each table's identity key: its primary key, else its only unique constraint or index, else [] (no key).
    A table with two or more unique candidates has more than one right answer: it is listed as ambiguous and left
    out of the keys rather than guessed."""
    con = sqlite3.connect(_ro(db), uri=True)
    try:
        keys, ambiguous = {}, []
        for t in _tables(con):
            pk, uniq = _key(_info(con, t)), _uniques(con, t)
            if pk or len(uniq) <= 1:
                keys[t] = pk or (uniq[0] if uniq else [])
            else:
                ambiguous.append(t)
        return keys, ambiguous
    finally:
        con.close()


def strip(src, dst, keys=False):
    """A copy with every foreign key removed; with keys, every primary key, unique constraint and unique index too
    (a rowid alias becomes a plain column with the same values)."""
    if os.path.exists(dst):
        raise FileExistsError(dst)
    con = sqlite3.connect(dst)
    try:
        con.execute("ATTACH DATABASE ? AS src", (_ro(src),))
        for t in _tables(con, "src"):
            info = _info(con, t, "src")
            key = _key(info)
            key = [] if keys else key
            inline = len(key) == 1 and next(r[2] for r in info if r[1] == key[0]).upper() == "INTEGER"
            cols = []
            for _, name, typ, notnull, dflt, pk in info:
                d = _q(name) + (f" {typ}" if typ else "")
                d += " PRIMARY KEY" if inline and pk else ""
                d += " NOT NULL" if notnull else ""
                d += f" DEFAULT {dflt}" if dflt is not None else ""
                cols.append(d)
            if key and not inline:
                cols.append("PRIMARY KEY (" + ", ".join(map(_q, key)) + ")")
            for idx in [] if keys else con.execute(f"PRAGMA src.index_list({_q(t)})").fetchall():
                if idx[2] and idx[3] == "u":
                    ucols = [r[2] for r in sorted(con.execute(f"PRAGMA src.index_info({_q(idx[1])})"))]
                    cols.append("UNIQUE (" + ", ".join(map(_q, ucols)) + ")")
            con.execute(f"CREATE TABLE {_q(t)} ({', '.join(cols)})")
            names = ", ".join(_q(r[1]) for r in info)
            con.execute(f"INSERT INTO main.{_q(t)} ({names}) SELECT {names} FROM src.{_q(t)}")
        for (sql,) in con.execute("SELECT sql FROM src.sqlite_master WHERE type='index' AND sql IS NOT NULL").fetchall():
            if not (keys and re.match(r"\s*CREATE\s+UNIQUE\b", sql, re.I)):
                con.execute(sql)
        con.commit()
        con.execute("DETACH DATABASE src")
    except BaseException:
        con.close()
        os.remove(dst)
        raise
    con.close()
