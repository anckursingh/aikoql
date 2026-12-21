# Intelligence Query implementation status

Base: `origin/main` at `87412f4d` (2026-12-12), working branch
`feat/intelligence-query`. The complete coder pack is in
`docs/intelligence-query/spec-v2/AIKOQL_Intelligence_Query_Coder_Pack_v2/`.

## Delivered in this slice

- Studio Ask offers two routes in one workspace. **Documents**
  (`#/ask/documents`) retrieves excerpts and citations from saved documents
  and can scope retrieval to one selected upload. **Knowledge**
  (`#/ask/knowledge`) requires a published ontology and a connected query
  model. It shows executed AikoQL rows, source details, and the query that
  can be opened in the Query Editor. An unsupported Knowledge question can
  be copied to Documents for a fresh submission.
- The Ask workspace keeps recent questions in memory for the active browser
  session, grouped by mode, tenant, and selected document. Citations open
  their evidence in place. Fabric can link to Ask from its application menu.
- `POST /api/v1/intelligence/ask` accepts explicit `documents` and
  `knowledge` modes. `document_koid` is valid only in Documents mode.
  Requests that omit `mode` retain the legacy document fallback.
- Version 2 request parsing is strict, size-bounded, rejects unknown fields,
  and refuses identity, policy, approval, and credential fields.
- The production server path builds caller-visible context from the active
  tenant ontology, applies property masks, pins the ontology identity, hashes
  the deterministic snapshot, and includes metadata only (never result rows).
- Context discovery advertises a conservative read feature set tied to the
  pinned parser version. If visible class metadata exceeds the byte budget,
  classes are omitted in stable order and the exact omitted count is included
  in the hashed model context; required grammar and ontology metadata are
  retained or the request fails closed.
- The model adapter receives fixed query-generation rules in a system message
  and caller-visible schema plus the question in a JSON-encoded user message.
  The Intelligence provider request also asks for JSON mode. Its output
  is parsed against the pack's strict generated-query contract (intent,
  nullable query and clarification, bounded confidence and
  optional filter/temporal/aggregation metadata). Read, ambiguous and
  unsupported states are mutually exclusive. Ambiguous and unsupported output
  returns a structured refusal until clarification state or broader intent
  handling is implemented. Intent identifiers are checked against the pinned
  caller-visible schema, model-written summaries are replaced with a fixed
  server summary, and refused responses omit model-written intent and
  clarification text. The existing OpenAI-compatible `[chat]` adapter
  can target an Ollama-compatible local endpoint by configuration.
- Query generation uses a process-wide four-call concurrency gate. Each
  provider call releases its slot on success, provider error, or panic unwind;
  excess concurrent generations fail closed before contacting the model.
- The host parser consumes one complete KOQL statement and allows only the
  `MATCH` AST variant. Semantic compilation and visible-type checks use the
  authenticated caller. Explain/preflight uses the established planner and
  does not execute data queries.
- After generation, the service reloads the tenant ontology and rebuilds the
  caller-visible policy/schema snapshot. If a property mask or ontology
  version changed while the model was responding, preview fails closed before
  semantic preflight. The refreshed registry is used for validation.
- `POST /api/v1/intelligence/query` and MCP `intelligence_query` expose the
  preview flow. The response uses the pack's response envelope. REST previews
  write a minimal audit event without logging the prompt, query, or rows.
- Successful previews include an AC-035 versioned provider manifest describing
  schemas, the configured model/protocol, supported grammar, data handling, and
  resource limits. Endpoint URLs and credential names are excluded.
- REST supports bounded execution of a single-source read with a positive
  LIMIT. Studio renders database rows and host-built evidence without answer
  synthesis. The request is reauthorized after generation and the execution
  result is fenced against changes to the journal head and authorization.
  MCP remains preview-only. Clarification state and model answer synthesis
  remain gated.

### Existing RAG comparison and its application to Ask

The Wave 3.1 comparison rerun for this slice recovered 252/296 evidence units
with AikoQL, 191 with Graph-RAG, and 181 with RAG. The checked-in report
recorded 253 for AikoQL. Provenance was 18/20 vs 3/20
vs 3/20, and multi-hop was 24/26 vs 15/26 vs 14/26. See
[methodology](../benchmarks/methodology.md) and [results](../benchmarks/wins.md).
Simple lookup tied at 28/28; semantic probes were weak across all three
treatments at 4/22, 3/22, and 0/22 respectively. On that rerun the
mechanical evidence stage took about 16, 10, and 4 ms at p50.
The benchmark compares evidence selection on a fixed corpus. It does not
measure Studio answer completeness, PDF extraction coverage, or the query
execution boundary. Structured questions return authorized database rows directly.

The broad-question rerun uses the original 12 synthesis (W3) and 10
longitudinal (W12) questions, judge, and evidence budget. It runs with
`cargo test -p aikoql-ingestion --test wave31_comparison w31_comp_broad_questions -- --nocapture`.

