#!/usr/bin/env python3
"""Flagship Plugin #1: Fraud & Anomaly Detection (Isolation Forest + MAD + Benford).

Reads a JSON slice on stdin:
  {"rows": [{"id": "...", "total": 12.34, ...}], "numeric_field": "total"}

Emits validated Insight CheckResult + PROPOSED Finding records on stdout.
Uses `scikit-learn` IsolationForest when installed; falls back cleanly to a
deterministic pure-Python Isolation Forest + Modified Z-Score (MAD) ensemble.
"""

from __future__ import annotations

import json
import math
import random
import statistics
import sys
from typing import Any

PLUGIN_ID = "anomaly-isolation-forest"
PLUGIN_VERSION = "0.1.0"
BENFORD_EXPECTED = {d: math.log10(1.0 + 1.0 / d) for d in range(1, 10)}


def _c_factor(n: int) -> float:
    if n <= 1:
        return 0.0
    if n == 2:
        return 1.0
    h = math.log(n - 1) + 0.5772156649
    return 2.0 * h - (2.0 * (n - 1) / n)


def _build_iso_tree(vals: list[float], rng: random.Random, depth: int, max_depth: int) -> Any:
    if depth >= max_depth or len(vals) <= 1:
        return ("leaf", len(vals))
    lo, hi = min(vals), max(vals)
    if lo == hi:
        return ("leaf", len(vals))
    split = rng.uniform(lo, hi)
    left = [v for v in vals if v < split]
    right = [v for v in vals if v >= split]
    if not left or not right:
        return ("leaf", len(vals))
    return ("node", split, _build_iso_tree(left, rng, depth + 1, max_depth), _build_iso_tree(right, rng, depth + 1, max_depth))


def _path_len(node: Any, x: float, depth: int) -> float:
    if node[0] == "leaf":
        return depth + _c_factor(node[1])
    _, split, left, right = node
    return _path_len(left if x < split else right, x, depth + 1)


def isolation_forest_scores(values: list[float], n_trees: int = 64, seed: int = 42) -> list[float]:
    if len(values) < 4:
        return [0.0] * len(values)
    try:
        from sklearn.ensemble import IsolationForest  # type: ignore

        clf = IsolationForest(n_estimators=n_trees, random_state=seed, contamination="auto")
        clf.fit([[v] for v in values])
        raw = clf.decision_function([[v] for v in values])
        # Map higher decision_function (normal) -> closer to 0, negative (anomaly) -> closer to 1.
        return [max(0.0, min(1.0, 0.5 - float(s))) for s in raw]
    except ImportError:
        rng = random.Random(seed)
        sample_size = min(len(values), 128)
        max_depth = max(1, math.ceil(math.log2(sample_size)))
        trees = [
            _build_iso_tree(rng.sample(values, sample_size), rng, 0, max_depth)
            for _ in range(n_trees)
        ]
        cn = _c_factor(sample_size) or 1.0
        scores = []
        for x in values:
            avg_h = sum(_path_len(t, x, 0) for t in trees) / n_trees
            s = 2.0 ** (-avg_h / cn)
            scores.append(max(0.0, min(1.0, s)))
        return scores


def modified_z_scores(values: list[float]) -> list[float]:
    if len(values) < 4:
        return [0.0] * len(values)
    med = statistics.median(values)
    abs_devs = [abs(v - med) for v in values]
    mad = statistics.median(abs_devs)
    if mad == 0.0:
        return [0.0] * len(values)
    return [0.6745 * abs(v - med) / mad for v in values]


def benford_deviation(values: list[float]) -> float:
    counts = {d: 0 for d in range(1, 10)}
    total = 0
    for v in values:
        av = abs(v)
        if av <= 0:
            continue
        first = int(f"{av:.12e}"[0])
        if 1 <= first <= 9:
            counts[first] += 1
            total += 1
    if total < 20:
        return 0.0
    mad = sum(abs((counts[d] / total) - BENFORD_EXPECTED[d]) for d in range(1, 10)) / 9.0
    return round(mad, 4)


def analyze(payload: dict[str, Any]) -> dict[str, Any]:
    rows = payload.get("rows") or []
    field = str(payload.get("numeric_field") or "total")
    threshold = float(payload.get("score_threshold", 0.65))

    parsed: list[tuple[str, float]] = []
    for idx, row in enumerate(rows):
        if not isinstance(row, dict):
            continue
        raw_val = row.get(field)
        if raw_val is None or isinstance(raw_val, bool):
            continue
        try:
            val = float(raw_val)
        except (TypeError, ValueError):
            continue
        if not math.isfinite(val):
            continue
        rec_id = str(row.get("id") or row.get("koid") or f"row-{idx}")[:128]
        parsed.append((rec_id, val))

    values = [v for _, v in parsed]
    if_scores = isolation_forest_scores(values)
    mz_scores = modified_z_scores(values)
    benford_mad = benford_deviation(values)

    findings = []
    for (rec_id, val), iso_s, mz_s in zip(parsed, if_scores, mz_scores):
        # Flag outliers where Isolation Forest score >= threshold OR strong MAD Z-score (>= 3.5).
        if iso_s >= threshold or mz_s >= 3.5:
            sev = "CRITICAL" if mz_s >= 10.0 or iso_s >= 0.85 else "HIGH" if mz_s >= 5.0 or iso_s >= 0.72 else "MEDIUM"
            findings.append(
                {
                    "check_id": "anomaly.isolation_forest",
                    "field": field,
                    "severity": sev,
                    "score": round(max(0.0, min(1.0, iso_s)), 4),
                    "status": "PROPOSED",
                    "evidence": {
                        "record_id": rec_id,
                        "value": round(val, 4),
                        "isolation_score": round(iso_s, 4),
                        "mad_z_score": round(mz_s, 4),
                        "detector": "isolation_forest+mad",
                    },
                    "fingerprint": f"anom-{rec_id}"[:120],
                }
            )

    findings.sort(key=lambda f: f["score"], reverse=True)
    findings = findings[:100]

    check_status = "FAIL" if any(f["severity"] in ("HIGH", "CRITICAL") for f in findings) else "PASS"
    return {
        "plugin_id": PLUGIN_ID,
        "plugin_version": PLUGIN_VERSION,
        "check_results": [
            {
                "check_id": "anomaly.isolation_forest",
                "status": check_status,
                "evidence": {
                    "field": field,
                    "rows_scored": len(values),
                    "anomalies_found": len(findings),
                    "benford_mad": benford_mad,
                    "threshold": threshold,
                },
                "fingerprint": f"if-{field}-{len(values)}",
            }
        ],
        "findings": findings,
        "summary": f"Scored {len(values)} records on '{field}'; found {len(findings)} anomalies (Benford MAD={benford_mad}).",
    }


def main() -> int:
    payload = json.loads(sys.stdin.read())
    print(json.dumps(analyze(payload)))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
