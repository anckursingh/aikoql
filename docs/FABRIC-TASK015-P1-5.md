# TASK-015 P1-5 milestone — policy, scope, least-privilege roles, and tenant integration

**Date:** 19 December 2026
**Branch:** `feat/ontology-studio-integration` (PR #90)
**Scope:** closes P1-5 across AIKOQL and fabric while keeping AIKOQL Core
vocabulary-neutral (ADR-0009 — generic `domain`, `classification`, `sensitivity`,
`authority`; never NDG/CAT vocabulary).

## What changed

### AIKOQL (`e:\aikoql-pr90`)
- **Vocabulary-neutral policy metadata** (`crates/kernel/src/knowledge/ontology.rs`):
  - Added optional `domain`, `classification`, `sensitivity` to `ClassDef`;
    `classification`, `sensitivity` to `PropertyDef`; and `domain`,
    `classification`, `sensitivity`, `authority` to `MappingEntry`.
  - Omitted on encode when `None` (byte-compatible); strict decode via
    `opt_nonempty_text` (rejects non-strings, blank/whitespace, `>128` chars,
    and control characters).
- **Complete `explain()` / `query_plan` scope proof**
  (`crates/compiler/src/resolve.rs`, `crates/services/api/mcp/src/semantic_query.rs`):
  - `MappingUsed` inherits `domain`/`classification`/`sensitivity`/`authority`.
  - `TraverseUsed` resolves `TRAVERSE` hops (including untyped wildcard `*` and
    depth > 1 BFS) so scope-proving callers can inspect or fail closed on every
    reachable target.
  - `SemanticPlan.properties` collects sorted unique canonical referenced /
    projected properties (or all class properties on `RETURN *`).
  - `explain()` emits `join` (`kind`, `on_left`, `on_right`), `traverses`,
    `properties`, and an aggregated top-level `scope` block (`sources`,
    `physical_types`, `classes`, `properties`, `domains`, `classifications`,
    `sensitivities`).
  - Added `compile_with_registry` + `http::registry_for_strict` so
    `tool_query_plan` never falls back to the global ontology for a tenant
    without one.
- **Least-privilege reads (`reader`/`viewer`) & policy enforcement**:
  - `sources/import.rs`: stamps tenant-confined `AclEntry { principal: "*",
    Action::Read, Effect::Allow }` and effective `security.classification`
    (mapping overrides class) on imported rows.
  - `imports.rs`: `ImportSink::put` now compares `security.acl` and
    `security.classification` so ACL/classification changes land on re-import.
  - `sources/resolve.rs`: `make_ko()` adds the tenant-confined read ACL;
    `tool_entity_claims` runs as the caller's actual subject/roles so `Deny` and
    `PropertyMask` policies are enforced instead of bypassed by internal admin.
  - `authz.rs`: `is_read_only_role` covers both `"viewer"` and `"reader"`, and
    `entity_resolve` is restricted to `["admin"]` (matching REST).
  - `api_rest.rs`: `validate_roles` accepts `"reader"`, and `tenant_gate`
    refuses omitted `tenant` for `TenantAccess::Only(ts)` with `!ts.is_empty()`
    outside `/api/v1/tenants`, `/api/v1/openapi.json`, and `/api/v1/abi-version`.
- **Agent-tool surfacing** (`crates/services/api/mcp/src/tools/agent_knowledge.rs`):
  - `tool_query_plan` executes with the caller's actual subject/roles and
    `registry_for_strict`.
  - `describe_class` surfaces `domain`, `classification`, `sensitivity`,
    `authority`, and `asserts`.
  - `ontology_context` adds `policy_metadata` (`domains`, `classifications`,
    `sensitivities`).

### Fabric (`e:\india-gov-data-fabric`)
- `internal/policy/request.go` & `pdp.go`: added multi-domain `DomainIDs`,
  validating every domain is registered, `ACTIVE`, and owned by the caller's
  org (or accessed by an administrator), and rejecting conflicting
  `DomainID`/`DomainIDs`.
- `internal/api/query.go`: populates `DomainIDs` and keeps `"domain_scope"` in
  `decision.Unenforced` whenever `len(domainIDs) > 1` and `s.Auth` is not
  `*policy.PDP`.
- `internal/api/scope.go`: decodes `join` and `traverses` and fails closed with
  `errScopeUnprovable` on unmapped physical `JOIN`s or any `TRAVERSE` with
  empty `targets`.
- `scripts/showcase-multi-db-nyc360.ps1`: added live check
  `aikoql_query_plan_scope_and_properties`.

## Evidence

- Rust test & build log: `docs/evidence/p15-redteam-tests.log`
  - `aikoql-kernel --lib policy_metadata`: **1/1 passed**
  - `authz::tests`: **4/4 passed**
  - `sources::import::tests`: **51/51 passed**
  - `sources::resolve::tests`: **passed**
  - `semantic_query`: **38/38 passed**
  - `describe_class`: **3/3 passed**
  - `ontology_context`: **7/7 passed**
  - `the_tenant_gate`: **1/1 passed**
  - `cargo build -p aikoql --bin aikoql`: **exit 0**
- Fabric Go test suite (`go test ./...`): **all packages passed** (including
  `TestPDPMultiDomainEvaluation` and `TestVerifyScopePayloadChecksTraverses`).
- Live four-database NYC 360 showcase against rebuilt `aikoql.exe` and
  PostgreSQL `127.0.0.1:55400`:
  `india-gov-data-fabric/docs/evidence/multi-db-nyc360-20261219-p15.md` /
  `.json` — **30 passed, 0 failed**.
