# Red-team review — TASK-015 P1-4 event, duplicate, count, and relink semantics

**Date:** 19 December 2026
**Scope:** PR #90 `feat/ontology-studio-integration` — blind adversarial audit
of P1-4 (`allow_duplicates`, `deduplicated`/`rejected` counts, event-container
pruning, `freshness_recorded`, foreign-object guard, and `relink()`).
**Auditor:** independent blind red-team agent (zero prior feature context).

## Findings and Dispositions

| ID | Severity | Finding | Disposition |
|---|---|---|---|
| RT-P14-01 | P0 | `allow_duplicates: false` (default) was bypassed by provider occurrence suffixes on SQLite/PostgreSQL/ClickHouse; `require_unique_row_ids` and `occurrence_ids` were dead code. | **Fixed** in `sources/import.rs`: `content_key_objects()` re-keys keyless non-Neo4j rows from sorted `(column, typed_value)` pairs via length-prefixed SHA-256 *before* `require_unique_row_ids()`. Test: `red_team_keyless_duplicates_refused_by_default_and_collision_free`. |
| RT-P14-02 | P0 | Cross-engine `relink()` ran `sink.put` as the non-admin target importer (e.g. `sqlite-importer`), which hit `IMPORT_TARGET_REFUSED` on `pg-importer` rows and silently returned `Ok(false)` (`relinked: 0`, zero edges persisted, no error). | **Fixed** in `sources/import.rs`: `relink()` now builds an `ImportSink::importer` with the tenant-scoped internal admin subject while preserving each row's owner/tags/tenant. Test: `red_team_cross_engine_relink_and_manual_objects_do_not_fail_or_abort`. |
| RT-P14-03 | P0 | `relink()` reused constant idempotency source `"linker"` across multiple links on the same mapping in one import, causing `IdempotencyConflict` and aborting on row 1 of the second link. | **Fixed** in `sources/import.rs`: each link uses a distinct source tag `format!("linker:{idx}:{}", d.name)`. Test: `red_team_multi_link_relink_in_single_import_does_not_conflict`. |
| RT-P14-04 | P0 | Duplicate container names in `containers: ["X", "X"]` overwrote `by_label["X"]` with empty rows on Neo4j (tombstoning all live nodes if pruned) and corrupted `imported`/`unchanged`/`pruned`/`freshness_recorded` on all other providers. | **Fixed** in `sources/import.rs`: `run()` rejects duplicate container names with HTTP 400 (`INVALID`). Test: `red_team_duplicate_container_names_are_refused`. |
| RT-P14-05 | P0 | On Neo4j imports, `link_objects()` ran before `retarget()`, and `retarget()` dropped every edge whose target was not in the current batch's `moved` map — silently erasing declared cross-source ontology links while reporting `linked: N`. | **Fixed** in `sources/import.rs`: for Neo4j (`graph.is_some()`), `retarget()` runs before `link_objects()`. |
| RT-P14-06 | P1 | Deletion-only imports (`imported == 0 && pruned > 0`) and truncation-clearing imports (`was_truncated && !cut && imported == 0`) skipped updating `aikoql:source-freshness`. | **Fixed** in `sources/import.rs`: freshness records whenever `imported > 0 \|\| pruned > 0 \|\| truncated \|\| was_truncated`. Test: `red_team_freshness_updates_on_prune_and_truncation_clear`. |
| RT-P14-07 | P1 | Combining `allow_duplicates: true` with a declared `identity` key was permitted by `OntologyDef::validate()`, `sources/ontology::merge()` could attach an `identity` key onto an `allow_duplicates: true` mapping, and `identity_keys()` could auto-populate `declared_identity(c)`. | **Fixed** in `crates/kernel/src/knowledge/ontology.rs` (`validate()` rejects `allow_duplicates && !identity.is_empty()`), `sources/ontology.rs` (`merge()` skips attaching `identity` with a warning), and `sources/import.rs` (`identity_keys()` skips `declared_identity` when `allow_duplicates`). Test: `allow_duplicates_with_identity_is_rejected_by_validate`. |
| RT-P14-08 | P1 | Keyless `content_identity` joined untyped values with `"|"` and appended `"\u{1f}{n}"`, enabling delimiter (`x|y` vs `x`/`y|z`), type (`1` vs `"1"`), NULL vs `"NULL"`, and suffix-injection (`\u{1f}2`) collisions that shifted KOIDs on delete. | **Fixed** in `sources/import.rs`: `content_key_objects()` uses length-prefixed `(column, typed_value)` SHA-256 and `occurrence_ids()` passes `[ko.koid.to_hex(), n.to_string()]` as separate length-prefixed fields. Test: `red_team_keyless_duplicates_refused_by_default_and_collision_free`. |
| RT-P14-09 | P1 | Foreign-object guard scanned as non-admin importer subject, missing objects owned by other principals or other engine importers. | **Fixed** in `sources/import.rs`: guard scans as tenant-scoped internal admin `guard_reader`. Test: `red_team_foreign_guard_catches_other_principals_objects`. |
| RT-P14-10 | P1 | `relink()` scanned non-imported manual objects in `m.physical_type`; lacking write access returned `AccessDenied` and aborted the loop. | **Fixed** in `sources/import.rs`: `relink()` filters dependent rows to those carrying the `"imported"` tag. Test: `red_team_cross_engine_relink_and_manual_objects_do_not_fail_or_abort`. |
| RT-P14-11 | P2 | Neo4j multi-label deduplication silently dropped duplicate label nodes with `deduplicated: 0`. | **Fixed** in `sources/import.rs`: `fetch_neo4j()` returns dropped count per label and `run()` records it in `deduplicated`. |
| RT-P14-12 | P2 | Mid-container `store()` or `prune_missing()` failure reports the container in `skipped` while omitting partial committed rows from `imported`/`unchanged`/`relink`. | **Documented accepted limit** (CON-005 marks incomplete runs explicitly; full atomic container rollback/resumable import is P1-6). |
| RT-P14-13 | P2 | `describe_class` omitted `allow_duplicates` from mapping metadata. | **Fixed** in `crates/services/api/mcp/src/tools/agent_knowledge.rs`. Test: `describe_class_reports_properties_identity_and_relationships`. |

## Evidence

- Rust test & build log: `docs/evidence/p14-redteam-tests.log`
  - `aikoql-kernel --lib allow_duplicates`: **2 passed, 0 failed**
  - `sources::import::tests`: **50 passed, 0 failed**
  - `describe_class`: **3 passed, 0 failed**
  - `sources::ontology::tests`: **32 passed, 0 failed**
  - `cargo build -p aikoql --bin aikoql`: **exit 0**
- Live four-database NYC 360 fabric showcase (against rebuilt `aikoql.exe` and PostgreSQL `127.0.0.1:55400`):
  - `india-gov-data-fabric/docs/evidence/multi-db-nyc360-20261219-p14.json` / `.md`: **29 passed, 0 failed** (including `deduplicated=0, rejected=0`, `freshness_recorded`, and `relinked=0` idempotency).
- Fabric Go test suite (`go test ./...`): **all packages passed**.

## Verdict

The blind red-team audit caught **5 real P0**, **5 real P1**, and **3 P2** issues.
12 are fixed and pinned by regression tests; RT-P14-12 is documented as an
accepted CON-005 limit pending P1-6.
