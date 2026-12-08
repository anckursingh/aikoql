//! REST calls name their tenant, in the body or as `?tenant=` on a GET, and the server checks
//! it against the signed-in user: an admin may name any tenant, anyone else only the tenants an
//! admin gave them. A tenant they may not use is a 403 on every route, and nothing another
//! tenant holds reaches them through any route.

mod common;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value as J};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

/// The tenant the user is never given, and the marks of what it holds.
const HIDDEN: &str = "zq-hidden";
const MARKS: &[&str] = &["zqhidden", "ZqHidden", HIDDEN];

/// A licensed multi-user server: the bootstrap admin (password "pw") and a config-file login
/// `vera` (password "vera-pw"), whose roles and tenants come from the user store.
fn serve(tag: &str) -> common::Server {
    let (pk, blob) = common::sign("acme-corp", None, &["multi-user"]);
    let pk_b64 = URL_SAFE_NO_PAD.encode(&pk);
    let dir = |what: &str| {
        let p = std::env::temp_dir().join(format!(
            "aikoql-rest-tenants-{tag}-{what}-{}",
            std::process::id()
        ));
        common::register_temp_path(&p);
        p
    };
    let lic = dir("lic");
    std::fs::write(&lic, &blob).unwrap();
    let db = dir("db");
    let _ = std::fs::remove_dir_all(&db);
    let hash = {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_aikoql"))
            .args(["hash-password", "vera-pw"])
            .output()
            .expect("hash-password");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert!(hash.starts_with("$argon2"), "hash-password: {hash:?}");
    let cfg = dir("cfg");
    std::fs::write(
        &cfg,
        format!("[auth]\nusers = [{{ username = \"vera\", hash = \"{hash}\", roles = [\"viewer\"] }}]\n\n\
             # the route sweep makes several hundred calls on one token\n\
             [rate_limit]\nenabled = false\n"),
    )
    .unwrap();
    let envs = [
        ("AIKOQL_LICENSE", lic.to_str().unwrap()),
        ("AIKOQL_LICENSE_PUBLIC_KEY", pk_b64.as_str()),
        ("AIKOQL_ADMIN_PASSWORD", "pw"),
    ];
    let srv = common::spawn_server(
        &db,
        &dir("log"),
        &envs,
        &["--config", cfg.to_str().unwrap()],
    );
    let health = common::wait_health(srv.port, Instant::now() + Duration::from_secs(60));
    assert!(health.contains(" 200 "), "health: {health}");
    srv
}

struct Resp {
    status: u16,
    body: String,
}

fn http(port: u16, method: &str, path: &str, token: &str, body: &str) -> Resp {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).unwrap();
    let raw = String::from_utf8_lossy(&out);
    let status = raw
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = raw
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    Resp { status, body }
}

