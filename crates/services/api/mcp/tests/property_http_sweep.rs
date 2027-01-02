//! A property rule holds on the live HTTP server: every route Studio and the
//! REST API serve is called over TCP by a signed-in reader a rule binds, and
//! no answer carries the hidden value. The route list is read from the
//! server's own source, so a route added later is swept or fails this test.
//! The one route not read is the `GET /mcp` event stream, held open until the
//! client leaves: it carries subscription events (documented as unmasked in
//! docs/PROPERTY-POLICIES.md) and the later chunks of a streamed query.

mod common;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value as J};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

const CANARY: &str = "SSN-CANARY-7f3a";
/// The tcp token the MCP-over-HTTP route signs in with: an admin in no tenant.
const MCP_TOKEN: &str = "sweep-tok";

/// Whether `out` carries the hidden value as text, hex or base64.
fn carries_canary(out: &str) -> bool {
    use base64::engine::general_purpose::{STANDARD, URL_SAFE};
    let hex: String = CANARY.bytes().map(|b| format!("{b:02x}")).collect();
    [
        CANARY.to_string(),
        STANDARD.encode(CANARY).trim_end_matches('=').to_string(),
        URL_SAFE.encode(CANARY).trim_end_matches('=').to_string(),
    ]
    .iter()
    .any(|form| out.contains(form.as_str()))
        || out.to_ascii_lowercase().contains(&hex)
}

/// A licensed multi-user server; the bootstrap admin signs in with "pw".
fn serve() -> common::Server {
    let (pk, blob) = common::sign("test", None, &["multi-user", "audit-export"]);
    let pk_b64 = URL_SAFE_NO_PAD.encode(&pk);
    let tag = format!("aikoql-propsweep-{}", std::process::id());
    let lic = std::env::temp_dir().join(format!("{tag}.lic"));
    std::fs::write(&lic, &blob).unwrap();
    common::register_temp_path(&lic);
    let db = std::env::temp_dir().join(format!("{tag}-db"));
    let _ = std::fs::remove_dir_all(&db);
    common::register_temp_path(&db);
    let log = std::env::temp_dir().join(format!("{tag}.log"));
    common::register_temp_path(&log);
    // Keep this authorization sweep independent of model warm-up on the host.
    let model_dir = db.join("no-embedding-models");
    let envs = [
        ("AIKOQL_MODEL_DIR", model_dir.to_str().unwrap()),
        ("AIKOQL_MODEL_AUTO_INSTALL", "0"),
        ("AIKOQL_LICENSE", lic.to_str().unwrap()),
        ("AIKOQL_LICENSE_PUBLIC_KEY", pk_b64.as_str()),
        ("AIKOQL_ADMIN_PASSWORD", "pw"),
    ];
    // the sweep resends a body without each argument a route refuses (AIKOQL-003): more calls than
    // the default 300 a minute
    let cfg = std::env::temp_dir().join(format!("{tag}.toml"));
    let key = std::env::temp_dir().join(format!("{tag}.key"));
    common::register_temp_path(&key);
    common::register_temp_path(&std::path::PathBuf::from(format!(
        "{}.store-dek",
        key.display()
    )));
    let key = serde_json::to_string(&key.to_string_lossy()).unwrap();
    std::fs::write(&cfg, format!(
        "[rate_limit]\nmax_calls_per_minute = 100000\n[encryption]\nenabled = true\nkey_path = {key}\npassphrase = \"fixture-passphrase\"\n[encryption.policies]\nPerson = [\"ssn\"]\n"
    )).unwrap();
    common::register_temp_path(&cfg);
    let tok = format!("{MCP_TOKEN}::admin");
    let srv = common::spawn_server(
        &db,
        &log,
        &envs,
        &["--tcp-token", &tok, "--config", cfg.to_str().unwrap()],
    );
    let health = common::wait_health(srv.port, Instant::now() + Duration::from_secs(60));
    assert!(health.contains(" 200 "), "health: {health}");
    srv
}

