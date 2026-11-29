//! Knowledge Runtime — MRFC-0030 Phase 7c.
//!
//! Orchestrator, Trigger Engine, and Program Cache. Lives in the MCP
//! service layer because it requires compiler + runtime dependencies
//! which the kernel crate does not (and should not) import.

use super::*;
use std::collections::HashMap;
use std::sync::Mutex;

// ---------------------------------------------------------------------------
// Execution Statistics (MRFC-0030 Phase 7d)
// ---------------------------------------------------------------------------

use std::time::Instant;

#[derive(Clone, Debug, Default)]
pub struct ExecutionStats {
    pub programs_executed: u64,
    pub total_rows_returned: u64,
    pub total_time_ms: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
}

static EXEC_STATS: std::sync::Mutex<ExecutionStats> = std::sync::Mutex::new(ExecutionStats {
    programs_executed: 0,
    total_rows_returned: 0,
    total_time_ms: 0,
    cache_hits: 0,
    cache_misses: 0,
});

pub fn record_execution(rows: u64, elapsed_ms: u64, cache_hit: bool) {
    let mut s = EXEC_STATS.lock().unwrap(); // justified: Mutex poison is unrecoverable
    s.programs_executed += 1;
    s.total_rows_returned += rows;
    s.total_time_ms += elapsed_ms;
    if cache_hit {
        s.cache_hits += 1;
    } else {
        s.cache_misses += 1;
    }
}

#[allow(dead_code)]
pub(crate) fn execution_stats() -> ExecutionStats {
    EXEC_STATS.lock().unwrap().clone() // justified: Mutex poison is unrecoverable
}

/// R9: stamp the executing caller's identity onto a plan's Scan operator.
/// Cached plans are identity-free templates — identity is applied per
/// execution so a plan cached under one caller never runs under another.
fn stamp_scan_identity(plan: &mut IrPlan, subject: &Subject) {
    for op in &mut plan.operators {
        if let IrOp::Scan {
            subject: ref mut scan_subject,
            ref mut roles,
            ref mut tenant,
            ..
        } = op
        {
            *scan_subject = subject.name.clone();
            *roles = subject.roles.clone();
            *tenant = subject.tenant.clone();
        }
    }
}

// ---------------------------------------------------------------------------
// Program Cache — LRU of compiled IrPlans keyed by KOID
// ---------------------------------------------------------------------------

pub struct ProgramCache {
    cache: Mutex<HashMap<KOID, (aikoql_kernel::ir::IrPlan, u64)>>,
    hits: Mutex<u64>,
}

impl ProgramCache {
    pub fn new() -> Self {
        ProgramCache {
            cache: Mutex::new(HashMap::new()),
            hits: Mutex::new(0),
        }
    }

    pub fn get(&self, koid: &KOID, expected_version: u64) -> Option<aikoql_kernel::ir::IrPlan> {
        let guard = self.cache.lock().unwrap(); // justified: Mutex poison is unrecoverable
        if let Some((plan, ver)) = guard.get(koid) {
            if *ver == expected_version {
                *self.hits.lock().unwrap() += 1; // justified: Mutex poison is unrecoverable
                return Some(plan.clone());
            }
        }
        None
    }

    pub fn put(&self, koid: KOID, version: u64, plan: aikoql_kernel::ir::IrPlan) {
        // justified: Mutex poison is unrecoverable
        let mut guard = self.cache.lock().unwrap();
        // ponytail: simple LRU — if >100 entries, clear half.
        if guard.len() > 100 {
            let keys: Vec<KOID> = guard.keys().take(50).cloned().collect();
            for k in keys {
                guard.remove(&k);
            }
        }
        guard.insert(koid, (plan, version));
    }

    pub fn stats(&self) -> u64 {
        *self.hits.lock().unwrap() // justified: Mutex poison is unrecoverable
    }
}

// ---------------------------------------------------------------------------
// Workflow Orchestrator
// ---------------------------------------------------------------------------

