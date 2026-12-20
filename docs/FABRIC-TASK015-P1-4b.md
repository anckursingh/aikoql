# TASK-015 P1-4b milestone — import counts, event pruning, and relink idempotency

**Date:** 19 December 2026
**Branch:** `feat/ontology-studio-integration` (PR #90)
**Scope:** closes out the P1-4 residual for `sources/import`: explicit
`deduplicated`/`rejected` counts on every import result, idempotent re-import
pruning for `allow_duplicates: true` event containers, live tenant-scoped KOIDs
in `unresolved` link samples, and regression tests proving `relinked=0`
idempotency with all link failure reasons reported.

## What changed

- `crates/services/api/mcp/src/sources/import.rs`
  - Added `deduplicated` and `rejected` maps to the `sources/import` response:
    - For succeeded containers: `deduplicated[c] = 0` (duplicates are imported
      as distinct occurrences or refused, never silently collapsed) and
      `rejected[c] = held.len()`, preserving
      `imported + unchanged + deduplicated + rejected == fetched_rows`.
    - For containers refused during `rekey` or `require_unique_row_ids`:
      `deduplicated[c] = 0` and `rejected[c] = objects.len()` without adding the
      container to `imported`/`unchanged` (so `relink` and `freshness_recorded`
      remain unaffected).
  - Enabled deletion pruning for explicit `allow_duplicates: true` event
    containers on complete (non-truncated) imports:
    `let prune = (keyed.is_some() || allow_dups) && !cut;`. Truncated imports
    never prune, and default keyless containers (`allow_duplicates: false`)
    keep their existing non-pruning behavior.
  - Moved `scope_koids` before `link_objects` so the `unresolved` link sample
    records the actual live (tenant- and generation-scoped) KOIDs, matching
    `relink` and `get`.

## Tests

- `import_reports_deduplicated_and_rejected_counts_honestly`
- `event_container_reimport_is_idempotent_and_prunes_deleted_occurrences`
- `relink_is_idempotent_with_relinked_zero_and_reports_all_failure_kinds`
- `unresolved_link_sample_reports_tenant_scoped_live_koids`

## Remaining (not claimed)

- Source pushdown/federation execution for `federated` containers (P1-1),
  P1-2 authoring/review/versioning, P1-5 policy/tenant handshake,
  P1-6 observability/HA, and P2 breadth/UX.
