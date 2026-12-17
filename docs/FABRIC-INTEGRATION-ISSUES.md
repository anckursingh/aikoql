# Fabric integration issues and priority fix brief

**Source:** `india-gov-data-fabric` re-test of PR #90 (`feat/ontology-studio-integration`,
head `26c85a1d`, base `origin/main` `22b5bc9d`). The PR #90 Windows debug binary was built
and probed with the fabric's expanded `cmd/aikoql-probe`; targeted kernel review/leakage
tests and a public LGD dataset smoke were also run.

**Fabric evidence:** `docs/evidence/aikoql-probe-pr90-26c85a1d.json` and
`docs/evidence/aikoql-probe-pr90-26c85a1d-payloads/` in
`india-gov-data-fabric` (`feat/generic-fabric-seam`, commit `d589849`).

**Probe totals on PR #90:** 15 pass, 0 fail, 1 gap, 3 note. Kernel
`ontology_review` + `ontology_governance_leakage` tests: 15/15 passed. Public LGD
districts smoke: 785 rows imported, governed query returned rows with ontology v1 and
preserved leading-zero keys.

**Verified working on PR #90 (no action needed):** ordinary semantic answers carry
`provenance` with `granularity: "row_set"` and mappings/joins; `ontology_export` returns
OSSIE document + loss report; `review_run` and conditional `review_proposal` are exposed
and validate input; `tools/list` returns 128 tools; review history/tenant isolation tests
pass.

## Fix request priority list

### P0-1 — AIKOQL-012: correct error-code classification

**Observed on `26c85a1d`:**

- Malformed `CREATE District { district_code: 33 }` returns the good diagnostic but
  wrongly prefixed:
  `[RATE_LIMITED] AIKOQL1010: unexpected character '{' ... Hint: write CREATE District ...`
- `filter_secrets` on a valid KOID that is not a document returns:
  `[INTERNAL] KO has neither sha256 (document) nor ir_json (direct knowledge) ...`

Both are client/argument/compile errors, not retryable rate limits or server faults.
Clients cannot branch safely: `RATE_LIMITED` causes retries, `INTERNAL` causes alerts.

**Expected:** parser/compile errors use `COMPILE_ERROR` (or validation code); unsupported
KO kinds in `filter_secrets` use `VALIDATION_ERROR`/`INVALID_ARGUMENT`; keep
`RATE_LIMITED` and `INTERNAL` for their real meanings.

**Relevant source:** `crates/services/api/mcp/src/error_codes.rs`,
`crates/services/api/mcp/src/tools/agent_knowledge.rs` (around the
`KO has neither sha256` error), parser/aikoql tool error mapping.

**Acceptance:** probe `create_bad` error no longer contains `[RATE_LIMITED]`; probe
`filter_secrets` no longer contains `[INTERNAL]`; existing error-code tests updated.

### P0-2 — AIKOQL-001: runtime source registration (`register_source`)

**Observed:** `tools/list` returns 128 tools but no `register_source`/`upsert_source`.
Sources remain a `[[sources]]` entry in server TOML requiring restart. Probe
`register_source` is the only remaining GAP.

**Impact:** fabric onboarding cannot add a dataset without an operator editing config and
restarting AIKOQL; the fabric currently records this as a blocking operator step.

**Expected minimal contract:** `register_source`/`upsert_source` accepting the same
source descriptor the TOML loader validates (name/kind/url_env/database/tenant/budgets),
idempotent on source name, writes the same structure and emits an audit event; optional
`list_sources`/`deregister_source` if consistent. Never store plaintext passwords in the
request—require an env/secret reference as today.

**Acceptance:** register a source over MCP, immediately call `discover_source` without
restart; duplicate registration is idempotent; invalid descriptor is refused; source
appears in audit/registry; fabric can drop its TOML-only operator step.

### P0-3 — restore Studio Fabric panel on the PR #90 baseline

**Observed:** PR #90 head does not contain `crates/services/api/mcp/src/fabric.rs` or the
Studio Applications/Fabric panel. Running `scripts/start-demo.ps1` with the PR #90 binary
fails at `GET /fabric/v1/catalog` with 404; the direct fabric API query works.

**Existing patch:** local AIKOQL branch `feat/studio-applications-fabric-panel` (commit
`bc8a6246`, `feat(studio): add an Applications menu and the fabric application`) adds
`fabric.rs`, `assets/studio/fabric.js`, Applications menu changes and
`docs/FABRIC-PANEL.md`. It is not on PR #90.

**Expected:** cherry-pick/reconcile that patch (or upstream equivalent) onto the PR #90
branch so `/fabric/*` relay and the Applications menu exist with session + CSRF + signed
per-user assertion, against the same `AIKOQL_FABRIC_URL`/`TOKEN`/`TENANT` contract.

**Acceptance:** `scripts/start-demo.ps1 -Fresh -StudioBin <PR90 binary>` passes both the
direct governed query and the `/fabric/v1/query` Studio-hosted query; catalog shows the
Studio user as verified; no CSP/auth regression.

### P1 — AIKOQL-006: sidecar-class merge proposal

**Observed:** discovery still proposes separate classes for identical
`IngestionMetadata`-style sidecars across sources; no merge proposal exists. Stewards
must merge by hand or use the source ontology preview.

**Expected:** proposal-only merge suggestion when classes have identical property sets
and name similarity above a documented threshold, with evidence; never auto-merge, never
publish without human approval (NDG §04 §4).

**Acceptance:** fixture with two identical sidecar classes yields a reviewable merge
proposal (not an automatic merge); approval/rollback path is auditable.

### P2 — AIKOQL-002: decide/document row-set vs per-row mapping identity

Row-set provenance (`provenance.granularity = "row_set"`) now works on ordinary answers
and is the accepted evidence for multi-source plans. Per-row mapping identity is still
absent; the fabric reports `PARTIAL (row-set)`, never fabricates per-row ids. Either
document row-set as the final contract or add an explicit per-row opt-in with tests.

### P2 — AIKOQL-007: general entity-resolution boundary

Code-list `identity_overlap/1` proposals work; fuzzy/general entity resolution remains out
of scope. Document this boundary clearly so applications do not overclaim it.

## Reproduction

```powershell
# In india-gov-data-fabric
go build -o aikoql-probe.exe ./cmd/aikoql-probe
.\aikoql-probe.exe -bin <built-pr90-aikoql.exe> -label pr90-26c85a1d `
  -out docs\evidence\aikoql-probe-pr90-26c85a1d.json

# In the PR #90 worktree
cargo test -p aikoql-kernel --test ontology_review --test ontology_governance_leakage
```

## Non-goals / coordination

- This document is the prioritized request; coder to implement P0-1/P0-2/P0-3 first.
- The fabric plan for public datasets and AWS/Hugging Face deployment assumes these
  fixes for a production pilot; workarounds are documented in
  `docs/product/PUBLIC-DATA-COMPETITIVE-DEPLOYMENT-PLAN.md` in the fabric repository.