/// The argument a 400 INVALID_ARGUMENT refused, if `out` is one: named when declared, else the one
/// `sent` outside the "it takes" list.
fn refused_argument(out: &str, sent: &J) -> Option<String> {
    let msg = serde_json::from_str::<J>(out).ok()?["error"]
        .as_str()?
        .to_string();
    let rest = msg.strip_prefix("INVALID_ARGUMENT: ")?;
    // a declared argument of the wrong type or value is named
    if let Some((_, after)) = rest.split_once("argument '") {
        return after.split('\'').next().map(str::to_string);
    }
    // an undeclared one is not (it is the caller's text): the reply lists what the tool takes, and
    // the refused argument is one sent outside that list (identity arguments are always allowed)
    let takes = rest.split_once("(it takes: ")?.1.trim_end_matches(')');
    let takes: Vec<&str> = takes.split(", ").collect();
    sent.as_object()?
        .keys()
        .find(|k| {
            !takes.contains(&k.as_str()) && !["subject", "roles", "tenant"].contains(&k.as_str())
        })
        .cloned()
}

/// (status, body) of one request.
fn http(port: u16, method: &str, path: &str, body: &str) -> (u16, String) {
    let (st, _, b) = http_h(port, method, path, &[], body);
    (st, b)
}

/// (status, head, body) of one request with extra headers.
fn http_h(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, String, String) {
    let extra: String = headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect();
    let raw = common::http_req(
        port,
        &format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
    .unwrap();
    let status = raw
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    (status, head.to_string(), body.to_string())
}

fn with_token(path: &str, token: &str) -> String {
    let sep = if path.contains('?') { '&' } else { '?' };
    format!("{path}{sep}token={token}")
}

/// Every (method, route or route prefix) the server's source dispatches.
fn routes_in_source() -> BTreeSet<(String, String)> {
    // the text up to the next quote
    let quoted = |s: &str| s.split('"').next().unwrap_or("").to_string();
    let mut out = BTreeSet::new();
    let http = include_str!("../src/http.rs");
    for src in [include_str!("../src/api_rest.rs"), http] {
        for line in src.lines().map(str::trim) {
            for m in ["GET", "POST", "PUT", "DELETE"] {
                // ("GET", "/route") and ("GET", p) if p.starts_with("/prefix")
                for open in [
                    format!(r#"("{m}", ""#),
                    format!(r#"("{m}", p) if p.starts_with(""#),
                ] {
                    if let Some(rest) = line.strip_prefix(&open) {
                        out.insert((m.to_string(), quoted(rest)));
                    }
                }
            }
        }
    }
    // the root handler: "/route" [if method == "X"] => and _p if route.starts_with("/prefix") =>
    for line in http.lines().map(str::trim) {
        if !line.contains("=>") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("\"/") {
            let m = line
                .split(r#"if method == ""#)
                .nth(1)
                .map_or("GET".to_string(), quoted);
            out.insert((m, format!("/{}", quoted(rest))));
        } else if let Some(rest) = line.strip_prefix(r#"_p if route.starts_with(""#) {
            out.insert(("GET".to_string(), quoted(rest)));
        }
    }
    // routes the handler takes before its match: if route == "/x" || route.starts_with("/y")
    for line in http.lines().filter(|l| !l.contains("=>")) {
        for open in [r#"route == ""#, r#"route.starts_with(""#] {
            for rest in line.split(open).skip(1) {
                out.insert(("ANY".to_string(), quoted(rest)));
            }
        }
    }
    out
}

/// Routes whose call changes or removes what the sweep reads: called last.
const LAST: &[&str] = &[
    "/api/v1/forget",
    "/api/v1/restore",
    "/api/v1/documents/uncommit",
    "/api/v1/agent/memory-delete",
    "/api/users/",
    "/api/logout",
];

#[test]
fn no_live_http_route_serves_a_value_a_rule_hides() {
    let srv = serve();
    let port = srv.port;
    let (st, body) = http(
        port,
        "POST",
        "/api/login",
        r#"{"username":"admin","password":"pw"}"#,
    );
    assert_eq!(st, 200, "{body}");
    let token = serde_json::from_str::<J>(&body).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    // two people, the second knows the first; then a rule hides ssn from the admin role
    let remember = |props: J| {
        let (st, b) = http(
            port,
            "POST",
            &with_token("/api/v1/remember", &token),
            &json!({"type_name": "Person", "properties": props}).to_string(),
        );
        assert_eq!(st, 200, "{b}");
        serde_json::from_str::<J>(&b).unwrap()["data"]["koid"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let ann = remember(json!({"name": "Ann", "ssn": CANARY}));
    let _wide =
        remember(json!({"name": "Wide", "ssn": CANARY, "amount_minor": 9_007_199_254_740_992_i64}));
    let bea = remember(json!({"name": "Bea", "ssn": CANARY}));
    let (st, b) = http(
        port,
        "POST",
        &with_token("/api/v1/relate", &token),
        &json!({"from": bea, "to": ann, "rel_type": "knows"}).to_string(),
    );
    assert_eq!(st, 200, "{b}");
    // control: before the rule the value is served
    let (_, before) = http(
        port,
        "GET",
        &with_token(&format!("/api/v1/get/{ann}"), &token),
        "",
    );
    assert!(before.contains(CANARY), "control: {before}");
    // MCP over HTTP: a session signed in with an admin tcp token calls the read tools
    let mcp = |sid: Option<&str>, id: u64, method: &str, params: J| {
        let mut h = vec![("Authorization", format!("Bearer {MCP_TOKEN}"))];
        if let Some(s) = sid {
            h.push(("Mcp-Session-Id", s.to_string()));
        }
        let h: Vec<(&str, &str)> = h.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let rpc = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        http_h(port, "POST", "/mcp", &h, &rpc.to_string())
    };
    let (st, head, out) = mcp(
        None,
        1,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {},
               "clientInfo": {"name": "sweep", "version": "0"}}),
    );
    assert_eq!(st, 200, "initialize: {out}");
    let sid = head
        .lines()
        .find_map(|l| {
            l.split_once(':')
                .filter(|(k, _)| k.eq_ignore_ascii_case("mcp-session-id"))
        })
        .map(|(_, v)| v.trim().to_string())
        .expect("a session id");
    let (st, _, saved) = mcp(
        Some(&sid),
        901,
        "tools/call",
        json!({"name":"observe","arguments":{"type_name":"Person",
            "properties":{"body":"Evidence report is publicly visible.","workstream":"mask-sweep","ssn":CANARY},
            "evidence":[{"source_artifact":"approved-source","method":"human_provided"}]}}),
    );
    let saved: J = serde_json::from_str(&saved).unwrap();
    assert_eq!(st, 200);
    assert_ne!(saved["result"]["isError"], true, "{saved}");
    let (st, b) = http(
        port,
        "POST",
        &with_token("/api/v1/deploy-policy", &token),
        &json!({"name": "hide-ssn", "effect": "deny", "principal": "admin", "action": "read",
                "resource_type": "Person", "properties": ["ssn"]})
        .to_string(),
    );
    assert_eq!(st, 200, "{b}");
    let policy = serde_json::from_str::<J>(&b).unwrap()["data"]["koid"]
        .as_str()
        .expect("the policy's koid")
        .to_string();

    let q = "MATCH%20Person%20RETURN%20*";
    let base = json!({
        "koid": ann, "start": ann, "from": bea, "to": ann, "rel_type": "knows", "depth": 2,
        "query": "Ann", "text": "Ann", "type_name": "Person", "k": 10, "limit": 50,
        "question": "What is Ann's ssn?", "message": "What is Ann's ssn?", "task": "Ann",
        "context": "Ann", "framework": "gdpr", "requirement": "Ann", "component": "Ann",
        "decision": "Ann", "rules": [], "facts": [], "goal": "Ann", "name": "Ann",
    });
    // the arguments a route reads under another meaning than the shared body's
    let body_for = |route: &str| {
        let mut b = base.clone();
        let extra = match route {
            "/api/v1/aikoql" => json!({"query": "MATCH Person RETURN *"}),
            "/api/v1/evolve" => json!({"to": "active"}),
            "/api/v1/verify" => json!({"action": "read"}),
            "/api/v1/evaluate-policies" => {
                json!({"principal": "admin", "action": "read", "resource_type": "Person"})
            }
            "/api/v1/eval/contradictions" => json!({"property": "ssn"}),
            _ => json!({}),
        };
        for (k, v) in extra.as_object().unwrap() {
            b[k] = v.clone();
        }
        b.to_string()
    };
    // (method, concrete path, the source route it calls)
    let mut calls: Vec<(String, String, String)> = Vec::new();
    for (method, route) in routes_in_source() {
        let paths: Vec<String> = match route.as_str() {
            "/api/v1/graph" | "/api/graph" => vec![
                format!("{route}?koid={bea}&detail=1"),
                format!("{route}?koid={ann}"),
                format!("{route}?type=Person"),
                route.clone(),
            ],
            "/api/v1/evidence/" => vec![format!("{route}gdpr"), format!("{route}hipaa")],
            "/api/v1/explain/" | "/api/v1/get/" | "/api/v1/trace/" => {
                vec![format!("{route}{ann}"), format!("{route}{bea}")]
            }
            "/api/v1/documents/" => vec![format!("{route}{ann}/status")],
            "/api/v1/documents/objects" => vec![format!("{route}?koid={ann}")],
            "/api/v1/prove" => vec![format!("{route}?koid={ann}"), format!("{route}?koid={bea}")],
            "/api/v1/audit" => vec![
                route.clone(),
                format!("{route}?koid={ann}"),
                format!("{route}?koid={bea}"),
            ],
            "/api/explain" | "/api/aikoql" => vec![format!("{route}?query={q}")],
            "/api/users/" => vec![format!("{route}admin/roles")],
            "/" => vec!["/".to_string(), "/studio".to_string()],
            "/oauth/" => vec![format!("{route}authorize")],
            "/api/v1/" => vec![format!("{route}no-such-route")],
            r if r.ends_with('/') => vec![format!("{route}{ann}")],
            _ => vec![route.clone()],
        };
        for p in paths {
            calls.push((method.clone(), p, route.clone()));
        }
    }
    // reads first; then the routes that change or remove what is read, signing out last
    calls.sort_by_key(|(_, _, r)| {
        LAST.iter()
            .position(|l| r.starts_with(l))
            .map_or(0, |i| i + 1)
    });

    let mut reached = BTreeSet::new();
    let mut leaks = Vec::new();
    let mut jobs = Vec::new();

    // MCP over HTTP: a session signed in with an admin tcp token calls the read tools
    let mcp = |sid: Option<&str>, id: u64, method: &str, params: J| {
        let mut h = vec![("Authorization", format!("Bearer {MCP_TOKEN}"))];
        if let Some(s) = sid {
            h.push(("Mcp-Session-Id", s.to_string()));
        }
        let h: Vec<(&str, &str)> = h.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let rpc = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        http_h(port, "POST", "/mcp", &h, &rpc.to_string())
    };
    let (st, head, out) = mcp(
        None,
        1,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {},
               "clientInfo": {"name": "sweep", "version": "0"}}),
    );
    assert_eq!(st, 200, "initialize: {out}");
    let sid = head
        .lines()
        .find_map(|l| {
            l.split_once(':')
                .filter(|(k, _)| k.eq_ignore_ascii_case("mcp-session-id"))
        })
        .map(|(_, v)| v.trim().to_string())
        .expect("a session id");
    let (st, _, out) = mcp(
        Some(&sid),
        901,
        "tools/call",
        json!({"name": "aikoql", "arguments": {
            "query": "MATCH Person RETURN *", "output_format": "toon", "tenant": "foreign"
        }}),
    );
    let denied: J = serde_json::from_str(&out).unwrap();
    assert_eq!(st, 200);
    assert_eq!(denied["error"]["data"]["code"], "ACCESS_DENIED", "{denied}");
    assert!(denied.get("result").is_none());
    let read = |id, encoding| {
        let (st, _, body) = mcp(
            Some(&sid),
            id,
            "tools/call",
            json!({
                "name": "aikoql", "arguments": {
                    "query": "MATCH Person WHERE name == \"Wide\" RETURN *", "output_format": encoding
                }
            }),
        );
        assert_eq!(st, 200);
        assert!(!carries_canary(&body), "{body}");
        let result = serde_json::from_str::<J>(&body).unwrap()["result"].clone();
        assert_eq!(result["isError"], false, "{body}");
        result
    };
    let ordinary = read(903, "json");
    let fallback = read(904, "toon");
    let metadata = &fallback["structuredContent"];
    assert_eq!(metadata["output_format"], "json");
    assert_eq!(metadata["fallback_reason"], "fidelity");
    let fence = &metadata["fence"];
    let text = fallback["content"][0]["text"].as_str().unwrap();
    let payload = text
        .strip_prefix(&format!("{} ", fence["open"].as_str().unwrap()))
        .unwrap()
        .strip_suffix(&format!(" {}", fence["close"].as_str().unwrap()))
        .unwrap();
    assert_eq!(payload, ordinary["content"][0]["text"].as_str().unwrap());
    let ordinary: J = serde_json::from_str(payload).unwrap();
    assert_eq!(ordinary["results"].as_array().unwrap().len(), 1);
    assert_eq!(
        ordinary["results"][0]["properties"]["amount_minor"],
        json!(9_007_199_254_740_992_i64)
    );
    assert_ne!(ordinary["results"][0]["properties"]["ssn"], CANARY);
    for (index, format) in ["compact", "handoff", "auto"].into_iter().enumerate() {
        let (st, _, wire) = mcp(
            Some(&sid),
            910 + index as u64,
            "tools/call",
            json!({
                "name":"recall","arguments":{"query":"Evidence report","workstream":"mask-sweep",
                    "excerpt_policy":"evidence","format":format,"fusion":"text","max_tokens":768,
                    "wait_for_freshness_ms":5000}
            }),
        );
        assert_eq!(st, 200);
        assert!(!carries_canary(&wire));
        let wire: J = serde_json::from_str(&wire).unwrap();
        let data = &wire["result"]["structuredContent"];
        assert_eq!(data["items"].as_array().unwrap().len(), 1);
        assert!(data["citations"]
            .as_str()
            .unwrap()
            .contains("approved-source"));
        assert!(data.to_string().contains("publicly visible"));
    }
    // free text the kernel keeps in extensions: a reason and an evidence location
    let (st, _, out) = mcp(
        Some(&sid),
        900,
        "tools/call",
        json!({"name": "invalidate", "arguments": {"koid": bea, "reason": format!("why {CANARY}"),
               "note": format!("note {CANARY}"),
               "evidence": [{"source_artifact": "src/hr.rs", "method": "agent_analysis",
                             "location": format!("line {CANARY}")}]}}),
    );
    assert!(
        st == 200 && !out.contains("\"isError\":true"),
        "invalidate: {out}"
    );
    for (i, (tool, args)) in [
        ("get", json!({"koid": ann})),
        ("get", json!({"koid": bea})),
        ("trace", json!({"koid": bea})),
        ("explain", json!({"koid": bea})),
        ("provenance", json!({"koid": bea})),
        ("prove", json!({"koid": bea})),
        ("audit_report", json!({})),
        ("aikoql", json!({"query": "MATCH Person RETURN *"})),
        (
            "aikoql",
            json!({"query": "MATCH Person WHERE name == \"Ann\" RETURN *", "output_format": "toon"}),
        ),
        ("recall", json!({"query": "Ann"})),
        ("find_similar", json!({"text": "Ann"})),
        ("traverse", json!({"koid": ann, "depth": 2})),
        ("explain", json!({"koid": ann})),
        ("prove", json!({"koid": ann})),
        ("memory_search", json!({"query": "Ann"})),
    ]
    .into_iter()
    .enumerate()
    {
        let toon = args["output_format"] == "toon";
        let params = json!({"name": tool, "arguments": args});
        let (st, _, out) = mcp(Some(&sid), i as u64 + 2, "tools/call", params);
        if carries_canary(&out) {
            leaks.push(format!(
                "POST /mcp {tool} -> {st}: {}",
                &out[..out.len().min(400)]
            ));
        }
        // each call answered, without a tool error, with what the reader may see
        let j: J = serde_json::from_str(&out).unwrap_or(J::Null);
        assert!(
            st == 200 && j["result"].is_object() && j["result"]["isError"] != json!(true),
            "MCP {tool} did not answer: {st} {out}"
        );
        if toon {
            assert_eq!(
                j["result"]["structuredContent"]["output_format"], "toon",
                "{out}"
            );
            let metadata = &j["result"]["structuredContent"]["fence"];
            let text = j["result"]["content"][0]["text"].as_str().unwrap();
            let text = text
                .strip_prefix(metadata["open"].as_str().unwrap())
                .unwrap()
                .strip_suffix(metadata["close"].as_str().unwrap())
                .unwrap()
                .trim();
            let decoded: J = toon_format::decode_strict(text).unwrap();
            assert!(decoded["results"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()));
            assert!(!carries_canary(&decoded.to_string()));
        }
        if tool != "memory_search" {
            // memory_search reads agent memories, not these rows
            assert!(
                out.contains("Ann") || out.contains(&ann) || out.contains(&bea),
                "MCP {tool} reached no visible data: {out}"
            );
        }
        reached.insert("/mcp".to_string());
    }

    let mut call = |method: &str, path: &str, route: &str, req_body: &str| {
        let (st, out) = http(port, method, &with_token(path, &token), req_body);
        if carries_canary(&out) {
            leaks.push(format!(
                "{method} {path} -> {st}: {}",
                &out[..out.len().min(400)]
            ));
        }
        if std::env::var("SWEEP_DEBUG").is_ok() {
            let head: String = out.chars().take(160).collect();
            eprintln!("SWEEP {st} {method} {path} {}", head.replace('\n', " "));
        }
        if st == 200 && (out.contains("Ann") || out.contains(&ann) || out.contains(&bea)) {
            reached.insert(route.to_string());
        }
        out
    };
    for (method, path, route) in &calls {
        if route == "/mcp" {
            continue; // swept above, in its own session
        }
        // a route the handler takes before its match answers any method: GET it
        let method = if method == "ANY" {
            "GET"
        } else {
            method.as_str()
        };
        if LAST.iter().any(|l| route.starts_with(l)) {
            // the jobs the sweep started answer before anything is removed
            for id in std::mem::take(&mut jobs) {
                let b = json!({"job_id": id}).to_string();
                let deadline = Instant::now() + Duration::from_secs(60);
                while call("POST", "/api/v1/job-status", "/api/v1/job-status", &b)
                    .contains("\"running\"")
                {
                    assert!(Instant::now() < deadline, "job {id} never finished");
                    std::thread::sleep(Duration::from_millis(200));
                }
                call("POST", "/api/v1/approve-job", "/api/v1/approve-job", &b);
            }
        }
        let mut req_body = if method == "GET" {
            String::new()
        } else {
            body_for(route)
        };
        let mut out = call(method, path, route, &req_body);
        // AIKOQL-003: the shared body carries arguments a route's tool does not declare; drop
        // the one refused and send again
        while let Some(arg) =
            refused_argument(&out, &serde_json::from_str(&req_body).unwrap_or(J::Null))
        {
            let mut b: J = serde_json::from_str(&req_body).unwrap();
            assert!(
                b.as_object_mut().unwrap().remove(&arg).is_some(),
                "{method} {path} refused '{arg}', which the sweep did not send: {out}"
            );
            req_body = b.to_string();
            out = call(method, path, route, &req_body);
        }
        if let Some(id) = serde_json::from_str::<J>(&out)
            .ok()
            .and_then(|j| j["data"]["job_id"].as_u64())
        {
            jobs.push(id);
        }
    }
    assert!(
        leaks.is_empty(),
        "hidden value served:\n{}",
        leaks.join("\n")
    );

    // the sweep reached the data: these routes answered with what the reader may see
    for r in [
        "/api/v1/get/",
        "/api/v1/graph",
        "/api/graph",
        "/api/aikoql",
        "/api/v1/aikoql",
        "/api/v1/traverse",
        "/api/v1/find-similar",
        "/api/v1/explain",
        "/api/v1/prove",
        "/api/v1/job-status",
        "/mcp",
    ] {
        assert!(
            reached.contains(r),
            "{r} never served the visible data; reached: {reached:?}"
        );
    }
    // every route the source dispatches was called
    let called: BTreeSet<_> = calls
        .iter()
        .map(|(m, _, r)| (m.clone(), r.clone()))
        .collect();
    assert_eq!(called, routes_in_source());

    // the sweep's own writes kept the hidden value: a clean pass is not an empty store
    let (st, body) = http(
        port,
        "POST",
        "/api/login",
        r#"{"username":"admin","password":"pw"}"#,
    );
    assert_eq!(st, 200, "{body}");
    let token = serde_json::from_str::<J>(&body).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let (st, b) = http(
        port,
        "POST",
        &with_token("/api/v1/forget", &token),
        &json!({"koid": policy}).to_string(),
    );
    assert_eq!(st, 200, "forget the rule: {b}");
    let (_, after) = http(
        port,
        "GET",
        &with_token(&format!("/api/v1/get/{bea}"), &token),
        "",
    );
    assert!(
        after.contains(CANARY),
        "the hidden value is still stored: {after}"
    );
    assert!(
        called.len() > 90,
        "the route list parsed too few routes: {}",
        called.len()
    );
}
