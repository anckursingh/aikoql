# Intelligence Query implementation baseline

This document records the Phase 0 recon for the Intelligence Query coder pack
v2. The pinned base is `origin/main` at `87412f4d` (2026-12-12); implementation
work starts on `feat/intelligence-query`.

## Baseline environment and test status

- Rust: `rustc 1.99.0 (b940084d7 2026-09-28)`; Cargo: `1.99.0`.
- Python: `3.14.0` from the repository `.venv`.
- `cargo test -p aikoql-compiler`: passed (compiler unit, integration, and doc
  tests; includes full-input and AST coverage).
- `.venv/Scripts/python.exe -m pytest training/tests -q`: 385 passed, 29
  skipped, 1 failed under concurrent compilation. The failure was Hypothesis'
  `HealthCheck.too_slow` in
  `training/tests/test_splitter.py::test_assignment_depends_only_on_split_key_and_seed`
  after generating only three valid examples. The isolated rerun passed
  (`1 passed in 3.13s`), so the suite failure is consistent with transient
  machine load, not a reproducible assertion failure.
- `cargo test -p aikoql-mcp`: invalid Cargo package name (`aikoql-mcp` does not
  exist); the MCP package is `aikoql`. The corrected `cargo test -p aikoql`
  built and ran the package's unit and integration tests. The 846 unit tests
  reported 845 passed and 1 ignored. The integration suite reached
  `tests/embedding_model_switch.rs::switching_the_embedding_model_re_embeds_instead_of_mixing`,
  which failed both in the package run and when isolated: its premise check
  found 2/4 expected default-model retrievals (required >=3). The test's own
  comment says it requires an installed local embedding model; this is an
  existing model/retrieval baseline issue, not an Intelligence change. Other
  integration binaries completed before that failure were passing.
- After adding the read-only parser foundation, `cargo test -p aikoql --bin
  aikoql intelligence::tests` passed (3 tests). Its initial RED run failed to
  compile because `validate_read_query` did not exist, as intended.
- `cargo fmt --check`: passed after formatting.
- `cargo clippy -p aikoql --all-targets -- -D warnings`: passed; MSVC emitted
  its existing linker warning about `LIBCMT` while compiling tests.

## Parser and AST

- Public entry: `crates/compiler/src/parser/mod.rs::parse` constructs
  `parser::Parser` and calls `parse_statement`.
- `crates/compiler/src/parser/parser.rs::Parser::parse_statement` consumes one
  statement, optionally consumes one trailing semicolon, then rejects any
  non-EOF token. Its existing unit test
  `one_trailing_semicolon_is_allowed_but_a_second_statement_is_not` covers a
  trailing semicolon, whitespace, a second statement, and a repeated
  semicolon. `nonsense_after_the_statement_is_an_error` and
  `a_clause_written_after_return_is_an_error_not_a_dropped_filter` cover
  malformed suffixes.
- The current exhaustive `ast::Statement` variants are `Match`, `Create`,
  `Update`, `Delete`, and `Ingest` in
  `crates/compiler/src/parser/ast.rs`. Intelligence v1 must accept only
  `Match`; every other and any future variant must fail closed before runtime
  dispatch.

## Authenticated context and semantic execution

- REST request identity is injected in
  `crates/services/api/mcp/src/api_rest.rs::with_principal`: subject and roles
  come from the validated session, and tenant comes from the earlier tenant
  gate. The caller body cannot choose those values on this route.
- MCP has per-session identity in `session::McpSession` (agent ID, tenant,
  roles and transport trust mode); the dispatcher is the place to bind that
  identity to the Intelligence request. Stdio identity remains caller supplied
  by design; TCP identity is token bound.
- `tools::query::semantic_answer` builds the query through
  `semantic_query::compile` and executes via `semantic_query::run`. Compile
  receives the same `Subject` name, roles and tenant and looks up the tenant's
  ontology through `http::registry_for`. Unknown stored types can take the
  compiler's scoped fallback, so an Intelligence layer must separately
  enforce visible ontology references rather than assume every successful
  compile is a semantic resolution.
- `tools::query::tool_aikoql` parses first but directly dispatches
  `Statement::Create` to `Kernel::remember`; it also handles writes outside
  the read path. It is not a safe generic Intelligence execution endpoint.
- `semantic_query::run` calls `Interpreter::execute` for each semantic plan.
  Use this existing execution machinery only after Intelligence's read-only
  gate and repeat authorization at the execution boundary.

## Explain, provenance, ontology and cancellation

- `http::explain_endpoint` calls semantic compile and physical planning; it
  does not invoke `Interpreter::execute`. Optional cost explain reads
  optimizer statistics and is separately admin gated in its route. Preview
  still needs an execution sentinel test at the Intelligence boundary.
- Object rows made by `semantic_query::object_row` include `koid`,
  `type_name`, `version`, tenant when applicable, projected properties, and
  extensions when requested. Joined rows remove extensions; grouped results
  are property-only; scored/traversal rows have different metadata shapes.
  Evidence construction must preserve the actual supported provenance for
  each result kind and cannot assume all rows are objects.
- `semantic_query::explain` includes the ontology KOID/version and semantic
  version when available. `http::active_ontology_for` resolves the active
  ontology record within a tenant scope. This is the current snapshot pin;
  no separate Intelligence context snapshot exists yet.
- MCP transport has `transport::run_with_timeout` and a runtime
  `CancellationToken`, but its documented synchronous interpreter cannot be
  force-stopped mid-query. This is a timeout/backstop, not proof of cooperative
  cancellation through `semantic_query::run`.
- No query-purpose or policy-snapshot parameter is currently propagated by
  `Subject` or `semantic_query::compile`; these must be designed explicitly
  before claiming AC-014/AC-022 completeness.

## Initial placement decision

Start with a service-local `crates/services/api/mcp/src/intelligence/` module
for the first server-owned vertical slice. It can call the existing private
semantic query and session boundaries without introducing a compiler/runtime
dependency on Intelligence or duplicating the query engine. Keep its types and
interfaces transport-neutral so a standalone service crate can be considered
when another Rust surface consumes the stable API. This is a provisional
placement decision, to be revisited after the first integration boundary is
tested.

## Next implementation gates

1. Track the reproducible embedding-model-switch baseline issue separately;
   do not weaken its retrieval gate as part of Intelligence work.
2. Add versioned strict request/response contracts and conformance fixtures
   (AC-010..016).
3. Add the Intelligence read-only parse/AST allowlist with negative tests for
   every current statement variant and for suffix/second-statement inputs
   (AC-040..045).
4. Implement authenticated context and a tenant-filtered, immutable ontology
   snapshot before connecting a model (AC-020..026).

No model invocation or provider selection is needed for Phase 0 or the
contract/read-only safety foundation. When a model-backed milestone begins,
start with a mock provider and use the user's local Ollama or approved
Hugging Face Pro account according to the provider-policy decision.

## Current slice boundary

The parser/AST allowlist lives in
`crates/services/api/mcp/src/intelligence.rs::validate_read_query` and is
covered by AC-040..042 unit tests. It is deliberately not yet exposed as an
endpoint or wired into the existing write-capable `tool_aikoql`; the current
generic KOQL surface keeps its established behavior. The `intelligence` module
is marked for dead-code lint until the dedicated Intelligence endpoint is
added. This slice establishes a tested safety primitive, not a user-facing
preview feature.
