//! Extracted verbatim from server.rs (PRR-7). No behavior changes.

use crate::audit::*;
use crate::helpers::*;
use crate::session::*;
use crate::tools::*;
use crate::{
    error, info_span, json, warn, Arc, EventFilter, EventKind, HashSet, Kernel, Mutex, Ordering,
    Write, J, KOID,
};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// P5-M11 crash-window hook: ONE-SHOT per process — only the FIRST
/// koql/query while armed parks. sv007 pins it: after the parked query is
/// cancelled, the next client's query must get normal service, not park too.
static PARK_ONESHOT: AtomicBool = AtomicBool::new(true);

use crate::protocol::*;
use crate::tool_registry::*;
// P5-M11: the koql/query + koql/execute methods run through the timeout
// wrapper; the shutdown flag stops the accept loop and closes connections.
use crate::transport::{run_with_timeout, SHUTDOWN_FLAG};
use aikoql_storage_v2::engine::StorageAdminApi;

/// A network call that named another tenant than its token's: ACCESS_DENIED, as REST's 403. Every
/// refusal is audited here, once, whichever method `what` names (a tool, or the method itself).
/// `named` is the tenant as `refuse_foreign_tenant` shows it: kept in the audit line, never in
/// the reply.
fn refuse_tenant(
    stdout: &Arc<Mutex<impl Write + Send + 'static>>,
    id: &Option<J>,
    named: &str,
    db_path: &str,
    session: &McpSession,
    what: &str,
) {
    crate::audit::audit_log(
        db_path,
        &session.agent_id,
        what,
        "denied:tenant",
        &format!("ACCESS_DENIED: tenant {named} refused"),
    );
    if let Some(id) = id {
        let frame = crate::protocol::coded_err_frame(
            id,
            -32001,
            "ACCESS_DENIED",
            crate::session::FOREIGN_TENANT,
        );
        write_frame(&mut *stdout.lock().unwrap(), frame); // justified: Mutex poison is unrecoverable
    }
}

