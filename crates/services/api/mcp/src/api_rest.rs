//! REST API Layer — /api/v1/* endpoints mirroring MCP tools.

use super::*;
use crate::tools::*;

pub fn route_v1(
    method: &str,
    path: &str,
    body: &str,
    kernel: &Kernel,
    db_path: &str,
    sessions: &Mutex<HashMap<String, crate::HttpSession>>,
    token: Option<String>,
    rate_limit: &Mutex<crate::rate_limiter::RateLimiter>,
    admin: Option<&dyn aikoql_storage_v2::engine::StorageAdminApi>,
) -> (String, String, String) {
    let clean_path = path.split('?').next().unwrap_or(path);

    // S-4 (POC-4): GET routes carry tool args in the query string (?koid=…).
    // Fold them into a JSON body so every tool reads one args shape — the
    // studio prove call is the first caller. The auth `token` pair stays out
    // of tool args (it is consumed by extract_token).
    let folded_body = if method == "GET" {
        let mut map = serde_json::Map::new();
        if let Some(qs) = path.split_once('?').map(|(_, q)| q) {
            for pair in qs.split('&') {
                if let Some((key, val)) = pair.split_once('=') {
                    if key != "token" {
                        map.insert(key.to_string(), json!(crate::http::url_decode(val)));
                    }
                }
            }
        }
        serde_json::to_string(&json!(map)).unwrap_or_default()
    } else {
        body.to_string()
    };

    // PRR-4: [rate_limit] config applies to the REST surface — 60s window,
    // keyed per token (anonymous callers share one bucket).
    if let Err(max) = rate_limit
        .lock()
        .unwrap() // justified: Mutex poison is unrecoverable
        .check(token.as_deref().unwrap_or("anon"))
    {
        return json_response(
            429,
            &json!({"error": format!("rate limit exceeded (max {max} calls/min)")}),
        );
    }

    // Enterprise (Task 6): REST writes go through the role gate — a viewer
    // session may read but never write. The gate resolves the session's
    // LIVE roles (the user store is authoritative); in community mode it
    // passes, so v0.4.0 behavior is unchanged. Only the write set is
    // gated: read POSTs (aikoql MATCH, find-similar, traverse, list-*
    // twins, ...) stay reachable for viewers. An admin route is gated whatever its method: the
    // sources listing is a GET.
    if (method == "POST" && is_write_route(clean_path, &folded_body)) || is_admin_route(clean_path)
    {
        if let Some(roles) = crate::http::live_roles(token.as_deref(), sessions) {
            if let Err(e) = crate::authz::check_rest(&roles, is_admin_route(clean_path)) {
                return json_response(e.status(), &json!({"error": e.message()}));
            }
        }
    }

    // the tenant a call names is checked against the signed-in user before any route runs
    let tenant = match tenant_gate(
        method,
        path,
        &folded_body,
        token.as_deref(),
        sessions,
        db_path,
    ) {
        Ok(t) => t,
        Err((code, body)) => return json_response(code, &body),
    };

    if method == "POST"
        && matches!(
            clean_path,
            "/api/v1/ontology/interchange/export"
                | "/api/v1/ontology/interchange/import"
                | "/api/v1/ontology/interchange/adopt"
        )
    {
        let Some(subject) = crate::http::validate_token(token.as_deref(), sessions) else {
            return json_response(401, &json!({"error": "login required"}));
        };
        let subject = match tenant.as_deref() {
            Some(tenant) => subject.in_tenant(tenant),
            None => subject,
        };
        let actor = subject.name.clone();
        let (status, reply) = crate::ontology_interchange::route(
            kernel,
            clean_path,
            &folded_body,
            subject,
            tenant.as_deref(),
        );
        let outcome = if status == 200 { "ok" } else { "error" };
        let detail = reply["error"]["code"].as_str().unwrap_or("converted");
        crate::audit::audit_log(db_path, &actor, clean_path, outcome, detail);
        return json_response(status, &reply);
    }

    let result: Result<J, String> = route_inner(
        method,
        path,
        &folded_body,
        kernel,
        db_path,
        sessions,
        token.as_deref(),
        tenant.as_deref(),
        admin,
    );

    match result {
        Ok(payload) => json_response(200, &json!({"data": payload})),
        Err(msg) => {
            // 409: a CAS on expected_version lost the race, or a document's
            // batches are still running / were cut short by a restart
            let code = if msg == crate::chat::NOT_CONFIGURED {
                503
            } else if msg.starts_with("invalid chat configuration:") {
                400
            } else if msg.starts_with("chat provider connection failed:") {
                502
            } else if msg.starts_with("question must be")
                || msg.starts_with("invalid intelligence request:")
                || msg.starts_with("generated query is")
                || msg.starts_with("generated query must")
                || msg.starts_with(crate::tool_registry::INVALID_ARGUMENT)
                || (clean_path == "/api/v1/aikoql" && msg.starts_with("AIKOQL1"))
            {
                400
            } else if msg.starts_with(crate::error_codes::UNKNOWN_CONCEPT) {
                // before the keyword rules: the type name in the message is the caller's text
                404
            } else if let Some(c) = crate::sources::status_for(&msg) {
                c
            } else if let Some(c) = ontology_refusal_status(&msg) {
                c
            } else if msg.starts_with("ACCESS_DENIED") {
                // signed in, but the object's rules do not let this caller do it
                403
            } else if msg == "intelligence ontology is unavailable" {
                503
            } else if msg == "intelligence execution concurrency limit reached" {
                429
            } else if msg.starts_with("CONTEXT_CHANGED:")
                || msg.starts_with("intelligence ontology changed during generation")
            {
                409
            } else if msg.starts_with("NOT_FOUND") {
                // an id nothing the caller reads is stored under (the id itself may spell "bad")
                404
            } else if msg.contains("VERSION_CONFLICT")
                || msg.starts_with(crate::tools::ingestion::STILL_PROCESSING)
                || msg.starts_with(crate::tools::ingestion::INTERRUPTED)
                || (msg.starts_with("target class '") && msg.ends_with("' already exists"))
                || (msg.starts_with("rename_class '")
                    && msg.contains("collides with existing relationship"))
            {
                409
            } else if msg.starts_with("saving Rust sources") {
                422
            } else if msg.contains("missing")
                || msg.contains("bad")
                || msg.contains("unsupported mime type")
                || aikoql_ingestion::is_limit_error(&msg)
                || msg.starts_with("invalid ontology")
                || msg.starts_with("INVALID_OBJECT:")
                || msg.starts_with("missing argument:")
                || msg.starts_with("invalid argument:")
                || msg.starts_with("operations must be a list of")
                || msg.starts_with("unknown ontology edit operation '")
                || msg.starts_with("invalid cardinality '")
                || msg.starts_with("invalid term status '")
                || msg.starts_with("upsert_term ")
                || msg.starts_with("set_identity requires ")
                || msg.starts_with("to_version must name an earlier version than the current ")
                || msg.starts_with("max_count must be ")
                || msg.starts_with("max_count exceeds ")
                || msg.starts_with("expected_version required")
            {
                400
            } else if msg.contains("not found")
                || msg.contains("NotFound")
                || msg == "Not Found"
                || (msg.starts_with("version ")
                    && msg.ends_with(" of this ontology does not exist"))
            {
                404
            } else if msg.contains("AccessDenied")
                || msg.contains("login")
                || msg == "invalid session"
            {
                401
            } else {
                500
            };
            json_response(code, &json!({"error": msg}))
        }
    }
}

/// The status of a write refused with an ontology diagnostic. A schema version newer than this
/// server can write, whether stored in the scope or sent in the request, is a conflict (409): only
/// a newer server can make the write. Any other refusal is a bad request (400).
fn ontology_refusal_status(msg: &str) -> Option<u16> {
    use aikoql_kernel::knowledge::diagnostics::{Severity, DIAGNOSTIC_CODES};
    let code = DIAGNOSTIC_CODES
        .iter()
        .find(|c| c.severity == Severity::Error && msg.contains(c.code))?;
    Some(match code.code {
        "ONT-CODEC-001" => 409,
        // only discovery writes these records: the caller may not, whatever it sends
        "ONT-SEC-001" | "ONT-GOV-009" => 403,
        // the caller may not make this decision: no reviewer role, their own request, or an agent
        "ONT-GOV-004" | "ONT-GOV-005" | "ONT-GOV-007" => 403,
        // the decision does not follow from the current state: read it again
        "ONT-GOV-008" => 409,
        _ => 400,
    })
}

/// AIKOQL-003: the REST routes whose JSON body is the arguments of an MCP tool, so the body is
/// checked against that tool's declared arguments. A test keeps this in step with `route_inner`.
/// Interchange routes dispatch before `route_inner` through their own strict
/// validator; they are not entries in this table.
const REST_TOOLS: &[(&str, &str, &str)] = &[
    ("POST", "/api/v1/sources/register", "source_register"),
    ("POST", "/api/v1/sources/update", "source_update"),
    ("POST", "/api/v1/sources/remove", "source_remove"),
    ("POST", "/api/v1/discover-ontology", "discover_ontology"),
    ("POST", "/api/v1/ontology/validate", "validate_ontology"),
    ("POST", "/api/v1/ontology/search", "ontology_search"),
    ("POST", "/api/v1/ontology/describe", "describe_class"),
    ("POST", "/api/v1/ontology/path", "relationship_path"),
    ("POST", "/api/v1/ontology/plan", "query_plan"),
    ("POST", "/api/v1/ontology/history", "ontology_history"),
    ("POST", "/api/v1/ontology/diff", "ontology_diff"),
    ("POST", "/api/v1/ontology/edit", "ontology_edit"),
    ("POST", "/api/v1/sources/drift", "source_drift_preview"),
    ("POST", "/api/v1/metrics/query", "metric_query"),
    ("POST", "/api/v1/metrics/answerable", "metric_answerable"),
    (
        "POST",
        "/api/v1/ontology/certification",
        "certification_status",
    ),
    ("POST", "/api/v1/ontology/certify", "certify_element"),
    ("POST", "/api/v1/ontology/review", "review_proposal"),
    ("POST", "/api/v1/ontology/review-run", "review_run"),
    ("POST", "/api/v1/ontology/adopt", "adopt_term"),
    ("POST", "/api/v1/ontology/rollback", "rollback_ontology"),
    ("POST", "/api/v1/remember", "remember"),
    ("POST", "/api/v1/experiences/distill", "record_experience"),
    ("POST", "/api/v1/experiences/search", "find_experiences"),
    ("POST", "/api/v1/conflicts/resolve", "resolve_conflict"),
    (
        "POST",
        "/api/v1/conflicts/resolve-by-authority",
        "resolve_conflict_by_authority",
    ),
    ("POST", "/api/v1/evolve", "evolve"),
    ("POST", "/api/v1/verify", "verify"),
    ("POST", "/api/v1/find-similar", "find_similar"),
    ("POST", "/api/v1/aikoql", "aikoql"),
    ("POST", "/api/v1/relate", "relate"),
    ("POST", "/api/v1/traverse", "traverse"),
    ("POST", "/api/v1/explain", "explain"),
    ("POST", "/api/v1/prove", "prove"),
    ("POST", "/api/v1/deploy-program", "deploy_program"),
    ("POST", "/api/v1/execute-program", "execute_program"),
    ("POST", "/api/v1/list-programs", "list_programs"),
    ("POST", "/api/v1/deploy-policy", "deploy_policy"),
    ("POST", "/api/v1/evaluate-policies", "evaluate_policies"),
    ("POST", "/api/v1/deploy-workflow", "deploy_workflow"),
    ("POST", "/api/v1/deploy-trigger", "deploy_trigger"),
    ("POST", "/api/v1/add-dependency", "add_dependency"),
    ("POST", "/api/v1/deploy-agent", "deploy_agent"),
    ("POST", "/api/v1/list-agents", "list_agents"),
    ("POST", "/api/v1/execute-agent", "execute_agent"),
    ("POST", "/api/v1/deploy-connector", "deploy_connector"),
    ("POST", "/api/v1/list-connectors", "list_connectors"),
    ("POST", "/api/v1/deploy-view", "deploy_view"),
    ("POST", "/api/v1/list-views", "list_views"),
    ("POST", "/api/v1/deploy-report", "deploy_report"),
    ("POST", "/api/v1/list-reports", "list_reports"),
    ("POST", "/api/v1/deploy-benchmark", "deploy_benchmark"),
    ("POST", "/api/v1/list-benchmarks", "list_benchmarks"),
    ("POST", "/api/v1/execute-workflow", "execute_workflow"),
    ("POST", "/api/v1/reason", "reason"),
    ("POST", "/api/v1/infer", "infer"),
    ("POST", "/api/v1/predict", "predict"),
    ("POST", "/api/v1/job-status", "job_status"),
    ("POST", "/api/v1/approve-job", "approve_job"),
    ("POST", "/api/v1/documents", "document_ingest"),
    ("POST", "/api/v1/documents/compile", "document_compile"),
    ("POST", "/api/v1/documents/commit", "document_commit"),
    ("POST", "/api/v1/documents/uncommit", "document_uncommit"),
    ("POST", "/api/v1/restore", "restore"),
    ("POST", "/api/v1/verify-backup", "verify_backup"),
    ("POST", "/api/v1/eval/recall", "eval_recall"),
    ("POST", "/api/v1/eval/staleness", "eval_staleness"),
    ("POST", "/api/v1/eval/contradictions", "eval_contradictions"),
    ("POST", "/api/v1/agent/compile-context", "compile_context"),
    ("POST", "/api/v1/agent/reconcile", "reconcile"),
    ("POST", "/api/v1/agent/connector-bridge", "connector_bridge"),
    ("POST", "/api/v1/agent/filter-secrets", "filter_secrets"),
    (
        "POST",
        "/api/v1/agent/explain-component",
        "explain_component",
    ),
    ("POST", "/api/v1/agent/explain-decision", "explain_decision"),
    (
        "POST",
        "/api/v1/agent/trace-requirement",
        "trace_requirement",
    ),
    ("POST", "/api/v1/agent/find-conflicts", "find_conflicts"),
    ("POST", "/api/v1/agent/find-stale", "find_stale"),
    ("POST", "/api/v1/agent/validate-change", "validate_change"),
    ("POST", "/api/v1/agent/propose-update", "propose_update"),
    ("POST", "/api/v1/agent/memory-search", "memory_search"),
    (
        "POST",
        "/api/v1/agent/memory-evidence-store",
        "append_memory_evidence",
    ),
    (
        "POST",
        "/api/v1/admin/memory-lexical-backfill",
        "memory_lexical_backfill",
    ),
    (
        "POST",
        "/api/v1/agent/memory-evidence-search",
        "search_memory_evidence",
    ),
    (
        "POST",
        "/api/v1/agent/memory-evidence-context",
        "walk_memory_context",
    ),
    (
        "POST",
        "/api/v1/agent/memory-evidence-assess",
        "assess_memory_evidence",
    ),
    ("POST", "/api/v1/agent/memory-store", "memory_store"),
    ("POST", "/api/v1/agent/memory-update", "memory_update"),
    ("POST", "/api/v1/agent/memory-delete", "memory_delete"),
    (
        "POST",
        "/api/v1/sources/entity-related-docs",
        "entity_related_docs",
    ),
];

fn rest_tool(method: &str, path: &str) -> Option<&'static str> {
    let path = path.split('?').next().unwrap_or(path);
    REST_TOOLS
        .iter()
        .find(|(m, p, _)| *m == method && *p == path)
        .map(|(_, _, t)| *t)
}

fn route_inner(
    method: &str,
    path: &str,
    body: &str,
    k: &Kernel,
    db_path: &str,
    sessions: &Mutex<HashMap<String, crate::HttpSession>>,
    token: Option<&str>,
    tenant: Option<&str>,
    admin: Option<&dyn aikoql_storage_v2::engine::StorageAdminApi>,
) -> Result<J, String> {
    // AIKOQL-003: after the session check, so a caller with no session never learns the schema
    let need_auth = || -> Result<(), String> {
        check_auth(token, sessions)?;
        match rest_tool(method, path) {
            Some(tool) => crate::tool_registry::validate_args(
                tool,
                &serde_json::from_str(body).unwrap_or(J::Null),
            ),
            None => Ok(()),
        }
    };
    let args = || {
        with_principal(
            serde_json::from_str(body).unwrap_or(J::Null),
            token,
            sessions,
            tenant,
        )
    };
    // the session's subject, confined to the checked tenant
    let scoped = || {
        crate::http::validate_token(token, sessions)
            .map(|s| match tenant {
                Some(t) => s.in_tenant(t),
                None => s,
            })
            .ok_or("login required")
    };
    let intelligence_subject = || {
        let subject = scoped().map_err(str::to_owned)?;
        if let Some(t) = tenant {
            match tenant_access(token, sessions) {
                Some(TenantAccess::Any) => {}
                Some(TenantAccess::Only(ts)) if ts.iter().any(|allowed| allowed == t) => {}
                _ => return Err("ACCESS_DENIED: tenant membership changed".into()),
            }
        }
        Ok(subject)
    };

    // routes match on the path alone; the graph route reads the query string itself
    match (method, path.split('?').next().unwrap_or(path)) {
        // P3-M1 (auth005): the allowlist — spec, ABI, metrics-info. health,
        // metrics, and login live in the root-level handler.
        ("GET", "/api/v1/openapi.json") => openapi_spec(),
        ("GET", "/api/v1/abi-version") => crate::tools::admin::public_abi_version(k),
        // the caller's live roles decide whether it sees the per-type breakdown
        ("GET", "/api/v1/metrics-info") => tool_metrics(k, &args()),
        ("GET", "/api/v1/audit") => {
            need_auth()?;
            tool_audit_report(k, &args())
        }
        ("GET", "/api/v1/backups") => {
            need_auth()?;
            tool_list_backups(db_path)
        }
        ("GET", "/api/v1/sources") => {
            need_auth()?;
            crate::sources::service::tool_sources_list(k, &args())
        }
        ("POST", "/api/v1/sources/discover") => {
            need_auth()?;
            crate::sources::service::tool_sources_discover(k, &args(), db_path)
        }
        ("POST", "/api/v1/sources/schema-history") => {
            need_auth()?;
            crate::sources::service::tool_source_schema_history(k, &args())
        }
        ("POST", "/api/v1/sources/schema-tables") => {
            need_auth()?;
            crate::sources::service::tool_source_schema_tables(k, &args())
        }
        ("POST", "/api/v1/sources/profiles") => {
            need_auth()?;
            crate::sources::service::tool_sources_profiles(k, &args(), db_path)
        }
        ("POST", "/api/v1/sources/drift") => {
            need_auth()?;
            crate::sources::checks::tool_source_drift_preview(k, &args())
        }
        ("POST", "/api/v1/sources/import") => {
            need_auth()?;
            crate::sources::import::tool_sources_import(k, &args(), db_path)
        }
        ("POST", "/api/v1/sources/resolve") => {
            need_auth()?;
            crate::sources::resolve::tool_sources_resolve(k, &args(), db_path)
        }
        ("GET", "/api/v1/sources/entity-claims") => {
            need_auth()?;
            crate::sources::resolve::tool_entity_claims(k, &args())
        }
        ("GET", "/api/v1/sources/p2-connectors") => {
            need_auth()?;
            Ok(serde_json::json!({ "connectors": aikoql_p2_connectors::list_p2_connectors() }))
        }
        ("POST", "/api/v1/sources/p2-connect") => {
            need_auth()?;
            let subj = scoped()?;
            if !subj.roles.iter().any(|r| r == "admin") {
                return Err("ACCESS_DENIED: admin role required to test/connect P2 sources".into());
            }
            let a = args();
            let mut res = crate::sources::p2_live::test_p2_connection(&a)?;
            if a.get("save").and_then(J::as_bool).unwrap_or(false) {
                let kind = res["kind"].as_str().unwrap_or("p2");
                let name = res["name"].as_str().unwrap_or(kind);
                let saved = crate::sources::p2_live::save_p2_config(k, &a, name, kind)?;
                res["saved"] = saved;
            }
            Ok(res)
        }
        ("GET", "/api/v1/sources/p2-saved") => {
            need_auth()?;
            crate::sources::p2_live::list_saved_p2_connections(k, &args())
        }
        ("POST", "/api/v1/sources/p2-remove") => {
            need_auth()?;
            let subj = scoped()?;
            if !subj.roles.iter().any(|r| r == "admin") {
                return Err("ACCESS_DENIED: admin role required to remove P2 sources".into());
            }
            crate::sources::p2_live::remove_saved_p2_connection(k, &args())
        }
        ("POST", "/api/v1/sources/entity-related-docs") => {
            need_auth()?;
            crate::sources::resolve::tool_entity_related_docs(k, &args())
        }
        ("POST", "/api/v1/sources/proposals") => {
            need_auth()?;
            crate::sources::proposals::tool_sources_proposals(k, &args(), db_path)
        }
        ("POST", "/api/v1/sources/ontology") => {
            need_auth()?;
            crate::sources::ontology::tool_sources_ontology(k, &args(), db_path)
        }
        ("POST", "/api/v1/sources/register") => {
            need_auth()?;
            crate::sources::registry::tool_source_register(k, &args(), db_path)
        }
        ("POST", "/api/v1/sources/update") => {
            need_auth()?;
            crate::sources::registry::tool_source_update(k, &args(), db_path)
        }
        ("POST", "/api/v1/sources/remove") => {
            need_auth()?;
            crate::sources::registry::tool_source_remove(k, &args(), db_path)
        }
        ("POST", "/api/v1/chat") => {
            need_auth()?;
            crate::chat::tool_chat(k, &args(), db_path)
        }
        ("GET", "/api/v1/chat/config") => {
            need_auth()?;
            Ok(crate::chat::chat_config())
        }
        ("GET", "/api/v1/chat/key-envelope") => {
            need_auth()?;
            crate::chat::envelope::issue_key()
        }
        ("POST", "/api/v1/chat/connect") => {
            need_auth()?;
            crate::chat::connect_model(body)
        }
        ("POST", "/api/v1/chat/disconnect") => {
            need_auth()?;
            Ok(crate::chat::disconnect_model())
        }
        ("POST", "/api/v1/intelligence/query") => {
            need_auth()?;
            let caller = intelligence_subject()?;
            let request = intelligence_request_body(body)?;
            let result = crate::intelligence::query_for_session(
                k,
                &caller,
                &request.to_string(),
                intelligence_subject,
            );
            let outcome = match result.as_ref().ok().and_then(|r| r["status"].as_str()) {
                Some("preview_ready") => "preview",
                Some("completed") => "execute",
                Some("refused") => "refused",
                _ => "error",
            };
            let context_id = result
                .as_ref()
                .ok()
                .and_then(|payload| payload["validation"]["context_snapshot_id"].as_str())
                .unwrap_or("unavailable");
            let tenant_ref = caller
                .tenant
                .as_deref()
                .map(|tenant| {
                    use sha2::Digest;
                    sha2::Sha256::digest(tenant.as_bytes())[..8]
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>()
                })
                .unwrap_or_else(|| "global".into());
            crate::audit::audit_log(
                db_path,
                &caller.name,
                "intelligence_query",
                outcome,
                &format!("tenant_ref={tenant_ref} context_snapshot_id={context_id}"),
            );
            result
        }
        ("POST", "/api/v1/intelligence/ask") => {
            need_auth()?;
            let caller = intelligence_subject()?;
            let input = intelligence_request_body(body)?;
            let result = crate::intelligence::studio_ask(k, &caller, &input, intelligence_subject);
            let outcome = match result
                .as_ref()
                .ok()
                .and_then(|r| r["execution"]["kind"].as_str())
            {
                Some("database_rows") => "execute",
                Some("document_evidence") => "evidence",
                _ => "refused",
            };
            crate::audit::audit_log(db_path, &caller.name, "intelligence_ask", outcome, "");
            result
        }
        ("POST", "/api/v1/intelligence/verify") => {
            need_auth()?;
            let caller = intelligence_subject()?;
            let input = intelligence_request_body(body)?;
            let result = crate::intelligence::verify_and_cache_query(k, &caller, &input);
            let outcome = if result.is_ok() {
                "verified"
            } else {
                "refused"
            };
            crate::audit::audit_log(db_path, &caller.name, "intelligence_verify", outcome, "");
            result
        }
        ("GET", "/api/v1/intelligence/policy") => {
            need_auth()?;
            let caller = intelligence_subject()?;
            crate::intelligence::get_tenant_llm_policy(k, &caller)
        }
        ("PUT", "/api/v1/intelligence/policy") => {
            need_auth()?;
            let caller = intelligence_subject()?;
            if !caller.roles.iter().any(|r| r == "admin") {
                return Err("forbidden: admin role required to update tenant LLM policy".into());
            }
            let input = intelligence_request_body(body)?;
            let result = crate::intelligence::set_tenant_llm_policy(k, &caller, &input);
            let outcome = if result.is_ok() { "updated" } else { "refused" };
            crate::audit::audit_log(db_path, &caller.name, "intelligence_policy", outcome, "");
            result
        }
        ("GET", "/api/v1/chat/status") => {
            need_auth()?;
            Ok(crate::chat::chat_status())
        }
        ("GET", "/api/v1/tenants") => {
            need_auth()?;
            // what the console offers in its tenant picker: an admin every tenant the data
            // holds, anyone else the tenants they were given
            let tenants = match tenant_access(token, sessions) {
                Some(TenantAccess::Only(ts)) => ts,
                _ => tenants_in_data(k)?,
            };
            Ok(json!({ "tenants": tenants }))
        }
        ("GET", "/api/v1/ontology") => {
            need_auth()?;
            tool_get_ontology(k, &args())
        }
        ("GET", "/api/v1/ontology/context") => {
            need_auth()?;
            crate::tools::tool_ontology_context(k, &args())
        }
        ("POST", "/api/v1/ontology/search") => {
            need_auth()?;
            crate::tools::tool_ontology_search(k, &args())
        }
        ("POST", "/api/v1/ontology/describe") => {
            need_auth()?;
            crate::tools::tool_describe_class(k, &args())
        }
        ("POST", "/api/v1/ontology/path") => {
            need_auth()?;
            crate::tools::tool_relationship_path(k, &args())
        }
        ("POST", "/api/v1/ontology/plan") => {
            need_auth()?;
            crate::tools::tool_query_plan(k, &args())
        }
        ("GET", "/api/v1/capability-manifest") => {
            need_auth()?;
            crate::tools::tool_capability_manifest(k, &args())
        }
        ("POST", "/api/v1/experiences/distill") => {
            need_auth()?;
            let mut a = args();
            if let Some(obj) = a.as_object_mut() {
                let has_lesson = obj
                    .get("lesson")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.trim().is_empty());
                if !has_lesson {
                    let goal = obj
                        .get("goal")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim();
                    let outcome = obj
                        .get("outcome")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim();
                    if !goal.is_empty() && !outcome.is_empty() {
                        obj.insert(
                            "lesson".to_string(),
                            json!(format!("When attempting '{goal}', outcome was: {outcome}")),
                        );
                    }
                }
            }
            audited(db_path, "record_experience", &a, |a| {
                crate::tools::tool_record_experience(k, a)
            })
        }
        ("POST", "/api/v1/experiences/search") => {
            need_auth()?;
            crate::tools::tool_find_experiences(k, &args())
        }
        ("POST", "/api/v1/ontology") => {
            need_auth()?;
            audited(db_path, "save_ontology", &args(), |a| {
                tool_save_ontology(k, a)
            })
        }
        ("POST", "/api/v1/discover-ontology") => {
            need_auth()?;
            audited(db_path, "discover_ontology", &args(), |a| {
                tool_discover_ontology(k, a)
            })
        }
        ("POST", "/api/v1/ontology/validate") => {
            need_auth()?;
            crate::tools::tool_validate_ontology(k, &args())
        }
        ("POST", "/api/v1/ontology/history") => {
            need_auth()?;
            crate::tools::governance::tool_ontology_history(k, &args())
        }
        ("POST", "/api/v1/ontology/diff") => {
            need_auth()?;
            crate::tools::governance::tool_ontology_diff(k, &args())
        }
        ("POST", "/api/v1/ontology/edit") => {
            need_auth()?;
            audited(db_path, "ontology_edit", &args(), |a| {
                crate::tools::governance::tool_ontology_edit(k, a)
            })
        }
        ("POST", "/api/v1/metrics/query") => {
            need_auth()?;
            crate::metric_query::tool_metric_query(k, &args(), db_path)
        }
        ("POST", "/api/v1/metrics/answerable") => {
            need_auth()?;
            crate::metric_query::tool_metric_answerable(k, &args(), db_path)
        }
        ("POST", "/api/v1/ontology/certification") => {
            need_auth()?;
            crate::tools::governance::tool_certification_status(k, &args())
        }
        ("POST", "/api/v1/ontology/certify") => {
            need_auth()?;
            audited(db_path, "certify_element", &args(), |a| {
                crate::tools::governance::tool_certify_element(k, a)
            })
        }
        ("POST", "/api/v1/ontology/review") => {
            need_auth()?;
            audited(db_path, "review_proposal", &args(), |a| {
                crate::tools::governance::tool_review_proposal(k, a)
            })
        }
        ("POST", "/api/v1/ontology/review-run") => {
            need_auth()?;
            crate::tools::governance::tool_review_run(k, &args())
        }
        ("POST", "/api/v1/ontology/adopt") => {
            need_auth()?;
            audited(db_path, "adopt_term", &args(), |a| {
                crate::tools::governance::tool_adopt_term(k, a)
            })
        }
        ("POST", "/api/v1/ontology/rollback") => {
            need_auth()?;
            audited(db_path, "rollback_ontology", &args(), |a| {
                crate::tools::governance::tool_rollback_ontology(k, a)
            })
        }

        ("GET", p) if p.starts_with("/api/v1/schema") => {
            need_auth()?;
            schema_endpoint(k, &scoped()?)
                .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))
        }
        ("GET", p) if p.starts_with("/api/v1/graph") => {
            need_auth()?;
            // P3-M1 (auth006): graph executes as the session principal, in the checked tenant.
            graph_api(k, path, &scoped()?)
                .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))
        }

        ("GET", "/api/v1/compliance") => {
            need_auth()?;
            tool_compliance_report(k)
        }
        ("GET", p) if p.starts_with("/api/v1/evidence/") => {
            need_auth()?;
            let mut a = args();
            a["framework"] = json!(p.trim_start_matches("/api/v1/evidence/"));
            tool_evidence_pack(k, &a)
        }
        ("GET", "/api/v1/list-programs") => {
            need_auth()?;
            tool_list_programs(k, &args())
        }
        ("GET", "/api/v1/list-agents") => {
            need_auth()?;
            tool_list_agents(k, &args())
        }
        ("GET", "/api/v1/list-connectors") => {
            need_auth()?;
            tool_list_connectors(k, &args())
        }
        ("GET", "/api/v1/list-views") => {
            need_auth()?;
            tool_list_views(k, &args())
        }
        ("GET", "/api/v1/list-reports") => {
            need_auth()?;
            tool_list_reports(k, &args())
        }
        ("GET", "/api/v1/list-benchmarks") => {
            need_auth()?;
            tool_list_benchmarks(k, &args())
        }
        ("GET", "/api/v1/prove") => {
            need_auth()?;
            tool_prove(k, &args())
        }
        ("GET", p) if p.starts_with("/api/v1/explain/") => {
            need_auth()?;
            let hex = p.strip_prefix("/api/v1/explain/").unwrap_or("");
            tool_explain(
                k,
                &with_principal(json!({"koid": hex}), token, sessions, tenant),
            )
        }
        ("GET", p) if p.starts_with("/api/v1/get/") => {
            need_auth()?;
            let hex = p.strip_prefix("/api/v1/get/").unwrap_or("");
            tool_get(
                k,
                &with_principal(json!({"koid": hex}), token, sessions, tenant),
            )
        }
        ("GET", p) if p.starts_with("/api/v1/trace/") => {
            need_auth()?;
            let hex = p.strip_prefix("/api/v1/trace/").unwrap_or("");
            tool_trace(
                k,
                &with_principal(json!({"koid": hex}), token, sessions, tenant),
            )
        }

        ("POST", "/api/v1/remember") => {
            need_auth()?;
            let args = args();
            let r = tool_remember(k, &args)?;
            // S-8 (POC-4): the studio's manual Save Ontology flow — a
            // remembered Ontology KO republishes the compile-time registry.
            if args.get("type_name").and_then(|t| t.as_str()) == Some("Ontology") {
                crate::http::refresh_ontologies(k);
            }
            Ok(r)
        }
        ("POST", "/api/v1/forget") => {
            need_auth()?;
            crate::tools::knowledge::tool_forget_at(k, &args(), Some(db_path))
        }
        ("POST", "/api/v1/evolve") => {
            need_auth()?;
            tool_evolve(k, &args())
        }
        ("POST", "/api/v1/verify") => {
            need_auth()?;
            tool_verify(k, &args())
        }
        ("POST", "/api/v1/find-similar") => {
            need_auth()?;
            tool_find_similar(k, &args())
        }
        ("POST", "/api/v1/aikoql") => {
            need_auth()?;
            tool_aikoql(k, &args())
        }
        ("POST", "/api/v1/relate") => {
            need_auth()?;
            tool_relate(k, &args())
        }
        ("POST", "/api/v1/traverse") => {
            need_auth()?;
            tool_traverse(k, &args())
        }
        ("POST", "/api/v1/explain") => {
            need_auth()?;
            tool_explain(k, &args())
        }
        ("POST", "/api/v1/prove") => {
            need_auth()?;
            tool_prove(k, &args())
        }
        ("POST", "/api/v1/deploy-program") => {
            need_auth()?;
            tool_deploy_program(k, &args())
        }
        ("POST", "/api/v1/execute-program") => {
            need_auth()?;
            tool_execute_program(k, &args())
        }
        ("POST", "/api/v1/list-programs") => {
            need_auth()?;
            tool_list_programs(k, &args())
        }
        ("POST", "/api/v1/deploy-policy") => {
            need_auth()?;
            tool_deploy_policy(k, &args())
        }
        ("POST", "/api/v1/evaluate-policies") => {
            need_auth()?;
            tool_evaluate_policies(k, &args())
        }
        ("POST", "/api/v1/deploy-workflow") => {
            need_auth()?;
            tool_deploy_workflow(k, &args())
        }
        ("POST", "/api/v1/deploy-trigger") => {
            need_auth()?;
            tool_deploy_trigger(k, &args())
        }
        ("POST", "/api/v1/add-dependency") => {
            need_auth()?;
            tool_add_dependency(k, &args())
        }
        ("POST", "/api/v1/deploy-agent") => {
            need_auth()?;
            tool_deploy_agent(k, &args())
        }
        ("POST", "/api/v1/list-agents") => {
            need_auth()?;
            tool_list_agents(k, &args())
        }
        ("POST", "/api/v1/execute-agent") => {
            need_auth()?;
            tool_execute_agent(k, &args())
        }
        ("POST", "/api/v1/deploy-connector") => {
            need_auth()?;
            tool_deploy_connector(k, &args())
        }
        ("POST", "/api/v1/list-connectors") => {
            need_auth()?;
            tool_list_connectors(k, &args())
        }
        ("POST", "/api/v1/deploy-view") => {
            need_auth()?;
            tool_deploy_view(k, &args())
        }
        ("POST", "/api/v1/list-views") => {
            need_auth()?;
            tool_list_views(k, &args())
        }
        ("POST", "/api/v1/deploy-report") => {
            need_auth()?;
            tool_deploy_report(k, &args())
        }
        ("POST", "/api/v1/list-reports") => {
            need_auth()?;
            tool_list_reports(k, &args())
        }
        ("POST", "/api/v1/deploy-benchmark") => {
            need_auth()?;
            tool_deploy_benchmark(k, &args())
        }
        ("POST", "/api/v1/list-benchmarks") => {
            need_auth()?;
            tool_list_benchmarks(k, &args())
        }
        ("POST", "/api/v1/execute-workflow") => {
            need_auth()?;
            tool_execute_workflow(k, &args())
        }
        ("POST", "/api/v1/check-triggers") => {
            need_auth()?;
            tool_check_triggers(k)
        }
        ("POST", "/api/v1/reason") => {
            need_auth()?;
            tool_reason(k, &args())
        }
        ("POST", "/api/v1/infer") => {
            need_auth()?;
            tool_infer(k, &args())
        }
        ("POST", "/api/v1/predict") => {
            need_auth()?;
            tool_predict(k, &args())
        }
        ("POST", "/api/v1/job-status") => {
            need_auth()?;
            tool_job_status(k, &args())
        }
        ("POST", "/api/v1/approve-job") => {
            need_auth()?;
            tool_approve_job(k, &args())
        }
        ("POST", "/api/v1/documents") => {
            need_auth()?;
            tool_document_ingest(k, &args(), db_path)
        }
        ("GET", "/api/v1/list-documents") => {
            need_auth()?;
            tool_document_list(k, &args())
        }
        ("GET", p) if p.starts_with("/api/v1/documents/") && p.ends_with("/status") => {
            need_auth()?;
            let koid_hex = p
                .strip_prefix("/api/v1/documents/")
                .unwrap_or("")
                .strip_suffix("/status")
                .unwrap_or("");
            tool_document_status(
                k,
                &with_principal(json!({"koid": koid_hex}), token, sessions, tenant),
                db_path,
            )
        }
        ("POST", "/api/v1/documents/compile") => {
            need_auth()?;
            tool_document_compile(k, &args(), db_path)
        }
        ("POST", "/api/v1/documents/commit") => {
            need_auth()?;
            crate::tools::doc_graph::tool_document_commit(k, &args(), db_path)
        }
        ("POST", "/api/v1/documents/uncommit") => {
            need_auth()?;
            crate::tools::doc_graph::tool_document_uncommit(k, &args())
        }
        ("GET", "/api/v1/documents/objects") => {
            need_auth()?;
            crate::tools::doc_graph::tool_document_objects(k, &args())
        }
        ("POST", "/api/v1/backup") => {
            need_auth()?;
            tool_backup(k, db_path, admin)
        }
        ("POST", "/api/v1/restore") => {
            need_auth()?;
            tool_restore(k, &args(), admin, db_path)
        }
        ("POST", "/api/v1/verify-backup") => {
            need_auth()?;
            tool_verify_backup(&args(), db_path)
        }
        ("POST", "/api/v1/eval/recall") => {
            need_auth()?;
            tool_eval_recall(k, &args())
        }
        ("POST", "/api/v1/eval/staleness") => {
            need_auth()?;
            tool_eval_staleness(k, &args())
        }
        ("POST", "/api/v1/eval/contradictions") => {
            need_auth()?;
            tool_eval_contradictions(k, &args())
        }

        // Agent Knowledge Interface (MRFC-0070)
        ("POST", "/api/v1/agent/compile-context") => {
            need_auth()?;
            tool_compile_context(k, &args(), db_path)
        }
        ("POST", "/api/v1/agent/reconcile") => {
            need_auth()?;
            tool_reconcile(k, &args(), db_path)
        }
        ("POST", "/api/v1/agent/connector-bridge") => {
            need_auth()?;
            tool_connector_bridge(k, &args())
        }
        ("POST", "/api/v1/agent/filter-secrets") => {
            need_auth()?;
            tool_filter_secrets(k, &args(), db_path)
        }
        ("POST", "/api/v1/agent/explain-component") => {
            need_auth()?;
            tool_explain_component(k, &args(), db_path)
        }
        ("POST", "/api/v1/agent/explain-decision") => {
            need_auth()?;
            tool_explain_decision(k, &args(), db_path)
        }
        ("POST", "/api/v1/agent/trace-requirement") => {
            need_auth()?;
            tool_trace_requirement(k, &args(), db_path)
        }
        ("POST", "/api/v1/agent/find-conflicts") => {
            need_auth()?;
            tool_find_conflicts(k, &args(), db_path)
        }
        ("POST", "/api/v1/conflicts/resolve") => {
            need_auth()?;
            crate::tools::tool_resolve_conflict(k, &args())
        }
        ("POST", "/api/v1/conflicts/resolve-by-authority") => {
            need_auth()?;
            crate::tools::tool_resolve_conflict_by_authority(k, &args())
        }
        ("POST", "/api/v1/agent/find-stale") => {
            need_auth()?;
            tool_find_stale(k, &args(), db_path)
        }
        ("POST", "/api/v1/agent/validate-change") => {
            need_auth()?;
            tool_validate_change(k, &args(), db_path)
        }
        ("POST", "/api/v1/agent/propose-update") => {
            need_auth()?;
            tool_propose_update(k, &args(), db_path)
        }

        // Memory tools (MRFC-0070)
        ("POST", "/api/v1/agent/memory-evidence-store") => {
            need_auth()?;
            tool_append_memory_evidence(k, &args())
        }
        ("POST", "/api/v1/admin/memory-lexical-backfill") => {
            need_auth()?;
            tool_memory_lexical_backfill(k, &args(), admin)
        }
        ("POST", "/api/v1/agent/memory-evidence-search") => {
            need_auth()?;
            tool_search_memory_evidence(k, &args())
        }
        ("POST", "/api/v1/agent/memory-evidence-context") => {
            need_auth()?;
            tool_walk_memory_context(k, &args())
        }
        ("POST", "/api/v1/agent/memory-evidence-assess") => {
            need_auth()?;
            tool_assess_memory_evidence(k, &args())
        }
        ("POST", "/api/v1/agent/memory-search") => {
            need_auth()?;
            tool_memory_search(k, &args())
        }
        ("POST", "/api/v1/agent/memory-store") => {
            need_auth()?;
            tool_memory_store(k, &args())
        }
        ("POST", "/api/v1/agent/memory-update") => {
            need_auth()?;
            tool_memory_update(k, &args())
        }
        ("POST", "/api/v1/agent/memory-delete") => {
            need_auth()?;
            tool_memory_delete(k, &args())
        }

        _ => Err("Not Found".into()),
    }
}

