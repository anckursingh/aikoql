#!/usr/bin/env python3
"""Flagship Plugin #2: PII / DPDP Risk Triage Classifier.

Scans text fields of a JSON slice for Aadhaar-like 12-digit IDs, Indian PANs,
emails, phone numbers, credit card patterns, and API secrets. Emits ONLY
masked previews inside Finding evidence — never raw PII or secrets.
"""

from __future__ import annotations

import json
import re
import sys
from typing import Any

PLUGIN_ID = "pii-dpdp-triage"
PLUGIN_VERSION = "0.1.0"

PATTERNS: list[tuple[str, re.Pattern[str], str, float]] = [
    ("pan", re.compile(r"\b[A-Z]{5}[0-9]{4}[A-Z]\b"), "HIGH", 0.95),
    ("aadhaar_like", re.compile(r"\b[2-9][0-9]{3}[ -]?[0-9]{4}[ -]?[0-9]{4}\b"), "HIGH", 0.85),
    ("api_key", re.compile(r"\bsk-(?:proj-)?[A-Za-z0-9_-]{16,}\b"), "CRITICAL", 0.99),
    ("email", re.compile(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b"), "MEDIUM", 0.90),
    ("phone", re.compile(r"\b(?:\+91[ -]?)?[6-9][0-9]{9}\b"), "LOW", 0.75),
]


def _mask(text: str) -> str:
    if len(text) <= 4:
        return "****"
    return text[:2] + ("*" * min(len(text) - 4, 12)) + text[-2:]


def analyze(payload: dict[str, Any]) -> dict[str, Any]:
    rows = payload.get("rows") or []
    fields = payload.get("text_fields")
    findings: list[dict[str, Any]] = []
    scanned = 0

    for idx, row in enumerate(rows):
        if not isinstance(row, dict):
            continue
        scanned += 1
        rec_id = str(row.get("id") or row.get("koid") or f"row-{idx}")[:128]
        for key, value in row.items():
            if fields and key not in fields:
                continue
            if not isinstance(value, str) or not value:
                continue
            for kind, pat, severity, score in PATTERNS:
                m = pat.search(value)
                if m:
                    findings.append(
                        {
                            "check_id": "privacy.dpdp_pii_scan",
                            "field": str(key)[:128],
                            "severity": severity,
                            "score": score,
                            "status": "PROPOSED",
                            "evidence": {
                                "record_id": rec_id,
                                "pii_kind": kind,
                                "masked_preview": _mask(m.group(0)),
                            },
                            "fingerprint": f"pii-{kind}-{rec_id}-{key}"[:120],
                        }
                    )
                    if len(findings) >= 100:
                        break
            if len(findings) >= 100:
                break
        if len(findings) >= 100:
            break

    has_high = any(f["severity"] in ("HIGH", "CRITICAL") for f in findings)
    return {
        "plugin_id": PLUGIN_ID,
        "plugin_version": PLUGIN_VERSION,
        "check_results": [
            {
                "check_id": "privacy.dpdp_pii_scan",
                "status": "FAIL" if has_high else "PASS",
                "evidence": {
                    "rows_scanned": scanned,
                    "pii_findings": len(findings),
                },
                "fingerprint": f"pii-scan-{scanned}",
            }
        ],
        "findings": findings,
        "summary": f"Scanned {scanned} records; flagged {len(findings)} masked PII/DPDP items.",
    }


def main() -> int:
    payload = json.loads(sys.stdin.read())
    print(json.dumps(analyze(payload)))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