pub(crate) fn handle_message(
    k: &Kernel,
    sub_ids: &mut HashSet<String>,
    stdout: &Arc<Mutex<impl Write + Send + 'static>>,
    rate_limit: &Mutex<crate::rate_limiter::RateLimiter>,
    db_path: &Arc<String>,
    session: &mut McpSession,
    msg: J,
    admin: Option<&dyn StorageAdminApi>,
    request_timeout_secs: u64,
    txns: &TxnRegistry,
) {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");

    // PRR-4 + R5 (review round 3): ONE rate limiter, shared process-wide
    // (authz.rs used to keep a second, hidden 120/min limiter — R9 deletes
    // it). The key is the principal, so parallel connections from one
    // principal share one budget; stdio (the OS user IS the principal) gets
    // one key.
    if method == "tools/call" {
        let params = msg.get("params").cloned().unwrap_or(J::Null);
        let name = params
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("")
            .to_string();
        let key = match session.trust_mode {
            TrustMode::Tcp => format!(
                "{}:{}",
                session.agent_id,
                session.tenant.as_deref().unwrap_or("")
            ),
            TrustMode::Stdio => "_stdio".to_string(),
        };
        let mut limiter = rate_limit.lock().unwrap(); // justified: Mutex poison is unrecoverable
        if let Err(max) = limiter.check(&key) {
            drop(limiter);
            warn!(limit = %max, %key, "rate limit exceeded");
            // R5: keep the denied call on the audit trail (previously logged
            // by the tool_registry limiter).
            audit_log(
                db_path,
                &session.agent_id,
                &name,
                "denied:rate",
                &format!("rate limit exceeded (max {max} calls/min)"),
            );
            let mut out = stdout.lock().unwrap(); // justified: Mutex poison is unrecoverable
            if let Some(id) = id {
                write_frame(
                    &mut *out,
                    err_frame(
                        &id,
                        -32000,
                        &format!("rate limit exceeded (max {max} calls/min)"),
                    ),
                );
            }
            return;
        }
    }
    // a method whose scope is the session's (sub_scope) takes no tenant: naming another one is
    // refused and audited, as koql/subscribe refuses it
    if matches!(
        method,
        "resources/subscribe"
            | "resources/unsubscribe"
            | "notifications/subscribe"
            | "notifications/unsubscribe"
            | "notifications/ack"
            | "koql/unsubscribe"
    ) {
        let params = msg.get("params").cloned().unwrap_or(J::Null);
        if let Err(message) = crate::session::refuse_foreign_tenant(&params, session) {
            return refuse_tenant(stdout, &id, &message, db_path, session, method);
        }
    }
    let mut out = stdout.lock().unwrap(); // justified: Mutex poison is unrecoverable
    match method {
        "initialize" => {
            // AG-12b: stdio initialize records whether the client can
            // sample. The flag is stdio-only process state (the sink is the
            // stdio stdout); HTTP sessions never flip it, so a sampling
            // client over HTTP deterministically degrades (h019 pins it).
            if session.trust_mode == TrustMode::Stdio {
                crate::sampling::set_client_sampling(
                    msg.get("params")
                        .and_then(|p| p.get("capabilities"))
                        .and_then(|c| c.get("sampling"))
                        .is_some(),
                );
            }
            if let Some(id) = id {
                write_frame(
                    &mut *out,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": crate::negotiate_protocol(
                                msg.get("params")
                                    .and_then(|p| p.get("protocolVersion"))
                                    .and_then(|v| v.as_str()),
                            ),
                            "capabilities": {
                                "tools": if crate::tool_registry::core_profile() { json!({"listChanged": true}) } else { json!({}) },
                                // AG-03: resources (subscribable) and prompts
                                "resources": {"subscribe": true},
                                "prompts": {}
                            },
                            "serverInfo": {"name": "aikoql-mcp", "version": env!("CARGO_PKG_VERSION")},
                            // SDK-07: the identity this connection runs as (on TCP, the token's)
                            "_meta": {"session": crate::session::identity_json(session)}
                        }
                    }),
                );
            }
        }
        "ping" => {
            if let Some(id) = id {
                write_frame(&mut *out, json!({"jsonrpc":"2.0","id":id,"result":{}}));
            }
        }
        "shutdown" => {
            // P5-M11: ack first, then let the transport see the flag — the
            // handler closes the connection right after this exchange, so
            // the client reads {"shutting_down": true} and then EOF.
            SHUTDOWN_FLAG.store(true, Ordering::Relaxed);
            if let Some(id) = id {
                write_frame(
                    &mut *out,
                    json!({"jsonrpc":"2.0","id":id,"result":{"shutting_down":true}}),
                );
            }
        }
        "koql/query" | "koql/execute" => {
            drop(out); // release lock during query execution
            let is_query = method == "koql/query";
            let params = msg.get("params").cloned().unwrap_or(J::Null);
            // R9/PRR-2: session identity; a network call naming another tenant is refused
            let params = match inject_for_session(&params, session) {
                Ok(p) => p,
                Err(message) => {
                    return refuse_tenant(stdout, &id, &message, db_path, session, method)
                }
            };
            let k = k.clone(); // P5-M11: the worker owns its kernel handle
            let result = run_with_timeout(request_timeout_secs, move |token| {
                if is_query {
                    // Read-only guard: koql/query rejects write statements.
                    // the bound query: what tool_aikoql will run (an unbindable
                    // one does not parse, so the guard refuses it)
                    let source = crate::params::tool_query(&params).unwrap_or_default();
                    match aikoql_compiler::parser::parse(&source) {
                        Ok(aikoql_compiler::parser::ast::Statement::Match(_)) => {}
                        Ok(_) => {
                            return Err((
                                -32602,
                                "koql/query is read-only — use koql/execute for writes".into(),
                            ))
                        }
                        Err(e) => return Err((-32602, format!("parse error: {e}"))),
                    }
                }
                // P5-M11 crash-window hook: only koql/query parks (writes
                // via koql/execute must stay fast — sv007 pins ack-before-park),
                // and only the first query while armed — a cancelled parked
                // query must not poison the next client (sv007 again).
                if is_query
                    && std::env::var("AIKOQL_QUERY_PARK").as_deref() == Ok("armed")
                    && PARK_ONESHOT.swap(false, Ordering::Relaxed)
                {
                    if let Ok(m) = std::env::var("AIKOQL_QUERY_PARK_MARKER") {
                        let _ = std::fs::write(&m, b"parked");
                    }
                    while !token.is_cancelled() {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    // Only a parked-and-cancelled query writes the exit marker.
                    if let Ok(m) = std::env::var("AIKOQL_QUERY_EXIT_MARKER") {
                        let _ = std::fs::write(&m, b"exited");
                    }
                }
                tool_aikoql(&k, &params).map_err(|e| (-32603, e))
            });
            let mut out = stdout.lock().unwrap(); // justified: Mutex poison is unrecoverable
            if let Some(id) = id {
                let frame = match result {
                    Ok(res) => json!({"jsonrpc":"2.0","id":id,"result":res}),
                    Err((code, message)) => query_err_frame(&id, code, &message),
                };
                write_frame(&mut *out, frame);
            }
        }
        "aikoql/stream" => {
            drop(out); // release lock during query execution
            let params = msg.get("params").cloned().unwrap_or(J::Null);
            // R9/PRR-2: session identity; a network call naming another tenant is refused
            let params = match inject_for_session(&params, session) {
                Ok(p) => p,
                Err(message) => {
                    return refuse_tenant(stdout, &id, &message, db_path, session, method)
                }
            };
            let query = params.get("query").and_then(|q| q.as_str()).unwrap_or("");
            let subject = params
                .get("subject")
                .and_then(|s| s.as_str())
                .unwrap_or("stream-user");
            let caller = subject_of(&params);
            let result =
                crate::semantic_query::Mode::parse(params.get("mode").and_then(|m| m.as_str()))
                    .and_then(|mode| {
                        execute_stream_query(
                            k,
                            query,
                            subject,
                            &caller.roles,
                            caller.tenant.as_deref(),
                            mode,
                        )
                    });
            let mut out = stdout.lock().unwrap(); // justified: Mutex poison is unrecoverable
            match result {
                Ok((chunks, stream_id)) => {
                    let total = chunks.len();
                    // Send first chunk as the JSON-RPC response.
                    if let Some(id) = id.clone() {
                        let first = if total > 0 { &chunks[0] } else { &json!([]) };
                        write_frame(
                            &mut *out,
                            json!({
                                "jsonrpc":"2.0","id":id,"result":{
                                    "stream_id": stream_id,
                                    "chunk": 0,
                                    "total_chunks": total,
                                    "results": first
                                }
                            }),
                        );
                    }
                    // Stream remaining chunks as notification frames from a background thread.
                    if total > 1 {
                        let out_arc = stdout.clone();
                        let sid = stream_id.clone();
                        let remaining: Vec<J> = chunks.into_iter().skip(1).collect();
                        std::thread::spawn(move || {
                            let n = remaining.len();
                            for (i, chunk) in remaining.into_iter().enumerate() {
                                let chunk_idx = i + 1;
                                let done = chunk_idx == n;
                                let mut w = out_arc.lock().unwrap(); // justified: Mutex poison is unrecoverable
                                write_frame(
                                    &mut *w,
                                    json!({
                                        "jsonrpc":"2.0",
                                        "method":"notifications/notify",
                                        "params": {
                                            "stream_id": sid,
                                            "chunk": chunk_idx,
                                            "done": done,
                                            "results": chunk
                                        }
                                    }),
                                );
                            }
                        });
                    }
                }
                Err(e) => {
                    if let Some(id) = id {
                        write_frame(&mut *out, query_err_frame(&id, -32603, &e));
                    }
                }
            }
        }
        "session/init" => {
            let params = msg.get("params").cloned().unwrap_or(J::Null);
            // PRR-2: TCP identity is server-assigned; the method path sees raw
            // params (no forced injection), so reject any client-supplied
            // identity field outright.
            if session.trust_mode == TrustMode::Tcp
                && (params.get("tenant").is_some()
                    || params.get("roles").is_some()
                    || params.get("agent_id").is_some())
            {
                let message = "TCP identity is server-assigned by --tcp-token; agent_id/tenant/roles cannot be set per session";
                let (outcome, detail) = match params.get("tenant") {
                    Some(t) => (
                        "denied:tenant",
                        format!(
                            "INVALID_ARGUMENT: session/init named tenant {}",
                            crate::session::shown_tenant(t.as_str())
                        ),
                    ),
                    None => ("denied:identity", format!("INVALID_ARGUMENT: {message}")),
                };
                crate::audit::audit_log(db_path, &session.agent_id, method, outcome, &detail);
                if let Some(id) = id {
                    write_frame(
                        &mut *out,
                        crate::protocol::coded_err_frame(
                            &id,
                            -32602,
                            crate::tool_registry::INVALID_ARGUMENT,
                            message,
                        ),
                    );
                }
            } else {
                let frame = match tool_session_init(&params, session) {
                    Ok(resp) => json!({"jsonrpc":"2.0","id":id.clone(),"result":resp}),
                    Err(e) if crate::session::reject_empty_run_id(&params).is_err() => {
                        crate::audit::audit_log(
                            db_path,
                            &session.agent_id,
                            method,
                            "denied:run_id",
                            &format!("INVALID_ARGUMENT: {e}"),
                        );
                        crate::protocol::coded_err_frame(
                            id.as_ref().unwrap_or(&J::Null),
                            -32602,
                            crate::tool_registry::INVALID_ARGUMENT,
                            &e,
                        )
                    }
                    Err(e) => crate::protocol::coded_err_frame(
                        id.as_ref().unwrap_or(&J::Null),
                        -32602,
                        crate::tool_registry::INVALID_ARGUMENT,
                        &e,
                    ),
                };
                if id.is_some() {
                    write_frame(&mut *out, frame);
                }
            }
        }
        "tools/list" => {
            if let Some(id) = id {
                write_frame(
                    &mut *out,
                    json!({"jsonrpc":"2.0","id":id,"result":crate::tool_registry::tools_list_for(session)}),
                );
            }
        }
        "tools/call" => {
            drop(out); // release lock before tool execution
            let params = msg.get("params").cloned().unwrap_or(J::Null);
            let name = params
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            let args = params.get("arguments").cloned().unwrap_or(J::Null);
            // a foreign tenant is refused first, whatever else is wrong with the call, and audited
            if let Err(message) = crate::session::refuse_foreign_tenant(&args, session) {
                return refuse_tenant(stdout, &id, &message, db_path, session, &name);
            }
            // AIKOQL-003: what the client sent, checked before the session adds its identity; an
            // unknown tool is left to call_tool (UNKNOWN_TOOL)
            if crate::tool_registry::is_known_tool(&name) {
                if let Err(message) = crate::tool_registry::validate_args(&name, &args) {
                    if let Some(id) = id {
                        let frame = crate::protocol::coded_err_frame(
                            &id,
                            -32602,
                            crate::tool_registry::INVALID_ARGUMENT,
                            &message,
                        );
                        write_frame(&mut *stdout.lock().unwrap(), frame); // justified: Mutex poison is unrecoverable
                    }
                    return;
                }
            }
            // session_init selects the next run. Other calls use the already selected run.
            let requested_run = if name == "session_init" {
                args.get("run_id").cloned()
            } else {
                None
            };
            let mut args = match inject_for_session(&args, session) {
                Ok(a) => a,
                Err(message) => {
                    return refuse_tenant(stdout, &id, &message, db_path, session, &name)
                }
            };
            if let Some(run) = requested_run {
                args["run_id"] = run;
            }
            let toon = args["output_format"] == "toon";
            if let Some(object) = args.as_object_mut() {
                object.remove("output_format");
            }
            if toon && name == "aikoql" {
                args["read_only"] = J::Bool(true);
            }
            if toon && name == "agent_memory" && args.get("value").is_some() {
                if let Some(id) = id {
                    write_frame(
                        &mut *stdout.lock().unwrap(),
                        crate::protocol::coded_err_frame(
                            &id,
                            -32602,
                            INVALID_ARGUMENT,
                            "TOON agent_memory calls only read checkpoints or memories",
                        ),
                    );
                }
                return;
            }
            let span = info_span!("tool_call", tool = %name);
            let groups_before = session.tool_groups.len();
            let started = std::time::Instant::now();
            let result = span.in_scope(|| {
                let result = call_tool(k, &name, &args, db_path.as_ref(), session, admin, txns);
                if toon && id.is_some() {
                    result.map(crate::toon_output::render)
                } else {
                    result
                }
            });
            // AG-50: one row per tool call on the scrape — calls, errors, latency.
            crate::observability::record_tool_call(&name, result.is_err(), started.elapsed());
            if result.is_err() {
                error!(tool = %name, "tool call failed");
            }
            // Notifications are streamed immediately by background threads;
            // no drain needed.
            let mut out = stdout.lock().unwrap(); // justified: Mutex poison is unrecoverable
                                                  // AG-01: tools_more enabled a group — the listed surface changed
            if crate::tool_registry::core_profile() && session.tool_groups.len() > groups_before {
                write_frame(
                    &mut *out,
                    json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}),
                );
            }
            if let Some(id) = id {
                let frame = match result {
                    Ok(res) => json!({"jsonrpc":"2.0","id":id,"result":res}),
                    Err((code, message)) if !crate::tool_registry::is_known_tool(&name) => {
                        crate::protocol::coded_err_frame(&id, code, "UNKNOWN_TOOL", &message)
                    }
                    Err((code, message)) => err_frame(&id, code, &message),
                };
                write_frame(&mut *out, frame);
            }
        }
        "notifications/subscribe" => {
            drop(out); // release lock before subscription setup
            let params = msg.get("params").cloned().unwrap_or(J::Null);
            let result = platform_stream(session, "notifications/subscribe").and_then(|()| {
                notification_subscribe(k, sub_ids, stdout, &params, &sub_scope(session))
            });
            let mut out = stdout.lock().unwrap(); // justified: Mutex poison is unrecoverable
            if let Some(id) = id {
                let frame = match result {
                    Ok(res) => json!({"jsonrpc":"2.0","id":id,"result":res}),
                    Err((code, message)) => err_frame(&id, code, &message),
                };
                write_frame(&mut *out, frame);
            }
        }
        "notifications/unsubscribe" => {
            let params = msg.get("params").cloned().unwrap_or(J::Null);
            let result = platform_stream(session, "notifications/unsubscribe")
                .and_then(|()| notification_unsubscribe(k, sub_ids, &params, &sub_scope(session)));
            if let Some(id) = id {
                let frame = match result {
                    Ok(res) => json!({"jsonrpc":"2.0","id":id,"result":res}),
                    Err((code, message)) => err_frame(&id, code, &message),
                };
                write_frame(&mut *out, frame);
            }
        }
        "notifications/ack" => {
            let params = msg.get("params").cloned().unwrap_or(J::Null);
            let result = platform_stream(session, "notifications/ack")
                .and_then(|()| notification_ack(k, &params, &sub_scope(session)));
            if let Some(id) = id {
                let frame = match result {
                    Ok(res) => json!({"jsonrpc":"2.0","id":id,"result":res}),
                    Err((code, message)) => err_frame(&id, code, &message),
                };
                write_frame(&mut *out, frame);
            }
        }
        "resources/list" => {
            if let Some(id) = id {
                write_frame(
                    &mut *out,
                    json!({"jsonrpc":"2.0","id":id,"result":crate::resources::resources_list()}),
                );
            }
        }
        "resources/read" => {
            let params = msg.get("params").cloned().unwrap_or(J::Null);
            if let Err(message) = crate::session::refuse_foreign_tenant(&params, session) {
                drop(out); // refuse_tenant takes the lock itself
                return refuse_tenant(stdout, &id, &message, db_path, session, method);
            }
            let result = crate::resources::resources_read(k, session, &params);
            if let Some(id) = id {
                let frame = match result {
                    Ok(res) => json!({"jsonrpc":"2.0","id":id,"result":res}),
                    Err((code, message)) => err_frame(&id, code, &message),
                };
                write_frame(&mut *out, frame);
            }
        }
        "resources/subscribe" => {
            drop(out); // release lock before subscription setup
            let params = msg.get("params").cloned().unwrap_or(J::Null);
            let result = crate::resources::resources_subscribe(
                k,
                sub_ids,
                stdout,
                &params,
                &sub_scope(session),
            );
            let mut out = stdout.lock().unwrap(); // justified: Mutex poison is unrecoverable
            if let Some(id) = id {
                let frame = match result {
                    Ok(res) => json!({"jsonrpc":"2.0","id":id,"result":res}),
                    Err((code, message)) => err_frame(&id, code, &message),
                };
                write_frame(&mut *out, frame);
            }
        }
        "resources/unsubscribe" => {
            let params = msg.get("params").cloned().unwrap_or(J::Null);
            let result =
                crate::resources::resources_unsubscribe(k, sub_ids, &params, &sub_scope(session));
            if let Some(id) = id {
                let frame = match result {
                    Ok(res) => json!({"jsonrpc":"2.0","id":id,"result":res}),
                    Err((code, message)) => err_frame(&id, code, &message),
                };
                write_frame(&mut *out, frame);
            }
        }
        "koql/subscribe" => {
            drop(out); // release lock before subscription setup
            let params = msg.get("params").cloned().unwrap_or(J::Null);
            // R9/PRR-2: session identity; a network call naming another tenant is refused
            let params = match inject_for_session(&params, session) {
                Ok(p) => p,
                Err(message) => {
                    return refuse_tenant(stdout, &id, &message, db_path, session, method)
                }
            };
            let result = koql_subscribe(k, sub_ids, stdout, &params, &sub_scope(session));
            let mut out = stdout.lock().unwrap(); // justified: Mutex poison is unrecoverable
            if let Some(id) = id {
                let frame = match result {
                    Ok(res) => json!({"jsonrpc":"2.0","id":id,"result":res}),
                    Err((code, message)) => err_frame(&id, code, &message),
                };
                write_frame(&mut *out, frame);
            }
        }
        "koql/unsubscribe" => {
            let params = msg.get("params").cloned().unwrap_or(J::Null);
            let result = koql_unsubscribe(k, sub_ids, &params, &sub_scope(session));
            if let Some(id) = id {
                let frame = match result {
                    Ok(res) => json!({"jsonrpc":"2.0","id":id,"result":res}),
                    Err((code, message)) => err_frame(&id, code, &message),
                };
                write_frame(&mut *out, frame);
            }
        }
        "prompts/list" => {
            if let Some(id) = id {
                write_frame(
                    &mut *out,
                    json!({"jsonrpc":"2.0","id":id,"result":crate::prompts::prompts_list()}),
                );
            }
        }
        "prompts/get" => {
            let params = msg.get("params").cloned().unwrap_or(J::Null);
            if let Err(message) = crate::session::refuse_foreign_tenant(&params, session) {
                drop(out); // refuse_tenant takes the lock itself
                return refuse_tenant(stdout, &id, &message, db_path, session, method);
            }
            let result = crate::prompts::prompts_get(k, session, &params);
            if let Some(id) = id {
                let frame = match result {
                    Ok(res) => json!({"jsonrpc":"2.0","id":id,"result":res}),
                    Err((code, message)) => err_frame(&id, code, &message),
                };
                write_frame(&mut *out, frame);
            }
        }
        // a notification gets no reply; a request (it has an id) to one is an unknown method
        m if m.starts_with("notifications/") && id.is_none() => {}
        _ => {
            // the method is the caller's text: audited bounded (audit_log), never repeated
            crate::audit::audit_log(
                db_path,
                &session.agent_id,
                method,
                "denied:unknown-method",
                "method not found",
            );
            if let Some(id) = id {
                write_frame(&mut *out, err_frame(&id, -32601, "method not found"));
            }
        }
    }
}
pub(crate) fn notification_subscribe(
    k: &Kernel,
    sub_ids: &mut HashSet<String>,
    stdout: &Arc<Mutex<impl Write + Send + 'static>>,
    params: &J,
    scope: &str,
) -> ToolResult {
    let id = params
        .get("id")
        .and_then(|x| x.as_str())
        .ok_or((-32602, "missing subscription id".to_string()))?
        .to_string();
    let filter = parse_event_filter(params)?;
    let key = format!("{scope}{id}");
    let rx = k
        .subscribe(key.clone(), filter)
        .map_err(|e| (-32603, e.to_string()))?;
    // Replay missed events before the subscription becomes live.
    let replayed = k.replay(&key).map_err(|e| (-32603, e.to_string()))?;
    {
        let mut out = stdout.lock().unwrap(); // justified: Mutex poison is unrecoverable
        for ke in &replayed {
            write_frame(
                &mut *out,
                json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/notify",
                    "params": {"id": id.clone(), "event": ke_json(ke)}
                }),
            );
        }
    }
    // Spawn a background thread that streams notifications immediately.
    let out = stdout.clone();
    let id_clone = id.clone();
    std::thread::spawn(move || {
        for ke in rx {
            let mut out = out.lock().unwrap(); // justified: Mutex poison is unrecoverable
            write_frame(
                &mut *out,
                json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/notify",
                    "params": {"id": id_clone.clone(), "event": ke_json(&ke)}
                }),
            );
        }
    });
    sub_ids.insert(key);
    Ok(json!({"subscribed": true, "replayed": replayed.len()}))
}
pub(crate) fn notification_unsubscribe(
    k: &Kernel,
    sub_ids: &mut HashSet<String>,
    params: &J,
    scope: &str,
) -> ToolResult {
    let id = params
        .get("id")
        .and_then(|x| x.as_str())
        .ok_or((-32602, "missing subscription id".to_string()))?;
    let key = format!("{scope}{id}");
    k.unsubscribe(&key).map_err(|e| (-32603, e.to_string()))?;
    sub_ids.remove(&key);
    Ok(json!({}))
}