/// The tenant is REST routing metadata, already checked by the tenant gate.
/// Preserve the strict payload contract by rejecting duplicate top-level keys
/// before removing it; every other key reaches the intelligence parser.
fn intelligence_request_body(body: &str) -> Result<J, String> {
    use serde::de::{Error, MapAccess, Visitor};
    struct Body;
    impl<'de> Visitor<'de> for Body {
        type Value = J;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an intelligence request object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut input: A) -> Result<J, A::Error> {
            let mut fields = serde_json::Map::new();
            while let Some((key, value)) = input.next_entry::<String, J>()? {
                if fields.insert(key, value).is_some() {
                    return Err(A::Error::custom("duplicate request field"));
                }
            }
            fields.remove("tenant");
            Ok(J::Object(fields))
        }
    }

    let mut parser = serde_json::Deserializer::from_str(body);
    let invalid = |_| {
        "invalid intelligence request: expected a single object without duplicate fields"
            .to_string()
    };
    let value = serde::Deserializer::deserialize_map(&mut parser, Body).map_err(invalid)?;
    parser.end().map_err(invalid)?;
    Ok(value)
}

// ---------------------------------------------------------------------------
// Enterprise (Task 8): the admin API — /api/license plus the user routes.
// Root-level paths (outside /api/v1, which stays the untouched v0.4.0
// surface) and outside route_v1's rate limiter, like the rest of the
// root surface. The T6 admin-only gate applies directly here: these routes
// are never in route_v1's POST-only gate.
// ---------------------------------------------------------------------------

/// The admin API: GET /api/license (any authenticated session) and
/// GET/POST /api/users plus PUT /api/users/{sub}/roles (admin only).
pub fn route_admin(
    method: &str,
    route: &str,
    body: &str,
    sessions: &Mutex<HashMap<String, crate::HttpSession>>,
    token: Option<&str>,
) -> (String, String, String) {
    let err = |code: u16, msg: String| json_response(code, &json!({"error": msg}));
    // Every route here needs an authenticated session — /api/license
    // included (the license state is not public).
    if let Err(msg) = check_auth(token, sessions) {
        return err(401, msg);
    }
    match (method, route) {
        // any authenticated session: the process license, or community
        ("GET", "/api/license") => json_response(200, &license_payload()),
        ("GET", "/api/users") => {
            if let Err(r) = admin_only(token, sessions) {
                return r;
            }
            let rows = match with_store(|s| s.list_users()) {
                Ok(rows) => rows,
                Err(r) => return r,
            };
            let users: Vec<J> = rows
                .iter()
                .map(|u| {
                    json!({
                        "id": u.id,
                        "sub": u.sub,
                        "name": u.name,
                        "roles": u.roles,
                        "tenants": u.tenants,
                        "created_at": u.created_at,
                    })
                })
                .collect();
            json_response(200, &json!({"users": users}))
        }
        ("POST", "/api/users") => {
            if let Err(r) = admin_only(token, sessions) {
                return r;
            }
            let j: J = match serde_json::from_str(body) {
                Ok(j) => j,
                Err(e) => return err(400, format!("bad JSON: {e}")),
            };
            let sub = match j
                .get("sub")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                Some(s) => s,
                None => return err(400, "missing sub".into()),
            };
            // Final review I-4: the bootstrap admin row is reserved — an
            // upsert here would overwrite it and brick the next restart's
            // seed INSERT.
            if sub == crate::users::ADMIN_SUB {
                return err(400, format!("reserved sub '{sub}'"));
            }
            let name = j.get("name").and_then(|v| v.as_str());
            let mut roles: Vec<String> = roles_of_json(&j).unwrap_or_default();
            // Final review I-3: v1 roles are {admin, viewer} — anything
            // else would pass check_rest as "not viewer" and grant writes.
            if let Err(r) = validate_roles(&roles) {
                return r;
            }
            // Final review N-1: an empty set (absent, [], or non-strings
            // only) must not fail open — it normalizes to viewer, the
            // stripped state (same as an unknown claim).
            if roles.is_empty() {
                roles = vec!["viewer".to_string()];
            }
            // checked before anything is written, so a refused create leaves no row
            let tenants = match j.get("tenants") {
                None => None,
                Some(t) => match tenants_of_json(t) {
                    Ok(t) => Some(t),
                    Err(r) => return r,
                },
            };
            match with_store(|s| {
                s.upsert_oidc_user(sub, name, &roles)?;
                if let Some(t) = &tenants {
                    s.set_tenants(sub, t)?;
                }
                s.tenants_of(sub)
            }) {
                Ok(t) => json_response(
                    200,
                    &json!({"data": {"sub": sub, "roles": roles, "tenants": t.unwrap_or_default()}}),
                ),
                Err(r) => r,
            }
        }
        ("PUT", p) if p.starts_with("/api/users/") && p.ends_with("/roles") => {
            if let Err(r) = admin_only(token, sessions) {
                return r;
            }
            let sub = p
                .trim_start_matches("/api/users/")
                .trim_end_matches("/roles");
            let j: J = match serde_json::from_str(body) {
                Ok(j) => j,
                Err(e) => return err(400, format!("bad JSON: {e}")),
            };
            let mut roles: Vec<String> = match roles_of_json(&j) {
                Some(r) => r,
                None => return err(400, "missing roles".into()),
            };
            // Final review I-3: v1 roles are {admin, viewer} — anything
            // else would pass check_rest as "not viewer" and grant writes.
            if let Err(r) = validate_roles(&roles) {
                return r;
            }
            // Final review N-1: an empty set must not fail open — it
            // normalizes to viewer, the stripped state.
            if roles.is_empty() {
                roles = vec!["viewer".to_string()];
            }
            match with_store(|s| {
                // the row must exist — a bare UPDATE would silently no-op
                if s.roles_of(sub)?.is_none() {
                    return Ok(None);
                }
                s.set_roles(sub, &roles)?;
                Ok(Some(()))
            }) {
                Ok(Some(())) => json_response(200, &json!({"data": {"sub": sub, "roles": roles}})),
                Ok(None) => json_response(404, &json!({"error": "user not found"})),
                Err(r) => r,
            }
        }
        ("PUT", p) if p.starts_with("/api/users/") && p.ends_with("/tenants") => {
            if let Err(r) = admin_only(token, sessions) {
                return r;
            }
            let sub = p
                .trim_start_matches("/api/users/")
                .trim_end_matches("/tenants");
            let j: J = match serde_json::from_str(body) {
                Ok(j) => j,
                Err(e) => return err(400, format!("bad JSON: {e}")),
            };
            let tenants = match j.get("tenants").map(tenants_of_json) {
                Some(Ok(t)) => t,
                Some(Err(r)) => return r,
                None => return err(400, "missing tenants".into()),
            };
            match with_store(|s| {
                Ok(if s.set_tenants(sub, &tenants)? {
                    s.tenants_of(sub)?
                } else {
                    None
                })
            }) {
                Ok(Some(t)) => json_response(200, &json!({"data": {"sub": sub, "tenants": t}})),
                Ok(None) => json_response(404, &json!({"error": "user not found"})),
                Err(r) => r,
            }
        }
        _ => json_response(404, &json!({"error": "Not Found"})),
    }
}

/// A wire `tenants` value: a list of valid tenant names, or a 400 that says what a name may be.
fn tenants_of_json(v: &J) -> Result<Vec<String>, (String, String, String)> {
    let bad = || {
        json_response(
            400,
            &json!({"error": "tenants must be a list of names of 1 to 128 characters, with no control characters or surrounding spaces, outside aikoql:"}),
        )
    };
    v.as_array()
        .ok_or_else(bad)?
        .iter()
        .map(|t| match t.as_str() {
            Some(t) if crate::users::valid_tenant(t) => Ok(t.to_string()),
            _ => Err(bad()),
        })
        .collect()
}

/// Task 8: the wire `roles` array of a user-route body — strings only.
/// None when the field is absent or not an array of strings.
fn roles_of_json(j: &J) -> Option<Vec<String>> {
    j.get("roles").and_then(|v| v.as_array()).map(|a| {
        a.iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect()
    })
}

/// Final review I-3: the admin API stores only v1 roles. An unknown value
/// would pass `check_rest` as "not viewer" (a write grant), so the
/// boundary refuses it with a 400.
fn validate_roles(roles: &[String]) -> Result<(), (String, String, String)> {
    for r in roles {
        if r != "admin" && r != "viewer" && r != "reader" {
            return Err(json_response(
                400,
                &json!({"error": format!("invalid role '{r}' (admin, viewer, or reader)")}),
            ));
        }
    }
    Ok(())
}

/// Task 8's admin-only gate: the session's LIVE store roles (a revocation
/// takes effect on the next call), admin required — the same check_rest
/// the T6 REST write gate uses. With no user store it refuses: only the
/// flag-gated enterprise surfaces (route_audit_export) reach here
/// store-less; community route_v1 calls check_rest directly.
fn admin_only(
    token: Option<&str>,
    sessions: &Mutex<HashMap<String, crate::HttpSession>>,
) -> Result<(), (String, String, String)> {
    if crate::session::users().is_none() {
        return Err(json_response(403, &json!({"error": "admin role required"})));
    }
    let roles = crate::http::live_roles(token, sessions).unwrap_or_default();
    crate::authz::check_rest(&roles, true)
        .map_err(|e| json_response(e.status(), &json!({"error": e.message()})))
}

/// Run `f` against the shared user store. The "user store unavailable"
/// error covers community mode (no multi-user store is ever opened there).
fn with_store<T>(
    f: impl FnOnce(&crate::users::UserStore) -> crate::users::UserResult<T>,
) -> Result<T, (String, String, String)> {
    let store = crate::session::users()
        .ok_or_else(|| json_response(500, &json!({"error": "user store unavailable"})))?;
    let guard = store.lock().unwrap(); // justified: Mutex poison is unrecoverable
    f(&guard).map_err(|e| {
        // PROD-2: the store refusing (a standby, a fenced node) is the
        // leader's to answer — 503, like the OAuth routes; a bad row is ours
        let status = match e {
            crate::users::UserError::Store(_) => 503,
            crate::users::UserError::Invalid(_) => 500,
        };
        json_response(status, &json!({"error": format!("user store: {e}")}))
    })
}

/// Task 9: GET /api/audit-export — the retention-trimmed audit log as a
/// JSONL attachment. Admin-only (the same T6/T8 gate); http.rs dispatches
/// here only under the audit-export license flag, so unlicensed servers
/// keep the v0.4.0 plain 404.
pub fn route_audit_export(
    sessions: &Mutex<HashMap<String, crate::HttpSession>>,
    token: Option<&str>,
    db_path: &str,
) -> (String, String, Vec<(String, String)>, String) {
    if let Err(msg) = check_auth(token, sessions) {
        let (s, ct, b) = json_response(401, &json!({"error": msg}));
        return (s, ct, Vec::new(), b);
    }
    if let Err(r) = admin_only(token, sessions) {
        let (s, ct, b) = r;
        return (s, ct, Vec::new(), b);
    }
    match crate::admin::audit_jsonl(db_path) {
        Ok(bytes) => (
            "200 OK".to_string(),
            "application/x-ndjson".to_string(),
            vec![(
                "Content-Disposition".to_string(),
                "attachment; filename=\"aikoql-audit.jsonl\"".to_string(),
            )],
            bytes,
        ),
        Err(e) => {
            let (s, ct, b) = json_response(500, &json!({"error": e}));
            (s, ct, Vec::new(), b)
        }
    }
}

/// Task 8: the /api/license payload — the license fields on the wire.
/// Community (no LICENSE_STATE) reports tier "community" with empty
/// org/features and no expiry.
fn license_payload() -> J {
    let Some(state) = crate::license::LICENSE_STATE.get() else {
        return json!({"tier": "community", "org": "", "features": [], "expires": null});
    };
    let features = crate::license::feature_flags(&state.features);
    let expires = state
        .expires
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    json!({"tier": "enterprise", "org": state.org, "features": features, "expires": expires})
}

pub fn cors_preflight() -> (String, String, String) {
    (
        "204 No Content".to_string(),
        "text/plain".to_string(),
        String::new(),
    )
}

pub fn cors_headers() -> Vec<(&'static str, &'static str)> {
    vec![
        ("Access-Control-Allow-Origin", "*"),
        ("Access-Control-Allow-Methods", "GET, POST, PUT, OPTIONS"),
        (
            "Access-Control-Allow-Headers",
            "Content-Type, Authorization",
        ),
    ]
}

/// Task 6: the mutating POST routes the role gate closes for viewers —
/// every POST in route_inner that writes. Fail-closed: the set must stay
/// complete. Read POSTs (aikoql MATCH, find-similar, traverse, explain,
/// prove, reason/infer/predict, evaluate-policies, job-status, list-*
/// twins, eval/*, agent/* reports) stay reachable.
fn is_write_route(path: &str, body: &str) -> bool {
    // aikoql is query-aware: a MATCH reads, every other statement writes.
    if path == "/api/v1/aikoql" {
        let q: J = serde_json::from_str(body).unwrap_or(J::Null);
        // the bound query: a `params` call parses as what it will run (an
        // unbindable one does not parse, so it counts as a write)
        let query = crate::params::tool_query(&q).unwrap_or_default();
        return !matches!(
            aikoql_compiler::parser::parse(&query),
            Ok(aikoql_compiler::parser::ast::Statement::Match(_))
        );
    }
    matches!(
        path,
        "/api/v1/ontology"
            | "/api/v1/admin/memory-lexical-backfill"
            | "/api/v1/ontology/edit"
            | "/api/v1/ontology/certify"
            | "/api/v1/ontology/review"
            | "/api/v1/ontology/adopt"
            | "/api/v1/ontology/interchange/adopt"
            | "/api/v1/ontology/rollback"
            | "/api/v1/discover-ontology"
            | "/api/v1/remember"
            | "/api/v1/forget"
            | "/api/v1/evolve"
            | "/api/v1/verify"
            | "/api/v1/relate"
            | "/api/v1/deploy-program"
            | "/api/v1/execute-program"
            | "/api/v1/deploy-policy"
            | "/api/v1/deploy-workflow"
            | "/api/v1/deploy-trigger"
            | "/api/v1/add-dependency"
            | "/api/v1/deploy-agent"
            | "/api/v1/execute-agent"
            | "/api/v1/deploy-connector"
            | "/api/v1/deploy-view"
            | "/api/v1/deploy-report"
            | "/api/v1/deploy-benchmark"
            | "/api/v1/execute-workflow"
            | "/api/v1/check-triggers"
            | "/api/v1/approve-job"
            | "/api/v1/documents"
            | "/api/v1/documents/compile"
            | "/api/v1/documents/commit"
            | "/api/v1/documents/uncommit"
            | "/api/v1/agent/memory-store"
            | "/api/v1/agent/memory-update"
            | "/api/v1/agent/memory-delete"
            | "/api/v1/sources/p2-connect"
            | "/api/v1/sources/p2-remove"
    )
}

/// Runs a governance act and writes its audit line: who, which act, and how it ended.
fn audited(
    db_path: &str,
    tool: &str,
    args: &J,
    act: impl FnOnce(&J) -> Result<J, String>,
) -> Result<J, String> {
    let who = args.get("subject").and_then(|s| s.as_str()).unwrap_or("");
    let tenant: String = match args.get("tenant").and_then(|t| t.as_str()) {
        Some(t) => t
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .take(64)
            .collect(),
        None => "-".into(),
    };
    let out = act(args);
    match &out {
        Ok(r) => {
            let version = r.get("version").and_then(|v| v.as_u64());
            let version = version.map_or("-".to_string(), |v| v.to_string());
            let detail = format!("rest tenant={tenant} version={version}");
            crate::audit::audit_log(db_path, who, tool, "ok", &detail)
        }
        Err(e) => {
            // a refusal quotes what was sent: the line keeps only its code
            let code = e
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                .find(|w| is_code(w))
                .unwrap_or("refused");
            let detail = format!("rest tenant={tenant}: {code}");
            crate::audit::audit_log(db_path, who, tool, "error", &detail)
        }
    }
    out
}

/// A diagnostic code as the server writes one: `ONT-<AREA>-<3 digits>` or `AIKOQL<4 digits>`.
fn is_code(w: &str) -> bool {
    let digits = |d: &str, n: usize| d.len() == n && d.bytes().all(|b| b.is_ascii_digit());
    match w.strip_prefix("ONT-").and_then(|r| r.split_once('-')) {
        Some((area, n)) => {
            !area.is_empty() && area.bytes().all(|b| b.is_ascii_uppercase()) && digits(n, 3)
        }
        None => w.strip_prefix("AIKOQL").is_some_and(|n| digits(n, 4)),
    }
}

/// Task 6: the REST routes the role gate keeps admin-only — the
/// storage-admin operations (tools/admin.rs).
fn is_admin_route(path: &str) -> bool {
    matches!(
        path,
        "/api/v1/backup"
            | "/api/v1/admin/memory-lexical-backfill"
            | "/api/v1/restore"
            | "/api/v1/verify-backup"
            | "/api/v1/sources"
            | "/api/v1/sources/discover"
            | "/api/v1/sources/schema-history"
            | "/api/v1/sources/schema-tables"
            | "/api/v1/sources/profiles"
            | "/api/v1/sources/drift"
            | "/api/v1/sources/ontology"
            | "/api/v1/sources/resolve"
            | "/api/v1/sources/import"
            | "/api/v1/sources/proposals"
            | "/api/v1/chat/config"
            | "/api/v1/chat/key-envelope"
            | "/api/v1/chat/connect"
            | "/api/v1/chat/disconnect"
            | "/api/v1/ontology/interchange/import"
            | "/api/v1/ontology/interchange/adopt"
            | "/api/v1/sources/register"
            | "/api/v1/sources/update"
            | "/api/v1/sources/remove"
            | "/api/v1/sources/p2-connect"
            | "/api/v1/sources/p2-saved"
            | "/api/v1/sources/p2-remove"
    )
}

fn json_response(code: u16, body: &J) -> (String, String, String) {
    let status = match code {
        200 => "200 OK",
        400 => "400 Bad Request",
        401 => "401 Unauthorized",
        403 => "403 Forbidden",
        404 => "404 Not Found",
        409 => "409 Conflict",
        413 => "413 Content Too Large",
        415 => "415 Unsupported Media Type",
        422 => "422 Unprocessable Content",
        429 => "429 Too Many Requests",
        502 => "502 Bad Gateway",
        503 => "503 Service Unavailable",
        _ => "500 Internal Server Error",
    };
    (
        status.to_string(),
        "application/json".to_string(),
        body.to_string(),
    )
}

fn check_auth(
    token: Option<&str>,
    sessions: &Mutex<HashMap<String, crate::HttpSession>>,
) -> Result<(), String> {
    let token = token.ok_or("login required")?;
    let guard = sessions.lock().unwrap(); // justified: Mutex poison is unrecoverable
    guard.get(token).ok_or("invalid session")?;
    Ok(())
}

/// Overwrite `subject`/`roles` in tool args with the authenticated Bearer
/// session's principal. REST tools must act as the token's identity, never a
/// body-declared subject — the body is untrusted input and could claim any
/// subject/roles otherwise (documents/compile was ACCESS_DENIED with an admin
/// token because tools defaulted to "mcp-agent" from the body).
fn with_principal(
    mut a: J,
    token: Option<&str>,
    sessions: &Mutex<HashMap<String, crate::HttpSession>>,
    tenant: Option<&str>,
) -> J {
    // REST is a network surface: the server, not the body, decides this
    if !a.is_object() {
        a = json!({});
    }
    a["confine_paths"] = json!(true);
    let Some(o) = a.as_object_mut() else {
        unreachable!("made an object above")
    };
    // the roles the user store holds now, not those of sign-in: a demotion reaches every tool
    // and without a live session the body names no one: the identity is never the caller's to write
    match crate::http::validate_token(token, sessions) {
        Some(s) => {
            o.insert("subject".into(), json!(s.name));
            o.insert("roles".into(), json!(s.roles));
        }
        None => {
            o.remove("subject");
            o.remove("roles");
        }
    }
    // the tenant the gate checked, and no other: a tool reads exactly what was allowed
    match tenant {
        Some(t) => o.insert("tenant".into(), json!(t)),
        None => o.remove("tenant"),
    };
    a
}

/// Every tenant a live object belongs to, sorted.
fn tenants_in_data(k: &Kernel) -> Result<Vec<String>, String> {
    let ctx = crate::KnowledgeContext::from(crate::Subject::with_roles("tenant-list", &["admin"]));
    let mut out = std::collections::BTreeSet::new();
    for (koid, _, _, state) in k.scan_heads().map_err(|e| e.to_string())? {
        if state == crate::LifecycleState::Deleted {
            continue;
        }
        if let Ok(ko) = k.get(ctx.clone(), &koid) {
            // the server's own namespace (its catalog) is not a tenant anyone picks
            if let Some(t) = ko.metadata.tenant.filter(|t| !t.starts_with("aikoql:")) {
                out.insert(t);
            }
        }
    }
    Ok(out.into_iter().collect())
}

/// What tenants a session may name: any (an admin, by live roles) or only those an admin gave
/// the user. Both are read on every call, so a change applies to the next request. A user the
/// store does not hold, or a store that cannot be read, has none.
enum TenantAccess {
    Any,
    Only(Vec<String>),
}

fn tenant_access(
    token: Option<&str>,
    sessions: &Mutex<HashMap<String, crate::HttpSession>>,
) -> Option<TenantAccess> {
    let roles = crate::http::live_roles(token, sessions)?;
    if roles.iter().any(|r| r == "admin") {
        return Some(TenantAccess::Any);
    }
    // justified: Mutex poison is unrecoverable
    let user = sessions.lock().unwrap().get(token?)?.username.clone();
    let tenants = crate::session::users()
        // justified: Mutex poison is unrecoverable
        .and_then(|s| s.lock().unwrap().tenants_of(&user).ok().flatten())
        .unwrap_or_default();
    Some(TenantAccess::Only(tenants))
}

/// The tenant a call names. A GET names it in its query string, once; anything else in its JSON
/// body, as a non-empty string (null is none). An empty query value is none, as the console
/// sends it.
pub(crate) fn requested_tenant(
    method: &str,
    path: &str,
    body: &J,
) -> Result<Option<String>, &'static str> {
    let in_query: Vec<String> = path
        .split_once('?')
        .map(|(_, q)| q)
        .unwrap_or("")
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .filter(|(k, _)| *k == "tenant")
        .map(|(_, v)| crate::http::url_decode(v))
        .collect();
    if method == "GET" {
        return match in_query.as_slice() {
            [] => Ok(None),
            [t] if t.is_empty() => Ok(None),
            [t] => Ok(Some(t.clone())),
            _ => Err("invalid tenant: name one tenant"),
        };
    }
    if !in_query.is_empty() {
        return Err("invalid tenant: name the tenant in the request body");
    }
    match body.get("tenant") {
        None | Some(J::Null) => Ok(None),
        Some(J::String(t)) if !t.is_empty() => Ok(Some(t.clone())),
        Some(_) => Err("invalid tenant: must be a non-empty string when provided"),
    }
}

