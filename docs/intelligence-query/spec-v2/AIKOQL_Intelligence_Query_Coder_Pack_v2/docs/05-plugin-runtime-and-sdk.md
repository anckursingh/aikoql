# 05 — Plugin runtime and SDK

## Distinguish three things

- **Plugin capability:** versioned business function such as query generation or answer synthesis.
- **Provider adapter:** transport/runtime for a model endpoint or local inference process.
- **Model artifact:** optional deployable model with checksum/signature and evaluation profile.

Do not conflate these into one plugin type.

## Initial capabilities

1. `aikoql.query.generate` — question + policy-filtered context + grammar/features → candidate KOQL, intent and clarification/refusal.
2. `aikoql.answer.synthesize` — question + actual result/evidence envelope → answer claims referencing supplied evidence IDs.

They may use the same provider initially but require separate schemas, prompt boundaries, capability permissions and audit events.

## Host lifecycle (proposed interface; align to Rust async conventions)

```text
describe() -> PluginManifest
health() -> HealthStatus
validate_input(input, constrained_context) -> ValidationResult
execute(input, constrained_context, cancellation) -> PluginResult
explain(result) -> DiagnosticExplanation
evaluate(dataset, config) -> EvaluationReport
shutdown() -> Result
```

Only methods needed for v1 should be implemented. Do not build an elaborate generic plugin framework before the first vertical slice proves the abstraction.

## Manifest

Required metadata: `plugin_id`, semantic version, capability, input/output schema IDs, provider/runtime, model identifier, supported languages, KOQL grammar versions, data handling classification, resource limits, security profile, evaluation profile and artifact digest where applicable. Never include API keys, bearer tokens or secret environment values.

## Provider adapter

Responsibilities: authenticated transport using host-managed secrets, structured output mode, timeout/deadline, cancellation, bounded retry for transient transport errors, token/cost reporting, health and safe error mapping. It must not parse/compile KOQL, resolve ontology terms, authorise, execute or create evidence.

Supported deployment modes can include remote API, private endpoint, local process/Ollama-compatible runtime and ONNX for task-specific models. Do not require all models to use ONNX. Provider choice must be deployment-policy-controlled; clients/models cannot silently switch to an unapproved endpoint.

## Immutable execution context

Host supplies read-only context: `request_id`, `trace_id`, principal reference, tenant reference, roles, purpose reference, policy snapshot, ontology version, context snapshot/hash, classification ceiling, deadline, token budget, allowed grammar/features and locale/time zone. Plugin output cannot mutate any of these values.

## Rust interface guidance

A trait can expose manifest, health, input validation, async execution and shutdown. Use cancellation tokens and typed errors. Do not expose `Kernel`, raw storage handles, connection pools, secret vaults, policy mutation APIs or unrestricted network/filesystem handles. Prefer capability-scoped interfaces over passing application state.

## Error taxonomy

`INVALID_INPUT`, `UNSUPPORTED_CAPABILITY`, `PROVIDER_UNAVAILABLE`, `PROVIDER_TIMEOUT`, `RATE_LIMITED`, `OUTPUT_SCHEMA_INVALID`, `MODEL_REFUSAL`, `CONTEXT_TOO_LARGE`, `CANCELLED`, `RESOURCE_LIMIT`, `INTERNAL_PLUGIN_ERROR`.

## SDK rules

Rust service API is authoritative. MCP and SDKs are thin transport clients with identical semantics. Python, Go, TypeScript and Java clients must not reimplement policy or query validation. Release SDK methods only after endpoint and schema contracts are stable. Keep `training` as the offline Python training/evaluation package; it is not the production Python SDK.