/// AG-40: subscribe to a query's result set. The response carries the
/// current results; each change arrives as `notifications/koql/updated`.
/// The kernel-side core (live_query_stream) replays the durable backlog
/// and ack-advances, so re-subscribing with the same sub_id misses nothing.
pub(crate) fn koql_subscribe(
    k: &Kernel,
    sub_ids: &mut HashSet<String>,
    stdout: &Arc<Mutex<impl Write + Send + 'static>>,
    params: &J,
    scope: &str,
) -> ToolResult {
    let sub_id = params
        .get("sub_id")
        .and_then(|s| s.as_str())
        .ok_or((-32602, "missing sub_id".to_string()))?
        .to_string();
    let query = params
        .get("query")
        .and_then(|q| q.as_str())
        .ok_or((-32602, "missing query".to_string()))?;
    let subject = params
        .get("subject")
        .and_then(|s| s.as_str())
        .unwrap_or("query-user")
        .to_string();
    let caller = subject_of(params);
    let scoped = format!("{scope}{sub_id}");
    let ls = crate::tools::live_query::live_query_stream(
        k,
        &scoped,
        query,
        &subject,
        &caller.roles,
        caller.tenant.as_deref(),
    )
    .map_err(|e| (-32603, e))?;

    let out = stdout.clone();
    let sub_id_owned = sub_id.clone();
    std::thread::spawn(move || {
        for (seq, results) in ls.rx {
            let mut out = out.lock().unwrap(); // justified: Mutex poison is unrecoverable
            write_frame(
                &mut *out,
                json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/koql/updated",
                    "params": {"sub_id": sub_id_owned.clone(), "seq": seq, "results": results}
                }),
            );
        }
    });
    // Store the full kernel key (koql: prefix), like resources does, so
    // session teardown (HttpSession::close) unsubscribes it.
    sub_ids.insert(format!("koql:{scoped}"));
    Ok(json!({"subscribed": true, "sub_id": sub_id, "results": ls.results}))
}

