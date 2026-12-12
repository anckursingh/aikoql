#!/usr/bin/env bash
# Also (AIKOQL-005): the provenance capability is minted only by the allow-listed importers.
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

# AIKOQL-005: only the connector importers may set provenance tags. The capability is
# `ImportGrant::for_importer()`; the importer sink that holds it is `ImportSink::importer(...)`.
# Each call site must be allow-listed below: `any` = anywhere in the file, `test` = only inside the
# file's test module (from its top-level `#[cfg(test)] mod ... {`). Rust sources under crates/ and benchmarks/.
allowed() { # $1 = pattern name, $2 = file (repo-relative); prints any|test or nothing
  case "$1:$2" in
    mint:crates/services/api/mcp/src/imports.rs) echo any ;;
    mint:crates/kernel/tests/*) echo any ;;
    mint:crates/kernel/src/*) echo test ;;
    mint:crates/services/api/mcp/src/sources/checks.rs) echo test ;;
    sink:crates/services/api/mcp/src/imports.rs) echo any ;;
    sink:crates/services/api/mcp/src/sources/import.rs) echo any ;;
    sink:crates/services/api/mcp/src/sources/reserved.rs) echo test ;;
  esac
}
check_calls() { # $1 = pattern name, $2 = regex for a mention, $3 = regex for the definition line
  local hits
  hits="$(cd "$root" && grep -rnE --include='*.rs' "$2" crates benchmarks 2>/dev/null | grep -vE "$3" || true)"
  [ -n "$hits" ] || return 0
  while IFS= read -r hit; do
    local file="${hit%%:*}" rest="${hit#*:}"
    local line="${rest%%:*}" scope
    scope="$(allowed "$1" "$file")"
    if [ -z "$scope" ]; then
      echo "FAIL: $1 call outside the importer allow-list: $file:$line"
      fail=1
    elif [ "$scope" = test ]; then
      local tests_from
      # the test module: a top-level `#[cfg(test)]` directly above a `mod` line (a
      # `#[cfg(test)]` on a helper higher up does not make the code below it test code)
      tests_from="$(awk 'prev ~ /^#\[cfg\(test\)\]$/ && /^(pub(\(crate\))? )?mod [A-Za-z_]+ *\{/ {print NR; exit} {prev=$0}' "$root/$file")"
      if [ -z "$tests_from" ] || [ "$line" -lt "$tests_from" ]; then
        echo "FAIL: $1 call outside $file's test module: $file:$line"
        fail=1
      fi
    fi
  done <<< "$hits"
}
# any mention, not only a call: a path taken as a value (`let mint = ImportGrant::for_importer;`)
# or renamed by a `use ... as` mints just the same
check_calls mint 'for_importer([^A-Za-z0-9_]|$)' 'fn for_importer'
check_calls sink '::importer([^A-Za-z0-9_]|$)' 'fn importer'

[ "$fail" = 0 ] && echo "governance bypass is test-only — OK"
exit "$fail"