/// Execute a Workflow KO: parse its steps, find each Program KO by name,
/// compile and execute in order. Returns (step_logs, final_results).
pub fn execute_workflow(
    kernel: &Kernel,
    workflow_koid: &KOID,
    subject: &Subject,
    cache: Option<&ProgramCache>,
) -> Result<Vec<String>, String> {
    let ctx = KnowledgeContext::from(subject.clone());
    let wf_ko = kernel
        .get(ctx.clone(), workflow_koid)
        .map_err(|e| e.to_string())?;

    if wf_ko.metadata.type_name != "aikoql:workflow" {
        return Err("not a workflow".into());
    }

    // Parse steps JSON.
    let steps_json = match wf_ko.properties.get("steps") {
        Some(Value::Text(s)) => s.clone(),
        _ => return Err("workflow has no steps property".into()),
    };

    let mut steps: Vec<(i64, String)> = Vec::new();
    // Parse steps as JSON array of {order, program} objects.
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&steps_json) {
        if let Some(arr) = v.as_array() {
            for item in arr {
                let order = item.get("order").and_then(|o| o.as_i64()).unwrap_or(0);
                let name = item
                    .get("program")
                    .and_then(|p| p.as_str())
                    .unwrap_or("?")
                    .to_string();
                steps.push((order, name));
            }
        }
    }
    steps.sort_by_key(|s| s.0);

    let programs = kernel.list_programs(subject).map_err(|e| e.to_string())?;
    let mut logs = vec![format!("Workflow: {}", wf_ko.koid.to_hex())];
    let mut ok_steps = 0u64;
    let mut err_steps = 0u64;

    for (order, prog_name) in &steps {
        logs.push(format!("  Step {}: {}", order, prog_name));
        let prog = match programs.iter().find(|p| {
            p.properties.get("name").and_then(|v| match v {
                Value::Text(s) => Some(s.as_str()),
                _ => None,
            }) == Some(prog_name.as_str())
        }) {
            Some(p) => p,
            None => {
                logs.push("    SKIP: not found".to_string());
                continue;
            }
        };

        let cur_ver = prog
            .properties
            .get("version")
            .and_then(|v| match v {
                Value::Int(i) => Some(*i as u64),
                _ => None,
            })
            // justified: Option — absent version means unversioned → 0
            .unwrap_or_default();

        let body = match prog.properties.get("body") {
            Some(Value::Text(s)) => s.clone(),
            _ => {
                logs.push("    SKIP: no body".to_string());
                continue;
            }
        };

        // Check program cache.
        let (mut plan, cache_hit) = if let Some(c) = cache {
            if let Some(cached) = c.get(&prog.koid, cur_ver) {
                (cached, true)
            } else {
                let plan = aikoql_compiler::parser::compile_with_subject(&body, &subject.name)
                    .map_err(|e| format!("compile: {}", e))?;
                c.put(prog.koid, cur_ver, plan.clone());
                (plan, false)
            }
        } else {
            (
                aikoql_compiler::parser::compile_with_subject(&body, &subject.name)
                    .map_err(|e| format!("compile: {}", e))?,
                false,
            )
        };

        if cache_hit {
            logs.push("    (cache hit)".to_string());
        }

        // R9: cached plans are identity-free templates — stamp the executing
        // caller's identity onto the Scan before optimize/execute.
        stamp_scan_identity(&mut plan, subject);

        let start = Instant::now();
        let optimized = aikoql_compiler::planner::Planner::optimize(&plan);
        match aikoql_runtime::Interpreter::execute(kernel, &optimized) {
            Ok(rows) => {
                let elapsed = start.elapsed().as_millis() as u64;
                let count = match &rows {
                    aikoql_runtime::RowSet::Objects(objs) => objs.len() as u64,
                    _ => 0,
                };
                ok_steps += 1;
                record_execution(count, elapsed, cache_hit);
                logs.push(format!("    OK: {} results in {}ms", count, elapsed));
            }
            Err(e) => {
                err_steps += 1;
                logs.push(format!("    ERROR: {}", e));
            }
        }
    }

    // v0.3 K5: capture the run as an experience (non-fatal).
    capture_outcome(
        kernel,
        subject,
        &format!("execute workflow {}", wf_ko.koid.to_hex()),
        &format!(
            "steps: {}",
            steps
                .iter()
                .map(|(_, n)| n.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        &format!("{} steps ok, {} errors", ok_steps, err_steps),
        &format!("aikoql:workflow:{}", wf_ko.koid.to_hex()),
        &mut logs,
    );
    Ok(logs)
}

// ---------------------------------------------------------------------------
// v0.3 K5 — Execution outcome capture
// ---------------------------------------------------------------------------

/// Capture an execution outcome as an aikoql:experience KO. Non-fatal: a
/// failed capture logs a line, never fails the run. Evidence is the run's own
/// KO — the experience is a claim about that execution, not a verified fact.
fn capture_outcome(
    kernel: &Kernel,
    subject: &Subject,
    goal: &str,
    action: &str,
    outcome: &str,
    evidence_source: &str,
    logs: &mut Vec<String>,
) {
    let mut req = ExperienceRequest::new(subject.clone(), goal, action, outcome);
    req.actor = subject.name.clone();
    req.evidence = vec![Evidence::new(
        evidence_source,
        EvidenceMethod::AgentAnalysis,
    )];
    req.ttl_seconds = Some(30 * 24 * 3600);
    match kernel.record_experience(req) {
        Ok(r) => logs.push(format!(
            "  experience captured: {}",
            r.experience.koid.to_hex()
        )),
        Err(e) => logs.push(format!("  experience capture failed (non-fatal): {}", e)),
    }
}

// ---------------------------------------------------------------------------
// Trigger Engine
// ---------------------------------------------------------------------------

/// The identity a trigger's program runs as: the trigger engine's admin, scoped to the tenant that deployed the trigger. An untenanted trigger (the
/// operator's) keeps full visibility; a tenant's must not (it used to run unscoped whoever deployed it).
fn trigger_subject(trigger_tenant: Option<&str>) -> Subject {
    Subject {
        name: "trigger-engine".into(),
        roles: vec!["admin".into()],
        tenant: trigger_tenant.map(String::from),
    }
}

/// May a trigger of `trigger_tenant` fire for an event on an object of `event_tenant`? The operator's trigger sees every event; a tenant's only its own.
fn trigger_may_see(trigger_tenant: Option<&str>, event_tenant: Option<&str>) -> bool {
    match trigger_tenant {
        None => true,
        Some(t) => event_tenant == Some(t),
    }
}

/// Check journal events since `last_seq` and fire matching Trigger KOs.
/// Returns the new high-water sequence number.
pub fn check_and_fire_triggers(kernel: &Kernel, last_seq: u64) -> Result<u64, String> {
    let (head, _) = kernel.journal_head().map_err(|e| e.to_string())?;
    if head <= last_seq {
        return Ok(last_seq);
    }

    let subject = trigger_subject(None); // the scan sees every trigger; each one runs as its own tenant (below)
    let events = kernel.journal().map_err(|e| e.to_string())?;
    let triggers = kernel
        .scan_by_type(&subject, "aikoql:trigger")
        .map_err(|e| format!("scan triggers: {}", e))?;
    if triggers.is_empty() {
        return Ok(head);
    }

    let mut new_water = last_seq;
    for ke in events.iter().skip(last_seq as usize) {
        new_water = ke.seq;
        for t in &triggers {
            let ek = match t.properties.get("event_kind").and_then(|v| match v {
                Value::Text(s) => Some(s.as_str()),
                _ => None,
            }) {
                Some(s) => s,
                None => continue,
            };
            let pk = match t.properties.get("program_koid").and_then(|v| match v {
                Value::Text(s) => Some(s.as_str()),
                _ => None,
            }) {
                Some(s) => s,
                None => continue,
            };

            let ke_kind = format!("{:?}", ke.kind);
            if ke_kind == ek {
                let ttenant = t.metadata.tenant.as_deref();
                if ttenant.is_some() {
                    // a tenant's trigger fires only for its own tenant's objects
                    let ev_tenant = kernel
                        .get(KnowledgeContext::from(subject.clone()), &ke.koid)
                        .ok()
                        .and_then(|o| o.metadata.tenant);
                    if !trigger_may_see(ttenant, ev_tenant.as_deref()) {
                        continue;
                    }
                }
                let run_as = trigger_subject(ttenant);
                if let Ok(prog_koid) = KOID::from_hex(pk) {
                    let ctx = KnowledgeContext::from(run_as.clone());
                    if let Ok(prog_ko) = kernel.get(ctx, &prog_koid) {
                        if let Some(Value::Text(body)) = prog_ko.properties.get("body") {
                            if let Ok(mut plan) = aikoql_compiler::parser::compile_with_subject(
                                body,
                                "trigger-engine",
                            ) {
                                // run the program body as the trigger engine's admin
                                // inside the deploying tenant (unscoped only for the
                                // operator's own triggers)
                                stamp_scan_identity(&mut plan, &run_as);
                                let optimized = aikoql_compiler::planner::Planner::optimize(&plan);
                                let _ = aikoql_runtime::Interpreter::execute(kernel, &optimized);
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(new_water)
}

// ---------------------------------------------------------------------------
// Agent Runtime — execute Agent KOs (MRFC-0030 Phase 7c)
// ---------------------------------------------------------------------------

/// Execute an Agent KO: load the agent, resolve skills → Program KOs, execute
/// each skill with the agent's prompt as context. Returns execution log lines.
pub fn execute_agent(
    kernel: &Kernel,
    agent_koid: &KOID,
    subject: &Subject,
    cache: Option<&ProgramCache>,
) -> Result<Vec<String>, String> {
    let ctx = KnowledgeContext::from(subject.clone());
    let agent = kernel
        .get(ctx.clone(), agent_koid)
        .map_err(|e| e.to_string())?;

    if agent.metadata.type_name != "aikoql:agent" {
        return Err("not an agent".into());
    }

    let agent_name = agent
        .properties
        .get("name")
        .and_then(|v| match v {
            Value::Text(s) => Some(s.as_str()),
            _ => None,
        })
        .unwrap_or("?");
    let prompt = agent
        .properties
        .get("prompt")
        .and_then(|v| match v {
            Value::Text(s) => Some(s.as_str()),
            _ => None,
        })
        .unwrap_or("");

    let mut logs = vec![
        format!("Agent: {} ({})", agent_name, agent.koid.to_hex()),
        format!(
            "  Prompt: {}",
            if prompt.len() > 80 {
                &prompt[..80]
            } else {
                prompt
            }
        ),
    ];

    // Parse skills JSON array → resolve to Program KOs by name.
    let skills_json = agent
        .properties
        .get("skills")
        .and_then(|v| match v {
            Value::Text(s) => Some(s.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "[]".to_string());

    let skill_names: Vec<String> =
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&skills_json) {
            v.as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|s| s.as_str().map(String::from))
                        .collect()
                })
                // justified: Option — absent skills array means no skills
                .unwrap_or_default()
        } else {
            vec![]
        };

    // Parse policies for context.
    let policies_json = agent
        .properties
        .get("policies")
        .and_then(|v| match v {
            Value::Text(s) => Some(s.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "[]".to_string());

    // Parse tools.
    let tools_json = agent
        .properties
        .get("tools")
        .and_then(|v| match v {
            Value::Text(s) => Some(s.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "[]".to_string());

    logs.push(format!(
        "  Skills: {}\u{a0}Tools: {}\u{a0}Policies: {}",
        skill_names.len(),
        tools_json.len().min(60),
        policies_json.len().min(60),
    ));

    if skill_names.is_empty() {
        logs.push("  (no skills — agent is informational only)".into());
        return Ok(logs);
    }

    let programs = kernel.list_programs(subject).map_err(|e| e.to_string())?;
    let mut total_rows = 0u64;
    let mut total_ms = 0u64;
    let mut total_errors = 0u64;

    for skill_name in &skill_names {
        logs.push(format!("  Skill: {}", skill_name));
        let prog = match programs.iter().find(|p| {
            p.properties.get("name").and_then(|v| match v {
                Value::Text(s) => Some(s.as_str()),
                _ => None,
            }) == Some(skill_name.as_str())
        }) {
            Some(p) => p,
            None => {
                logs.push(format!("    SKIP: program '{}' not found", skill_name));
                continue;
            }
        };

        let cur_ver = prog
            .properties
            .get("version")
            .and_then(|v| match v {
                Value::Int(i) => Some(*i as u64),
                _ => None,
            })
            // justified: Option — absent version means unversioned → 0
            .unwrap_or_default();

        let body = match prog.properties.get("body") {
            Some(Value::Text(s)) => s.clone(),
            _ => {
                logs.push("    SKIP: no body".into());
                continue;
            }
        };

        // Substitute {{prompt}} placeholder if present. The prompt is data:
        // one that would change the skill is rejected (params.rs).
        let mut prompt_param = std::collections::BTreeMap::new();
        prompt_param.insert("prompt".to_string(), Value::Text(prompt.to_string()));
        let body = match crate::params::substitute_params(&body, &prompt_param) {
            Ok(b) => b,
            Err(e) => {
                total_errors += 1;
                logs.push(format!("    REJECTED: {e}"));
                continue;
            }
        };

        // Check program cache.
        let (mut plan, cache_hit) = if let Some(c) = cache {
            if let Some(cached) = c.get(&prog.koid, cur_ver) {
                (cached, true)
            } else {
                let plan = aikoql_compiler::parser::compile_with_subject(&body, &subject.name)
                    .map_err(|e| format!("compile: {}", e))?;
                c.put(prog.koid, cur_ver, plan.clone());
                (plan, false)
            }
        } else {
            (
                aikoql_compiler::parser::compile_with_subject(&body, &subject.name)
                    .map_err(|e| format!("compile: {}", e))?,
                false,
            )
        };

        if cache_hit {
            logs.push("    (cache hit)".into());
        }

        // R9: cached plans are identity-free templates — stamp the executing
        // caller's identity onto the Scan before optimize/execute.
        stamp_scan_identity(&mut plan, subject);

        let start = std::time::Instant::now();
        let optimized = aikoql_compiler::planner::Planner::optimize(&plan);
        match aikoql_runtime::Interpreter::execute(kernel, &optimized) {
            Ok(rows) => {
                let elapsed = start.elapsed().as_millis() as u64;
                let count = match &rows {
                    aikoql_runtime::RowSet::Objects(objs) => objs.len() as u64,
                    _ => 0,
                };
                total_rows += count;
                total_ms += elapsed;
                record_execution(count, elapsed, cache_hit);
                logs.push(format!("    OK: {} results in {}ms", count, elapsed));
            }
            Err(e) => {
                total_errors += 1;
                logs.push(format!("    ERROR: {}", e));
            }
        }
    }

    logs.push(format!(
        "  Total: {} results in {}ms across {} skills",
        total_rows,
        total_ms,
        skill_names.len()
    ));

    // v0.3 K5: capture the run as an experience (non-fatal).
    let goal = if prompt.is_empty() {
        format!("run agent {}", agent_name)
    } else {
        prompt.to_string()
    };
    capture_outcome(
        kernel,
        subject,
        &goal,
        &format!(
            "execute agent '{}' skills: {}",
            agent_name,
            skill_names.join(", ")
        ),
        &format!(
            "{} results in {}ms across {} skills with {} errors",
            total_rows,
            total_ms,
            skill_names.len(),
            total_errors
        ),
        &format!("aikoql:agent:{}", agent.koid.to_hex()),
        &mut logs,
    );
    Ok(logs)
}

#[cfg(test)]
mod trigger_scope_tests {
    use super::*;

    /// Tenant isolation (probe finding): a trigger's program ran as an unscoped admin whoever deployed it, and `check_triggers` was open to every
    /// tenant. A tenant's trigger now runs as its own tenant and fires only for that tenant's events; the operator's (untenanted) trigger keeps full
    /// visibility.
    #[test]
    fn a_trigger_runs_as_the_tenant_that_deployed_it_and_sees_only_its_events() {
        assert_eq!(
            trigger_subject(Some("acme")).tenant.as_deref(),
            Some("acme")
        );
        assert_eq!(trigger_subject(None).tenant, None);
        assert!(
            trigger_subject(Some("acme"))
                .roles
                .contains(&"admin".to_string()),
            "the engine still acts with its own role inside the tenant"
        );
        assert!(
            trigger_may_see(None, None) && trigger_may_see(None, Some("acme")),
            "the operator's trigger sees every event"
        );
        assert!(trigger_may_see(Some("acme"), Some("acme")));
        assert!(
            !trigger_may_see(Some("acme"), Some("globex")),
            "another tenant's event must not fire acme's trigger"
        );
        assert!(
            !trigger_may_see(Some("acme"), None),
            "an untenanted object is the operator's, not acme's"
        );
    }
}