pub(crate) fn koql_unsubscribe(
    k: &Kernel,
    sub_ids: &mut HashSet<String>,
    params: &J,
    scope: &str,
) -> ToolResult {
    let sub_id = params
        .get("sub_id")
        .and_then(|s| s.as_str())
        .ok_or((-32602, "missing sub_id".to_string()))?
        .to_string();
    k.unsubscribe(&format!("koql:{scope}{sub_id}"))
        .map_err(|e| (-32603, e.to_string()))?;
    sub_ids.remove(&format!("koql:{scope}{sub_id}"));
    Ok(json!({"unsubscribed": true, "sub_id": sub_id}))
}
pub(crate) fn notification_ack(k: &Kernel, params: &J, scope: &str) -> ToolResult {
    let id = params
        .get("id")
        .and_then(|x| x.as_str())
        .ok_or((-32602, "missing subscription id".to_string()))?;
    let seq = params
        .get("seq")
        .and_then(|x| x.as_u64())
        .ok_or((-32602, "missing seq".to_string()))?;
    k.ack(&format!("{scope}{id}"), seq)
        .map_err(|e| (-32603, e.to_string()))?;
    Ok(json!({}))
}
/// R68-F1: the kernel's subscription ids are one namespace. A network
/// session's ids are prefixed with its principal (agent and tenant,
/// length-delimited), so another principal can neither take over a stream
/// nor stop or ack it; the same principal still resumes its own durable
/// subscription from a new session. The local operator (stdio) is unscoped.
pub(crate) fn sub_scope(session: &McpSession) -> String {
    match session.trust_mode {
        TrustMode::Stdio => String::new(),
        TrustMode::Tcp => {
            let tenant = session.tenant.as_deref().unwrap_or("");
            format!(
                "tcp:{}:{}{}:{}:",
                session.agent_id.len(),
                session.agent_id,
                tenant.len(),
                tenant
            )
        }
    }
}

