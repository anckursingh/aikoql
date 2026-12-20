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
# `include`, `path` and `transmute` close the ways around a text search: code pulled in from a
# file the search does not read (`include!`, `#[path]`), or a grant made by `transmute`. Allowed
# only in integration-test crates and the one test module that reads a shared route list.
allowed() { # $1 = pattern name, $2 = file (repo-relative); prints any|test or nothing
  case "$1:$2" in
    include:crates/services/api/mcp/src/api_rest.rs) echo test ;;
    include:*/src/* | path:*/src/* | transmute:*/src/*) ;;
    include:crates/*/tests/* | path:crates/*/tests/* | transmute:crates/*/tests/*) echo any ;;
    mint:crates/services/api/mcp/src/imports.rs) echo any ;;
    source_mint:crates/services/api/mcp/src/sources/store.rs) echo any ;;
    source_mint:crates/services/api/mcp/src/archive.rs) echo any ;;
    source_mint:crates/services/api/mcp/src/tests.rs) echo any ;;
    source_mint:crates/kernel/tests/*) echo any ;;
    source_mint:crates/kernel/src/*) echo test ;;
    source_mint:crates/engines/scheduler/tests/*) echo any ;;
    source_mint:crates/engines/semantic/src/lib.rs) echo test ;;
    source_sink:crates/services/api/mcp/src/sources/store.rs) echo any ;;
    source_sink:crates/services/api/mcp/src/archive.rs) echo any ;;
    source_sink:crates/services/api/mcp/src/tests.rs) echo any ;;
    source_sink:crates/kernel/tests/*) echo any ;;
    source_sink:crates/engines/scheduler/tests/*) echo any ;;
    source_sink:crates/engines/semantic/src/lib.rs) echo test ;;
    source_sink:crates/kernel/src/*) echo test ;;
    mint:crates/kernel/tests/*) echo any ;;
    mint:crates/kernel/src/*) echo test ;;
    mint:crates/services/api/mcp/src/sources/checks.rs) echo test ;;
    sink:crates/services/api/mcp/src/imports.rs) echo any ;;
    sink:crates/services/api/mcp/src/sources/import.rs) echo any ;;
    sink:crates/services/api/mcp/src/sources/reserved.rs) echo test ;;
  esac
}
check_calls() { # $1 = pattern name, $2 = regex for a mention, $3 = regex for the exempt hit (file:line:text)
  local hits
  hits="$(cd "$root" && grep -rnE --include='*.rs' "$2" crates benchmarks 2>/dev/null | grep -vE "$3" || true)"
  [ -n "$hits" ] || return 0
  while IFS= read -r hit; do
    local file="${hit%%:*}" rest="${hit#*:}"
    local line="${rest%%:*}" scope
    scope="$(allowed "$1" "$file")"
    if [ -z "$scope" ]; then
      echo "FAIL: $1 outside its allow-list: $file:$line"
      fail=1
    elif [ "$scope" = test ]; then
      # inside a test module: from a top-level `#[cfg(test)]` directly above a `mod` line to that
      # module's closing top-level `}` (a `#[cfg(test)]` on a helper, or code after the module,
      # is not test code)
      local inside
      inside="$(awk -v at="$line" '
        { sub(/\r$/, "") }  # a Windows checkout (CRLF) reads the same
        start && /^\}/ { if (at >= start && at <= NR) { print "yes"; exit } start = 0 }
        prev ~ /^#\[cfg\(test\)\]$/ && /^(pub(\(crate\))? )?mod [A-Za-z_]+ *\{/ { start = NR }
        { prev = $0 }' "$root/$file")"
      if [ "$inside" != yes ]; then
        echo "FAIL: $1 call outside $file's test module: $file:$line"
        fail=1
      fi
    fi
  done <<< "$hits"
}
# any mention, not only a call: a path taken as a value (`let mint = ImportGrant::for_importer;`)
# or renamed by a `use ... as` mints just the same
# (the one exempt line: the method's own definition, exactly as written, in its own file)
check_calls mint 'for_importer([^A-Za-z0-9_]|$)' \
  '^crates/kernel/src/transaction/kernel\.rs:[0-9]+:    pub fn for_importer\(\) -> Self \{[[:space:]]*$'
check_calls source_mint 'for_connector([^A-Za-z0-9_]|$)' \
  '^crates/kernel/src/transaction/kernel\.rs:[0-9]+:    pub fn for_connector\(\) -> Self \{[[:space:]]*$'
check_calls source_sink '(remember_source_schema|forget_source_schema)([^A-Za-z0-9_]|$)' \
  '^crates/kernel/src/transaction/kernel\.rs:[0-9]+:    pub fn (remember_source_schema|forget_source_schema)\([[:space:]]*$'
check_calls sink '::importer([^A-Za-z0-9_]|$)' '^$'
check_calls include '(^|[^A-Za-z0-9_])include[[:space:]]*!' '^$'
check_calls path '#[[:space:]]*\[[[:space:]]*path[[:space:]]*=' '^$'
check_calls transmute '(^|[^A-Za-z0-9_])transmute' '^$'

# a mention split across lines escapes the per-line grep: the joined text of every source file
# is checked too. For a file whose only allowance is its test module, the test modules are
# stripped first (a top-level `#[cfg(test)] mod` to its matching top-level `}`), so its
# production lines are still held to the gate.
check_joined() { # $1 = pattern name, $2 = regex on the joined text
  local f rel scope
  while IFS= read -r -d '' f; do
    rel="${f#"$root"/}"
    scope="$(allowed "$1" "$rel")"
    [ "$scope" = any ] || {
      text="$(tr -d '\r\n' < "$f")"
      if [ "$scope" = test ]; then
        text="$(awk '
          /^#\[cfg\(test\)\]$/ { attr = 1; next }
          attr && /^(pub(\(crate\))? )?mod [A-Za-z_]+ *\{/ { in_test = 1; attr = 0; next }
          attr { attr = 0 }
          in_test && /^\}/ { in_test = 0; next }
          !in_test { printf "%s", $0 }' "$f" | tr -d '\r\n')"
      fi
      ! printf '%s' "$text" | grep -qE "$2" || {
        echo "FAIL: $1 split across lines: $rel"
        fail=1
      }
    }
  done < <(find "$root/crates" "$root/benchmarks" -name '*.rs' -print0 2>/dev/null)
}
check_joined include '(^|[^A-Za-z0-9_])include[[:space:]]*!'
check_joined path '#[[:space:]]*\[[[:space:]]*path[[:space:]]*='

[ "$fail" = 0 ] && echo "governance bypass is test-only — OK"
exit "$fail"
