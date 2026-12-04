#!/usr/bin/env python3
"""Dataset C: the foreign-key truth of the device-intelligence case (scripts/case-device-intelligence).

The truth covers the real ClickHouse and Postgres scripts, not the simplified fixtures in the Rust tests, and every
edge cites text already pinned in the repo (CITATIONS); a test fails if that text changes. Two edges are derived by
analogy rather than pinned verbatim (DERIVED): the owner confirms them. The case is held out, so no threshold is ever
tuned on it, and its hash is the hash of both scripts, so editing a script refuses old predictions.
"""
import hashlib, pathlib, re

SCRIPTS = pathlib.Path(__file__).resolve().parents[2] / "scripts" / "case-device-intelligence"
SUGGEST = "crates/ingestion/src/ontology_suggest.rs"
PRACTICE = "docs/ONTOLOGY-IN-PRACTICE.md"

# (child table, child col, parent source, parent table, parent col); "olap" and "crm" are placeholders
EDGES = [
    ("visits", "visitor_id", "olap", "devices", "visitor_id"),
    ("risk_decisions", "visitor_id", "olap", "devices", "visitor_id"),
    ("risk_decisions", "account_id", "crm", "accounts", "id"),
    ("visits", "account_id", "crm", "accounts", "id"),
    ("device_activity", "visitor_id", "olap", "devices", "visitor_id"),
]
CITATIONS = {
    "visits.visitor_id": [(SUGGEST, 'by("olap.visits.visitor_id").to, "olap.devices.visitor_id"')],
    "risk_decisions.visitor_id": [(PRACTICE, "RiskDecision.visitor_id → Device.visitor_id")],
    "risk_decisions.account_id": [(PRACTICE, "(and `account_id → Account.id`)")],
    "visits.account_id": [(SUGGEST, '("crm.accounts.id", "for_account")'),
                          (PRACTICE, "`TRAVERSE for_account` from device v7 reaches its five accounts")],
    "device_activity.visitor_id": [(SUGGEST, "// a per-device aggregate is keyed by the device's key")],
}
DERIVED = ("visits.account_id", "device_activity.visitor_id")


def truth(olap="device-intel", crm="crm", scripts=SCRIPTS):
    h = hashlib.sha256()
    for name in ("clickhouse.sql", "postgres.sql"):
        h.update(name.encode() + b"\0" + (pathlib.Path(scripts) / name).read_bytes() + b"\0")
    src = {"olap": olap, "crm": crm}
    edges = [{"child": f"{olap}.{c}", "child_cols": [cc], "parent": f"{src[ps]}.{p}", "parent_cols": [pc]}
             for c, cc, ps, p, pc in EDGES]
    return {"dataset": "device_intel", "sha256": h.hexdigest(),
            "cases": [{"case": "device_intel", "split": "heldout", "edges": edges}]}


def _split(body):
    """Split on commas outside parentheses and brackets."""
    parts, depth, cur = [], 0, ""
    for ch in body:
        if ch in "([":
            depth += 1
        elif ch in ")]":
            depth -= 1
        if ch == "," and depth == 0:
            parts.append(cur)
            cur = ""
        else:
            cur += ch
    return parts + [cur]


def _body(text, start):
    depth = 0
    for i in range(start, len(text)):
        depth += {"(": 1, ")": -1}.get(text[i], 0)
        if depth == 0:
            return text[start + 1:i]
    raise ValueError("unbalanced parentheses")


def script_columns(scripts=SCRIPTS):
    """Column names per table and view, read from the CREATE statements of both scripts."""
    out = {}
    for name in ("clickhouse.sql", "postgres.sql"):
        text = (pathlib.Path(scripts) / name).read_text(encoding="utf-8")
        for m in re.finditer(r"CREATE TABLE (?:\w+\.)?(\w+)\s*\(", text):
            cols = [p.split()[0] for p in _split(_body(text, m.end() - 1)) if p.strip()]
            out[m.group(1)] = [c for c in cols if c.upper() not in ("PRIMARY", "UNIQUE", "CHECK", "CONSTRAINT", "FOREIGN")]
        for m in re.finditer(r"CREATE VIEW (?:\w+\.)?(\w+) AS\s+SELECT\s+(.*?)\s+FROM\s", text, re.S):
            out[m.group(1)] = [re.split(r"\s+AS\s+", p.strip(), flags=re.I)[-1].strip() for p in _split(m.group(2))]
    return out
