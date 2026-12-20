# TASK-015 P1-6 milestone — observability, partial-failure recovery, and backup/restore proof

**Date:** 19 December 2026
**Branch:** `feat/ontology-studio-integration` (PR #90)
**Scope:** closes P1-6 observability, partial-failure reporting (RT-P14-12 / CON-005), Prometheus hardening, archive restore hardening, and end-to-end backup/restore proof.

## What changed

### Observability & Prometheus metrics (`observability.rs`, `http.rs`, `semantic_query.rs`)
- Added bounded Prometheus counters/gauges (fixed labels only — no tenant, user, query text, or source-name labels):
  - `aikoql_source_import_rows_total{outcome="imported"|"unchanged"|"pruned"|"skipped"|"deduplicated"|"rejected"}`
  - `aikoql_source_import_links_total{status="linked"|"dangling"|"ambiguous"|"type_mismatch"|"no_value"}` (deduplicated between `link_report` and `relinked`)
  - `aikoql_source_import_runs_total{outcome="ok"|"partial"|"failed"}`
  - `aikoql_source_import_seconds_total`
  - `aikoql_ontology_active_version` (sets `aikoql_metrics_error 1` on lookup failure via `active_ontology_result`)
  - `aikoql_semantic_queries_total{kind="scan"|"join"}`
  - `aikoql_semantic_query_duration_seconds_total{kind="scan"|"join"}` (also recorded on execution errors; classifies `RowSet::Joined` as `"join"`)
  - `aikoql_semantic_query_rows_total{kind="scan"|"join"}`
- Hardened `record_tool_call` / `prometheus_tool_metrics`: unknown tool names bucket to `"__unknown__"` (no unbounded cardinality), labels escape `\`, `"`, `\n`, strip `\r`, and `latency_ns` uses `saturating_add`.

### Partial-failure reporting & incomplete-run markers (`sources/import.rs`)
- Replaced bare `String` errors in `store()` with `StoreErr { reason, wrote, same, held }`, preserving exact committed/unchanged/held counts before a mid-container failure in `imported`, `unchanged`, `rejected`, and the new `partial_failures` array (closing **RT-P14-12 / CON-005**).
- Preserves `truncated` flag on partial failures for freshness recording.
- Detects `relink()` `"error"`, `"rejected_by_policy"`, and `"relink_truncated"` so `run_outcome` is `"partial"` (never falsely `"ok"`).
- Writes a tenant-scoped, SHA-256-keyed `aikoql:connector_run` incomplete marker (owned by `importer`, logged on write failure) when `partial_failures` is non-empty or `relink()` reports issues.
- Returns `duration_ms` and `partial_failures` additively on every import response.

### Archive / recovery hardening & end-to-end proof (`archive.rs`, `sources/import.rs`)
- `archive.rs::checked_ledger()` now sorts snapshots by `Reverse((term, s.seq, s.ms))` so a rollback-term snapshot cannot allow a truncated ledger to pass.
- `archive.rs::restore_inner()` now skips `LEDGER` (in addition to `COMPLETE`) when staging snapshot files for restore.
- Added `p16_backup_restore_preserves_ontology_identities_links_objects_and_canonical_state`, proving `snapshot_to` → `run_restore` preserves journal seq, active ontology version, identity keys, materialized relationship edges, imported objects, and canonical entity objects.
- Single-writer KB constraints, HA lease failover, and read replicas (`--follow`) remain documented in `docs/SUPPORTED_DEPLOYMENT_MODES.md` and `docs/MRFC-0080-Replication.md`.

## Evidence
- Test & build log: `docs/evidence/p16-redteam-tests.log` (70/70 targeted Rust tests passed, `aikoql.exe` built exit 0).
- Blind red-team report: `docs/FABRIC-TASK015-P1-6-RED-TEAM.md`.
- Live four-database NYC 360 showcase: `india-gov-data-fabric/docs/evidence/multi-db-nyc360-20261219-p16.md` / `.json` — **32 passed, 0 failed** (including `aikoql_p16_prometheus_metrics` 9/9).