/// The REST tenant check: the tenant a call names (see [`requested_tenant`]), if the signed-in
/// user may use it. A call with no session passes through, to be refused by its route.
pub(crate) fn tenant_gate(
    method: &str,
    path: &str,
    body: &str,
    token: Option<&str>,
    sessions: &Mutex<HashMap<String, crate::HttpSession>>,
    db_path: &str,
) -> Result<Option<String>, (u16, J)> {
    let body: J = serde_json::from_str(body).unwrap_or(J::Null);
    let tenant = requested_tenant(method, path, &body).map_err(|e| (400, json!({ "error": e })))?;
    let access = tenant_access(token, sessions);
    let route = path.split('?').next().unwrap_or(path);
    if let (None, Some(TenantAccess::Only(ts))) = (&tenant, &access) {
        if !ts.is_empty()
            && !matches!(
                route,
                "/api/v1/tenants" | "/api/v1/openapi.json" | "/api/v1/abi-version"
            )
        {
            let user = token
                .and_then(|t| sessions.lock().unwrap().get(t).map(|s| s.username.clone()))
                .unwrap_or_default();
            crate::audit::audit_log(
                db_path,
                &user,
                "rest",
                "denied:tenant",
                "403: tenant required",
            );
            return Err((403, json!({"error": "tenant required"})));
        }
    }
    if let (Some(t), Some(access)) = (&tenant, access) {
        let allowed = match access {
            TenantAccess::Any => true,
            TenantAccess::Only(ts) => ts.contains(t),
        };
        if !allowed {
            // justified: Mutex poison is unrecoverable
            let user = token
                .and_then(|t| sessions.lock().unwrap().get(t).map(|s| s.username.clone()))
                .unwrap_or_default();
            let detail = format!(
                "403: tenant {} not allowed",
                crate::session::shown_tenant(Some(t))
            );
            crate::audit::audit_log(db_path, &user, "rest", "denied:tenant", &detail);
            return Err((403, json!({"error": "tenant not allowed"})));
        }
    }
    Ok(tenant)
}

fn openapi_spec() -> Result<J, String> {
    Ok(json!({
        "openapi": "3.0.3",
        "info": {"title": "Aikoql API", "version": "1.0.0"},
        "servers": [{"url": "/api/v1"}],
        "paths": {
            "/remember": {"post": {"summary": "Create/update KO"}},
            "/get/{koid}": {"get": {"summary": "Fetch KO by KOID"}},
            "/find-similar": {"post": {"summary": "Hybrid search"}},
            "/aikoql": {"post": {"summary": "Execute aikoql"}},
            "/intelligence/query": {"post": {"summary": "Preview or run a bounded read-only KOQL query"}},
            "/intelligence/ask": {"post": {"summary": "Return database rows or caller-visible document evidence"}},
            "/relate": {"post": {"summary": "Create relationship"}},
            "/traverse": {"post": {"summary": "Walk graph"}},
            "/reason": {"post": {"summary": "Class B: reason"}},
            "/infer": {"post": {"summary": "Class B: infer"}},
            "/predict": {"post": {"summary": "Class B: predict"}},
            "/backup": {"post": {"summary": "Create backup"}},
            "/restore": {"post": {"summary": "Live restore is unavailable; stop the server and use the offline CLI"}},
            "/schema": {"get": {"summary": "Schema discovery"}},
            "/tenants": {"get": {"summary": "Tenants the caller may name"}},
            "/graph": {"get": {"summary": "Graph data"}},
            "/ontology": {"get": {"summary": "The scope's active ontology"},
                          "post": {"summary": "Save the ontology as its next version"}},
            "/ontology/interchange/export": {"post": {"summary": "Export a fully readable ontology with its loss report"}},
            "/ontology/interchange/import": {"post": {"summary": "Preview or record untrusted ontology proposals from a data model"}},
            "/ontology/interchange/adopt": {"post": {"summary": "Atomically adopt a reviewed import proposal batch"}},
            "/ontology/validate": {"post": {"summary": "Check an ontology without saving it"}},
            "/metrics/query": {"post": {"summary": "Answer a metric question over the published ontology"}},
            "/metrics/answerable": {"post": {"summary": "Whether a metric question could be answered, reading no row"}},
            "/ontology/history": {"post": {"summary": "Ontology versions with their impact reports and decisions"}},
            "/ontology/certification": {"post": {"summary": "Certification status of the ontology's elements"}},
            "/ontology/certify": {"post": {"summary": "Certify, renew or revoke an element (reviewer)"}},
            "/ontology/review": {"post": {"summary": "Request review of, approve or reject a proposal"}},
            "/ontology/review-run": {"post": {"summary": "Page through an authorized run's proposals or one proposal's evidence"}},
            "/sources/schema-history": {"post": {"summary": "Page through one source table's schema revisions or read an exact revision; legacy: true reads unverified pre-provenance history"}},
            "/sources/schema-tables": {"post": {"summary": "Page through recorded source tables, including dropped tables; legacy: true lists unverified pre-provenance records"}},
            "/ontology/adopt": {"post": {"summary": "Adopt an approved term proposal"}},
            "/ontology/rollback": {"post": {"summary": "Reinstate an earlier version as the next one"}},
            "/openapi.json": {"get": {"summary": "This spec"}},
        }
    }))
}

#[cfg(test)]
mod restore_contract_tests {
    #[test]
    fn public_restore_descriptions_match_the_offline_only_contract() {
        let openapi = super::openapi_spec().unwrap();
        let summary = openapi["paths"]["/restore"]["post"]["summary"]
            .as_str()
            .unwrap();
        let tools = crate::tool_registry::tools_list();
        let restore = tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "restore")
            .unwrap();
        let description = restore["description"].as_str().unwrap();
        assert!(summary.contains("offline") && description.contains("offline"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interchange_graph_formats_are_available_through_authenticated_route() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-graph");
        let (saved, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": m3_def("shop", "Order")}),
        );
        assert_eq!(saved, "200 OK", "{body}");
        for format in ["jsonld", "rdf_turtle"] {
            let (status, body) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/export",
                serde_json::json!({"format": format, "allow_approximation": true, "allow_drop": true}),
            );
            assert_eq!(status, "200 OK", "{format}: {body}");
            assert_eq!(body["data"]["report"]["format"], format);
            assert!(!body["data"]["document"].is_null());
        }
    }

