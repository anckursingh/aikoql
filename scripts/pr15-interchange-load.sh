#!/usr/bin/env bash
# Repeatable local PR15 load gate. Point the DSN at an isolated PostgreSQL
# database; the PostgreSQL test creates and removes its own table.
set -euo pipefail
cd "$(cd "$(dirname "$0")/.." && pwd)"

if [ -z "${AIKOQL_PR15_PG_DSN:-}" ]; then
  echo 'set AIKOQL_PR15_PG_DSN to an isolated PostgreSQL database' >&2
  exit 2
fi

export CARGO_INCREMENTAL=0
cargo test -p aikoql --bin aikoql \
  interchange_sqlite_100k_rows_import_after_reviewed_adoption -- --ignored
cargo test -p aikoql --bin aikoql \
  interchange_postgres_100k_rows_and_disconnected_concurrent_retry -- --ignored
