#!/usr/bin/env python3
"""Isolated subprocess runner for AikoQL Plugin Plane workloads.

Security guarantees:
- Scrubs environment variables so plugins never inherit `FABRIC_PLUGIN_KEY`,
  `AIKOQL_ADMIN_PASSWORD`, cloud credentials, or host secrets.
- Enforces hard wall-clock timeout and bounded stdout/stderr byte caps.
- Strictly validates plugin JSON output via `aikoql_plugin.validate_output`
  before signing and submitting evidence to `india-gov-data-fabric`.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import subprocess
import sys
import uuid
from pathlib import Path
from typing import Any

SDK_DIR = Path(__file__).resolve().parent / "sdk"
if str(SDK_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_DIR))

from aikoql_plugin import (  # noqa: E402
    MAX_PAYLOAD_BYTES,
    PluginValidationError,
    artifact_digest_for_file,
    post_signed_fabric,
    validate_output,
)


def scrubbed_env() -> dict[str, str]:
    """Minimal environment with zero secret inheritance."""
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "PYTHONDONTWRITEBYTECODE": "1",
        "PYTHONNOUSERSITE": "1",
        "LANG": "C.UTF-8",
    }
    return env


def run_plugin_subprocess(
    plugin_path: str | Path,
    payload: dict[str, Any],
    timeout_s: float = 15.0,
    max_output_bytes: int = MAX_PAYLOAD_BYTES,
) -> tuple[dict[str, Any], str]:
    script = Path(plugin_path).resolve()
    if not script.is_file():
        raise FileNotFoundError(f"plugin not found: {script}")

    digest = artifact_digest_for_file(script)
    input_bytes = json.dumps(payload, allow_nan=False).encode("utf-8")
    if len(input_bytes) > 10 * 1024 * 1024:
        raise PluginValidationError("input payload exceeds 10 MiB limit")

    proc = subprocess.Popen(
        [sys.executable, str(script)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=scrubbed_env(),
        cwd=str(script.parent),
    )
    assert proc.stdin is not None and proc.stdout is not None and proc.stderr is not None

    try:
        stdout_buf = bytearray()
        proc.stdin.write(input_bytes)
        proc.stdin.close()

        # Bounded read prevents stdout memory-bomb plugins from exhausting RAM.
        import selectors
        import time

        deadline = time.monotonic() + timeout_s
        sel = selectors.DefaultSelector()
        sel.register(proc.stdout, selectors.EVENT_READ)
        try:
            while sel.get_map():
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    proc.kill()
                    proc.wait(timeout=2)
                    raise TimeoutError(f"plugin timed out after {timeout_s}s")
                events = sel.select(timeout=min(remaining, 0.2))
                for key, _ in events:
                    chunk = os.read(key.fd, 65536)
                    if not chunk:
                        sel.unregister(key.fileobj)
                    else:
                        stdout_buf.extend(chunk)
                        if len(stdout_buf) > max_output_bytes:
                            proc.kill()
                            proc.wait(timeout=2)
                            raise PluginValidationError(
                                f"plugin stdout exceeded {max_output_bytes} byte cap"
                            )
        finally:
            sel.close()

        rc = proc.wait(timeout=max(0.5, deadline - time.monotonic()))
        if rc != 0:
            stderr_preview = proc.stderr.read(2048).decode("utf-8", errors="replace").strip()
            raise RuntimeError(f"plugin exited {rc}: {stderr_preview}")
    except BaseException:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=2)
        raise
    finally:
        for pipe in (proc.stdout, proc.stderr):
            try:
                pipe.close()
            except OSError:
                pass

    raw_text = stdout_buf.decode("utf-8", errors="strict")
    parsed = json.loads(raw_text, parse_constant=_reject_non_finite)
    validated = validate_output(parsed)
    return validated, digest


def _reject_non_finite(token: str) -> Any:
    raise PluginValidationError(f"non-finite JSON constant forbidden: {token}")


def submit_to_fabric(
    validated: dict[str, Any],
    artifact_digest: str,
    fabric_url: str,
    plugin_key: str,
    resource_id: str,
    resource_version: int = 1,
    candidate_id: str = "",
    candidate_digest: str = "",
    bearer_token: str = "",
    run_id: str | None = None,
) -> dict[str, Any]:
    now = dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    rid = run_id or f"run-{uuid.uuid4().hex[:12]}"
    run_body: dict[str, Any] = {
        "id": rid,
        "plugin_id": validated["plugin_id"],
        "plugin_version": validated["plugin_version"],
        "artifact_digest": artifact_digest,
        "resource_id": resource_id,
        "resource_version": resource_version,
        "state": "SUCCEEDED",
        "started_at": now,
        "finished_at": now,
    }
    if candidate_id:
        run_body["candidate_id"] = candidate_id

    post_signed_fabric(fabric_url, plugin_key, "/v1/insights/runs", run_body, bearer_token)

    check_ids: dict[str, str] = {}
    posted_checks = []
    for idx, c in enumerate(validated["check_results"]):
        cr_id = f"{rid}-cr-{idx}"
        check_ids[c["check_id"]] = cr_id
        cr_body: dict[str, Any] = {
            "id": cr_id,
            "run_id": rid,
            "check_id": c["check_id"],
            "plugin_id": validated["plugin_id"],
            "plugin_version": validated["plugin_version"],
            "artifact_digest": artifact_digest,
            "resource_id": resource_id,
            "resource_version": resource_version,
            "status": c["status"],
            "evidence": c["evidence"],
            "fingerprint": c.get("fingerprint", ""),
            "created_at": now,
        }
        if candidate_id:
            cr_body["candidate_id"] = candidate_id
        if candidate_digest:
            cr_body["candidate_digest"] = candidate_digest
        post_signed_fabric(
            fabric_url, plugin_key, "/v1/insights/check-results", cr_body, bearer_token
        )
        posted_checks.append(cr_id)

    posted_findings = []
    for idx, f in enumerate(validated["findings"]):
        f_id = f"{rid}-f-{idx}"
        f_body: dict[str, Any] = {
            "id": f_id,
            "run_id": rid,
            "check_result_id": check_ids[f["check_id"]],
            "plugin_id": validated["plugin_id"],
            "plugin_version": validated["plugin_version"],
            "resource_id": resource_id,
            "resource_version": resource_version,
            "field": f.get("field", ""),
            "severity": f["severity"],
            "score": f["score"],
            "evidence": f["evidence"],
            "fingerprint": f.get("fingerprint", ""),
            "status": "PROPOSED",
            "created_at": now,
        }
        if candidate_id:
            f_body["candidate_id"] = candidate_id
        post_signed_fabric(
            fabric_url, plugin_key, "/v1/insights/findings", f_body, bearer_token
        )
        posted_findings.append(f_id)

    return {
        "run_id": rid,
        "artifact_digest": artifact_digest,
        "check_results_posted": posted_checks,
        "findings_posted": posted_findings,
    }


def main() -> int:
    ap = argparse.ArgumentParser(description="Run an AikoQL Plugin Plane workload safely")
    ap.add_argument("--plugin", required=True, help="Path to plugin.py")
    ap.add_argument("--input", required=True, help="Path to JSON input slice")
    ap.add_argument("--timeout", type=float, default=15.0)
    ap.add_argument("--submit-fabric", action="store_true", help="Sign & POST results to Fabric")
    ap.add_argument("--fabric-url", default=os.environ.get("AIKOQL_FABRIC_URL", "http://127.0.0.1:8088"))
    ap.add_argument("--resource-id", default="default-resource")
    ap.add_argument("--resource-version", type=int, default=1)
    ap.add_argument("--candidate-id", default="")
    ap.add_argument("--candidate-digest", default="")
    args = ap.parse_args()

    payload = json.loads(Path(args.input).read_text(encoding="utf-8"))
    validated, digest = run_plugin_subprocess(args.plugin, payload, timeout_s=args.timeout)
    out: dict[str, Any] = {"artifact_digest": digest, "output": validated}

    if args.submit_fabric:
        key = os.environ.get("FABRIC_PLUGIN_KEY", "")
        token = os.environ.get("AIKOQL_FABRIC_TOKEN", "")
        out["fabric_ingest"] = submit_to_fabric(
            validated,
            digest,
            args.fabric_url,
            key,
            args.resource_id,
            resource_version=args.resource_version,
            candidate_id=args.candidate_id,
            candidate_digest=args.candidate_digest,
            bearer_token=token,
        )
    print(json.dumps(out, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
