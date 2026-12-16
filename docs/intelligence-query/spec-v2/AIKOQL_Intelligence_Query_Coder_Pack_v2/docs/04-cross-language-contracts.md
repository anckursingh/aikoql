# 04 — Cross-language API and contract specification

## Contract principles

1. One canonical, versioned contract is shared by Rust service, MCP, Python/Go/TypeScript/Java SDKs and model plugins.
2. Identity, tenant, roles, purpose, policy snapshot and credentials are prohibited from client request and model-generated payloads. They are injected by trusted server middleware.
3. Schema validation is strict: reject unknown fields unless a versioned extension mechanism explicitly allows them; reject missing required fields, invalid enums, oversized strings/arrays and inconsistent cross-field states.
4. JSON Schema is the language-neutral contract. Rust/Python types are generated or tested for conformance; hand-maintained divergence is prohibited.
5. The v1 schemas copied into `schemas/` are a starting point only. Update them to this document, assign a new schema version, and add positive/negative fixtures before implementation.

## Endpoint and MCP

- HTTP: `POST /api/v1/intelligence/query`
- MCP: `intelligence_query`
- SDK conceptual method: `client.intelligence.query(request)`
- Authentication is supplied by the existing authenticated transport/session; never trust identity fields in the JSON body.

## Request v1

Required:
- `schema_version`: contract version string.
- `question`: non-empty UTF-8 string, bounded length.
- `mode`: `preview` or `execute`.

Optional bounded fields:
- `conversation_ref`: opaque server-issued conversation reference.
- `locale`, `time_zone`.
- `max_rows`: positive integer capped by server policy.
- `include_query`, `include_explain`.
- `response_format`: supported structured format enum.
- `clarification_answers`: bounded key/value map tied to the current clarification token.
- `client_request_id`: caller-generated idempotency/correlation value, not an identity claim.

Forbidden request fields include `principal`, `subject`, `tenant`, `roles`, `purpose`, `policy`, `approval`, `source_credentials`, `auth_context`, `system_prompt`, `model_override` unless the latter is explicitly allowlisted by deployment policy. Unknown fields fail closed.

## Response v1

Required fields:
- `schema_version`, `request_id`, `status`, `intent`, `validation`, `warnings`, `timing`.
- `status`: `preview_ready`, `completed`, `clarification_required`, `refused`, `failed`.

Conditional sections:
- `generated_query`: present when generation succeeded and disclosure is permitted.
- `explain`: preview/explain reference; never a data result.
- `execution`: only for execute mode after authorised execution.
- `evidence`: host-built evidence envelope, not model-authored.
- `answer`: claims and citations; only present when synthesis was attempted.
- `clarification`: question/options/token when clarification is required.
- `error`: stable machine-readable code and safe message; no hidden schema or cross-tenant details.
- `model`: provider/model/plugin/prompt version metadata, excluding secrets.

## GeneratedQuery

Must include:
- `query`: one KOQL source string or null when clarifying/refusing.
- `intent`: summary, operation (`read` only), entities, properties, relationships, filters, aggregation and temporal intent where applicable.
- `semantic_references`: typed references to visible ontology terms.
- `clarification`: null or structured clarification.
- `unsupported_reason`: null or safe capability code.
- `diagnostic_confidence`: optional diagnostic only; cannot bypass validation.

The model must not emit a physical plan, SQL, source credentials, caller identity, tenant, roles, policy decision, approval or evidence IDs.

## Validation result

Include `valid`, `read_only`, parser/grammar version, ontology version, context snapshot ID/hash, resolved semantic references, warnings, resource estimate/budget decision and explain reference. Do not expose hidden ontology names in errors.

## Evidence and claims

Evidence items are created by the host from actual results/provenance. Fields where supported: `evidence_id`, `koid`, `version`, canonical class/properties, `source_ref`, `provenance_ref`, `valid_time`, `epistemic_status`, `ontology_version`, `execution_trace_ref`, plus aggregate-result descriptor when applicable.

Each answer claim contains `claim_id`, `statement`, `evidence_ids`, and `support_type`. Every evidence ID must exist in the response envelope and be permitted for the caller. The host validates citation existence and support; the model's `grounded` boolean is informational only.

## Clarification contract

A clarification response includes `question`, `reason_code`, optional options derived only from visible schema, and an opaque short-lived `clarification_token` bound to request/principal/tenant/ontology snapshot. A token cannot change caller authority and expires on context/policy drift.

## Error taxonomy

Stable codes should distinguish invalid request, unsupported feature, clarification required, model refusal, provider unavailable/timeout/rate-limited, malformed model output, parse failure, semantic resolution failure, policy denial, resource budget exceeded, ontology drift, execution failure, evidence invalid, citation invalid, cancelled and internal error. Safe public messages must not reveal hidden resources.

## Compatibility tests

For every schema version: valid examples accepted in all language bindings; invalid/unknown/oversized/cross-field examples rejected identically; canonical serialisation stable; additive optional fields remain backward compatible; breaking changes require a major version and explicit negotiation.
