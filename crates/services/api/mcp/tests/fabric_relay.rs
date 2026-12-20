//! Public HTTP regression: a Studio cookie alone must not authorize Fabric writes.

mod common;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn request(port: u16, method: &str, path: &str, headers: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(stream, "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let status = raw
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, raw)
}

#[test]
fn fabric_query_needs_csrf_even_when_an_unrelated_query_key_contains_token() {
    let root = std::env::temp_dir().join(format!(
        "aikoql-fabric-csrf-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    common::register_temp_path(&root);
    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    upstream.set_nonblocking(true).unwrap();
    let upstream_url = format!("http://{}", upstream.local_addr().unwrap());
    let srv = common::spawn_server(
        &root.join("db"),
        &root.join("server.log"),
        &[
            ("AIKOQL_ADMIN_PASSWORD", "pw"),
            ("AIKOQL_FABRIC_URL", upstream_url.as_str()),
            ("AIKOQL_FABRIC_TOKEN", "bridge-secret"),
        ],
        &[],
    );
    assert!(
        common::wait_health(srv.port, Instant::now() + Duration::from_secs(60)).contains(" 200 ")
    );
    let (unauthenticated, _) = request(srv.port, "GET", "/fabric/v1/catalog", "", "");
    assert_eq!(unauthenticated, 401);
    let (status, login) = request(
        srv.port,
        "POST",
        "/api/login",
        "Content-Type: application/json\r\n",
        r#"{"username":"admin","password":"pw"}"#,
    );
    assert_eq!(status, 200, "{login}");
    let cookie = login
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("set-cookie:"))
        .and_then(|line| line.split_once(':'))
        .map(|(_, value)| value.trim().split(';').next().unwrap().to_string())
        .expect("session cookie");
    let wires = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded = wires.clone();
    let responder = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut received = 0;
        while Instant::now() < deadline {
            if let Ok((mut stream, _)) = upstream.accept() {
                let mut buf = [0; 4096];
                let n = stream.read(&mut buf).unwrap();
                let wire = String::from_utf8_lossy(&buf[..n]).into_owned();
                let redirect = wire.lines().next().unwrap_or("").contains("redirect=1");
                recorded.lock().unwrap().push(wire);
                if redirect {
                    stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: /stolen\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                } else {
                    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
                }
                received += 1;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        received
    });
    let auth = format!("Cookie: {cookie}\r\nX-Aikoql-Tenant: local\r\n");
    let (ambiguous, _) = request(
        srv.port,
        "GET",
        "/fabric/v1/catalog",
        &format!("Cookie: {cookie}\r\nX-Aikoql-Tenant: local\r\nX-Aikoql-Tenant: other\r\n"),
        "",
    );
    assert_eq!(ambiguous, 400, "two tenant selections must be refused");
    let (invalid, _) = request(
        srv.port,
        "GET",
        "/fabric/v1/catalog",
        &format!("Cookie: {cookie}\r\nX-Aikoql-Tenant: aikoql:catalog\r\n"),
        "",
    );
    assert_eq!(invalid, 403, "invalid tenant name must be refused");
    assert!(
        wires.lock().unwrap().is_empty(),
        "rejected tenant reached Fabric"
    );
    let (catalog, catalog_reply) = request(srv.port, "GET", "/fabric/v1/catalog", &auth, "");
    assert_eq!(catalog, 200, "{catalog_reply}");
    let wire = wires.lock().unwrap()[0].clone();
    let lower = wire.to_ascii_lowercase();
    assert!(
        !lower.contains("cookie:") && !lower.contains("authorization:"),
        "credential forwarded upstream: {wire}"
    );
    assert!(
        !wire.contains("bridge-secret"),
        "raw bridge secret forwarded"
    );
    let assertion = wire
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("x-fabric-assertion:"))
        .and_then(|line| line.split_once(':'))
        .map(|(_, v)| v.trim())
        .expect("signed assertion");
    let payload: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(assertion.split_once('.').unwrap().0)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(payload["sub"], "admin");
    assert_eq!(payload["org"], "local");
    assert_eq!(payload["aud"], "fabric");
    let (query_token, _) = request(srv.port, "GET", "/fabric/v1/catalog?token=leak", &auth, "");
    assert_eq!(
        query_token, 401,
        "query token must not authenticate the mount"
    );
    assert_eq!(
        wires.lock().unwrap().len(),
        1,
        "query token reached upstream"
    );
    let (redirect, redirect_reply) =
        request(srv.port, "GET", "/fabric/v1/catalog?redirect=1", &auth, "");
    assert_eq!(redirect, 502, "{redirect_reply}");
    assert_eq!(wires.lock().unwrap().len(), 2, "redirect was followed");
    let (control, control_reply) = request(
        srv.port,
        "POST",
        "/fabric/v1/query",
        &format!("Cookie: {cookie}\r\nX-Aikoql-Csrf: 1\r\nContent-Type: application/json\r\n"),
        r#"{"sql":"SELECT 1"}"#,
    );
    assert_eq!(control, 200, "CSRF control failed: {control_reply}");
    let (status, reply) = request(
        srv.port,
        "POST",
        "/fabric/v1/query?not_token=1",
        &format!("Cookie: {cookie}\r\nContent-Type: application/json\r\n"),
        r#"{"sql":"SELECT 1"}"#,
    );
    let relayed = responder.join().unwrap();
    assert_eq!(
        status, 403,
        "cookie-only Fabric write was accepted: {reply}"
    );
    assert_eq!(relayed, 3, "Fabric upstream received a cookie-only write");
}
