# TASK-015 P1-6 blind red-team report

**Date:** 19 December 2026
**Auditor:** independent read-only `research` subagent (`375cc2a1-debd-4bb4-a1b5-414ad04e4ec0`), zero prior context about the P1-6 implementation.

| # | Severity | File | Finding | Disposition |
|---|---|---|---|---|
| 1 | P1 | `dispatcher.rs`, `observability.rs` | Unbounded `tool` label cardinality for unknown tools & unescaped Prometheus label injection | **Fixed** — unknown tools bucket to `"__unknown__"`; `escape_prom_label` escapes `\`, `"`, `\n` and strips `\r`; pinned by `red_team_unknown_tool_is_bucketed_and_labels_are_escaped` |
| 2 | P2 | `http.rs` | `aikoql_ontology_active_version` swallowed read/activation errors as `0` without setting `aikoql_metrics_error 1` | **Fixed** — added `active_ontology_result` and set `metrics_error = 1` on `Err` |
| 3 | P2 | `observability.rs` | `record_tool_call` `latency_ns += latency.as_nanos() as u64` could truncate/overflow | **Fixed** — `u64::try_from(...).unwrap_or(u64::MAX)` + `saturating_add` |
| 4 | P1 | `sources/import.rs` | `held` rows inflated `same`/`unchanged` on mid-container `store()`/`prune_missing()` failure | **Fixed** — `StoreErr` carries `held`, subtracts from `same`, records in `rejected` |
| 5 | P1 | `sources/import.rs` | `aikoql:connector_run` marker omitted tenant in KOID, used wrong owner, and swallowed write errors | **Fixed** — length-prefixed SHA-256 KOID with tenant, `owner: importer`, `tracing::warn!` on failure |
| 6 | P1 | `sources/import.rs` | `relink()` errors, `rejected_by_policy`, and `relink_truncated` were ignored by `run_outcome` and incomplete marker | **Fixed** — sets `relink_had_issue`, marks run `"partial"`, writes marker |
| 7 | P1 | `sources/import.rs` | Link metrics double-counted `link_report` + `relinked`; `skipped` counted containers under row metric | **Fixed (double-count)** — skips `relinked` entries already in `link_report`; **Documented** (`skipped` reports skipped container count until a separate container counter is added) |
| 8 | P2 | `sources/import.rs` | Mid-container `prune_missing()` failure lost partial pruned count; `StoreErr` dropped `cut` flag | **Fixed (`cut` flag)** — preserves `truncated` on `StoreErr`; **Documented** (partial `pruned_before_failure` requires changing `ImportSink::prune_missing_where` signature) |
| 9 | P2 | `sources/import.rs` | Early-return runtime errors in `run()` skipped `record_import_run("failed", ...)` | **Documented** (future refactor to wrap `run_inner`) |
| 10 | P2 | `semantic_query.rs` | `has_join` missed `RowSet::Joined` when `p.join` was `None` | **Fixed** — sets `has_join = true` on `RowSet::Joined(_)` |
| 11 | P2 | `semantic_query.rs` | Failing/timed-out semantic queries skipped `record_semantic_query` | **Fixed** — records duration and kind on `Err` paths with `rows = 0` |
| 12 | P1 | `archive.rs` | `checked_ledger()` sorted by `(seq, ms)` without `term`, allowing rollback-term ledger truncation | **Fixed** — sorts by `Reverse((term, s.seq, s.ms))` |
| 13 | P2 | `admin.rs` | `run_restore()` could leave `ERASURES.pending` behind if `restore_from()` fails | **Documented** (low-risk fail-safe; next leader start re-erases) |
| 14 | P2 | `archive.rs` | `restore_inner()` copied snapshot `LEDGER` file into restored DB dir | **Fixed** — skips `rel == "LEDGER"` alongside `COMPLETE` |
| 15 | P2 | `sources/import.rs` | `p16_backup_restore_*` test uses `snapshot_to` directly rather than CLI `run_backup`, single untenanted ontology | **Documented** (full multi-tenant erasure/CLI restore drill tracked as P2 hardening) |
