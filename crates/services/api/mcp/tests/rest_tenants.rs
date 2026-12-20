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

include!("common/routes.rs");

/// One call naming `tenant` (or none) the way its method carries arguments. A read gets real
/// arguments: the query, text and object it names reach the canaries, and carry no mark.
fn call(port: u16, token: &str, method: &str, path: &str, tenant: Option<&J>, koid: &str) -> Resp {
    let path = match path.strip_suffix("/x") {
        Some(p) => format!("{p}/{koid}"),
        None => path.replace("/x/", &format!("/{koid}/")),
    };
    let path = path.as_str();
    let mut body = json!({"query": "MATCH Canary RETURN *", "text": "note", "koid": koid,
                          "k": 50, "limit": 50});
    match (method, tenant) {
        ("GET", Some(t)) => {
            let t = t.as_str().expect("a GET names a text tenant");
            http(port, method, &format!("{path}?tenant={t}"), token, "")
        }
        ("GET", None) => http(port, method, path, token, ""),
        (_, t) => {
            if let Some(t) = t {
                body["tenant"] = t.clone();
            }
            let mut r = http(port, method, path, token, &body.to_string());
            // AIKOQL-003: a route's tool refuses an argument it does not declare; drop it and resend
            while let Some(arg) = refused_argument(&r.body, &body) {
                assert!(
                    body.as_object_mut().unwrap().remove(&arg).is_some(),
                    "{method} {path} refused '{arg}', which was not sent: {}",
                    r.body
                );
                r = http(port, method, path, token, &body.to_string());
            }
            r
        }
    }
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

fn aikoql(port: u16, token: &str, tenant: Option<&str>) -> Resp {
    let mut body = json!({"query": "MATCH Canary RETURN *"});
    if let Some(t) = tenant {
        body["tenant"] = json!(t);
    }
    http(port, "POST", "/api/v1/aikoql", token, &body.to_string())
}

fn shows_hidden(r: &Resp) -> bool {
    MARKS.iter().any(|m| r.body.contains(m))
}

#[test]
fn a_user_reaches_only_the_tenants_they_were_given() {
    let srv = serve("gate");
    let port = srv.port;
    let admin = login(port, "admin", "pw");
    let token = admin.clone();
    let mut hidden_koid = String::new();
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
            // shared: anyone may read it, so only the tenant check stands between vera and it
            &json!({"tenant": tenant, "type_name": "Canary", "visibility": "shared",
                    "properties": {format!("{}_key", mark.replace('-', "_")): mark, "body": mark}})
            .to_string(),
        );
        assert_eq!(r.status, 200, "{}", r.body);
        if tenant == HIDDEN {
            let j: J = serde_json::from_str(&r.body).unwrap();
            hidden_koid = j["data"]["koid"].as_str().expect("koid").to_string();
        }
    }
    // the hidden tenant's governance records carry marks too: a certification and its reasons
    let r = http(
        port,
        "POST",
        "/api/v1/ontology/certify",
        &token,
        &json!({"tenant": HIDDEN, "section": "classes", "element": "ZqHiddenClass",
                "kind": "certify", "level": "gold", "valid_for_days": 30,
                "rationale": "zqhidden-why"})
        .to_string(),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let r = http(
        port,
        "POST",
        "/api/v1/ontology/history",
        &token,
        &json!({ "tenant": HIDDEN }).to_string(),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.contains("\"publish\""), "{}", r.body);
    // a type only the hidden tenant has: its name is a mark too
    let r = http(
        port,
        "POST",
        "/api/v1/remember",
        &token,
        &json!({"tenant": HIDDEN, "type_name": "ZqHiddenNote", "visibility": "shared",
                "properties": {"body": "x"}})
        .to_string(),
    );
    assert_eq!(r.status, 200, "{}", r.body);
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
    // and is shown the per-type breakdown, which counts every tenant's types
    let r = http(port, "GET", "/api/v1/metrics-info", &token, "");
    assert!(r.body.contains("ZqHiddenNote"), "{}", r.body);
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
    let r = http(
        port,
        "POST",
        "/api/v1/ontology/history",
        &token,
        &json!({ "tenant": "acme" }).to_string(),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let j: J = serde_json::from_str(&r.body).unwrap();
    assert_eq!(j["data"]["versions"][0]["version"], 1, "{}", r.body);
    let r = http(
        port,
        "POST",
        "/api/v1/ontology/certification",
        &token,
        &json!({ "tenant": HIDDEN }).to_string(),
    );
    assert_eq!(r.status, 403, "{}", r.body);
    let r = http(port, "GET", "/api/v1/ontology?tenant=acme", &token, "");
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.contains("AcmeClass"), "{}", r.body);
    assert_eq!(
        http(port, "GET", "/api/v1/ontology", &token, "").status,
        403
    );
    // a tenant that is not text is refused; null is no tenant (refused for TenantAccess::Only)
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
    assert_eq!(r.status, 403, "{}", r.body);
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
    // she reads her own tenant's canary, and only under it: the sweep below is not vacuous
    let r = aikoql(port, &token, Some("acme"));
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.contains("acme-note"), "{}", r.body);
    assert!(!shows_hidden(&r), "{}", r.body);
    // AIKOQL-004: with no tenant, Canary is a type she can read nowhere, and it answers exactly
    // like a type nobody uses
    let r = aikoql(port, &token, None);
    let never = http(
        port,
        "POST",
        "/api/v1/aikoql",
        &token,
        &json!({"query": "MATCH NoSuchTypeEver RETURN *"}).to_string(),
    );
    assert_eq!(r.status, 403, "{}", r.body);
    assert_eq!(
        (r.status, r.body.replace("Canary", "<T>")),
        (never.status, never.body.replace("NoSuchTypeEver", "<T>"))
    );
    assert!(
        !r.body.contains("acme-note") && !shows_hidden(&r),
        "{}",
        r.body
    );
    let r = http(
        port,
        "GET",
        "/api/aikoql?query=MATCH%20Canary%20RETURN%20*",
        &token,
        "",
    );
    let never = http(
        port,
        "GET",
        "/api/aikoql?query=MATCH%20NoSuchTypeEver%20RETURN%20*",
        &token,
        "",
    );
    assert_eq!(
        (r.status, r.body.replace("Canary", "<T>")),
        (never.status, never.body.replace("NoSuchTypeEver", "<T>"))
    );
    // tenant_gate refuses omitted tenant with 403 for TenantAccess::Only users.
    assert_eq!(never.status, 403, "{}", never.body);
    assert!(!shows_hidden(&r), "{}", r.body);
    let r = http(
        port,
        "GET",
        "/api/aikoql?query=MATCH%20Canary%20RETURN%20*&tenant=acme",
        &token,
        "",
    );
    assert!(r.body.contains("acme-note"), "{}", r.body);
    // a plan's cost comes from statistics over every tenant: only an admin is shown it
    let explain = "/api/explain?query=MATCH%20Canary%20RETURN%20*&tenant=acme";
    let j: J = serde_json::from_str(&http(port, "GET", explain, &token, "").body).unwrap();
    assert!(
        j.get("operators").is_some() && j.get("cost").is_none(),
        "{j}"
    );
    let j: J = serde_json::from_str(&http(port, "GET", explain, &admin, "").body).unwrap();
    assert!(j.get("cost").is_some(), "{j}");
    // the console's older read routes check the tenant the same way
    for path in [
        format!("/api/aikoql?query=MATCH%20Canary%20RETURN%20*&tenant={HIDDEN}"),
        format!("/api/graph?tenant={HIDDEN}"),
        format!("/api/schema?tenant={HIDDEN}"),
        format!("/api/explain?query=MATCH%20Canary%20RETURN%20*&tenant={HIDDEN}"),
    ] {
        let r = http(port, "GET", &path, &token, "");
        assert_eq!(r.status, 403, "{path}: {}", r.body);
    }
    for path in ["/api/graph", "/api/schema"] {
        let r = http(port, "GET", path, &token, "");
        assert_eq!(r.status, 403, "{path}: {}", r.body);
    }
    for path in [
        "/api/aikoql?query=MATCH%20Canary%20RETURN%20*&tenant=acme",
        "/api/graph?tenant=acme",
        "/api/schema?tenant=acme",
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
    let mut reached_own = Vec::new();
    let routes = every_route(include_str!("../src/api_rest.rs"));
    assert!(routes.len() > 90, "the route table was not read");
    for (method, path) in routes {
        // every route refuses the hidden tenant, and says nothing else
        let r = call(
            port,
            &token,
            &method,
            &path,
            Some(&json!(HIDDEN)),
            &hidden_koid,
        );
        if r.status != 403 {
            open.push(format!("{method} {path} -> {} {}", r.status, r.body));
        }
        // and no route shows what it holds, under the user's tenant or none
        for t in [Some(json!("acme")), None] {
            let r = call(port, &token, &method, &path, t.as_ref(), &hidden_koid);
            assert_ne!(r.status, 429, "a throttled reply would hide a leak");
            if r.body.contains("acme-note") {
                reached_own.push(format!("{method} {path}"));
            }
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
    assert!(
        reached_own.iter().any(|r| r == "POST /api/v1/aikoql"),
        "the sweep's reads never reached the user's own canary: {reached_own:?}"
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
    // roles are read on every call too: an admin's token, demoted, reads as a viewer at once
    let promoted = login(port, "vera", "vera-pw");
    let r = aikoql(port, &promoted, None);
    assert!(shows_hidden(&r), "an admin reads every tenant: {}", r.body);
    let r = http(
        port,
        "PUT",
        &format!("/api/users/vera/roles?token={admin}"),
        "",
        r#"{"roles":["viewer"]}"#,
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let r = aikoql(port, &promoted, None);
    // AIKOQL-004: a viewer with no tenant can read no Canary, so the type is unknown to her
    assert_eq!(r.status, 404, "{}", r.body);
    assert!(
        !shows_hidden(&r),
        "a demoted admin still read as one: {}",
        r.body
    );
    // a user left with no roles is no one, not the local operator: discovery shows nothing hidden
    let r = http(
        port,
        "PUT",
        &format!("/api/users/vera/roles?token={admin}"),
        "",
        r#"{"roles":[]}"#,
    );
    let roleless = r.status == 200;
    let r = http(
        port,
        "POST",
        "/api/v1/discover-ontology",
        &promoted,
        r#"{"preview":true}"#,
    );
    assert!(roleless, "an admin may take every role away");
    assert_eq!(r.status, 403, "{}", r.body);
    assert!(!shows_hidden(&r), "discovery: {}", r.body);
}
