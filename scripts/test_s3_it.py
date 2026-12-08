#!/usr/bin/env python3
"""s3-it.sh against stand-in tools: MinIO answers its ready check before its
logins exist, so the first `mc alias set` calls fail with "Server not
initialized yet" (seen in CI on 2026-12-07 and 2026-12-08). The script must
retry them, and must still give up on a server that never accepts them.

Run: python scripts/test_s3_it.py
"""
import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "s3-it.sh"


def stub(bin_dir: Path, name: str, body: str) -> None:
    p = bin_dir / name
    p.write_text("#!/usr/bin/env bash\n" + body)
    p.chmod(p.stat().st_mode | stat.S_IEXEC)


def run(mc_failures: int) -> subprocess.CompletedProcess:
    tmp = Path(tempfile.mkdtemp(prefix="s3it-test-"))
    bins = tmp / "bin"
    bins.mkdir()
    stub(bins, "minio", "sleep 30\n")
    stub(bins, "curl", "exit 0\n")
    stub(bins, "cargo", f'echo "$@" >> "{tmp}/cargo.log"\n')
    stub(
        bins,
        "mc",
        f"""n=$(cat "{tmp}/mc.count" 2>/dev/null || echo 0)
echo $((n + 1)) > "{tmp}/mc.count"
if [ "$1" = alias ] && [ "$n" -lt {mc_failures} ]; then
  echo "mc: <ERROR> Unable to initialize new alias from the provided credentials. Server not initialized yet, please try again." >&2
  exit 1
fi
exit 0
""",
    )
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("AIKOQL_TEST_S3", "AWS_", "S3_IT"))
    }
    env["PATH"] = f"{bins}:{env['PATH']}"
    env["S3_IT_RETRY_PAUSE"] = "0"
    r = subprocess.run(
        ["bash", str(SCRIPT)], env=env, capture_output=True, text=True, timeout=60
    )
    r.cargo_log = (tmp / "cargo.log").read_text() if (tmp / "cargo.log").exists() else ""
    return r


class S3ItRetry(unittest.TestCase):
    def test_a_server_still_starting_is_retried(self):
        r = run(mc_failures=2)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("test -p aikoql", r.cargo_log)

    def test_a_server_that_never_accepts_logins_fails(self):
        r = run(mc_failures=1000)
        self.assertNotEqual(r.returncode, 0)
        self.assertEqual(r.cargo_log, "", "no tests run against a store that never came up")


if __name__ == "__main__":
    unittest.main()
