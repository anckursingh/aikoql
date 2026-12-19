# Red-team review — TASK-015 P1 provenance & storage surfaces

**Date:** 16 December 2026
**Scope:** PR #90 `feat/ontology-studio-integration` — the P1-3 per-row provenance
and P1-1 per-container storage-mode surfaces, reviewed adversarially (not just
by their own tests).

## What the red group tried

1. **Forge an unknown `provenance` value.** A caller sending `provenance: "rows"`
   (a typo) or `provenance: 7` should be refused loudly, not silently answered as
   "no per-row provenance" — a silent typo would look like a correct answer with
   the feature missing.
2. **Leak per-row provenance into raw mode.** `provenance: "row"` on a raw query
   must not add `source_mapping`/`source_row_id` to a raw surface that never had
   them.
3. **Guess a partial row id.** A composite identity `["cust_id", "region"]` where a
   row is missing `region` must not emit `source_row_id: "c1"` — a partial id is
   not a row id (it can collide). A `null` identity part must be treated as
   missing, not serialised as the literal `"null"`.
4. **Masked property leak.** A `source_row_id` is built from the declared identity
   columns only, so it cannot name a property the caller's policy hides: identity
   columns are the mapping's key, not an arbitrary property read.

## Findings

| ID | Severity | Finding | Disposition |
|---|---|---|---|
| RG-P13-01 | P1 | `tool_aikoql` silently ignored any `provenance` value other than `"row"`; a typo vanished without an error. | **Fixed** in `tools/query.rs`: `provenance` must be `"row"` when set; any other value (or a non-string) is refused. Test `red_team_provenance_unknown_value_is_refused`. |
| RG-P13-02 | P1 | A composite identity with a missing column emitted a **partial** `source_row_id` (e.g. `"c1"` for `["cust_id","region"]`), which is not a valid row id and can collide. | **Fixed** in `semantic_query.rs::object_row`: `source_row_id` is emitted only when every declared identity column is present and non-null; otherwise it is omitted. Test `red_team_per_row_composite_identity_omits_incomplete_rows`. |
| RG-P13-03 | P2 | `source_row_id` read the identity value via `value_to_json`, so a `null` identity part would have serialised as the literal `"null"`. | **Fixed** (same change as RG-P13-02): a null part omits the id. |
| RG-P13-04 | P2 | Per-row provenance leaking into raw mode. | **Not a flaw** — `object_row` gates on `Mode::Semantic`; pinned by `red_team_provenance_row_never_leaks_into_raw_mode`. |
| RG-P11-01 | P2 | Two mappings of one physical container declaring different `storage` modes are not rejected. | **Deferred** — this is ontology cross-field validation (P1-2 authoring/validation), not the storage surfacing slice; recorded here so it is not forgotten. |

## Verdict

Two real P1 flaws found and fixed RED-first, both now pinned by adversarial tests
that stay in the suite (`red_team_*` in `semantic_query_tests`). The remaining
P1-1 items (pushdown/federation execution, per-container `freshness` surfacing,
schema-drift/deleted-row/cap handling) and P1-2..P2 remain roadmap.
