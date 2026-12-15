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
            {
                409
            } else if msg.contains("missing")
                || msg.contains("bad")
                || msg.contains("unsupported mime type")
                || aikoql_ingestion::is_limit_error(&msg)
                || msg.starts_with("invalid ontology")
                || msg.starts_with("expected_version required")
            {
                400
            } else if msg.contains("not found") || msg.contains("NotFound") || msg == "Not Found" {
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
const REST_TOOLS: &[(&str, &str, &str)] = &[
    ("POST", "/api/v1/discover-ontology", "discover_ontology"),
    ("POST", "/api/v1/ontology/validate", "validate_ontology"),
    ("POST", "/api/v1/ontology/history", "ontology_history"),
    ("POST", "/api/v1/metrics/query", "metric_query"),
    ("POST", "/api/v1/metrics/answerable", "metric_answerable"),
    (
        "POST",
        "/api/v1/ontology/certification",
        "certification_status",
    ),
    ("POST", "/api/v1/ontology/certify", "certify_element"),
    ("POST", "/api/v1/ontology/review", "review_proposal"),
    ("POST", "/api/v1/ontology/adopt", "adopt_term"),
    ("POST", "/api/v1/ontology/rollback", "rollback_ontology"),
    ("POST", "/api/v1/remember", "remember"),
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
    ("POST", "/api/v1/agent/memory-store", "memory_store"),
    ("POST", "/api/v1/agent/memory-update", "memory_update"),
    ("POST", "/api/v1/agent/memory-delete", "memory_delete"),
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
        ("POST", "/api/v1/sources/profiles") => {
            need_auth()?;
            crate::sources::service::tool_sources_profiles(k, &args(), db_path)
        }
        ("POST", "/api/v1/sources/import") => {
            need_auth()?;
            crate::sources::import::tool_sources_import(k, &args(), db_path)
        }
        ("POST", "/api/v1/sources/resolve") => {
            need_auth()?;
            crate::sources::resolve::tool_sources_resolve(k, &args(), db_path)
        }
        ("POST", "/api/v1/sources/proposals") => {
            need_auth()?;
            crate::sources::proposals::tool_sources_proposals(k, &args(), db_path)
        }
        ("POST", "/api/v1/sources/ontology") => {
            need_auth()?;
            crate::sources::ontology::tool_sources_ontology(k, &args(), db_path)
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
        if r != "admin" && r != "viewer" {
            return Err(json_response(
                400,
                &json!({"error": format!("invalid role '{r}' (admin or viewer)")}),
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
            | "/api/v1/ontology/certify"
            | "/api/v1/ontology/review"
            | "/api/v1/ontology/adopt"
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
            | "/api/v1/restore"
            | "/api/v1/verify-backup"
            | "/api/v1/sources"
            | "/api/v1/sources/discover"
            | "/api/v1/sources/profiles"
            | "/api/v1/sources/ontology"
            | "/api/v1/sources/resolve"
            | "/api/v1/sources/import"
            | "/api/v1/sources/proposals"
            | "/api/v1/chat/config"
            | "/api/v1/chat/key-envelope"
            | "/api/v1/chat/connect"
            | "/api/v1/chat/disconnect"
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
    if let (Some(t), Some(access)) = (&tenant, tenant_access(token, sessions)) {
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
            "/restore": {"post": {"summary": "PITR restore"}},
            "/schema": {"get": {"summary": "Schema discovery"}},
            "/tenants": {"get": {"summary": "Tenants the caller may name"}},
            "/graph": {"get": {"summary": "Graph data"}},
            "/ontology": {"get": {"summary": "The scope's active ontology"},
                          "post": {"summary": "Save the ontology as its next version"}},
            "/ontology/validate": {"post": {"summary": "Check an ontology without saving it"}},
            "/metrics/query": {"post": {"summary": "Answer a metric question over the published ontology"}},
            "/metrics/answerable": {"post": {"summary": "Whether a metric question could be answered, reading no row"}},
            "/ontology/history": {"post": {"summary": "Ontology versions with their impact reports and decisions"}},
            "/ontology/certification": {"post": {"summary": "Certification status of the ontology's elements"}},
            "/ontology/certify": {"post": {"summary": "Certify, renew or revoke an element (reviewer)"}},
            "/ontology/review": {"post": {"summary": "Request review of, approve or reject a proposal"}},
            "/ontology/adopt": {"post": {"summary": "Adopt an approved term proposal"}},
            "/ontology/rollback": {"post": {"summary": "Reinstate an earlier version as the next one"}},
            "/openapi.json": {"get": {"summary": "This spec"}},
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn m3_call_as(
        k: &crate::Kernel,
        db: &std::path::Path,
        roles: &[&str],
        method: &str,
        path: &str,
        body: serde_json::Value,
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
            &body.to_string(),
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
            "/api/v1/sources/profiles",
            "/api/v1/sources/ontology",
            "/api/v1/sources/resolve",
            "/api/v1/sources/import",
            "/api/v1/sources/proposals",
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