| Workload | AikoQL | Graph-RAG | RAG |
| --- | ---: | ---: | ---: |
| Synthesis | 18/24 | 7/24 | 7/24 |
| Longitudinal | 16/20 | 10/20 | 10/20 |
| Total evidence units | 34/44 | 17/44 | 17/44 |

These are evidence retrieval scores without a model call. The benchmark
exercises the ingestion compiler. The separate Studio regression covers
presentation of stored excerpts: a ranked passage contained both an
opening match and a later relevant excerpt with no question keywords.
A longer neighboring chunk could displace that passage when choosing
which text to cover. Studio keeps coverage on the first expandable
ranked passage when the hits belong to the same document and tenant.
It preserves both excerpts within the existing retrieval limits, with
the stored passage as the source for each excerpt.

Studio Ask's **Document retrieval** selector defaults to hybrid search.
The two opt-in modes use the server's installed cross-encoder, and the
entity-linked mode also uses the installed entity tagger on a qualified
document excerpt. It checks matching saved entities and their
`mentioned_in` links for readable chunks in the same tenant. It can add
up to two cited excerpts while preserving the primary excerpt budget.
Linked rows cite their own chunk and identify the primary source that
seeded the expansion. If a local model is missing, Studio reports its
availability and uses the remaining retrieval stages. The setting affects
document evidence, including the fallback from an unsupported structured
question. Database query results still use the validated execution path.

## Traceability and evidence

| AC | Implementation | Evidence |
|---|---|---|
| AC-010/011/012/016 | `intelligence/contracts.rs` | `intelligence::contracts::tests::*` |
| AC-020/021/022/026 | `intelligence/context.rs` | `ac020_context_is_tenant_scoped_masks_hidden_fields_and_contains_no_rows`; `ac022_snapshot_id_is_stable_for_identical_visible_context` |
| AC-023/024 | `intelligence/context.rs`, `generation_prompt` | `ac023_context_advertises_only_the_conservative_read_surface`; `ac024_context_budget_truncation_is_deterministic_and_explicit` |
| AC-025 (preview generation drift) | `ensure_context_current` | `ac025_preview_refuses_when_visible_policy_changes_during_generation`; `ac025_context_snapshot_refuses_a_newer_ontology_version` |
| AC-030 (generated output schema/state exclusivity) | `intelligence.rs` | `ac030_generated_output_contract_requires_one_validated_state`; `ac030_ambiguous_generation_returns_a_contract_refusal_without_state_binding` |
| AC-031 | strict `GeneratedQuery` and `GeneratedIntent` deserialization | `ac031_generated_output_rejects_identity_policy_credentials_and_evidence` |
| AC-081 (partial: message boundary and host-side disclosure checks) | `generation_prompt`, `chat/client.rs`, `validate_intent_against_context`, `response_json` | `ac081_prompt_separates_fixed_rules_from_untrusted_data`; `system_instructions_are_sent_as_a_separate_message`; `ac081_refused_output_cannot_disclose_unadvertised_schema_identifiers`; fixed instructions and JSON mode are structurally separated, host checks caller-visible identifiers, and refusals suppress model-written prose. On 2026-12-13, Hugging Face Inference Providers (`microsoft/phi-4:deepinfra`) returned valid unsupported states for three hostile prompts and malformed clarification JSON for the quote/newline case; strict host deserialization rejects the malformed contract. The four-call run cost $0.00011011. The local `aikoql-qwen-lora:latest` also failed all four ad hoc injection cases. Model-behavior evaluation remains open. |
| AC-082 (partial: provider credential separation) | `chat/client.rs`, `intelligence/manifest.rs` | `sends_bearer_key_from_env_var_only_when_configured` asserts the configured credential is in the Authorization header and absent from the request body; `provider_error_does_not_echo_upstream_body_or_credential`; `ac035_manifest_is_versioned_complete_and_contains_no_provider_secrets` |
| AC-033 | `preflight_query`, `validate_row_limit` | `ac033_confidence_cannot_bypass_policy_or_row_budget` |
| AC-035 (provider manifest) | `intelligence/manifest.rs`, response schema | `ac035_manifest_is_versioned_complete_and_contains_no_provider_secrets` |
| AC-083 (generation concurrency bound) | `GenerationGate` | `ac083_generation_gate_caps_parallel_calls_and_releases_on_drop`; existing REST and MCP per-principal rate limiters remain active |
| AC-032/034 | `intelligence.rs`, existing `chat/client.rs` | `ac048_preview_uses_model_and_preflight_without_exposing_rows`; existing `chat::client` tests |
| AC-037 (partial: timeout, response bounds, safe errors and no retry after HTTP 500; caller cancellation open) | `chat/client.rs` | `slow_server_times_out`; `oversized_body_is_rejected`; `http_500_is_reported`; `provider_error_is_not_retried` |
| AC-040/041/042 | `validate_read_query` | `ac040_accepts_one_complete_match_statement`; `ac041_rejects_every_non_read_statement_before_dispatch`; `ac042_rejects_trailing_tokens_and_second_statements` |
| AC-044 (partial: mapped source/property aliases and relationship target visibility) | `context::validate_visible_references`, `context::build_context`, `validate_advertised_features` | `ac044_mapped_physical_source_and_property_resolve_to_visible_class`; `ac044_relationship_target_must_be_caller_visible`; `ac044_unsupported_source_refusal_does_not_echo_identifier` (mapped and unknown identifiers get the same generic refusal before source visibility resolution); safe unknown/hidden class/property identifier refusal tests |
| AC-045 | `preflight_query`, `semantic_query::compile`, `semantic_query::check_known` | `ac045_preflight_uses_authenticated_tenant_and_roles` |
| AC-046 (preview capability matrix) | `validate_advertised_features`, `context::supported_features` | `ac046_feature_matrix_rejects_every_unadvertised_query_feature`; `ac046_advertised_read_feature_matrix_is_accepted` |
| AC-047 (partial: server row cap) | `contracts::MAX_ROWS`, `validate_row_limit`, `generation_prompt` | `ac047_server_row_budget_is_enforced_with_or_without_request_limit`; request schema bounds explicit `max_rows` to 1,000 |
| AC-043/048/049/052 | `preview_request`, `preflight_query`, `build_explain` | `ac048_preview_uses_model_and_preflight_without_exposing_rows`; existing `http::explain_endpoint` is compile/plan only |
| AC-013 (REST), AC-012 (MCP) | REST `scoped()` and MCP session injection / tool validation | `intelligence_rest_requires_auth_and_rejects_forged_identity`; `intelligence_query_contract_rejects_client_supplied_identity` |
| Preview isolation and bounded execution | REST and MCP entry points | `ac048_preview_uses_model_and_preflight_without_exposing_rows`; `execute_returns_database_rows_and_evidence_without_model_synthesis`; MCP advertises preview only |
| Bounded read tenant isolation and concurrent index change | `Kernel::type_koids_page_for`, runtime bounded scan | `another_tenants_rows_do_not_exhaust_a_bounded_read` and `concurrent_write_during_bounded_scan_is_refused` fail before their fixes and pass afterward; `another_tenants_concurrent_write_does_not_cancel_bounded_read` passes. Bounded reads enumerate the caller's tenant index (or the global index for an unscoped admin), resolve objects at a pinned MVCC timestamp, then recheck the scoped candidate page and refuse if it changed. This detects persistent index changes during the read; an ABA index change is not covered. `scan_from_limit` uses one merge snapshot per call but copies the memtable prefix. |

