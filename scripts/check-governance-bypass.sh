#!/usr/bin/env bash
# The kernel handles that store ontologies without their publication records or without
# validation exist only for tests: they compile only with the kernel's `test-hooks` feature, and
# no normal (non-dev) dependency path into the server binary turns that feature on.

set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
kernel="$root/crates/kernel/src/transaction/kernel.rs"
fail=0

for m in with_ungoverned_ontology_writes with_unvalidated_ontology_writes; do
  prev="$(grep -B4 "pub fn $m" "$kernel" | grep -c 'cfg(any(test, feature = "test-hooks"))' || true)"
  if [ "$prev" -lt 1 ]; then
    echo "FAIL: $m is not gated behind cfg(any(test, feature = \"test-hooks\"))"
    fail=1
  fi
done

if (cd "$root" && cargo tree -q -p aikoql -e normal,features -i aikoql-kernel 2>/dev/null) | grep -q '"test-hooks"'; then
  echo "FAIL: a normal build of the server enables aikoql-kernel/test-hooks"
  fail=1
fi

[ "$fail" = 0 ] && echo "governance bypass is test-only — OK"
exit "$fail"
