//! Stage 2 public-surface attacks against bounded review and schema history.

mod common;

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn post(port: u16, path: &str, token: &str, body: Value) -> (u16, Value) {
    let body = body.to_string();
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    write!(stream, "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (headers, body) = raw.split_once("\r\n\r\n").unwrap();
    let status = headers
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, serde_json::from_str(body).unwrap())
}

fn get(port: u16, path: &str, token: &str) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    write!(stream, "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n").unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (headers, body) = raw.split_once("\r\n\r\n").unwrap();
    let status = headers
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, serde_json::from_str(body).unwrap())
}

fn spawn(root: &Path, cfg: &Path, source: &Path) -> common::Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let db = root.join("db");
    let log = root.join("server.log");
    let child = Command::new(env!("CARGO_BIN_EXE_aikoql"))
        .arg("serve")
        .args(["--metrics-addr", &format!("127.0.0.1:{port}")])
        .args(["--config", cfg.to_str().unwrap()])
        .arg(&db)
        .env("AIKOQL_ADMIN_PASSWORD", "pw")
        .env("REDTEAM_CRM", source)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(&log).unwrap()))
        .spawn()
        .unwrap();
    common::Server {
        child,
        port,
        db,
        log,
    }
}

#[test]
fn pr16_public_review_and_schema_history_boundaries() {
    let root = std::env::temp_dir().join(format!("aikoql-pr16-redteam-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    common::register_temp_path(&root);
    let source = root.join("source.sqlite");
    let conn = rusqlite::Connection::open(&source).unwrap();
    conn.execute_batch("CREATE TABLE customers (id INTEGER PRIMARY KEY);")
        .unwrap();
    let cfg = root.join("aikoql.toml");
    std::fs::write(
        &cfg,
        "[[sources]]\nname = \"crm\"\nkind = \"sqlite\"\nurl_env = \"REDTEAM_CRM\"\n",
    )
    .unwrap();
    let srv = spawn(&root, &cfg, &source);
    assert!(
        common::wait_health(srv.port, Instant::now() + Duration::from_secs(60)).contains(" 200 ")
    );
    let (_, login) = post(
        srv.port,
        "/api/login",
        "",
        json!({"username":"admin","password":"pw"}),
    );
    let token = login["token"].as_str().expect("admin token");
    let (status, body) = post(
        srv.port,
        "/api/v1/sources/discover",
        token,
        json!({"source":"crm"}),
    );
    assert_eq!(status, 200, "{body}");
    let (status, list) = get(srv.port, "/api/v1/sources", token);
    assert_eq!(status, 200, "{list}");
    let id = list["data"][0]["last"]["container_ids"]["customers"]
        .as_str()
        .expect("table id");
    let (status, catalog) = post(
        srv.port,
        "/api/v1/sources/schema-tables",
        token,
        json!({"source":"crm","limit":1}),
    );
    assert_eq!(status, 200, "{catalog}");
    assert_eq!(catalog["data"]["tables"][0]["koid"], id);
    for (path, body) in [
        (
            "/api/v1/remember",
            json!({"type_name":"aikoql:source-table","properties":{"source":"crm","name":"fake"},"owner":"system"}),
        ),
        (
            "/api/v1/remember",
            json!({"type_name":"aikoql:source-profile","properties":{"source":"crm","name":"fake"},"owner":"system"}),
        ),
        (
            "/api/v1/remember",
            json!({"koid":id,"type_name":"aikoql:source-table","properties":{"source":"crm","name":"fake"}}),
        ),
        (
            "/api/v1/remember",
            json!({"koid":id,"type_name":"fact","properties":{"name":"fake"}}),
        ),
        ("/api/v1/evolve", json!({"koid":id,"to":"active"})),
        ("/api/v1/forget", json!({"koid":id,"mode":"tombstone"})),
    ] {
        let (status, result) = post(srv.port, path, token, body.clone());
        assert_ne!(
            status, 200,
            "generic writer changed connector schema via {path}: {body} => {result}"
        );
    }
    let (status, forged_run) = post(
        srv.port,
        "/api/v1/remember",
        token,
        json!({"type_name":"aikoql:discovery_run","properties":{"proposal_ids":[id],"proposal_count":1}}),
    );
    assert_ne!(status, 200, "{forged_run}");
    assert!(
        forged_run.to_string().contains("ONT-SEC-001"),
        "public remember must reach the shared discovery writer guard: {forged_run}"
    );
    let (status, still_recorded) = post(
        srv.port,
        "/api/v1/sources/schema-tables",
        token,
        json!({"source":"crm","limit":1}),
    );
    assert_eq!(status, 200, "{still_recorded}");
    assert_eq!(still_recorded["data"]["tables"][0]["koid"], id);
    let (status, bad_catalog) = post(
        srv.port,
        "/api/v1/sources/schema-tables",
        token,
        json!({"source":"crm","limit":101}),
    );
    assert_ne!(status, 200, "{bad_catalog}");
    let (status, page) = post(
        srv.port,
        "/api/v1/sources/schema-history",
        token,
        json!({"koid":id,"limit":1}),
    );
    assert_eq!(status, 200, "{page}");
    assert_eq!(page["data"]["versions"].as_array().unwrap().len(), 1);
    conn.execute_batch("ALTER TABLE customers ADD COLUMN email TEXT;")
        .unwrap();
    let (status, changed) = post(
        srv.port,
        "/api/v1/sources/discover",
        token,
        json!({"source":"crm"}),
    );
    assert_eq!(status, 200, "{changed}");
    let (status, latest) = post(
        srv.port,
        "/api/v1/sources/schema-history",
        token,
        json!({"koid":id,"limit":1}),
    );
    assert_eq!(status, 200, "{latest}");
    let cursor = latest["data"]["next_before"].as_str().expect("cursor");
    let (status, older) = post(
        srv.port,
        "/api/v1/sources/schema-history",
        token,
        json!({"koid":id,"limit":1,"before":cursor}),
    );
    assert_eq!(status, 200, "{older}");
    assert_eq!(older["data"]["versions"][0]["version"], 1);
    let stamp = older["data"]["versions"][0]["commit_ts"].as_str().unwrap();
    let (status, exact) = post(
        srv.port,
        "/api/v1/sources/schema-history",
        token,
        json!({"koid":id,"at":stamp}),
    );
    assert_eq!(status, 200, "{exact}");
    assert_eq!(exact["data"]["object"]["version"], 1);
    for bad in [
        json!({"koid":id,"limit":101}),
        json!({"koid":id,"limit":0}),
        json!({"koid":id,"before":9007199254740993u64}),
        json!({"koid":id,"before":"-1"}),
        json!({"koid":id,"before":"18446744073709551616"}),
        json!({"koid":id,"before":"1","at":"1"}),
    ] {
        let (status, result) = post(
            srv.port,
            "/api/v1/sources/schema-history",
            token,
            bad.clone(),
        );
        assert_ne!(status, 200, "accepted {bad}: {result}");
    }

    srv.shutdown();
    let srv = spawn(&root, &cfg, &source);
    assert!(
        common::wait_health(srv.port, Instant::now() + Duration::from_secs(60)).contains(" 200 ")
    );
    let (_, login) = post(
        srv.port,
        "/api/login",
        "",
        json!({"username":"admin","password":"pw"}),
    );
    let token = login["token"].as_str().expect("admin token after restart");
    let (status, reopened_catalog) = post(
        srv.port,
        "/api/v1/sources/schema-tables",
        token,
        json!({"source":"crm"}),
    );
    assert_eq!(status, 200, "{reopened_catalog}");
    assert_eq!(reopened_catalog["data"]["tables"][0]["koid"], id);
    let (status, reopened) = post(
        srv.port,
        "/api/v1/sources/schema-history",
        token,
        json!({"koid":id,"limit":1}),
    );
    assert_eq!(status, 200, "{reopened}");
    let mut seen = vec![reopened["data"]["versions"][0]["version"].as_u64().unwrap()];
    let mut cursor = reopened["data"]["next_before"].as_str().map(str::to_owned);
    for _ in 0..4 {
        let Some(before) = cursor.take() else {
            break;
        };
        let (status, older_page) = post(
            srv.port,
            "/api/v1/sources/schema-history",
            token,
            json!({"koid":id,"limit":1,"before":before}),
        );
        assert_eq!(status, 200, "{older_page}");
        seen.extend(
            older_page["data"]["versions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["version"].as_u64().unwrap()),
        );
        cursor = older_page["data"]["next_before"]
            .as_str()
            .map(str::to_owned);
    }
    assert!(
        seen.contains(&2) && seen.contains(&1),
        "restarted pages lost a prior version: {seen:?}"
    );
    let (status, reopened_exact) = post(
        srv.port,
        "/api/v1/sources/schema-history",
        token,
        json!({"koid":id,"at":stamp}),
    );
    assert_eq!(status, 200, "{reopened_exact}");
    assert_eq!(reopened_exact["data"]["object"]["version"], 1);

    let (status, recorded) = post(
        srv.port,
        "/api/v1/sources/proposals",
        token,
        json!({"sources":["crm"]}),
    );
    assert_eq!(status, 200, "{recorded}");
    let run = recorded["data"]["run"].as_str().expect("recorded run ID");
    let (status, page) = post(
        srv.port,
        "/api/v1/ontology/review-run",
        token,
        json!({"run":run,"limit":1}),
    );
    assert_eq!(status, 200, "{page}");
    assert_eq!(page["data"]["proposals"].as_array().unwrap().len(), 1);
    for bad in [
        json!({"run":run,"limit":0}),
        json!({"run":run,"limit":101}),
        json!({"run":run,"offset":-1}),
        json!({"run":run,"proposal":run}),
    ] {
        let (status, result) = post(srv.port, "/api/v1/ontology/review-run", token, bad.clone());
        assert_ne!(status, 200, "accepted {bad}: {result}");
    }

    // A caller can bypass Studio and submit an approval directly. The server
    // must require pins for the evidence that the reviewer was shown.
    let (status, all) = post(
        srv.port,
        "/api/v1/ontology/review-run",
        token,
        json!({"run":run,"limit":100}),
    );
    assert_eq!(status, 200, "{all}");
    let item = all["data"]["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["evidence_total"].as_u64().unwrap_or(0) > 0)
        .expect("discovery should produce an evidenced proposal");
    let proposal = item["koid"].as_str().unwrap();
    let (status, detail) = post(
        srv.port,
        "/api/v1/ontology/review-run",
        token,
        json!({"run":run,"proposal":proposal,"limit":100}),
    );
    assert_eq!(status, 200, "{detail}");
    let target_version = detail["data"]["proposal"]["version"].as_u64().unwrap();
    let evidence: Vec<_> = detail["data"]["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["koid"].as_str().unwrap().to_string())
        .collect();
    assert!(!evidence.is_empty());
    let pins: serde_json::Map<String, serde_json::Value> = detail["data"]["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["koid"].as_str().unwrap().to_string(),
                e["version"].clone(),
            )
        })
        .collect();
    let before_state = detail["data"]["state"].clone();
    let (status, result) = post(
        srv.port,
        "/api/v1/ontology/review",
        token,
        json!({"proposal":proposal,"kind":"request_review","evidence":evidence,
               "expected_evidence_versions":pins}),
    );
    assert_ne!(
        status, 200,
        "evidence-only conditional review omitted its target pin: {result}"
    );
    let (status, unchanged) = post(
        srv.port,
        "/api/v1/ontology/review-run",
        token,
        json!({"run":run,"proposal":proposal,"limit":100}),
    );
    assert_eq!(status, 200, "{unchanged}");
    assert_eq!(
        unchanged["data"]["state"], before_state,
        "a refused conditional review wrote a decision"
    );
    let (status, result) = post(
        srv.port,
        "/api/v1/ontology/review",
        token,
        json!({"proposal":proposal,"kind":"approve","expected_target_version":target_version,
               "evidence":evidence,"expected_evidence_versions":{}}),
    );
    assert_ne!(status, 200, "approved without evidence pins: {result}");
    let (status, result) = post(
        srv.port,
        "/api/v1/ontology/review",
        token,
        json!({"proposal":proposal,"kind":"approve","expected_target_version":target_version,
               "evidence":[],"expected_evidence_versions":{}}),
    );
    assert_ne!(
        status, 200,
        "approved after omitting both evidence IDs and pins: {result}"
    );
    let (status, result) = post(
        srv.port,
        "/api/v1/ontology/review",
        token,
        json!({"proposal":proposal,"kind":"approve","expected_target_version":target_version+1,
               "evidence":evidence}),
    );
    assert_ne!(status, 200, "approved with stale target revision: {result}");
}
