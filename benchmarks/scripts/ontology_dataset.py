#!/usr/bin/env python3
"""Turn a folder of SQLite databases into a benchmark: stripped copies, their ground truth, a fixed held-out split.

prepare(name, archive_sha, src, out, keys=False) -> (truth, dropped)
    src holds <id>/<id>.sqlite (the Spider and BIRD layout). Each database is stripped of its foreign keys into
    out/<id>.sqlite; the keys it declared become that case's truth edges, and keys pointing nowhere are reported.
    With keys, primary and unique keys are stripped too and each table's key becomes the truth ("<name>_keys",
    its own hash); a table with several unique candidates is reported as ambiguous.
split_of(db_id)
    About one database in five is held out, chosen by sha256 of the id: the same on every machine and hash seed.
sweep(truth, predictions, thresholds)
    The only tuning entry point. It refuses any held-out case, so a threshold is never chosen on held-out data.
"""
import hashlib, pathlib, re

from ontology_fk import extract_keys, extract_truth, strip
from ontology_score import ScoreError, score

# Bump either when its output changes: the dataset hash moves, so old predictions are refused by the scorer.
STRIPPER_VERSION = 1
KEY_STRIPPER_VERSION = 1
SPLIT_VERSION = 2
PLAIN_ID = re.compile(r"^[A-Za-z0-9_]+$")


def family_of(db_id):
    """A database's schema family: its name without a trailing _<n> (flight_1, flight_2 -> flight)."""
    return re.sub(r"_\d+$", "", db_id)


def split_of(db_id):
    # by family (v2): near-duplicate schemas (flight_1, flight_2) are one draw, so none leaks across
    h = hashlib.sha256(f"split-v{SPLIT_VERSION}:{family_of(db_id)}".encode()).hexdigest()
    return "heldout" if int(h[:8], 16) % 5 == 0 else "dev"


def dataset_sha(archive_sha):
    return hashlib.sha256(f"{archive_sha}\nstripper={STRIPPER_VERSION}\nsplit={SPLIT_VERSION}".encode()).hexdigest()


def keys_sha(archive_sha):
    return hashlib.sha256(f"{archive_sha}\nkeys={KEY_STRIPPER_VERSION}\nsplit={SPLIT_VERSION}".encode()).hexdigest()


def prepare(name, archive_sha, src, out, keys=False):
    src, out = pathlib.Path(src), pathlib.Path(out)
    dbs = sorted(p for p in src.glob("*/*.sqlite") if p.stem == p.parent.name)
    for p in dbs:
        if not PLAIN_ID.match(p.stem):
            raise ValueError(f"database id {p.stem!r} is not a plain name")
    out.mkdir(parents=True)
    cases, dropped = [], []
    for p in dbs:
        strip(p, out / f"{p.stem}.sqlite", keys=keys)
        if keys:
            found, ambiguous = extract_keys(p)
            cases.append({"case": p.stem, "split": split_of(p.stem), "keys": found, "ambiguous": ambiguous})
            dropped += [{"case": p.stem, "table": t, "reason": "ambiguous_key"} for t in ambiguous]
        else:
            edges, bad = extract_truth(p)
            cases.append({"case": p.stem, "split": split_of(p.stem), "edges": edges})
            dropped += [{"case": p.stem, **b} for b in bad]
    if keys:
        return {"dataset": f"{name}_keys", "sha256": keys_sha(archive_sha), "cases": cases}, dropped
    return {"dataset": name, "sha256": dataset_sha(archive_sha), "cases": cases}, dropped


def sweep(truth, predictions, thresholds):
    held = [c.get("case") for c in truth.get("cases", []) if c.get("split") == "heldout"]
    if held:
        raise ScoreError(f"tuning refuses heldout cases ({len(held)}, first {held[0]}): score them once, never tune on them")
    return [{"threshold": t, "micro": score(truth, predictions, threshold=t)["micro"]} for t in thresholds]