fn login(port: u16, user: &str, password: &str) -> String {
    let r = http(
        port,
        "POST",
        "/api/login",
        "",
        &json!({"username": user, "password": password}).to_string(),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    serde_json::from_str::<J>(&r.body).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Every `(method, path)` the REST router matches, read from its source, as the router's own
/// session test reads it. A prefix route gets a sample path under its prefix.
fn every_route() -> Vec<(String, String)> {
    let src = include_str!("../src/api_rest.rs");
    let body = &src[src.find("fn route_inner(").unwrap()..src.find("fn check_auth(").unwrap()];
    let mut out = Vec::new();
    for line in body.lines().map(str::trim) {
        let Some(rest) = line.strip_prefix("(\"") else {
            continue;
        };
        let Some((method, rest)) = rest.split_once("\", ") else {
            continue;
        };
        let path = if let Some(p) = rest.strip_prefix('"') {
            p.split('"').next().unwrap().to_string()
        } else if let Some(i) = rest.find("starts_with(\"") {
            let prefix = rest[i + 13..].split('"').next().unwrap();
            let mut p = format!("{}{}", prefix, if prefix.ends_with('/') { "x" } else { "" });
            if rest.contains("ends_with(\"/status\")") {
                p.push_str("/status");
            }
            p
        } else {
            continue;
        };
        if path.starts_with("/api/v1/") {
            out.push((method.to_string(), path));
        }
    }
    assert!(out.len() > 90, "the route table was not read");
    out
}

/// One call naming `tenant` (or none) the way its method carries arguments.
fn call(port: u16, token: &str, method: &str, path: &str, tenant: Option<&J>) -> Resp {
    match (method, tenant) {
        ("GET", Some(t)) => {
            let t = t.as_str().expect("a GET names a text tenant");
            http(port, method, &format!("{path}?tenant={t}"), token, "")
        }
        ("GET", None) => http(port, method, path, token, ""),
        (_, Some(t)) => http(
            port,
            method,
            path,
            token,
            &json!({ "tenant": t }).to_string(),
        ),
        (_, None) => http(port, method, path, token, "{}"),
    }
}

#[test]
fn a_user_reaches_only_the_tenants_they_were_given() {
    let srv = serve("gate");
    let port = srv.port;
    let admin = login(port, "admin", "pw");
    let token = admin.clone();
    // what the hidden tenant holds, and what the user's own tenant holds
    for (tenant, class, mark) in [
        (HIDDEN, "ZqHiddenClass", "zqhidden-note"),
        ("acme", "AcmeClass", "acme-note"),
    ] {
        let r = http(
            port,
            "POST",
            "/api/v1/ontology",
            &token,
            &json!({"tenant": tenant, "definition": {
                "namespace": tenant, "version": "1.0", "classes": [{"name": class}],
                "relationships": [], "mappings": []}})
            .to_string(),
        );
        assert_eq!(r.status, 200, "{}", r.body);
        let r = http(
            port,
            "POST",
            "/api/v1/remember",
            &token,
            &json!({"tenant": tenant, "type_name": "Note",
                    "properties": {format!("{}_key", mark.replace('-', "_")): mark, "body": mark}})
            .to_string(),
        );
        assert_eq!(r.status, 200, "{}", r.body);
    }
    // an admin may name any tenant
    let r = http(
        port,
        "GET",
        &format!("/api/v1/ontology?tenant={HIDDEN}"),
        &token,
        "",
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.contains("ZqHiddenClass"), "{}", r.body);
    // and is offered every tenant the data holds
    let r = http(port, "GET", "/api/v1/tenants", &token, "");
    assert_eq!(r.status, 200, "{}", r.body);
    let j: J = serde_json::from_str(&r.body).unwrap();
    assert_eq!(j["data"]["tenants"], json!(["acme", HIDDEN]), "{}", r.body);
    // the admin gives vera one tenant; she signs in with her own password
    let r = http(
        port,
        "POST",
        &format!("/api/users?token={admin}"),
        "",
        r#"{"sub":"vera","roles":["viewer"],"tenants":["acme"]}"#,
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let token = login(port, "vera", "vera-pw");

    // the reported hole: another tenant's ontology, by naming it
    let r = http(
        port,
        "GET",
        &format!("/api/v1/ontology?tenant={HIDDEN}"),
        &token,
        "",
    );
    assert_eq!(r.status, 403, "{}", r.body);
    let r = http(
        port,
        "POST",
        "/api/v1/ontology/validate",
        &token,
        &json!({ "tenant": HIDDEN }).to_string(),
    );
    assert_eq!(r.status, 403, "{}", r.body);
    // their own tenant and the global scope still serve
    let r = http(port, "GET", "/api/v1/ontology?tenant=acme", &token, "");
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.contains("AcmeClass"), "{}", r.body);
    assert_eq!(
        http(port, "GET", "/api/v1/ontology", &token, "").status,
        200
    );
    // a tenant that is not text is refused; null is no tenant
    let r = http(
        port,
        "POST",
        "/api/v1/ontology/validate",
        &token,
        r#"{"tenant":5}"#,
    );
    assert_eq!(r.status, 400, "{}", r.body);
    let r = http(
        port,
        "POST",
        "/api/v1/ontology/validate",
        &token,
        r#"{"tenant":null}"#,
    );
    assert_ne!(r.status, 403, "{}", r.body);
    // names are compared exactly, and an encoded name is the name it decodes to
    for path in [
        "/api/v1/ontology?tenant=ACME".to_string(),
        "/api/v1/ontology?tenant=zq%2Dhidden".to_string(),
    ] {
        let r = http(port, "GET", &path, &token, "");
        assert_eq!(r.status, 403, "{path}: {}", r.body);
    }
    // a call that names two tenants is refused rather than read one way here and another there
    for path in [
        format!("/api/v1/ontology?tenant=acme&tenant={HIDDEN}"),
        format!("/api/graph?tenant=acme&tenant={HIDDEN}"),
    ] {
        let r = http(port, "GET", &path, &token, "");
        assert_eq!(r.status, 400, "{path}: {}", r.body);
    }
    // the user is offered only their own tenants
    let r = http(port, "GET", "/api/v1/tenants", &token, "");
    assert_eq!(r.status, 200, "{}", r.body);
    let j: J = serde_json::from_str(&r.body).unwrap();
    assert_eq!(j["data"]["tenants"], json!(["acme"]), "{}", r.body);
    // the console's older read routes check the tenant the same way
    for path in [
        format!("/api/aikoql?query=MATCH%20Note%20RETURN%20*&tenant={HIDDEN}"),
        format!("/api/graph?tenant={HIDDEN}"),
        format!("/api/schema?tenant={HIDDEN}"),
        format!("/api/explain?query=MATCH%20Note%20RETURN%20*&tenant={HIDDEN}"),
    ] {
        let r = http(port, "GET", &path, &token, "");
        assert_eq!(r.status, 403, "{path}: {}", r.body);
    }
    for path in [
        "/api/aikoql?query=MATCH%20Note%20RETURN%20*&tenant=acme",
        "/api/aikoql?query=MATCH%20Note%20RETURN%20*",
        "/api/graph?tenant=acme",
        "/api/graph",
        "/api/schema",
    ] {
        let r = http(port, "GET", path, &token, "");
        assert_eq!(r.status, 200, "{path}: {}", r.body);
        assert!(
            !MARKS.iter().any(|m| r.body.contains(m)),
            "{path}: {}",
            r.body
        );
    }

    let mut open = Vec::new();
    let mut leaks = Vec::new();
    for (method, path) in every_route() {
        // every route refuses the hidden tenant, and says nothing else
        let r = call(port, &token, &method, &path, Some(&json!(HIDDEN)));
        if r.status != 403 {
            open.push(format!("{method} {path} -> {} {}", r.status, r.body));
        }
        // and no route shows what it holds, under the user's tenant or none
        for t in [Some(json!("acme")), None] {
            let r = call(port, &token, &method, &path, t.as_ref());
            assert_ne!(r.status, 429, "a throttled reply would hide a leak");
            if let Some(m) = MARKS.iter().find(|m| r.body.contains(*m)) {
                leaks.push(format!(
                    "{method} {path} tenant={t:?} shows {m}: {}",
                    r.body
                ));
            }
        }
    }
    assert!(
        open.is_empty(),
        "served the hidden tenant:\n{}",
        open.join("\n")
    );
    assert!(
        leaks.is_empty(),
        "showed the hidden tenant:\n{}",
        leaks.join("\n")
    );

    // tenants are read on every call: taken away, the same token loses the tenant at once
    let r = http(
        port,
        "PUT",
        &format!("/api/users/vera/tenants?token={admin}"),
        "",
        r#"{"tenants":[]}"#,
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let r = http(port, "GET", "/api/v1/ontology?tenant=acme", &token, "");
    assert_eq!(r.status, 403, "{}", r.body);
    // and made an admin, the same token may name any tenant
    let r = http(
        port,
        "PUT",
        &format!("/api/users/vera/roles?token={admin}"),
        "",
        r#"{"roles":["admin"]}"#,
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let r = http(
        port,
        "GET",
        &format!("/api/v1/ontology?tenant={HIDDEN}"),
        &token,
        "",
    );
    assert_eq!(r.status, 200, "{}", r.body);
}
