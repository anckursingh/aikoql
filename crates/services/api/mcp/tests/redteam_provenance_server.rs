//! RED TEAM (PR #76 @ 52706e7e, AIKOQL-005) through the real server (REST), one process:
//! a configured sqlite source with loader columns is imported, then the provenance boundary
//! and the discovery rule are attacked through public routes only.

mod common;

use serde_json::{json, Value as J};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::{Duration, Instant};

const MARK: &str = "zq7secretsrc";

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

fn js(r: &Resp) -> J {
    serde_json::from_str(&r.body).unwrap_or_else(|e| panic!("not JSON ({e}): {}", r.body))
}

fn make(path: &Path, sql: &str) {
    rusqlite::Connection::open(path)
        .unwrap()
        .execute_batch(sql)
        .unwrap();
}

fn tags_of(obj: &J) -> Vec<String> {
    let t = if obj["metadata"]["tags"].is_array() {
        &obj["metadata"]["tags"]
    } else {
        &obj["tags"]
    };
    let mut v: Vec<String> = t
        .as_array()
        .unwrap_or_else(|| panic!("no tags in {obj}"))
        .iter()
        .map(|x| x.as_str().unwrap().to_string())
        .collect();
    v.sort();
    v
}

#[test]
fn redteam_provenance_and_discovery_through_the_real_server() {
    let root = std::env::temp_dir().join(format!("aikoql-redteam-prov-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    common::register_temp_path(&root);
    let fab = root.join("fab.sqlite");
    make(
        &fab,
        "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT,
             _source_row_number INTEGER NOT NULL, _source_record_hash TEXT NOT NULL);
         INSERT INTO customers VALUES (1, 'Ada', 1, 'h1'), (2, 'Bob', 2, 'h2');",
    );
    let cfg = root.join("aikoql.toml");
    std::fs::write(
        &cfg,
        "[[sources]]\nname = \"fab\"\nkind = \"sqlite\"\nurl_env = \"RT_FAB\"\n\n\
         [rate_limit]\nenabled = false\n",
    )
    .unwrap();
    let (db, log) = (root.join("db"), root.join("server.log"));
    let srv = common::spawn_server(
        &db,
        &log,
        &[
            ("AIKOQL_ADMIN_PASSWORD", "pw"),
            ("RT_FAB", fab.to_str().unwrap()),
        ],
        &["--config", cfg.to_str().unwrap()],
    );
    let health = common::wait_health(srv.port, Instant::now() + Duration::from_secs(60));
    assert!(health.contains(" 200 "), "health: {health}");
    let login = http(
        srv.port,
        "POST",
        "/api/login",
        None,
        r#"{"username":"admin","password":"pw"}"#,
    );
    let token = js(&login)["token"].as_str().expect("token").to_string();
    let call = |method: &str, path: &str, body: J| -> Resp {
        http(srv.port, method, path, Some(&token), &body.to_string())
    };
    let ok = |path: &str, body: J| -> J {
        let r = call("POST", path, body);
        assert_eq!(r.status, 200, "{path}: {}", r.body);
        js(&r)["data"].clone()
    };
    let get = |koid: &str| -> J {
        // the graph route's detail view is the REST read that carries tags
        let r = call("GET", "/api/v1/graph?detail=1&limit=10000", json!({}));
        assert_eq!(r.status, 200, "graph: {}", r.body);
        js(&r)["data"]["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["koid"] == koid)
            .cloned()
            .unwrap_or_else(|| panic!("{koid} not in graph: {}", r.body))
    };
    let no_echo = |case: &str, r: &Resp| {
        assert!(
            !r.body.contains(MARK) && !r.body.contains("wrongsrc"),
            "{case}: the reply names the sent value: {}",
            r.body
        );
    };

    // --- the importer writes `imported`, `source:sqlite`, `src:fab`
    ok("/api/v1/sources/discover", json!({"source": "fab"}));
    ok(
        "/api/v1/sources/import",
        json!({"source": "fab", "containers": ["customers"]}),
    );
    let g = call(
        "GET",
        "/api/v1/graph?type=fab:customers&detail=1",
        json!({}),
    );
    assert_eq!(g.status, 200, "{}", g.body);
    let nodes = js(&g)["data"]["nodes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(nodes.len(), 2, "graph: {}", g.body);
    let imported = nodes[0]["koid"]
        .as_str()
        .or_else(|| nodes[0]["id"].as_str())
        .unwrap_or_else(|| panic!("no koid in {}", nodes[0]))
        .to_string();
    let stored = tags_of(&get(&imported));
    assert_eq!(
        stored,
        ["imported", "source:sqlite", "src:fab"],
        "precondition"
    );

    // RT-S1 (class 2): REST update of an imported object cannot add or move provenance, and the
    // refusal never names the sent value
    for (case, tags) in [
        (
            "add name",
            json!([
                "imported",
                "source:sqlite",
                "src:fab",
                format!("src:{MARK}")
            ]),
        ),
        (
            "move name",
            json!(["imported", "source:sqlite", format!("src:{MARK}")]),
        ),
        (
            "move kind",
            json!(["imported", "source:postgres", "src:fab"]),
        ),
    ] {
        let r = call(
            "POST",
            "/api/v1/remember",
            json!({"type_name": "fab:customers", "koid": imported, "tags": tags,
                   "properties": {"name": "Eve"}}),
        );
        no_echo(case, &r);
        assert_ne!(r.status, 200, "{case}: accepted: {}", r.body);
        assert_eq!(tags_of(&get(&imported)), stored, "{case}: tags changed");
    }

    // RT-S2: an update restating nothing keeps provenance; a re-import still recognises the row
    let r = call(
        "POST",
        "/api/v1/remember",
        json!({"type_name": "fab:customers", "koid": imported, "tags": ["mine"],
               "properties": {"name": "Ada", "id": 1, "_source_row_number": 1,
                              "_source_record_hash": "h1"}}),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        tags_of(&get(&imported)),
        ["imported", "mine", "source:sqlite", "src:fab"]
    );
    let again = ok(
        "/api/v1/sources/import",
        json!({"source": "fab", "containers": ["customers"]}),
    );
    assert!(
        again["skipped"].as_array().is_none_or(|s| s.is_empty()),
        "re-import skipped the container after a native update: {again}"
    );

    // RT-S3 (class 8): a create at a chosen id with provenance tags: the tags must not land
    let fresh = "7e00000000000000000000000000abcd";
    let r = call(
        "POST",
        "/api/v1/remember",
        json!({"type_name": "fab:customers", "koid": fresh, "expected_version": 0,
               "tags": ["imported", "source:sqlite", "src:fab"],
               "properties": {"_shadow": 1}}),
    );
    no_echo("create at id", &r);
    if r.status == 200 {
        let t = tags_of(&get(fresh));
        assert!(
            !t.iter()
                .any(|x| x == "imported" || x.starts_with("source:") || x.starts_with("src:")),
            "a create at a chosen id stored provenance: {t:?}"
        );
    }

    // RT-S4 (class 8): idempotent replay must not turn a forged create into an Ok
    let r1 = call(
        "POST",
        "/api/v1/remember",
        json!({"type_name": "Note", "idempotency_key": "rt-s4", "properties": {"a": 1}}),
    );
    assert_eq!(r1.status, 200, "{}", r1.body);
    let r2 = call(
        "POST",
        "/api/v1/remember",
        json!({"type_name": "Note", "idempotency_key": "rt-s4",
               "tags": ["imported", "source:neo4j"], "properties": {"a": 1}}),
    );
    assert_ne!(
        r2.status, 200,
        "a provenance-carrying create answered 200 through idempotent replay: {}",
        r2.body
    );

    // RT-S5 (class 1): look-alike tags are ordinary tags, never normalised, and discovery treats
    // the object as native (its own `_x` and `labels` stay candidates)
    let look = [
        "Imported",
        "imported ",
        "SOURCE:neo4j",
        "source\u{FF1A}neo4j",
        "\u{0455}rc:fab",
        "src :fab",
    ];
    let r = call(
        "POST",
        "/api/v1/remember",
        json!({"type_name": "RtNative", "tags": look,
               "properties": {"_x": 1, "labels": "L", "rel:KNOWS": "k"}}),
    );
    assert_eq!(r.status, 200, "look-alikes refused: {}", r.body);
    let native = js(&r)["data"]["koid"]
        .as_str()
        .unwrap_or_else(|| panic!("no koid: {}", r.body))
        .to_string();
    let mut want: Vec<String> = look.iter().map(|s| s.to_string()).collect();
    want.sort();
    assert_eq!(tags_of(&get(&native)), want, "a look-alike was rewritten");

    // RT-S6 (BB-16): discovery over stored objects leaves out the loader columns of the imported
    // type, keeps the native object's own `_` names, and never names a loader column outside
    // `excluded`
    let d = ok("/api/v1/discover-ontology", json!({"preview": true}));
    let excluded: Vec<String> = d["excluded"]
        .as_array()
        .unwrap_or_else(|| panic!("no excluded: {d}"))
        .iter()
        .map(|e| {
            format!(
                "{}.{}",
                e["container"].as_str().unwrap(),
                e["field"].as_str().unwrap()
            )
        })
        .collect();
    assert!(
        excluded.contains(&"fab:customers._source_row_number".to_string()),
        "{d}"
    );
    assert!(
        !excluded.iter().any(|e| e.starts_with("RtNative.")),
        "a native object with look-alike tags was filtered: {excluded:?}"
    );
    // the preview carries no ontology body; publish a discovered one and read it back
    let saved = ok("/api/v1/discover-ontology", json!({}));
    let onto = call("GET", "/api/v1/ontology", json!({}));
    assert_eq!(onto.status, 200, "{}", onto.body);
    let body = onto.body.clone();
    assert!(
        !body.contains("_source_row_number") && !body.contains("_source_record_hash"),
        "a loader column reached the saved discovered ontology ({saved}): {body}"
    );
    assert!(
        body.contains("\"_x\""),
        "native `_x` lost from the ontology: {body}"
    );

    eprintln!("RT-S6 discover preview: {d}");
}