    #[test]
    fn interchange_ossie_yaml_export_uses_same_model_as_json() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-yaml-export");
        let mut def = m3_def("shop", "Order");
        def["classes"][0]["properties"] = serde_json::json!(["id"]);
        def["property_defs"] = serde_json::json!([{"name": "id", "value_type": "Int"}]);
        def["mappings"] = serde_json::json!([{"source": "pg", "physical_type": "orders",
            "class": "Order", "identity": ["id"]}]);
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": def}),
        );
        assert_eq!(status, "200 OK", "{body}");
        let (status, json) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology/interchange/export",
            serde_json::json!({"format": "ossie_0_3"}),
        );
        assert_eq!(status, "200 OK", "{json}");
        let (status, yaml) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology/interchange/export",
            serde_json::json!({"format": "ossie_0_3", "syntax": "yaml"}),
        );
        assert_eq!(status, "200 OK", "{yaml}");
        let text = yaml["data"]["document"].as_str().unwrap();
        let parsed = aikoql_ingestion::interchange::preflight_import(
            aikoql_ingestion::interchange::Format::Ossie03,
            text,
        )
        .unwrap();
        assert_eq!(parsed.document(), &json["data"]["document"]);
        assert_eq!(yaml["data"]["report"], json["data"]["report"]);
    }

    #[test]
    fn interchange_dbt_model_imports_entity_dimension_and_simple_metric_as_proposals() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-dbt");
        let source = crate::sources::testkit::sqlite_source("dbt_source", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let document = r#"version: 2
models:
  - name: orders
    semantic_model: true
    columns:
      - name: id
        data_type: integer
        entity: {type: primary}
      - name: total
        data_type: integer
        dimension: {type: categorical}
    metrics:
      - name: order_count
        type: simple
        agg: count
        expr: id
"#;
            let (status, body) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({
                    "format": "dbt_1_12", "document": document,
                    "source_bindings": {"orders": "dbt_source"}, "persist_proposals": true
                }),
            );
            assert_eq!(status, "200 OK", "{body}");
            assert_eq!(body["data"]["recorded"]["proposals"], 6);
            assert_eq!(body["data"]["report"]["format"], "dbt_1_12");
            assert!(crate::http::active_ontology_for(&k, None).is_none());
        });
    }

    #[test]
    fn interchange_dbt_expanded_dimensions_refuse_before_preview_or_persistence() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-dbt-expanded-budget");
        let source = crate::sources::testkit::sqlite_source("wide_source", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let mut columns = vec![serde_json::json!({"name": "id", "data_type": "integer"})];
            for index in 0..300 {
                columns.push(
                    serde_json::json!({"name": format!("d{index:03}_{}", "x".repeat(55)),
                    "data_type": "integer", "dimension": {"type": "categorical"}}),
                );
            }
            let metrics: Vec<_> = (0..300)
                .map(|index| {
                    serde_json::json!({
                        "name": format!("m{index}"), "type": "simple", "agg": "count", "expr": "id"
                    })
                })
                .collect();
            let document = serde_json::json!({"version": 2, "models": [{"name": "wide",
                "semantic_model": true, "columns": columns, "metrics": metrics}]})
            .to_string();
            for persist in [false, true] {
                let (status, body) = m3_call(
                    &k,
                    &db,
                    "POST",
                    "/api/v1/ontology/interchange/import",
                    serde_json::json!({
                        "format": "dbt_1_12", "document": document,
                        "source_bindings": {"wide": "wide_source"},
                        "persist_proposals": persist}),
                );
                assert_eq!(
                    status,
                    "413 Content Too Large",
                    "code={:?}, bytes={}",
                    body["error"]["code"],
                    body.to_string().len()
                );
                assert_eq!(body["error"]["code"], "INTERCHANGE_OUTPUT_TOO_LARGE");
            }
            for kind in [
                aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE,
                aikoql_kernel::knowledge::proposal::EVIDENCE_TYPE,
                aikoql_kernel::knowledge::proposal::RUN_TYPE,
            ] {
                assert!(
                    k.scan_by_type(&crate::Subject::with_roles("admin", &["admin"]), kind)
                        .unwrap()
                        .is_empty(),
                    "oversize import wrote {kind}"
                );
            }
        });
    }

    #[test]
    fn interchange_dbt_legacy_top_level_semantic_models_is_unsupported() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-dbt-legacy-layout");
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology/interchange/import",
            serde_json::json!({"format": "dbt_1_12",
                "document": "version: 2\nsemantic_models:\n  - name: orders\n    model: ref('orders')\n",
                "source_bindings": {}}),
        );
        assert_eq!(status, "415 Unsupported Media Type", "{body}");
        assert_eq!(body["error"]["code"], "INTERCHANGE_DBT_LAYOUT_UNSUPPORTED");
    }

    #[test]
    fn interchange_dbt_binding_names_only_embedded_models() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-dbt-bindings");
        let source = crate::sources::testkit::sqlite_source("dbt_source", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let (status, body) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({
                    "format": "dbt_1_12",
                    "document": "version: 2\nmodels:\n  - name: orders\n    semantic_model: true\n    columns:\n      - name: id\n        data_type: integer\n",
                    "source_bindings": {"orders": "dbt_source", "unknown": "dbt_source"},
                    "persist_proposals": true
                }),
            );
            assert_eq!(status, "400 Bad Request", "{body}");
            assert_eq!(body["error"]["code"], "INTERCHANGE_ARGUMENT_INVALID");
            assert!(crate::http::active_ontology_for(&k, None).is_none());
        });
    }

    #[test]
    fn interchange_import_preview_does_not_expose_bound_source_to_viewer() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-import-viewer");
        let source = crate::sources::testkit::sqlite_source("private_source", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let (status, body) = m3_call_as(
                &k,
                &db,
                &["viewer"],
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({
                    "format": "dbt_1_12",
                    "document": "version: 2\nmodels:\n  - name: orders\n    semantic_model: true\n    columns:\n      - name: id\n        data_type: integer\n",
                    "source_bindings": {"orders": "private_source"}
                }),
            );
            assert_eq!(status, "403 Forbidden", "{body}");
            assert!(!body.to_string().contains("private_source"));
            assert!(!body.to_string().contains("losses"));
        });
    }

    #[test]
    fn interchange_future_format_version_is_unsupported() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-version");
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology/interchange/import",
            serde_json::json!({
                "format": "ossie_0_3",
                "document": "version: 9.0.0\nname: shop\ndatasets:\n  - name: orders\n    source: orders\n"
            }),
        );
        assert_eq!(status, "415 Unsupported Media Type", "{body}");
        assert_eq!(body["error"]["code"], "INTERCHANGE_VERSION_UNSUPPORTED");
        assert!(
            body.get("losses").is_none(),
            "a version refusal has no construct report: {body}"
        );
    }

    #[test]
    fn interchange_unmapped_ontology_returns_complete_loss_report() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-unmapped");
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": m3_def("shop", "Unmapped")}),
        );
        assert_eq!(status, "200 OK", "{body}");
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology/interchange/export",
            serde_json::json!({"format": "ossie_0_3"}),
        );
        assert_eq!(status, "422 Unprocessable Content", "{body}");
        assert_eq!(body["error"]["code"], "INTERCHANGE_LOSS_REFUSED");
        assert_eq!(body["report"]["losses"][0]["reason_code"], "UNMAPPED_CLASS");
    }

    #[test]
    fn interchange_import_persists_only_proposals_with_imported_basis() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-proposals");
        let source = crate::sources::testkit::sqlite_source("pg", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let document = serde_json::json!({
                "version": "0.3.0.dev0",
                "name": "shop",
                "datasets": [{
                    "name": "orders",
                    "source": "orders",
                    "primary_key": ["id"],
                    "fields": [{"name": "id", "expression": {"sql": "\"id\""}, "datatype": "Integer"}]
                }]
            });
            let (status, body) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({
                    "format": "ossie_0_3",
                    "document": document.to_string(),
                    "source_bindings": {"orders": "pg"},
                    "persist_proposals": true
                }),
            );
            assert_eq!(status, "200 OK", "{body}");
            assert!(crate::http::active_ontology_for(&k, None).is_none());
            let proposals = k
                .scan_by_type(
                    &crate::Subject::with_roles("test", &["admin"]),
                    aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE,
                )
                .unwrap();
            assert_eq!(proposals.len(), 3);
            for ko in proposals {
                let proposal = aikoql_kernel::knowledge::proposal::ProposalDef::from_property_map(
                    &ko.properties,
                )
                .unwrap();
                assert_eq!(proposal.basis.as_str(), "imported_declaration");
                assert!(
                    proposal
                        .source_refs
                        .iter()
                        .any(|reference| reference.source == "pg"
                            && reference.snapshot.as_deref()
                                == body["data"]["report"]["source_digest"].as_str()),
                    "each candidate must carry its document and bound source: {proposal:?}"
                );
            }
        });
    }

    #[test]
    fn interchange_identical_persistent_import_is_idempotent_through_rest() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-repeat-import");
        let source = crate::sources::testkit::sqlite_source("repeat_source", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let document = serde_json::json!({
                "version": "0.3.0.dev0",
                "name": "shop",
                "datasets": [{
                    "name": "orders",
                    "source": "orders",
                    "fields": [{"name": "id", "expression": {"sql": "\"id\""}, "datatype": "Integer"}]
                }]
            });
            let request = serde_json::json!({
                "format": "ossie_0_3",
                "document": document.to_string(),
                "source_bindings": {"orders": "repeat_source"},
                "persist_proposals": true
            });
            let (first_status, first) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                request.clone(),
            );
            assert_eq!(first_status, "200 OK", "{first}");
            let (second_status, second) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                request.clone(),
            );
            assert_eq!(second_status, "200 OK", "{second}");
            assert_eq!(
                second["data"]["recorded"]["run"], first["data"]["recorded"]["run"],
                "identical import in one scope must retain its run identity"
            );
            assert_eq!(second["data"]["recorded"]["already_recorded"], true);
            let proposals = k
                .scan_by_type(
                    &crate::Subject::with_roles("test", &["admin"]),
                    aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE,
                )
                .unwrap();
            assert_eq!(
                proposals.len(),
                3,
                "retry must not create duplicate proposals"
            );
            drop(proposals);
            drop(k);
            let reopened = crate::Kernel::open(
                std::sync::Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(&db).unwrap()),
                std::sync::Arc::new(crate::SystemClock),
                0,
            )
            .unwrap();
            let (status, after_restart) = m3_call(
                &reopened,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                request,
            );
            assert_eq!(status, "200 OK", "{after_restart}");
            assert_eq!(
                after_restart["data"]["recorded"]["run"],
                first["data"]["recorded"]["run"]
            );
            assert_eq!(after_restart["data"]["recorded"]["already_recorded"], true);
            let proposals = reopened
                .scan_by_type(
                    &crate::Subject::with_roles("test", &["admin"]),
                    aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE,
                )
                .unwrap();
            assert_eq!(proposals.len(), 3);
        });
    }

    #[test]
    fn interchange_simultaneous_persistent_import_has_one_run_and_one_proposal_batch() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-concurrent-import");
        let source = crate::sources::testkit::sqlite_source("concurrent_source", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let document = serde_json::json!({
                "version": "0.3.0.dev0", "name": "shop",
                "datasets": [{"name": "orders", "source": "orders",
                    "fields": [{"name": "id", "expression": {"sql": "\"id\""},
                        "datatype": "Integer"}]}]
            });
            let request = serde_json::json!({
                "format": "ossie_0_3", "document": document.to_string(),
                "source_bindings": {"orders": "concurrent_source"},
                "persist_proposals": true
            });
            let replies = std::thread::scope(|scope| {
                let workers: Vec<_> = (0..8)
                    .map(|_| {
                        let request = request.clone();
                        scope.spawn(|| {
                            m3_call(
                                &k,
                                &db,
                                "POST",
                                "/api/v1/ontology/interchange/import",
                                request,
                            )
                        })
                    })
                    .collect();
                workers
                    .into_iter()
                    .map(|worker| worker.join().unwrap())
                    .collect::<Vec<_>>()
            });
            let mut runs = std::collections::BTreeSet::new();
            for (status, body) in replies {
                assert_eq!(status, "200 OK", "{body}");
                runs.insert(body["data"]["recorded"]["run"].as_str().unwrap().to_owned());
            }
            assert_eq!(
                runs.len(),
                1,
                "concurrent retries created distinct import runs"
            );
            let proposals = k
                .scan_by_type(
                    &crate::Subject::with_roles("admin", &["admin"]),
                    aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE,
                )
                .unwrap();
            assert_eq!(
                proposals.len(),
                3,
                "concurrent retries duplicated proposals"
            );
            assert!(crate::http::active_ontology_for(&k, None).is_none());
        });
    }

    #[test]
    fn interchange_partial_failure_writes_no_proposal_evidence_or_run() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-partial-failure");
        let source = crate::sources::testkit::sqlite_source("bound", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let document = serde_json::json!({"version": "0.3.0.dev0", "name": "shop",
            "datasets": [
                {"name": "orders", "source": "orders", "fields": [{"name": "id", "expression": {"sql": "\"id\""}, "datatype": "Integer"}]},
                {"name": "customers", "source": "customers", "fields": [{"name": "id", "expression": {"sql": "\"id\""}, "datatype": "Integer"}]}
            ]});
            let (status, _) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({"format": "ossie_0_3", "document": document.to_string(),
                    "source_bindings": {"orders": "bound"}, "persist_proposals": true}),
            );
            assert_ne!(status, "200 OK");
            let admin = crate::Subject::with_roles("admin", &["admin"]);
            for kind in [
                aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE,
                aikoql_kernel::knowledge::proposal::EVIDENCE_TYPE,
                aikoql_kernel::knowledge::proposal::RUN_TYPE,
            ] {
                assert!(
                    k.scan_by_type(&admin, kind).unwrap().is_empty(),
                    "partial write of {kind}"
                );
            }
        });
    }

    #[test]
    fn interchange_dbt_top_level_simple_metric_imports_through_rest() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-dbt-top-level-metric");
        let source = crate::sources::testkit::sqlite_source("metric_source", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let document =
                include_str!("../../../../ingestion/tests/fixtures/dbt-1.12-model-embedded.yml");
            let (status, body) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({
                    "format": "dbt_1_12",
                    "document": document,
                    "source_bindings": {"orders": "metric_source"}
                }),
            );
            assert_eq!(
                status, "200 OK",
                "top-level simple metric should map: {body}"
            );
            let metrics = body["data"]["definition"]["metrics"]["List"]
                .as_array()
                .unwrap();
            assert_eq!(metrics.len(), 1);
            assert_eq!(metrics[0]["Map"]["id"]["Text"], "order_count");
        });
    }

    #[test]
    fn interchange_imported_extension_cannot_claim_certified_metric_through_rest() {
        use aikoql_ingestion::interchange::{self, ossie, Format};
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-untrusted-certification");
        let source = crate::sources::testkit::sqlite_source("metric_source", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let external = serde_json::json!({
                "version": "0.3.0.dev0", "name": "shop",
                "datasets": [{"name": "orders", "source": "orders", "fields": [
                    {"name": "amount", "expression": {"sql": "\"amount\""}, "datatype": "Integer"}]}],
                "metrics": [{"name": "revenue", "expression": {"sql": "SUM(\"orders\".\"amount\")"}}]
            });
            let parsed =
                interchange::preflight_import(Format::Ossie03, &external.to_string()).unwrap();
            let definition = ossie::import(
                &parsed,
                &std::collections::BTreeMap::from([("orders".into(), "metric_source".into())]),
                false,
                false,
            )
            .unwrap()
            .definition;
            let mut document = ossie::export(&definition.to_property_map(), false, false)
                .unwrap()
                .document;
            let metric = &mut document["nonportable_extensions"][0]["data"]["aikoql_properties"]
                ["metrics"]["List"][0]["Map"];
            metric["status"] = serde_json::json!({"Text": "certified"});
            metric["certification"] = serde_json::json!({"Text": "attacker-claim"});
            let dataset = document["datasets"][0]["name"].as_str().unwrap().to_owned();
            let mut bindings = serde_json::Map::new();
            bindings.insert(dataset, serde_json::json!("metric_source"));
            let request = serde_json::json!({"format": "ossie_0_3", "document": document.to_string(),
                "source_bindings": bindings, "persist_proposals": true});
            let (status, refused) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                request.clone(),
            );
            assert_eq!(status, "422 Unprocessable Content", "{refused}");
            assert!(refused["report"]["losses"]
                .as_array()
                .unwrap()
                .iter()
                .any(|loss| loss["reason_code"] == "IMPORTED_GOVERNANCE_UNTRUSTED"));
            let (status, accepted) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({"format": "ossie_0_3", "document": request["document"],
                    "source_bindings": request["source_bindings"], "allow_drop": true,
                    "persist_proposals": true}),
            );
            assert_eq!(status, "200 OK", "{accepted}");
            assert_eq!(
                accepted["data"]["definition"]["metrics"]["List"][0]["Map"]["status"]["Text"],
                "draft"
            );
            assert!(
                accepted["data"]["definition"]["metrics"]["List"][0]["Map"]["certification"]
                    .is_null()
            );
        });
    }

    #[test]
    fn interchange_request_duplicate_source_binding_key_is_rejected_before_lookup() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-duplicate-binding-key");
        let source_a = crate::sources::testkit::sqlite_source("source_a", None);
        let source_b = crate::sources::testkit::sqlite_source("source_b", None);
        crate::sources::with_test_sources(vec![source_a, source_b], vec![], || {
            let document = "version: 2\nmodels:\n  - name: orders\n    semantic_model: true\n    columns:\n      - {name: id, data_type: integer}\n";
            let raw = format!(
                "{{\"format\":\"dbt_1_12\",\"document\":{},\"source_bindings\":{{\"orders\":\"source_a\",\"orders\":\"source_b\"}}}}",
                serde_json::to_string(document).unwrap()
            );
            let (status, body) = m3_call_raw_as(
                &k,
                &db,
                &["admin"],
                "POST",
                "/api/v1/ontology/interchange/import",
                &raw,
            );
            assert_eq!(status, "400 Bad Request", "{body}");
            assert_eq!(body["error"]["code"], "INTERCHANGE_ARGUMENT_INVALID");
        });
    }

    #[test]
    fn interchange_dbt_wrong_type_description_is_rejected_through_rest() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-dbt-description-type");
        let source = crate::sources::testkit::sqlite_source("metric_source", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let document =
                include_str!("../../../../ingestion/tests/fixtures/dbt-1.12-model-embedded.yml")
                    .replace(
                        "semantic_model: true",
                        "semantic_model: true\n    description: [secret]",
                    );
            let (status, body) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({"format": "dbt_1_12", "document": document,
                    "source_bindings": {"orders": "metric_source"}}),
            );
            assert_eq!(status, "400 Bad Request", "{body}");
            assert_eq!(body["error"]["code"], "INTERCHANGE_DOCUMENT_INVALID");
        });
    }

    #[test]
    fn interchange_rest_and_mcp_preview_return_the_same_candidate_and_report() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-mcp-parity");
        let source = crate::sources::testkit::sqlite_source("metric_source", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let request = serde_json::json!({"format": "dbt_1_12",
                "document": include_str!("../../../../ingestion/tests/fixtures/dbt-1.12-model-embedded.yml"),
                "source_bindings": {"orders": "metric_source"}});
            let (status, rest) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                request.clone(),
            );
            assert_eq!(status, "200 OK", "{rest}");
            let mut session = crate::session::McpSession {
                roles: vec!["admin".into()],
                ..Default::default()
            };
            let txns: crate::tools::txn::TxnRegistry = Default::default();
            let mut args = request;
            args["subject"] = serde_json::json!("admin");
            args["roles"] = serde_json::json!(["admin"]);
            let mcp = crate::tool_registry::call_tool(
                &k,
                "ontology_import",
                &args,
                &db.to_string_lossy(),
                &mut session,
                None,
                &txns,
            )
            .unwrap();
            assert_eq!(mcp["isError"], false, "{mcp}");
            let text = mcp["content"][0]["text"].as_str().unwrap();
            let data: serde_json::Value = serde_json::from_str(text).unwrap();
            assert_eq!(data, rest["data"]);
        });
    }

    #[test]
    fn interchange_rest_and_mcp_graph_export_contracts_match() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-export-parity");
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": m3_def("shop", "Order")}),
        );
        assert_eq!(status, "200 OK", "{body}");
        let request = serde_json::json!({"format": "jsonld", "allow_approximation": true,
            "allow_drop": true});
        let (status, rest) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology/interchange/export",
            request.clone(),
        );
        assert_eq!(status, "200 OK", "{rest}");
        let mut session = crate::session::McpSession {
            roles: vec!["admin".into()],
            ..Default::default()
        };
        let txns: crate::tools::txn::TxnRegistry = Default::default();
        let mut args = request;
        args["subject"] = serde_json::json!("admin");
        args["roles"] = serde_json::json!(["admin"]);
        let mcp = crate::tool_registry::call_tool(
            &k,
            "ontology_export",
            &args,
            &db.to_string_lossy(),
            &mut session,
            None,
            &txns,
        )
        .unwrap();
        assert_eq!(mcp["isError"], false, "{mcp}");
        let data: serde_json::Value =
            serde_json::from_str(mcp["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(data, rest["data"]);
    }

    #[test]
    fn interchange_dbt_numeric_aggregate_on_text_is_a_loss_with_report() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-dbt-numeric-type");
        let source = crate::sources::testkit::sqlite_source("metric_source", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let top = "version: 2\nmodels:\n  - name: orders\n    semantic_model: true\n    columns:\n      - {name: label, data_type: text}\nmetrics:\n  - {name: sum_label, type: simple, agg: sum, expr: label}\n";
            let local = "version: 2\nmodels:\n  - name: orders\n    semantic_model: true\n    columns:\n      - {name: label, data_type: text}\n    metrics:\n      - {name: sum_label, type: simple, agg: sum, expr: label}\n";
            let bool_top = "version: 2\nmodels:\n  - name: orders\n    semantic_model: true\n    columns:\n      - {name: flag, data_type: boolean}\nmetrics:\n  - {name: min_flag, type: simple, agg: min, expr: flag}\n";
            let bool_local = "version: 2\nmodels:\n  - name: orders\n    semantic_model: true\n    columns:\n      - {name: flag, data_type: boolean}\n    metrics:\n      - {name: min_flag, type: simple, agg: min, expr: flag}\n";
            for (document, path) in [
                (top, "/metrics/0"),
                (local, "/models/0/metrics/0"),
                (bool_top, "/metrics/0"),
                (bool_local, "/models/0/metrics/0"),
            ] {
                let (status, body) = m3_call(
                    &k,
                    &db,
                    "POST",
                    "/api/v1/ontology/interchange/import",
                    serde_json::json!({"format": "dbt_1_12", "document": document,
                        "source_bindings": {"orders": "metric_source"}}),
                );
                assert_eq!(status, "422 Unprocessable Content", "{body}");
                assert!(
                    body["report"]["losses"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|entry| entry["path"] == path
                            && entry["reason_code"] == "DBT_METRIC_UNSUPPORTED"),
                    "{body}"
                );
            }
        });
    }

    #[test]
    fn interchange_ossie_min_boolean_is_a_loss_with_report() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-ossie-bool-min");
        let source = crate::sources::testkit::sqlite_source("metric_source", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let document = serde_json::json!({"version": "0.3.0.dev0", "name": "shop",
                "datasets": [{"name": "orders", "source": "orders", "fields": [{"name": "flag",
                    "expression": {"sql": "\"flag\""}, "datatype": "Boolean"}]}],
                "metrics": [{"name": "min_flag", "expression": {"sql": "MIN(\"orders\".\"flag\")"}}]});
            let (status, body) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({"format": "ossie_0_3", "document": document.to_string(),
                    "source_bindings": {"orders": "metric_source"}}),
            );
            assert_eq!(status, "422 Unprocessable Content", "{body}");
            assert!(
                body["report"]["losses"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|entry| entry["path"] == "/metrics/0"
                        && entry["reason_code"] == "METRIC_FIELD_TYPE_UNSUPPORTED"),
                "{body}"
            );
        });
    }

    #[test]
    fn interchange_ossie_mixed_numeric_arithmetic_reports_metric_loss() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-ossie-mixed-numeric");
        let source = crate::sources::testkit::sqlite_source("metric_source", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let document = serde_json::json!({"version": "0.3.0.dev0", "name": "shop",
                "datasets": [{"name": "orders", "source": "orders", "fields": [{"name": "amount",
                    "expression": {"sql": "\"amount\""}, "datatype": "Float"}]}],
                "metrics": [{"name": "bad_arith", "expression": {"sql": "SUM(\"orders\".\"amount\" + 1)"}}]});
            let (status, body) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({"format": "ossie_0_3", "document": document.to_string(),
                    "source_bindings": {"orders": "metric_source"}}),
            );
            assert_eq!(status, "422 Unprocessable Content", "{body}");
            assert!(
                body["report"]["losses"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|entry| entry["path"] == "/metrics/0"
                        && entry["reason_code"] == "METRIC_FIELD_TYPE_UNSUPPORTED"),
                "{body}"
            );
        });
    }

    #[test]
    fn interchange_ossie_unsafe_integer_literal_reports_metric_loss() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-ossie-big-literal");
        let source = crate::sources::testkit::sqlite_source("metric_source", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let document = serde_json::json!({"version": "0.3.0.dev0", "name": "shop",
                "datasets": [{"name": "orders", "source": "orders", "fields": [{"name": "amount", "expression": {"sql": "\"amount\""}, "datatype": "Integer"}]}],
                "metrics": [{"name": "big", "expression": {"sql": "SUM(\"orders\".\"amount\" + 9007199254740993)"}}]});
            let (status, body) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({"format": "ossie_0_3", "document": document.to_string(),
                    "source_bindings": {"orders": "metric_source"}}),
            );
            assert_eq!(status, "422 Unprocessable Content", "{body}");
            assert!(
                body["report"]["losses"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|entry| entry["path"] == "/metrics/0"
                        && entry["reason_code"] == "METRIC_FIELD_TYPE_UNSUPPORTED"),
                "{body}"
            );
        });
    }

    #[test]
    fn interchange_ossie_closed_metric_expressions_import_through_rest() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-ossie-expressions");
        let source = crate::sources::testkit::sqlite_source("metric_source", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let document = serde_json::json!({"version": "0.3.0.dev0", "name": "shop",
            "datasets": [{"name": "orders", "source": "orders", "fields": [
                {"name": "price", "expression": {"sql": "\"price\""}, "datatype": "Integer"},
                {"name": "quantity", "expression": {"sql": "\"quantity\""}, "datatype": "Integer"},
                {"name": "unit-price", "expression": {"sql": "\"unit-price\""}, "datatype": "Integer"},
                {"name": "café", "expression": {"sql": "\"café\""}, "datatype": "Integer"}]}],
            "metrics": [
                {"name": "distinct_prices", "expression": {"sql": "COUNT(DISTINCT \"orders\".\"price\")"}},
                {"name": "revenue", "expression": {"sql": "SUM(\"orders\".\"price\" * \"orders\".\"quantity\")"}},
                {"name": "odd_name", "expression": {"sql": "SUM(\"orders\".\"unit-price\")"}},
                {"name": "unicode_name", "expression": {"sql": "SUM(\"orders\".\"café\")"}},
                {"name": "distinct_lowercase", "expression": {"sql": "count(distinct \"orders\".\"price\")"}}
            ]});
            let (status, body) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({"format": "ossie_0_3", "document": document.to_string(),
                    "source_bindings": {"orders": "metric_source"}}),
            );
            assert_eq!(status, "200 OK", "{body}");
            assert_eq!(
                body["data"]["definition"]["metrics"]["List"]
                    .as_array()
                    .unwrap()
                    .len(),
                5,
                "{body}"
            );
        });
    }

    #[test]
    fn interchange_under_limit_document_with_escaped_envelope_reaches_loss_report() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-escaped-envelope");
        let source = crate::sources::testkit::sqlite_source("metric_source", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let document = serde_json::json!({"version": "0.3.0.dev0", "name": "shop",
                "description": format!("café{}", "\"".repeat(400_000)),
                "datasets": [{"name": "orders", "source": "orders", "fields": [{"name": "id",
                    "expression": {"sql": "\"id\""}, "datatype": "Integer"}]}]})
            .to_string();
            assert!(document.len() < aikoql_ingestion::interchange::MAX_DOCUMENT_BYTES);
            let request = serde_json::json!({"format": "ossie_0_3", "document": document,
                "source_bindings": {"orders": "metric_source"}});
            let (status, body) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                request.clone(),
            );
            assert_eq!(status, "422 Unprocessable Content", "{body}");
            assert!(
                body["report"]["losses"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|entry| entry["path"] == "/description"),
                "{body}"
            );
            struct TestStream {
                request: std::io::Cursor<Vec<u8>>,
                reply: Vec<u8>,
                first_read_limit: usize,
            }
            impl std::io::Read for TestStream {
                fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                    if self.request.position() == 0 {
                        let limit = buf.len().min(self.first_read_limit);
                        std::io::Read::read(&mut self.request, &mut buf[..limit])
                    } else {
                        std::io::Read::read(&mut self.request, buf)
                    }
                }
            }
            impl std::io::Write for TestStream {
                fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                    self.reply.extend_from_slice(buf);
                    Ok(buf.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            let json = request.to_string();
            assert!(json.len() > crate::mcp_http::MAX_BODY);
            let wire = format!("POST /api/v1/ontology/interchange/import HTTP/1.1\r\nAuthorization: Bearer tok\r\nContent-Length: {}\r\n\r\n{json}", json.len());
            let first_read_limit = wire
                .as_bytes()
                .windows(2)
                .position(|pair| pair == [0xc3, 0xa9])
                .unwrap()
                + 1;
            let mut stream = TestStream {
                request: std::io::Cursor::new(wire.into_bytes()),
                reply: Vec::new(),
                first_read_limit,
            };
            let sessions = Mutex::new(HashMap::from([(
                "tok".to_owned(),
                crate::HttpSession {
                    username: "admin".into(),
                    roles: vec!["admin".into()],
                    created: std::time::Instant::now(),
                    ttl_secs: 86_400,
                },
            )]));
            let rate = Mutex::new(crate::rate_limiter::RateLimiter::new(false, 1));
            let auth = crate::http::AuthResolver::new(vec![], None, 86_400);
            crate::http::handle_http(
                &mut stream,
                "127.0.0.1".parse().unwrap(),
                &k,
                &sessions,
                &std::sync::Arc::new(db.to_string_lossy().to_string()),
                &aikoql_kernel::knowledge::ontology::OntologyRegistry::empty(),
                &rate,
                &auth,
                None,
                None,
                None,
            );
            assert!(
                String::from_utf8_lossy(&stream.reply).starts_with("HTTP/1.0 422"),
                "{}",
                String::from_utf8_lossy(&stream.reply[..stream.reply.len().min(300)])
            );
            let response = String::from_utf8(stream.reply).unwrap();
            let actual: serde_json::Value =
                serde_json::from_str(response.split("\r\n\r\n").nth(1).unwrap()).unwrap();
            assert_eq!(
                actual["report"]["source_digest"],
                body["report"]["source_digest"]
            );
        });
    }

    #[test]
    fn interchange_approved_import_batch_adopts_atomically() {
        use aikoql_kernel::knowledge::governance::{Review, ReviewKind};
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-adopt");
        let source = crate::sources::testkit::sqlite_source("pg", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let document = serde_json::json!({"version": "0.3.0.dev0", "name": "shop", "datasets": [
                {"name": "orders", "source": "orders", "fields": [{"name": "id", "expression": {"sql": "\"id\""}, "datatype": "Integer"}]}
            ]});
            let (status, body) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({
                    "format": "ossie_0_3", "document": document.to_string(), "source_bindings": {"orders": "pg"}, "persist_proposals": true
                }),
            );
            assert_eq!(status, "200 OK", "{body}");
            let proposals = k
                .scan_by_type(
                    &crate::Subject::with_roles("admin", &["admin"]),
                    aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE,
                )
                .unwrap();
            assert_eq!(proposals.len(), 3);
            let ids: Vec<_> = proposals.iter().map(|p| p.koid).collect();
            let input = serde_json::json!({"namespace": "shop", "version": "1", "expected_version": 0,
                "proposals": ids.iter().map(|id| id.to_hex()).collect::<Vec<_>>()});
            let (status, _) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/adopt",
                input.clone(),
            );
            assert_eq!(status, "403 Forbidden");
            for id in &ids {
                k.review(Review {
                    context: crate::Subject::with_roles("requester", &["admin"]).into(),
                    target: *id,
                    kind: ReviewKind::RequestReview,
                    rationale: None,
                    evidence: Vec::new(),
                })
                .unwrap();
                k.review(Review {
                    context: crate::Subject::with_roles("reviewer", &["admin"]).into(),
                    target: *id,
                    kind: ReviewKind::Approve,
                    rationale: None,
                    evidence: Vec::new(),
                })
                .unwrap();
            }
            let (status, body) =
                m3_call(&k, &db, "POST", "/api/v1/ontology/interchange/adopt", input);
            assert_eq!(status, "200 OK", "{body}");
            let (head, _) =
                crate::http::active_ontology_for(&k, None).expect("batch publication active");
            let def = aikoql_kernel::OntologyDef::from_property_map(&head.properties).unwrap();
            assert_eq!(def.classes.len(), 1);
            assert_eq!(def.property_defs.len(), 1);
            assert_eq!(def.mappings.len(), 1);
            assert_eq!(
                def.origin,
                Some(aikoql_kernel::knowledge::ontology::OntologyOrigin::Imported)
            );
            let stale = serde_json::json!({"namespace": "shop", "version": "2",
                "ontology": head.koid.to_hex(), "expected_version": 0,
                "proposals": ids.iter().map(|id| id.to_hex()).collect::<Vec<_>>()});
            let (status, reply) =
                m3_call(&k, &db, "POST", "/api/v1/ontology/interchange/adopt", stale);
            assert_eq!(status, "409 Conflict", "{reply}");
        });
    }

    #[test]
    fn interchange_adoption_preserves_mapping_precedence_after_restart() {
        use aikoql_kernel::knowledge::governance::{Review, ReviewKind};
        let _serial = crate::http::ontology_serial();
        for (case, names) in [["current", "archived"], ["archived", "current"]]
            .into_iter()
            .enumerate()
        {
            let (k, db) = m3_kernel(&format!("interchange-order-{case}"));
            let sources = vec![
                crate::sources::testkit::sqlite_source("crm", None),
                crate::sources::testkit::sqlite_source("warehouse", None),
            ];
            crate::sources::with_test_sources(sources, vec![], || {
                let datasets: Vec<_> = names.into_iter().map(|name| serde_json::json!({
                    "name": name, "source": "orders",
                    "fields": [{"name": "id", "expression": {"sql": "\"id\""}, "datatype": "Integer"}]
                })).collect();
                let document = serde_json::json!({"version": "0.3.0.dev0", "name": "shop", "datasets": datasets});
                let bindings = serde_json::json!({"current": "crm", "archived": "warehouse"});
                let (status, imported) = m3_call(
                    &k,
                    &db,
                    "POST",
                    "/api/v1/ontology/interchange/import",
                    serde_json::json!({"format": "ossie_0_3", "document": document.to_string(),
                        "source_bindings": bindings, "persist_proposals": true}),
                );
                assert_eq!(status, "200 OK", "{imported}");
                let admin = crate::Subject::with_roles("admin", &["admin"]);
                let ids: Vec<_> = k
                    .scan_by_type(&admin, aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE)
                    .unwrap()
                    .iter()
                    .map(|record| record.koid)
                    .collect();
                for id in &ids {
                    for (actor, kind) in [
                        ("requester", ReviewKind::RequestReview),
                        ("reviewer", ReviewKind::Approve),
                    ] {
                        k.review(Review {
                            context: crate::Subject::with_roles(actor, &["admin"]).into(),
                            target: *id,
                            kind,
                            rationale: None,
                            evidence: Vec::new(),
                        })
                        .unwrap();
                    }
                }
                let (status, adopted) = m3_call(
                    &k,
                    &db,
                    "POST",
                    "/api/v1/ontology/interchange/adopt",
                    serde_json::json!({"namespace": "shop", "version": "1", "expected_version": 0,
                        "proposals": ids.iter().rev().map(|id| id.to_hex()).collect::<Vec<_>>()}),
                );
                assert_eq!(status, "200 OK", "{adopted}");
                let (head, _) = crate::http::active_ontology_for(&k, None).unwrap();
                let def = aikoql_kernel::OntologyDef::from_property_map(&head.properties).unwrap();
                let preview = &imported["data"]["definition"]["mappings"];
                let published = &serde_json::to_value(
                    aikoql_ingestion::interchange::LosslessPropertyMap(&head.properties),
                )
                .unwrap()["mappings"];
                assert_eq!(published, preview);
                let expected_source = if names[0] == "current" {
                    "crm"
                } else {
                    "warehouse"
                };
                assert_eq!(
                    aikoql_kernel::knowledge::ontology::OntologyRegistry::new(def)
                        .unwrap()
                        .mapping_for_physical("orders")
                        .unwrap()
                        .source,
                    expected_source
                );
                drop(k);
                let reopened = b_open(&db);
                let (head, _) = crate::http::active_ontology_for(&reopened, None).unwrap();
                let def = aikoql_kernel::OntologyDef::from_property_map(&head.properties).unwrap();
                assert_eq!(
                    aikoql_kernel::knowledge::ontology::OntologyRegistry::new(def)
                        .unwrap()
                        .mapping_for_physical("orders")
                        .unwrap()
                        .source,
                    expected_source
                );
                m3_cleanup(reopened, db);
            });
        }
    }

    #[test]
    fn interchange_legacy_import_run_without_order_adopts_after_restart() {
        use aikoql_kernel::knowledge::governance::{Review, ReviewKind};
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-legacy-order-source");
        let source = crate::sources::testkit::sqlite_source("crm", None);
        let imported = crate::sources::with_test_sources(vec![source], vec![], || {
            let document = serde_json::json!({"version": "0.3.0.dev0", "name": "shop",
                "datasets": [{"name": "orders", "source": "orders",
                    "fields": [{"name": "id", "expression": {"sql": "\"id\""}, "datatype": "Integer"}]}]});
            let (status, imported) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({"format": "ossie_0_3", "document": document.to_string(),
                    "source_bindings": {"orders": "crm"}, "persist_proposals": true}),
            );
            assert_eq!(status, "200 OK", "{imported}");
            imported
        });
        let context: crate::KnowledgeContext =
            crate::Subject::with_roles("admin", &["admin"]).into();
        let run_id =
            aikoql_kernel::KOID::from_hex(imported["data"]["recorded"]["run"].as_str().unwrap())
                .unwrap();
        let run_head = k.get(context.clone(), &run_id).unwrap();
        let run =
            aikoql_kernel::knowledge::proposal::RunDef::from_property_map(&run_head.properties)
                .unwrap();
        assert!(run.proposal_order.len() > 1);
        let proposals = run
            .proposal_order
            .iter()
            .map(|id| {
                let head = k.get(context.clone(), id).unwrap();
                let proposal = aikoql_kernel::knowledge::proposal::ProposalDef::from_property_map(
                    &head.properties,
                )
                .unwrap();
                let evidence = proposal
                    .evidence_refs
                    .iter()
                    .map(|id| {
                        let head = k.get(context.clone(), id).unwrap();
                        aikoql_kernel::knowledge::proposal::EvidenceDef::from_property_map(
                            &head.properties,
                        )
                        .unwrap()
                    })
                    .collect();
                aikoql_ingestion::proposal_adapters::Proposed { proposal, evidence }
            })
            .collect();
        // Build a previous-release fixture by committing the old run shape at
        // creation time. The kernel correctly forbids stripping a live seal.
        let input = crate::sources::proposals::RunInput {
            tenant: None,
            sources: run.sources,
            policies: run.policies,
            created_at: run.created_at,
            proposals,
            warnings: run.warnings,
        };
        let (legacy, legacy_db) = m3_kernel("interchange-legacy-order-fixture");
        let mut plan = crate::sources::proposals::plan_run(
            &legacy,
            &context,
            &input,
            crate::sources::proposals::MAX_RUN_PROPOSALS,
        )
        .unwrap();
        for op in &mut plan.ops {
            if op.request.metadata.type_name == aikoql_kernel::knowledge::proposal::RUN_TYPE {
                assert!(op.request.properties.remove("proposal_order").is_some());
            }
        }
        legacy.transact_records(plan.ops).unwrap();
        m3_cleanup(k, db);
        drop(legacy);
        let reopened = b_open(&legacy_db);
        let admin = crate::Subject::with_roles("admin", &["admin"]);
        let ids: Vec<_> = reopened
            .scan_by_type(&admin, aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE)
            .unwrap()
            .iter()
            .map(|record| record.koid)
            .collect();
        assert!(ids.len() > 1);
        for id in &ids {
            for (actor, kind) in [
                ("requester", ReviewKind::RequestReview),
                ("reviewer", ReviewKind::Approve),
            ] {
                reopened
                    .review(Review {
                        context: crate::Subject::with_roles(actor, &["admin"]).into(),
                        target: *id,
                        kind,
                        rationale: None,
                        evidence: Vec::new(),
                    })
                    .unwrap();
            }
        }
        let (status, adopted) = m3_call(
            &reopened,
            &legacy_db,
            "POST",
            "/api/v1/ontology/interchange/adopt",
            serde_json::json!({"namespace": "shop", "version": "1", "expected_version": 0,
                "proposals": ids.iter().rev().map(|id| id.to_hex()).collect::<Vec<_>>()}),
        );
        assert_eq!(status, "200 OK", "{adopted}");
        let (head, _) = crate::http::active_ontology_for(&reopened, None).unwrap();
        assert_eq!(head.version, 1);
        m3_cleanup(reopened, legacy_db);
    }

    #[test]
    fn interchange_extension_refuses_existing_mapping_key_and_keeps_registry_after_restart() {
        use aikoql_kernel::knowledge::governance::{Review, ReviewKind};
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-mapping-key");
        let mut original = m3_def("shop", "Order");
        original["mappings"] =
            serde_json::json!([{"source": "crm", "physical_type": "orders", "class": "Order"}]);
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": original}),
        );
        assert_eq!(status, "200 OK", "{body}");
        let (head, _) = crate::http::active_ontology_for(&k, None).unwrap();
        let source = crate::sources::testkit::sqlite_source("crm", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let document = serde_json::json!({"version": "0.3.0.dev0", "name": "shop",
                "datasets": [{"name": "archived_orders", "source": "orders",
                    "fields": [{"name": "id", "expression": {"sql": "\"id\""}, "datatype": "Integer"}]}]});
            let (status, imported) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({"format": "ossie_0_3", "document": document.to_string(),
                    "source_bindings": {"archived_orders": "crm"}, "persist_proposals": true}),
            );
            assert_eq!(status, "200 OK", "{imported}");
            let admin = crate::Subject::with_roles("admin", &["admin"]);
            let ids: Vec<_> = k
                .scan_by_type(&admin, aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE)
                .unwrap()
                .iter()
                .map(|record| record.koid)
                .collect();
            for id in &ids {
                for (actor, kind) in [
                    ("requester", ReviewKind::RequestReview),
                    ("reviewer", ReviewKind::Approve),
                ] {
                    k.review(Review {
                        context: crate::Subject::with_roles(actor, &["admin"]).into(),
                        target: *id,
                        kind,
                        rationale: None,
                        evidence: Vec::new(),
                    })
                    .unwrap();
                }
            }
            let (status, rejected) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/adopt",
                serde_json::json!({"namespace": "shop", "version": "2", "ontology": head.koid.to_hex(),
                    "expected_version": head.version, "proposals": ids.iter().map(|id| id.to_hex()).collect::<Vec<_>>()}),
            );
            assert_eq!(status, "403 Forbidden", "{rejected}");
            let (after, _) = crate::http::active_ontology_for(&k, None).unwrap();
            assert_eq!(after.version, head.version);
        });
        drop(k);
        let reopened = b_open(&db);
        let (head, _) = crate::http::active_ontology_for(&reopened, None).unwrap();
        let def = aikoql_kernel::OntologyDef::from_property_map(&head.properties).unwrap();
        assert_eq!(
            aikoql_kernel::knowledge::ontology::OntologyRegistry::new(def)
                .unwrap()
                .map_external("crm", "orders")
                .unwrap()
                .class,
            "Order"
        );
        m3_cleanup(reopened, db);
    }

    #[test]
    fn interchange_preview_and_persistence_refuse_duplicate_registry_keys() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-duplicate-registry-key");
        let source = crate::sources::testkit::sqlite_source("crm", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            for names in [["active", "archived"], ["archived", "active"]] {
                let datasets: Vec<_> = names.into_iter().map(|name| serde_json::json!({
                    "name": name, "source": "orders",
                    "fields": [{"name": "id", "expression": {"sql": "\"id\""}, "datatype": "Integer"}]
                })).collect();
                let document = serde_json::json!({"version": "0.3.0.dev0", "name": "shop", "datasets": datasets});
                let bindings = serde_json::json!({"active": "crm", "archived": "crm"});
                for persist in [false, true] {
                    let (status, body) = m3_call(
                        &k,
                        &db,
                        "POST",
                        "/api/v1/ontology/interchange/import",
                        serde_json::json!({"format": "ossie_0_3", "document": document.to_string(),
                            "source_bindings": bindings, "persist_proposals": persist}),
                    );
                    assert_eq!(status, "400 Bad Request", "{body}");
                    assert_eq!(body["error"]["code"], "INTERCHANGE_MAPPING_COLLISION");
                }
            }
            let admin = crate::Subject::with_roles("admin", &["admin"]);
            for kind in [
                aikoql_kernel::knowledge::proposal::RUN_TYPE,
                aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE,
                aikoql_kernel::knowledge::proposal::EVIDENCE_TYPE,
            ] {
                assert!(
                    k.scan_by_type(&admin, kind).unwrap().is_empty(),
                    "wrote {kind}"
                );
            }
        });
    }

    #[test]
    fn interchange_rejects_repeated_namespace_expansion_before_recording() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-expanded-proposal-budget");
        let source = crate::sources::testkit::sqlite_source("pg", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let fields: Vec<_> = (0..100)
                .map(|index| {
                    serde_json::json!({"name": format!("f{index}"),
                    "expression": {"sql": format!("\"f{index}\"")},
                    "datatype": "Integer"})
                })
                .collect();
            let document = serde_json::json!({"version": "0.3.0.dev0",
                "name": "x".repeat(128 * 1024), "datasets": [{"name": "orders",
                "source": "orders", "fields": fields}]})
            .to_string();
            assert!(document.len() < aikoql_ingestion::interchange::MAX_DOCUMENT_BYTES);
            let (status, body) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({
                    "format": "ossie_0_3", "document": document,
                    "source_bindings": {"orders": "pg"}, "persist_proposals": true}),
            );
            assert_eq!(status, "413 Content Too Large", "{body}");
            assert_eq!(body["error"]["code"], "INTERCHANGE_PROPOSAL_TOO_LARGE");
            let admin = crate::Subject::with_roles("admin", &["admin"]);
            for kind in [
                aikoql_kernel::knowledge::proposal::RUN_TYPE,
                aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE,
                aikoql_kernel::knowledge::proposal::EVIDENCE_TYPE,
            ] {
                assert!(
                    k.scan_by_type(&admin, kind).unwrap().is_empty(),
                    "wrote {kind}"
                );
            }
        });
    }

    #[test]
    fn interchange_ossie_duplicate_physical_alias_is_refused_in_both_orders() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-alias-conflict");
        let source = crate::sources::testkit::sqlite_source("pg", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            for names in [["gross", "net"], ["net", "gross"]] {
                let fields: Vec<_> = names
                    .into_iter()
                    .map(|name| {
                        serde_json::json!({
                    "name": name, "expression": {"sql": "\"amount\""},
                    "datatype": "Integer"})
                    })
                    .collect();
                let document = serde_json::json!({"version": "0.3.0.dev0", "name": "shop",
                    "datasets": [{"name": "orders", "source": "orders", "fields": fields}]});
                for persist in [false, true] {
                    let (status, body) = m3_call(
                        &k,
                        &db,
                        "POST",
                        "/api/v1/ontology/interchange/import",
                        serde_json::json!({
                            "format": "ossie_0_3", "document": document.to_string(),
                            "source_bindings": {"orders": "pg"}, "persist_proposals": persist}),
                    );
                    assert_eq!(status, "400 Bad Request", "{body}");
                    assert_eq!(body["error"]["code"], "INTERCHANGE_ALIAS_CONFLICT");
                }
            }
            assert!(k
                .scan_by_type(
                    &crate::Subject::with_roles("admin", &["admin"]),
                    aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE
                )
                .unwrap()
                .is_empty());
        });
    }

    #[test]
    fn interchange_swapped_source_bindings_record_distinct_import_runs() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-swapped-bindings");
        let sources = vec![
            crate::sources::testkit::sqlite_source("source_one", None),
            crate::sources::testkit::sqlite_source("source_two", None),
        ];
        crate::sources::with_test_sources(sources, vec![], || {
            let document = serde_json::json!({"version": "0.3.0.dev0", "name": "shop",
            "datasets": [
                {"name": "orders", "source": "orders", "fields": [{"name": "id",
                    "expression": {"sql": "\"id\""}, "datatype": "Integer"}]},
                {"name": "customers", "source": "customers", "fields": [{"name": "id",
                    "expression": {"sql": "\"id\""}, "datatype": "Integer"}]}
            ]})
            .to_string();
            let import = |bindings: serde_json::Value| {
                m3_call(
                    &k,
                    &db,
                    "POST",
                    "/api/v1/ontology/interchange/import",
                    serde_json::json!({
                    "format": "ossie_0_3", "document": document,
                    "source_bindings": bindings, "persist_proposals": true}),
                )
            };
            let (status, first) = import(serde_json::json!({
                "orders": "source_one", "customers": "source_two"}));
            assert_eq!(status, "200 OK", "{first}");
            let (status, swapped) = import(serde_json::json!({
                "orders": "source_two", "customers": "source_one"}));
            assert_eq!(status, "200 OK", "{swapped}");
            assert_ne!(
                first["data"]["recorded"]["run"], swapped["data"]["recorded"]["run"],
                "swapped binding assignment reused a proposal run"
            );
            assert_eq!(swapped["data"]["recorded"]["already_recorded"], false);
            let proposals = k
                .scan_by_type(
                    &crate::Subject::with_roles("admin", &["admin"]),
                    aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE,
                )
                .unwrap();
            let mut by_run = std::collections::BTreeMap::new();
            for record in proposals {
                let proposal = aikoql_kernel::knowledge::proposal::ProposalDef::from_property_map(
                    &record.properties,
                )
                .unwrap();
                *by_run.entry(proposal.run).or_insert(0_usize) += 1;
            }
            assert_eq!(
                by_run.len(),
                2,
                "the two imports merged proposals across runs"
            );
            assert!(by_run.values().all(|count| *count == 5), "{by_run:?}");
        });
    }

    #[test]
    fn interchange_ossie_reports_root_context_and_supported_expression_dialects() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-ossie-dialect-loss");
        let source = crate::sources::testkit::sqlite_source("pg", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let dialect = serde_json::json!([{"dialect": "DB_DIALECT", "expression": "amount"}]);
            let document = serde_json::json!({"version": "0.3.0.dev0", "name": "shop",
                "ai_context": "orders are invoices",
                "datasets": [{"name": "orders", "source": "orders", "fields": [{
                    "name": "amount", "expression": {"sql": "\"amount\"",
                        "nonportable_dialects": dialect}, "datatype": "Integer"}]}],
                "metrics": [{"name": "revenue", "expression": {
                    "sql": "SUM(\"orders\".\"amount\")", "nonportable_dialects": dialect}}]});
            let request = serde_json::json!({"format": "ossie_0_3",
                "document": document.to_string(), "source_bindings": {"orders": "pg"}});
            let (status, strict) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                request.clone(),
            );
            assert_eq!(status, "422 Unprocessable Content", "{strict}");
            let (status, accepted) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({
                    "format": "ossie_0_3", "document": request["document"],
                    "source_bindings": request["source_bindings"], "allow_drop": true}),
            );
            assert_eq!(status, "200 OK", "{accepted}");
            let losses = accepted["data"]["report"]["losses"].as_array().unwrap();
            for path in [
                "/ai_context",
                "/datasets/0/fields/0/expression/nonportable_dialects",
                "/metrics/0/expression/nonportable_dialects",
            ] {
                assert!(
                    losses
                        .iter()
                        .any(|entry| entry["path"] == path && entry["disposition"] == "dropped"),
                    "missing {path}: {accepted}"
                );
            }
        });
    }

    #[test]
    fn interchange_extension_adoption_keeps_reviewed_semantics_after_restart() {
        use aikoql_kernel::knowledge::governance::{Review, ReviewKind};
        let _serial = crate::http::ontology_serial();
        let (source_kernel, source_db) = m3_kernel("interchange-extension-source");
        let mut original = m3_def("shop", "Order");
        original["schema_version"] = serde_json::json!(2);
        original["classes"][0]["properties"] = serde_json::json!(["id"]);
        original["property_defs"] = serde_json::json!([{"name": "id", "value_type": "Int"}]);
        original["mappings"] = serde_json::json!([{"source": "pg", "physical_type": "orders",
            "class": "Order", "identity": ["id"]}]);
        original["terms"] = serde_json::json!([{"id": "order", "label": "Order",
            "refers_to": {"kind": "class", "class": "Order"}, "status": "published"}]);
        original["constraints"] = serde_json::json!([{"id": "mapped_order",
            "check": {"kind": "requires_mapping", "class": "Order"},
            "severity": "error", "status": "published"}]);
        original["rules"] = serde_json::json!([{"id": "order_rule", "name": "Orders are mapped",
            "statement": "Every order has a mapping", "applies_to": {"kind": "class", "class": "Order"},
            "constraints": ["mapped_order"], "status": "published"}]);
        original["x_external_note"] = serde_json::json!({"value": "kept"});
        let (status, body) = m3_call(
            &source_kernel,
            &source_db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": original}),
        );
        assert_eq!(status, "200 OK", "{body}");
        let (status, exported) = m3_call(
            &source_kernel,
            &source_db,
            "POST",
            "/api/v1/ontology/interchange/export",
            serde_json::json!({"format": "ossie_0_3", "allow_drop": true,
                "allow_approximation": true}),
        );
        assert_eq!(status, "200 OK", "{exported}");
        let (k, db) = m3_kernel("interchange-extension-destination");
        let sources = vec![
            crate::sources::testkit::sqlite_source("pg", None),
            crate::sources::testkit::sqlite_source("pg_destination", None),
        ];
        crate::sources::with_test_sources(sources, vec![], || {
            let dataset = exported["data"]["document"]["datasets"][0]["name"]
                .as_str()
                .unwrap();
            let (status, missing) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({
                    "format": "ossie_0_3", "document": exported["data"]["document"].to_string(),
                    "source_bindings": {}, "allow_drop": true,
                    "allow_approximation": true, "persist_proposals": true}),
            );
            assert_eq!(status, "422 Unprocessable Content", "{missing}");
            assert!(missing["report"]["losses"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["reason_code"] == "SOURCE_BINDING_REQUIRED"
                    && entry["disposition"] == "unsupported"));
            let wrong_bindings = serde_json::json!({dataset: "pg_destination"});
            let (status, refused) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({
                    "format": "ossie_0_3", "document": exported["data"]["document"].to_string(),
                    "source_bindings": wrong_bindings, "allow_drop": true,
                    "allow_approximation": true, "persist_proposals": true}),
            );
            assert_eq!(status, "422 Unprocessable Content", "{refused}");
            assert!(refused["report"]["losses"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["reason_code"] == "SOURCE_BINDING_MISMATCH"
                    && entry["disposition"] == "unsupported"));
            assert!(k
                .scan_by_type(
                    &crate::Subject::with_roles("admin", &["admin"]),
                    aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE
                )
                .unwrap()
                .is_empty());
            let bindings = serde_json::json!({dataset: "pg"});
            let (status, imported) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({"format": "ossie_0_3",
                    "document": exported["data"]["document"].to_string(),
                    "source_bindings": bindings.clone(), "allow_drop": true,
                    "allow_approximation": true,
                    "persist_proposals": true}),
            );
            assert_eq!(status, "200 OK", "{imported}");
            let losses = imported["data"]["report"]["losses"].as_array().unwrap();
            for path in [
                "/terms/0/status",
                "/rules/0/status",
                "/constraints/0/status",
            ] {
                assert!(
                    losses.iter().any(|entry| entry["path"] == path
                        && entry["reason_code"] == "IMPORTED_GOVERNANCE_UNTRUSTED"),
                    "missing governance loss {path}: {imported}"
                );
            }
            let proposals = k
                .scan_by_type(
                    &crate::Subject::with_roles("admin", &["admin"]),
                    aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE,
                )
                .unwrap();
            let ids: Vec<_> = proposals.iter().map(|p| p.koid).collect();
            for id in &ids {
                for (actor, kind) in [
                    ("requester", ReviewKind::RequestReview),
                    ("reviewer", ReviewKind::Approve),
                ] {
                    k.review(Review {
                        context: crate::Subject::with_roles(actor, &["admin"]).into(),
                        target: *id,
                        kind,
                        rationale: None,
                        evidence: Vec::new(),
                    })
                    .unwrap();
                }
            }
            let (status, partial) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/adopt",
                serde_json::json!({"namespace": "shop",
                    "version": "1", "expected_version": 0,
                    "proposals": ids[..ids.len() - 1].iter().map(|id| id.to_hex()).collect::<Vec<_>>()}),
            );
            assert_eq!(status, "403 Forbidden", "{partial}");
            let (status, adopted) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/adopt",
                serde_json::json!({"namespace": "shop",
                    "version": "1", "expected_version": 0,
                    "proposals": ids.iter().map(|id| id.to_hex()).collect::<Vec<_>>()}),
            );
            assert_eq!(status, "200 OK", "{adopted}");
            let (head, _) = crate::http::active_ontology_for(&k, None).unwrap();
            let def = aikoql_kernel::OntologyDef::from_property_map(&head.properties).unwrap();
            assert_eq!(def.terms.len(), 1);
            assert_eq!(def.rules.len(), 1);
            assert_eq!(def.constraints.len(), 1);
            assert_eq!(def.schema_version, Some(2));
            assert_eq!(def.terms[0].status.as_str(), "draft");
            assert_eq!(def.rules[0].status.as_str(), "draft");
            assert_eq!(def.constraints[0].status.as_str(), "draft");
            assert!(def.extra.get("x_external_note").is_some());
            let mut preview = imported["data"]["definition"].clone();
            let mut published = serde_json::to_value(
                aikoql_ingestion::interchange::LosslessPropertyMap(&head.properties),
            )
            .unwrap();
            for key in ["origin", "origin_inferred", "semantic_version", "version"] {
                preview.as_object_mut().unwrap().remove(key);
                published.as_object_mut().unwrap().remove(key);
            }
            assert_eq!(
                published, preview,
                "adopted sections differ from the preview"
            );
            drop(k);
            let reopened = crate::Kernel::open(
                std::sync::Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(&db).unwrap()),
                std::sync::Arc::new(crate::SystemClock),
                0,
            )
            .unwrap();
            let (head, _) = crate::http::active_ontology_for(&reopened, None).unwrap();
            let def = aikoql_kernel::OntologyDef::from_property_map(&head.properties).unwrap();
            assert_eq!(def.terms.len(), 1);
            assert_eq!(def.rules.len(), 1);
            assert_eq!(def.constraints.len(), 1);
            assert_eq!(def.schema_version, Some(2));
            assert!(def.extra.get("x_external_note").is_some());
            let term_proposal = aikoql_kernel::knowledge::proposal::ProposalDef {
                namespace: "shop".into(),
                kind: aikoql_kernel::knowledge::proposal::ProposalKind::Term,
                candidate: aikoql_kernel::Value::Map(
                    [("term".into(), aikoql_kernel::Value::Text("purchase".into()))].into(),
                ),
                method: "suggest_terms".into(),
                method_version: "1".into(),
                policy_version: "suggest_terms/1".into(),
                run: aikoql_kernel::KOID([9; 16]),
                created_at: reopened.snapshot_now(),
                ..Default::default()
            };
            let proposal_id = term_proposal.id(None).unwrap();
            let mut record = aikoql_kernel::RememberRequest::create(
                crate::Subject::with_roles("admin", &["admin"]),
                aikoql_kernel::Metadata {
                    type_name: aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE.into(),
                    tenant: None,
                    schema_version: 1,
                    tags: Vec::new(),
                },
            );
            record.koid = Some(proposal_id);
            record.properties = term_proposal.to_property_map();
            record.security = Some(aikoql_kernel::SecurityDescriptor {
                owner: "admin".into(),
                acl: vec![aikoql_kernel::AclEntry {
                    principal: "*".into(),
                    action: aikoql_kernel::Action::Read,
                    effect: aikoql_kernel::Effect::Allow,
                }],
                classification: None,
            });
            reopened
                .transact_records(vec![aikoql_kernel::TransactionOp::new(
                    record.context.clone(),
                    record,
                )])
                .unwrap();
            for (actor, kind) in [
                ("requester", ReviewKind::RequestReview),
                ("reviewer", ReviewKind::Approve),
            ] {
                reopened
                    .review(Review {
                        context: crate::Subject::with_roles(actor, &["admin"]).into(),
                        target: proposal_id,
                        kind,
                        rationale: None,
                        evidence: Vec::new(),
                    })
                    .unwrap();
            }
            let adopted_term =
                reopened.adopt_term(aikoql_kernel::knowledge::governance::Adoption {
                    context: crate::Subject::with_roles("admin", &["admin"]).into(),
                    ontology: head.koid,
                    proposal: proposal_id,
                    refers_to: aikoql_kernel::knowledge::definitions::SemanticRef::Class(
                        "Order".into(),
                    ),
                    description: None,
                    rationale: None,
                });
            assert!(
                adopted_term.is_ok(),
                "approved term adoption after import: {adopted_term:?}"
            );
            let final_head = reopened
                .get(crate::Subject::with_roles("admin", &["admin"]), &head.koid)
                .unwrap();
            let final_def =
                aikoql_kernel::OntologyDef::from_property_map(&final_head.properties).unwrap();
            assert_eq!(final_def.terms.len(), 2);
            assert_eq!(
                final_def.origin,
                Some(aikoql_kernel::knowledge::ontology::OntologyOrigin::Hybrid)
            );
        });
    }

    #[test]
    fn interchange_crosswalk_requires_bound_sources_and_identity_review() {
        use aikoql_kernel::knowledge::governance::{Review, ReviewKind};
        let _serial = crate::http::ontology_serial();
        let (source_kernel, source_db) = m3_kernel("interchange-crosswalk-source");
        let mut original = m3_def("shop", "Order");
        original["classes"][0]["properties"] = serde_json::json!(["id"]);
        original["property_defs"] = serde_json::json!([{"name": "id", "value_type": "Int"}]);
        original["mappings"] = serde_json::json!([
            {"source": "pg", "physical_type": "orders", "class": "Order", "identity": ["id"]},
            {"source": "crm", "physical_type": "orders_crm", "class": "Order", "identity": ["id"]}]);
        let (status, body) = m3_call(
            &source_kernel,
            &source_db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": original}),
        );
        assert_eq!(status, "200 OK", "{body}");
        let (head, _) = crate::http::active_ontology_for(&source_kernel, None).unwrap();
        let mut props = head.properties;
        props.insert("schema_version".into(), aikoql_kernel::Value::Int(2));
        let crosswalk = serde_json::json!([{"a": {"class": "Order", "source": "pg",
            "container": "orders", "field": "id"}, "b": {"class": "Order", "source": "crm",
            "container": "orders_crm", "field": "id"}}]);
        props.insert(
            "crosswalks".into(),
            crate::helpers::json_to_value(&crosswalk).unwrap(),
        );
        let exported = aikoql_ingestion::interchange::ossie::export(&props, true, true).unwrap();
        let datasets = exported.document["datasets"].as_array().unwrap();
        assert_eq!(datasets.len(), 2);
        let bindings = serde_json::json!({
            datasets[0]["name"].as_str().unwrap(): "pg",
            datasets[1]["name"].as_str().unwrap(): "crm"});
        let (k, db) = m3_kernel("interchange-crosswalk-destination");
        let sources = vec![
            crate::sources::testkit::sqlite_source("pg", None),
            crate::sources::testkit::sqlite_source("crm", None),
        ];
        crate::sources::with_test_sources(sources, vec![], || {
            let mut rogue = exported.document.clone();
            rogue["nonportable_extensions"][0]["data"]["aikoql_properties"]["crosswalks"]["List"]
                [0]["Map"]["b"]["Map"]["source"]["Text"] = serde_json::json!("other_tenant_source");
            let (status, denied) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({
                    "format": "ossie_0_3", "document": rogue.to_string(),
                    "source_bindings": bindings.clone(), "allow_drop": true,
                    "allow_approximation": true, "persist_proposals": true}),
            );
            assert_eq!(status, "403 Forbidden", "{denied}");
            let request = serde_json::json!({"format": "ossie_0_3",
                "document": exported.document.to_string(), "source_bindings": bindings,
                "allow_drop": true, "allow_approximation": true, "persist_proposals": true});
            let (status, imported) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                request.clone(),
            );
            assert_eq!(status, "200 OK", "{imported}");
            let proposals = k
                .scan_by_type(
                    &crate::Subject::with_roles("admin", &["admin"]),
                    aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE,
                )
                .unwrap();
            let mut ids = Vec::new();
            let mut identity = None;
            for record in proposals {
                let proposal = aikoql_kernel::knowledge::proposal::ProposalDef::from_property_map(
                    &record.properties,
                )
                .unwrap();
                if proposal.kind == aikoql_kernel::knowledge::proposal::ProposalKind::Identity {
                    identity = Some(record.koid);
                }
                ids.push(record.koid);
            }
            let identity = identity.expect("crosswalk requires an identity proposal");
            for id in &ids {
                k.review(Review {
                    context: crate::Subject::with_roles("requester", &["admin"]).into(),
                    target: *id,
                    kind: ReviewKind::RequestReview,
                    rationale: None,
                    evidence: Vec::new(),
                })
                .unwrap();
                if *id != identity {
                    k.review(Review {
                        context: crate::Subject::with_roles("reviewer", &["admin"]).into(),
                        target: *id,
                        kind: ReviewKind::Approve,
                        rationale: None,
                        evidence: Vec::new(),
                    })
                    .unwrap();
                }
            }
            let adopt = serde_json::json!({"namespace": "shop", "version": "1",
                "expected_version": 0,
                "proposals": ids.iter().map(|id| id.to_hex()).collect::<Vec<_>>()});
            let (status, denied) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/adopt",
                adopt.clone(),
            );
            assert_eq!(status, "403 Forbidden", "{denied}");
            k.review(Review {
                context: crate::Subject::with_roles("reviewer", &["admin"]).into(),
                target: identity,
                kind: ReviewKind::Approve,
                rationale: None,
                evidence: Vec::new(),
            })
            .unwrap();
            let (status, adopted) =
                m3_call(&k, &db, "POST", "/api/v1/ontology/interchange/adopt", adopt);
            assert_eq!(status, "200 OK", "{adopted}");
            let (head, _) = crate::http::active_ontology_for(&k, None).unwrap();
            let definition =
                aikoql_kernel::OntologyDef::from_property_map(&head.properties).unwrap();
            assert_eq!(definition.crosswalks.len(), 1);
            assert_eq!(definition.schema_version, Some(2));
        });
    }

    #[test]
    fn cross_tenant_interchange_canary_absent_from_body_log_and_store() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-tenant-canary");
        let canary = "pr15-private-tenant-canary-8fd3";
        let mut definition = m3_def("private", "Order");
        definition["classes"][0]["description"] = serde_json::json!(canary);
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"tenant": "tenant_one", "definition": definition}),
        );
        assert_eq!(status, "200 OK", "{body}");
        let logs = m3_warnings(|| {
            let (status, body) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/export",
                serde_json::json!({"tenant": "tenant_two", "format": "ossie_0_3",
                    "allow_drop": true, "allow_approximation": true}),
            );
            assert_eq!(status, "404 Not Found", "{body}");
            assert!(!body.to_string().contains(canary), "{body}");
        });
        assert!(!logs.contains(canary), "{logs}");
        let tenant_two = crate::Subject::with_roles("admin", &["admin"]).in_tenant("tenant_two");
        let proposals = k
            .scan_by_type(
                &tenant_two,
                aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE,
            )
            .unwrap();
        assert!(proposals.is_empty());
        assert!(crate::http::active_ontology_for(&k, Some("tenant_two")).is_none());
    }

    #[test]
    fn interchange_foreign_source_binding_is_indistinguishable_from_missing_source() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-foreign-source");
        let foreign = crate::sources::testkit::sqlite_source("hidden_source", Some("tenant_one"));
        crate::sources::with_test_sources(vec![foreign], vec![], || {
            let document = serde_json::json!({"version": "0.3.0.dev0", "name": "shop",
                "datasets": [{"name": "orders", "source": "orders",
                    "fields": [{"name": "id", "expression": {"sql": "\"id\""},
                        "datatype": "Integer"}]}]})
            .to_string();
            let mut replies = Vec::new();
            for binding in ["hidden_source", "absent_source"] {
                let (status, body) = m3_call(
                    &k,
                    &db,
                    "POST",
                    "/api/v1/ontology/interchange/import",
                    serde_json::json!({"tenant": "tenant_two", "format": "ossie_0_3",
                        "document": document.clone(), "source_bindings": {"orders": binding},
                        "persist_proposals": true}),
                );
                assert!(!body.to_string().contains("hidden_source"), "{body}");
                replies.push((status, body));
            }
            assert_eq!(
                replies[0], replies[1],
                "foreign source existence leaked through import response"
            );
            let tenant_two =
                crate::Subject::with_roles("admin", &["admin"]).in_tenant("tenant_two");
            assert!(k
                .scan_by_type(
                    &tenant_two,
                    aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE
                )
                .unwrap()
                .is_empty());
        });
    }

    #[test]
    #[ignore = "million-row SQLite source fixture; dedicated CI zero-source-read gate"]
    fn interchange_million_row_source_is_never_read() {
        let _serial = crate::http::ontology_serial();
        let source_db = crate::sources::testkit::tmp_db("interchange-million-no-read");
        crate::sources::testkit::make(
            &source_db,
            "CREATE TABLE orders (id INTEGER PRIMARY KEY); \
             WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM seq WHERE x<1000000) \
             INSERT INTO orders SELECT x FROM seq;",
        );
        let (k, db) = m3_kernel("interchange-million-no-read");
        let source = crate::sources::testkit::sqlite_source("million", None);
        let conn = crate::sources::testkit::conn(&source_db);
        crate::sources::with_test_sources(vec![source], vec![("million".into(), conn)], || {
            crate::sources::service::tool_sources_discover(
                &k,
                &serde_json::json!({"source": "million"}),
                &db.to_string_lossy(),
            )
            .unwrap();
            // After discovery, an exclusive database lock makes any connector
            // read fail. Interchange may use the recorded schema, but cannot
            // touch the million source rows during proposal creation.
            let lock = rusqlite::Connection::open(&source_db).unwrap();
            lock.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;")
                .unwrap();
            assert!(rusqlite::Connection::open(&source_db)
                .unwrap()
                .query_row("SELECT id FROM orders LIMIT 1", [], |row| row
                    .get::<_, i64>(0))
                .is_err());
            let document = serde_json::json!({"version": "0.3.0.dev0", "name": "shop",
                "datasets": [{"name": "orders", "source": "orders", "primary_key": ["id"],
                    "fields": [{"name": "id", "expression": {"sql": "\"id\""}, "datatype": "Integer"}]}]});
            let (status, body) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({"format": "ossie_0_3", "document": document.to_string(),
                    "source_bindings": {"orders": "million"}, "persist_proposals": true}),
            );
            assert_eq!(status, "200 OK", "{body}");
            assert!(body["data"]["recorded"]["run"].is_string(), "{body}");
            lock.execute_batch("ROLLBACK").unwrap();
        });
    }

    #[test]
    #[ignore = "100k SQLite source load after review and adoption; run in the interchange load gate"]
    fn interchange_sqlite_100k_rows_import_after_reviewed_adoption() {
        use aikoql_kernel::knowledge::governance::{Review, ReviewKind};
        let _serial = crate::http::ontology_serial();
        let source_db = crate::sources::testkit::tmp_db("interchange-100k");
        crate::sources::testkit::make(
            &source_db,
            "CREATE TABLE orders (id INTEGER PRIMARY KEY); \
             WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM seq WHERE x<100000) \
             INSERT INTO orders SELECT x FROM seq;",
        );
        let (k, db) = m3_kernel("interchange-sqlite-100k");
        let mut source = crate::sources::testkit::sqlite_source("scale", None);
        source.timeout_secs = 300;
        crate::sources::with_test_sources(
            vec![source],
            vec![("scale".into(), crate::sources::testkit::conn(&source_db))],
            || {
                crate::sources::service::tool_sources_discover(
                    &k,
                    &serde_json::json!({"source": "scale"}),
                    &db.to_string_lossy(),
                )
                .unwrap();
                let document = serde_json::json!({"version": "0.3.0.dev0", "name": "shop",
                "datasets": [{"name": "orders", "source": "orders", "primary_key": ["id"],
                    "fields": [{"name": "id", "expression": {"sql": "\"id\""}, "datatype": "Integer"}]}]});
                let (status, body) = m3_call(
                    &k,
                    &db,
                    "POST",
                    "/api/v1/ontology/interchange/import",
                    serde_json::json!({"format": "ossie_0_3", "document": document.to_string(),
                    "source_bindings": {"orders": "scale"}, "persist_proposals": true}),
                );
                assert_eq!(status, "200 OK", "{body}");
                let proposals = k
                    .scan_by_type(
                        &crate::Subject::with_roles("admin", &["admin"]),
                        aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE,
                    )
                    .unwrap();
                let ids: Vec<_> = proposals.iter().map(|proposal| proposal.koid).collect();
                for id in &ids {
                    for (actor, kind) in [
                        ("requester", ReviewKind::RequestReview),
                        ("reviewer", ReviewKind::Approve),
                    ] {
                        k.review(Review {
                            context: crate::Subject::with_roles(actor, &["admin"]).into(),
                            target: *id,
                            kind,
                            rationale: None,
                            evidence: Vec::new(),
                        })
                        .unwrap();
                    }
                }
                let (status, body) = m3_call(
                    &k,
                    &db,
                    "POST",
                    "/api/v1/ontology/interchange/adopt",
                    serde_json::json!({"namespace": "shop", "version": "1", "expected_version": 0,
                    "proposals": ids.iter().map(|id| id.to_hex()).collect::<Vec<_>>()}),
                );
                assert_eq!(status, "200 OK", "{body}");
                let imported = crate::sources::import::tool_sources_import(
                    &k,
                    &serde_json::json!({"source": "scale", "containers": ["orders"]}),
                    &db.to_string_lossy(),
                )
                .unwrap();
                assert_eq!(imported["imported"]["orders"], 100_000, "{imported}");
                assert_eq!(
                    k.scan_by_type(
                        &crate::Subject::with_roles("admin", &["admin"]),
                        "scale:orders"
                    )
                    .unwrap()
                    .len(),
                    100_000
                );
            },
        );
    }

    #[test]
    #[ignore = "requires AIKOQL_PR15_PG_DSN for isolated PostgreSQL load and disconnect gate"]
    fn interchange_postgres_100k_rows_and_disconnected_concurrent_retry() {
        use aikoql_kernel::knowledge::governance::{Review, ReviewKind};
        let _serial = crate::http::ontology_serial();
        let dsn = std::env::var("AIKOQL_PR15_PG_DSN").expect("set isolated PostgreSQL DSN");
        let table = format!("pr15_orders_{}", std::process::id());
        let mut pg = postgres::Client::connect(&dsn, postgres::NoTls).unwrap();
        pg.batch_execute(&format!(
            "CREATE TABLE {table} (id INTEGER PRIMARY KEY); \
            INSERT INTO {table} SELECT generate_series(1,100000);"
        ))
        .unwrap();
        let (k, db) = m3_kernel("interchange-postgres-100k");
        let mut source = crate::sources::testkit::sqlite_source("scale_pg", None);
        source.kind = crate::sources::SourceKind::Postgres;
        source.timeout_secs = 300;
        let document = serde_json::json!({"version": "0.3.0.dev0", "name": "shop",
            "datasets": [{"name": table, "source": table, "primary_key": ["id"],
                "fields": [{"name": "id", "expression": {"sql": "\"id\""}, "datatype": "Integer"}]}]}).to_string();
        crate::sources::with_test_sources(
            vec![source.clone()],
            vec![("scale_pg".into(), dsn)],
            || {
                crate::sources::service::tool_sources_discover(
                    &k,
                    &serde_json::json!({"source": "scale_pg"}),
                    &db.to_string_lossy(),
                )
                .unwrap();
                let (status, body) = m3_call(
                    &k,
                    &db,
                    "POST",
                    "/api/v1/ontology/interchange/import",
                    serde_json::json!({"format": "ossie_0_3", "document": document,
                    "source_bindings": {table.clone(): "scale_pg"}, "persist_proposals": true}),
                );
                assert_eq!(status, "200 OK", "{body}");
                let proposals = k
                    .scan_by_type(
                        &crate::Subject::with_roles("admin", &["admin"]),
                        aikoql_kernel::knowledge::proposal::PROPOSAL_TYPE,
                    )
                    .unwrap();
                let ids: Vec<_> = proposals.iter().map(|proposal| proposal.koid).collect();
                for id in &ids {
                    for (actor, kind) in [
                        ("requester", ReviewKind::RequestReview),
                        ("reviewer", ReviewKind::Approve),
                    ] {
                        k.review(Review {
                            context: crate::Subject::with_roles(actor, &["admin"]).into(),
                            target: *id,
                            kind,
                            rationale: None,
                            evidence: Vec::new(),
                        })
                        .unwrap();
                    }
                }
                let (status, body) = m3_call(
                    &k,
                    &db,
                    "POST",
                    "/api/v1/ontology/interchange/adopt",
                    serde_json::json!({"namespace": "shop", "version": "1", "expected_version": 0,
                    "proposals": ids.iter().map(|id| id.to_hex()).collect::<Vec<_>>()}),
                );
                assert_eq!(status, "200 OK", "{body}");
                let imported = crate::sources::import::tool_sources_import(
                    &k,
                    &serde_json::json!({"source": "scale_pg", "containers": [table.clone()]}),
                    &db.to_string_lossy(),
                )
                .unwrap();
                assert_eq!(imported["imported"][&table], 100_000, "{imported}");
            },
        );
        // The connector is now unreachable. Concurrent declaration imports use
        // configured identity only and must atomically deduplicate their run.
        let disconnected = "host=127.0.0.1 port=1 user=none dbname=none".to_owned();
        crate::sources::with_test_sources(
            vec![source],
            vec![("scale_pg".into(), disconnected)],
            || {
                let mut other: serde_json::Value = serde_json::from_str(&document).unwrap();
                other["name"] = serde_json::json!("shop_disconnected");
                let request = serde_json::json!({"format": "ossie_0_3", "document": other.to_string(),
                "source_bindings": {table.clone(): "scale_pg"}, "persist_proposals": true});
                let (first, second) = std::thread::scope(|scope| {
                    let a = scope.spawn(|| {
                        m3_call(
                            &k,
                            &db,
                            "POST",
                            "/api/v1/ontology/interchange/import",
                            request.clone(),
                        )
                    });
                    let b = scope.spawn(|| {
                        m3_call(
                            &k,
                            &db,
                            "POST",
                            "/api/v1/ontology/interchange/import",
                            request.clone(),
                        )
                    });
                    (a.join().unwrap(), b.join().unwrap())
                });
                assert_eq!(first.0, "200 OK", "{}", first.1);
                assert_eq!(second.0, "200 OK", "{}", second.1);
                assert_eq!(
                    first.1["data"]["recorded"]["run"],
                    second.1["data"]["recorded"]["run"]
                );
            },
        );
        pg.batch_execute(&format!("DROP TABLE {table}")).unwrap();
    }

    #[test]
    fn interchange_never_ignores_requested_ontology_version_or_unknown_option() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-options");
        let (saved, _) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": m3_def("shop", "Order")}),
        );
        assert_eq!(saved, "200 OK");
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology/interchange/export",
            serde_json::json!({"format": "ossie_0_3", "version": 999}),
        );
        assert_eq!(status, "415 Unsupported Media Type", "{body}");
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology/interchange/export",
            serde_json::json!({"format": "ossie_0_3", "surprise": "SECRET-CANARY"}),
        );
        assert_eq!(status, "400 Bad Request", "{body}");
        assert!(!body.to_string().contains("SECRET-CANARY"));
    }

    #[test]
    fn interchange_export_reads_the_requested_historical_version() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-history");
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": m3_def("shop", "Order")}),
        );
        assert_eq!(status, "200 OK", "{body}");
        let first = body["data"]["version"].as_u64().unwrap();
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": m3_def("shop", "Customer"), "expected_version": first}),
        );
        assert_eq!(status, "200 OK", "{body}");
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology/interchange/export",
            serde_json::json!({
                "format": "jsonld", "version": first, "allow_approximation": true, "allow_drop": true
            }),
        );
        assert_eq!(status, "200 OK", "{body}");
        let text = body["data"]["document"].to_string();
        assert!(
            text.contains("4f72646572"),
            "historical Order class missing: {text}"
        );
        assert!(
            !text.contains("437573746f6d6572"),
            "new Customer class leaked: {text}"
        );
    }

    #[test]
    fn interchange_export_uses_activated_version_when_head_is_newer() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-older-activation");
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": m3_def("shop", "Order")}),
        );
        assert_eq!(status, "200 OK", "{body}");
        let (active, _) = crate::http::active_ontology_for(&k, None).unwrap();
        // A restored store can have an ontology edit newer than its last
        // activation. Only the activation's version may be exported.
        let raw = k.clone_handle().with_ungoverned_ontology_writes(true);
        crate::tools::tool_remember(
            &raw,
            &serde_json::json!({
                "subject": "admin", "roles": ["admin"], "type_name": "Ontology",
                "koid": active.koid.to_hex(),
                "properties": {"namespace": "shop", "version": "2", "classes": [{"name": "Later"}]}
            }),
        )
        .unwrap();
        let (status, exported) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology/interchange/export",
            serde_json::json!({"format": "jsonld", "allow_approximation": true, "allow_drop": true}),
        );
        assert_eq!(status, "200 OK", "{exported}");
        let text = exported["data"]["document"].to_string();
        assert!(
            text.contains("4f72646572"),
            "activated Order missing: {text}"
        );
        assert!(
            !text.contains("4c61746572"),
            "unactivated Later leaked: {text}"
        );
        let export = serde_json::json!({"format": "jsonld", "allow_approximation": true, "allow_drop": true});
        let (status, viewer) = m3_call_as(
            &k,
            &db,
            &["viewer"],
            "POST",
            "/api/v1/ontology/interchange/export",
            export.clone(),
        );
        assert_eq!(status, "200 OK", "{viewer}");
        let context: crate::KnowledgeContext =
            crate::Subject::with_roles("admin", &["admin"]).into();
        let head = raw.get(context.clone(), &active.koid).unwrap();
        let mut update =
            aikoql_kernel::RememberRequest::update(context, head.koid, head.metadata.clone());
        update.expected_version = Some(head.version);
        update.properties = head.properties.clone();
        update.security = Some(aikoql_kernel::SecurityDescriptor {
            owner: "admin".into(),
            acl: Vec::new(),
            classification: None,
        });
        raw.remember(update).unwrap();
        let (status, denied) = m3_call_as(
            &k,
            &db,
            &["viewer"],
            "POST",
            "/api/v1/ontology/interchange/export",
            export,
        );
        assert_eq!(status, "403 Forbidden", "{denied}");
    }

    #[test]
    fn interchange_exports_previous_release_stored_ontology_after_restart() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("interchange-legacy-export");
        // This fixture was written before schema_version existed; do not
        // regenerate it through the current ontology encoder.
        let stored: aikoql_kernel::kom::PropertyMap = serde_json::from_str(include_str!(
            "../../../../kernel/tests/fixtures/ontology-legacy/multi_mapping.json"
        ))
        .unwrap();
        assert!(!stored.contains_key("schema_version"));
        let plain = crate::helpers::value_to_json(&crate::Value::Map(stored));
        crate::tools::tool_remember(
            &k.clone_handle()
                .with_unvalidated_ontology_writes(true)
                .with_ungoverned_ontology_writes(true),
            &serde_json::json!({"subject": "admin", "roles": ["admin"],
                "type_name": "Ontology", "properties": plain}),
        )
        .unwrap();
        drop(k);
        let reopened = b_open(&db);
        let (status, body) = m3_call(
            &reopened,
            &db,
            "POST",
            "/api/v1/ontology/interchange/export",
            serde_json::json!({"format": "ossie_0_3", "allow_drop": true,
                "allow_approximation": true}),
        );
        assert_eq!(status, "200 OK", "{body}");
        assert_eq!(body["data"]["document"]["name"], "crm");
        assert_eq!(
            body["data"]["document"]["datasets"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        m3_cleanup(reopened, db);
    }

    #[test]
    #[ignore = "requires AIKOQL_BIRD_PREPARED pointing to prepared BIRD dev dbs"]
    fn interchange_bird_card_games_schema_imports_as_untrusted_proposals() {
        let _serial = crate::http::ontology_serial();
        let prepared = std::env::var("AIKOQL_BIRD_PREPARED")
            .expect("set AIKOQL_BIRD_PREPARED to the prepared BIRD dev dbs directory");
        let path = std::path::Path::new(&prepared).join("card_games.sqlite");
        let conn =
            rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .expect("open prepared BIRD card_games read-only");
        let mut stmt = conn.prepare("PRAGMA table_info(\"cards\")").unwrap();
        let columns: Vec<(String, String, i64)> = stmt
            .query_map([], |row| Ok((row.get(1)?, row.get(2)?, row.get(5)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(columns.len(), 74, "prepared BIRD schema changed");
        let fields: Vec<_> = columns
            .iter()
            .map(|(name, ty, _)| {
                let datatype = match ty.as_str() {
                    "INTEGER" => "Integer",
                    "REAL" => "Float",
                    "TEXT" => "String",
                    other => panic!("unexpected BIRD column type {other}"),
                };
                serde_json::json!({
                    "name": name,
                    "expression": {"sql": format!("\"{}\"", name.replace('"', "\"\""))},
                    "datatype": datatype
                })
            })
            .collect();
        let mut keys: Vec<_> = columns
            .iter()
            .filter(|(_, _, ordinal)| *ordinal > 0)
            .collect();
        keys.sort_by_key(|(_, _, ordinal)| *ordinal);
        let keys: Vec<_> = keys.into_iter().map(|(name, _, _)| name).collect();
        let document = serde_json::json!({
            "version": "0.3.0.dev0",
            "name": "bird_card_games",
            "datasets": [{
                "name": "cards",
                "source": "cards",
                "primary_key": keys,
                "fields": fields
            }]
        });
        let (k, db) = m3_kernel("interchange-bird-card-games");
        let source = crate::sources::testkit::sqlite_source("bird", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let (status, body) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({
                    "format": "ossie_0_3",
                    "document": document.to_string(),
                    "source_bindings": {"cards": "bird"},
                    "persist_proposals": true
                }),
            );
            assert_eq!(status, "200 OK", "{body}");
            assert_eq!(body["data"]["recorded"]["proposals"], 76);
            assert_eq!(
                body["data"]["report"]["losses"].as_array().unwrap().len(),
                78
            );
            assert!(crate::http::active_ontology_for(&k, None).is_none());
        });
    }

    #[test]
    #[ignore = "requires AIKOQL_SPIDER_PREPARED pointing to prepared Spider dbs"]
    fn interchange_spider_coffee_shop_schema_imports_as_untrusted_proposals() {
        let _serial = crate::http::ontology_serial();
        let prepared = std::env::var("AIKOQL_SPIDER_PREPARED")
            .expect("set AIKOQL_SPIDER_PREPARED to the prepared Spider dbs directory");
        let path = std::path::Path::new(&prepared).join("coffee_shop.sqlite");
        let conn =
            rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .expect("open prepared Spider coffee_shop read-only");
        let mut datasets = Vec::new();
        for table in ["happy_hour", "happy_hour_member", "member", "shop"] {
            let mut stmt = conn
                .prepare(&format!("PRAGMA table_info(\"{table}\")"))
                .unwrap();
            let columns: Vec<(String, String, i64)> = stmt
                .query_map([], |row| Ok((row.get(1)?, row.get(2)?, row.get(5)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let fields: Vec<_> = columns.iter().map(|(name, ty, _)| {
                let datatype = match ty.as_str() { "INT" => "Integer", "REAL" => "Float", "TEXT" => "String", other => panic!("unexpected Spider type {other}") };
                serde_json::json!({"name": name, "expression": {"sql": format!("\"{}\"", name.replace('"', "\"\""))}, "datatype": datatype})
            }).collect();
            let mut keys: Vec<_> = columns
                .iter()
                .filter(|(_, _, ordinal)| *ordinal > 0)
                .collect();
            keys.sort_by_key(|(_, _, ordinal)| *ordinal);
            let keys: Vec<_> = keys.into_iter().map(|(name, _, _)| name).collect();
            datasets.push(serde_json::json!({"name": table, "source": table, "primary_key": keys, "fields": fields}));
        }
        assert_eq!(
            datasets
                .iter()
                .map(|d| d["fields"].as_array().unwrap().len())
                .sum::<usize>(),
            19
        );
        let document = serde_json::json!({"version": "0.3.0.dev0", "name": "spider_coffee_shop", "datasets": datasets});
        let (k, db) = m3_kernel("interchange-spider-coffee-shop");
        let source = crate::sources::testkit::sqlite_source("spider", None);
        crate::sources::with_test_sources(vec![source], vec![], || {
            let (status, body) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/ontology/interchange/import",
                serde_json::json!({
                    "format": "ossie_0_3", "document": document.to_string(),
                    "source_bindings": {"happy_hour": "spider", "happy_hour_member": "spider", "member": "spider", "shop": "spider"},
                    "persist_proposals": true
                }),
            );
            assert_eq!(status, "200 OK", "{body}");
            assert!(body["data"]["recorded"]["proposals"].as_u64().unwrap() >= 20);
            assert!(crate::http::active_ontology_for(&k, None).is_none());
        });
    }

    #[test]
    fn a_match_with_named_params_is_a_read_route() {
        let read = r#"{"query":"MATCH Doc WHERE name == :who RETURN *","params":{"who":"Alice"}}"#;
        assert!(!is_write_route("/api/v1/aikoql", read));
        // a write stays a write, and an unbindable query fails closed
        let write = r#"{"query":"DELETE Doc :who","params":{"who":"x"}}"#;
        assert!(is_write_route("/api/v1/aikoql", write));
        let unbound = r#"{"query":"MATCH Doc WHERE name == :who RETURN *","params":{}}"#;
        assert!(is_write_route("/api/v1/aikoql", unbound));
    }

    /// A governance refusal is answered with the status a caller can act on: not allowed (403),
    /// out of order (409), and an id nothing readable is stored under (404).
    #[test]
    fn governance_refusals_map_to_statuses() {
        for (code, status) in [
            ("ONT-GOV-004", 403),
            ("ONT-GOV-005", 403),
            ("ONT-GOV-007", 403),
            ("ONT-GOV-009", 403),
            ("ONT-GOV-008", 409),
        ] {
            assert_eq!(
                ontology_refusal_status(&format!("invalid object: {code} at record")),
                Some(status),
                "{code}"
            );
        }
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("gov-status");
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": m3_def("shop", "A")}),
        );
        assert_eq!(status, "200 OK", "{body}");
        let certify = |roles: &[&str], element: &str, kind: &str| {
            m3_call_as(
                &k,
                &db,
                roles,
                "POST",
                "/api/v1/ontology/certify",
                serde_json::json!({"section": "classes", "element": element, "kind": kind,
                                   "level": "gold", "valid_for_days": 30}),
            )
        };
        for (roles, element, kind, want) in [
            (&["editor"][..], "A", "certify", "403 Forbidden"),
            (&["agent", "admin"][..], "A", "certify", "403 Forbidden"),
            (&["admin"][..], "Nope", "certify", "409 Conflict"),
            (&["admin"][..], "A", "renew", "409 Conflict"),
            (&["admin"][..], "A", "bless", "400 Bad Request"),
            (&["admin"][..], "A", "certify", "200 OK"),
        ] {
            let (status, body) = certify(roles, element, kind);
            assert_eq!(status, want, "{roles:?} {element} {kind}: {body}");
        }
        // a proposal id nothing is stored under
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology/review",
            serde_json::json!({"proposal": "00000000271000000099000000c0ffee", "kind": "approve"}),
        );
        assert_eq!(status, "404 Not Found", "{body}");
        // a governed record is written only by publication
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/remember",
            serde_json::json!({"type_name": "aikoql:decision", "properties": {"kind": "approve"}}),
        );
        assert_eq!(status, "403 Forbidden", "{body}");
        let _ = std::fs::remove_dir_all(&db);
    }

    /// The embedder runs on a live server: after it has caught up with a publication, the version
    /// GET reports is the version a save must name. Enrichment never versions a governed record
    /// (the ontology, its impact report, its decision, its active-version record, a
    /// certification), while an ordinary object still gets its vector.
    #[test]
    fn an_ontology_saves_after_the_embedder_has_caught_up() {
        use aikoql_scheduler::SchedulerJob;
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("governed-embed");
        let engine = std::sync::Arc::new(aikoql_semantic::SemanticEngine::new(
            std::sync::Arc::new(aikoql_semantic::EmbeddingEnricher::new(
                std::sync::Arc::new(aikoql_semantic::MockEmbeddingProvider::with_dim(8)),
                "mock-8",
            )),
        ));
        let sched = crate::Scheduler::new();
        sched.register(engine.clone());
        sched.start_all(&k).expect("the embedder starts");
        // the live loop handles events in journal order and its own write-backs are events too:
        // once its watermark reaches the journal head, everything committed so far is handled
        let caught_up = || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                let head = k.journal_head().expect("journal head").0;
                if engine.water() >= head {
                    return;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the embedder never caught up: water {} < head {head}",
                    engine.water()
                );
                std::thread::yield_now();
            }
        };
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": m3_def("shop", "A")}),
        );
        assert_eq!(status, "200 OK", "{body}");
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology/certify",
            serde_json::json!({"section": "classes", "element": "A", "kind": "certify",
                               "level": "gold", "valid_for_days": 30}),
        );
        assert_eq!(status, "200 OK", "{body}");
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/remember",
            serde_json::json!({"type_name": "Note", "properties": {"body": "an ordinary note"}}),
        );
        assert_eq!(status, "200 OK", "{body}");
        let note =
            crate::KOID::from_hex(body["data"]["koid"].as_str().expect("koid")).expect("a koid");
        caught_up();

        let (status, body) = m3_call(&k, &db, "GET", "/api/v1/ontology", serde_json::json!({}));
        assert_eq!(status, "200 OK", "{body}");
        let version = body["data"]["version"].as_u64().expect("a version");
        let mut def = m3_def("shop", "A");
        def["classes"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"name": "B"}));
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": def, "expected_version": version}),
        );
        assert_eq!(
            status, "200 OK",
            "a save naming GET's version {version}: {body}"
        );
        caught_up();
        let (status, body) = m3_call(&k, &db, "GET", "/api/v1/ontology", serde_json::json!({}));
        assert_eq!(status, "200 OK", "{body}");
        assert_eq!(
            body["data"]["version"].as_u64(),
            Some(version + 1),
            "{body}"
        );
        let admin = crate::Subject::with_roles("admin", &["admin"]);
        let ordinary = k.get(&admin, &note).expect("the note");
        assert!(
            ordinary.semantic.is_some(),
            "an ordinary object gets its vector"
        );
        // only publication versions them: the ontology and its active-version record moved once
        // per save; each save stored a new impact report and decision; one certification
        for (ty, count, version) in [
            (crate::ONTOLOGY_TYPE, 1, 2),
            (
                aikoql_kernel::knowledge::governance::ACTIVE_ONTOLOGY_TYPE,
                1,
                2,
            ),
            (aikoql_kernel::knowledge::governance::IMPACT_TYPE, 2, 1),
            (aikoql_kernel::knowledge::governance::DECISION_TYPE, 2, 1),
            (
                aikoql_kernel::knowledge::governance::CERTIFICATION_TYPE,
                1,
                1,
            ),
        ] {
            let kos = k.scan_by_type(&admin, ty).expect("scan");
            assert_eq!(kos.len(), count, "{ty}");
            for ko in kos {
                assert_eq!(ko.version, version, "{ty} was re-versioned");
                assert!(ko.semantic.is_none(), "{ty} was enriched");
            }
        }
        sched.shutdown_all();
        m3_cleanup(k, db);
    }

    /// Every route that changes the ontology or records a governance decision is a write the
    /// viewer gate closes; reading history and certifications is not.
    #[test]
    fn every_ontology_write_route_is_gated() {
        for p in [
            "/api/v1/ontology",
            "/api/v1/discover-ontology",
            "/api/v1/ontology/certify",
            "/api/v1/ontology/review",
            "/api/v1/ontology/adopt",
            "/api/v1/ontology/rollback",
        ] {
            assert!(is_write_route(p, "{}"), "{p}");
        }
        for p in [
            "/api/v1/ontology/history",
            "/api/v1/ontology/certification",
            "/api/v1/ontology/validate",
        ] {
            assert!(!is_write_route(p, "{}"), "{p}");
        }
    }

    // ---- Studio hardening M3: one active ontology, saved in place with CAS ----

    fn m3_kernel(tag: &str) -> (crate::Kernel, std::path::PathBuf) {
        let db = std::env::temp_dir().join(format!("mnemo-m3-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db);
        let k = crate::Kernel::open(
            std::sync::Arc::new(
                aikoql_storage_v2::AikoqlStorageEngineV2::open(&db).expect("open store"),
            ),
            std::sync::Arc::new(crate::SystemClock),
            0,
        )
        .expect("open kernel");
        (k, db)
    }

    fn m3_call(
        k: &crate::Kernel,
        db: &std::path::Path,
        method: &str,
        path: &str,
        body: serde_json::Value,
    ) -> (String, serde_json::Value) {
        m3_call_as(k, db, &["admin"], method, path, body)
    }

    #[test]
    fn malformed_create_is_a_client_error_on_the_rest_entry_point() {
        let (k, db) = m3_kernel("fabric-compile-error");
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/aikoql",
            serde_json::json!({"query": "CREATE District { district_code: 33 }"}),
        );
        assert_eq!(status, "400 Bad Request", "{body}");
    }

    fn m3_call_as(
        k: &crate::Kernel,
        db: &std::path::Path,
        roles: &[&str],
        method: &str,
        path: &str,
        body: serde_json::Value,
    ) -> (String, serde_json::Value) {
        m3_call_raw_as(k, db, roles, method, path, &body.to_string())
    }

    fn m3_call_raw_as(
        k: &crate::Kernel,
        db: &std::path::Path,
        roles: &[&str],
        method: &str,
        path: &str,
        body: &str,
    ) -> (String, serde_json::Value) {
        let sessions = Mutex::new(HashMap::new());
        sessions.lock().unwrap().insert(
            "tok".into(),
            crate::HttpSession {
                username: roles.join("-"),
                roles: roles.iter().map(|r| r.to_string()).collect(),
                created: std::time::Instant::now(),
                ttl_secs: 86_400,
            },
        );
        let rate = Mutex::new(crate::rate_limiter::RateLimiter::new(false, 1));
        let (status, _ct, out) = route_v1(
            method,
            path,
            body,
            k,
            &db.to_string_lossy(),
            &sessions,
            Some("tok".into()),
            &rate,
            None,
        );
        (
            status,
            serde_json::from_str(&out).unwrap_or(serde_json::json!({"raw": out})),
        )
    }

    #[test]
    fn metric_routes_answer_through_the_metric_tools() {
        use serde_json::json;
        crate::sources::import::metric_over_imported_rows::with_revenue(|k| {
            let db = crate::sources::testkit::tmp_db("metric-rest");
            let q = |roles: &[&str], path: &str, body: serde_json::Value| {
                m3_call_as(k, &db, roles, "POST", path, body)
            };
            let (status, out) = q(
                &["admin"],
                "/api/v1/metrics/query",
                json!({"metric": "revenue", "group_by": ["region"]}),
            );
            assert!(status.starts_with("200"), "{status} {out}");
            assert_eq!(out["data"]["outcome"], "answered", "{out}");
            assert_eq!(out["data"]["groups"][0]["value"], "100.25", "{out}");
            // a refusal is an answer, not an error status
            let (status, out) = q(
                &["admin"],
                "/api/v1/metrics/answerable",
                json!({"metric": "profit"}),
            );
            assert!(status.starts_with("200"), "{status} {out}");
            assert_eq!(
                out["data"]["categories"],
                json!(["concept_absent"]),
                "{out}"
            );
            // neither route writes: a viewer may ask
            for path in ["/api/v1/metrics/query", "/api/v1/metrics/answerable"] {
                let (status, out) = q(&["viewer"], path, json!({"metric": "revenue"}));
                assert!(status.starts_with("200"), "{path}: {status} {out}");
            }
            // the body is checked against the tool's arguments
            let (status, out) = q(
                &["admin"],
                "/api/v1/metrics/query",
                json!({"metric": "revenue", "bogus": 1}),
            );
            assert!(status.starts_with("400"), "{status} {out}");
            // the tenant is gated before the route: a caller given no tenant may not name one
            let (status, out) = q(
                &["viewer"],
                "/api/v1/metrics/query",
                json!({"metric": "revenue", "tenant": "acme"}),
            );
            assert!(status.starts_with("403"), "{status} {out}");
            // and a scope with no ontology of its own is never answered from another's
            let (status, out) = q(
                &["admin"],
                "/api/v1/metrics/query",
                json!({"metric": "revenue", "tenant": "acme"}),
            );
            assert!(status.starts_with("200"), "{status} {out}");
            assert_eq!(
                out["data"]["categories"],
                json!(["concept_absent"]),
                "{out}"
            );
            assert!(out["data"].get("groups").is_none(), "{out}");
        });
    }

    fn m3_def(ns: &str, class: &str) -> serde_json::Value {
        serde_json::json!({
            "namespace": ns, "version": "1.0",
            "classes": [{"name": class}], "relationships": [], "mappings": [],
        })
    }

    fn m3_ontology_kos(k: &crate::Kernel) -> usize {
        k.scan_by_type(
            &crate::Subject::with_roles("admin", &["admin"]),
            crate::ONTOLOGY_TYPE,
        )
        .expect("scan")
        .len()
    }

    /// A REST call naming a tenant the signed-in user may not use is refused 403 and audited
    /// exactly once (`denied:tenant`), on a POST body and on a GET query string.
    #[test]
    fn a_rest_tenant_refusal_is_audited_exactly_once() {
        let (k, db) = m3_kernel("rest-tenant-audit");
        let log = format!("{}.audit.log", db.to_string_lossy());
        let denials = || {
            std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .filter(|l| l.contains("\"denied:tenant\""))
                .count()
        };
        for (method, path, body) in [
            (
                "POST",
                "/api/v1/aikoql",
                json!({"query": "MATCH n RETURN *", "tenant": "acme"}),
            ),
            ("GET", "/api/v1/ontology?tenant=acme", json!({})),
        ] {
            let before = denials();
            let (status, out) = m3_call_as(&k, &db, &["viewer"], method, path, body);
            assert!(status.starts_with("403"), "{method} {path}: {status} {out}");
            assert_eq!(
                denials() - before,
                1,
                "{method} {path}: audited {} times",
                denials() - before
            );
        }
        m3_cleanup(k, db);
    }

    fn m3_cleanup(k: crate::Kernel, db: std::path::PathBuf) {
        drop(k);
        let _ = std::fs::remove_dir_all(&db);
        let _ = std::fs::remove_file(format!("{}.audit.log", db.to_string_lossy()));
    }

    /// Captures every log line at WARN and above written while `f` runs.
    fn m3_warnings(f: impl FnOnce()) -> String {
        #[derive(Clone, Default)]
        struct Buf(std::sync::Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf::default();
        let out = buf.clone();
        let sub = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(move || out.clone())
            .finish();
        tracing::subscriber::with_default(sub, f);
        let bytes = buf.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    /// A stored ontology the decoder refuses (here: relationship limits out of
    /// range, written through the generic object path) leaves its scope with an
    /// empty ontology, and says so as a warning naming the scope and the field;
    /// the save tool refuses the same value at the boundary.
    #[test]
    fn m3_a_stored_ontology_the_decoder_refuses_is_a_named_warning() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("refused");
        // a store holding what this build refuses: written before the check, or restored
        let k = k
            .with_unvalidated_ontology_writes(true)
            .with_ungoverned_ontology_writes(true);
        let def = |max: i64| {
            serde_json::json!({
                "namespace": "ns", "version": "1.0",
                "classes": [{"name": "A"}, {"name": "B"}],
                "relationships": [{"name": "a_to_b", "domain": "A", "range": "B", "max_count": max}],
            })
        };
        for (tenant, max) in [(None, -1i64), (Some("acme"), 1i64 << 32)] {
            let mut a = serde_json::json!({
                "subject": "admin", "roles": ["admin"], "type_name": "Ontology", "properties": def(max),
            });
            if let Some(t) = tenant {
                a["tenant"] = serde_json::json!(t);
            }
            crate::tools::tool_remember(&k, &a).expect("the generic path stores it");
        }
        let logs = m3_warnings(|| {
            let reg = crate::http::load_ontology_registry(&k);
            assert!(
                reg.resolve_class("A").is_none(),
                "a refused ontology is not used"
            );
            crate::http::refresh_ontologies(&k);
            assert!(
                crate::http::registry_for(Some("acme"))
                    .is_none_or(|r| r.resolve_class("A").is_none()),
                "the tenant's refused ontology is not used either"
            );
        });
        assert!(
            logs.contains("WARN"),
            "a refused ontology must be a warning: {logs:?}"
        );
        assert!(
            logs.contains("a_to_b") && logs.contains("max_count"),
            "the warning names the field: {logs:?}"
        );
        assert!(
            logs.contains("acme"),
            "the tenant's warning names the tenant: {logs:?}"
        );
        // the boundary refuses it outright
        let err = crate::tools::tool_save_ontology(&k, &serde_json::json!({"definition": def(-1)}))
            .expect_err("the save tool refuses an out-of-range limit");
        assert!(err.contains("max_count"), "{err}");
        m3_cleanup(k, db);
    }

    #[test]
    fn validate_route_reports_without_writing() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("validate-route");
        let before = k.journal_head().unwrap();
        let mut def = m3_def("v", "Thing");
        def["mappings"] = serde_json::json!([
            {"source": "native", "physical_type": "Thing", "class": "Nope", "property_map": {}}
        ]);
        let (status, out) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology/validate",
            serde_json::json!({"definition": m3_def("v", "Thing")}),
        );
        assert_eq!(status, "200 OK", "{out}");
        assert_eq!(out["data"]["valid"], true, "{out}");
        // a draft the decoder refuses is a bad request naming its code
        let (status, out) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology/validate",
            serde_json::json!({"definition": def}),
        );
        assert_eq!(status, "400 Bad Request", "{out}");
        assert_eq!(k.journal_head().unwrap(), before, "nothing was written");
    }

    #[test]
    fn m3_a_scope_with_a_newer_ontology_refuses_every_save() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("newer-schema");
        let canary = "canary-9d2a-stored-text";
        // A newer server stores a version-3 discovered ontology: no save here targets that object.
        let newer = k
            .clone_handle()
            .with_known_ontology_schema(3)
            .with_ungoverned_ontology_writes(true);
        let mut def = m3_def("newer-ns", "NewerClass");
        def["schema_version"] = serde_json::json!(3);
        def["classes"][0]["description"] = serde_json::json!(canary);
        crate::tools::tool_remember(
            &newer,
            &serde_json::json!({
                "subject": "admin", "roles": ["admin"], "type_name": "Ontology",
                "tags": ["auto-discovered"], "properties": def,
            }),
        )
        .expect("the newer server stores it");
        drop(newer);
        let before = m3_ontology_kos(&k);
        let logs = m3_warnings(|| {
            for (path, body) in [
                (
                    "/api/v1/ontology",
                    serde_json::json!({"definition": m3_def("mine", "Mine")}),
                ),
                ("/api/v1/discover-ontology", serde_json::json!({})),
            ] {
                let (status, out) = m3_call(&k, &db, "POST", path, body);
                // the stored state is ahead of this server: a conflict, never a server error
                assert_eq!(status, "409 Conflict", "{path}: {out}");
                let text = out.to_string();
                assert!(text.contains("ONT-CODEC-001"), "{path}: {text}");
                assert!(!text.contains(canary), "{path} echoed stored text: {text}");
            }
        });
        assert!(!logs.contains(canary), "a log echoed stored text: {logs}");
        assert_eq!(
            m3_ontology_kos(&k),
            before,
            "a refused save wrote an ontology"
        );
        // The newer ontology still reads, and another tenant's scope still saves.
        let (status, body) = m3_call(&k, &db, "GET", "/api/v1/ontology", serde_json::json!({}));
        assert_eq!(status, "200 OK", "{body}");
        assert_eq!(
            body["data"]["properties"]["namespace"], "newer-ns",
            "{body}"
        );
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": m3_def("acme", "AcmeClass"), "tenant": "acme"}),
        );
        assert_eq!(status, "200 OK", "{body}");
        m3_cleanup(k, db);
    }

    /// AIKOQL-005: REST remember refuses a provenance tag (400 INVALID_ARGUMENT), never echoes
    /// it, and writes nothing.
    #[test]
    fn a005_rest_remember_refuses_provenance_tags() {
        let (k, db) = m3_kernel("a005-tags");
        let body = serde_json::json!({"type_name": "A005Note", "properties": {"_draft": 1},
                                      "tags": ["src:secret-crm"]});
        let (status, out) = m3_call(&k, &db, "POST", "/api/v1/remember", body);
        assert_eq!(status, "400 Bad Request", "{out}");
        let text = out.to_string();
        assert!(text.contains("INVALID_ARGUMENT"), "{text}");
        assert!(!text.contains("secret-crm"), "{text}");
        let admin = crate::Subject::with_roles("admin", &["admin"]);
        assert!(k.scan_by_type(&admin, "A005Note").unwrap().is_empty());
        m3_cleanup(k, db);
    }

    /// The graph route reads its query string: a type filter keeps only that type, and detail
    /// brings the properties.
    #[test]
    fn the_graph_route_reads_its_filters() {
        let (k, db) = m3_kernel("graph-filters");
        for ty in ["Alpha", "Beta"] {
            let body = serde_json::json!({"type_name": ty, "properties": {"name": ty}});
            let (status, out) = m3_call(&k, &db, "POST", "/api/v1/remember", body);
            assert_eq!(status, "200 OK", "{out}");
        }
        let (status, out) = m3_call(
            &k,
            &db,
            "GET",
            "/api/v1/graph?type=Alpha&detail=1",
            serde_json::json!({}),
        );
        assert_eq!(status, "200 OK", "{out}");
        let nodes = out["data"]["nodes"].as_array().expect("nodes").clone();
        let types: Vec<&str> = nodes
            .iter()
            .map(|n| n["type_name"].as_str().unwrap())
            .collect();
        assert_eq!(types, ["Alpha"], "{out}");
        assert_eq!(nodes[0]["properties"]["name"], "Alpha", "{out}");
        m3_cleanup(k, db);
    }

    #[test]
    fn a_write_only_discovery_may_make_is_forbidden() {
        use aikoql_kernel::knowledge::proposal::{EVIDENCE_TYPE, PROPOSAL_TYPE, RUN_TYPE};
        let (k, db) = m3_kernel("records-forbidden");
        let journal = k.journal_head().unwrap();
        for ty in [PROPOSAL_TYPE, EVIDENCE_TYPE, RUN_TYPE] {
            let body = serde_json::json!({"type_name": ty, "properties": {"kind": "class"}});
            let (status, out) = m3_call(&k, &db, "POST", "/api/v1/remember", body);
            assert_eq!(status, "403 Forbidden", "{ty}: {out}");
            assert!(out.to_string().contains("ONT-SEC-001"), "{ty}: {out}");
        }
        assert_eq!(k.journal_head().unwrap(), journal, "a refused write landed");
        m3_cleanup(k, db);
    }

    #[test]
    fn m3_an_ontology_the_kernel_refuses_is_a_bad_request() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("kernel-refusal");
        let mut shared = m3_def("shared", "A");
        shared["classes"] = serde_json::json!([{"name": "A"}, {"name": "B"}]);
        shared["relationships"] = serde_json::json!([
            {"name": "owns", "domain": "A", "range": "B"},
            {"name": "owns", "domain": "A", "range": "A"},
        ]);
        let mut malformed = m3_def("malformed", "A");
        malformed["schema_version"] = serde_json::json!(0);
        for (code, path, body) in [
            (
                "ONT-REL-002",
                "/api/v1/ontology",
                serde_json::json!({"definition": shared}),
            ),
            (
                "ONT-CODEC-002",
                "/api/v1/remember",
                serde_json::json!({"type_name": "Ontology", "properties": malformed}),
            ),
        ] {
            let (status, out) = m3_call(&k, &db, "POST", path, body);
            assert_eq!(status, "400 Bad Request", "{code}: {out}");
            assert!(out.to_string().contains(code), "{code}: {out}");
        }
        assert_eq!(m3_ontology_kos(&k), 0, "a refused write stored an ontology");
        m3_cleanup(k, db);
    }

    #[test]
    fn m3_the_active_ontology_endpoint_agrees_with_the_compile_registry() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("active");
        for (ns, class, tags) in [
            ("manual-ns", "ManualClass", vec![]),
            ("auto-ns", "AutoClass", vec!["auto-discovered"]), // newer, but manual wins
        ] {
            crate::tools::tool_remember(
                &k.clone_handle().with_ungoverned_ontology_writes(true),
                &serde_json::json!({
                    "subject": "admin", "roles": ["admin"], "type_name": "Ontology",
                    "tags": tags, "properties": m3_def(ns, class),
                }),
            )
            .expect("remember ontology");
        }
        let (status, body) = m3_call(&k, &db, "GET", "/api/v1/ontology", serde_json::json!({}));
        assert_eq!(status, "200 OK", "{body}");
        assert_eq!(body["data"]["source"], "manual", "{body}");
        assert_eq!(
            body["data"]["properties"]["namespace"], "manual-ns",
            "{body}"
        );
        let reg = crate::http::load_ontology_registry(&k);
        assert!(
            reg.resolve_class("ManualClass").is_some() && reg.resolve_class("AutoClass").is_none()
        );
        m3_cleanup(k, db);
    }

    #[test]
    fn m6_the_ontology_endpoint_scopes_to_the_requested_tenant() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("tenant-scope");
        for (ns, class, tenant) in [("g", "GlobalClass", None), ("t", "AcmeClass", Some("acme"))] {
            let mut a = serde_json::json!({
                "subject": "admin", "roles": ["admin"], "type_name": "Ontology",
                "properties": m3_def(ns, class),
            });
            if let Some(t) = tenant {
                a["tenant"] = serde_json::json!(t);
            }
            crate::tools::tool_remember(
                &k.clone_handle().with_ungoverned_ontology_writes(true),
                &a,
            )
            .expect("remember ontology");
        }
        let ns_of = |path: &str| {
            let (status, body) = m3_call(&k, &db, "GET", path, serde_json::json!({}));
            assert_eq!(status, "200 OK", "{body}");
            body["data"]["properties"]["namespace"].clone()
        };
        assert_eq!(ns_of("/api/v1/ontology"), "g");
        assert_eq!(ns_of("/api/v1/ontology?tenant=acme"), "t");
        let (_, none) = m3_call(
            &k,
            &db,
            "GET",
            "/api/v1/ontology?tenant=other",
            serde_json::json!({}),
        );
        assert!(none["data"]["active"].is_null(), "{none}");
        m3_cleanup(k, db);
    }

    #[test]
    fn a_rest_ontology_save_or_rediscovery_is_audited() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("audit");
        let (s, out) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": m3_def("ns", "Audited")}),
        );
        assert_eq!(s, "200 OK", "{out}");
        // a refused save is audited too, as an error, by its code: the refusal quotes the
        // definition, the audit line does not
        let mut bad = m3_def("ns", "Child");
        bad["classes"][0]["parent"] = serde_json::json!("SecretParent");
        let (s, out) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": bad}),
        );
        assert_ne!(s, "200 OK", "{out}");
        assert!(out.to_string().contains("SecretParent"), "{out}");
        // a save in a tenant names that tenant
        let (s, out) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": m3_def("ns", "Audited"), "tenant": "acme"}),
        );
        assert_eq!(s, "200 OK", "{out}");
        // a hostile name stays one well-formed line
        let _ = m3_call_as(
            &k,
            &db,
            &["admin", "\n{\"tool\":\"x\"}\u{202e}\u{0}"],
            "POST",
            "/api/v1/discover-ontology",
            serde_json::json!({}),
        );
        let log = std::fs::read_to_string(crate::audit::audit_log_path(&db.to_string_lossy()))
            .unwrap_or_default();
        m3_cleanup(k, db);
        let lines: Vec<serde_json::Value> = log
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        let of = |tool: &str| -> Vec<&serde_json::Value> {
            lines.iter().filter(|l| l["tool"] == tool).collect()
        };
        let saves = of("save_ontology");
        assert_eq!(saves.len(), 3, "every save is audited: {log}");
        assert_eq!(saves[0]["outcome"], "ok", "{log}");
        assert_eq!(saves[1]["outcome"], "error", "{log}");
        assert!(!log.contains("SecretParent"), "{log}");
        assert_eq!(saves[0]["detail"], "rest tenant=- version=1", "{log}");
        assert_eq!(saves[2]["detail"], "rest tenant=acme version=1", "{log}");
        // only a code of the server's shape is logged; a name that looks like one is not
        for (w, code) in [
            ("ONT-MAP-005", true),
            ("ONT-STRUCT-010", true),
            ("AIKOQL1053", true),
            ("ONT-acme-payroll", false),
            ("ONT-MAP-5", false),
            ("AIKOQL", false),
            ("AIKOQL10531", false),
        ] {
            assert_eq!(super::is_code(w), code, "{w}");
        }
        assert!(saves.iter().all(|l| l["agent"] == "admin"), "{log}");
        assert!(
            !log.contains("Audited"),
            "the audit line names the action, never the definition: {log}"
        );
        assert_eq!(of("discover_ontology").len(), 1, "{log}");
        assert_eq!(
            lines.len(),
            log.lines().count(),
            "every line is JSON: {log}"
        );
        assert!(of("x").is_empty(), "{log}");
        // the line says which tenant and which ontology version the write made
        let detail = saves[0]["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("tenant=") && detail.contains("version=1"),
            "{log}"
        );
    }

    #[test]
    fn m3_saving_updates_the_one_ontology_in_place() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("save");
        let (s1, one) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": m3_def("ns", "First")}),
        );
        assert_eq!(s1, "200 OK", "{one}");
        let v1 = one["data"]["version"].as_u64().expect("version");
        let (s2, two) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": m3_def("ns", "Second"), "expected_version": v1}),
        );
        assert_eq!(s2, "200 OK", "{two}");
        assert_eq!(
            one["data"]["koid"], two["data"]["koid"],
            "saved a second KO"
        );
        assert!(two["data"]["version"].as_u64() > Some(v1));
        assert_eq!(
            m3_ontology_kos(&k),
            1,
            "one logical ontology, many versions"
        );
        let reg = crate::http::load_ontology_registry(&k);
        assert!(
            reg.resolve_class("Second").is_some(),
            "registry not republished"
        );
        m3_cleanup(k, db);
    }

    #[test]
    fn m7_saving_with_a_tenant_writes_that_tenants_ontology_only() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("tenant-save");
        let save = |def: serde_json::Value, extra: serde_json::Value| {
            let mut body = serde_json::json!({ "definition": def });
            for (key, v) in extra.as_object().expect("object") {
                body[key] = v.clone();
            }
            m3_call(&k, &db, "POST", "/api/v1/ontology", body)
        };
        let (s, g) = save(m3_def("g", "GlobalClass"), serde_json::json!({}));
        assert_eq!(s, "200 OK", "{g}");
        let (s, t1) = save(
            m3_def("t", "AcmeOne"),
            serde_json::json!({"tenant": "acme"}),
        );
        assert_eq!(s, "200 OK", "{t1}");
        assert_ne!(
            g["data"]["koid"], t1["data"]["koid"],
            "tenant save hit the global KO"
        );
        // the tenant's own revision is checked, not the global one
        let v = t1["data"]["version"].clone();
        let (s, t2) = save(
            m3_def("t", "AcmeTwo"),
            serde_json::json!({"tenant": "acme", "expected_version": v}),
        );
        assert_eq!(s, "200 OK", "{t2}");
        assert_eq!(t1["data"]["koid"], t2["data"]["koid"]);
        assert_eq!(m3_ontology_kos(&k), 2, "one global + one tenant ontology");
        let ns = |p: &str| {
            m3_call(&k, &db, "GET", p, serde_json::json!({})).1["data"]["properties"]["classes"][0]
                ["name"]
                .clone()
        };
        assert_eq!(ns("/api/v1/ontology"), "GlobalClass");
        assert_eq!(ns("/api/v1/ontology?tenant=acme"), "AcmeTwo");
        m3_cleanup(k, db);
    }

    #[test]
    fn m8_an_image_document_compiles_and_an_unsupported_type_is_a_client_error() {
        let (k, db) = m3_kernel("compile-types");
        let compile = |filename: &str, mime: &str, b64: &str| {
            let (s, ingested) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/documents",
                serde_json::json!({"filename": filename, "mime_type": mime, "content_base64": b64}),
            );
            assert_eq!(s, "200 OK", "{ingested}");
            m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/documents/compile",
                serde_json::json!({ "koid": ingested["data"]["koid"] }),
            )
        };
        // a real 1x1 PNG: supported — compiles even with no OCR tool installed
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        let (status, body) = compile("shot.png", "image/png", png);
        assert_eq!(status, "200 OK", "{body}");
        // a type no extractor reads is bad input, not a server fault
        let (status, body) = compile("a.zip", "application/zip", "UEsDBA==");
        assert_eq!(status, "400 Bad Request", "{body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap_or("")
                .contains("unsupported mime type"),
            "{body}"
        );
        m3_cleanup(k, db);
    }

    /// The ontology a document compiles to comes from an extractor nobody has evaluated: the reply says so.
    #[test]
    fn a_compiled_document_labels_its_ontology_experimental() {
        use base64::Engine;
        let (k, db) = m3_kernel("compile-experimental");
        let text =
            "Acme Corp hired Jane Doe on 2024-01-05. Jane Doe works for Acme Corp in Berlin.";
        let (s, ingested) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/documents",
            serde_json::json!({"filename": "note.txt", "mime_type": "text/plain",
                "content_base64": base64::engine::general_purpose::STANDARD.encode(text)}),
        );
        assert_eq!(s, "200 OK", "{ingested}");
        let (s, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/documents/compile",
            serde_json::json!({ "koid": ingested["data"]["koid"] }),
        );
        assert_eq!(s, "200 OK", "{body}");
        let ontology = &body["data"]["ontology"];
        assert_eq!(ontology["experimental"], true, "{ontology}");
        let warnings = ontology["warnings"].to_string();
        assert!(warnings.contains("ONT-GOV-001"), "{warnings}");
        m3_cleanup(k, db);
    }

    #[test]
    fn m8_an_image_reports_its_ocr_outcome_through_ingest_and_compile() {
        use base64::Engine;
        let (k, db) = m3_kernel("image-ocr");
        let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let ingest = |filename: &str, mime: &str, content: String| {
            let (s, body) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/documents",
                serde_json::json!({"filename": filename, "mime_type": mime, "content_base64": content}),
            );
            assert_eq!(s, "200 OK", "{body}");
            body["data"].clone()
        };
        let compile = |koid: &serde_json::Value| {
            m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/documents/compile",
                serde_json::json!({ "koid": koid }),
            )
        };
        let has_tesseract = aikoql_ingestion::tool_available("tesseract");
        // a browser that sends no type, or octet-stream: the extension decides
        let fixtures = [
            (
                "scan.png",
                "",
                &include_bytes!("../../../../ingestion/tests/fixtures/ocr-text.png")[..],
                "image/png",
            ),
            (
                "scan.jpg",
                "application/octet-stream",
                &include_bytes!("../../../../ingestion/tests/fixtures/ocr-text.jpg")[..],
                "image/jpeg",
            ),
        ];
        for (name, sent, bytes, want) in fixtures {
            let d = ingest(name, sent, b64(bytes));
            assert_eq!(d["page_count"], 1, "{name}: {d}");
            let (s, c) = compile(&d["koid"]);
            assert_eq!(s, "200 OK", "{name}: {c}");
            let c = &c["data"];
            assert_eq!(c["mime_type"], want, "{name}");
            assert_eq!(c["extraction_status"], d["status"], "{name}: {c}");
            if has_tesseract {
                assert_eq!(d["status"], "ocr_complete", "{name}: {d}");
                assert!(d["char_count"].as_i64().unwrap() > 0, "{name}: {d}");
                assert!(c["total_chars"].as_i64().unwrap() > 0, "{name}");
                assert!(
                    c.to_string().contains("Utrecht"),
                    "{name}: OCR text compiled"
                );
            } else {
                eprintln!("m8 image-ocr: tesseract absent — asserting the unavailable branch");
                assert_eq!(d["status"], "ocr_unavailable", "{name}: {d}");
                assert_eq!(d["char_count"], 0, "{name}: {d}");
                assert_eq!(c["total_chars"], 0, "{name}");
            }
        }
        // a zero-byte image: stored, but compiling it is bad input, not a 500
        let d = ingest("empty.png", "image/png", String::new());
        let (s, body) = compile(&d["koid"]);
        assert_eq!(s, "400 Bad Request", "{body}");
        m3_cleanup(k, db);
    }

    fn m9_ingest(
        k: &crate::Kernel,
        db: &std::path::Path,
        filename: &str,
        mime: &str,
        bytes: &[u8],
    ) -> (String, serde_json::Value) {
        use base64::Engine;
        m3_call(
            k,
            db,
            "POST",
            "/api/v1/documents",
            serde_json::json!({
                "filename": filename, "mime_type": mime,
                "content_base64": base64::engine::general_purpose::STANDARD.encode(bytes),
            }),
        )
    }

    #[test]
    fn m10_office_and_tabular_formats_are_extracted_and_compile_with_tables() {
        let office = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../ingestion/tests/fixtures/office"
        );
        let read = |f: &str| std::fs::read(format!("{office}/{f}")).expect("fixture");
        let (k, db) = m3_kernel("office");
        // Browsers send "" or a legacy type for these; the extension decides.
        for (file, sent, pages) in [
            ("workbook.xlsx", "", 2),
            ("contacts.csv", "application/vnd.ms-excel", 1),
            ("deck.pptx", "application/octet-stream", 4),
            ("metrics.tsv", "", 1),
        ] {
            let (status, body) = m9_ingest(&k, &db, file, sent, &read(file));
            assert_eq!(status, "200 OK", "{file}: {body}");
            assert_eq!(body["data"]["status"], "extracted", "{file}: {body}");
            assert_eq!(body["data"]["page_count"], pages, "{file}: {body}");
            let (status, compiled) = m3_call(
                &k,
                &db,
                "POST",
                "/api/v1/documents/compile",
                serde_json::json!({ "koid": body["data"]["koid"] }),
            );
            assert_eq!(status, "200 OK", "{file}: {compiled}");
            assert!(
                compiled.to_string().contains("TableCell"),
                "{file}: table cells reach compile as cell-cited facts: {compiled}"
            );
        }
        m3_cleanup(k, db);
    }

    #[test]
    fn m11_a_document_over_a_policy_limit_is_classified_not_silently_ingested() {
        let office = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../ingestion/tests/fixtures/office"
        );
        let dir = std::env::temp_dir().join(format!("aikoql-limit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let art = dir.join("deck");
        std::fs::copy(format!("{office}/deck.pptx"), &art).unwrap();
        let policy = aikoql_ingestion::ProcessingPolicy {
            max_pages: 2,
            ..Default::default()
        };
        let pptx = "application/vnd.openxmlformats-officedocument.presentationml.presentation";
        let out = crate::tools::ingestion::extract_for_ingest_with(
            &dir.to_string_lossy(),
            &art.to_string_lossy(),
            "deck",
            "deck.pptx",
            pptx,
            &policy,
        );
        assert_eq!(out.status, "limit_exceeded");
        assert_eq!(out.pages, 0);
        let err = out.error.unwrap_or_default();
        assert!(
            err.contains("max_pages") && err.contains("4 pages > 2"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m9_an_image_type_no_extractor_reads_is_refused_at_upload() {
        let (k, db) = m3_kernel("heic");
        let (status, body) = m9_ingest(&k, &db, "IMG_0001.heic", "image/heic", b"ftypheic");
        assert_eq!(status, "400 Bad Request", "{body}");
        let msg = body["error"].as_str().unwrap_or("");
        assert!(
            msg.contains("unsupported mime type") && msg.contains("PNG or JPEG"),
            "{body}"
        );
        // non-image types keep the old behaviour: stored, just not extractable
        let (status, body) = m9_ingest(&k, &db, "a.zip", "application/zip", b"PK\x03\x04");
        assert_eq!(status, "200 OK", "{body}");
        m3_cleanup(k, db);
    }

    #[test]
    fn m9_re_uploading_an_image_after_ocr_is_installed_refreshes_its_status() {
        if !aikoql_ingestion::tool_available("tesseract") {
            eprintln!("skip: tesseract not installed");
            return;
        }
        let png = include_bytes!("../../../../ingestion/tests/fixtures/ocr-text.png");
        let (k, db) = m3_kernel("stale-status");
        let sha = aikoql_ingestion::content_hash(png);
        // as left behind by an upload made while OCR was not installed
        k.deploy_document(
            "scan.png",
            "image/png",
            &sha,
            png.len() as i64,
            1,
            0,
            "ocr_unavailable",
            &crate::Subject::with_roles("admin", &["admin"]),
        )
        .expect("seed stale document");
        let (status, body) = m9_ingest(&k, &db, "scan.png", "image/png", png);
        assert_eq!(status, "200 OK", "{body}");
        assert_eq!(body["data"]["status"], "ocr_complete", "{body}");
        let (_, list) = m3_call(
            &k,
            &db,
            "GET",
            "/api/v1/list-documents",
            serde_json::json!({}),
        );
        let doc = &list["data"]["documents"][0];
        assert_eq!(doc["status"], "ocr_complete", "{list}");
        assert!(doc["char_count"].as_i64().unwrap_or(0) > 0, "{list}");
        assert_eq!(
            list["data"]["documents"].as_array().map(|d| d.len()),
            Some(1)
        );
        m3_cleanup(k, db);
    }

    #[test]
    fn m3_a_stale_or_missing_expected_version_cannot_overwrite() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("cas");
        let (_, one) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": m3_def("ns", "First")}),
        );
        let v1 = one["data"]["version"].as_u64().expect("version");
        let (_, two) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": m3_def("ns", "Second"), "expected_version": v1}),
        );
        assert!(two["data"]["version"].is_u64(), "{two}");
        for (label, body) in [
            (
                "stale",
                serde_json::json!({"definition": m3_def("ns", "Lost"), "expected_version": v1}),
            ),
            (
                "missing",
                serde_json::json!({"definition": m3_def("ns", "Lost")}),
            ),
        ] {
            let (status, out) = m3_call(&k, &db, "POST", "/api/v1/ontology", body);
            let want = if label == "stale" {
                "409 Conflict"
            } else {
                "400 Bad Request"
            };
            assert_eq!(status, want, "{label} expected_version: {out}");
        }
        let reg = crate::http::load_ontology_registry(&k);
        assert!(reg.resolve_class("Second").is_some() && reg.resolve_class("Lost").is_none());
        m3_cleanup(k, db);
    }

    #[test]
    fn m3_an_invalid_definition_is_rejected_and_stores_nothing() {
        let _serial = crate::http::ontology_serial();
        let (k, db) = m3_kernel("invalid");
        let (ok, good) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": m3_def("ns", "Good")}),
        );
        assert_eq!(ok, "200 OK", "{good}");
        let v = good["data"]["version"].as_u64().expect("version");
        let bad = serde_json::json!({
            "namespace": "ns", "version": "1.0",
            "classes": [{"name": "Orphan", "parent": "NoSuchParent"}],
        });
        let (status, out) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/ontology",
            serde_json::json!({"definition": bad, "expected_version": v}),
        );
        assert_eq!(status, "400 Bad Request", "unknown parent: {out}");
        let reg = crate::http::load_ontology_registry(&k);
        assert!(reg.resolve_class("Good").is_some() && reg.resolve_class("Orphan").is_none());
        assert_eq!(m3_ontology_kos(&k), 1);
        m3_cleanup(k, db);
    }

    #[test]
    fn s04_get_prove_reads_koid_from_query_string() {
        // POC-4 S-4: the studio calls GET /api/v1/prove?koid=…; the REST
        // layer must fold query args into tool args (GET carries no body) or
        // the call dies with "missing argument: koid".
        let db = std::env::temp_dir().join(format!("mnemo-s04-prove-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db);
        let k = crate::Kernel::open(
            std::sync::Arc::new(
                aikoql_storage_v2::AikoqlStorageEngineV2::open(std::path::Path::new(&db))
                    .expect("open store"),
            ),
            std::sync::Arc::new(crate::SystemClock),
            0,
        )
        .expect("open kernel");
        let r = k
            .remember(crate::RememberRequest::create(
                crate::Subject::with_roles("admin", &["admin"]),
                crate::Metadata {
                    type_name: "Fact".into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec![],
                },
            ))
            .expect("remember");
        let koid = r.koid.to_hex();

        let sessions = Mutex::new(HashMap::new());
        sessions.lock().unwrap().insert(
            "tok".into(),
            crate::HttpSession {
                username: "admin".into(),
                roles: vec!["admin".into()],
                created: std::time::Instant::now(),
                ttl_secs: 86_400,
            },
        );
        let rate = Mutex::new(crate::rate_limiter::RateLimiter::new(false, 1));

        let (status, _ct, body) = route_v1(
            "GET",
            &format!("/api/v1/prove?koid={koid}"),
            "",
            &k,
            &db.to_string_lossy(),
            &sessions,
            Some("tok".into()),
            &rate,
            None,
        );
        drop(k);
        let _ = std::fs::remove_dir_all(&db);
        let _ = std::fs::remove_file(format!("{}.audit.log", db.to_string_lossy()));

        assert_eq!(
            status, "200 OK",
            "GET prove with ?koid= must verify the chain, got: {body}"
        );
        let j: serde_json::Value = serde_json::from_str(&body).expect("json body");
        assert_eq!(j["data"]["chain_valid"], true, "chain must verify: {body}");
    }

    #[test]
    fn s04_studio_prove_call_carries_the_koid() {
        // POC-4 S-4: the studio's Prove button must send the inspected KOID
        // and guard the empty-input case instead of a blind GET /api/v1/prove.
        let html = crate::studio::page_for_tests();
        assert!(
            html.contains("/api/v1/prove?koid=' + encodeURIComponent"),
            "studio prove must carry the koid in the query string"
        );
        assert!(
            html.contains("Enter a KOID"),
            "studio prove must guard the empty-input case"
        );
    }

    #[test]
    fn s03_studio_panels_render_events_with_kind_actor_note_and_formatted_times() {
        // POC-4 S-3/S-6: provenance + timeline must render events[] with
        // kind/actor/note/audit_hash and human-readable times (ISO + relative),
        // plus the event-time column when the version carries valid_from.
        let html = crate::studio::page_for_tests();
        assert!(
            html.contains("function fmtTime("),
            "studio needs a time formatter"
        );
        assert!(
            html.contains("data.events || data.versions"),
            "panels must prefer events[] over versions[]"
        );
        assert!(
            html.contains("event time: '"),
            "timeline must label the event-time column"
        );
        assert!(
            html.contains(";color:var(--muted);\">Actor: '"),
            "provenance must show the actor"
        );
        assert!(
            html.contains(";color:var(--muted);\">Note: '"),
            "provenance must show the note"
        );
        assert!(
            html.contains("e.audit_hash"),
            "provenance must show the audit hash"
        );
        assert!(
            html.contains("'s ago'"),
            "formatter must render relative time"
        );
    }

    #[test]
    fn s04_studio_prove_renders_the_response_fields() {
        // POC-4 S-4 follow-through: the prove panel must render the
        // response's actual fields — the chain_valid verdict and the
        // hex-joined head hash — not fields the response never carries.
        let html = crate::studio::page_for_tests();
        assert!(
            html.contains("chain_valid"),
            "prove panel must show the chain_valid verdict"
        );
        assert!(
            html.contains("padStart(2,'0')"),
            "prove panel must hex-join the head-hash array"
        );
        assert!(
            html.contains("(data.events||0)"),
            "prove panel must render the events count (events is a number, not an array)"
        );
    }

    #[test]
    fn s01_graph_nodes_style_from_epistemic_status_not_lifecycle() {
        // POC-4 S-1: retracted rows keep lifecycle.state "draft" — the graph
        // must style nodes from extensions.epistemic_status (superseded →
        // dashed border + muted palette) and surface the epistemic_history
        // transition in the tooltip.
        let html = crate::studio::page_for_tests();
        assert!(
            html.contains("n.extensions&&n.extensions.epistemic_status"),
            "node styling must read extensions.epistemic_status"
        );
        assert!(
            html.contains("borderDashes:[4,3]"),
            "superseded nodes must get a dashed border"
        );
        assert!(
            html.contains("epistemic_history"),
            "the tooltip must surface the epistemic transition"
        );
    }

    #[test]
    fn s02_graph_derives_virtual_retraction_edges() {
        // POC-4 S-2: retraction creates no SUPERSEDES edge (B3-3) — the
        // studio derives virtual "retracts" edges: same tenant + case_id +
        // kind, with the successor's valid_from equal to the predecessor's
        // valid_to_asserted.
        let html = crate::studio::page_for_tests();
        assert!(
            html.contains("valid_to_asserted"),
            "the virtual-edge heuristic must key on valid_to_asserted"
        );
        assert!(
            html.contains("label:'retracts'"),
            "virtual edges must be labeled retracts"
        );
        assert!(
            html.contains("params.push('detail=1')"),
            "the graph load must request detail payloads (extensions)"
        );
    }

    #[test]
    fn s08_editor_1030_error_surface_points_at_auto_discover() {
        // POC-4 S-8: when the query editor surfaces an AIKOQL1030, it must
        // point at the discovery flow instead of leaving a dead end.
        let html = crate::studio::page_for_tests();
        assert!(
            html.contains("includes('AIKOQL1030')"),
            "the editor must detect the unknown-type error"
        );
        assert!(
            html.contains("run Ontology → Auto-Discover"),
            "the editor must point at the discovery flow"
        );
    }

    #[test]
    fn s05_editor_labels_the_timebases() {
        // POC-4 S-5: AS_OF (wall-clock MVCC over commit_ts) and BETWEEN
        // (asserted event-time over valid_from/valid_to_asserted) are
        // different timebases that the editor presented as one "time travel"
        // — against 2023-event/2026-ingest corpora, event-anchored AS_OF
        // always looked broken. The editor label must name each timebase.
        let html = crate::studio::page_for_tests();
        assert!(
            html.contains("AS_OF = wall-clock"),
            "the editor must label AS_OF's timebase"
        );
        assert!(
            html.contains("BETWEEN = event-time"),
            "the editor must label BETWEEN's timebase"
        );
    }

    #[test]
    fn s10_api_helper_401_shows_login_overlay() {
        // POC-4 S-10: after a server restart invalidates the session, the
        // studio kept the stale "admin (admin)" badge and printed the raw
        // "login required" body into the results panel — a manual reload was
        // the only way back. A 401 from the api helper must drop the stale
        // session and return the user to the login overlay with a message.
        let html = crate::studio::page_for_tests();
        assert!(
            html.contains("res.status === 401"),
            "the api helper must detect a 401"
        );
        assert!(
            html.contains("Session expired"),
            "a 401 must explain the session expiry"
        );
        assert!(
            html.contains("showLogin()"),
            "a 401 must return the user to the login overlay"
        );
    }

    #[test]
    fn s13_sidebar_does_not_animate_its_width() {
        // POC-4 S-13: the sidebar's hover expansion animated its width, so
        // the nav buttons' hit area moved under a probing mouse — Playwright
        // reported "element not stable / intercepts pointer events" with the
        // sidebar div itself as the interceptor, and a slow-machine user
        // sees the same flakiness. The audit found no overlay: the moving
        // hit area is the width transition, so the rule must not carry one.
        let html = crate::studio::page_for_tests();
        assert!(
            !html.contains("transition: width"),
            "the sidebar must not animate its width under the cursor"
        );
        assert!(
            html.contains("#sidebar:hover, #sidebar:has(:focus-visible) { width: 200px; }"),
            "the expansion itself stays (icons → labels), on hover and on keyboard focus"
        );
    }

    #[test]
    fn with_principal_token_overrides_body() {
        let sessions = Mutex::new(HashMap::new());
        sessions.lock().unwrap().insert(
            "tok".into(),
            crate::HttpSession {
                username: "admin".into(),
                roles: vec!["admin".into()],
                created: std::time::Instant::now(),
                ttl_secs: 86_400,
            },
        );
        // Valid token → body-declared subject/roles are overwritten.
        let a = with_principal(
            json!({"koid": "x", "subject": "hacker", "roles": ["hacker"]}),
            Some("tok"),
            &sessions,
            None,
        );
        assert_eq!(a["subject"], "admin");
        assert_eq!(a["roles"], json!(["admin"]));
        // No session (no token, an unknown one, an expired one) → the body names no one either.
        sessions.lock().unwrap().insert(
            "old".into(),
            crate::HttpSession {
                username: "admin".into(),
                roles: vec!["admin".into()],
                created: std::time::Instant::now(),
                ttl_secs: 0,
            },
        );
        for tok in [None, Some("bogus"), Some("old")] {
            let a = with_principal(
                json!({"subject": "admin", "roles": ["admin"]}),
                tok,
                &sessions,
                None,
            );
            assert!(
                a.get("subject").is_none() && a.get("roles").is_none(),
                "{tok:?}: {a}"
            );
        }
    }

    #[test]
    fn every_rest_call_is_a_network_call_and_confines_server_paths() {
        let sessions = Mutex::new(HashMap::new());
        for body in [
            json!({}),
            json!({"confine_paths": false}),
            json!({"memory_dir": "/etc"}),
        ] {
            // with no token, an unknown token: the flag is set by the server regardless
            let a = with_principal(body.clone(), None, &sessions, None);
            assert_eq!(a["confine_paths"], json!(true), "{body}");
            let a = with_principal(body, Some("bogus"), &sessions, None);
            assert_eq!(a["confine_paths"], json!(true));
        }
    }

    // ---- Over-limit documents are processed batch by batch ----------------

    fn b_office(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/../../../ingestion/tests/fixtures/office/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("fixture")
    }

    fn b_open(db: &std::path::Path) -> crate::Kernel {
        crate::Kernel::open(
            std::sync::Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(db).expect("open")),
            std::sync::Arc::new(crate::SystemClock),
            0,
        )
        .expect("open kernel")
    }

    const B_PPTX: &str =
        "application/vnd.openxmlformats-officedocument.presentationml.presentation";

    fn b_ingest(
        k: &crate::Kernel,
        db: &std::path::Path,
        policy: &aikoql_ingestion::ProcessingPolicy,
    ) -> serde_json::Value {
        use base64::Engine;
        crate::tools::ingestion::document_ingest_with(
            k,
            &serde_json::json!({
                "filename": "deck.pptx", "mime_type": B_PPTX,
                "content_base64": base64::engine::general_purpose::STANDARD.encode(b_office("deck.pptx")),
                "subject": "admin", "roles": ["admin"],
            }),
            &db.to_string_lossy(),
            policy,
        )
        .expect("ingest")
    }

    /// Polls REST status to a terminal state (bounded; the worker is fast).
    fn b_wait(k: &crate::Kernel, db: &std::path::Path, koid: &str) -> serde_json::Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let path = format!("/api/v1/documents/{koid}/status");
            let (status, body) = m3_call(k, db, "GET", &path, serde_json::json!({}));
            assert_eq!(status, "200 OK", "{body}");
            if body["data"]["status"] != "processing" {
                return body["data"].clone();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "never finished: {body}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Every number under a "page"/"page_number" key in a JSON tree.
    fn b_pages(v: &serde_json::Value, out: &mut std::collections::BTreeSet<u64>) {
        match v {
            serde_json::Value::Object(m) => {
                for (key, val) in m {
                    if key == "page" || key == "page_number" {
                        if let Some(n) = val.as_u64() {
                            out.insert(n);
                        }
                    }
                    b_pages(val, out);
                }
            }
            serde_json::Value::Array(a) => a.iter().for_each(|x| b_pages(x, out)),
            _ => {}
        }
    }

    #[test]
    fn batch_an_over_limit_document_is_processed_in_batches_then_compiles_whole() {
        let (k, db) = m3_kernel("batch-ok");
        let policy = aikoql_ingestion::ProcessingPolicy {
            max_pages: 1,
            ..Default::default()
        };
        let resp = b_ingest(&k, &db, &policy);
        assert_eq!(resp["status"], "processing", "{resp}");
        assert_eq!(resp["page_count"], 4, "{resp}");
        assert_eq!(resp["batches_total"], 4, "{resp}");
        let msg = resp["message"].as_str().unwrap_or("");
        assert!(msg.contains("4 batches") && msg.contains("wait"), "{resp}");
        let koid = resp["koid"].as_str().unwrap().to_string();

        let done = b_wait(&k, &db, &koid);
        assert_eq!(done["status"], "extracted", "{done}");
        assert_eq!(done["batches_done"], 4, "{done}");
        assert_eq!(done["pages_done"], 4, "{done}");
        let batches = done["batches"].as_array().expect("batches").clone();
        assert_eq!(batches.len(), 4, "{done}");
        let mut chars = 0;
        for (i, b) in batches.iter().enumerate() {
            assert_eq!(b["first_page"], i as u64 + 1, "{b}");
            assert_eq!(b["last_page"], i as u64 + 1, "{b}");
            assert_eq!(b["status"], "extracted", "{b}");
            chars += b["char_count"].as_i64().unwrap_or(0);
        }
        assert!(chars > 0 && done["char_count"] == chars, "{done}");

        let (status, list) = m3_call(
            &k,
            &db,
            "GET",
            "/api/v1/list-documents",
            serde_json::json!({}),
        );
        assert_eq!(status, "200 OK");
        let row = &list["data"]["documents"][0];
        assert_eq!(
            (row["batches_total"].clone(), row["batches_done"].clone()),
            (4.into(), 4.into()),
            "{list}"
        );

        // compile reads the stored batch results (the global policy would
        // not matter): every slide, real page numbers
        let (status, compiled) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/documents/compile",
            serde_json::json!({ "koid": koid }),
        );
        assert_eq!(status, "200 OK", "{compiled}");
        let mut pages = std::collections::BTreeSet::new();
        b_pages(&compiled["data"], &mut pages);
        assert!(
            pages.contains(&4) && pages.iter().all(|p| (1..=4).contains(p)),
            "{pages:?}"
        );
        assert_eq!(
            compiled["data"]["batches"].as_array().map(|a| a.len()),
            Some(4)
        );
        m3_cleanup(k, db);
    }

    #[test]
    fn batch_a_failed_batch_is_recorded_and_the_others_are_kept() {
        let (k, db) = m3_kernel("batch-partial");
        // slides with an image fail their batch; the rest succeed
        let policy = aikoql_ingestion::ProcessingPolicy {
            max_pages: 1,
            max_image_count: 0,
            ..Default::default()
        };
        let resp = b_ingest(&k, &db, &policy);
        assert_eq!(resp["status"], "processing", "{resp}");
        let koid = resp["koid"].as_str().unwrap().to_string();
        let done = b_wait(&k, &db, &koid);
        assert_eq!(done["status"], "partial", "{done}");
        let batches = done["batches"].as_array().unwrap();
        let failed: Vec<_> = batches.iter().filter(|b| b["status"] == "failed").collect();
        assert!(!failed.is_empty() && failed.len() < 4, "{done}");
        assert!(
            failed.iter().all(|b| b["error"]
                .as_str()
                .unwrap_or("")
                .contains("max_image_count")),
            "{done}"
        );
        assert!(
            done["message"].as_str().unwrap_or("").contains("failed"),
            "{done}"
        );
        let (status, compiled) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/documents/compile",
            serde_json::json!({ "koid": koid }),
        );
        assert_eq!(
            status, "200 OK",
            "a partial document compiles what was read: {compiled}"
        );
        assert_eq!(
            compiled["data"]["failed_batches"]
                .as_array()
                .map(|a| a.len()),
            Some(failed.len()),
            "{compiled}"
        );
        m3_cleanup(k, db);
    }

    #[test]
    fn batch_a_document_within_max_pages_over_the_image_limit_is_split_until_it_fits() {
        let (k, db) = m3_kernel("batch-split");
        // 4 slides fit max_pages; only slide 4 has an image, so the deck is
        // over max_image_count = 0 and is split until just slide 4 fails
        let policy = aikoql_ingestion::ProcessingPolicy {
            max_pages: 4,
            max_image_count: 0,
            ..Default::default()
        };
        let resp = b_ingest(&k, &db, &policy);
        assert_eq!(resp["status"], "processing", "{resp}");
        let koid = resp["koid"].as_str().unwrap().to_string();
        let done = b_wait(&k, &db, &koid);
        assert_eq!(done["status"], "partial", "{done}");
        assert_eq!(done["batches_done"], done["batches_total"], "{done}");
        let batches = done["batches"].as_array().unwrap();
        let mut next = 1;
        for b in batches {
            assert_eq!(b["first_page"], next, "contiguous, in page order: {done}");
            next = b["last_page"].as_u64().unwrap() + 1;
            let failed = b["status"] == "failed";
            assert_eq!(failed, b["first_page"] == 4, "only slide 4 fails: {done}");
        }
        assert_eq!(next, 5, "{done}");
        m3_cleanup(k, db);
    }

    #[test]
    fn batch_compile_while_processing_is_a_409_not_a_500() {
        let (k, db) = m3_kernel("batch-409");
        let admin = crate::Subject::with_roles("admin", &["admin"]);
        let r = k
            .deploy_document(
                "big.pdf",
                "application/pdf",
                "abc",
                10,
                50,
                0,
                "processing",
                &admin,
            )
            .unwrap();
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/documents/compile",
            serde_json::json!({ "koid": r.koid.to_hex() }),
        );
        assert_eq!(status, "409 Conflict", "{body}");
        let msg = body["error"].as_str().unwrap_or("");
        assert!(
            msg.contains("still processing") && msg.contains("wait"),
            "{msg}"
        );
        m3_cleanup(k, db);
    }

    #[test]
    fn batch_a_restart_marks_unfinished_documents_interrupted() {
        let (k, db) = m3_kernel("batch-restart");
        let alice = crate::Subject::with_roles("alice", &[]).in_tenant("t1");
        let r = k
            .deploy_document(
                "big.pdf",
                "application/pdf",
                "abc",
                10,
                50,
                0,
                "processing",
                &alice,
            )
            .unwrap();
        drop(k);
        let k = b_open(&db); // the restart
        assert_eq!(
            crate::tools::ingestion::interrupt_unfinished_documents(&k),
            1
        );
        let path = format!("/api/v1/documents/{}/status", r.koid.to_hex());
        let (_, body) = m3_call(&k, &db, "GET", &path, serde_json::json!({}));
        assert_eq!(body["data"]["status"], "interrupted", "{body}");
        assert!(
            body["data"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("Upload the file again"),
            "{body}"
        );
        let (status, body) = m3_call(
            &k,
            &db,
            "POST",
            "/api/v1/documents/compile",
            serde_json::json!({ "koid": r.koid.to_hex() }),
        );
        assert_eq!(status, "409 Conflict", "{body}");
        assert_eq!(
            crate::tools::ingestion::interrupt_unfinished_documents(&k),
            0,
            "idempotent"
        );

        // re-uploading an interrupted document processes it again
        let policy = aikoql_ingestion::ProcessingPolicy {
            max_pages: 2,
            ..Default::default()
        };
        let first = b_ingest(&k, &db, &policy);
        let koid = first["koid"].as_str().unwrap().to_string();
        b_wait(&k, &db, &koid);
        let admin = crate::Subject::with_roles("admin", &["admin"]);
        let deck = k
            .list_documents(&admin)
            .unwrap()
            .into_iter()
            .find(|d| d.koid.to_hex() == koid)
            .unwrap();
        k.set_document_properties(
            &deck.koid,
            [(
                "status".to_string(),
                crate::Value::Text("interrupted".into()),
            )]
            .into(),
            &admin,
        )
        .unwrap();
        let again = b_ingest(&k, &db, &policy);
        assert_eq!(again["status"], "processing", "{again}");
        assert_eq!(b_wait(&k, &db, &koid)["status"], "extracted");
        m3_cleanup(k, db);
    }

    // every `(method, path)` the router matches, read from this file: a new route is covered
    // without editing the test
    include!("../tests/common/routes.rs");

    /// A router in the shape rustfmt gives the real one.
    fn router(arms: &str) -> String {
        format!(
            "fn route_inner() {{\n    match (method, path) {{\n{arms}        _ => Err(\"Not Found\".into()),\n    }}\n}}\nfn check_auth() {{}}\n"
        )
    }

    #[test]
    fn the_route_reader_reads_an_arm_rustfmt_wraps() {
        // a guard wrapped onto its own line, and a pattern split across lines
        let src = router(
            "        (\"GET\", p)\n            if p.starts_with(\"/api/v1/wrapped/\") =>\n        {\n            x()\n        }\n        (\n            \"POST\",\n            \"/api/v1/split\",\n        ) => y(),\n",
        );
        assert_eq!(
            every_route(&src),
            vec![
                ("GET".to_string(), "/api/v1/wrapped/x".to_string()),
                ("POST".to_string(), "/api/v1/split".to_string()),
            ]
        );
    }

    #[test]
    fn the_route_reader_refuses_an_arm_of_alternatives() {
        // read as its first route only, the others would go unchecked: refused on one line or wrapped
        for arm in [
            "        (\"GET\", \"/api/v1/a\") | (\"POST\", \"/api/v1/b\") => z(),\n",
            "        (\"GET\", \"/api/v1/a\")\n        | (\"POST\", \"/api/v1/b\") => z(),\n",
        ] {
            let src = router(arm);
            let read = std::panic::catch_unwind(|| every_route(&src));
            assert!(read.is_err(), "{arm:?} was read as {read:?}");
        }
    }

    #[test]
    #[should_panic(expected = "cannot read the route")]
    fn the_route_reader_refuses_an_arm_it_cannot_read() {
        // a path built at run time: the reader cannot know it, so it must not skip it
        every_route(&router(
            "        (\"GET\", p) if p == dynamic_path() => z(),\n",
        ));
    }

    /// AIKOQL-003: a REST body that is a tool's arguments is checked as them — after the session
    /// check, so a caller with no session still gets 401 and never sees the tool's schema.
    #[test]
    fn aikoql003_a_rest_body_is_checked_as_the_tools_arguments_after_auth() {
        let (k, db) = m3_kernel("rest-strict");
        let body = serde_json::json!({"zz_not_an_argument": "SECRET-VALUE-77"});
        let rate = Mutex::new(crate::rate_limiter::RateLimiter::new(false, 1));
        let mut wrong = Vec::new();
        for (method, path, tool) in REST_TOOLS {
            let (status, out) = m3_call(&k, &db, method, path, body.clone());
            let msg = out["error"].as_str().unwrap_or("");
            if !(status.starts_with("400")
                && msg.contains("does not declare")
                && !out.to_string().contains("zz_not_an_argument")
                && !out.to_string().contains("SECRET-VALUE-77"))
            {
                wrong.push(format!("{method} {path} ({tool}) -> {status} {out}"));
            }
            let (status, _, out) = route_v1(
                method,
                path,
                &body.to_string(),
                &k,
                &db.to_string_lossy(),
                &Mutex::new(HashMap::new()),
                None,
                &rate,
                None,
            );
            if !status.starts_with("401") {
                wrong.push(format!("no session: {method} {path} -> {status} {out}"));
            }
        }
        m3_cleanup(k, db);
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// AIKOQL-003: the checked table is the router — each row is a route and a tool, and a POST
    /// arm that hands its body to a tool's function is in the table.
    #[test]
    fn every_post_route_that_hands_its_body_to_a_tool_is_checked() {
        let src = include_str!("api_rest.rs");
        let routes = every_route(src);
        for (m, p, t) in REST_TOOLS {
            assert!(
                routes.contains(&(m.to_string(), p.to_string())),
                "{m} {p} is not a route"
            );
            assert!(crate::tool_registry::is_known_tool(t), "{t} is not a tool");
        }
        let body = &src[src.find("fn route_inner(").unwrap()..src.find("fn check_auth(").unwrap()];
        let mut missing = Vec::new();
        for (m, p) in routes.iter().filter(|(m, _)| m == "POST") {
            let pat = format!("(\"{m}\", \"{p}\") =>");
            let Some(i) = body.find(&pat) else { continue };
            let arm = &body[i + pat.len()..];
            let arm = &arm[..arm.find("\n        (").unwrap_or(arm.len())];
            if !arm.contains("&args()") {
                continue;
            }
            for (j, _) in arm.match_indices("tool_") {
                let name: String = arm[j + 5..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if crate::tool_registry::is_known_tool(&name)
                    && rest_tool(m, p) != Some(name.as_str())
                {
                    missing.push(format!("{m} {p} -> {name}"));
                }
            }
        }
        assert!(missing.is_empty(), "not in REST_TOOLS: {missing:?}");
    }

    #[test]
    fn every_route_but_the_public_ones_needs_a_session() {
        let public = [
            "/api/v1/openapi.json",
            "/api/v1/abi-version",
            "/api/v1/metrics-info",
        ];
        let routes = every_route(include_str!("api_rest.rs"));
        assert!(
            routes.len() > 90,
            "the route table was not read: {routes:?}"
        );
        let (k, db) = m3_kernel("every-route-auth");
        let sessions = Mutex::new(HashMap::new());
        let rate = Mutex::new(crate::rate_limiter::RateLimiter::new(false, 1));
        let mut open = Vec::new();
        for (method, path) in routes {
            if public.contains(&path.as_str()) {
                continue;
            }
            let (status, _, out) = route_v1(
                &method,
                &path,
                "{}",
                &k,
                &db.to_string_lossy(),
                &sessions,
                None,
                &rate,
                None,
            );
            if !status.starts_with("401") {
                open.push(format!("{method} {path} -> {status} {out}"));
            }
        }
        m3_cleanup(k, db);
        assert!(
            open.is_empty(),
            "served without a session:\n{}",
            open.join("\n")
        );
    }

    // ---- the tenant gate under fuzzed requests ----

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    const NAMES: &[&str] = &[
        "acme",
        "ACME",
        " acme",
        "acme ",
        "zq-hidden",
        "a b",
        "a+b",
        "é",
        "\u{0}",
        "",
        "aikoql:catalog",
        "%",
        "%zz",
        "%e9",
        "%FF",
        "&",
        "=",
        "tenant",
        "\u{202e}acme",
    ];

    fn encode(r: &mut Rng, v: &str) -> String {
        match r.below(3) {
            0 => v.to_string(),
            1 => v.bytes().map(|b| format!("%{b:02X}")).collect(),
            _ => v.replace(' ', "+"),
        }
    }

    /// The reference reading of a GET's tenant: the values of the pairs whose key is exactly
    /// `tenant`; two or more is a refusal, an empty one is none.
    fn oracle_get(path: &str) -> Result<Option<String>, u16> {
        let vals: Vec<String> = path
            .split_once('?')
            .map_or("", |(_, q)| q)
            .split('&')
            .filter_map(|p| p.split_once('='))
            .filter(|(k, _)| *k == "tenant")
            .map(|(_, v)| crate::http::url_decode(v))
            .collect();
        match vals.as_slice() {
            [] => Ok(None),
            [v] if v.is_empty() => Ok(None),
            [v] => Ok(Some(v.clone())),
            _ => Err(400),
        }
    }

    #[test]
    fn the_tenant_gate_reads_every_request_one_way_and_tools_get_what_it_checked() {
        // the refusals are audited: into a scratch log, removed at the end
        let audit_db = std::env::temp_dir()
            .join(format!("tenant-gate-fuzz-{}", std::process::id()))
            .to_string_lossy()
            .to_string();
        let sessions = Mutex::new(HashMap::new());
        for (tok, role) in [("adm", "admin"), ("vw", "viewer")] {
            sessions.lock().unwrap().insert(
                tok.into(),
                crate::HttpSession {
                    username: tok.into(),
                    roles: vec![role.into()],
                    created: std::time::Instant::now(),
                    ttl_secs: 86_400,
                },
            );
        }
        for seed in 0..2000u64 {
            let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let name = |r: &mut Rng| NAMES[r.below(NAMES.len())].to_string();
            // a query string of tenant pairs, look-alike keys and noise, in any order
            let mut pairs = Vec::new();
            for _ in 0..r.below(5) {
                let v = name(&mut r);
                pairs.push(match r.below(7) {
                    0..=2 => format!("tenant={}", encode(&mut r, &v)),
                    3 => format!("Tenant={}", encode(&mut r, &v)),
                    4 => "tenant".to_string(),
                    5 => format!("token=x&query={}", encode(&mut r, &v)),
                    _ => format!("tenant%3D{v}"),
                });
            }
            let path = format!("/api/v1/ontology?{}", pairs.join("&"));
            // a body whose tenant is any JSON value, sometimes named twice
            let value = match r.below(6) {
                0 => json!(name(&mut r)),
                1 => J::Null,
                2 => json!(r.below(10)),
                3 => json!([name(&mut r)]),
                4 => json!({"t": name(&mut r)}),
                _ => json!(true),
            };
            let body = if r.below(4) == 0 {
                format!(r#"{{"tenant":"acme","tenant":{value}}}"#)
            } else {
                json!({ "tenant": value, "koid": "x" }).to_string()
            };
            for (tok, admin) in [("adm", true), ("vw", false)] {
                let decide = |want: Result<Option<String>, u16>| match want {
                    Ok(Some(_)) if !admin => Err(403),
                    w => w,
                };
                // GET: the query string, read exactly as the reference reads it
                let got =
                    tenant_gate("GET", &path, "", Some(tok), &sessions, &audit_db).map_err(|e| e.0);
                assert_eq!(
                    got,
                    decide(oracle_get(&path)),
                    "seed {seed} {tok} GET {path:?}"
                );
                // POST: the body's last `tenant`; one in the query string is refused
                let parsed: J = serde_json::from_str(&body).unwrap();
                let want = match parsed.get("tenant") {
                    None | Some(J::Null) => Ok(None),
                    Some(J::String(t)) if !t.is_empty() => Ok(Some(t.clone())),
                    Some(_) => Err(400),
                };
                let got = tenant_gate(
                    "POST",
                    "/api/v1/ontology/validate",
                    &body,
                    Some(tok),
                    &sessions,
                    &audit_db,
                )
                .map_err(|e| e.0);
                assert_eq!(got, decide(want), "seed {seed} {tok} POST {body}");
                if oracle_get(&path) != Ok(None) {
                    let got = tenant_gate("POST", &path, &body, Some(tok), &sessions, &audit_db)
                        .map_err(|e| e.0);
                    assert_eq!(got, Err(400), "seed {seed} {tok} POST with a query tenant");
                }
                // whatever passed is exactly what the tool reads
                if let Ok(checked) = got {
                    let args =
                        with_principal(parsed.clone(), Some(tok), &sessions, checked.as_deref());
                    assert_eq!(
                        args.get("tenant").and_then(|t| t.as_str()),
                        checked.as_deref(),
                        "seed {seed} {tok}: {body}"
                    );
                }
            }
        }
        let _ = std::fs::remove_file(crate::audit::audit_log_path(&audit_db));
    }

    // ---- source schema discovery routes ----

    #[test]
    fn every_sources_route_is_an_admin_route() {
        // REST sessions carry no tenant and `tenant` is a request parameter, so a
        // non-admin could otherwise list any tenant's configured sources
        for p in [
            "/api/v1/sources",
            "/api/v1/sources/discover",
            "/api/v1/sources/schema-history",
            "/api/v1/sources/schema-tables",
            "/api/v1/sources/profiles",
            "/api/v1/sources/ontology",
            "/api/v1/sources/resolve",
            "/api/v1/sources/import",
            "/api/v1/sources/proposals",
            "/api/v1/sources/register",
            "/api/v1/sources/update",
            "/api/v1/sources/remove",
        ] {
            assert!(is_admin_route(p), "{p}");
        }
    }

    #[test]
    fn every_chat_connectivity_route_is_an_admin_route() {
        for path in [
            "/api/v1/chat/config",
            "/api/v1/chat/key-envelope",
            "/api/v1/chat/connect",
            "/api/v1/chat/disconnect",
        ] {
            assert!(is_admin_route(path), "{path}");
        }
    }

    #[test]
    fn legacy_schema_history_is_read_only_through_rest_after_restart() {
        use crate::sources::testkit::sqlite_source;
        use aikoql_ingestion::{ConnectorMetadata, ContainerInfo};
        use aikoql_kernel::storage::store::{StorageEngine, WriteBatch};

        let _serial = crate::http::ontology_serial();
        let db = std::env::temp_dir().join(format!("pr16-legacy-rest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db);
        let source = sqlite_source("crm", Some("t1"));
        let trusted_source = sqlite_source("trusted", Some("t1"));
        crate::sources::with_test_sources(
            vec![
                source.clone(),
                trusted_source.clone(),
                sqlite_source("empty", Some("t1")),
            ],
            vec![],
            || {
                let engine = std::sync::Arc::new(
                    aikoql_storage_v2::AikoqlStorageEngineV2::open(&db).unwrap(),
                );
                let k = crate::Kernel::open(
                    engine.clone(),
                    std::sync::Arc::new(crate::SystemClock),
                    42,
                )
                .unwrap();
                let metadata = ConnectorMetadata {
                    connector_type: "sqlite".into(),
                    label: "crm".into(),
                    containers: vec![
                        ContainerInfo {
                            name: "customers".into(),
                            ..Default::default()
                        },
                        ContainerInfo {
                            name: "orders".into(),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                };
                crate::sources::store::record_snapshot(&k, &source, &metadata).unwrap();
                let admin = crate::Subject::with_roles("admin", &["admin"]).in_tenant("t1");
                let mut strip = WriteBatch::new();
                let mut table_id = None;
                for ty in [
                    crate::sources::store::T_SOURCE,
                    crate::sources::store::T_TABLE,
                    crate::sources::store::T_RUN,
                ] {
                    for ko in k.scan_by_type(&admin, ty).unwrap() {
                        if ty == crate::sources::store::T_TABLE && table_id.is_none() {
                            table_id = Some(ko.koid);
                        }
                        strip.del([b"ssauth/".as_slice(), ko.koid.as_bytes()].concat());
                    }
                }
                strip.del(b"meta/source_table_trusted_index".to_vec());
                engine.write_batch(&strip).unwrap();
                drop(k);
                drop(engine);

                let reopened = std::sync::Arc::new(
                    aikoql_storage_v2::AikoqlStorageEngineV2::open(&db).unwrap(),
                );
                let k = crate::Kernel::open(reopened, std::sync::Arc::new(crate::SystemClock), 43)
                    .unwrap();
                crate::sources::store::record_snapshot(&k, &trusted_source, &metadata).unwrap();
                let head = k.journal_head().unwrap().0;
                let id = table_id.unwrap().to_hex();
                let (status, list) = m3_call(
                    &k,
                    &db,
                    "POST",
                    "/api/v1/sources/schema-tables",
                    serde_json::json!({"source":"crm", "tenant":"t1", "legacy":true}),
                );
                assert_eq!(status, "200 OK", "{list}");
                assert_eq!(list["data"]["tables"][0]["koid"], id);
                assert_eq!(list["data"]["tables"][0]["provenance"], "legacy_unverified");
                let (status, trusted) = m3_call(
                    &k,
                    &db,
                    "POST",
                    "/api/v1/sources/schema-tables",
                    serde_json::json!({"source":"crm", "tenant":"t1"}),
                );
                assert_eq!(status, "200 OK", "{trusted}");
                assert!(trusted["data"]["tables"].as_array().unwrap().is_empty());
                let (status, history) = m3_call(
                    &k,
                    &db,
                    "POST",
                    "/api/v1/sources/schema-history",
                    serde_json::json!({"koid":id, "tenant":"t1", "legacy":true}),
                );
                assert_eq!(status, "200 OK", "{history}");
                assert_eq!(history["data"]["versions"][0]["version"], 1);
                assert_eq!(history["data"]["provenance"], "legacy_unverified");
                assert_eq!(
                    k.journal_head().unwrap().0,
                    head,
                    "legacy reads must not write"
                );
                let (status, _) = m3_call(
                    &k,
                    &db,
                    "POST",
                    "/api/v1/sources/schema-history",
                    serde_json::json!({"koid":id, "tenant":"t2", "legacy":true}),
                );
                assert!(
                    !status.starts_with("200"),
                    "another tenant read old history"
                );
                k.deploy_policy(
                    "HideSourceTables",
                    "deny",
                    "admin",
                    "read",
                    crate::sources::store::T_TABLE,
                    None,
                    &crate::Subject::with_roles("operator", &["admin"]),
                )
                .unwrap();
                let (status, denied) = m3_call(
                    &k,
                    &db,
                    "POST",
                    "/api/v1/sources/schema-tables",
                    serde_json::json!({"source":"crm", "tenant":"t1", "legacy":true, "limit":1}),
                );
                assert!(
                    !status.starts_with("200"),
                    "a denied table leaked a page: {denied}"
                );
                assert!(
                    !denied.to_string().contains(&id),
                    "a denied ID leaked: {denied}"
                );
                let (empty_status, empty_denied) = m3_call(
                    &k,
                    &db,
                    "POST",
                    "/api/v1/sources/schema-tables",
                    serde_json::json!({"source":"empty", "tenant":"t1", "legacy":true, "limit":1}),
                );
                assert_eq!(empty_status, status, "a Deny revealed whether tables exist");
                assert_eq!(empty_denied["error"], denied["error"]);
                let (trusted_status, trusted_denied) = m3_call(
                    &k,
                    &db,
                    "POST",
                    "/api/v1/sources/schema-tables",
                    serde_json::json!({"source":"trusted", "tenant":"t1", "limit":1}),
                );
                let (empty_trusted_status, empty_trusted_denied) = m3_call(
                    &k,
                    &db,
                    "POST",
                    "/api/v1/sources/schema-tables",
                    serde_json::json!({"source":"empty", "tenant":"t1", "limit":1}),
                );
                assert!(
                    !trusted_status.starts_with("200"),
                    "a trusted table leaked under Deny: {trusted_denied}"
                );
                assert_eq!(
                    empty_trusted_status, trusted_status,
                    "a trusted empty source revealed existence"
                );
                assert_eq!(empty_trusted_denied["error"], trusted_denied["error"]);
            },
        );
        let _ = std::fs::remove_dir_all(&db);
    }

    /// Through the router, not only the route list: a viewer is refused every sources route,
    /// the GET listing included, before the route reads anything.
    #[test]
    fn a_viewer_is_refused_every_sources_route() {
        use crate::sources::testkit::*;
        let (k, db) = m3_kernel("sources-viewer");
        let crm = crm_db("viewer");
        crate::sources::with_test_sources(
            vec![sqlite_source("crm", None)],
            vec![("crm".into(), conn(&crm))],
            || {
                for (m, p, body) in [
                    ("GET", "/api/v1/sources", serde_json::json!({})),
                    (
                        "POST",
                        "/api/v1/sources/discover",
                        serde_json::json!({"source": "crm"}),
                    ),
                    (
                        "POST",
                        "/api/v1/sources/schema-history",
                        serde_json::json!({"koid": "00000000000000000000000000000000", "legacy": true}),
                    ),
                    (
                        "POST",
                        "/api/v1/sources/schema-tables",
                        serde_json::json!({"source": "crm", "legacy": true}),
                    ),
                    (
                        "POST",
                        "/api/v1/sources/profiles",
                        serde_json::json!({"source": "crm"}),
                    ),
                    (
                        "POST",
                        "/api/v1/sources/ontology",
                        serde_json::json!({"sources": ["crm"], "preview": true}),
                    ),
                    (
                        "POST",
                        "/api/v1/sources/resolve",
                        serde_json::json!({"class": "Customer"}),
                    ),
                    (
                        "POST",
                        "/api/v1/sources/import",
                        serde_json::json!({"source": "crm", "containers": ["customers"]}),
                    ),
                    (
                        "POST",
                        "/api/v1/sources/proposals",
                        serde_json::json!({"sources": ["crm"]}),
                    ),
                    (
                        "POST",
                        "/api/v1/sources/register",
                        serde_json::json!({"name": "crm2", "kind": "sqlite", "connection": "env:X"}),
                    ),
                    (
                        "POST",
                        "/api/v1/sources/update",
                        serde_json::json!({"name": "crm", "sample_limit": 3}),
                    ),
                    (
                        "POST",
                        "/api/v1/sources/remove",
                        serde_json::json!({"name": "crm"}),
                    ),
                ] {
                    let (st, out) = m3_call_as(&k, &db, &["viewer"], m, p, body);
                    assert!(st.starts_with("403"), "{m} {p}: {st} {out}");
                    assert!(!out.to_string().contains("crm"), "{m} {p} leaks: {out}");
                }
                assert!(
                    crate::sources::store::latest_snapshot(&k, &sqlite_source("crm", None))
                        .unwrap()
                        .is_none(),
                    "a refused discover wrote nothing"
                );
            },
        );
    }

    /// A source is named, never addressed: a host, URL, DSN or path in the name is a name no
    /// source has, and a source of one tenant is not found under another.
    #[test]
    fn a_host_url_or_path_as_the_source_name_is_never_dialed() {
        use crate::sources::testkit::*;
        let (k, db) = m3_kernel("sources-ssrf");
        let crm = crm_db("ssrf");
        crate::sources::with_test_sources(
            vec![sqlite_source("crm", Some("acme"))],
            vec![("crm".into(), conn(&crm))],
            || {
                let path = crm.to_string_lossy().to_string();
                for name in [
                    "127.0.0.1:5432",
                    "http://169.254.169.254/latest/meta-data",
                    "postgres://aikoql@10.0.0.1/knowledge",
                    "host=127.0.0.1 port=5433",
                    "../../etc/passwd",
                    path.as_str(),
                    "crm/../crm",
                ] {
                    for route in ["/api/v1/sources/discover", "/api/v1/sources/import"] {
                        let body = serde_json::json!({"source": name, "tenant": "acme", "containers": ["customers"]});
                        let (st, out) = m3_call(&k, &db, "POST", route, body);
                        assert!(
                            st.starts_with("404") || st.starts_with("400"),
                            "{route} {name}: {st} {out}"
                        );
                    }
                }
                // the configured source, under another tenant, does not exist
                let (st, out) = m3_call(
                    &k,
                    &db,
                    "POST",
                    "/api/v1/sources/discover",
                    serde_json::json!({"source": "crm", "tenant": "globex"}),
                );
                assert!(st.starts_with("404"), "{st} {out}");
                assert!(
                    crate::sources::store::latest_snapshot(&k, &sqlite_source("crm", Some("acme")))
                        .unwrap()
                        .is_none(),
                    "nothing was read"
                );
            },
        );
    }

    #[test]
    fn sources_routes_map_errors_to_the_right_statuses() {
        use crate::sources::testkit::*;
        let (k, db) = m3_kernel("sources-routes");
        let crm = crm_db("routes");
        let missing = tmp_db("missing-routes")
            .parent()
            .unwrap()
            .join("gone.sqlite");
        crate::sources::with_test_sources(
            vec![sqlite_source("crm", None), sqlite_source("broken", None)],
            vec![
                ("crm".into(), conn(&crm)),
                ("broken".into(), conn(&missing)),
            ],
            || {
                let call =
                    |m: &str, path: &str, body: serde_json::Value| m3_call(&k, &db, m, path, body);
                let (st, out) = call("GET", "/api/v1/sources", serde_json::json!({}));
                assert!(st.starts_with("200"), "{st} {out}");
                assert_eq!(out["data"].as_array().unwrap().len(), 2);
                assert!(
                    call("POST", "/api/v1/sources/discover", serde_json::json!({}))
                        .0
                        .starts_with("400")
                );
                assert!(call(
                    "POST",
                    "/api/v1/sources/discover",
                    serde_json::json!({"source": "nope"})
                )
                .0
                .starts_with("404"));
                let (st, out) = call(
                    "POST",
                    "/api/v1/sources/discover",
                    serde_json::json!({"source": "broken"}),
                );
                assert!(st.starts_with("502"), "{st} {out}");
                assert!(!out["error"].as_str().unwrap().contains("gone.sqlite"));
                let (st, out) = call(
                    "POST",
                    "/api/v1/sources/discover",
                    serde_json::json!({"source": "crm"}),
                );
                assert!(
                    st.starts_with("200") && out["data"]["changed"] == true,
                    "{st} {out}"
                );
                let (st, pv) = call(
                    "POST",
                    "/api/v1/sources/ontology",
                    serde_json::json!({"sources": ["crm"], "preview": true}),
                );
                assert!(st.starts_with("200"), "{st} {pv}");
                let (st, _) = call(
                    "POST",
                    "/api/v1/sources/ontology",
                    serde_json::json!({"sources": ["crm"], "preview": false, "fingerprints": {"crm": "stale"}}),
                );
                assert!(st.starts_with("409"), "{st}");
                let (st, ok) = call(
                    "POST",
                    "/api/v1/sources/ontology",
                    serde_json::json!({"sources": ["crm"], "preview": false, "fingerprints": pv["data"]["fingerprints"]}),
                );
                assert!(
                    st.starts_with("200") && ok["data"]["saved"] == true,
                    "{st} {ok}"
                );
                assert!(call("POST", "/api/v1/sources/zzz", serde_json::json!({}))
                    .0
                    .starts_with("404"));
                assert!(call(
                    "POST",
                    "/api/v1/sources/ontology",
                    serde_json::json!({"sources": []})
                )
                .0
                .starts_with("400"));
            },
        );
        m3_cleanup(k, db);
    }
    // ---- tenant chat (M10): the REST surface; the model path is covered in chat/ ----

    fn m10_call(
        k: &crate::Kernel,
        db: &std::path::Path,
        method: &str,
        path: &str,
        body: serde_json::Value,
        roles: Option<&[&str]>,
    ) -> (String, serde_json::Value) {
        let sessions = Mutex::new(HashMap::new());
        if let Some(roles) = roles {
            sessions.lock().unwrap().insert(
                "tok".into(),
                crate::HttpSession {
                    username: "user".into(),
                    roles: roles.iter().map(|r| r.to_string()).collect(),
                    created: std::time::Instant::now(),
                    ttl_secs: 86_400,
                },
            );
        }
        let rate = Mutex::new(crate::rate_limiter::RateLimiter::new(false, 1));
        let (status, _ct, out) = route_v1(
            method,
            path,
            &body.to_string(),
            k,
            &db.to_string_lossy(),
            &sessions,
            roles.map(|_| "tok".to_string()),
            &rate,
            None,
        );
        (
            status,
            serde_json::from_str(&out).unwrap_or(serde_json::json!({"raw": out})),
        )
    }

    #[test]
    fn m10_chat_disabled_is_503_with_guidance() {
        let (k, db) = m3_kernel("m10-off");
        let (st, out) = m10_call(
            &k,
            &db,
            "POST",
            "/api/v1/chat",
            serde_json::json!({"question": "hi"}),
            Some(&["admin"]),
        );
        assert!(st.starts_with("503"), "{st} {out}");
        assert!(out["error"].as_str().unwrap().contains("[chat]"), "{out}");
        m3_cleanup(k, db);
    }

    #[test]
    fn m10_status_disabled() {
        let (k, db) = m3_kernel("m10-status");
        let (st, out) = m10_call(
            &k,
            &db,
            "GET",
            "/api/v1/chat/status",
            serde_json::json!({}),
            Some(&["viewer"]),
        );
        assert!(st.starts_with("200"), "{st} {out}");
        assert_eq!(
            out["data"],
            serde_json::json!({
                "enabled": false,
                "provider": null,
                "model": null,
                "reachable": null
            })
        );
        m3_cleanup(k, db);
    }

    #[test]
    fn m10_chat_connection_settings_are_admin_only_and_reject_nonlocal_http_targets() {
        let (k, db) = m3_kernel("m10-chat-config");
        let request = serde_json::json!({
            "provider": "local",
            "model": "llama3.1",
            "endpoint": "http://10.0.0.8:11434",
            "credential": null
        });
        let (viewer_status, _) = m10_call(
            &k,
            &db,
            "POST",
            "/api/v1/chat/connect",
            request.clone(),
            Some(&["viewer"]),
        );
        assert!(viewer_status.starts_with("403"), "{viewer_status}");

        let (admin_status, output) = m10_call(
            &k,
            &db,
            "POST",
            "/api/v1/chat/connect",
            request,
            Some(&["admin"]),
        );
        assert!(admin_status.starts_with("400"), "{admin_status} {output}");
        assert!(output["error"]
            .as_str()
            .unwrap()
            .contains("must use HTTP loopback"));

        let (viewer_config_status, _) = m10_call(
            &k,
            &db,
            "GET",
            "/api/v1/chat/config",
            serde_json::json!({}),
            Some(&["viewer"]),
        );
        assert!(viewer_config_status.starts_with("403"));
        m3_cleanup(k, db);
    }

    #[test]
    fn m10_empty_and_oversize_question_are_400() {
        let (k, db) = m3_kernel("m10-len");
        let ask = |q: String| {
            m10_call(
                &k,
                &db,
                "POST",
                "/api/v1/chat",
                serde_json::json!({"question": q}),
                Some(&["admin"]),
            )
            .0
        };
        for bad in ["".to_string(), "   ".to_string(), "x".repeat(2001)] {
            assert!(ask(bad).starts_with("400"));
        }
        // valid questions get past validation (chat itself is disabled here)
        assert!(ask("x".repeat(2000)).starts_with("503"));
        assert!(ask("hi\0 \u{1F600}".to_string()).starts_with("503"));
        m3_cleanup(k, db);
    }

    #[test]
    fn m10_viewer_can_chat_but_unauthenticated_gets_401() {
        let (k, db) = m3_kernel("m10-roles");
        let body = serde_json::json!({"question": "hi"});
        let (viewer, _) = m10_call(
            &k,
            &db,
            "POST",
            "/api/v1/chat",
            body.clone(),
            Some(&["viewer"]),
        );
        assert!(
            viewer.starts_with("503"),
            "a viewer reaches the handler: {viewer}"
        );
        let (anon, _) = m10_call(&k, &db, "POST", "/api/v1/chat", body, None);
        assert!(anon.starts_with("401"), "{anon}");
        m3_cleanup(k, db);
    }

    #[test]
    fn intelligence_rest_requires_auth_and_rejects_forged_identity() {
        let (k, db) = m3_kernel("intelligence-auth");
        let request = serde_json::json!({
            "schema_version": "2.0.0",
            "question": "List customers",
            "mode": "preview",
            "principal": "mallory"
        });
        let (anonymous, _) = m10_call(
            &k,
            &db,
            "POST",
            "/api/v1/intelligence/query",
            request.clone(),
            None,
        );
        assert!(anonymous.starts_with("401"), "{anonymous}");
        let (forged, body) = m10_call(
            &k,
            &db,
            "POST",
            "/api/v1/intelligence/query",
            request,
            Some(&["viewer"]),
        );
        assert!(forged.starts_with("400"), "{forged} {body}");
        assert!(body["error"]
            .as_str()
            .unwrap()
            .contains("invalid intelligence request"));
        m3_cleanup(k, db);
    }

    #[test]
    fn intelligence_rest_separates_checked_tenant_from_strict_payload() {
        let payload = super::intelligence_request_body(
            r#"{"tenant":"allowed","question":"List records","principal":"forged"}"#,
        )
        .unwrap();
        assert!(payload.get("tenant").is_none());
        assert_eq!(payload["principal"], "forged");
        assert!(super::intelligence_request_body(r#"{"tenant":"a","tenant":"b"}"#).is_err());
        assert!(super::intelligence_request_body(r#"{"question":"a","question":"b"}"#).is_err());
    }

    #[test]
    fn intelligence_execute_requires_an_active_ontology() {
        const MARKER: &str = "AIKOQL_ISOLATED_INTELLIGENCE_EXECUTE";
        if std::env::var_os(MARKER).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "api_rest::tests::intelligence_execute_requires_an_active_ontology",
                ])
                .env(MARKER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let (k, db) = m3_kernel("intelligence-execute-closed");
        let (status, body) = m10_call(
            &k,
            &db,
            "POST",
            "/api/v1/intelligence/query",
            serde_json::json!({
                "schema_version": "2.0.0",
                "question": "List customers",
                "mode": "execute"
            }),
            Some(&["viewer"]),
        );
        assert!(status.starts_with("503"), "{status} {body}");
        assert!(body["error"]
            .as_str()
            .unwrap()
            .contains("ontology is unavailable"));
        m3_cleanup(k, db);
    }
}