/// R68-F1: `notifications/*` streams and replays every write in the store
/// (koid, actor, note, audit hash), unfiltered by tenant or property policy.
/// Over the network only a platform admin (admin role, no tenant) may use it.
fn platform_stream(session: &McpSession, method: &str) -> Result<(), (i64, String)> {
    let admin = session.roles.iter().any(|r| r == "admin") && session.tenant.is_none();
    if session.trust_mode == TrustMode::Stdio || admin {
        return Ok(());
    }
    Err((
        -32001,
        format!(
            "{method} streams every write in the store: only a platform admin \
             (the admin role, no tenant) may use it over the network"
        ),
    ))
}

pub(crate) fn parse_event_filter(args: &J) -> Result<EventFilter, (i64, String)> {
    let koid = args
        .get("koid")
        .and_then(|x| x.as_str())
        .map(KOID::from_hex)
        .transpose()
        .map_err(|e| (-32602, format!("invalid koid: {}", e)))?;
    let kinds = args.get("kinds").and_then(|x| x.as_array()).map(|arr| {
        arr.iter()
            .filter_map(|x| x.as_str())
            .filter_map(parse_event_kind)
            .collect::<Vec<_>>()
    });
    Ok(EventFilter { koid, kinds })
}
pub(crate) fn parse_event_kind(s: &str) -> Option<EventKind> {
    match s {
        "created" => Some(EventKind::Created),
        "updated" => Some(EventKind::Updated),
        "forgotten" => Some(EventKind::Forgotten),
        "lifecycle_changed" => Some(EventKind::LifecycleChanged),
        "claim_asserted" => Some(EventKind::ClaimAsserted),
        "audit" => Some(EventKind::Audit),
        _ => None,
    }
}

