# TASK-015 P1-2 milestone — multi-source ontology authoring, diff, validation, drift preview, and OSSIE/dbt round-trip

**Date:** 19 December 2026
**Branch:** `feat/ontology-studio-integration` (PR #90)
**Scope:** closes P1-2 across AIKOQL Core, ingestion interchange, MCP/REST authoring, and live NYC 360 verification.

## What changed

### Kernel validation & `dangling_policy` (`crates/kernel/src/knowledge/`)
- **`diagnostics.rs`:** added `ONT-REL-006` (Error: cardinality vs `max_count`), `ONT-REL-007` (Error: duplicate link name on one mapping or range disagreement), `ONT-REL-008` (Warning: relationship cycle/self-loop), `ONT-REL-009` (Warning: missing domain/range, mixed scoped/unscoped definitions, or mapping link without declared relationship), and `ONT-MAP-007` (Error: closes deferred `RG-P11-01` — cache fields on non-cached mapping or conflicting storage semantics for one `(source, physical_type)`).
- **`ontology.rs`:** added optional `dangling_policy` (`ignore | warn | reject | defer`, strictly decoded and omitted when `None`) to `RelDef` and `LinkDef`.
- **`validate.rs`:** checks `relationships()` (`ONT-REL-006/008/009`) and `mappings()` (`ONT-MAP-007`, `ONT-REL-007`, and `ONT-REL-009` warning for undeclared links so legacy link-only stored ontologies still load).

### Authoring, diff, drift preview, and rediscovery merge guards (`crates/services/api/mcp/src/`)
- **`tools/governance.rs`:**
  - `ontology_diff` (`POST /api/v1/ontology/diff`): read-only draft-vs-active or `from_version`/`to_version` diff with `migration_impact` (`renamed_classes`, `removed_classes`, `mapping_class_moves`, `identity_changes`, `allow_duplicates_changes`), kernel + read-only `sources::checks::check` diagnostics, and caller-scoped dependents.
  - `ontology_edit` (`POST /api/v1/ontology/edit`): structured operations (`upsert_class`, `remove_class`, `rename_class`, `upsert_property`, `remove_property`, `upsert_mapping`, `remove_mapping`, `set_identity`, `upsert_relationship`, `remove_relationship`, `upsert_link`, `remove_link`, `upsert_assertion`, `remove_assertion`), `preview: true` with diff/diagnostics/dependents, and CAS publish via `expected_version`.
  - `rename_class` rewrites `classes`, `parent`, `mappings`, `asserts`, `relationships` (refusing collisions), `terms`, `dimensions` (+ `levels`), `metrics` (`grain`, `expression`, `filters`, `time`, `SemiAdditive.entity`), `crosswalks`, `rules`, and `constraints`, and adds a deprecated alias term without colliding IDs.
- **`sources/checks.rs`:**
  - Scoped `ONT-REL-005` by domain-first lookup (`def.relationship(name, Some(class)).or_else(...)`) and added source-side uniqueness enforcement for `1:1` links.
  - Added read-only `source_drift_preview` (`POST /api/v1/sources/drift`, admin-only, in `READ_TOOLS`): reports `removed_containers`, `added_containers`, `removed_columns` with `impacts`, `added_columns`, `type_drift`, outbound + inbound `broken_links`, and outbound + inbound `uniqueness_drift`, respecting `truncated` / `fields_truncated` (`unknown: true`).
- **`sources/ontology.rs`:** refactored `merge` into `merge_with_overrides` so rediscovery never silently overwrites existing `identity`, `links`, or `asserts` without explicit caller overrides; preserves `dangling_policy` and `extra` keys on explicit overrides; adds `diff` (and `diff_error` if decoding fails) to `preview: true`.
- **`sources/import.rs`:** enforces `dangling_policy == "reject"` (link overrides relationship) in both non-graph and graph/Neo4j imports and in `relink()` (zero writes when rejected).
- **`tool_registry.rs`, `authz.rs`, `api_rest.rs`:** registered `ontology_diff`, `ontology_edit`, and `source_drift_preview`.

### OSSIE & dbt 1.12 interchange (`crates/ingestion/src/interchange/`)
- **`ossie.rs` / `ossie_import.rs`:** added `DateTime` (`Timestamp`) and `Json` (`Json`) datatypes; added explicit `AIKOQL_EXTENSION` loss accounting for P1-1/P1-2/P1-4/P1-5 mapping, class, and property governance metadata.
- **`dbt.rs` & `ontology_interchange.rs`:**
  - `dbt::import`: added `"json" | "jsonb" => Some("Json")` and unambiguous `entity: {type: foreign}` resolution (model/class name only, no generic PK matching, duplicate link name disambiguation) into `LinkDef` + `RelDef`.
  - `dbt::export` (wired to `Format::Dbt112` on `/api/v1/ontology/interchange/export`): budget-checked YAML export with identifier sanitization, multi-collision disambiguation, physical column accuracy, and explicit `AIKOQL_EXTENSION` / `DBT_PROPERTY_RENAME_LOST` loss accounting respecting `allow_approximation`/`allow_drop`.

## Evidence
- Test & build log: `docs/evidence/p12-redteam-tests.log`
  - `aikoql-kernel --lib knowledge::ontology::tests`: **60/60 passed**
  - `aikoql-ingestion --lib interchange`: **58/58 passed**
  - `aikoql` targeted suite (`p12_`, `red_team_`, `governance`, `sources::checks`, `sources::ontology`, `sources::import`, `ontology_interchange`, `authz`): **158/158 passed** (157 initial + 1 updated `1:1` fixture re-verified)
  - `cargo build -p aikoql --bin aikoql`: **exit 0**
- Blind red-team report: `docs/FABRIC-TASK015-P1-2-RED-TEAM.md` (15 findings: 14 fixed, 1 documented scope choice)
- Fabric `go test ./...`: **all packages passed**
- Live four-database NYC 360 showcase: `india-gov-data-fabric/docs/evidence/multi-db-nyc360-20261219-p12.md` / `.json` — **31 passed, 0 failed**.
