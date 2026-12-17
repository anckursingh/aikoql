//! AIKOQL-001 through a real server: a source registered at runtime over REST is discovered and
//! imported with no restart, is still there after one, stays inside its tenant, is refused to a
//! viewer, and its connection string (the canary) appears in no response, log, metric or stored
//! file.

mod common;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value as J};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

struct Resp {
    status: u16,
    body: String,
}

fn http(port: u16, method: &str, path: &str, token: Option<&str>, body: &str) -> Resp {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).unwrap();
    let raw = String::from_utf8_lossy(&out).into_owned();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    Resp {
        status,
        body: body.to_string(),
    }
}

fn make(path: &Path, sql: &str) {
    rusqlite::Connection::open(path)
        .unwrap()
        .execute_batch(sql)
        .unwrap();
}

fn all_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                all_files(&p, out);
            } else {
                out.push(p);
            }
        }
    }
}

struct World {
    /// The server's own files: the database directory, its logs and the config.
    root: PathBuf,
    /// Sources and secret files, outside what the server writes.
    outside: PathBuf,
    canary: String,
    envs: Vec<(String, String)>,
    cfg: PathBuf,
}

fn world(tag: &str) -> World {
    let base = std::env::temp_dir().join(format!("aikoql-srcreg-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    common::register_temp_path(&base);
    let (root, outside) = (base.join("server"), base.join("outside"));
    std::fs::create_dir_all(&root).unwrap();
    // the canary rides in the directory name, so it is inside every connection string
    let canary = format!("CANARY-{}-srcreg", std::process::id());
    let data = outside.join(&canary);
    std::fs::create_dir_all(&data).unwrap();
    let crm = data.join("crm.sqlite");
    make(
        &crm,
        "CREATE TABLE customers (id INTEGER PRIMARY KEY, email TEXT NOT NULL);
         CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id));
         INSERT INTO customers VALUES (1, 'a@x.test');",
    );
    // acme's secret file, in acme's own directory
    let acme_dir = outside.join("secrets").join("acme");
    std::fs::create_dir_all(&acme_dir).unwrap();
    std::fs::write(acme_dir.join("crm.url"), crm.to_str().unwrap()).unwrap();
    let secrets = std::fs::canonicalize(outside.join("secrets")).unwrap();
    let (pk, blob) = common::sign("acme-corp", None, &["multi-user"]);
    let lic = root.join("license");
    std::fs::write(&lic, &blob).unwrap();
    let hash = {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_aikoql"))
            .args(["hash-password", "vera-pw"])
            .output()
            .expect("hash-password");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let cfg = root.join("aikoql.toml");
    std::fs::write(
        &cfg,
        format!(
            "[auth]\nusers = [{{ username = \"vera\", hash = \"{hash}\", roles = [\"viewer\"] }}]\n\n\
             [source_registration]\nenv_prefixes = [\"SRCREG_\"]\nfile_dirs = [{}]\n",
            toml::Value::String(format!("{}/{{tenant}}", secrets.display()))
        ),
    )
    .unwrap();
    let envs = vec![
        ("AIKOQL_LICENSE".into(), lic.to_str().unwrap().to_string()),
        (
            "AIKOQL_LICENSE_PUBLIC_KEY".into(),
            URL_SAFE_NO_PAD.encode(&pk),
        ),
        ("AIKOQL_ADMIN_PASSWORD".into(), "pw".into()),
        ("SRCREG_CRM".into(), crm.to_str().unwrap().to_string()),
    ];
    World {
        root,
        outside,
        canary,
        envs,
        cfg,
    }
}

struct Live {
    srv: common::Server,
    admin: String,
    seen: std::cell::RefCell<Vec<String>>,
}

impl Live {
    fn call(&self, token: &str, method: &str, path: &str, body: J) -> Resp {
        let r = http(self.srv.port, method, path, Some(token), &body.to_string());
        self.seen.borrow_mut().push(r.body.clone());
        r
    }
    fn admin(&self, method: &str, path: &str, body: J) -> Resp {
        self.call(&self.admin.clone(), method, path, body)
    }
    fn names(&self, tenant: Option<&str>) -> Vec<String> {
        let path = match tenant {
            Some(t) => format!("/api/v1/sources?tenant={t}"),
            None => "/api/v1/sources".into(),
        };
        let r = self.admin("GET", &path, json!({}));
        assert_eq!(r.status, 200, "{}", r.body);
        let v: J = serde_json::from_str(&r.body).unwrap();
        v["data"]
            .as_array()
            .unwrap_or_else(|| panic!("{}", r.body))
            .iter()
            .map(|s| s["name"].as_str().unwrap().to_string())
            .collect()
    }
}

fn login(port: u16, user: &str, pw: &str) -> String {
    let r = http(
        port,
        "POST",
        "/api/login",
        None,
        &json!({"username": user, "password": pw}).to_string(),
    );
    let v: J = serde_json::from_str(&r.body).unwrap_or_else(|e| panic!("{e}: {}", r.body));
    v["token"].as_str().expect("token").to_string()
}

fn serve(w: &World) -> Live {
    let envs: Vec<(&str, &str)> = w
        .envs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let srv = common::spawn_server(
        &w.root.join("db"),
        &w.root.join("server.log"),
        &envs,
        &["--config", w.cfg.to_str().unwrap()],
    );
    let health = common::wait_health(srv.port, Instant::now() + Duration::from_secs(60));
    assert!(health.contains(" 200 "), "health: {health}");
    let admin = login(srv.port, "admin", "pw");
    Live {
        srv,
        admin,
        seen: Default::default(),
    }
}

#[test]
fn runtime_registration_end_to_end_with_restart_tenants_roles_and_no_secret_anywhere() {
    let w = world("e2e");
    let live = serve(&w);
    let reg = live.admin(
        "POST",
        "/api/v1/sources/register",
        json!({"name": "crm", "kind": "sqlite", "connection": "env:SRCREG_CRM"}),
    );
    assert_eq!(reg.status, 200, "{}", reg.body);
    assert_eq!(live.names(None), ["crm"]);
    // discover and import read the registry the registration wrote, with no restart
    let d = live.admin("POST", "/api/v1/sources/discover", json!({"source": "crm"}));
    assert_eq!(d.status, 200, "{}", d.body);
    let i = live.admin(
        "POST",
        "/api/v1/sources/import",
        json!({"source": "crm", "containers": ["customers"]}),
    );
    assert_eq!(i.status, 200, "{}", i.body);
    // a tenant's registration, from its own secret directory
    let acme_file = std::fs::canonicalize(w.outside.join("secrets/acme/crm.url")).unwrap();
    let acme = live.admin(
        "POST",
        "/api/v1/sources/register",
        json!({"name": "crm", "kind": "sqlite", "tenant": "acme",
               "connection": format!("file:{}", acme_file.display())}),
    );
    assert_eq!(acme.status, 200, "{}", acme.body);
    assert_eq!(live.names(Some("acme")), ["crm"]);
    assert!(live.names(Some("globex")).is_empty(), "globex sees nothing");
    let foreign = live.admin(
        "POST",
        "/api/v1/sources/discover",
        json!({"source": "crm", "tenant": "globex"}),
    );
    assert_eq!(foreign.status, 404, "{}", foreign.body);
    // An exact retry is idempotent, a literal secret is 400, a viewer is 403.
    let dup = live.admin(
        "POST",
        "/api/v1/sources/register",
        json!({"name": "crm", "kind": "sqlite", "connection": "env:SRCREG_CRM"}),
    );
    assert_eq!(dup.status, 200, "{}", dup.body);
    let original: J = serde_json::from_str(&reg.body).unwrap();
    let retry: J = serde_json::from_str(&dup.body).unwrap();
    assert_eq!(retry["data"]["version"], original["data"]["version"]);
    assert_eq!(
        retry["data"]["fingerprint"],
        original["data"]["fingerprint"]
    );
    assert_eq!(retry["data"]["unchanged"], true);
    let literal = live.admin(
        "POST",
        "/api/v1/sources/register",
        json!({"name": "lit", "kind": "postgres",
               "connection": format!("postgres://u:{}@h/x", w.canary)}),
    );
    assert_eq!(literal.status, 400, "{}", literal.body);
    let vera = login(live.srv.port, "vera", "vera-pw");
    for (method, path, body) in [
        (
            "POST",
            "/api/v1/sources/register",
            json!({"name": "v", "kind": "sqlite", "connection": "env:SRCREG_CRM"}),
        ),
        (
            "POST",
            "/api/v1/sources/update",
            json!({"name": "crm", "sample_limit": 3}),
        ),
        ("POST", "/api/v1/sources/remove", json!({"name": "crm"})),
    ] {
        let r = live.call(&vera, method, path, body);
        assert_eq!(r.status, 403, "{path}: {}", r.body);
    }
    let upd = live.admin(
        "POST",
        "/api/v1/sources/update",
        json!({"name": "crm", "sample_limit": 3}),
    );
    assert_eq!(upd.status, 200, "{}", upd.body);
    let metrics = http(live.srv.port, "GET", "/metrics", Some(&live.admin), "");
    live.seen.borrow_mut().push(metrics.body);
    let seen_before = live.seen.take();
    drop(live);

    // a new server process on the same files reads every registration back
    let live = serve(&w);
    assert_eq!(live.names(None), ["crm"]);
    assert_eq!(live.names(Some("acme")), ["crm"]);
    let d = live.admin("POST", "/api/v1/sources/discover", json!({"source": "crm"}));
    assert_eq!(d.status, 200, "after a restart: {}", d.body);
    let catalog_before = live.admin(
        "POST",
        "/api/v1/sources/schema-tables",
        json!({"source": "crm"}),
    );
    assert_eq!(catalog_before.status, 200, "{}", catalog_before.body);
    let before: J = serde_json::from_str(&catalog_before.body).unwrap();
    let table = before["data"]["tables"][0]["koid"]
        .as_str()
        .unwrap()
        .to_string();
    let gone = live.admin("POST", "/api/v1/sources/remove", json!({"name": "crm"}));
    assert_eq!(gone.status, 200, "{}", gone.body);
    assert!(live.names(None).is_empty());
    let catalog_after = live.admin(
        "POST",
        "/api/v1/sources/schema-tables",
        json!({"source": "crm"}),
    );
    assert_eq!(catalog_after.status, 200, "{}", catalog_after.body);
    let after: J = serde_json::from_str(&catalog_after.body).unwrap();
    assert_eq!(after["data"]["tables"], before["data"]["tables"]);
    let history = live.admin(
        "POST",
        "/api/v1/sources/schema-history",
        json!({"koid": table}),
    );
    assert_eq!(history.status, 200, "{}", history.body);
    let hist: J = serde_json::from_str(&history.body).unwrap();
    assert!(!hist["data"]["versions"].as_array().unwrap().is_empty());
    let metrics = http(live.srv.port, "GET", "/metrics", Some(&live.admin), "");
    live.seen.borrow_mut().push(metrics.body);

    // the canary is nowhere: no response, no log line, no metric, no file the server wrote
    for body in seen_before.iter().chain(live.seen.borrow().iter()) {
        assert!(!body.contains(&w.canary), "a response leaked it: {body}");
    }
    drop(live);
    let mut files = Vec::new();
    all_files(&w.root, &mut files);
    assert!(
        files
            .iter()
            .any(|f| f.to_string_lossy().ends_with(".audit.log")),
        "the audit log is part of the sweep: {files:?}"
    );
    for f in files {
        let bytes = std::fs::read(&f).unwrap_or_default();
        assert!(
            !bytes
                .windows(w.canary.len())
                .any(|win| win == w.canary.as_bytes()),
            "{} holds the connection string",
            f.display()
        );
    }
}

#[test]
fn exact_public_source_registration_retry_keeps_the_same_version() {
    let w = world("exact-retry-redteam");
    let live = serve(&w);
    let body = json!({"name": "crm", "kind": "sqlite", "connection": "env:SRCREG_CRM"});
    let first = live.admin("POST", "/api/v1/sources/register", body.clone());
    assert_eq!(first.status, 200, "{}", first.body);
    let second = live.admin("POST", "/api/v1/sources/register", body.clone());
    assert_eq!(second.status, 200, "exact retry: {}", second.body);
    let first: J = serde_json::from_str(&first.body).unwrap();
    let second: J = serde_json::from_str(&second.body).unwrap();
    assert_eq!(first["data"]["version"], second["data"]["version"]);
    assert_eq!(first["data"]["fingerprint"], second["data"]["fingerprint"]);
    assert_eq!(second["data"]["unchanged"], true);
    let discovered = live.admin("POST", "/api/v1/sources/discover", json!({"source":"crm"}));
    assert_eq!(discovered.status, 200, "{}", discovered.body);
    let after_discovery = live.admin("POST", "/api/v1/sources/register", body.clone());
    assert_eq!(
        after_discovery.status, 200,
        "retry after discover: {}",
        after_discovery.body
    );
    let after_discovery: J = serde_json::from_str(&after_discovery.body).unwrap();
    assert_eq!(first["data"]["version"], after_discovery["data"]["version"]);
    let imported = live.admin(
        "POST",
        "/api/v1/sources/import",
        json!({"source":"crm","containers":["customers"]}),
    );
    assert_eq!(imported.status, 200, "{}", imported.body);
    let after_import = live.admin("POST", "/api/v1/sources/register", body);
    assert_eq!(
        after_import.status, 200,
        "retry after import: {}",
        after_import.body
    );
}
