//! A property rule holds on the live HTTP server: every route Studio and the
//! REST API serve is called over TCP by a signed-in reader a rule binds, and
//! no answer carries the hidden value. The route list is read from the
//! server's own source, so a route added later is swept or fails this test.

mod common;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value as J};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

const CANARY: &str = "SSN-CANARY-7f3a";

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
    let envs = [
        ("AIKOQL_LICENSE", lic.to_str().unwrap()),
        ("AIKOQL_LICENSE_PUBLIC_KEY", pk_b64.as_str()),
        ("AIKOQL_ADMIN_PASSWORD", "pw"),
    ];
    let srv = common::spawn_server(&db, &log, &envs, &[]);
    let health = common::wait_health(srv.port, Instant::now() + Duration::from_secs(60));
    assert!(health.contains(" 200 "), "health: {health}");
    srv
}

/// (status, body) of one request.
fn http(port: u16, method: &str, path: &str, body: &str) -> (u16, String) {
    let raw = common::http_req(
        port,
        &format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
    .unwrap();
    let status = raw
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = raw
        .split_once("\r\n\r\n")
        .map_or("", |(_, b)| b)
        .to_string();
    (status, body)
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
    let (st, b) = http(
        port,
        "POST",
        &with_token("/api/v1/deploy-policy", &token),
        &json!({"name": "hide-ssn", "effect": "deny", "principal": "admin", "action": "read",
                "resource_type": "Person", "properties": ["ssn"]})
        .to_string(),
    );
    assert_eq!(st, 200, "{b}");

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
            "/api/v1/prove" => vec![format!("{route}?koid={ann}")],
            "/api/v1/audit" => vec![route.clone(), format!("{route}?koid={ann}")],
            "/api/explain" | "/api/aikoql" => vec![format!("{route}?query={q}")],
            "/api/users/" => vec![format!("{route}admin/roles")],
            "/" => vec!["/".to_string(), "/studio".to_string()],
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
    let mut call = |method: &str, path: &str, route: &str, req_body: &str| {
        let (st, out) = http(port, method, &with_token(path, &token), req_body);
        if out.contains(CANARY) {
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
        let req_body = if method == "GET" {
            String::new()
        } else {
            body_for(route)
        };
        let out = call(method, path, route, &req_body);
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
    assert!(
        called.len() > 90,
        "the route list parsed too few routes: {}",
        called.len()
    );
}
