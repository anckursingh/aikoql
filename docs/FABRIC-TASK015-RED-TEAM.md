# Red-team review — TASK-015 AIKOQL fixes (AIKOQL-016 / AIKOQL-017)

**Date:** 17 December 2026  
**Scope:** PR #90 `feat/ontology-studio-integration` (base `829265fe`, plus the
fabric TASK-015 expectations doc) — keyless source import identity and joined
projection.  
**Context:** `docs/FABRIC-NEXTGEN-ONTOLOGY-EXPECTATIONS.md` from the four-database
NYC 360 showcase in `anckursingh/india-gov-data-fabric`.

This report was written before the fix commit, as required by the fabric red-group
loop. Only the two concrete code defects observed on PR #90 are in scope here;
the broader P0/P1/P2 roadmap (agent context tools, full canonical entity contract,
federation/freshness, connectors/CDC, HA) remains roadmap, not claimed fixed.

## What the red group tried

1. Reproduced **AIKOQL-016** against a live PostgreSQL database: a table with no
   primary key (`notes(body text, n integer)`) with rows
   `('same',1), ('same',1), ('other',2)`. Import reported rows, but the provider
   built every KOID from `deterministic_koid(table, &[])` because
   `col.is_primary_key` produced no parts, so every row shared one KOID and only
   one object was queryable. The same collapse existed for keyless content-keyed
   imports in SQLite and ClickHouse when two source rows had identical content.
2. Inspected the importer path: `sources/import.rs` accepted provider objects for
   an unkeyed container without checking whether two rows already carried the
   same KOID; a duplicate silently overwrote a row in the store.
3. Reproduced **AIKOQL-017** with the runtime join pipeline: `MATCH Employee JOIN
   Department ON dept_id == id RETURN name, title` compiled to `IrOp::Project`
   after `IrOp::Join`; `Runtime::exec_op(Project)` matched only `Objects`,
   `Traversal`, `Scored` and `Grouped`, returning
   `[VALIDATION_ERROR] INVALID_QUERY: Project requires Object input` for
   `RowSet::Joined`. `RETURN *` worked because the parser emits no `Project` for
   a star projection.
4. Checked that the fixes do not weaken the join contract: existing `jn001`–`jn009`
   tests (inner/left, null keys, duplicate expansion, ACL/tenant isolation,
   ordering/grouping fuzz, skew oracle) are re-run, and a new projection test
   checks both sides of the joined pair.

## Findings

| ID | Severity | Finding | Disposition |
|---|---|---|---|
| RG-016-01 | P0 | PostgreSQL keyless import collapsed all rows to one KOID (`deterministic_koid(table, &[])`), violating row addressability. | **Fixed** in `crates/providers/postgres/src/lib.rs`: keyless rows use content identity (`content_identity`), with deterministic per-occurrence suffixes for identical rows. Live PostgreSQL test added (`tests/keyless_import.rs`): 3 rows → 3 unique KOIDs; re-import is deterministic. |
| RG-016-02 | P0 | SQLite and ClickHouse keyless content-keyed imports also collapsed identical rows (same content hash). | **Fixed** in `crates/providers/sqlite/src/lib.rs` and `crates/providers/clickhouse/src/lib.rs`: identical rows receive an occurrence suffix, preserving the first row's existing content KOID for compatibility. Unit tests with identical rows added for both. |
| RG-016-03 | P0 | The importer trusted provider KOIDs on an unkeyed container; duplicate row identities silently overwrote each other instead of failing. | **Fixed** in `crates/services/api/mcp/src/sources/import.rs`: `require_unique_row_ids` refuses an unkeyed container with duplicate row identities, naming the container and advising a declared identity key/source row id. Unit test added. Keyed containers still use `rekey` with the existing uniqueness refusal. |
| RG-017-01 | P0 | `IrOp::Project` rejected `RowSet::Joined`, so `JOIN ... RETURN field,...` failed with `Project requires Object input`. | **Fixed** in `crates/runtime/src/lib.rs`: projection over `Joined` filters the left and joined object independently while preserving the `RowSet::Joined` shape; `RETURN *` is unchanged. New runtime test `projection_over_join_filters_both_sides_and_keeps_joined_shape` added; all 11 `join_execution` tests pass. |

## Verification run

- `cargo test -p aikoql-postgres -p aikoql-sqlite -p aikoql-clickhouse keyless`
  — passed (Postgres content-identity unit test, SQLite keyless duplicate test,
  ClickHouse import test).
- `AIKOQL_TEST_PG_DSN=... cargo test -p aikoql-postgres --test keyless_import`
  against live PostgreSQL 16 (`igdf-postgres`, port 55400) — **1 passed**:
  3-row keyless table kept 3 unique KOIDs and re-imported deterministically.
- `cargo test -p aikoql-clickhouse import_reads_rows_by_type_and_reports_the_cap --lib`
  — **1 passed** including the identical-row assertion.
- `cargo test -p aikoql-runtime --test join_execution` — **11 passed, 0 failed**.
- `cargo test -p aikoql --bin aikoql duplicate_row_identities_are_refused_not_collapsed`
  — **1 passed** (binary crate test).
- `git diff --check` and targeted `cargo check` — see commit notes.

## Accepted limits / not claimed

- The broader expectations roadmap is **not** claimed done in this commit:
  P0-2 multi-hop/traverse projection across governed surfaces, P0-3 agent
  ontology context tools, P0-4 full canonical entity/contradiction agent contract,
  and P1/P2 federation/freshness, authoring/versioning, connectors/CDC, HA and
  observability remain the next milestones in
  `docs/FABRIC-NEXTGEN-ONTOLOGY-EXPECTATIONS.md`.
- Content-keyed fallback preserves identical rows in one import, but a declared
  business identity key (ontology preview `identities`) is still the recommended
  way to make re-import updates/prunes deterministic; a business key that is not
  unique is still refused loudly.
- `Project` over `Joined` retains the `RowSet::Joined` result shape (left fields +
  `joined` object); qualified field names and multi-hop path syntax remain
  roadmap.

## Verdict

Both concrete P0 defects observed on PR #90 (AIKOQL-016 and AIKOQL-017) are fixed
with red-group reproductions, regression tests and live PostgreSQL verification.
The rest of the expectations doc remains explicitly roadmap.
