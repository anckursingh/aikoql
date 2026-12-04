#!/usr/bin/env bash
# The ontology benchmark tooling's own tests (scorer, ground truth, stripper, fetch, split guard, hard
# negatives, Datasets A and C, harness, publish scan). Offline and stdlib-only; the harness's real-binary tests
# run only when AIKOQL_BIN is set. AIKOQL_FUZZ_ITERS scales the seeded laws (default 500).
set -euo pipefail
cd "$(cd "$(dirname "$0")/.." && pwd)"
failed=0
out=$(mktemp)
trap 'rm -f "$out"' EXIT
for t in benchmarks/scripts/test_ontology_*.py; do
  if python3 -I "$t" >"$out" 2>&1; then
    echo "ok   $t ($(grep -E '^(OK|FAILED)' "$out" | tail -1))"
  else
    echo "FAIL $t"; tail -30 "$out"; failed=1
  fi
done
python3 -I benchmarks/scripts/ontology_publish.py scan benchmarks/results/ontology
exit $failed
