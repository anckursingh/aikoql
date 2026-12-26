"""AikoQL Plugin Plane SDK — zero-dependency contract & signing helpers.

Matches `india-gov-data-fabric/internal/insights/insights.go` and
`internal/api/evidence_ingest.go` byte-for-byte so any out-of-process plugin
can emit verified InsightRun / CheckResult / Finding evidence without ever
gaining write access to Golden data or seeing host secrets.
"""

from __future__ import annotations

import hashlib
import hmac
import json
import math
import re
import time
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

MAX_PAYLOAD_BYTES = 1 << 20  # 1 MiB (matches Fabric http.MaxBytesReader)
MAX_CHECK_RESULTS = 100
MAX_FINDINGS = 500
MAX_STRING_LEN = 2048

PLUGIN_SIGNATURE_HEADER = "X-Fabric-Plugin-Signature"

VALID_CHECK_STATUSES = frozenset(
    {"PASS", "FAIL", "ERROR", "INCONCLUSIVE", "NOT_APPLICABLE"}
)
VALID_SEVERITIES = frozenset({"LOW", "MEDIUM", "HIGH", "CRITICAL"})
FORBIDDEN_ID_RE = re.compile(r"(\.\.|[/\\\x00-\x1f])")
SAFE_PLUGIN_ID_RE = re.compile(r"^[a-z0-9][a-z0-9._-]{1,63}$")
SAFE_VERSION_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+([+-][a-zA-Z0-9._-]+)?$")

ALLOWED_OUTPUT_KEYS = frozenset({"plugin_id", "plugin_version", "check_results", "findings", "summary"})
ALLOWED_CHECK_KEYS = frozenset({"check_id", "status", "evidence", "fingerprint"})
ALLOWED_FINDING_KEYS = frozenset({"check_id", "field", "severity", "score", "evidence", "fingerprint", "status"})


class PluginValidationError(ValueError):
    """Raised when a plugin manifest, input, or output violates the contract."""


def artifact_digest_for_file(path: str | Path) -> str:
    data = Path(path).read_bytes()
    return "sha256:" + hashlib.sha256(data).hexdigest()


def sign_fabric_request(
    key: str, method: str, path: str, body: bytes, timestamp: int | None = None
) -> str:
    """Compute `<unix-seconds>.<hex-HMAC-SHA256>` matching Fabric's evidence_ingest.go."""
    if not key or not key.strip():
        raise PluginValidationError("FABRIC_PLUGIN_KEY must be non-empty")
    ts = str(int(time.time() if timestamp is None else timestamp))
    payload = f"{ts}\n{method}\n{path}\n".encode("utf-8") + body
    sig = hmac.new(key.encode("utf-8"), payload, hashlib.sha256).hexdigest()
    return f"{ts}.{sig}"


def _check_safe_id(value: Any, label: str) -> str:
    if not isinstance(value, str) or not value or len(value) > 128:
        raise PluginValidationError(f"{label} must be a non-empty string (<=128 chars)")
    if FORBIDDEN_ID_RE.search(value):
        raise PluginValidationError(f"{label} contains forbidden characters")
    return value


def _check_finite_number(value: Any, label: str, lo: float = 0.0, hi: float = 1.0) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise PluginValidationError(f"{label} must be a number")
    f = float(value)
    if not math.isfinite(f):
        raise PluginValidationError(f"{label} must be finite")
    if f < lo or f > hi:
        raise PluginValidationError(f"{label} must be in [{lo}, {hi}]")
    return f


def _check_no_control_bytes(obj: Any, depth: int = 0) -> None:
    if depth > 12:
        raise PluginValidationError("evidence nesting exceeds limit (12)")
    if isinstance(obj, str):
        if len(obj) > MAX_STRING_LEN:
            raise PluginValidationError(f"string exceeds {MAX_STRING_LEN} chars")
        if "\x00" in obj:
            raise PluginValidationError("null bytes forbidden in plugin output")
    elif isinstance(obj, list):
        if len(obj) > MAX_FINDINGS:
            raise PluginValidationError(f"list exceeds {MAX_FINDINGS} entries")
        for item in obj:
            _check_no_control_bytes(item, depth + 1)
    elif isinstance(obj, dict):
        if len(obj) > 64:
            raise PluginValidationError("object exceeds 64 keys")
        for k, v in obj.items():
            if not isinstance(k, str) or k in ("__proto__", "constructor", "prototype"):
                raise PluginValidationError(f"forbidden key: {k!r}")
            if "\x00" in k or len(k) > 128:
                raise PluginValidationError(f"invalid key: {k!r}")
            _check_no_control_bytes(v, depth + 1)
    elif isinstance(obj, float) and not math.isfinite(obj):
        raise PluginValidationError("non-finite float forbidden in plugin output")


@dataclass
class PluginManifest:
    plugin_id: str
    plugin_version: str
    description: str
    capabilities: list[str] = field(default_factory=list)

    def validate(self) -> None:
        if not SAFE_PLUGIN_ID_RE.match(self.plugin_id):
            raise PluginValidationError(f"invalid plugin_id: {self.plugin_id!r}")
        if not SAFE_VERSION_RE.match(self.plugin_version):
            raise PluginValidationError(f"invalid plugin_version: {self.plugin_version!r}")


