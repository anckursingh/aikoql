//! A real server with an embedding model loaded: about a second after an ontology is published,
//! the embedder has handled every object written so far. The ontology must still save with the
//! version GET reports. The embedder used to version the records publication stores with the
//! ontology (its active-version record, impact report and decision), so every later save failed
//! with `VERSION_CONFLICT ... expected version 1 found 2`.
//!
//! Needs the local default embedding model (`aikoql model install`) and skips without it, as
//! `embedding_model_switch.rs` does, so it runs on a machine that has one, not in CI. The
//! in-process twin with a mock embedder (`api_rest::tests::an_ontology_saves_after_the_embedder_
//! has_caught_up`) runs everywhere.

mod common;

use serde_json::{json, Value as J};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn default_store() -> Option<PathBuf> {
    let root = match std::env::var("AIKOQL_TEST_MODEL_DIR") {
        Ok(d) => PathBuf::from(d),
        Err(_) => {
            PathBuf::from(std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?)
                .join(".aikoql")
                .join("models")
        }
    };
    root.join(aikoql_semantic::provider::model_slug(
        aikoql_semantic::provider::DEFAULT_MODEL_ID,
    ))
    .is_dir()
    .then_some(root)
}

fn http(port: u16, method: &str, path: &str, token: Option<&str>, body: &J) -> (u16, J) {
    let body = body.to_string();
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
    (
        status,
        serde_json::from_str(body).unwrap_or_else(|_| json!({ "raw": body })),
    )
}

fn def(classes: &[&str]) -> J {
    json!({
        "namespace": "shop", "version": "1.0",
        "classes": classes.iter().map(|c| json!({"name": c})).collect::<Vec<_>>(),
        "relationships": [], "mappings": [],
    })
}

#[test]
fn an_ontology_saves_after_the_embedder_has_run() {
    let Some(models) = default_store() else {
        eprintln!("skipped: no local default embedding model (run `aikoql model install`)");
        return;
    };
    let root = std::env::temp_dir().join(format!("aikoql-governed-embed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    common::register_temp_path(&root);
    let srv = common::spawn_server(
        &root.join("db"),
        &root.join("server.log"),
        &[("AIKOQL_ADMIN_PASSWORD", "pw")],
        &[
            "--model-dir",
            models.to_str().unwrap(),
            // the embedder alone writes in the background; the other models only answer queries
            "--rerank-model",
            "none",
            "--entity-model",
            "none",
        ],
    );
    let port = srv.port;
    let deadline = Instant::now() + Duration::from_secs(180);
    // the model loads after serve comes up: wait until the embedder is live
    loop {
        let health = common::wait_health(port, deadline);
        if health.contains(r#""state":"ready""#) {
            break;
        }
        assert!(
            !health.contains(r#""state":"unavailable""#),
            "the embedder did not start: {health}"
        );
        assert!(
            Instant::now() < deadline,
            "the embedder never got ready: {health}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    let (status, login) = http(
        port,
        "POST",
        "/api/login",
        None,
        &json!({"username": "admin", "password": "pw"}),
    );
    assert_eq!(status, 200, "{login}");
    let token = login["token"].as_str().expect("token").to_string();
    let call = |method: &str, path: &str, body: J| http(port, method, path, Some(&token), &body);

    let (status, body) = call(
        "POST",
        "/api/v1/ontology",
        json!({"definition": def(&["A"])}),
    );
    assert_eq!(status, 200, "{body}");
    // the embedder handles events in journal order: once an entry written after the publication
    // has its vector (its second version), every record the publication wrote has been handled
    let (status, body) = call(
        "POST",
        "/api/v1/remember",
        json!({"type_name": "Note", "properties": {"body": "written after the publication"}}),
    );
    assert_eq!(status, 200, "{body}");
    let sentinel = body["data"]["koid"].as_str().expect("koid").to_string();
    loop {
        let (status, body) = call("GET", &format!("/api/v1/get/{sentinel}"), json!({}));
        assert_eq!(status, 200, "{body}");
        if body["data"]["version"].as_u64() == Some(2) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the embedder never reached the sentinel: {body}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    let (status, body) = call("GET", "/api/v1/ontology", json!({}));
    assert_eq!(status, 200, "{body}");
    let version = body["data"]["version"].as_u64().expect("a version");
    let (status, body) = call(
        "POST",
        "/api/v1/ontology",
        json!({"definition": def(&["A", "B"]), "expected_version": version}),
    );
    assert_eq!(status, 200, "a save naming GET's version {version}: {body}");
    let (status, body) = call("GET", "/api/v1/ontology", json!({}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["data"]["version"].as_u64(),
        Some(version + 1),
        "{body}"
    );
}
