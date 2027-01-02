//! Extracted verbatim from server.rs (PRR-7). No behavior changes.

use crate::audit::*;
use crate::authz::*;
use crate::session::*;
use crate::tools::*;
use crate::{error_codes, json, Kernel, J};

use crate::protocol::*;

/// AG-01: the core profile — the tools every agent sees first.
pub(crate) const CORE_TOOLS: &[&str] = &[
    "session_init",
    "remember",
    "get",
    "recall",
    "relate",
    "traverse",
    "forget",
    "trace",
    "find_conflicts",
    "resolve_conflict",
    "aikoql",
    "health",
];

/// AG-01: the rest of the surface by group — `tools_more {group}` lists and
/// enables one. Every tool outside CORE_TOOLS is in exactly one group.
pub(crate) const TOOL_GROUPS: &[(&str, &str, &[&str])] = &[
    ("knowledge", "more writes and reads: derive, observe, evolve, explain, provenance, batch, decide, idempotent get, conversation summaries", &[
        "summarize_conversation", "evolve", "derive", "observe", "get_by_idem", "explain", "provenance", "batch", "decide", "intelligence_query",
        "find_similar",
    ]),
    ("epistemic", "authority, verification, contradiction, supersession, merge/split, invalidation, reasoning", &[
        "assert_knowledge", "verify_knowledge", "contradict", "supersede", "merge", "split_entity", "invalidate",
        "resolve_conflict_by_authority", "verify", "prove", "find_stale", "reason", "infer", "predict",
    ]),
    ("memory", "the agent memory directory, experiences, compiled context", &[
        "memory_search", "memory_store", "memory_update", "memory_delete", "record_experience", "find_experiences", "append_memory_evidence", "search_memory_evidence", "walk_memory_context", "assess_memory_evidence",
        "agent_memory", "compile_context", "remember_facts",
    ]),
    ("ingestion", "documents, connectors, schema and ontology discovery, secret filtering", &[
        "document_ingest", "document_list", "document_status", "document_compile", "document_commit", "document_uncommit", "document_objects", "reconcile", "connector_bridge",
        "filter_secrets", "discover_schema", "discover_ontology", "validate_ontology", "metric_query", "metric_answerable", "record_discovery_run", "discover_source", "source_profiles",
        "ontology_history", "ontology_diff", "ontology_edit", "source_drift_preview", "ontology_export", "ontology_import", "ontology_adopt_import_batch", "certification_status", "certify_element", "review_proposal", "review_run", "adopt_term", "rollback_ontology", "ontology_context", "entity_resolve", "entity_claims", "entity_related_docs", "ontology_search", "describe_class", "relationship_path", "query_plan", "capability_manifest",
        "source_list", "source_register", "register_source", "source_update", "source_remove",
    ]),
    ("engineering", "the engineering knowledge compiler: components, decisions, requirements, change validation", &[
        "explain_component", "explain_decision", "trace_requirement", "validate_change", "propose_update",
    ]),
    ("eval", "recall, staleness and contradiction evaluation, benchmarks", &[
        "eval_recall", "eval_staleness", "eval_contradictions", "deploy_benchmark", "list_benchmarks",
    ]),
    ("txn", "multi-operation knowledge transactions", &["txn_begin", "txn_stage", "txn_commit", "txn_rollback"]),
    ("coordination", "task claiming, leases and handoffs between agents (AG-41)", &["claim_task", "release_task", "handoff_task"]),
    ("compliance", "audit, compliance and evidence-pack reports", &["audit_report", "compliance_report", "evidence_pack"]),
    ("admin", "backups, storage, indexes, schemas, metrics, jobs", &[
        "backup", "restore", "list_backups", "verify_backup", "storage_stats", "storage_compact", "storage_checkpoint", "purge_status", "memory_lexical_backfill",
        "index_create", "constraint_diagnostics", "register_schema", "metrics", "job_status", "approve_job", "abi_version",
    ]),
    ("programs", "deployable programs, policies, workflows, triggers, agents, connectors, views, reports", &[
        "deploy_program", "execute_program", "list_programs", "program_cache_stats", "deploy_policy",
        "evaluate_policies", "deploy_workflow", "execute_workflow", "deploy_trigger", "check_triggers",
        "add_dependency", "deploy_agent", "list_agents", "execute_agent", "deploy_connector", "list_connectors",
        "deploy_view", "list_views", "deploy_report", "list_reports",
    ]),
];

/// AG-01: set once at serve start from `--tool-profile` (unset = full).
pub(crate) static CORE_PROFILE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
/// The `code` profile: a coding agent that only looks code up. Every tool definition is paid for on every
/// turn, so this lists four (about 600 tokens) where the full surface is 126 (about 17,500).
pub(crate) static CODING_TOOLS: std::sync::OnceLock<&'static [&'static str]> =
    std::sync::OnceLock::new();

pub(crate) const CODE_TOOLS: &[&str] =
    &["compile_context", "memory_search", "memory_store", "health"];

pub(crate) const CODE_MEMORY_TOOLS: &[&str] = &[
    "compile_context",
    "recall",
    "agent_memory",
    "memory_store",
    "memory_update",
    "get",
    "health",
];

/// Lean cross-agent handoff profile: `code-memory` plus task claiming/handoff
/// and conflict inspection without loading the full 126-tool surface.
pub(crate) const HANDOFF_TOOLS: &[&str] = &[
    "compile_context",
    "recall",
    "agent_memory",
    "memory_store",
    "memory_update",
    "get",
    "health",
    "claim_task",
    "release_task",
    "handoff_task",
    "find_conflicts",
];

/// What an agent sees about the lookup. The general description ("from a knowledge document ... (MRFC-0070-A6)") never says it
/// finds code, and a connected agent never reached for it (0 of 24 runs); this says what it is for.
const CODE_LOOKUP_DESCRIPTION: &str = "Find where something is implemented in this project's code. Describe the problem in the words the code would use; \
returns a ranked map of the functions, classes and files it concerns (names and paths with a short note, not code). Use it before \
searching the files, then open only what it names. If the function you expect is missing, ask again with different words.";

/// AG-04: outputSchema for the core tools. The three stable-object shapes
/// get real schemas; the rest of the core surface declares the honest
/// `{"type": "object"}` (their result shape varies with the arguments).
/// None for tools outside the core surface.
pub(crate) fn output_schema(name: &str) -> Option<J> {
    if !CORE_TOOLS.contains(&name) {
        return None;
    }
    let json_schema = match name {
        "remember" => json!({"type": "object", "properties": {
            "koid": {"type": "string"}, "version": {"type": "integer"},
            "commit_ts": {"type": "integer"}, "state": {"type": "string"}
        }, "required": ["koid", "version"]}),
        "get" => json!({"type": "object", "properties": {
            "koid": {"type": "string"}
        }, "required": ["koid"]}),
        "recall" => json!({"type": "object", "required": ["items", "truncated"],
        "properties": {
            "query": {"type": "string"}, "format": {"enum": ["compact", "handoff", "references"]},
            "handoff": {"type": "string"}, "conflict_evidence_incomplete": {"const": true},
            "semantic": {"type": "boolean"}, "candidate_limit_reached": {"const": true},
            "items": {"type": "array"}, "truncated": {"type": "boolean"}
        },
        "anyOf": [{"required": ["query"]}, {"required": ["format"]}],
        "if": {"required": ["excerpt_policy"]},
        "then": {"required": ["format", "fence", "citations", "tokens_used", "token_budget"],
           "properties": {
             "excerpt_policy": {"const": "evidence"}, "format": {"enum": ["compact", "handoff"]},
             "fence": {"type": "object"},
             "citations": {"type": "string"}
           }
        }}),
        _ => json!({"type": "object"}),
    };
    // These output schemas require fields from legacy JSON. The TOON opt-in
    // returns only transport metadata in structuredContent.
    Some(if matches!(name, "get" | "recall") {
        json!({"type": "object", "anyOf": [json_schema, {
            "additionalProperties": false,
            "properties": {
                "output_format": {"enum": ["json", "toon"]},
                "fence": {
                    "type": "object",
                    "properties": {
                        "open": {"type": "string"}, "close": {"type": "string"}, "nonce": {"type": "string"}
                    },
                    "required": ["open", "close", "nonce"]
                },
                "fallback_reason": {"enum": ["size_limit", "fidelity"]}
            },
            "required": ["output_format", "fence"],
            "if": {"properties": {"output_format": {"const": "json"}}},
            "then": {"required": ["fallback_reason"]},
            "else": {"not": {"required": ["fallback_reason"]}}
        }]})
    } else {
        json_schema
    })
}

pub(crate) fn core_profile() -> bool {
    CORE_PROFILE.get().copied().unwrap_or(false)
}

/// tools/list for this session: everything under the full profile; under
/// core, CORE_TOOLS + the session's enabled groups + tools_more.
pub(crate) fn tools_list_for(session: &McpSession) -> J {
    let mut all = tools_list();
    if let Some(names) = CODING_TOOLS.get() {
        let tools: Vec<J> = std::mem::take(&mut all["tools"])
            .as_array()
            .into_iter()
            .flatten()
            .filter(|t| names.contains(&t["name"].as_str().unwrap_or("")))
            .cloned()
            .map(|mut t| {
                if t["name"] == "compile_context" {
                    t["description"] = json!(CODE_LOOKUP_DESCRIPTION);
                }
                t
            })
            .collect();
        return json!({ "tools": tools });
    }
    if !core_profile() {
        return all;
    }
    let listed = |name: &str| {
        CORE_TOOLS.contains(&name)
            || TOOL_GROUPS
                .iter()
                .any(|(g, _, ts)| session.tool_groups.contains(g) && ts.contains(&name))
    };
    let mut tools: Vec<J> = std::mem::take(&mut all["tools"])
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| listed(t["name"].as_str().unwrap_or("")))
        .cloned()
        .collect();
    tools.push(json!({
        "name": "tools_more",
        "description": "List tool groups. Pass a group to enable its tools for this session.",
        "inputSchema": tools_more_schema()
    }));
    json!({ "tools": tools })
}

