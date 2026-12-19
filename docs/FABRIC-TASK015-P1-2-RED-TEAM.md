# TASK-015 P1-2 blind red-team report

**Date:** 19 December 2026
**Auditor:** independent read-only `research` subagent (`7cef5c0c-1740-428c-89dc-a3010988434f`), zero prior context about the P1-2 implementation.
**Summary:** 15 findings (9 P1 High, 6 P2 Medium) — **14 fixed with regression tests**, **1 documented design choice** (RT #2a per-container import unit).

| ID | Severity | Area | Finding | Disposition |
|---|---|---|---|---|
| RT-P12-01 | P1 High | `sources/import.rs` | `dangling_policy: "reject"` bypassed on Neo4j/graph `ready` loop | **Fixed** — graph loop enforces `dangling_n > 0 && policy == "reject"` before `store(...)` |
| RT-P12-02 | P1 High | `sources/import.rs` | (a) multi-container import commits container A before container B rejects; (b) `relink()` ignores `dangling_policy: "reject"` | **(a) Documented** (per-container import unit); **(b) Fixed** — `relink()` checks policy and skips writing (`rejected_by_policy: true`, `relinked: 0`), pinned by `red_team_dangling_policy_reject_blocks_initial_import_and_relink` |
| RT-P12-03 | P1 High | `dbt.rs` | `dbt::export` silently dropped `crosswalks`, `class.parent`, `property_defs` constraints/metadata, `rel.cardinality`/`max_count`, and `extra` maps | **Fixed** — explicit `AIKOQL_EXTENSION` loss entries emitted; pinned by `red_team_dbt_export_disambiguates_three_collisions_and_reports_constraints` |
| RT-P12-04 | P1 High | `dbt.rs` | `dbt::export` emitted duplicate model names for 3+ collisions and did not sanitize `.` in physical names | **Fixed** — numeric suffix loop + identifier sanitization (`DBT_MODEL_NAME_DISAMBIGUATED`); pinned by `red_team_dbt_export_disambiguates_three_collisions_and_reports_constraints` |
| RT-P12-05 | P1 High | `dbt.rs` | `dbt::import` matched foreign entities by target PK column name (e.g. `id`) and allowed duplicate link names on one model | **Fixed** — removed `pk == ename` match and disambiguates/rejects duplicate link names; pinned by `red_team_dbt_import_does_not_match_generic_pk_and_disambiguates_links` |
| RT-P12-06 | P1 High | `tools/governance.rs` | `rename_class` missed `rules`, `constraints`, `dimensions[].levels`, `crosswalks`; silently overwrote colliding relationships; duplicated `alias_{from}` term IDs | **Fixed** — full reference rewrite, collision refusal, unique alias ID; pinned by `red_team_rename_class_refuses_rel_collision_and_overflow_rank` |
| RT-P12-07 | P1 High | `tools/governance.rs` | `upsert_*` dropped `extra`; `max_count`/`rank` truncated `u64`→`u32`; `set_identity` silently filtered non-strings to `[]` | **Fixed** — preserves `extra`, uses `u32::try_from`, rejects non-string identity entries; pinned by `red_team_rename_class_refuses_rel_collision_and_overflow_rank` |
| RT-P12-08 | P1 High | `sources/checks.rs` | `source_drift_preview` emitted false `ONT-MAP-001/002`/`ONT-REL-004` on truncated schemas and missed inbound `1:1` source uniqueness drift | **Fixed** — gates on `snapshot.truncated`/`fields_truncated` (`unknown: true`) and checks inbound `1:1` source uniqueness (`direction: "inbound"`); pinned by `red_team_drift_preview_respects_truncated_and_checks_inbound_one_to_one` |
| RT-P12-09 | P1 High | `sources/ontology.rs` | Explicit override in `merge_with_overrides` wiped existing `dangling_policy` and `extra` keys | **Fixed** — merges missing keys from existing entry; pinned by `red_team_explicit_override_preserves_dangling_policy_and_extra` |
| RT-P12-10 | P2 Medium | `sources/checks.rs` | `matching_rel` lookup preferred unscoped (`None`) rel over domain-scoped (`Some(class)`) rel | **Fixed** — uses `def.relationship(&l.name, Some(&m.class)).or_else(|| def.relationship(&l.name, None))` |
| RT-P12-11 | P2 Medium | `tools/governance.rs` | `migration_impact` dropped duplicate `(source, physical_type)` mappings | **Fixed** — keys identity/`allow_duplicates` diff by `(source, physical_type, class)` |
| RT-P12-12 | P2 Medium | `sources/ontology.rs` | Preview silently swallowed diff decode errors | **Fixed** — surfaces `diff_error` when decoding fails |
| RT-P12-13 | P2 Medium | `dbt.rs` | `dbt::export` compared `storage != "stored"` (default is `"materialized"`) and skipped `check_stored_ontology_budget` | **Fixed** — checks `"materialized"` and calls `check_stored_ontology_budget` before decoding |
| RT-P12-14 | P2 Medium | `ossie.rs` | `ossie::export` omitted `AIKOQL_EXTENSION` entries for `class.{domain,classification,sensitivity}` and `property.{classification,sensitivity}` | **Fixed** — emits `AIKOQL_EXTENSION` losses; pinned by `red_team_ossie_reports_class_and_property_governance_metadata` |
| RT-P12-15 | P2 Medium | `tools/governance.rs` | `ontology_edit` / `ontology_diff` previews skipped `sources::checks::check` | **Fixed** — runs read-only, caller-scoped `sources::checks::check` and folds errors into `valid` & `diagnostics` |

## Additional verified clean surfaces
- `authz.rs` / `api_rest.rs`: `source_drift_preview` is in `READ_TOOLS`, restricted to `["admin"]`, and in `is_admin_route`.
- `source_drift_preview` read-only & tenant isolation confirmed.
- `ontology_diff` / `ontology_edit` `preview: true` have no write side effects and enforce `reject_empty_tenant`.
- `ONT-REL-008` cycle detection is iterative DFS with a `visited` set.
- `opt_dangling_policy` strictly allow-lists `ignore | warn | reject | defer`.
