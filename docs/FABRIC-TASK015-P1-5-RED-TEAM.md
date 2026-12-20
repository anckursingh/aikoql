# Red-team review — TASK-015 P1-5 policy, scope, roles, and tenant integration

**Date:** 19 December 2026
**Scope:** PR #90 `feat/ontology-studio-integration` + `india-gov-data-fabric` —
blind adversarial audit of P1-5.
**Auditor:** independent blind red-team agent (zero prior feature context).

## Findings and Dispositions

| ID | Severity | Finding | Disposition |
|---|---|---|---|
| RT-P15-01 | P0 | Unmapped physical-type `JOIN` bypassed `verifyScopePayload` (`joined: []` while `IrOp::Join` executed). | **Fixed** in `india-gov-data-fabric/internal/api/scope.go`: decodes `join` and fails closed with `errScopeUnprovable` when `p.Join != nil && len(p.Joined) == 0`. Test: `TestVerifyScopePayloadChecksTraverses/unmapped_physical_JOIN_fails_closed_(RT-P15-01)`. |
| RT-P15-02 | P0 | Untyped wildcard `TRAVERSE` (`rel_type: None`) or unknown/rangeless relationship (`range: None`) silently passed `verifyScopePayload`. | **Fixed** in `crates/compiler/src/resolve.rs` (emits `TraverseUsed { rel_type: "*", targets: [] }`) and `india-gov-data-fabric/internal/api/scope.go` (fails closed whenever `len(tr.Targets) == 0`). Test: `TestVerifyScopePayloadChecksTraverses/untyped_wildcard_traverse_fails_closed_(RT-P15-02)`. |
| RT-P15-03 | P1 | `http::registry_for(Some("tenant-b"))` falls back to global `current_ontology()` when Tenant B has no ontology, leaking global metadata in `query_plan`. | **Fixed for `tool_query_plan`** via `http::registry_for_strict` + `semantic_query::compile_with_registry`. Legacy `http::registry_for` fallback is intentionally preserved for existing M5 contract test `a_tenant_without_its_own_ontology_names_the_global_one` (`semantic_query_tests`) / `tests.rs:1642`. |
| RT-P15-04 | P1 | `ImportSink::put` skipped updating `security.acl` and `security.classification` when properties and relationships were unchanged. | **Fixed** in `crates/services/api/mcp/src/imports.rs` (compares `security.acl` and `security.classification`). Test: `p15_reader_reads_imported_rows_and_classification_updates_on_reimport`. |
| RT-P15-05 | P2 | `oidc.rs::map_roles` maps any non-`"admin"` claim (including `"reader"`) to `"viewer"`. | **Documented benign**: both roles are read-only in `authz::is_read_only_role`, so least-privilege enforcement holds; `"reader"` label is simply normalized to `"viewer"` after SSO. |
| RT-P15-06 | P2 | `opt_nonempty_text` allowed arbitrary-length strings and control characters in `domain`, `classification`, `sensitivity`, `authority`. | **Fixed** in `crates/kernel/src/knowledge/ontology.rs` (rejects `>128` chars and control chars). Test: `policy_metadata_round_trips_and_omits_when_absent`. |
| RT-P15-07 | P2 | `query.go::accessRequest` suppressed `"domain_scope"` in `decision.Unenforced` whenever `s.Auth != nil`, even if the custom authorizer only reads `req.DomainID`. | **Fixed** in `india-gov-data-fabric/internal/api/query.go`: suppresses `"domain_scope"` only when `s.Auth` is `*policy.PDP`. |
| RT-P15-08 | P2 | `pdp.go` silently unioned conflicting `req.DomainID` and `req.DomainIDs` (`DomainID: "dom-a"`, `DomainIDs: ["dom-b"]`). | **Fixed** in `india-gov-data-fabric/internal/policy/pdp.go` (denies conflicting `DomainID`/`DomainIDs` and clears `d.DomainID` when `len(domains) > 1`). Test: `TestPDPMultiDomainEvaluation/denies_conflicting_DomainID_and_DomainIDs_(RT-P15-08)`. |

## Verification

- `docs/evidence/p15-redteam-tests.log`: `policy_metadata` 1/1, `authz::tests` 4/4, `sources::import::tests` 51/51, `sources::resolve::tests` passed, `semantic_query` 38/38, `describe_class` 3/3, `ontology_context` 7/7, `the_tenant_gate` 1/1, `cargo build -p aikoql --bin aikoql` exit 0.
- `go test ./...` (`india-gov-data-fabric`): all packages passed.
- Live NYC 360 showcase (`india-gov-data-fabric/docs/evidence/multi-db-nyc360-20261219-p15.md` / `.json`): **30 passed, 0 failed**.