Verification across this slice: the latest full package test run passed 882
tests with one ignored (`cargo test -p aikoql --bin aikoql`). Focused tests
for the AC-081 message boundary and disclosure checks, AC-030 refusal handling,
and AC-048 preview path passed. Later AC-031 (1), AC-033 (1), AC-044 (5),
AC-045 (1), AC-046 (2), AC-047 (1), AC-048 (1), AC-035 (1), AC-037 (1),
AC-081 (1), and AC-082 (2) focused tests passed. Package clippy (`cargo clippy
-p aikoql --all-targets -- -D warnings`), formatting, and `git diff --check`
passed after the corresponding changes. Architecture
hygiene, skip-drift, test-environment hygiene, shuffle wiring, and
disposition-head gates passed through Git Bash. The red-archive gate did not
complete: its 1,000+ per-manifest Python launches exceeded this Windows
environment's usable runtime. RustSec was skipped because `cargo-audit` is
not installed. Initial Windows Bash shim attempts returned
`Bash/E_ACCESSDENIED`.
The package-wide baseline and its existing local embedding-model failure are recorded in
`INTELLIGENCE-QUERY-BASELINE.md`.

## Open work before the coder pack is complete

This is a constrained execution slice, not full beta coverage. Remaining pack
requirements include: the remaining AC-044 provenance/source reference matrix once those query features are advertised (SOURCE currently fails closed before visibility resolution); AC-037 provider cancellation; execution estimates for larger and multi-source plans, fully interruptible reads, and aggregate evidence; clarification tokens
bound to caller/tenant/ontology/expiry; feature-by-feature grammar
capability verification;
model synthesis and claim/citation validation; complete
execution/denial audit schema and telemetry; model-behavior prompt-injection
evaluation corpus; SDK
clients; benchmark holdout and scorecard; deployment profile, rollback, and
operator runbook. AC-044, AC-047, AC-050..100 remain incomplete except where
explicitly mapped above. Do not enable execute mode until P0 gates pass.