/// A query's error frame: an unknown MATCH type is the caller's mistake (invalid params, with
/// its stable code), never INTERNAL; anything else keeps `code`.
fn query_err_frame(id: &J, code: i64, message: &str) -> J {
    if message.starts_with(crate::error_codes::UNKNOWN_CONCEPT) {
        crate::protocol::coded_err_frame(id, -32602, crate::error_codes::UNKNOWN_CONCEPT, message)
    } else {
        err_frame(id, code, message)
    }
}

#[cfg(test)]
mod sub_scope_tests {
    use super::*;

    fn tcp(agent: &str, tenant: Option<&str>) -> McpSession {
        McpSession {
            agent_id: agent.into(),
            tenant: tenant.map(String::from),
            trust_mode: TrustMode::Tcp,
            ..Default::default()
        }
    }

    /// Two different principals never share a kernel key, whatever ids they
    /// choose: the parts are length-delimited, so no agent, tenant or id can
    /// be crafted to read as another principal's.
    #[test]
    fn principals_never_share_a_subscription_key() {
        let crafted = [
            ("a", None, "tcp:1:b0::x"),
            ("a:1", None, "x"),
            ("a", Some(":1"), "x"),
            ("a1", None, ":x"),
            ("a", Some("1"), "x"),
            ("", Some("a"), "x"),
            ("a", Some(""), "x"),
        ];
        let mut seen = std::collections::HashMap::new();
        let mut check = |agent: &str, tenant: Option<&str>, id: &str| {
            let principal = (agent.to_string(), tenant.unwrap_or("").to_string());
            let key = format!("{}{id}", sub_scope(&tcp(agent, tenant)));
            if let Some((other, other_id)) =
                seen.insert(key.clone(), (principal.clone(), id.to_string()))
            {
                assert!(
                    other == principal && other_id == id,
                    "{key:?} is both {other:?}/{other_id:?} and {principal:?}/{id:?}"
                );
            }
        };
        for (a, t, id) in crafted {
            check(a, t, id);
        }
        // seeded: random short names over the delimiter alphabet
        let mut x: u64 = 0x5eed_68f1;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let alphabet = b"a1:t";
        let word = |n: &mut dyn FnMut() -> u64| -> String {
            let len = (n() % 4) as usize;
            (0..len)
                .map(|_| alphabet[(n() % 4) as usize] as char)
                .collect()
        };
        for _ in 0..5000 {
            let (a, t, id) = (word(&mut next), word(&mut next), word(&mut next));
            let tenant = if next() % 2 == 0 {
                None
            } else {
                Some(t.as_str())
            };
            check(&a, tenant, &id);
        }
        // the local operator is unscoped, as before
        assert_eq!(sub_scope(&McpSession::default()), "");
    }
}
