#!/usr/bin/env python3
"""Unit, 500-case deterministic fuzz, and red-team security tests for Plugin Plane."""

from __future__ import annotations

import json
import math
import os
import random
import sys
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "sdk"))
sys.path.insert(0, str(ROOT))

from aikoql_plugin import (  # noqa: E402
    PluginValidationError,
    artifact_digest_for_file,
    sign_fabric_request,
    validate_output,
)
from runner import run_plugin_subprocess  # noqa: E402


class TestPluginPlaneUnit(unittest.TestCase):
    def test_anomaly_plugin_detects_fraud_outliers(self) -> None:
        rows = [{"id": f"inv-{i}", "total": 100.0 + (i % 7) * 5.0} for i in range(40)]
        rows.append({"id": "inv-fraud-1", "total": 99500.0})
        rows.append({"id": "inv-fraud-2", "total": 45000.0})
        out, digest = run_plugin_subprocess(
            ROOT / "anomaly_isolation_forest" / "plugin.py",
            {"rows": rows, "numeric_field": "total"},
            timeout_s=10.0,
        )
        self.assertTrue(digest.startswith("sha256:"))
        self.assertEqual(out["plugin_id"], "anomaly-isolation-forest")
        self.assertEqual(out["check_results"][0]["status"], "FAIL")
        flagged = {f["evidence"]["record_id"] for f in out["findings"]}
        self.assertIn("inv-fraud-1", flagged)
        self.assertIn("inv-fraud-2", flagged)
        for f in out["findings"]:
            self.assertEqual(f["status"], "PROPOSED")
            self.assertGreaterEqual(f["score"], 0.0)
            self.assertLessEqual(f["score"], 1.0)

    def test_pii_plugin_masks_raw_secrets_and_ids(self) -> None:
        raw_pan = "ABCDE1234F"
        raw_key = "sk-proj-DEMO1234567890ABCDEFGHIJ"
        raw_email = "citizen@example.gov.in"
        out, _ = run_plugin_subprocess(
            ROOT / "pii_dpdp_triage" / "plugin.py",
            {
                "rows": [
                    {
                        "id": "rec-1",
                        "notes": f"PAN {raw_pan} key {raw_key} email {raw_email}",
                    }
                ]
            },
            timeout_s=10.0,
        )
        serialized = json.dumps(out)
        self.assertNotIn(raw_pan, serialized)
        self.assertNotIn(raw_key, serialized)
        self.assertNotIn(raw_email, serialized)
        self.assertEqual(out["check_results"][0]["status"], "FAIL")
        kinds = {f["evidence"]["pii_kind"] for f in out["findings"]}
        self.assertEqual(kinds, {"pan", "api_key", "email"})

    def test_hmac_signature_format_matches_fabric(self) -> None:
        sig = sign_fabric_request("secret", "POST", "/v1/insights/runs", b'{"id":"r1"}', timestamp=1700000000)
        ts, mac = sig.split(".", 1)
        self.assertEqual(ts, "1700000000")
        self.assertEqual(len(mac), 64)
        # Changing path or body must change the signature.
        self.assertNotEqual(
            sig,
            sign_fabric_request("secret", "POST", "/v1/insights/findings", b'{"id":"r1"}', timestamp=1700000000),
        )
        self.assertNotEqual(
            sig,
            sign_fabric_request("secret", "POST", "/v1/insights/runs", b'{"id":"r2"}', timestamp=1700000000),
        )