def validate_output(
    raw: Any,
    expected_plugin_id: str | None = None,
    expected_plugin_version: str | None = None,
) -> dict[str, Any]:
    """Validate untrusted plugin stdout JSON strictly before signing/ingestion."""
    if not isinstance(raw, dict):
        raise PluginValidationError("plugin output must be a JSON object")
    extra = set(raw.keys()) - ALLOWED_OUTPUT_KEYS
    if extra:
        raise PluginValidationError(f"unexpected output keys: {sorted(extra)}")

    plugin_id = raw.get("plugin_id")
    plugin_version = raw.get("plugin_version")
    if not isinstance(plugin_id, str) or not SAFE_PLUGIN_ID_RE.match(plugin_id):
        raise PluginValidationError("invalid or missing plugin_id")
    if not isinstance(plugin_version, str) or not SAFE_VERSION_RE.match(plugin_version):
        raise PluginValidationError("invalid or missing plugin_version")
    if expected_plugin_id and plugin_id != expected_plugin_id:
        raise PluginValidationError("plugin_id mismatch with manifest")
    if expected_plugin_version and plugin_version != expected_plugin_version:
        raise PluginValidationError("plugin_version mismatch with manifest")

    checks = raw.get("check_results")
    if not isinstance(checks, list) or len(checks) == 0 or len(checks) > MAX_CHECK_RESULTS:
        raise PluginValidationError(f"check_results must be a list of 1..{MAX_CHECK_RESULTS} items")
    findings = raw.get("findings", [])
    if not isinstance(findings, list) or len(findings) > MAX_FINDINGS:
        raise PluginValidationError(f"findings must be a list of 0..{MAX_FINDINGS} items")

    validated_checks = []
    seen_check_ids = set()
    for c in checks:
        if not isinstance(c, dict):
            raise PluginValidationError("check_result must be an object")
        cextra = set(c.keys()) - ALLOWED_CHECK_KEYS
        if cextra:
            raise PluginValidationError(f"unexpected check_result keys: {sorted(cextra)}")
        cid = _check_safe_id(c.get("check_id"), "check_id")
        status = c.get("status")
        if status not in VALID_CHECK_STATUSES:
            raise PluginValidationError(f"invalid check status: {status!r}")
        evidence = c.get("evidence", {})
        if not isinstance(evidence, dict):
            raise PluginValidationError("check_result.evidence must be an object")
        _check_no_control_bytes(evidence)
        fp = c.get("fingerprint", "")
        if fp:
            _check_safe_id(fp, "fingerprint")
        seen_check_ids.add(cid)
        validated_checks.append(
            {
                "check_id": cid,
                "status": status,
                "evidence": evidence,
                "fingerprint": fp,
            }
        )

    validated_findings = []
    for f in findings:
        if not isinstance(f, dict):
            raise PluginValidationError("finding must be an object")
        fextra = set(f.keys()) - ALLOWED_FINDING_KEYS
        if fextra:
            raise PluginValidationError(f"unexpected finding keys: {sorted(fextra)}")
        cid = _check_safe_id(f.get("check_id"), "finding.check_id")
        if cid not in seen_check_ids:
            raise PluginValidationError(f"finding references unknown check_id: {cid}")
        # Plugins may ONLY propose findings; never approve, dismiss, or suppress.
        status = f.get("status", "PROPOSED")
        if status != "PROPOSED":
            raise PluginValidationError(
                f"plugins cannot set finding status {status!r}; only PROPOSED is permitted"
            )
        sev = f.get("severity")
        if sev not in VALID_SEVERITIES:
            raise PluginValidationError(f"invalid severity: {sev!r}")
        score = _check_finite_number(f.get("score", 0.0), "score", 0.0, 1.0)
        fld = f.get("field", "")
        if fld and (not isinstance(fld, str) or len(fld) > 128 or "\x00" in fld):
            raise PluginValidationError("invalid finding.field")
        evidence = f.get("evidence", {})
        if not isinstance(evidence, dict):
            raise PluginValidationError("finding.evidence must be an object")
        _check_no_control_bytes(evidence)
        fp = f.get("fingerprint", "")
        if fp:
            _check_safe_id(fp, "finding.fingerprint")
        validated_findings.append(
            {
                "check_id": cid,
                "field": fld,
                "severity": sev,
                "score": round(score, 6),
                "evidence": evidence,
                "fingerprint": fp,
                "status": "PROPOSED",
            }
        )

    summary = raw.get("summary", "")
    if not isinstance(summary, str) or len(summary) > MAX_STRING_LEN or "\x00" in summary:
        raise PluginValidationError("summary must be a safe string (<=2048 chars)")

    encoded = json.dumps(raw, allow_nan=False).encode("utf-8")
    if len(encoded) > MAX_PAYLOAD_BYTES:
        raise PluginValidationError(f"output exceeds {MAX_PAYLOAD_BYTES} byte cap")

    return {
        "plugin_id": plugin_id,
        "plugin_version": plugin_version,
        "check_results": validated_checks,
        "findings": validated_findings,
        "summary": summary,
    }


def post_signed_fabric(
    fabric_url: str,
    plugin_key: str,
    path: str,
    payload: dict[str, Any],
    bearer_token: str = "",
    timeout: int = 15,
) -> tuple[int, dict[str, Any]]:
    body = json.dumps(payload, separators=(",", ":"), allow_nan=False).encode("utf-8")
    if len(body) > MAX_PAYLOAD_BYTES:
        raise PluginValidationError(f"request body exceeds {MAX_PAYLOAD_BYTES} bytes")
    headers = {
        "Content-Type": "application/json",
        PLUGIN_SIGNATURE_HEADER: sign_fabric_request(plugin_key, "POST", path, body),
    }
    if bearer_token:
        headers["Authorization"] = f"Bearer {bearer_token}"
    req = urllib.request.Request(
        fabric_url.rstrip("/") + path,
        data=body,
        headers=headers,
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return resp.status, json.loads(resp.read().decode("utf-8"))
