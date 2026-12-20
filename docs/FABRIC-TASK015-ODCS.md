# FABRIC-TASK015 — ODCS v3.1.0 / v3.0.0 Export & Backward-Compatible Import (`v2.2.x`+)

## Scope
Implemented Open Data Contract Standard (ODCS) interchange support in `aikoql-ingestion` and wired it through the REST/MCP ontology interchange boundary:

- **Module:** `crates/ingestion/src/interchange/odcs.rs`
- **Formats added:** `odcs_3_1` (`Format::Odcs31`, `apiVersion: "v3.1.0"`) and `odcs_3_0` (`Format::Odcs30`, `apiVersion: "v3.0.0"`)
- **Syntax:** `json` and `yaml` for export; JSON or YAML (via `preflight_import`) for proposal-only import
- **Backward compatibility on import:** accepts `v3.1.x` / `3.1.x`, `v3.0.x` / `3.0.x`, and `v2.2.x` / `2.2.x` (normalizing legacy `isNullable`, `isPrimaryKey`, `isUnique`, and reporting ignored `dataGranularity`, `criticalDataElementStatus`, `sampleValues` and non-`v`-prefixed versions). Rejects older versions (`v2.1.x`, `v1.x`) and unknown future versions with `INTERCHANGE_ODCS_VERSION_UNSUPPORTED` (HTTP 415).
- **Spec conformance:** root strictly obeys `additionalProperties: false` (no root `x-aikoql` or `x-fabric`); AIKOQL metadata is placed inside `customProperties[]` using `{property, value}` (import also accepts `{key, value}` with an `Approximated` loss entry).

## Verification
- **Unit tests:** `cargo test -p aikoql-ingestion --lib interchange` — **67/67 passed** (9 ODCS tests including 4 `red_team_*` tests), zero warnings. Log: `docs/evidence/odcs-tests.log`.
- **Blind red-team audit:** `docs/FABRIC-TASK015-ODCS-RED-TEAM.md` — 13 findings identified, 12 fixed inside ODCS scope, 1 outer MCP JSON-RPC ingress finding noted for follow-up.
- **Live 4-DB NYC 360 showcase:** `aikoql_odcs_export` added to `india-gov-data-fabric/scripts/showcase-multi-db-nyc360.ps1` checking live `odcs_3_1` JSON/YAML and `odcs_3_0` JSON export against the active 4-DB ontology.