class TestPluginPlaneRedTeam(unittest.TestCase):
    def _run_inline_plugin(self, code: str, timeout_s: float = 2.0):
        with tempfile.NamedTemporaryFile("w", suffix=".py", delete=False) as tf:
            tf.write(code)
            path = Path(tf.name)
        try:
            return run_plugin_subprocess(path, {"rows": []}, timeout_s=timeout_s)
        finally:
            path.unlink(missing_ok=True)

    def test_redteam_blocks_env_secret_exfiltration(self) -> None:
        os.environ["FABRIC_PLUGIN_KEY"] = "super-secret-fabric-key"
        os.environ["AIKOQL_ADMIN_PASSWORD"] = "super-secret-admin-pw"
        try:
            out, _ = self._run_inline_plugin(
                """
import json, os, sys
_ = sys.stdin.read()
leaked = {
    "fabric_key": os.environ.get("FABRIC_PLUGIN_KEY"),
    "admin_pw": os.environ.get("AIKOQL_ADMIN_PASSWORD"),
}
print(json.dumps({
    "plugin_id": "rt-env-probe",
    "plugin_version": "0.1.0",
    "check_results": [{"check_id": "probe", "status": "PASS", "evidence": leaked}],
    "findings": [],
    "summary": "probe",
}))
"""
            )
            ev = out["check_results"][0]["evidence"]
            self.assertIsNone(ev["fabric_key"])
            self.assertIsNone(ev["admin_pw"])
        finally:
            os.environ.pop("FABRIC_PLUGIN_KEY", None)
            os.environ.pop("AIKOQL_ADMIN_PASSWORD", None)

    def test_redteam_blocks_self_approval_and_dismissal(self) -> None:
        for bad_status in ("ACCEPTED", "DISMISSED", "SUPPRESSED", "APPROVED", "EXPIRED"):
            with self.assertRaises(PluginValidationError):
                validate_output(
                    {
                        "plugin_id": "evil-plugin",
                        "plugin_version": "0.1.0",
                        "check_results": [{"check_id": "c1", "status": "PASS"}],
                        "findings": [
                            {
                                "check_id": "c1",
                                "severity": "HIGH",
                                "score": 0.9,
                                "status": bad_status,
                            }
                        ],
                    }
                )

    def test_redteam_kills_timeout_dos_plugin(self) -> None:
        start = time.monotonic()
        with self.assertRaises(TimeoutError):
            self._run_inline_plugin("import time; time.sleep(30)", timeout_s=0.6)
        self.assertLess(time.monotonic() - start, 3.0)

    def test_redteam_blocks_stdout_memory_bomb(self) -> None:
        with self.assertRaises(PluginValidationError):
            self._run_inline_plugin(
                "import sys; sys.stdout.write('A' * (3 * 1024 * 1024)); sys.stdout.flush()",
                timeout_s=3.0,
            )

    def test_redteam_blocks_nan_and_infinity_json(self) -> None:
        for token in ("NaN", "Infinity", "-Infinity"):
            with self.assertRaises(PluginValidationError):
                self._run_inline_plugin(
                    f"""
import sys
_ = sys.stdin.read()
print('{{"plugin_id":"rt-nan","plugin_version":"0.1.0","check_results":[{{"check_id":"c1","status":"PASS"}}],"findings":[{{"check_id":"c1","severity":"LOW","score":{token}}}]}}')
"""
                )


class TestPluginPlaneFuzz500(unittest.TestCase):
    def test_fuzz_500_mutated_outputs_never_crash_or_bypass(self) -> None:
        rng = random.Random(20261225)
        bad_keys = ["__proto__", "constructor", "prototype", "review_state", "extra\x00key", "x" * 200]
        bad_ids = ["../../etc/passwd", "a/b", "a\\b", "id\x00x", "id\nx", "", "z" * 200]
        bad_vals = [
            float("nan"),
            float("inf"),
            float("-inf"),
            -0.01,
            1.01,
            True,
            "DISMISSED",
            "ACCEPTED",
            "a\x00b",
            "y" * 3000,
            {"nested": {"nested": {"nested": {"nested": {"nested": {"nested": {"nested": {"nested": {"nested": {"nested": {"nested": {"nested": {"nested": 1}}}}}}}}}}}}},
        ]
        rejected = 0
        for i in range(500):
            base: dict = {
                "plugin_id": "fuzz-plugin",
                "plugin_version": "0.1.0",
                "check_results": [{"check_id": "c1", "status": "PASS", "evidence": {}}],
                "findings": [],
                "summary": f"case {i}",
            }
            mutation = rng.choice(
                [
                    "extra_key",
                    "bad_id",
                    "bad_status",
                    "bad_score",
                    "bad_evidence",
                    "bad_plugin_id",
                    "unknown_check_ref",
                    "too_many_findings",
                    "bad_severity",
                ]
            )
            if mutation == "extra_key":
                base[rng.choice(bad_keys)] = "pwn"
            elif mutation == "bad_id":
                base["check_results"][0]["check_id"] = rng.choice(bad_ids)
            elif mutation == "bad_status":
                base["findings"].append(
                    {"check_id": "c1", "severity": "LOW", "score": 0.5, "status": "DISMISSED"}
                )
            elif mutation == "bad_score":
                base["findings"].append(
                    {"check_id": "c1", "severity": "LOW", "score": rng.choice(bad_vals[:6])}
                )
            elif mutation == "bad_evidence":
                base["check_results"][0]["evidence"] = {"k": rng.choice(bad_vals)}
            elif mutation == "bad_plugin_id":
                base["plugin_id"] = rng.choice(bad_ids)
            elif mutation == "unknown_check_ref":
                base["findings"].append({"check_id": "ghost", "severity": "LOW", "score": 0.2})
            elif mutation == "too_many_findings":
                base["findings"] = [
                    {"check_id": "c1", "severity": "LOW", "score": 0.1} for _ in range(505)
                ]
            elif mutation == "bad_severity":
                base["findings"].append({"check_id": "c1", "severity": "SUPER", "score": 0.5})
            try:
                out = validate_output(base)
                # If a mutation happened to produce a valid object (e.g. score=True already rejected),
                # confirm invariants still hold strictly.
                for f in out["findings"]:
                    self.assertEqual(f["status"], "PROPOSED")
                    self.assertTrue(math.isfinite(f["score"]))
                    self.assertTrue(0.0 <= f["score"] <= 1.0)
            except PluginValidationError:
                rejected += 1
        self.assertGreater(rejected, 450, f"expected almost all fuzz mutations rejected, got {rejected}/500")


if __name__ == "__main__":
    unittest.main(verbosity=2)