/// `tools_more`: the group index, or one group's definitions (enabled for
/// the session from then on).
pub(crate) fn tool_tools_more(args: &J, session: &mut McpSession) -> Result<J, String> {
    let Some(group) = args.get("group").and_then(J::as_str) else {
        let groups: serde_json::Map<String, J> = TOOL_GROUPS
            .iter()
            .map(|(g, _, ts)| (g.to_string(), json!(ts)))
            .collect();
        let about: serde_json::Map<String, J> = TOOL_GROUPS
            .iter()
            .map(|(g, d, _)| (g.to_string(), json!(d)))
            .collect();
        return Ok(json!({ "groups": groups, "about": about }));
    };
    let Some((name, _, names)) = TOOL_GROUPS.iter().find(|(g, _, _)| *g == group) else {
        let known: Vec<&str> = TOOL_GROUPS.iter().map(|(g, _, _)| *g).collect();
        return Err(format!(
            "unknown tool group {group:?} — groups: {}",
            known.join(", ")
        ));
    };
    session.tool_groups.insert(name);
    let tools: Vec<J> = tools_list()["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| names.contains(&t["name"].as_str().unwrap_or("")))
        .cloned()
        .collect();
    Ok(json!({ "group": name, "enabled": true, "tools": tools }))
}

pub(crate) fn tools_list() -> J {
    let subj = json!({"type": "string"});
    let koid = json!({"type": "string"});
    // AG-33: the declared source of content. Untrusted classes come back
    // fenced (delimited, marked as data); absence reads as undeclared.
    let trust_prop = json!({"type": "string", "enum": ["user", "tool_output", "web", "document", "system"], "description": "Trust class: user/system are trusted. Tool output, web, document and undeclared content are fenced. Omit for an undeclared source."});
    let trust_filter = json!({"type": "string", "description": "Filter by trust class: user, system, tool_output, web, document, undeclared."});
    // metric_query and metric_answerable: ontology ids only, never query text
    let metric_schema = json!({"type": "object", "properties": {
        "metric": {"type": "string", "description": "A metric id or alias"},
        "group_by": {"type": "array", "items": {"type": "string"}, "maxItems": 32, "description": "Dimension ids to group by"},
        "filters": {"type": "array", "maxItems": 64, "items": {"type": "object", "properties": {
            "dimension": {"type": "string"},
            "op": {"type": "string", "enum": ["=", "!=", "<", "<=", ">", ">="]},
            "value": {"description": "A string, number, boolean or null; {\"date\"|\"timestamp\"|\"decimal\": text} for those kinds"}},
            "required": ["dimension", "op", "value"], "additionalProperties": false}},
        "time": {"type": "object", "properties": {"from": {"type": "string"}, "to": {"type": "string"},
            "grain": {"type": "string", "enum": ["hour", "day", "week", "month", "quarter", "year"]}},
            "additionalProperties": false, "description": "A half-open window [from, to); YYYY-MM-DD is a local date in the metric's zone"},
        "limits": {"type": "object", "properties": {
            "max_rows_read": {"type": "integer", "minimum": 1}, "max_rows_per_group": {"type": "integer", "minimum": 1},
            "max_groups": {"type": "integer", "minimum": 1}, "max_bytes": {"type": "integer", "minimum": 1},
            "deadline_ms": {"type": "integer", "minimum": 1}},
            "additionalProperties": false, "description": "Lower the server's limits for this question"},
        "tenant": {"type": "string", "description": "Tenant to ask in (stdio only); over the network the token's tenant applies, and naming another is refused"}}, "required": ["metric"], "additionalProperties": false});
    let mut all = json!({
        "tools": [
            {"name": "remember", "description": "Commit a knowledge object (or new version) with provenance. Returns KOID+version.", "inputSchema": {"type": "object", "properties": {"subject": subj, "type_name": {"type": "string"}, "koid": koid, "properties": {"type": "object"}, "relationships": {"type": "array", "description": "Outbound links committed with the object", "items": {"type": "object", "properties": {"rel_type": {"type": "string"}, "target": koid}, "required": ["rel_type", "target"]}}, "semantic": {"type": "object"}, "embed": {"type": "boolean", "description": "Request auto-embedding via configured AI provider (MRFC-0040)"}, "expected_version": {"type": "integer"}, "idempotency_key": {"type": "string"}, "note": {"type": "string"}, "trust": trust_prop, "visibility": {"type": "string", "enum": ["private", "shared"], "description": "Private by default. Shared allows tenant reads. Omit to keep visibility."}, "retention_ms": {"type": "integer", "description": "Millis until expiry from commit. Expired records remain readable by ID or lineage."}, "valid_from": {"type": "integer", "description": "Validity start (epoch millis) of the claim in the world (T-60): same surface as extensions.valid_from, which wins when both are given"}, "origin": {"type": "string"}, "extensions": {"type": "object"}, "tags": {"type": "array", "items": {"type": "string"}}}, "required": ["type_name"]}},
            {"name": "forget", "description": "Tombstone an object or erase it. Erasure blocks access immediately and is audited. purge_status tracks byte removal from live storage, standbys and new snapshots. Older snapshots retain bytes until pruned.", "inputSchema": {"type": "object", "properties": {"subject": subj, "koid": koid, "mode": {"type": "string", "enum": ["tombstone", "erase"]}}, "required": ["koid"]}},
            {"name": "summarize_conversation", "description": "Summarize a conversation into a structured summary KO (G13 §38-39). Deterministic verbatim extraction — never invents facts. Buckets: facts/decisions/actions/open_issues/constraints/outcomes/entities, each item carrying speaker + message range + timestamp provenance.", "inputSchema": {"type": "object", "properties": {"subject": subj, "conversation_id": {"type": "string", "description": "Identity of the conversation being summarized (the provenance root)"}, "messages": {"type": "array", "items": {"type": "object", "properties": {"speaker": {"type": "string"}, "ts_ms": {"type": "integer"}, "text": {"type": "string"}}}}, "evidence": {"type": "array", "items": {"type": "object"}, "description": "Canonical evidence entries: {source_artifact, method, location?, revision?, confidence?} — mandatory"}, "note": {"type": "string"}}, "required": ["conversation_id", "messages", "evidence"]}},
            {"name": "evolve", "description": "Transition a knowledge object along its lifecycle (draft->active->verified->archived->deleted).", "inputSchema": {"type": "object", "properties": {"subject": subj, "koid": koid, "to": {"type": "string"}}, "required": ["koid", "to"]}},
            {"name": "derive", "description": "Derive a knowledge object from premise KOs (first-class lineage). Validates every source, wires DERIVED_FROM edges, and stamps a derivation record answering WHY (reason) / FROM WHAT (sources) / DERIVED HOW (operation, model) / BY WHOM (actor) / WHEN (timestamp) / WITH WHICH EVIDENCE.", "inputSchema": {"type": "object", "properties": {"subject": subj, "type_name": {"type": "string"}, "properties": {"type": "object"}, "sources": {"type": "array", "items": {"type": "string"}, "description": "Premise KOIDs (hex)"}, "operation": {"type": "string", "description": "Derivation operation (rule_fired, inference, merge, extraction…)"}, "actor": {"type": "string", "description": "Who performed the derivation (default: subject)"}, "model": {"type": "string", "description": "Model used, if model-assisted"}, "reason": {"type": "string", "description": "Human-readable justification (the WHY)"}, "evidence": {"type": "array", "items": {"type": "object"}, "description": "Canonical evidence entries: {source_artifact, method, location?, revision?, confidence?}"}, "confidence": {"type": "object", "description": "Confidence context override: {score, confirmations, last_verified?}; default derives a baseline from the sources"}}, "required": ["type_name"]}},
            {"name": "observe", "description": "Record a direct observation of the world. Evidence is mandatory — an unbacked observation is rejected, not downgraded. Stamps epistemic Observed + canonical evidence.", "inputSchema": {"type": "object", "properties": {"subject": subj, "type_name": {"type": "string"}, "properties": {"type": "object"}, "evidence": {"type": "array", "items": {"type": "object"}, "description": "Canonical evidence entries: {source_artifact, method, location?, revision?, confidence?}"}, "valid_from": {"type": "integer"}, "note": {"type": "string"}}, "required": ["type_name", "evidence"]}},
            {"name": "assert_knowledge", "description": "Assert knowledge on explicit authority. Evidence AND a valid authority level are mandatory (human_approved, organization_policy, architecture_decision, source_code, test_verified, ci_verified, deployment_observed, documentation, agent_derived, llm_inferred, untrusted_external).", "inputSchema": {"type": "object", "properties": {"subject": subj, "type_name": {"type": "string"}, "properties": {"type": "object"}, "authority": {"type": "string"}, "evidence": {"type": "array", "items": {"type": "object"}, "description": "Canonical evidence entries: {source_artifact, method, location?, revision?, confidence?}"}, "valid_from": {"type": "integer"}, "note": {"type": "string"}}, "required": ["type_name", "authority", "evidence"]}},
            {"name": "verify_knowledge", "description": "Independently verify a KO. Not a status flip: evidence is mandatory, the confidence context is bumped (confirmations + last_verified, score never lowered), and the epistemic transition is recorded.", "inputSchema": {"type": "object", "properties": {"subject": subj, "koid": koid, "evidence": {"type": "array", "items": {"type": "object"}, "description": "Canonical evidence entries: {source_artifact, method, location?, revision?, confidence?}"}, "confidence": {"type": "number", "description": "Optional verification confidence; never lowers the existing score"}, "note": {"type": "string"}}, "required": ["koid", "evidence"]}},
            {"name": "contradict", "description": "Register a competing assertion against an existing claim. Creates the counter-claim (CONTRADICTS edge) and a persisted Conflict KO with per-assertion authority/evidence/timestamp/scope snapshots. The original claim's status is untouched until a resolution decision.", "inputSchema": {"type": "object", "properties": {"subject": subj, "claim": koid, "counter_type": {"type": "string", "description": "Type of the counter-claim KO (default: Claim)"}, "properties": {"type": "object", "description": "Counter-claim properties"}, "authority": {"type": "string", "description": "Authority level of the counter-assertion"}, "evidence": {"type": "array", "items": {"type": "object"}, "description": "Canonical evidence entries: {source_artifact, method, location?, revision?, confidence?}"}, "note": {"type": "string"}}, "required": ["claim", "evidence"]}},
            {"name": "supersede", "description": "Replace a claim with a new generation. Preserves the old KO (Superseded + valid_to + SUPERSEDES edge) and sweeps its derived dependents for staleness (invalidation stamp). With superseded_by naming an existing successor, no new KO is created — the old claim is stamped Superseded with the SUPERSEDES edge to it (type_name/properties then unused).", "inputSchema": {"type": "object", "properties": {"subject": subj, "old": koid, "type_name": {"type": "string", "description": "Type of the new generation (required unless superseded_by is given)"}, "properties": {"type": "object"}, "evidence": {"type": "array", "items": {"type": "object"}, "description": "Canonical evidence entries: {source_artifact, method, location?, revision?, confidence?}"}, "reason": {"type": "string"}, "note": {"type": "string"}, "superseded_by": {"type": "string", "description": "KOID of an existing successor: stamp the old claim Superseded + SUPERSEDES edge to it instead of creating a new generation"}, "extensions": {"type": "object", "description": "The successor's extensions; valid_from is its asserted validity start, valid_to the predecessor's closure instant"}, "idempotency_key": {"type": "string", "description": "Makes a replayed correction converge instead of erroring"}, "retract": {"type": "boolean", "description": "Retract the old claim with no successor"}}, "required": ["old", "evidence"]}},
            {"name": "merge", "description": "Merge 2+ sources into one KO as a first-class derivation (operation 'merge', DERIVED_FROM every source). Strategy: manual (caller properties) | newest_wins | authority_wins.", "inputSchema": {"type": "object", "properties": {"subject": subj, "type_name": {"type": "string"}, "sources": {"type": "array", "items": {"type": "string"}, "description": "Source KOIDs (hex), at least two"}, "properties": {"type": "object", "description": "Merged result (required for strategy manual)"}, "strategy": {"type": "string", "enum": ["manual", "newest_wins", "authority_wins"]}, "evidence": {"type": "array", "items": {"type": "object"}, "description": "Canonical evidence entries: {source_artifact, method, location?, revision?, confidence?}"}, "reason": {"type": "string"}, "note": {"type": "string"}}, "required": ["type_name", "sources"]}},
            {"name": "split_entity", "description": "Split a merged entity into two. Side A keeps its KOID, version lineage and everything not moved; side B is a new KO derived from it (DERIVED_FROM edge, inherited evidence and confidence, derivation op 'split'). Properties and relationships moved to B must exist on the subject. (QA2-KNOW-006)", "inputSchema": {"type": "object", "properties": {"subject": subj, "koid": koid, "expected_version": {"type": "integer"}, "properties": {"type": "object", "description": "Side B's full property set (keys must exist on the subject)"}, "relationships": {"type": "array", "items": {"type": "object", "properties": {"rel_type": {"type": "string"}, "target": koid}}, "description": "Caller-owned edges moved to side B"}, "reason": {"type": "string", "description": "Why these are distinct entities (recorded in the derivation)"}, "idempotency_key": {"type": "string"}}, "required": ["koid", "reason"]}},
            {"name": "invalidate", "description": "Withdraw support for a KO and everything derived from it. Evidence is mandatory. The target transitions to Contradicted where legal; every DERIVED_FROM dependent gets the invalidation stamp + valid_to=now but keeps its epistemic status.", "inputSchema": {"type": "object", "properties": {"subject": subj, "koid": koid, "evidence": {"type": "array", "items": {"type": "object"}, "description": "Canonical evidence entries: {source_artifact, method, location?, revision?, confidence?}"}, "reason": {"type": "string"}, "note": {"type": "string"}}, "required": ["koid", "evidence"]}},
            {"name": "resolve_conflict", "description": "Resolve a stored conflict with a rationale. Use split_at with resolved_both_valid to end claim A's validity and start claim B's.", "inputSchema": {"type": "object", "properties": {"subject": subj, "koid": koid, "decision": {"type": "string", "enum": ["resolved_a_preferred", "resolved_b_preferred", "resolved_both_valid", "resolved_replaced"]}, "rationale": {"type": "string"}, "replacement": {"type": "string", "description": "Replacement claim KOID (required for resolved_replaced)"}, "split_at": {"type": "integer", "description": "Epoch millis validity partition for resolved_both_valid: claim A closes at this instant, claim B opens there (error with any other decision)"}}, "required": ["koid", "decision", "rationale"]}},
            {"name": "resolve_conflict_by_authority", "description": "Resolve a Conflict KO by the recorded authority of each assertion — higher authority wins; a tie is an error, never a silent pick.", "inputSchema": {"type": "object", "properties": {"subject": subj, "koid": koid, "rationale": {"type": "string"}}, "required": ["koid", "rationale"]}},
            {"name": "verify", "description": "Check whether a subject may perform an action on an object.", "inputSchema": {"type": "object", "properties": {"subject": subj, "koid": koid, "action": {"type": "string"}}, "required": ["koid", "action"]}},
            {"name": "get", "description": "Fetch an object by KOID and optional exact version.", "inputSchema": {"type": "object", "properties": {"subject": subj, "koid": koid, "version": {"type": "integer", "minimum": 1}}, "required": ["koid"]}},
            {"name": "get_by_idem", "description": "Fetch a knowledge object by its idempotency key (the O(1) external-id lookup — remember's exact-once replay path, read-only).", "inputSchema": {"type": "object", "properties": {"subject": subj, "key": {"type": "string", "description": "The idempotency key the object was remembered with"}}, "required": ["key"]}},
            {"name": "remember_facts", "description": "Remember the facts you extracted from a conversation. For each fact the server decides: created (with authority and provenance: the conversation and message range), duplicate (already known — nothing stored twice), conflict (same key, a different value — a Conflict is recorded and the existing fact is kept, never overwritten) or superseded (when you mark it as replacing a known fact). Each fact gets its own status.", "inputSchema": {"type": "object", "properties": {"subject": subj, "conversation_id": {"type": "string", "description": "The conversation the facts come from (their provenance)"}, "facts": {"type": "array", "items": {"type": "object", "properties": {"statement": {"type": "string", "description": "The fact, as a self-contained sentence"}, "key": {"type": "string", "description": "What it is about, as a stable key (e.g. office.city) — same key with another value is a conflict"}, "value": {"type": "string", "description": "The value for key"}, "speaker": {"type": "string"}, "messages": {"type": "array", "items": {"type": "integer"}, "description": "[first, last] message indices it comes from"}, "authority": {"type": "string", "description": "Default llm_inferred"}, "supersedes": {"type": "string", "description": "KOID of the fact this replaces (an update, not a contradiction)"}, "reason": {"type": "string"}}, "required": ["statement"]}}}, "required": ["conversation_id", "facts"]}},
            {"name": "recall", "description": "Recall.", "inputSchema": {"type": "object", "properties": {"subject": {"type":"string"}, "query": {"type": "string"}, "format": {"type": "string", "enum": ["full", "compact", "handoff", "auto", "references"]}, "excerpt_policy": {"type":"string","enum":["legacy","evidence"]}, "workstream": {"type": "string"}, "k": {"type": "integer"}, "max_tokens": {"type": "integer"}, "wait_for_freshness_ms": {"type": "integer"}, "fusion": {"type": "string", "enum": ["vector", "text", "rrf"]}, "trust": {"type":"string"}, "memory_type": {"type": "string", "enum": ["working", "episodic", "semantic", "procedural"]}, "adaptive": {"type":"boolean"}, "as_of_ms":{"type":"integer"}, "intent":{"enum":["general","decision","procedural"]}, "required_koids":{"type":"array","maxItems":16,"items":{"type":"string"}}, "graph_boost": {"type": "boolean"}}, "required": ["query"]}},
            {"name": "find_similar", "description": "Hybrid recall: vector + text + filters with RRF/weighted fusion.", "inputSchema": {"type": "object", "properties": {"subject": subj, "text": {"type": "string"}, "vector": {"type": "array"}, "embedding_model": {"type": "string", "description": "When set, only vectors from this embedding model are considered"}, "k": {"type": "integer"}, "fusion": {"type": "string"}, "route":{"type":"string","enum":["auto","exact","vector","hybrid","graph","hybrid_plus_graph"],"default":"auto","description":"Deterministic retrieval routing; defaults to auto. Explicit legacy fusion or a legacy k outside 1-100 keeps its established path when route is omitted."}, "linked_entities":{"type":"array","maxItems":16,"items":{"type":"string"}}, "rel_type":{"type":"string"}, "direction":{"type":"string","enum":["inbound","outbound"]}, "max_hops":{"type":"integer","enum":[1]}, "type_name": {"type": "string"}, "wait_for_freshness_ms": {"type": "integer", "description": "Opt-in: wait up to this many ms for the index maintainer to drain before querying. Default 0 — query now; every hit reports index_lag_ms."}}}},
            {"name": "trace", "description": "Full lineage of a fact: versions + events.", "inputSchema": {"type": "object", "properties": {"subject": subj, "koid": koid}, "required": ["koid"]}},
            {"name": "explain", "description": "Why is this believed: provenance, source, confidence, evidence.", "inputSchema": {"type": "object", "properties": {"subject": subj, "koid": koid, "version": {"type": "integer"}}, "required": ["koid"]}},
            {"name": "prove", "description": "Verify the hash-chained audit trail for a claim.", "inputSchema": {"type": "object", "properties": {"subject": subj, "koid": koid}, "required": ["koid"]}},
            {"name": "provenance", "description": "Render the full provenance chain as markdown: source, evidence, audit trail.", "inputSchema": {"type": "object", "properties": {"subject": subj, "koid": koid}, "required": ["koid"]}},
            {"name": "relate", "description": "Add a directed relationship edge from one KO to another.", "inputSchema": {"type": "object", "properties": {"subject": subj, "from": koid, "to": koid, "rel_type": {"type": "string"}}, "required": ["from", "to", "rel_type"]}},
            {"name": "traverse", "description": "Walk relationship edges from a starting KO up to a depth.", "inputSchema": {"type": "object", "properties": {"subject": subj, "koid": koid, "rel_type": {"type": "string"}, "depth": {"type": "integer"}}, "required": ["koid"]}},
            {"name": "eval_recall", "description": "Measure recall@k against an expected KOID set.", "inputSchema": {"type": "object", "properties": {"subject": subj, "type_name": {"type": "string"}, "text": {"type": "string"}, "vector": {"type": "array"}, "k": {"type": "integer"}, "fusion": {"type": "string"}, "expected": {"type": "array", "items": {"type": "string"}}}, "required": ["expected"]}},
            {"name": "eval_staleness", "description": "Report index_lag_ms distribution for a recall query.", "inputSchema": {"type": "object", "properties": {"subject": subj, "type_name": {"type": "string"}, "text": {"type": "string"}, "vector": {"type": "array"}, "k": {"type": "integer"}, "fusion": {"type": "string"}}}},
            {"name": "eval_contradictions", "description": "Find same-type, high-similarity object pairs whose property values differ.", "inputSchema": {"type": "object", "properties": {"subject": subj, "type_name": {"type": "string"}, "property": {"type": "string"}, "threshold": {"type": "number"}, "max_results": {"type": "integer"}}, "required": ["type_name", "property"]}},
            {"name": "aikoql", "description": "Query with provenance or write. CREATE <Type> <property> == <value>, e.g. CREATE Vacancy title == \"Analyst\".", "inputSchema": {"type": "object", "properties": {"params": {"type": "object", "description": "Data for :name placeholders. Strings containing double quotes are refused."}, "query": {"type": "string", "description": "aikoql query text"}, "read_only": {"type": "boolean", "description": "Require a read-only MATCH statement"}, "mode": {"type": "string", "enum": ["semantic", "raw"], "description": "semantic (default): class fields with source and class labels. raw: source fields."}, "provenance": {"type": "string", "enum": ["row"], "description": "row: each mapped object row also carries source_mapping and source_row_id"}, "explain": {"type": "boolean", "description": "Show operators, ontology version and mappings without running the plan."}, "subject": {"type": "string", "description": "Calling principal for ACL (default: query-user)"}}, "required": ["query"]}},
            {"name": "intelligence_query", "description": "Generate and preflight a governed, read-only KOQL query. MCP supports preview only. Requires the configured [chat] model.", "inputSchema": {"type": "object", "additionalProperties": false, "properties": {"schema_version": {"type": "string", "enum": ["2.0.0"]}, "question": {"type": "string", "minLength": 1, "maxLength": 8000}, "mode": {"type": "string", "enum": ["preview"]}, "conversation_ref": {"type": "string", "maxLength": 256}, "clarification_token": {"type": "string", "maxLength": 512}, "clarification_answers": {"type": "object"}, "locale": {"type": "string", "maxLength": 35}, "time_zone": {"type": "string", "maxLength": 64}, "max_rows": {"type": "integer", "minimum": 1, "maximum": 1000}, "include_query": {"type": "boolean"}, "include_explain": {"type": "boolean"}, "response_format": {"type": "string", "enum": ["structured"]}, "client_request_id": {"type": "string", "maxLength": 128}}, "required": ["schema_version", "question", "mode"]}},
            {"name": "backup", "description": "Create a timestamped backup of the database.", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "restore", "description": "Restore requires stopping the server and running the offline `aikoql restore` CLI. This tool returns that guidance without changing the database.", "inputSchema": {"type": "object", "properties": {"backup": {"type": "string", "description": "Backup path for the offline restore command"}}, "required": ["backup"]}},
            {"name": "purge_status", "description": "AK-7: the newest legal erase, the newest one whose bytes are physically purged from this node's storage files, and whether a purge is still pending.", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "storage_stats", "description": "Design §22 storage admin: write-path, segment, and cache statistics from the storage engine (v2 only).", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "storage_compact", "description": "Design §22 storage admin: trigger a storage-engine compaction and report segment deltas (v2 only).", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "index_create", "description": "Declare a property index over a type's properties (P5-M17b): registers it, rebuilds it from committed state, waits for the maintainer to catch up, then analyzes statistics so the query optimizer can use it. Idempotent: re-declaring the same shape refreshes statistics. An index changes plans, never answers.", "inputSchema": {"type": "object", "properties": {"name": {"type": "string", "description": "Index name (unique)"}, "type_name": {"type": "string", "description": "Type the index covers"}, "properties": {"type": "array", "items": {"type": "string"}, "description": "Property names the index keys on"}}, "required": ["name", "type_name", "properties"]}},
            {"name": "storage_checkpoint", "description": "Design §22 storage admin: force a storage-engine directory checkpoint (v2 only).", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "constraint_diagnostics", "description": "Constraint engine diagnostics (MRFC-0060): the recent violation-event ring (constraint, message, severity, mode, timestamp, koid) plus evaluation counters (evaluated / skipped_disabled / skipped_unaffected).", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "register_schema", "description": "Register a constraint-bearing type schema (MRFC-0060). Properties: [{name, value_type, required?, nullable?, provenance_required?}]; uniques: [{properties[], scope(Type|Tenant|Global), timing(Immediate|Deferred), mode(Enforced|Validated|Advisory|Disabled), severity(Error|Warning|Info)}]; checks: [{name, expr, timing?, mode?, severity?}] with expr parsed by CheckExpression::parse (e.g. \"age >= 18\"); cardinality: [{name, relationship_type, min?, max?, mode?, severity?}]; temporal: [{name, start, end, mode?, severity?}].", "inputSchema": {"type": "object", "properties": {"type_name": {"type": "string"}, "schema_version": {"type": "integer"}, "properties": {"type": "array"}, "uniques": {"type": "array"}, "checks": {"type": "array"}, "cardinality": {"type": "array"}, "temporal": {"type": "array"}}, "required": ["type_name"]}},
            {"name": "list_backups", "description": "List available backups next to the database file.", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "verify_backup", "description": "Verify a backup by opening it in a temporary kernel and checking journal + object count integrity.", "inputSchema": {"type": "object", "properties": {"backup": {"type": "string", "description": "Backup path (as returned by `backup`) or entry name from `list_backups`; over the network it must be next to the database file"}}, "required": ["backup"]}},
            {"name": "metrics", "description": "Return database metrics: journal sequence, object counts, uptime.", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "audit_report", "description": "Generate a compliance audit report with full object inventory and audit chain hash.", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "compliance_report", "description": "Generate an encryption compliance report: policies, key inventory, audit events, compliance grade (A/C).", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "evidence_pack", "description": "Generate an exportable GDPR/HIPAA compliance evidence pack: audit chain, object inventory, PII-filtering config, retention records, and the encryption compliance report (MRFC-0020 Phase 4).", "inputSchema": {"type": "object", "properties": {"framework": {"type": "string", "description": "Compliance framework label: gdpr or hipaa"}}, "required": ["framework"]}},
            {"name": "reason", "description": "Submit a Class-B reasoning job (MRFC-0011 §6.10): find objects matching properties and produce provenance-tagged claims. Returns a job handle — poll with job_status, then approve_job to commit the claims (origin=reason, epistemic=inferred). Over the admission limit the submit is JOB_REJECTED. Idempotent: the same input returns the same job (possibly an already-completed one) — change the input to re-reason.", "inputSchema": {"type": "object", "properties": {"type_name": {"type": "string"}, "properties": {"type": "object"}}, "required": ["type_name"]}},
            {"name": "infer", "description": "Submit a Class-B inference job (MRFC-0011 §6.11): find objects textually similar to a query within a type. Returns a job handle — poll with job_status.", "inputSchema": {"type": "object", "properties": {"type_name": {"type": "string"}, "text": {"type": "string"}}, "required": ["type_name"]}},
            {"name": "predict", "description": "Submit a Class-B prediction job (MRFC-0011 §6.12): predict properties for a target object based on top-k similar objects. Returns a job handle — poll with job_status.", "inputSchema": {"type": "object", "properties": {"type_name": {"type": "string"}, "properties": {"type": "object"}, "k": {"type": "integer"}}, "required": ["type_name"]}},
            {"name": "job_status", "description": "Poll a Class-B job: status (running/completed/failed), error when failed, and — for completed jobs — the result (reason claims / infer results / predicted properties).", "inputSchema": {"type": "object", "properties": {"job_id": {"type": "integer"}}, "required": ["job_id"]}},
            {"name": "txn_begin", "description": "Begin a transaction on this connection: pin an MVCC snapshot and open a server-side handle (SNAPSHOT isolation; idempotent retry by txn_id).", "inputSchema": {"type": "object", "properties": {"txn_id": {"type": "string"}}, "required": ["txn_id"]}},
            {"name": "txn_stage", "description": "Stage one write into an open transaction handle (create: {action, type_name, properties}; update: {action, koid, properties}). Nothing is visible before commit.", "inputSchema": {"type": "object", "properties": {"txn_id": {"type": "string"}, "op": {"type": "object"}}, "required": ["txn_id", "op"]}},
            {"name": "txn_commit", "description": "Commit an open transaction: staged writes land atomically with the outcome record; a retry of a committed txn_id returns the recorded outcome with deduped=true.", "inputSchema": {"type": "object", "properties": {"txn_id": {"type": "string"}}, "required": ["txn_id"]}},
            {"name": "txn_rollback", "description": "Roll back an open transaction: staged writes are discarded, storage is untouched.", "inputSchema": {"type": "object", "properties": {"txn_id": {"type": "string"}}, "required": ["txn_id"]}},
            {"name": "claim_task", "description": "Claim a task KO for this agent with a wall-clock lease (AG-41): exactly one claimant wins; the holder re-claiming renews; the lease expires on agent death. Requires write access to the task.", "inputSchema": {"type": "object", "properties": {"subject": subj, "task": koid, "lease_seconds": {"type": "integer", "description": "How long this agent holds the task (default 300)"}}, "required": ["task"]}},
            {"name": "release_task", "description": "Release a claim this agent holds (AG-41): frees the task for the next claimant. Only the live holder releases.", "inputSchema": {"type": "object", "properties": {"subject": subj, "task": koid}, "required": ["task"]}},
            {"name": "handoff_task", "description": "Hand a claimed task to another agent (AG-41): the claim moves to `to` with the same lease end and an aikoql:handoff KO records who/what/why with evidence. Only the live holder hands off.", "inputSchema": {"type": "object", "properties": {"subject": subj, "engineering":{"type":"object","additionalProperties":false,"required":["repository","revision"],"properties":{"repository":{"type":"string","maxLength":200},"branch":{"type":"string","maxLength":200},"revision":{"type":"string","maxLength":200},"objective":{"type":"string","maxLength":1024},"next_action":{"type":"string","maxLength":1024},"completed":{"type":"array","maxItems":16,"items":{"type":"string","maxLength":256}},"pending":{"type":"array","maxItems":16,"items":{"type":"string","maxLength":256}},"failed_attempts":{"type":"array","maxItems":16,"items":{"type":"string","maxLength":256}},"test_results":{"type":"array","maxItems":16,"items":{"type":"string","maxLength":256}}}}, "task": koid, "to": {"type": "string", "description": "The receiving principal"}, "evidence": {"type": "array", "items": {"type": "object", "properties": {"source_artifact": {"type": "string"}, "method": {"type": "string"}, "location": {"type": "string"}, "revision": {"type": "string"}, "confidence": {"type": "number"}}, "required": ["source_artifact", "method"]}}, "note": {"type": "string"}}, "required": ["task", "to", "evidence"]}},
            {"name": "approve_job", "description": "Commit a completed reason job's claims into the knowledge store (MRFC-0011 §7 Determinism Law: Class-B outputs enter Class A only as approved claims). Stamps origin=reason, epistemic=inferred. Re-approval is exact-once.", "inputSchema": {"type": "object", "properties": {"job_id": {"type": "integer"}}, "required": ["job_id"]}},
            {"name": "abi_version", "description": "Return ABI version and exportable audit chain for offline verification.", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "deploy_program", "description": "Deploy an aikoql program as a versioned Knowledge Object (MRFC-0030).", "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}, "body": {"type": "string"}, "language": {"type": "string"}}, "required": ["name", "body"]}},
            {"name": "execute_program", "description": "Execute a deployed program KO by KOID with optional parameters. Pass execution_id for exactly-once execution: the result is snapshotted and replays with the same id return it without re-running.", "inputSchema": {"type": "object", "properties": {"koid": {"type": "string"}, "params": {"type": "object"}, "execution_id": {"type": "string"}}, "required": ["koid"]}},
            {"name": "list_programs", "description": "List all deployed program Knowledge Objects.", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "deploy_policy", "description": "Deploy a policy as a versioned Knowledge Object (MRFC-0030). A Deny is enforced on every read, write, evolve, delete and create it matches (principal, action, resource_type; * is a wildcard), even for the owner or an admin, within the deploying tenant; forget the policy to lift it. An Allow is advisory: it never grants access. condition is recorded, not evaluated. With properties (or except_properties), a Deny on read hides only those properties of resource_type (or every property but those) from the principal: the object stays readable, the hidden values are removed from every answer, and a query or write naming them is refused.", "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}, "effect": {"type": "string"}, "principal": {"type": "string"}, "action": {"type": "string"}, "resource_type": {"type": "string"}, "condition": {"type": "string"}, "properties": {"type": "array", "items": {"type": "string"}, "description": "Hide these properties (exact names) instead of the whole object"}, "except_properties": {"type": "array", "items": {"type": "string"}, "description": "Hide every property but these"}}, "required": ["name", "effect", "principal", "action", "resource_type"]}},
            {"name": "evaluate_policies", "description": "Evaluate all Policy KOs for a (principal, action, resource) tuple. Advisory: no matching Allow answers not allowed, while enforcement blocks only on a matching Deny.", "inputSchema": {"type": "object", "properties": {"principal": {"type": "string"}, "action": {"type": "string"}, "resource_type": {"type": "string"}}, "required": ["principal", "action", "resource_type"]}},
            {"name": "deploy_workflow", "description": "Deploy a workflow as a versioned KO (MRFC-0030): an ordered list of programs ({order, program}), run one after another by execute_workflow. No branching, loops or state between steps.", "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}, "steps": {"type": "array"}}, "required": ["name", "steps"]}},
            {"name": "deploy_trigger", "description": "Deploy an event trigger as a versioned KO (MRFC-0030): check_triggers runs the program whenever a journal event of event_kind is seen. No condition is evaluated and type_filter is stored but not applied yet.", "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}, "event_kind": {"type": "string"}, "type_filter": {"type": "string"}, "program_koid": {"type": "string"}}, "required": ["name", "event_kind", "program_koid"]}},
            {"name": "add_dependency", "description": "Create a DEPENDS_ON relationship between two Active KOs (MRFC-0030).", "inputSchema": {"type": "object", "properties": {"source": {"type": "string"}, "target": {"type": "string"}, "dep_type": {"type": "string"}}, "required": ["source", "target"]}},
            {"name": "execute_workflow", "description": "Execute a Workflow KO by KOID — runs all program steps in order (MRFC-0030).", "inputSchema": {"type": "object", "properties": {"koid": {"type": "string"}}, "required": ["koid"]}},
            {"name": "check_triggers", "description": "Check journal for matching Trigger KOs and fire them (MRFC-0030).", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "program_cache_stats", "description": "Return ProgramCache hit stats (MRFC-0030).", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "deploy_agent", "description": "Deploy an agent as a versioned Knowledge Object with prompt, skills (programs), tools, policies (MRFC-0030). execute_agent runs its skills; it does not call a model.", "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}, "prompt": {"type": "string"}, "skills": {"type": "array"}, "tools": {"type": "array"}, "policies": {"type": "array"}}, "required": ["name"]}},
            {"name": "list_agents", "description": "List all deployed agent Knowledge Objects (MRFC-0030).", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "execute_agent", "description": "Execute an Agent KO — loads the agent, resolves skills to Program KOs, executes each skill (MRFC-0030 Phase 7c).", "inputSchema": {"type": "object", "properties": {"koid": {"type": "string"}}, "required": ["koid"]}},
            {"name": "deploy_connector", "description": "Deploy an external system connector as a versioned Knowledge Object (MRFC-0030).", "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}, "plugin": {"type": "string"}, "config": {"type": "object"}, "mapping": {"type": "array"}}, "required": ["name", "plugin"]}},
            {"name": "list_connectors", "description": "List all deployed connector Knowledge Objects (MRFC-0030).", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "deploy_view", "description": "Deploy a materialized knowledge view as a versioned Knowledge Object (MRFC-0030).", "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}, "query": {"type": "string"}, "refresh_seconds": {"type": "integer"}}, "required": ["name", "query"]}},
            {"name": "list_views", "description": "List all deployed view Knowledge Objects (MRFC-0030).", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "deploy_report", "description": "Deploy a compliance/analytics report definition as a versioned Knowledge Object (MRFC-0030).", "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}, "template": {"type": "string"}, "format": {"type": "string"}, "parameters": {"type": "array"}}, "required": ["name", "template", "format"]}},
            {"name": "list_reports", "description": "List all deployed report Knowledge Objects (MRFC-0030).", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "deploy_benchmark", "description": "Deploy a versioned, replayable performance benchmark as a Knowledge Object (MRFC-0030).", "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}, "target_query": {"type": "string"}, "iterations": {"type": "integer"}, "warmup": {"type": "integer"}}, "required": ["name", "target_query"]}},
            {"name": "list_benchmarks", "description": "List all deployed benchmark Knowledge Objects (MRFC-0030).", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "document_ingest", "description": "Ingest a document: base64-encoded content → artifact store → Document KO. Returns koid + SHA-256. A document over the [ingestion] max_pages limit returns status `processing` and is read in background batches — poll document_status until it is no longer `processing` before document_compile. (MRFC-0050)", "inputSchema": {"type": "object", "properties": {"filename": {"type": "string"}, "content_base64": {"type": "string"}, "mime_type": {"type": "string"}}, "required": ["filename", "content_base64"]}},
            {"name": "document_list", "description": "List all ingested Document Knowledge Objects (MRFC-0050).", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "document_status", "description": "Get processing status and metadata for an ingested document by KOID; a batched document also reports batches_total, batches_done, pages_done, each finished batch and a message (MRFC-0050).", "inputSchema": {"type": "object", "properties": {"koid": {"type": "string"}}, "required": ["koid"]}},
            {"name": "document_compile", "description": "Run the full D1-D9 document knowledge compiler pipeline on an ingested document. Returns IR entities, ontology proposals (experimental: their extractor is not evaluated, so `ontology.experimental` is true with warning ONT-GOV-001), entity resolution, commit plan, embedded chunks, and evidence trail. Every list is bounded to `limit` items (default 500) and `truncated` reports exactly what was cut. (MRFC-0050)", "inputSchema": {"type": "object", "properties": {"koid": {"type": "string"}, "limit": {"type": "integer", "minimum": 1, "maximum": 1000000, "default": 500, "description": "Maximum items per list in the result"}, "max_text": {"type": "integer", "minimum": 100, "maximum": 100000000, "default": 2000, "description": "Maximum characters per text field (longer text is cut and counted in truncated.long_text)"}, "subject": {"type": "string"}}, "required": ["koid"]}},
            {"name": "document_commit", "description": "Save an ingested document into the knowledge base, whole: every page (the text itself), fragment, chunk, entity, relation and fact becomes a queryable object linked to the document. Runs in the background; poll document_status for graph.status (saving, saved, failed) and graph.manifest, which compares planned against stored per kind and says complete only when every count matches. Compile is only a preview; this is what makes the knowledge available.", "inputSchema": {"type": "object", "properties": {"koid": {"type": "string"}, "subject": {"type": "string"}}, "required": ["koid"]}},
            {"name": "document_uncommit", "description": "Remove a document's saved knowledge from the knowledge base (the document itself stays ingested).", "inputSchema": {"type": "object", "properties": {"koid": {"type": "string"}, "subject": {"type": "string"}}, "required": ["koid"]}},
            {"name": "document_objects", "description": "List the saved objects of one kind (page, chunk, fragment, entity, fact) of a saved document, paged and complete: total is exact and next_offset is null only at the end. q filters by text.", "inputSchema": {"type": "object", "properties": {"koid": {"type": "string"}, "kind": {"type": "string", "enum": ["page", "chunk", "fragment", "entity", "fact"]}, "q": {"type": "string"}, "offset": {"type": "integer", "minimum": 0}, "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "default": 50}, "subject": {"type": "string"}}, "required": ["koid"]}},
            {"name": "compile_context", "description": "Compile a minimum sufficient context package for an agent task from a knowledge document. Takes a task description and returns ranked entities, facts, and relationships under a token budget. (MRFC-0070-A6)", "inputSchema": {"type": "object", "properties": {"include_package": {"type": "boolean", "description": "Default true. false returns only context_markdown (about a third of the size): what an agent reading the answer needs"}, "koid": {"type": "string", "description": "The indexed project; optional when the server has exactly one"}, "task": {"type": "string", "description": "Natural language task description"}, "token_budget": {"type": "integer", "default": 2000, "description": "Max tokens for the context package"}, "subject": {"type": "string"}}, "required": ["task"]}},
            {"name": "reconcile", "description": "Reconcile changed files against a knowledge document. Given a list of changed file paths (e.g., from git diff), returns affected entities, potentially stale facts, and an impact report. (MRFC-0070-A8)", "inputSchema": {"type": "object", "properties": {"koid": {"type": "string"}, "files": {"type": "array", "items": {"type": "string"}, "description": "List of changed file paths (e.g., from git diff --name-only)"}, "subject": {"type": "string"}}, "required": ["koid", "files"]}},
            {"name": "connector_bridge", "description": "Convert connector schema metadata into KnowledgeIr. Provide connector_type (postgres/sqlite/mongodb/neo4j), label, and optional tables/references arrays. Each table needs name and fields (array of {name, data_type, is_primary_key, nullable, is_unique}). Each reference needs from_container, from_fields, to_container, to_fields, and optional name. (MRFC-0070-A9)", "inputSchema": {"type": "object", "properties": {"connector_type": {"type": "string"}, "label": {"type": "string"}, "tables": {"type": "array"}, "references": {"type": "array"}}, "required": ["connector_type"]}},
            {"name": "filter_secrets", "description": "Scan a knowledge document for secrets, API keys, tokens, emails, credit cards, and PII. Returns a list of findings with type, location, and redacted text. (MRFC-0070-A7)", "inputSchema": {"type": "object", "properties": {"koid": {"type": "string"}, "subject": {"type": "string"}}, "required": ["koid"]}},
            {"name": "explain_component", "description": "Explain a component: purpose, dependencies, dependents, facts, decisions, and tests. aikoql: EXPLAIN COMPONENT. (MRFC-0070-A6)", "inputSchema": {"type": "object", "properties": {"koid": {"type": "string"}, "name": {"type": "string", "description": "Component name"}, "subject": {"type": "string"}}, "required": ["koid", "name"]}},
            {"name": "explain_decision", "description": "Explain an architectural decision: context, problem, options, selected, rationale, consequences. aikoql: EXPLAIN DECISION. (MRFC-0070-A6)", "inputSchema": {"type": "object", "properties": {"koid": {"type": "string"}, "name": {"type": "string", "description": "ADR name"}, "subject": {"type": "string"}}, "required": ["koid", "name"]}},
            {"name": "trace_requirement", "description": "Trace a requirement through decisions, components, functions, to tests. aikoql: TRACE REQUIREMENT. (MRFC-0070-A6)", "inputSchema": {"type": "object", "properties": {"koid": {"type": "string"}, "requirement": {"type": "string", "description": "Requirement text or ID"}, "subject": {"type": "string"}}, "required": ["koid", "requirement"]}},
            {"name": "find_conflicts", "description": "Find contradictory claims or ambiguous facts about a component.", "inputSchema": {"type": "object", "properties": {"koid": {"type": "string"}, "component": {"type": "string"}, "subject": {"type": "string"}}, "required": ["koid", "component"]}},
            {"name": "find_stale", "description": "Find stale documentation: documentation that has diverged from code. aikoql: FIND STALE DOCUMENTATION. (MRFC-0070-A6)", "inputSchema": {"type": "object", "properties": {"koid": {"type": "string"}, "subject": {"type": "string"}}, "required": ["koid"]}},
            {"name": "validate_change", "description": "Validate a proposed change: what knowledge entities, facts, and relations would be affected? Returns risk assessment. aikoql: VALIDATE CHANGE. (MRFC-0070-A6)", "inputSchema": {"type": "object", "properties": {"koid": {"type": "string"}, "change": {"type": "string", "description": "Change description"}, "subject": {"type": "string"}}, "required": ["koid", "change"]}},
            {"name": "propose_update", "description": "Propose a knowledge update: add/remove facts, update entities, add/remove relations. Enters reconciliation workflow (PROPOSED → VALIDATED → ACCEPTED/REJECTED). aikoql: PROPOSE KNOWLEDGE UPDATE. (MRFC-0070-A6)", "inputSchema": {"type": "object", "properties": {"koid": {"type": "string"}, "action": {"type": "string", "enum": ["add_fact", "remove_fact", "update_entity", "add_relation", "remove_relation"]}, "target_entity": {"type": "string"}, "new_facts": {"type": "array", "items": {"type": "string"}}, "remove_facts": {"type": "array", "items": {"type": "string"}}, "new_relations": {"type": "array", "items": {"type": "array", "items": {"type": "string"}}}, "justification": {"type": "string"}, "agent_id": {"type": "string"}, "subject": {"type": "string"}}, "required": ["koid", "action"]}},
            {"name": "discover_schema", "description": "Discover all types and their properties in the database (MRFC-0040 agent experience).", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "record_discovery_run", "description": "Record what discovery suggests for configured sources (keys, links, class merges, the draft ontology, terms whose spellings the dictionary expanded) as proposals with their evidence, in one transaction. Admin only. Approves and publishes nothing; recording the same sources again writes nothing. With type_model, the configured chat model is asked about columns no detector typed, told only names, declared types, masked value shapes and counts, never a value; its suggestions are recorded as model-assisted semantic-type proposals, or all dropped with a warning if any request fails, runs late or answers outside what was asked. Same as POST /api/v1/sources/proposals.", "inputSchema": {"type": "object", "properties": {"sources": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 200, "description": "Configured source names, each discovered first"}, "type_model": {"type": "boolean", "description": "Ask the configured chat model about untyped columns (default false; refused when no chat model is configured)"}, "type_model_budget_ms": {"type": "integer", "minimum": 1, "maximum": 120000, "description": "Time allowed for all model requests, in milliseconds (default 30000)"}, "tenant": {"type": "string", "description": "Tenant to record in (stdio only); over the network the token's tenant applies, and naming another is refused"}}, "required": ["sources"]}},
            {"name": "discover_source", "description": "Read a configured source's schema and record it as a snapshot; with mode \"profile\" also read a bounded sample of each container's values and store a profile (counts, null and distinct ratios, masked patterns; raw values only for columns the operator reveals), then check the source's own links against its values (asking the engine past the rows read; only names and counts are kept). Admin only. Unknown statistics are reported as unknown with a reason, never as zero. Same as POST /api/v1/sources/discover.", "inputSchema": {"type": "object", "properties": {"source": {"type": "string", "description": "A configured source name"}, "mode": {"type": "string", "enum": ["schema", "sample", "profile"], "description": "schema (default) reads catalogs; sample adds observed types and ratios; profile adds a value profile"}, "budget": {"type": "object", "properties": {"rows": {"type": "integer", "minimum": 1}, "bytes": {"type": "integer", "minimum": 1}, "ms": {"type": "integer", "minimum": 1}}, "additionalProperties": false, "description": "Profile mode only: lower the source's own row, byte and time limits for this run"}, "tenant": {"type": "string", "description": "Tenant of the source (stdio only); over the network the token's tenant applies, and naming another is refused"}}, "required": ["source"]}},
            {"name": "source_list", "description": "The sources of the caller's tenant: those of the server's file (origin config) and those registered at runtime (origin registered, with their record version), each with its kind, limits, how its secret is referenced (env or file; never where or what it is) and its last discovery. Admin only. Same as GET /api/v1/sources.", "inputSchema": {"type": "object", "properties": {"tenant": {"type": "string", "description": "Tenant of the source (stdio only); over the network the token's tenant applies, and naming another is refused"}}}},
            {"name": "source_register", "description": "Register a source at runtime in the caller's tenant, durable across restarts. The secret is named by reference only (env:NAME or file:/path inside the server's allow-list); a literal connection string or credential in any field is refused. The connection is tested (one schema read) before anything is stored; a failed test stores nothing. An exact retry returns the existing version; a changed descriptor or a name in the server's file is FAILED_PRECONDITION. Admin only. Same as POST /api/v1/sources/register.", "inputSchema": {"type": "object", "properties": {"name": {"type": "string", "description": "Source name, 1-64 characters of [A-Za-z0-9_-]"}, "kind": {"type": "string", "enum": ["postgres", "mongodb", "neo4j", "sqlite", "clickhouse"]}, "connection": {"type": "string", "description": "Where the connection string is, never the string itself: env:NAME (an environment variable) or file:/absolute/path, inside the server's [source_registration] allow-list for the caller's scope"}, "database": {"type": "string", "description": "Database name (required for mongodb and clickhouse)"}, "sample_limit": {"type": "integer", "minimum": 1, "maximum": 10000, "description": "Rows sampled per container (default 100)"}, "max_containers": {"type": "integer", "minimum": 1, "maximum": 100000, "description": "Containers read at most (default 500)"}, "timeout_secs": {"type": "integer", "minimum": 1, "maximum": 600, "description": "Time allowed for one source call (default 15)"}, "import_max_rows": {"type": "integer", "minimum": 1, "maximum": 100000000, "description": "Rows one import reads at most (default 10000)"}, "profile_max_bytes": {"type": "integer", "minimum": 1, "maximum": 67108864, "description": "Value bytes a profile reads from one container at most (default 1 MiB)"}, "exclude": {"type": "object", "additionalProperties": {"type": "array", "items": {"type": "string"}}, "description": "Columns profile mode never reads, by container"}, "reveal": {"type": "object", "additionalProperties": {"type": "array", "items": {"type": "string"}}, "description": "Columns whose raw values a profile may keep, by container"}, "tenant": {"type": "string", "description": "Tenant of the source (stdio only); over the network the token's tenant applies, and naming another is refused"}}, "required": ["name", "kind", "connection"]}},
            {"name": "source_update", "description": "Change a runtime-registered source of the caller's tenant: the fields given replace the stored ones (kind can't change), the result is checked and its connection tested again before it is stored. With expected_version, a registration changed since is a conflict. Sources of the server's file are FAILED_PRECONDITION. Admin only. Same as POST /api/v1/sources/update.", "inputSchema": {"type": "object", "properties": {"name": {"type": "string", "description": "The registered source"}, "kind": {"type": "string", "enum": ["postgres", "mongodb", "neo4j", "sqlite", "clickhouse"], "description": "Must be the registered kind"}, "connection": {"type": "string", "description": "Where the connection string is, never the string itself: env:NAME (an environment variable) or file:/absolute/path, inside the server's [source_registration] allow-list for the caller's scope"}, "database": {"type": ["string", "null"], "description": "Database name (required for mongodb and clickhouse); null clears it"}, "sample_limit": {"type": "integer", "minimum": 1, "maximum": 10000, "description": "Rows sampled per container (default 100)"}, "max_containers": {"type": "integer", "minimum": 1, "maximum": 100000, "description": "Containers read at most (default 500)"}, "timeout_secs": {"type": "integer", "minimum": 1, "maximum": 600, "description": "Time allowed for one source call (default 15)"}, "import_max_rows": {"type": "integer", "minimum": 1, "maximum": 100000000, "description": "Rows one import reads at most (default 10000)"}, "profile_max_bytes": {"type": "integer", "minimum": 1, "maximum": 67108864, "description": "Value bytes a profile reads from one container at most (default 1 MiB)"}, "exclude": {"type": "object", "additionalProperties": {"type": "array", "items": {"type": "string"}}, "description": "Columns profile mode never reads, by container"}, "reveal": {"type": "object", "additionalProperties": {"type": "array", "items": {"type": "string"}}, "description": "Columns whose raw values a profile may keep, by container"}, "expected_version": {"type": "integer", "minimum": 1, "description": "The registration's record version as last read"}, "tenant": {"type": "string", "description": "Tenant of the source (stdio only); over the network the token's tenant applies, and naming another is refused"}}, "required": ["name"]}},
            {"name": "source_remove", "description": "Remove a runtime-registered source of the caller's tenant. Refused with FAILED_PRECONDITION while an ontology of the scope maps it (the message names the classes). Its recorded schema, profiles and imported objects stay; registering the name again carries on from them. Admin only. Same as POST /api/v1/sources/remove.", "inputSchema": {"type": "object", "properties": {"name": {"type": "string", "description": "The registered source"}, "tenant": {"type": "string", "description": "Tenant of the source (stdio only); over the network the token's tenant applies, and naming another is refused"}}, "required": ["name"]}},
            {"name": "source_profiles", "description": "The value profiles the last profile run of a configured source stored, by container: what was read (method, rows, bytes, the budget that ran out) and each field's statistics. Admin only. Same as POST /api/v1/sources/profiles.", "inputSchema": {"type": "object", "properties": {"source": {"type": "string", "description": "A configured source name"}, "tenant": {"type": "string", "description": "Tenant of the source (stdio only); over the network the token's tenant applies, and naming another is refused"}}, "required": ["source"]}},
            {"name": "validate_ontology", "description": "Check an ontology without saving it: the scope's active ontology, or a draft `definition`. Returns `valid`, every diagnostic (code, severity, section, item, remediation; never a stored value), each metric's type (kind, unit, currency, nullable, decimal precision and scale), and the lineage of one `metric` when given. Mappings and links are checked against the sources' recorded schemas, and metrics against the caller's property rules. A metric is computed by metric_query; a MATCH naming one is refused (AIKOQL1053).", "inputSchema": {"type": "object", "properties": {"definition": {"type": "object", "description": "A draft ontology to check instead of the active one"}, "metric": {"type": "string", "description": "A metric id whose lineage to return"}, "tenant": {"type": "string"}}}},
            {"name": "metric_query", "description": "Answer a metric question over the scope's published ontology: a `metric` id or alias, optionally grouped by dimension ids (`group_by`), narrowed by `filters` (dimension, op, value) and a `time` window (`from`, `to` as YYYY-MM-DD or RFC 3339, `grain`). Every outcome is a result: `answered` with each group's key, value (a decimal is exact text) and row count, the usage and the provenance (ontology version, metric digests, snapshot, zone database, rate rows); `refused` with every answerability category (concept_absent, unmapped, metric_undefined, relationship_missing, source_inaccessible, time_range_unsupported, ambiguous, evidence_insufficient); `unsupported`; or `failed` with a stable `code`. Rows are read as the caller; `limits` may lower the server's limits, never raise them.", "inputSchema": metric_schema},
            {"name": "metric_answerable", "description": "Whether `metric_query` could answer this question, decided without reading a row: `answerable`, or `refused` with every category that applies. Takes the same arguments.", "inputSchema": metric_schema},
            {"name": "ontology_history", "description": "The scope's ontology versions, newest first. Each names its semantic version, the impact report (level, changes, diagnostics, the views and other objects the change breaks) and the decision that published it (kind, policy, actor, rationale, evidence, the adopted proposal). Pages with `limit` and `before`; `version` reads one version with its definition.", "inputSchema": {"type": "object", "properties": {"limit": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "Versions per page (default 100)"}, "before": {"type": "integer", "minimum": 1, "description": "List the versions before this one"}, "version": {"type": "integer", "minimum": 1, "description": "Read this one version, with its definition"}, "tenant": {"type": "string"}}}},
            {"name": "ontology_diff", "description": "Read-only structural diff, validation/compatibility diagnostics, dependents, and migration impact between a candidate definition and the active ontology, or between two historical versions (from_version, to_version).", "inputSchema": {"type": "object", "properties": {"definition": {"type": "object"}, "from_version": {"type": "integer", "minimum": 1}, "to_version": {"type": "integer", "minimum": 1}, "tenant": {"type": "string"}}}},
            {"name": "ontology_edit", "description": "Apply structured edit operations (upsert_class, remove_class, rename_class, upsert_property, remove_property, upsert_mapping, remove_mapping, set_identity, upsert_relationship, remove_relationship, upsert_link, remove_link, upsert_assertion, remove_assertion) to the active ontology. Set preview=true for a dry-run diff and validation without writing; publish requires expected_version when an ontology exists.", "inputSchema": {"type": "object", "properties": {"operations": {"type": "array", "items": {"type": "object"}, "minItems": 1, "maxItems": 100}, "preview": {"type": "boolean"}, "expected_version": {"type": "integer", "minimum": 1}, "rationale": {"type": "string"}, "tenant": {"type": "string"}}, "required": ["operations"]}},
            {"name": "source_drift_preview", "description": "Read-only per-source schema drift preview against the active ontology. Reports removed/added containers and columns (with identity/link/assert impacts), type drift, outbound/inbound broken links, and uniqueness drift without mutating snapshots, proposals, or the ontology.", "inputSchema": {"type": "object", "properties": {"source": {"type": "string"}, "tenant": {"type": "string"}}, "required": ["source"]}},
            {"name": "ontology_export", "description": "Export the fully readable active or authorized historical ontology version to an interchange document and complete loss report. Ossie and ODCS syntax may be json or yaml. Lossy conversion requires an explicit option.", "inputSchema": {"type": "object", "properties": {"format": {"type": "string", "enum": ["ossie_0_3", "jsonld", "rdf_turtle", "dbt_1_12", "odcs_3_1", "odcs_3_0", "datahub", "openmetadata"]}, "syntax": {"type": "string", "enum": ["json", "yaml"]}, "version": {"type": "integer", "minimum": 1}, "allow_approximation": {"type": "boolean"}, "allow_drop": {"type": "boolean"}, "tenant": {"type": "string"}}, "required": ["format"]}},
            {"name": "ontology_import", "description": "Preview an interchange document as untrusted ontology proposals, or atomically record proposals with persist_proposals. Never publishes an ontology.", "inputSchema": {"type": "object", "properties": {"format": {"type": "string", "enum": ["ossie_0_3", "dbt_1_12", "odcs_3_1", "odcs_3_0", "datahub", "openmetadata"]}, "document": {"type": "string"}, "source_bindings": {"type": "object"}, "allow_approximation": {"type": "boolean"}, "allow_drop": {"type": "boolean"}, "persist_proposals": {"type": "boolean"}, "tenant": {"type": "string"}}, "required": ["format", "document"]}},
            {"name": "ontology_adopt_import_batch", "description": "Publish one ontology version from an explicitly reviewed import proposal batch. Every proposal must be approved; the kernel checks the exact candidate set under CAS.", "inputSchema": {"type": "object", "properties": {"namespace": {"type": "string"}, "version": {"type": "string"}, "expected_version": {"type": "integer", "minimum": 0}, "ontology": {"type": "string"}, "proposals": {"type": "array", "items": {"type": "string"}, "minItems": 1}, "rationale": {"type": "string"}, "tenant": {"type": "string"}}, "required": ["namespace", "version", "expected_version", "proposals"]}},
            {"name": "certification_status", "description": "An element's certification as of now: uncertified, certified, expired, stale (the element changed since it was certified) or revoked, with its record, the version it certified and when it expires. Without `section` and `element`, every element of the ontology that has a certification record.", "inputSchema": {"type": "object", "properties": {"section": {"type": "string", "description": "classes, relationships, metrics, dimensions, terms, ..."}, "element": {"type": "string", "description": "The element's name or id"}, "tenant": {"type": "string"}}}},
            {"name": "certify_element", "description": "Certify, renew or revoke the certification of one element of the scope's ontology. Needs the admin or ontology-reviewer role and a person, not an agent. Certify and renew hold for `valid_for_days`.", "inputSchema": {"type": "object", "properties": {"section": {"type": "string"}, "element": {"type": "string"}, "kind": {"type": "string", "enum": ["certify", "renew", "revoke"]}, "level": {"type": "string", "description": "The certification level, such as gold; needed to certify or renew"}, "valid_for_days": {"type": "integer", "minimum": 1, "maximum": 3650}, "rationale": {"type": "string"}, "evidence": {"type": "array", "items": {"type": "string"}, "description": "Ids of the objects the decision rests on"}, "tenant": {"type": "string"}}, "required": ["section", "element", "kind"]}},
            {"name": "review_proposal", "description": "Record a review decision on a discovery proposal: request_review, approve or reject. Approving or rejecting needs the admin or ontology-reviewer role, a person, and someone other than who asked for the review. Optional expected versions refuse decisions on changed material.", "inputSchema": {"type": "object", "properties": {"proposal": {"type": "string", "description": "The proposal's id"}, "kind": {"type": "string", "enum": ["request_review", "approve", "reject"]}, "rationale": {"type": "string"}, "evidence": {"type": "array", "items": {"type": "string"}}, "expected_target_version": {"type": "integer", "minimum": 1}, "expected_evidence_versions": {"type": "object"}, "tenant": {"type": "string"}}, "required": ["proposal", "kind"]}},
            {"name": "review_run", "description": "Page through an authorized discovery run's proposal manifest, or inspect one member proposal and a page of its evidence. Returns versions for conditional review.", "inputSchema": {"type": "object", "properties": {"run": {"type": "string"}, "proposal": {"type": "string"}, "offset": {"type": "integer", "minimum": 0}, "limit": {"type": "integer", "minimum": 1, "maximum": 100}, "tenant": {"type": "string"}}, "required": ["run"]}},
            {"name": "adopt_term", "description": "Adopt an approved term proposal into the scope's ontology: its next version adds the term, with its spellings, evidence and the meaning `refers_to` gives it ({\"kind\": \"class\", \"class\": \"Customer\"}, or kind property, relationship, metric or dimension).", "inputSchema": {"type": "object", "properties": {"proposal": {"type": "string"}, "refers_to": {"type": "object", "description": "What the term means"}, "description": {"type": "string"}, "rationale": {"type": "string"}, "tenant": {"type": "string"}}, "required": ["proposal", "refers_to"]}},
            {"name": "rollback_ontology", "description": "Publish the content of an earlier version of the scope's saved ontology as its next version. Checked and versioned like any save; no earlier version changes.", "inputSchema": {"type": "object", "properties": {"to_version": {"type": "integer", "minimum": 1, "description": "The version to reinstate"}, "expected_version": {"type": "integer", "description": "The current version you read"}, "rationale": {"type": "string"}, "tenant": {"type": "string"}}, "required": ["to_version", "expected_version"]}},
            {"name": "discover_ontology", "description": "Auto-discover an ontology from all stored Knowledge Objects: classes, properties, relationships, and source mappings (MRFC-0041). Saves the ontology as an Ontology KO.", "inputSchema": {"type": "object", "properties": {"preview": {"type": "boolean", "description": "Report what would be discovered without saving it"}}}},
            {"name": "ontology_context", "description": "Read-only agent context for the scope's active ontology: version/freshness (koid, version, as_of), counts (classes, properties, relationships, mappings, terms, metrics, dimensions, rules, constraints, crosswalks), class names, relationship edges and source names. Never returns raw row values or secrets.", "inputSchema": {"type": "object", "properties": {"tenant": {"type": "string"}}}},
            {"name": "entity_resolve", "description": "Reconcile several sources' rows about one canonical class: exact identity keys, source claims, authority-ranked contradictions and winner resolution, returning entities, claims and open/resolved contradiction counts. Writes canonical entities and contradiction objects; same as POST /api/v1/sources/resolve.", "inputSchema": {"type": "object", "properties": {"class": {"type": "string"}, "tenant": {"type": "string"}}, "required": ["class"]}},
            {"name": "entity_claims", "description": "Read-only agent view of a canonical class: the canonical entities, their source-identity claims (source/container/source row/rank) and open/resolved contradictions written by the last resolve, filtered by class and optional exact key. Same as GET /api/v1/sources/entity-claims.", "inputSchema": {"type": "object", "properties": {"class": {"type": "string"}, "key": {"type": "string"}, "tenant": {"type": "string"}}, "required": ["class"]}},
            {"name": "entity_related_docs", "description": "Read-only hybrid KG retrieval linking a structured entity KO to matching document KOs via BM25 text search and optional vector ANN + RRF fusion, with provenance and freshness. Respects caller ACLs, tenant isolation, and property masking; never returns raw entity property values.", "inputSchema": {"type": "object", "properties": {"entity_koid": {"type": "string", "minLength": 1, "maxLength": 128}, "document_type": {"type": "string", "minLength": 1, "maxLength": 128}, "fields": {"type": "array", "minItems": 1, "maxItems": 8, "uniqueItems": true, "items": {"type": "string", "minLength": 1, "maxLength": 128}}, "k": {"type": "integer", "minimum": 1, "maximum": 50}, "vector": {"type": "array", "minItems": 1, "maxItems": 4096, "items": {"type": "number"}}, "embedding_model": {"type": "string", "minLength": 1, "maxLength": 128}, "wait_for_freshness_ms": {"type": "integer", "minimum": 0, "maximum": 5000}, "tenant": {"type": "string"}}, "required": ["entity_koid", "document_type"]}},
            {"name": "ontology_search", "description": "Read-only search across the active ontology: match a query against class names/descriptions, property names, relationship names, metric and dimension ids, term ids/labels and source names. Returns canonical names only, never stored row values or secrets.", "inputSchema": {"type": "object", "properties": {"query": {"type": "string"}, "tenant": {"type": "string"}}, "required": ["query"]}},
            {"name": "describe_class", "description": "Read-only detail for one ontology class: parent/description, typed properties, source mappings with identity and links, and inbound/outbound relationship edges.", "inputSchema": {"type": "object", "properties": {"class": {"type": "string"}, "tenant": {"type": "string"}}, "required": ["class"]}},
            {"name": "relationship_path", "description": "Read-only feasible paths between two ontology classes: declared relationship edges (direct and one-hop) and common-key join hints.", "inputSchema": {"type": "object", "properties": {"from": {"type": "string"}, "to": {"type": "string"}, "tenant": {"type": "string"}}, "required": ["from", "to"]}},
            {"name": "query_plan", "description": "Read-only compile of an AikoQL query against the active ontology: returns the explain plan (ontology version, class, source mappings, operators, joins, merge and warnings) without reading a row.", "inputSchema": {"type": "object", "properties": {"query": {"type": "string"}, "tenant": {"type": "string"}}, "required": ["query"]}},
            {"name": "capability_manifest", "description": "Read-only agent manifest of the tool surface: the tool schemas and group catalogue, with no row data or secrets.", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "health", "description": "Health check with readiness, journal seq, journal lag, object count, connection pool, uptime (MRFC-0040).", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "agent_memory", "description": "Store or retrieve agent memories with TTL. Write: key + value. Read: no key (also lists live checkpoint metadata, optionally filtered by revision). agent_id defaults to the caller; network identity is assigned by the token. Pass revision + key to read one versioned workflow checkpoint. Write checkpoints with expected_version (0 to create). (MRFC-0040)", "inputSchema": {"type": "object", "properties": {"agent_id": {"type": "string"}, "key": {"type": "string"}, "value": {}, "ttl": {"type": "integer"}, "revision": {"type": "string", "description": "Pin the checkpoint to a source revision; with key, reads/writes that checkpoint; without key, lists live checkpoints for that revision"}, "expected_version": {"type": "integer", "minimum": 0, "description": "Required for checkpoint writes; 0 creates or replaces an expired checkpoint"}}}},
            {"name": "batch", "description": "Atomic batch of remember/relate/forget operations. Use $N.koid to reference previous results. (MRFC-0040)", "inputSchema": {"type": "object", "properties": {"operations": {"type": "array"}}, "required": ["operations"]}},
            {"name": "session_init", "description": "Establish agent session identity. Subsequent calls in this connection inherit agent_id, run_id, tenant, roles. (MRFC-0040)", "inputSchema": {"type": "object", "properties": {"agent_id": {"type": "string"}, "run_id": {"type": "string"}, "tenant": {"type": "string"}, "roles": {"type": "array", "items": {"type": "string"}}}, "required": ["agent_id"]}},
            {"name": "decide", "description": "Record an agent decision on a Knowledge Object with rationale and confidence. Creates a provenance-tagged version. (MRFC-0040)", "inputSchema": {"type": "object", "properties": {"koid": {"type": "string"}, "decision": {"type": "string"}, "rationale": {"type": "string"}, "confidence": {"type": "number"}}, "required": ["koid", "decision"]}},
            {"name": "memory_search", "description": "Search the agent memory directory for knowledge fragments. Returns ranked results with name, description, snippet, and relevance. The memory directory contains Markdown files with YAML frontmatter — each file is one memory. (MRFC-0070)", "inputSchema": {"type": "object", "properties": {"query": {"type": "string", "description": "Search query — matched against memory names, descriptions, and body content"}, "max_results": {"type": "integer", "default": 10, "description": "Maximum number of results to return"}, "mmr_lambda": {"type": "number", "minimum": 0, "maximum": 1, "description": "Optional. Diversification of the results: 1 keeps score order, 0 is pure novelty (a near-duplicate of a memory already returned is pushed down). Default: 0.7 where diversification applies (no reranker and no entity walk change), none after a rerank"}, "memory_dir": {"type": "string", "description": "Override the memory directory path (default: server --memory-dir). Over the network it must be inside the server's own memory directory"}, "trust": trust_filter, "wait_for_freshness_ms": {"type": "integer", "minimum": 0, "description": "How long to wait for the index to catch up with a just-stored memory (default 1000)"}}, "required": ["query"]}},
            {"name": "memory_store", "description": "Store a new memory as a Markdown file with YAML frontmatter in the memory directory. Auto-generates the filename from the name slug. The memory is indexed in MEMORY.md. (MRFC-0070)", "inputSchema": {"type": "object", "properties": {"workstream": {"type": "string", "description": "Workstream label for scoped recall. Memory names are unique per owner within a tenant"}, "name": {"type": "string", "description": "Short kebab-case slug for this memory (e.g. 'mrf-0070-phase-a1-complete')"}, "description": {"type": "string", "description": "One-line summary used to decide relevance during recall"}, "content": {"type": "string", "description": "Body of the memory — the fact, decision, or knowledge to persist"}, "type": {"type": "string", "enum": ["user", "feedback", "project", "reference"], "default": "project", "description": "Memory type"}, "trust": trust_prop, "scope": {"type": "string", "enum": ["private", "shared", "session"], "description": "private (default): only you; shared: everyone in your tenant may read; session: only you, in this session (session_init run_id). Kept on update unless given"}, "memory_dir": {"type": "string", "description": "Override the memory directory path (default: server --memory-dir). Over the network it must be inside the server's own memory directory"}}, "required": ["name", "description", "content"]}},
        {"name": "memory_update", "description": "Update an existing memory's frontmatter fields and/or body content. Only provided fields are changed — omitted fields keep their current values. Updates the modified timestamp. (MRFC-0070)", "inputSchema": {"type": "object", "properties": {"workstream": {"type": "string", "description": "Workstream label for scoped recall. Memory names are unique per owner within a tenant"}, "name": {"type": "string", "description": "Name slug of the memory to update"}, "description": {"type": "string", "description": "New one-line summary (omit to keep current)"}, "content": {"type": "string", "description": "New body content (omit to keep current)"}, "type": {"type": "string", "enum": ["user", "feedback", "project", "reference"], "description": "New memory type (omit to keep current)"}, "scope": {"type": "string", "enum": ["private", "shared", "session"], "description": "private (default): only you; shared: everyone in your tenant may read; session: only you, in this session (session_init run_id). Kept on update unless given"}, "memory_dir": {"type": "string", "description": "Override the memory directory path. Over the network it must be inside the server's own memory directory"}}, "required": ["name"]}},
        {"name": "memory_delete", "description": "Delete a memory file from the memory directory and remove its entry from MEMORY.md. Returns the deleted memory's name and path. (MRFC-0070)", "inputSchema": {"type": "object", "properties": {"name": {"type": "string", "description": "Name slug of the memory to delete"}, "memory_dir": {"type": "string", "description": "Override the memory directory path. Over the network it must be inside the server's own memory directory"}}, "required": ["name"]}},
        {"name": "record_experience", "description": "Record an agent execution outcome as an aikoql:experience Knowledge Object — agent_derived authority, evidence required, TTL-bounded validity, confidence context. shared_with grants other agents read (reuse) access. (v0.3 K5)", "inputSchema": {"type": "object", "properties": {"subject": subj, "goal": {"type": "string", "description": "What the run was trying to achieve"}, "action": {"type": "string", "description": "What the agent did"}, "outcome": {"type": "string", "description": "What happened"}, "actor": {"type": "string", "description": "Defaults to the calling subject"}, "preconditions": {"type": "array", "items": {"type": "string"}}, "causal_explanation": {"type": "string"}, "lesson": {"type": "string"}, "reuse_conditions": {"type": "array", "items": {"type": "string"}, "description": "Tokens that must ALL appear in a future task before this experience is reused; empty = reuse on goal overlap"}, "evidence": {"type": "array", "items": {"type": "object", "properties": {"source_artifact": {"type": "string"}, "method": {"type": "string"}, "location": {"type": "string"}, "revision": {"type": "string"}, "confidence": {"type": "number"}}, "required": ["source_artifact", "method"]}}, "confidence": {"type": "number", "description": "0..1, default 0.5"}, "ttl_seconds": {"type": "integer", "description": "Default 30 days"}, "shared_with": {"type": "array", "items": {"type": "string"}, "description": "Principals allowed to read and reuse this experience"}, "note": {"type": "string"}}, "required": ["goal", "action", "outcome", "evidence"]}},
        {"name": "append_memory_evidence", "description": "Atomically append owner-scoped source observations with provenance. Replay the same batch ID safely. Evidence remains untrusted.", "inputSchema": {"type":"object", "properties":{"subject":subj,"batch_id":{"type":"string"},"records":{"type":"array","items":{"type":"object","properties":{"source_id":{"type":"string"},"event_id":{"type":"string"},"content":{"type":"string"},"modality":{"type":"string"},"kind":{"type":"string"},"observed_at_ms":{"type":"integer"},"entities":{"type":"array","items":{"type":"string"}},"asset_sha256":{"type":"string"},"evidence":{"type":"array","items":{"type":"object"}},"vector":{"type":"object","properties":{"model":{"type":"string"},"values":{"type":"array","items":{"type":"number"}}},"required":["model","values"]}},"required":["source_id","content","modality","evidence"]}}},"required":["batch_id","records"]}},
        {"name": "search_memory_evidence", "description": "Rank owner-scoped sources with lexical and model-matched dense retrieval and return up to three provenance-bearing passages per source.", "inputSchema":{"type":"object","properties":{"subject":subj,"text":{"type":"string"},"vectors":{"type":"array","items":{"type":"object","properties":{"model":{"type":"string"},"values":{"type":"array","items":{"type":"number"}}},"required":["model","values"]}},"source_id":{"type":"string"},"source_key":{"type":"string"},"observed_from_ms":{"type":"integer"},"observed_before_ms":{"type":"integer"},"limit":{"type":"integer","default":10},"diagnostics":{"type":"boolean"}}}},
        {"name":"memory_lexical_backfill","description":"Platform-admin primary-only lexical maintenance. Defaults to dry_run=true. Preview or apply one 128-record / 4 MiB page; apply resumes a durable per-tenant checkpoint. Omit target_tenant for untenanted records. after is a preview-only KOID cursor; restart begins a new scan.","inputSchema":{"type":"object","properties":{"subject":subj,"target_tenant":{"type":["string","null"]},"dry_run":{"type":"boolean","default":true},"after":{"type":["string","null"]},"restart":{"type":"boolean","default":false}}}},
        {"name": "walk_memory_context", "description":"Walk owner-visible observed chronology and exact entity bridges around an evidence KOID, with bounded hops and explicit provenance.","inputSchema":{"type":"object","properties":{"subject":subj,"anchor_koid":{"type":"string"},"max_hops":{"type":"integer","maximum":4},"max_nodes":{"type":"integer","maximum":100},"entity_branches":{"type":"integer","maximum":4},"observed_from_ms":{"type":"integer"},"observed_before_ms":{"type":"integer"}},"required":["anchor_koid"]}},
        {"name": "assess_memory_evidence", "description":"Apply a pinned model's calibrated selective decision policy to caller-supplied NLI probabilities for currently authorized immutable observations. Returns a model diagnostic and never mutates epistemic status.","inputSchema":{"type":"object","properties":{"subject":subj,"claim":{"type":"string"},"policy":{"type":"object","properties":{"model_id":{"type":"string"},"support_threshold":{"type":["number","null"]},"contradiction_threshold":{"type":["number","null"]},"calibration":{"type":["object","null"]}},"required":["model_id"]},"scores":{"type":"array","items":{"type":"object","properties":{"koid":{"type":"string"},"version":{"type":"integer"},"complete":{"type":"boolean"},"chunks":{"type":"array","items":{"type":"array","items":{"type":"number"},"minItems":3,"maxItems":3}}},"required":["koid","version","chunks"]}}},"required":["claim","policy","scores"]}},
        {"name": "find_experiences", "description": "Find recorded agent experiences. Reuse mode gates on reuse conditions; evidence mode searches recorded observations and outcomes with source provenance and relevance. Both filter expired/invalidated records and enforce read authorization.", "inputSchema": {"type": "object", "properties": {"subject": subj, "task": {"type": "string", "description": "Natural language task or evidence question"}, "limit": {"type": "integer", "default": 5}, "mode": {"type":"string", "enum":["reuse","evidence"], "default":"reuse"}}, "required": ["task"]}}
        ]
    });
    // The Fabric probe uses register_source; keep source_register for existing SDKs.
    if let Some(mut alias) = all["tools"]
        .as_array()
        .and_then(|tools| tools.iter().find(|t| t["name"] == "source_register"))
        .cloned()
    {
        alias["name"] = json!("register_source");
        all["tools"]
            .as_array_mut()
            .expect("tool definitions array")
            .push(alias);
    }
    // AG-04: attach the core tools' outputSchema to their defs.
    for t in all["tools"].as_array_mut().into_iter().flatten() {
        let name = t["name"].as_str().unwrap_or("").to_string();
        if matches!(
            name.as_str(),
            "source_register" | "register_source" | "source_update"
        ) {
            t["inputSchema"]["properties"]["admit_reserved"] = json!({
                "type": "object",
                "additionalProperties": {"type": "array", "items": {"type": "string"}},
                "description": "Exact system columns discovery may propose, by container"
            });
        }
        if crate::toon_output::supported(&name) {
            t["inputSchema"]["properties"]["output_format"] = json!({
                "enum": ["json", "toon"]
            });
        }
        if let Some(schema) = output_schema(&name) {
            t["outputSchema"] = schema;
        }
    }
    all
}
pub(crate) fn tool_batch(k: &Kernel, args: &J, db_path: &str) -> Result<J, String> {
    let ops = args
        .get("operations")
        .and_then(|v| v.as_array())
        .ok_or("missing: operations")?;
    let mut results = Vec::new();
    let mut koids: Vec<String> = Vec::new();
    for (index, op) in ops.iter().enumerate() {
        // a name the batch does not know is the caller's text: never echoed
        let name = Some(batch_op(op).0)
            .filter(|n| BATCH_OPS.contains(n))
            .unwrap_or("unknown");
        // Substitute $N references with previously returned KOIDs.
        let op_str = op.to_string();
        let mut resolved = op_str.clone();
        for (i, koid) in koids.iter().enumerate() {
            resolved = resolved.replace(&format!("${}.koid", i + 1), koid);
        }
        let resolved_op: J = serde_json::from_str(&resolved).unwrap_or(op.clone());
        let r: Result<J, String> = match name {
            "remember" => tool_remember(k, &resolved_op),
            "relate" => tool_relate(k, &resolved_op),
            "forget" => crate::tools::knowledge::tool_forget_at(k, &resolved_op, Some(db_path)),
            // T-57 (P3-008): ordered replay carries corrections/retractions
            // as supersede ops; per-op idempotency_key makes the whole batch
            // converge on re-send.
            "supersede" => tool_supersede(k, &resolved_op),
            _ => Err(format!("unknown batch op at operation {index}")),
        };
        match r {
            Ok(result) => {
                if let Some(koid) = result.get("koid").and_then(|v| v.as_str()) {
                    koids.push(koid.to_string());
                } else if let Some(k) = result.get("new").and_then(|v| v.as_str()) {
                    // T-57 (P3-008): a supersede's successor is the next
                    // handle in an ordered replay — later ops may target it
                    // as $N.koid (a retraction has none).
                    koids.push(k.to_string());
                }
                results.push(json!({"op": name, "ok": true, "result": result}));
            }
            Err(e) => {
                results.push(json!({"op": name, "ok": false, "error": e}));
            }
        }
    }
    Ok(json!({"results": results, "count": results.len()}))
}

/// The operations a batch runs.
const BATCH_OPS: [&str; 4] = ["remember", "relate", "forget", "supersede"];

/// A batch operation's tool, and the key that named it (not one of the tool's arguments): `op`,
/// else `type`, else a `remember` / `relate` / `forget` key.
fn batch_op(op: &J) -> (&str, &'static str) {
    let named = if op.get("op").is_some() { "op" } else { "type" };
    if let Some(n) = op.get(named).and_then(J::as_str) {
        return (n, named);
    }
    for key in ["remember", "relate", "forget"] {
        if op.get(key).is_some() {
            return (key, key);
        }
    }
    ("unknown", "")
}

/// The `inputSchema` of each tool a client may call: the full registry and `tools_more`.
fn input_schema(name: &str) -> Option<&'static J> {
    static SCHEMAS: std::sync::OnceLock<std::collections::HashMap<String, J>> =
        std::sync::OnceLock::new();
    SCHEMAS
        .get_or_init(|| {
            let mut all: std::collections::HashMap<String, J> = tools_list()["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| Some((t["name"].as_str()?.to_string(), t["inputSchema"].clone())))
                .collect();
            // tools_more is listed only under the core profile
            all.insert("tools_more".into(), tools_more_schema());
            all
        })
        .get(name)
}

fn tools_more_schema() -> J {
    json!({"type": "object", "properties": {
        "group": {"type": "string", "enum": TOOL_GROUPS.iter().map(|(g, _, _)| *g).collect::<Vec<_>>()}
    }})
}

/// The caller identity every tool accepts: the session fills these in, stdio keeps a caller's
/// own, and TCP replaces them with the token's.
const IDENTITY_ARGS: [&str; 3] = ["subject", "roles", "tenant"];

/// AIKOQL-003: `args` against `name`'s declared top-level arguments — an undeclared name, a
/// value of the wrong JSON type, or one outside the enum is refused, never ignored. `required`
/// stays with the handler. The refusal names the tool and the argument, never the value.
pub(crate) fn validate_args(name: &str, args: &J) -> Result<(), String> {
    let Some(schema) = input_schema(name) else {
        return Ok(());
    };
    let bad = |what: String| Err(format!("{INVALID_ARGUMENT}: {name}: {what}"));
    let obj = match args {
        J::Null => return Ok(()),
        J::Object(o) => o,
        _ => return bad("arguments must be an object".into()),
    };
    if name == "intelligence_query"
        && [
            "subject",
            "roles",
            "tenant",
            "principal",
            "purpose",
            "policy",
            "approval",
            "credentials",
        ]
        .iter()
        .any(|key| obj.contains_key(*key))
    {
        return bad("identity and credential fields are not request arguments".into());
    }
    if name == "recall" {
        crate::tools::query::evidence_requested(args)?;
    }
    let props = schema["properties"].as_object();
    let open = schema.get("additionalProperties") != Some(&J::Bool(false)) && props.is_none();
    for (key, value) in obj {
        let Some(decl) = props.and_then(|p| p.get(key)) else {
            if open || IDENTITY_ARGS.contains(&key.as_str()) {
                continue;
            }
            // the key is the caller's text: never repeated; the reply lists what the tool takes
            let takes: Vec<&str> = props
                .into_iter()
                .flat_map(|p| p.keys())
                .map(String::as_str)
                .collect();
            let takes = if takes.is_empty() {
                "none".to_string()
            } else {
                takes.join(", ")
            };
            return bad(format!(
                "an argument it does not declare (it takes: {takes})"
            ));
        };
        if value.is_null() {
            continue; // an explicit null is an absent optional argument
        }
        let types: Vec<&str> = match &decl["type"] {
            J::String(t) => vec![t.as_str()],
            J::Array(ts) => ts.iter().filter_map(J::as_str).collect(),
            _ => vec![],
        };
        let fits = |t: &str| match t {
            "string" => value.is_string(),
            // JSON Schema: 1.0 is an integer
            "integer" => {
                value.is_i64() || value.is_u64() || value.as_f64().is_some_and(|f| f.fract() == 0.0)
            }
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            "object" => value.is_object(),
            "array" => value.is_array(),
            _ => true,
        };
        if !types.is_empty() && !types.iter().any(|t| fits(t)) {
            return bad(format!("argument '{key}' must be {}", types.join(" or ")));
        }
        if let Some(allowed) = decl["enum"].as_array() {
            if !allowed.contains(value) {
                let names: Vec<String> = allowed.iter().map(|a| a.to_string()).collect();
                return bad(format!(
                    "argument '{key}' must be one of {}",
                    names.join(", ")
                ));
            }
        }
    }
    // AIKOQL-005: provenance tags are the importers' own; named by the argument, never the tag.
    // An update names a stored object this check cannot see: the handler decides it.
    if name == "remember" && obj.get("koid").is_none() && remember_provenance(args) {
        return bad(PROVENANCE_REFUSAL.into());
    }
    // a batch operation is the arguments of the tool it calls, checked before any operation runs
    if name == "batch" {
        let ops = obj.get("operations").and_then(J::as_array);
        for (i, op) in ops.into_iter().flatten().enumerate() {
            if !op.is_object() {
                return bad(format!("operation {i} must be an object"));
            }
            let (tool, key) = batch_op(op);
            if !BATCH_OPS.contains(&tool) {
                continue; // the batch answers an unknown operation itself
            }
            let mut probe = op.clone();
            probe.as_object_mut().map(|o| o.remove(key));
            validate_args(tool, &probe).map_err(|e| {
                let why = e.strip_prefix(INVALID_ARGUMENT).unwrap_or(&e);
                format!("{INVALID_ARGUMENT}: batch: operation {i}{why}")
            })?;
        }
    }
    Ok(())
}

/// Why a native write's tags are refused (AIKOQL-005).
pub(crate) const PROVENANCE_REFUSAL: &str =
    "argument 'tags' holds a provenance tag (imported, source:*, src:*) only an importer sets";

/// Does a remember call carry a provenance tag?
pub(crate) fn remember_provenance(args: &J) -> bool {
    args.get("tags")
        .and_then(J::as_array)
        .into_iter()
        .flatten()
        .filter_map(J::as_str)
        .any(aikoql_kernel::knowledge::system_columns::is_provenance_tag)
}

/// The message prefix of a refused argument (JSON-RPC -32602, `data.code` INVALID_ARGUMENT).
pub(crate) const INVALID_ARGUMENT: &str = "INVALID_ARGUMENT";

/// Whether `name` is a tool this server dispatches: the full registry, whatever a profile lists
/// (a core-profile session still calls a tool its list hides), plus `tools_more`.
pub(crate) fn is_known_tool(name: &str) -> bool {
    static NAMES: std::sync::OnceLock<std::collections::HashSet<String>> =
        std::sync::OnceLock::new();
    NAMES
        .get_or_init(|| {
            let mut names: std::collections::HashSet<String> = tools_list()["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t["name"].as_str().map(str::to_string))
                .collect();
            names.insert("tools_more".into());
            names
        })
        .contains(name)
}

/// The refusal for a name no tool has: the caller's error, never INTERNAL.
/// The reply to a tool name the server does not have. The name is the caller's text and is never
/// repeated (the audit line keeps it, bounded by `audit_log`).
pub(crate) fn unknown_tool() -> (i64, String) {
    (
        -32602,
        "unknown tool; tools/list names the tools this server offers".into(),
    )
}

pub(crate) fn call_tool(
    k: &Kernel,
    name: &str,
    args: &J,
    db_path: &str,
    session: &mut McpSession,
    admin: Option<&dyn aikoql_storage_v2::engine::StorageAdminApi>,
    txns: &TxnRegistry,
) -> ToolResult {
    execute_tool(k, name, args, db_path, session, admin, txns)
        .map(|result| result.into_mcp(name, false))
}

pub(crate) enum ToolOutput {
    Authorized(J),
    Complete(J),
}

impl ToolOutput {
    pub(crate) fn into_mcp(self, name: &str, toon: bool) -> J {
        match self {
            Self::Complete(response) => response,
            Self::Authorized(value) if toon => crate::toon_output::render(&value),
            Self::Authorized(value) => {
                let mut result = json!({
                    "content": [{"type": "text", "text": value.to_string()}],
                    "isError": false
                });
                if CORE_TOOLS.contains(&name) {
                    result["structuredContent"] = value;
                }
                result
            }
        }
    }
}

pub(crate) fn execute_tool(
    k: &Kernel,
    name: &str,
    args: &J,
    db_path: &str,
    session: &mut McpSession,
    admin: Option<&dyn aikoql_storage_v2::engine::StorageAdminApi>,
    txns: &TxnRegistry,
) -> Result<ToolOutput, (i64, String)> {
    // PRR-2 defense in depth: a TCP session with no roles can never pass the
    // authz empty-roles passthrough. Startup rejects role-less token specs,
    // so this only trips if that invariant is broken — fail closed anyway.
    if session.trust_mode == TrustMode::Tcp && session.roles.is_empty() {
        audit_log(
            db_path,
            &session.agent_id,
            name,
            "denied:no-roles",
            "TCP session has no roles",
        );
        return Err((
            -32004,
            "TCP session has no roles — configure --tcp-token with at least one role".into(),
        ));
    }
    // AIKOQL-011: a name no tool has is refused before any gate reads it
    if !is_known_tool(name) {
        audit_log(
            db_path,
            &session.agent_id,
            name,
            "denied:unknown-tool",
            "no such tool",
        );
        return Err(unknown_tool());
    }
    // A7: Check capability before dispatch. R9 (review round 3): the rate
    // limit is enforced ONCE in the dispatcher with the shared,
    // principal-keyed limiter (R5) — no second gate here.
    if let Err(e) = check_capability(session.trust_mode, &session.roles, name) {
        audit_log(db_path, &session.agent_id, name, "denied:capability", &e.1);
        return Err(e);
    }
    if let Err(e) = crate::authz::check_server_wide(session.tenant.as_deref(), name) {
        audit_log(
            db_path,
            &session.agent_id,
            name,
            "denied:tenant-scope",
            &e.1,
        );
        return Err(e);
    }
    if let Err(e) = crate::authz::check_scope(&session.roles, name, args) {
        audit_log(db_path, &session.agent_id, name, "denied:scope", &e.1);
        return Err(e);
    }

    let masked_before = aikoql_kernel::masked_on_this_thread();
    let res = match name {
        "remember" => tool_remember(k, args),
        "summarize_conversation" => tool_summarize_conversation(k, args),
        "forget" => crate::tools::knowledge::tool_forget_at(k, args, Some(db_path)),
        "evolve" => tool_evolve(k, args),
        "derive" => tool_derive(k, args),
        "observe" => tool_observe(k, args),
        "assert_knowledge" => tool_assert_knowledge(k, args),
        "verify_knowledge" => tool_verify_knowledge(k, args),
        "contradict" => tool_contradict(k, args),
        "supersede" => tool_supersede(k, args),
        "merge" => tool_merge(k, args),
        "split_entity" => tool_split_entity(k, args),
        "invalidate" => tool_invalidate(k, args),
        "resolve_conflict" => tool_resolve_conflict(k, args),
        "resolve_conflict_by_authority" => tool_resolve_conflict_by_authority(k, args),
        "record_experience" => tool_record_experience(k, args),
        "find_experiences" => tool_find_experiences(k, args),
        "append_memory_evidence" => tool_append_memory_evidence(k, args),
        "memory_lexical_backfill" => tool_memory_lexical_backfill(k, args, admin),
        "search_memory_evidence" => tool_search_memory_evidence(k, args),
        "walk_memory_context" => tool_walk_memory_context(k, args),
        "assess_memory_evidence" => tool_assess_memory_evidence(k, args),
        "verify" => tool_verify(k, args),
        "get" => tool_get(k, args),
        "get_by_idem" => tool_get_by_idem(k, args),
        "find_similar" => tool_find_similar(k, args),
        "trace" => tool_trace(k, args),
        "explain" => tool_explain(k, args),
        "prove" => tool_prove(k, args),
        "provenance" => tool_provenance(k, args),
        "relate" => tool_relate(k, args),
        "traverse" => tool_traverse(k, args),
        "eval_recall" => tool_eval_recall(k, args),
        "eval_staleness" => tool_eval_staleness(k, args),
        "eval_contradictions" => tool_eval_contradictions(k, args),
        "aikoql" => tool_aikoql(k, args),
        "intelligence_query" => crate::intelligence::tool_query(k, args),
        "backup" => tool_backup(k, db_path, admin),
        "verify_backup" => tool_verify_backup(args, db_path),
        "restore" => tool_restore(k, args, admin, db_path),
        "list_backups" => tool_list_backups(db_path),
        "metrics" => tool_metrics(k, args),
        "audit_report" => tool_audit_report(k, args),
        "compliance_report" => tool_compliance_report(k),
        "evidence_pack" => tool_evidence_pack(k, args),
        "reason" => tool_reason(k, args),
        "infer" => tool_infer(k, args),
        "predict" => tool_predict(k, args),
        "job_status" => tool_job_status(k, args),
        "approve_job" => tool_approve_job(k, args),
        "abi_version" => tool_abi_version(k, args),
        "deploy_program" => tool_deploy_program(k, args),
        "execute_program" => tool_execute_program(k, args),
        "list_programs" => tool_list_programs(k, args),
        "deploy_policy" => tool_deploy_policy(k, args),
        "evaluate_policies" => tool_evaluate_policies(k, args),
        "deploy_workflow" => tool_deploy_workflow(k, args),
        "deploy_trigger" => tool_deploy_trigger(k, args),
        "add_dependency" => tool_add_dependency(k, args),
        "execute_workflow" => tool_execute_workflow(k, args),
        "check_triggers" => tool_check_triggers(k),
        "program_cache_stats" => tool_program_cache_stats(),
        "deploy_agent" => tool_deploy_agent(k, args),
        "list_agents" => tool_list_agents(k, args),
        "execute_agent" => tool_execute_agent(k, args),
        "deploy_connector" => tool_deploy_connector(k, args),
        "list_connectors" => tool_list_connectors(k, args),
        "deploy_view" => tool_deploy_view(k, args),
        "list_views" => tool_list_views(k, args),
        "deploy_report" => tool_deploy_report(k, args),
        "list_reports" => tool_list_reports(k, args),
        "deploy_benchmark" => tool_deploy_benchmark(k, args),
        "list_benchmarks" => tool_list_benchmarks(k, args),
        "document_ingest" => tool_document_ingest(k, args, db_path),
        "document_list" => tool_document_list(k, args),
        "document_status" => tool_document_status(k, args, db_path),
        "document_compile" => tool_document_compile(k, args, db_path),
        "document_commit" => crate::tools::doc_graph::tool_document_commit(k, args, db_path),
        "document_uncommit" => crate::tools::doc_graph::tool_document_uncommit(k, args),
        "document_objects" => crate::tools::doc_graph::tool_document_objects(k, args),
        "compile_context" => tool_compile_context(k, args, db_path),
        "reconcile" => tool_reconcile(k, args, db_path),
        "connector_bridge" => tool_connector_bridge(k, args),
        "filter_secrets" => tool_filter_secrets(k, args, db_path),
        "explain_component" => tool_explain_component(k, args, db_path),
        "explain_decision" => tool_explain_decision(k, args, db_path),
        "trace_requirement" => tool_trace_requirement(k, args, db_path),
        "find_conflicts" => tool_find_conflicts(k, args, db_path),
        "find_stale" => tool_find_stale(k, args, db_path),
        "validate_change" => tool_validate_change(k, args, db_path),
        "propose_update" => tool_propose_update(k, args, db_path),
        "discover_schema" => tool_discover_schema(k, args),
        "discover_ontology" => tool_discover_ontology(k, args),
        "ontology_context" => crate::tools::tool_ontology_context(k, args),
        "entity_resolve" => crate::sources::resolve::tool_sources_resolve(k, args, db_path),
        "entity_claims" => crate::sources::resolve::tool_entity_claims(k, args),
        "entity_related_docs" => crate::sources::resolve::tool_entity_related_docs(k, args),
        "ontology_search" => crate::tools::tool_ontology_search(k, args),
        "describe_class" => crate::tools::tool_describe_class(k, args),
        "relationship_path" => crate::tools::tool_relationship_path(k, args),
        "query_plan" => crate::tools::tool_query_plan(k, args),
        "capability_manifest" => crate::tools::tool_capability_manifest(k, args),
        "validate_ontology" => crate::tools::tool_validate_ontology(k, args),
        "metric_query" => crate::metric_query::tool_metric_query(k, args, db_path),
        "metric_answerable" => crate::metric_query::tool_metric_answerable(k, args, db_path),
        "ontology_history" => crate::tools::governance::tool_ontology_history(k, args),
        "ontology_diff" => crate::tools::governance::tool_ontology_diff(k, args),
        "ontology_edit" => crate::tools::governance::tool_ontology_edit(k, args),
        "source_drift_preview" => crate::sources::checks::tool_source_drift_preview(k, args),
        "ontology_export" | "ontology_import" | "ontology_adopt_import_batch" => {
            let path = match name {
                "ontology_export" => "/api/v1/ontology/interchange/export",
                "ontology_import" => "/api/v1/ontology/interchange/import",
                _ => "/api/v1/ontology/interchange/adopt",
            };
            let subject = crate::session::subject_of(args);
            let tenant = subject.tenant.clone();
            let (status, reply) = crate::ontology_interchange::route(
                k,
                path,
                &args.to_string(),
                subject,
                tenant.as_deref(),
            );
            if status == 200 {
                Ok(reply["data"].clone())
            } else {
                Err(reply.to_string())
            }
        }
        "certification_status" => crate::tools::governance::tool_certification_status(k, args),
        "certify_element" => crate::tools::governance::tool_certify_element(k, args),
        "review_proposal" => crate::tools::governance::tool_review_proposal(k, args),
        "review_run" => crate::tools::governance::tool_review_run(k, args),
        "adopt_term" => crate::tools::governance::tool_adopt_term(k, args),
        "rollback_ontology" => crate::tools::governance::tool_rollback_ontology(k, args),
        "record_discovery_run" => {
            crate::sources::proposals::tool_sources_proposals(k, args, db_path)
        }
        "discover_source" => crate::sources::service::tool_sources_discover(k, args, db_path),
        "source_profiles" => crate::sources::service::tool_sources_profiles(k, args, db_path),
        "source_list" => crate::sources::service::tool_sources_list(k, args),
        "source_register" | "register_source" => {
            crate::sources::registry::tool_source_register(k, args, db_path)
        }
        "source_update" => crate::sources::registry::tool_source_update(k, args, db_path),
        "source_remove" => crate::sources::registry::tool_source_remove(k, args, db_path),
        "health" => tool_health(k).map(|h| crate::tools::admin::health_for(k, args, h)),
        "agent_memory" => tool_agent_memory(k, args),
        "memory_search" => tool_memory_search(k, args),
        "memory_store" => tool_memory_store(k, args),
        "memory_update" => tool_memory_update(k, args),
        "memory_delete" => tool_memory_delete(k, args),
        "batch" => tool_batch(k, args, db_path),
        // P5-M11 (ND-11): the P5-M10-deferred transaction tools — the
        // handle registry is connection-scoped (sv011).
        "txn_begin" | "txn_stage" | "txn_commit" | "txn_rollback" => {
            return txn_dispatch(k, name, args, db_path, session, txns).map(ToolOutput::Complete);
        }
        // AG-41: coordination tools — CAS claims with wall-clock leases.
        "claim_task" => tool_claim_task(k, args),
        "release_task" => tool_release_task(k, args),
        "handoff_task" => tool_handoff_task(k, args),
        "session_init" => tool_session_init(args, session),
        "tools_more" => tool_tools_more(args, session),
        "recall" => tool_recall(k, args),
        "remember_facts" => tool_remember_facts(k, args),
        "decide" => tool_decide(k, args),
        "constraint_diagnostics" => tool_constraint_diagnostics(k, args),
        "register_schema" => tool_register_schema(k, args),
        "storage_stats" => tool_storage_stats(admin),
        "purge_status" => crate::purge::tool_purge_status(k),
        "storage_compact" => tool_storage_compact(admin),
        "storage_checkpoint" => tool_storage_checkpoint(admin),
        // P5-M17b (ND-14): declare a property index and analyze behind it —
        // the same call shape as the embedded SDK's create_index.
        "index_create" => tool_index_create(k, args),
        // is_known_tool lists every arm above; a gap is still the caller's unknown tool
        _ => return Err(unknown_tool()),
    };
    // how many objects the answer had something hidden from; never which
    let masked = aikoql_kernel::masked_on_this_thread() - masked_before;
    match res {
        Ok(value) => {
            let mut detail = tool_detail(name, args);
            if masked > 0 {
                detail.push_str(&format!(" masked={masked}"));
            }
            audit_log(db_path, &session.agent_id, name, "ok", &detail);
            Ok(ToolOutput::Authorized(value))
        }
        Err(message) => {
            let wrapped = error_codes::wrap_result(Err(message));
            let err_detail = wrapped["error"].as_str().unwrap_or("unknown error");
            audit_log(db_path, &session.agent_id, name, "error", err_detail);
            Ok(ToolOutput::Complete(json!({
                "content": [{"type": "text", "text": wrapped.to_string()}],
                "isError": true
            })))
        }
    }
}

#[cfg(test)]
mod aikoql_tool_help_tests {
    #[test]
    fn remember_relationships_are_validated_and_committed_with_the_record() {
        use serde_json::json;

        let kernel = crate::Kernel::open(
            std::sync::Arc::new(aikoql_kernel::MemoryEngine::new()),
            std::sync::Arc::new(aikoql_kernel::ManualClock::new(10000)),
            21,
        )
        .unwrap();
        let create = |args: serde_json::Value| {
            super::validate_args("remember", &args)?;
            super::tool_remember(&kernel, &args)
        };
        let target = create(json!({"subject":"alice","type_name":"Note"})).unwrap();
        let malformed = json!({"subject":"alice","type_name":"Note","relationships":[
            {"rel_type":"references","target":target["koid"]}, {"rel_type":"references","target":"invalid"}
        ]});
        assert!(create(malformed).unwrap_err().contains("valid KOID"));
        let unicode_target = json!({"subject":"alice","type_name":"Note","relationships":[
            {"rel_type":"references","target":"é".repeat(30)}
        ]});
        assert!(create(unicode_target).unwrap_err().contains("valid KOID"));
        let private_link = |target: serde_json::Value| {
            create(json!({"subject":"bob","type_name":"Note",
                "relationships":[{"rel_type":"references","target":target}]
            }))
            .unwrap_err()
        };
        for label in [
            "derived_from",
            "derived_from/example",
            "supersedes",
            "contradicts",
        ] {
            let error = create(json!({"subject":"alice","type_name":"Note",
                "relationships":[{"rel_type":label,"target":target["koid"]}]
            }))
            .unwrap_err();
            assert!(error.contains("managed relationship type"), "{error}");
        }
        let missing = json!("0123456789abcdef0123456789abcdef");
        assert_eq!(private_link(target["koid"].clone()), private_link(missing));
        let source = create(json!({"subject":"alice","type_name":"Note","semantic":{"embedding_model":"test","embedding":[1.0,0.0]},
            "relationships":[{"rel_type":"references","target":target["koid"]}]
        })).unwrap();
        let record =
            super::tool_get(&kernel, &json!({"subject":"alice","koid":source["koid"]})).unwrap();
        assert_eq!(record["relationships"][0]["target"], target["koid"]);
        assert_eq!(record["relationships"][0]["rel_type"], "references");
        assert_eq!(record["semantic"]["embedding_dims"], 2);
        assert_eq!(record["version"], 1);
        assert_eq!(
            source["journal_seq"].as_u64().unwrap(),
            target["journal_seq"].as_u64().unwrap() + 1
        );
        let graph_query = json!({"subject":"alice","route":"graph","text":source["koid"],
            "linked_entities":[source["koid"]],"rel_type":"references","max_hops":1,"k":5
        });
        super::validate_args("find_similar", &graph_query).unwrap();
        let lineage = super::tool_find_similar(&kernel, &graph_query).unwrap();
        assert_eq!(lineage["results"][0]["koid"], target["koid"]);
        crate::tools::knowledge::tool_forget_at(
            &kernel,
            &json!({"subject":"alice","koid":target["koid"],"mode":"erase"}),
            None,
        )
        .unwrap();
        let lineage = super::tool_find_similar(&kernel, &graph_query).unwrap();
        assert_eq!(lineage["results"], json!([]));
    }

    #[test]
    fn intelligence_query_contract_rejects_client_supplied_identity() {
        let base = serde_json::json!({
            "schema_version": "2.0.0",
            "question": "How many customers?",
            "mode": "preview"
        });
        assert_eq!(super::validate_args("intelligence_query", &base), Ok(()));
        for key in [
            "subject",
            "roles",
            "tenant",
            "principal",
            "purpose",
            "policy",
            "approval",
            "credentials",
        ] {
            let mut forged = base.clone();
            forged[key] = serde_json::json!("forged");
            let error = super::validate_args("intelligence_query", &forged).unwrap_err();
            assert!(error.contains("identity and credential fields"), "{error}");
        }
    }

    /// An argument the tool does not declare is refused without repeating its name: the name is
    /// the caller's text. The reply lists the arguments the tool does take (the server's own).
    #[test]
    fn an_undeclared_argument_is_refused_without_echoing_its_name() {
        use serde_json::json;
        for key in ["zz_unknown", "evil\n<script>\u{202e}", &"k".repeat(10_000)] {
            let e = super::validate_args("remember", &json!({ key: 1 })).unwrap_err();
            assert!(e.starts_with("INVALID_ARGUMENT: remember: "), "{e}");
            assert!(
                !e.contains(key) && !e.contains("evil") && e.len() < 2048,
                "{e}"
            );
            assert!(
                e.contains("type_name"),
                "the declared arguments are listed: {e}"
            );
        }
        let e = super::validate_args("health", &json!({"zz": 1})).unwrap_err();
        assert!(e.ends_with("(it takes: output_format)"), "{e}");
        let e = super::validate_args("backup", &json!({"zz": 1})).unwrap_err();
        assert!(e.ends_with("(it takes: none)"), "{e}");
    }

    /// AIKOQL-005: `imported`, `source:<kind>` and `src:<source>` say an importer wrote the
    /// object; discovery trusts them. A caller may not set them on a native write — not on
    /// remember, not inside a batch — and the refusal names the argument, never the tag.
    #[test]
    fn a005_provenance_tags_are_refused_on_remember_and_inside_a_batch() {
        use serde_json::json;
        for tag in ["imported", "source:sqlite", "src:secret-crm"] {
            let e = super::validate_args(
                "remember",
                &json!({"type_name": "Note", "tags": ["mine", tag]}),
            )
            .unwrap_err();
            assert!(e.starts_with("INVALID_ARGUMENT: remember: "), "{e}");
            assert!(e.contains("argument 'tags'"), "{e}");
            assert!(!e.contains("secret-crm") && !e.contains("sqlite"), "{e}");
            let e = super::validate_args(
                "batch",
                &json!({"operations": [
                    {"op": "remember", "type_name": "Note"},
                    {"op": "remember", "type_name": "Note", "tags": [tag]},
                ]}),
            )
            .unwrap_err();
            assert!(e.starts_with("INVALID_ARGUMENT: batch: operation 1"), "{e}");
        }
        // an update names a stored object the protocol check cannot see: the handler decides
        let upd = json!({"type_name": "Note", "koid": "00".repeat(16), "tags": ["imported"]});
        super::validate_args("remember", &upd).unwrap_or_else(|e| panic!("update: {e}"));
        super::validate_args(
            "batch",
            &json!({"operations": [{"op": "remember", "type_name": "Note",
                                    "koid": "00".repeat(16), "tags": ["src:x"]}]}),
        )
        .unwrap_or_else(|e| panic!("batch update: {e}"));
        // look-alikes are the owner's own words
        for tag in [
            "source",
            "sources:x",
            "Imported",
            "srcx",
            "my-src:x",
            "agent-memory",
        ] {
            super::validate_args("remember", &json!({"type_name": "Note", "tags": [tag]}))
                .unwrap_or_else(|e| panic!("{tag}: {e}"));
        }
    }

    /// AIKOQL-003: a batch operation is checked as the tool it calls, before any operation runs —
    /// one bad operation refuses the whole batch, named by its index, never by its value.
    #[test]
    fn a_batch_operation_is_checked_as_the_tool_it_calls() {
        use serde_json::json;
        let v =
            |ops: serde_json::Value| super::validate_args("batch", &json!({ "operations": ops }));
        let ok = json!({"op": "remember", "type_name": "device", "properties": {"d": "1"},
                        "idempotency_key": "k", "subject": "s", "roles": ["r"], "tenant": "t"});
        assert_eq!(v(json!([ok.clone()])), Ok(()));
        // the operation named by "type" when there is no "op"; a $N reference is a string
        assert_eq!(
            v(json!([{"type": "relate", "from": "$1.koid", "to": "x", "rel_type": "r"}])),
            Ok(())
        );
        let e =
            v(json!([ok, {"op": "remember", "type_name": "device", "zz_unknown": "SECRET-77"}]))
                .unwrap_err();
        assert!(
            e.starts_with("INVALID_ARGUMENT: batch: operation 1: remember: "),
            "{e}"
        );
        assert!(!e.contains("SECRET-77") && !e.contains("zz_unknown"), "{e}");
        let e = v(json!([{"op": "supersede", "old": "x", "evidence": "e"}])).unwrap_err();
        assert!(e.contains("operation 0") && e.contains("'evidence'"), "{e}");
        assert!(v(json!(["remember"])).unwrap_err().contains("operation 0"));
        // an operation the batch does not know keeps its own per-operation answer
        assert_eq!(v(json!([{"op": "frobnicate", "x": 1}])), Ok(()));
    }

    /// AIKOQL-003: discover_ontology reads `preview`, so the schema declares it.
    #[test]
    fn discover_ontology_declares_preview() {
        assert_eq!(
            super::validate_args("discover_ontology", &serde_json::json!({"preview": true})),
            Ok(())
        );
    }

    /// Codex review: JSON Schema counts 1.0 as an integer; 1.5 and "1" are not.
    #[test]
    fn an_integral_float_is_an_integer_argument() {
        let ok = |v: serde_json::Value| {
            super::validate_args(
                "memory_search",
                &serde_json::json!({"query": "q", "max_results": v}),
            )
        };
        assert!(ok(serde_json::json!(1.0)).is_ok());
        assert!(ok(serde_json::json!(3)).is_ok());
        assert!(ok(serde_json::json!(1.5)).is_err());
        assert!(ok(serde_json::json!("1")).is_err());
    }

    /// AIKOQL-010: the aikoql tool states the CREATE form it accepts, with an example that parses.
    #[test]
    fn the_aikoql_tool_shows_a_create_example_that_parses() {
        let list = super::tools_list();
        let d = list["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "aikoql")
            .unwrap()["description"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(d.contains("CREATE <Type> <property> == <value>"), "{d}");
        let example = d
            .split_once("e.g. ")
            .map(|(_, e)| e.trim_end_matches('.').trim())
            .unwrap_or_else(|| panic!("no example: {d}"));
        assert!(aikoql_compiler::parser::parse(example).is_ok(), "{example}");
    }
}
