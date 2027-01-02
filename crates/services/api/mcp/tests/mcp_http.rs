//! MCP over Streamable HTTP (`POST /mcp` on the HTTP surface): what remote
//! MCP clients — claude.ai connectors, `claude mcp add --transport http` —
//! speak. One JSON-RPC message per POST, answered as application/json;
//! `initialize` opens a session (`Mcp-Session-Id`), every request carries
//! `Authorization: Bearer <--tcp-token>`; DELETE ends the session; GET is the
//! session's event stream. Foreign `Origin`s are refused (DNS rebinding),
//! bodies are capped at 8 MiB on the MCP HTTP surface (to carry a 1 MiB
//! interchange document after JSON escaping).

use rustls::pki_types::{pem::PemObject, CertificateDer, ServerName};
use serde_json::{json, Value as J};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_aikoql")
}

/// A free port, never the same one twice in this process (parallel tests
/// bind only after the probe released it).
fn free_port() -> u16 {
    static GIVEN: std::sync::Mutex<Vec<u16>> = std::sync::Mutex::new(Vec::new());
    loop {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut given = GIVEN.lock().unwrap();
        if !given.contains(&port) {
            given.push(port);
            return port;
        }
    }
}

fn tmp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("mcp-http-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

fn fixture(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/tls")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

struct Server {
    child: Child,
    db: PathBuf,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.db);
    }
}

fn serve(tag: &str, extra: &[&str]) -> Server {
    // The pre-picked port can be taken between free_port() releasing it and
    // the child binding it (another test's child, an ephemeral client port):
    // the server then logs "bind failed" — retry on a fresh port rather than
    // talk to whatever owns the old one.
    for _attempt in 0..4 {
        let (db, port) = (tmp(tag), free_port());
        let mut child = Command::new(bin())
            .arg("serve")
            // Readiness below is an info! event. Do not inherit a developer's
            // RUST_LOG=warn, which hides it and leaves timed-out children.
            .env("RUST_LOG", "info")
            .env("AIKOQL_MODEL_AUTO_INSTALL", "0")
            .args(["--metrics-addr", &format!("127.0.0.1:{port}")])
            .args([
                "--tcp-token",
                "http-tok::admin",
                "--tcp-token",
                "other-tok::admin",
            ])
            .args(extra)
            .arg(&db)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn aikoql serve");
        // Ready = the server's own "listening" line, logged after bind
        // succeeded. No connect probe: a connect to a not-yet-bound port can
        // reach something that is not this server. The reader keeps draining
        // so stderr never blocks the child.
        let (tx, rx) = std::sync::mpsc::channel();
        let err = child.stderr.take().expect("piped stderr");
        std::thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                if line.contains("metrics HTTP server listening") {
                    let _ = tx.send(true);
                } else if line.contains("metrics server bind failed") {
                    let _ = tx.send(false);
                }
            }
        });
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(true) => return Server { child, db, port },
            Ok(false) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_dir_all(&db);
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_dir_all(&db);
                panic!("server never reported listening on {port}");
            }
        }
    }
    panic!("no free port after 4 attempts");
}

/// One HTTP response: status code, lower-cased headers, body.
struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
    fn json(&self) -> J {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|e| panic!("not JSON ({e}): {:?}", self.body))
    }
}

fn parse(raw: &[u8]) -> Resp {
    let text = String::from_utf8_lossy(raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("no status line: {text:?}"));
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    Resp {
        status,
        headers,
        body: body.to_string(),
    }
}

fn request_on(
    s: &mut (impl Read + Write),
    method: &str,
    port: u16,
    headers: &[(&str, &str)],
    body: &str,
) -> Resp {
    let mut req = format!(
        "{method} /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json, text/event-stream\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    s.write_all(body.as_bytes()).unwrap();
    s.flush().unwrap();
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    parse(&raw)
}

fn request(port: u16, method: &str, headers: &[(&str, &str)], body: &str) -> Resp {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    request_on(&mut s, method, port, headers, body)
}

const BEARER: (&str, &str) = ("Authorization", "Bearer http-tok");

fn rpc(id: u64, method: &str, params: J) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}

fn initialize(port: u16) -> String {
    initialize_with(port, BEARER)
}

fn initialize_with(port: u16, bearer: (&str, &str)) -> String {
    let r = request(
        port,
        "POST",
        &[bearer],
        &rpc(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {},
             "clientInfo": {"name": "http-test", "version": "0"}}),
        ),
    );
    assert_eq!(r.status, 200, "initialize: {}", r.body);
    assert!(
        r.json()["result"]["protocolVersion"].is_string(),
        "{}",
        r.body
    );
    let sid = r
        .header("mcp-session-id")
        .expect("initialize assigns Mcp-Session-Id")
        .to_string();
    assert!(
        sid.len() >= 32 && sid.chars().all(|c| c.is_ascii_hexdigit()),
        "session id {sid:?}"
    );
    sid
}

fn tool(port: u16, sid: &str, id: u64, name: &str, args: J) -> J {
    tool_with(port, sid, BEARER, id, name, args)
}

fn tool_with(port: u16, sid: &str, bearer: (&str, &str), id: u64, name: &str, args: J) -> J {
    let r = request(
        port,
        "POST",
        &[bearer, ("Mcp-Session-Id", sid)],
        &rpc(id, "tools/call", json!({"name": name, "arguments": args})),
    );
    assert_eq!(r.status, 200, "{name}: {}", r.body);
    let text = r.json()["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    serde_json::from_str(&text).unwrap()
}

#[test]
fn h001_initialize_then_tools_round_trip_in_a_session() {
    let srv = serve("001", &[]);
    let sid = initialize(srv.port);
    let list = request(
        srv.port,
        "POST",
        &[BEARER, ("Mcp-Session-Id", &sid)],
        &rpc(2, "tools/list", json!({})),
    );
    assert_eq!(list.status, 200);
    assert!(list.json()["result"]["tools"]
        .as_array()
        .is_some_and(|t| !t.is_empty()));
    let put = tool(
        srv.port,
        &sid,
        3,
        "remember",
        json!({"subject": "admin", "type_name": "note", "properties": {"n": 7}}),
    );
    let got = tool(
        srv.port,
        &sid,
        4,
        "get",
        json!({"subject": "admin", "koid": put["koid"]}),
    );
    assert_eq!(got["properties"]["n"], json!(7));
}

#[test]
fn h002_the_bearer_token_is_required_on_every_request() {
    let srv = serve("002", &[]);
    let init = rpc(
        1,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}}),
    );
    let none = request(srv.port, "POST", &[], &init);
    assert_eq!(none.status, 401, "{}", none.body);
    assert!(none
        .header("www-authenticate")
        .is_some_and(|v| v.starts_with("Bearer")));
    let wrong = request(srv.port, "POST", &[("Authorization", "Bearer nope")], &init);
    assert_eq!(wrong.status, 401);
    let sid = initialize(srv.port);
    let later = request(
        srv.port,
        "POST",
        &[("Mcp-Session-Id", &sid)],
        &rpc(2, "tools/list", json!({})),
    );
    assert_eq!(later.status, 401, "a session does not replace the bearer");
}

#[test]
fn h003_sessions_are_required_known_and_bound_to_their_token() {
    let srv = serve("003", &[]);
    let missing = request(
        srv.port,
        "POST",
        &[BEARER],
        &rpc(2, "tools/list", json!({})),
    );
    assert_eq!(
        missing.status, 400,
        "a non-initialize request without a session: {}",
        missing.body
    );
    let unknown = request(
        srv.port,
        "POST",
        &[
            BEARER,
            ("Mcp-Session-Id", "00ff00ff00ff00ff00ff00ff00ff00ff"),
        ],
        &rpc(2, "tools/list", json!({})),
    );
    assert_eq!(unknown.status, 404);
    let sid = initialize(srv.port);
    let other = request(
        srv.port,
        "POST",
        &[
            ("Authorization", "Bearer other-tok"),
            ("Mcp-Session-Id", &sid),
        ],
        &rpc(2, "tools/list", json!({})),
    );
    assert_eq!(
        other.status, 404,
        "another token's session must not be usable"
    );
}

#[test]
fn h004_delete_ends_the_session() {
    let srv = serve("004", &[]);
    let sid = initialize(srv.port);
    let del = request(srv.port, "DELETE", &[BEARER, ("Mcp-Session-Id", &sid)], "");
    assert!(
        del.status == 200 || del.status == 204,
        "DELETE: {}",
        del.status
    );
    let after = request(
        srv.port,
        "POST",
        &[BEARER, ("Mcp-Session-Id", &sid)],
        &rpc(2, "tools/list", json!({})),
    );
    assert_eq!(after.status, 404, "a deleted session is gone");
}

#[test]
fn h005_notifications_are_accepted_without_a_body() {
    let srv = serve("005", &[]);
    let sid = initialize(srv.port);
    let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string();
    let r = request(srv.port, "POST", &[BEARER, ("Mcp-Session-Id", &sid)], &note);
    assert_eq!(r.status, 202, "{}", r.body);
}

#[test]
fn h006_a_foreign_origin_is_refused() {
    let srv = serve("006", &[]);
    let init = rpc(
        1,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}}),
    );
    let evil = request(
        srv.port,
        "POST",
        &[BEARER, ("Origin", "https://evil.example")],
        &init,
    );
    assert_eq!(evil.status, 403, "DNS-rebinding guard: {}", evil.body);
    let local = format!("http://localhost:{}", srv.port);
    let ok = request(srv.port, "POST", &[BEARER, ("Origin", &local)], &init);
    assert_eq!(ok.status, 200, "a loopback origin is fine: {}", ok.body);
}

/// GET is the session's event stream (h012-h016): without a session it is
/// 400; methods other than GET, POST and DELETE are 405.
#[test]
fn h007_get_needs_a_session_and_other_methods_are_not_allowed() {
    let srv = serve("007", &[]);
    assert_eq!(request(srv.port, "GET", &[BEARER], "").status, 400);
    let put = request(srv.port, "PUT", &[BEARER], "");
    assert_eq!(put.status, 405);
    assert!(
        put.header("allow").is_some_and(|a| a.contains("GET")),
        "Allow names GET, POST, DELETE"
    );
}

#[test]
fn h008_bodies_are_read_whole_up_to_the_cap() {
    let srv = serve("008", &[]);
    let sid = initialize(srv.port);
    // ~200 KB — past the HTTP handler's single 64 KB read
    let big = "x".repeat(200_000);
    let put = tool(
        srv.port,
        &sid,
        2,
        "remember",
        json!({"subject": "admin", "type_name": "note", "properties": {"big": big}}),
    );
    let got = tool(
        srv.port,
        &sid,
        3,
        "get",
        json!({"subject": "admin", "koid": put["koid"]}),
    );
    assert_eq!(
        got["properties"]["big"].as_str().map(str::len),
        Some(200_000)
    );
    // Over the MCP wire cap: refused before the declared body is read.
    let mut s = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let head = format!(
        "POST /mcp HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer http-tok\r\nMcp-Session-Id: {sid}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        aikoql_ingestion::interchange::MAX_REQUEST_BYTES + 1
    );
    s.write_all(head.as_bytes()).unwrap();
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    assert_eq!(parse(&raw).status, 413);
}

#[test]
fn h008_silent_at_cap_body_times_out_and_the_listener_recovers() {
    let srv = serve("008-silent", &[]);
    for path in ["/mcp", "/api/v1/ontology/interchange/import"] {
        let mut s = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
        write!(
            s,
            "POST {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            aikoql_ingestion::interchange::MAX_REQUEST_BYTES
        )
        .unwrap();
        let mut raw = Vec::new();
        let started = Instant::now();
        s.read_to_end(&mut raw)
            .expect("silent body must be closed before client timeout");
        assert!(started.elapsed() < Duration::from_secs(8));
        assert_eq!(
            parse(&raw).status,
            408,
            "{path} must time out incomplete bodies"
        );
    }
    initialize(srv.port);
}

#[test]
fn h008_silent_connections_cannot_spawn_unbounded_handlers() {
    let srv = serve("008-slots", &[]);
    let mut held = Vec::new();
    for _ in 0..32 {
        let mut s = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        s.write_all(b"POST /mcp HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\n\r\n")
            .unwrap();
        held.push(s);
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut overflow = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
    overflow
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    overflow
        .write_all(b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut raw = Vec::new();
    let read = overflow.read_to_end(&mut raw);
    if raw.is_empty() {
        assert!(
            matches!(read, Ok(0))
                || matches!(
                    &read,
                    Err(e) if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                    )
                ),
            "a full listener must refuse the excess connection, got: {read:?}"
        );
    } else {
        assert_eq!(parse(&raw).status, 503);
    }
    drop(held);
    std::thread::sleep(Duration::from_millis(200));
    initialize(srv.port);
}

#[test]
fn configured_plaintext_connection_limit_releases_capacity() {
    const HEALTH: &[u8] = b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    for limit in [1, 2] {
        let config = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            config.path(),
            format!("[server]\nmax_http_connections = {limit}\n"),
        )
        .unwrap();
        let srv = serve(
            "configured-listener-capacity",
            &["--config", config.path().to_str().unwrap()],
        );
        let open = || {
            let socket = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            socket
        };
        let status = |mut socket: TcpStream| {
            let mut response = Vec::new();
            let read = socket.read_to_end(&mut response);
            assert!(!response.is_empty(), "expected an HTTP response: {read:?}");
            parse(&response).status
        };

        // Keep the admitted connections reading their request headers.
        let mut held: Vec<_> = (0..limit)
            .map(|_| {
                let mut socket = open();
                socket.write_all(&HEALTH[..HEALTH.len() - 2]).unwrap();
                socket
            })
            .collect();

        // The rejected socket receives a response without sending a request.
        assert_eq!(status(open()), 503, "limit {limit}");

        let mut released = held.pop().unwrap();
        released.write_all(b"\r\n").unwrap();
        assert_eq!(status(released), 200, "limit {limit}");
        let mut next = open();
        next.write_all(HEALTH).unwrap();
        assert_eq!(status(next), 200, "limit {limit}");
    }
}

#[test]
fn h009_the_endpoint_serves_over_https() {
    let srv = serve(
        "009",
        &[
            "--tls-cert",
            &fixture("server.pem"),
            "--tls-key",
            &fixture("server.key"),
        ],
    );
    let ca = std::fs::read(fixture("ca.pem")).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    for c in CertificateDer::pem_slice_iter(&ca) {
        roots.add(c.unwrap()).unwrap();
    }
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let conn =
        rustls::ClientConnection::new(Arc::new(cfg), ServerName::try_from("127.0.0.1").unwrap())
            .unwrap();
    let sock = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut tls = rustls::StreamOwned::new(conn, sock);
    let r = request_on(
        &mut tls,
        "POST",
        srv.port,
        &[BEARER],
        &rpc(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}}),
        ),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.header("mcp-session-id").is_some());
}

fn negotiated(port: u16, requested: &str) -> String {
    let r = request(
        port,
        "POST",
        &[BEARER],
        &rpc(
            1,
            "initialize",
            json!({"protocolVersion": requested, "capabilities": {}}),
        ),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["result"]["protocolVersion"]
        .as_str()
        .unwrap()
        .to_string()
}

/// The MCP version negotiation (the dispatcher's, shared by every
/// transport): a supported version is answered as requested; anything else
/// gets the newest supported one — the server no longer answers 2024-11-05
/// (which predates Streamable HTTP) to a client asking for a newer version.
#[test]
fn h010_initialize_negotiates_the_protocol_version() {
    let srv = serve("010", &[]);
    for v in ["2024-11-05", "2025-03-26", "2025-06-18"] {
        assert_eq!(negotiated(srv.port, v), v, "a supported version is echoed");
    }
    assert_eq!(
        negotiated(srv.port, "2099-01-01"),
        "2025-06-18",
        "an unknown one gets the newest supported"
    );
}

/// 2025-06-18: after initialize, an HTTP request carries
/// MCP-Protocol-Version; an unsupported value is 400.
#[test]
fn h011_an_unsupported_protocol_version_header_is_refused() {
    let srv = serve("011", &[]);
    let sid = initialize(srv.port);
    let list = rpc(2, "tools/list", json!({}));
    let ok = request(
        srv.port,
        "POST",
        &[
            BEARER,
            ("Mcp-Session-Id", &sid),
            ("MCP-Protocol-Version", "2025-06-18"),
        ],
        &list,
    );
    assert_eq!(ok.status, 200, "{}", ok.body);
    let bad = request(
        srv.port,
        "POST",
        &[
            BEARER,
            ("Mcp-Session-Id", &sid),
            ("MCP-Protocol-Version", "1999-01-01"),
        ],
        &list,
    );
    assert_eq!(bad.status, 400, "{}", bad.body);
}

/// An open GET /mcp event stream: SSE events as (id, JSON data).
struct Events {
    reader: std::io::BufReader<TcpStream>,
    status: u16,
}

fn open_stream(port: u16, sid: &str, last_event_id: Option<&str>) -> Events {
    open_stream_as(port, "http-tok", sid, last_event_id)
}

fn open_stream_as(port: u16, token: &str, sid: &str, last_event_id: Option<&str>) -> Events {
    use std::io::BufRead;
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let mut req = format!(
        "GET /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: text/event-stream\r\n\
         Authorization: Bearer {token}\r\nMcp-Session-Id: {sid}\r\n"
    );
    if let Some(id) = last_event_id {
        req.push_str(&format!("Last-Event-ID: {id}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    let mut reader = std::io::BufReader::new(s);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
            break; // end of the headers
        }
    }
    Events { reader, status }
}

#[test]
fn h008_event_streams_do_not_exhaust_ordinary_http_slots() {
    let srv = serve("008-stream-slots", &[]);
    let mut streams = Vec::new();
    for _ in 0..32 {
        let sid = initialize(srv.port);
        let events = open_stream(srv.port, &sid, None);
        assert_eq!(events.status, 200);
        streams.push(events);
    }
    let mut health_socket = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
    health_socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    health_socket
        .write_all(b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut health_raw = Vec::new();
    let _ = health_socket.read_to_end(&mut health_raw);
    let health = parse(&health_raw);
    assert_eq!(
        health.status, 200,
        "event streams must leave HTTP slots available"
    );
    let other = request(
        srv.port,
        "POST",
        &[("Authorization", "Bearer other-tok")],
        &rpc(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {},
             "clientInfo": {"name": "second-client", "version": "0"}}),
        ),
    );
    assert_eq!(other.status, 200, "other principals must retain MCP access");
}

impl Events {
    /// The next event (keep-alive comments skipped); None at EOF.
    fn next(&mut self) -> Option<(String, J)> {
        use std::io::BufRead;
        let (mut id, mut data) = (String::new(), String::new());
        let mut line = String::new();
        loop {
            line.clear();
            if self.reader.read_line(&mut line).ok()? == 0 {
                return None;
            }
            let l = line.trim_end_matches(['\r', '\n']);
            if l.is_empty() {
                if !data.is_empty() {
                    return Some((id, serde_json::from_str(&data).unwrap()));
                }
                continue;
            }
            if let Some(v) = l.strip_prefix("id: ") {
                id = v.to_string();
            } else if let Some(v) = l.strip_prefix("data: ") {
                data.push_str(v);
            }
        }
    }

    /// The next event whose method is `method`.
    fn next_method(&mut self, method: &str) -> (String, J) {
        loop {
            let (id, ev) = self
                .next()
                .unwrap_or_else(|| panic!("the stream ended before a {method}"));
            if ev["method"] == json!(method) {
                return (id, ev);
            }
        }
    }
}

fn remember_n(port: u16, sid: &str, n: usize) -> Vec<String> {
    (0..n)
        .map(|i| {
            tool(
                port,
                sid,
                100 + i as u64,
                "remember",
                json!({"subject": "admin", "type_name": "note", "properties": {"n": i}}),
            )["koid"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect()
}

/// A subscription's events reach the session's GET stream (they were
/// written into a per-request buffer and lost before).
#[test]
fn h012_subscription_events_arrive_on_the_get_stream() {
    let srv = serve("012", &[]);
    let sid = initialize(srv.port);
    let mut events = open_stream(srv.port, &sid, None);
    assert_eq!(events.status, 200, "GET /mcp opens the stream");
    let sub = request(
        srv.port,
        "POST",
        &[BEARER, ("Mcp-Session-Id", &sid)],
        &rpc(2, "notifications/subscribe", json!({"id": "sub-1"})),
    );
    assert_eq!(sub.status, 200, "{}", sub.body);
    assert_eq!(
        sub.json()["result"]["subscribed"],
        json!(true),
        "{}",
        sub.body
    );
    let koids = remember_n(srv.port, &sid, 1);
    let (_, ev) = events.next_method("notifications/notify");
    assert_eq!(ev["params"]["id"], json!("sub-1"));
    assert!(
        ev.to_string().contains(&koids[0]),
        "the event names the new object: {ev}"
    );
}

/// A streamed query's chunks after the first arrive on the GET stream.
#[test]
fn h013_stream_query_chunks_arrive_on_the_get_stream() {
    let srv = serve("013", &[]);
    let sid = initialize(srv.port);
    remember_n(srv.port, &sid, 130); // CHUNK_SIZE is 100: two chunks
    let mut events = open_stream(srv.port, &sid, None);
    let r = request(
        srv.port,
        "POST",
        &[BEARER, ("Mcp-Session-Id", &sid)],
        &rpc(
            3,
            "aikoql/stream",
            json!({"query": "MATCH note RETURN *", "subject": "admin"}),
        ),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let first = r.json();
    assert_eq!(first["result"]["chunk"], json!(0), "{first}");
    assert_eq!(first["result"]["total_chunks"], json!(2), "{first}");
    let (_, ev) = events.next_method("notifications/notify");
    assert_eq!(ev["params"]["chunk"], json!(1), "{ev}");
    assert_eq!(ev["params"]["done"], json!(true), "{ev}");
}

/// One stream per session: a newer GET takes the session over and the
/// older stream ends (a reconnecting client is never locked out by its own
/// half-dead connection, which the server only notices on its next write);
/// it needs a known session.
#[test]
fn h014_a_newer_stream_supersedes_the_older_one() {
    let srv = serve("014", &[]);
    let sid = initialize(srv.port);
    let mut first = open_stream(srv.port, &sid, None);
    assert_eq!(first.status, 200);
    let second = open_stream(srv.port, &sid, None);
    assert_eq!(second.status, 200, "a newer stream opens");
    assert!(first.next().is_none(), "and the older one ends");
    assert_eq!(
        open_stream(srv.port, "00ff00ff00ff00ff00ff00ff00ff00ff", None).status,
        404
    );
}

/// DELETE ends the session's stream.
#[test]
fn h015_delete_ends_the_stream() {
    let srv = serve("015", &[]);
    let sid = initialize(srv.port);
    let mut events = open_stream(srv.port, &sid, None);
    assert_eq!(events.status, 200, "the stream opened");
    let del = request(srv.port, "DELETE", &[BEARER, ("Mcp-Session-Id", &sid)], "");
    assert!(del.status == 200 || del.status == 204);
    assert!(
        events.next().is_none(),
        "the stream closes when its session ends"
    );
}

/// Last-Event-ID resumes after the last seen event: nothing repeats,
/// nothing sent while away is lost.
#[test]
fn h016_last_event_id_resumes_the_stream() {
    let srv = serve("016", &[]);
    let sid = initialize(srv.port);
    let sub = request(
        srv.port,
        "POST",
        &[BEARER, ("Mcp-Session-Id", &sid)],
        &rpc(2, "notifications/subscribe", json!({"id": "sub-r"})),
    );
    assert_eq!(sub.status, 200, "{}", sub.body);
    let mut events = open_stream(srv.port, &sid, None);
    let first = remember_n(srv.port, &sid, 1);
    let (seen, ev) = events.next_method("notifications/notify");
    assert!(ev.to_string().contains(&first[0]));
    drop(events); // the client goes away
    std::thread::sleep(Duration::from_millis(300));
    let later = tool(
        srv.port,
        &sid,
        50,
        "remember",
        json!({"subject": "admin", "type_name": "note", "properties": {"n": 99}}),
    )["koid"]
        .as_str()
        .unwrap()
        .to_string();
    let mut resumed = open_stream(srv.port, &sid, Some(&seen));
    assert_eq!(resumed.status, 200);
    let (id2, ev2) = resumed.next_method("notifications/notify");
    assert_ne!(id2, seen, "the last seen event is not repeated");
    assert!(
        ev2.to_string().contains(&later),
        "the event sent while away arrives: {ev2}"
    );
}

/// h017 — headers split across TCP reads (a slow client, or headers past
/// one segment, e.g. a long bearer token): Content-Length is in the
/// second piece, and the body must still be read whole.
#[test]
fn h017_headers_split_across_reads_still_carry_the_body() {
    let srv = serve("017", &[]);
    let body = rpc(
        1,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {},
         "clientInfo": {"name": "http-test", "version": "0"}}),
    );
    let mut s = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
    s.set_nodelay(true).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    s.write_all(b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthor")
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let rest = format!(
        "ization: Bearer http-tok\r\nAccept: application/json, text/event-stream\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(rest.as_bytes()).unwrap();
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    let r = parse(&raw);
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(
        r.json()["result"]["protocolVersion"].is_string(),
        "{}",
        r.body
    );
}

/// h018 — a TLS handshake on the plain-HTTP port (the image's healthcheck
/// tries https first, then http, within 3 s) is closed at once: reading on
/// for the end of headers would hold it until the read timeout.
#[test]
fn h018_a_tls_hello_on_the_plain_port_is_closed_at_once() {
    let srv = serve("018", &[]);
    let mut s = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    // the first bytes of a TLS 1.2/1.3 ClientHello record
    s.write_all(&[
        0x16, 0x03, 0x01, 0x02, 0x00, 0x01, 0x00, 0x01, 0xfc, 0x03, 0x03,
    ])
    .unwrap();
    let mut raw = Vec::new();
    let closed = s.read_to_end(&mut raw);
    assert!(
        closed.is_ok(),
        "the server held the connection open: {closed:?}"
    );
}

/// h019 — AG-12b: an HTTP session advertising `sampling` must not flip the
/// stdio-only sampling state (guard test: in this serve configuration the
/// deterministic fallback and the silent stdio stream pin the contract).
#[test]
fn h019_http_sampling_capability_does_not_leak_to_the_stdio_transport() {
    struct Guard(Child, PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
            let _ = std::fs::remove_dir_all(&self.1);
        }
    }
    let (db, port) = (tmp("sampling-leak"), free_port());
    let mut guard = Guard(
        Command::new(bin())
            .arg("serve")
            .args(["--metrics-addr", &format!("127.0.0.1:{port}")])
            .args(["--tcp-token", "http-tok::admin"])
            .arg(&db)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn aikoql serve"),
        db,
    );
    // a server with every default model installed (embedder, reranker, entity tagger) takes several seconds to start, more under a parallel test run
    let deadline = Instant::now() + Duration::from_secs(90);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "server never listened on {port}");
        std::thread::sleep(Duration::from_millis(50));
    }
    // a reader thread turns the stdio client's stdout into a line channel,
    // so the test sees a leaked frame without waiting for EOF
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let out = guard.0.stdout.take().unwrap();
    std::thread::spawn(move || {
        let mut r = std::io::BufReader::new(out);
        let mut line = String::new();
        loop {
            line.clear();
            match r.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.send(line.clone()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let r = request(
        port,
        "POST",
        &[BEARER],
        &rpc(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {"sampling": {}}}),
        ),
    );
    assert_eq!(r.status, 200, "initialize: {}", r.body);
    let sid = r.header("mcp-session-id").expect("session id").to_string();
    let sid2 = sid.clone();
    let req = rpc(
        2,
        "tools/call",
        json!({"name": "summarize_conversation", "arguments": {
            "subject": "admin", "conversation_id": "conv-1",
            "messages": [{"speaker": "a", "ts_ms": 1, "text": "we ship friday"}],
            "evidence": [{"source_artifact": "test", "method": "llm_inference"}]}}),
    );
    let call = std::thread::spawn(move || {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        request_on(
            &mut s,
            "POST",
            port,
            &[BEARER, ("Mcp-Session-Id", &sid2)],
            &req,
        )
    });
    // buggy: sampling/createMessage appears on the stdio stream within seconds
    match rx.recv_timeout(Duration::from_secs(3)) {
        Ok(line) if line.contains("sampling/createMessage") => {
            panic!("sampling leaked to the stdio transport: {line:?}")
        }
        Ok(line) => panic!("unexpected frame on the stdio client's stream: {line:?}"),
        Err(_) => {} // the stdio client stayed silent — correct
    }
    let call = call.join().unwrap();
    assert_eq!(
        call.status, 200,
        "the deterministic summary answers: {}",
        call.body
    );
    assert!(
        call.body.contains("aikoql:conversation_summary"),
        "the deterministic summary, not a sampling wait: {}",
        call.body
    );
    let _ = sid;
}

#[test]
fn h020_the_studio_page_is_served_with_framing_and_referrer_hardening() {
    let srv = serve("020", &[]);
    for path in ["/studio", "/", "/studio-next", "/studio-next/"] {
        let mut s = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        s.write_all(format!("GET {path} HTTP/1.0\r\nHost: x\r\n\r\n").as_bytes())
            .unwrap();
        let mut raw = Vec::new();
        let _ = s.read_to_end(&mut raw);
        let r = parse(&raw);
        assert_eq!(r.status, 200, "{path}");
        let csp = r
            .header("content-security-policy")
            .unwrap_or_else(|| panic!("{path}: no Content-Security-Policy"));
        for d in [
            "frame-ancestors 'none'",
            "base-uri 'none'",
            "object-src 'none'",
            "form-action 'self'",
        ] {
            assert!(csp.contains(d), "{path}: CSP lacks {d}: {csp}");
        }
        for d in [
            "default-src 'self'",
            "script-src 'self';",
            "connect-src 'self'",
        ] {
            assert!(csp.contains(d), "{path}: CSP lacks {d}: {csp}");
        }
        assert!(
            !csp.contains("script-src 'self' 'unsafe-inline'"),
            "{path}: {csp}"
        );
        assert_eq!(r.header("x-frame-options"), Some("DENY"), "{path}");
        assert_eq!(r.header("referrer-policy"), Some("no-referrer"), "{path}");
        assert_eq!(
            r.header("x-content-type-options"),
            Some("nosniff"),
            "{path}"
        );
    }
}

#[test]
fn h021_the_vendored_studio_next_assets_are_served_from_the_binary() {
    let srv = serve("021", &[]);
    let get = |path: &str| {
        let mut s = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        s.write_all(format!("GET {path} HTTP/1.0\r\nHost: x\r\n\r\n").as_bytes())
            .unwrap();
        let mut raw = Vec::new();
        let _ = s.read_to_end(&mut raw);
        parse(&raw)
    };
    for (path, content_type, marker) in [
        (
            "/studio-next/assets/app.js",
            "application/javascript",
            "aikoql.studio.theme",
        ),
        (
            "/studio-next/assets/app.css",
            "text/css",
            "prefers-color-scheme:light",
        ),
        (
            "/studio-next/vis-network.js",
            "application/javascript",
            "vis",
        ),
    ] {
        let r = get(path);
        assert_eq!(r.status, 200, "{path}");
        assert!(
            r.header("content-type")
                .is_some_and(|c| c.starts_with(content_type)),
            "{path}: {:?}",
            r.header("content-type")
        );
        assert!(r.body.contains(marker), "{path}: missing {marker}");
    }
    for path in [
        "/studio/assets/editor.js",
        "/studio/assets/vis-network.js",
        "/studio/assets/app.js",
        "/studio-next/assets/nope.js",
    ] {
        assert_eq!(get(path).status, 404, "{path}");
    }
}

/// MEM-AGENT over Streamable HTTP (Codex review of #49): a `--tcp-token`
/// that names its agent (`agent=NAME`) is that agent over HTTP too. The HTTP
/// caller used to be the fixed `http-agent`, so two named agents in one
/// tenant were one principal again and a private memory was shared.
#[test]
fn h030_a_token_names_its_agent_over_http_too() {
    let srv = serve(
        "030",
        &[
            "--tcp-token",
            "alice-tok:acme:editor,agent=alice",
            "--tcp-token",
            "bob-tok:acme:editor,agent=bob",
        ],
    );
    let open = |token: &str| -> String {
        let auth = format!("Bearer {token}");
        let r = request(
            srv.port,
            "POST",
            &[("Authorization", &auth)],
            &rpc(
                1,
                "initialize",
                json!({"protocolVersion": "2025-06-18", "capabilities": {},
                       "clientInfo": {"name": "http-test", "version": "0"}}),
            ),
        );
        assert_eq!(r.status, 200, "initialize: {}", r.body);
        r.header("mcp-session-id").expect("session id").to_string()
    };
    let call = |token: &str, sid: &str, id: u64, args: J| -> J {
        let auth = format!("Bearer {token}");
        let r = request(
            srv.port,
            "POST",
            &[("Authorization", &auth), ("Mcp-Session-Id", sid)],
            &rpc(
                id,
                "tools/call",
                json!({"name": "agent_memory", "arguments": args}),
            ),
        );
        assert_eq!(r.status, 200, "agent_memory: {}", r.body);
        let text = r.json()["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no text: {}", r.body))
            .to_string();
        serde_json::from_str(&text).unwrap()
    };
    let (alice, bob) = (open("alice-tok"), open("bob-tok"));
    call(
        "alice-tok",
        &alice,
        2,
        json!({"key": "plan", "value": "alice-only", "ttl": 3600}),
    );
    let own = call("alice-tok", &alice, 3, json!({}));
    assert_eq!(own["count"], 1, "alice reads her own memory: {own}");
    // bob asks for himself, then names alice outright: both see nothing of hers
    for args in [json!({}), json!({"agent_id": "alice"})] {
        let theirs = call("bob-tok", &bob, 4, args.clone());
        assert_eq!(
            theirs["count"], 0,
            "bob must not read alice's private memory ({args}): {theirs}"
        );
    }
}

/// POLICY-ENF governance (Codex review of #49): a Deny overrides ownership
/// and admin, and `deploy_policy` is a developer capability — so a developer
/// could lock every admin out (an untenanted Deny binds every tenant).
/// Deploying a Deny is therefore an admin act; an Allow stays a developer's.
#[test]
fn h031_only_an_admin_may_deploy_a_deny_policy() {
    let srv = serve("031", &["--tcp-token", "dev-tok:acme:developer"]);
    let open = |token: &str| -> String {
        let auth = format!("Bearer {token}");
        let r = request(
            srv.port,
            "POST",
            &[("Authorization", &auth)],
            &rpc(
                1,
                "initialize",
                json!({"protocolVersion": "2025-06-18", "capabilities": {},
                       "clientInfo": {"name": "http-test", "version": "0"}}),
            ),
        );
        assert_eq!(r.status, 200, "initialize: {}", r.body);
        r.header("mcp-session-id").expect("session id").to_string()
    };
    let deploy = |token: &str, sid: &str, name: &str, effect: &str| -> String {
        let auth = format!("Bearer {token}");
        let r = request(
            srv.port,
            "POST",
            &[("Authorization", &auth), ("Mcp-Session-Id", sid)],
            &rpc(
                2,
                "tools/call",
                json!({"name": "deploy_policy", "arguments": {
                    "name": name, "effect": effect, "principal": "admin",
                    "action": "*", "resource_type": "*"}}),
            ),
        );
        assert_eq!(r.status, 200, "deploy_policy: {}", r.body);
        r.body
    };
    let (dev, admin) = (open("dev-tok"), open("http-tok"));
    let refused = deploy("dev-tok", &dev, "lock-admin-out", "deny");
    assert!(
        refused.contains("admin") && refused.to_lowercase().contains("deny"),
        "a developer must not deploy a Deny: {refused}"
    );
    let allow = deploy("dev-tok", &dev, "dev-allow", "allow");
    assert!(
        allow.contains("koid"),
        "a developer may still deploy an Allow: {allow}"
    );
    let ok = deploy("http-tok", &admin, "admin-deny", "deny");
    assert!(ok.contains("koid"), "an admin may deploy a Deny: {ok}");
}

/// One JSON-RPC call as the holder of `token`, in session `sid` (None: initialize).
fn call_as(port: u16, token: &str, sid: Option<&str>, id: u64, method: &str, params: J) -> Resp {
    let auth = format!("Bearer {token}");
    let mut headers = vec![("Authorization", auth.as_str())];
    if let Some(sid) = sid {
        headers.push(("Mcp-Session-Id", sid));
    }
    request(port, "POST", &headers, &rpc(id, method, params))
}

fn open_as(port: u16, token: &str) -> String {
    let r = call_as(
        port,
        token,
        None,
        1,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {},
               "clientInfo": {"name": "http-test", "version": "0"}}),
    );
    assert_eq!(r.status, 200, "initialize as {token}: {}", r.body);
    r.header("mcp-session-id").expect("session id").to_string()
}

/// R68-F1: `notifications/subscribe` streams every write in the store (koid,
/// actor, note, audit hash) and replays the history before it. Over the
/// network only a platform admin (the admin role, no tenant) may open one: a
/// developer, a viewer or a tenant's admin would read other tenants' writes
/// and properties their policies hide. Ack and unsubscribe are gated alike.
#[test]
fn h040_only_a_platform_admin_may_subscribe_to_every_write() {
    let srv = serve(
        "040",
        &[
            "--tcp-token",
            "dev-tok::developer",
            "--tcp-token",
            "view-tok::viewer",
            "--tcp-token",
            "acme-tok:acme:admin",
        ],
    );
    // a write exists before anyone subscribes, so a replay would carry it
    let admin = open_as(srv.port, "http-tok");
    remember_n(srv.port, &admin, 1);
    for token in ["dev-tok", "view-tok", "acme-tok"] {
        let sid = open_as(srv.port, token);
        for (n, method, params) in [
            (
                2,
                "notifications/subscribe",
                json!({"id": format!("{token}-sub")}),
            ),
            (3, "notifications/ack", json!({"id": "x", "seq": 1})),
            (4, "notifications/unsubscribe", json!({"id": "x"})),
        ] {
            let r = call_as(srv.port, token, Some(&sid), n, method, params);
            assert_eq!(r.status, 200, "{}", r.body);
            let body = r.json();
            assert!(
                body.get("error").is_some() && body.get("result").is_none(),
                "{token} must be refused {method}: {}",
                r.body
            );
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap_or("")
                    .contains("admin"),
                "the refusal names who may: {}",
                r.body
            );
        }
    }
    let ok = call_as(
        srv.port,
        "http-tok",
        Some(&admin),
        5,
        "notifications/subscribe",
        json!({"id": "platform-sub"}),
    );
    assert_eq!(
        ok.json()["result"]["subscribed"],
        json!(true),
        "{}",
        ok.body
    );
}

/// R68-F1 follow-up: a subscription id is the caller's own. It was one name
/// for the whole kernel, so another principal could take over a stream (and
/// its replay) by subscribing under the same id, or stop it by unsubscribing.
#[test]
fn h041_a_subscription_id_belongs_to_the_principal_that_chose_it() {
    let srv = serve(
        "041",
        &[
            "--tcp-token",
            "alice-tok::admin,agent=alice",
            "--tcp-token",
            "bob-tok::admin,agent=bob",
        ],
    );
    let alice = open_as(srv.port, "alice-tok");
    let mut events = open_stream_as(srv.port, "alice-tok", &alice, None);
    assert_eq!(events.status, 200);
    let r = call_as(
        srv.port,
        "alice-tok",
        Some(&alice),
        2,
        "notifications/subscribe",
        json!({"id": "shared"}),
    );
    assert_eq!(r.json()["result"]["subscribed"], json!(true), "{}", r.body);

    let bob = open_as(srv.port, "bob-tok");
    let r = call_as(
        srv.port,
        "bob-tok",
        Some(&bob),
        2,
        "notifications/subscribe",
        json!({"id": "shared"}),
    );
    assert_eq!(
        r.json()["result"]["subscribed"],
        json!(true),
        "bob gets his own: {}",
        r.body
    );
    let r = call_as(
        srv.port,
        "bob-tok",
        Some(&bob),
        3,
        "notifications/unsubscribe",
        json!({"id": "shared"}),
    );
    assert!(r.json().get("result").is_some(), "{}", r.body);
    let r = call_as(
        srv.port,
        "bob-tok",
        Some(&bob),
        4,
        "resources/unsubscribe",
        json!({"uri": "aikoql://types"}),
    );
    assert_eq!(r.status, 200, "{}", r.body);

    // alice's stream still carries her write, under her id
    let r = call_as(
        srv.port,
        "alice-tok",
        Some(&alice),
        9,
        "tools/call",
        json!({"name": "remember", "arguments": {"type_name": "note", "properties": {"n": 1}}}),
    );
    let text = r.json()["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let koid = serde_json::from_str::<J>(&text).unwrap_or(J::Null)["koid"]
        .as_str()
        .map(String::from)
        .unwrap_or_else(|| panic!("remember as alice: {}", r.body));
    let (_, ev) = events.next_method("notifications/notify");
    assert_eq!(ev["params"]["id"], json!("shared"), "{ev}");
    assert!(ev.to_string().contains(&koid), "{ev}");
}

/// AIKOQL-003: HTTP /mcp refuses an argument a tool does not declare (-32602, INVALID_ARGUMENT).
#[test]
fn an_undeclared_tool_argument_is_invalid_argument_over_http() {
    let srv = serve("a003", &[]);
    let sid = initialize(srv.port);
    let r = request(
        srv.port,
        "POST",
        &[BEARER, ("Mcp-Session-Id", &sid)],
        &rpc(
            2,
            "tools/call",
            json!({"name": "health", "arguments": {"no_such_argument": 1}}),
        ),
    );
    let j = r.json();
    assert_eq!(j["error"]["code"], -32602, "{}", r.body);
    assert_eq!(j["error"]["data"]["code"], "INVALID_ARGUMENT", "{}", r.body);
}

/// AIKOQL-005: HTTP /mcp refuses remember with a provenance tag (-32602, INVALID_ARGUMENT).
#[test]
fn a005_provenance_tags_are_invalid_argument_over_http() {
    let srv = serve("a005-tags", &[]);
    let sid = initialize(srv.port);
    let r = request(
        srv.port,
        "POST",
        &[BEARER, ("Mcp-Session-Id", &sid)],
        &rpc(
            2,
            "tools/call",
            json!({"name": "remember", "arguments": {"type_name": "Note",
                   "properties": {"_draft": 1}, "tags": ["imported", "source:sqlite"]}}),
        ),
    );
    let j = r.json();
    assert_eq!(j["error"]["code"], -32602, "{}", r.body);
    assert_eq!(j["error"]["data"]["code"], "INVALID_ARGUMENT", "{}", r.body);
}

/// Over HTTP /mcp a call naming a tenant its token does not carry is refused (ACCESS_DENIED,
/// -32001) before the call runs, on tools/call (also inside a batch) and on resources/read, and audited once each; the
/// refusal never echoes more than the caller's own argument.
#[test]
fn a_tenant_the_token_does_not_carry_is_refused_over_http() {
    let srv = serve("tenant", &[]);
    let sid = initialize(srv.port);
    let call = |id: u64, method: &str, params: J| {
        let r = request(
            srv.port,
            "POST",
            &[BEARER, ("Mcp-Session-Id", &sid)],
            &rpc(id, method, params),
        );
        assert_eq!(r.status, 200, "{method}: {}", r.body);
        r.json()
    };
    let denied = |r: &J, what: &str| {
        assert_eq!(r["error"]["code"], -32001, "{what}: {r}");
        assert_eq!(r["error"]["data"]["code"], "ACCESS_DENIED", "{what}: {r}");
    };
    let r = call(
        2,
        "tools/call",
        json!({"name": "get", "arguments": {"koid": "01a2", "tenant": "acme", "zz": 1}}),
    );
    denied(&r, "get");
    let r = call(
        3,
        "tools/call",
        json!({"name": "batch", "arguments": {"operations": [
            {"op": "remember", "type_name": "n", "properties": {}, "tenant": "acme"}
        ]}}),
    );
    denied(&r, "batch");
    let r = call(
        4,
        "resources/read",
        json!({"uri": "aikoql://ko/01a2", "tenant": "acme"}),
    );
    denied(&r, "resources/read");
    // each refusal is audited exactly once, on every path (the audit log sits beside the db)
    let log =
        std::fs::read_to_string(format!("{}.audit.log", srv.db.display())).unwrap_or_default();
    let denials = log
        .lines()
        .filter(|l| l.contains("\"denied:tenant\""))
        .count();
    assert_eq!(denials, 3, "three refusals, audited once each: {log}");
    // the session itself still works after the refusals
    let ok = tool(
        srv.port,
        &sid,
        5,
        "remember",
        json!({"subject": "admin", "type_name": "note", "properties": {"n": 7}}),
    );
    assert!(ok["koid"].is_string(), "{ok}");
}

#[test]
fn current_and_cited_session_memories_use_the_active_http_run() {
    let memory = tmp("memory-run-dir");
    let models = memory.join("empty-models");
    let srv = serve(
        "memory-active-run",
        &[
            "--memory-dir",
            memory.to_str().unwrap(),
            "--model-dir",
            models.to_str().unwrap(),
            "--embedding-provider",
            "candle",
        ],
    );
    let first = initialize(srv.port);
    let second = initialize(srv.port);
    tool(
        srv.port,
        &first,
        2,
        "session_init",
        json!({"run_id":"draft-run"}),
    );
    tool(
        srv.port,
        &second,
        2,
        "session_init",
        json!({"run_id":"review-run"}),
    );
    let stored = tool(
        srv.port,
        &first,
        3,
        "memory_store",
        json!({
            "name":"draft", "description":"draft handoff", "content":"Original draft", "scope":"session"
        }),
    );
    assert_eq!(stored["version"], 1, "{stored}");
    for (id, args) in [
        (4, json!({"koid":stored["koid"]})),
        (5, json!({"koid":stored["koid"],"version":1})),
    ] {
        let own = tool(srv.port, &first, id, "get", args.clone());
        assert_eq!(own["version"], 1, "{own}");
        let other = tool(srv.port, &second, id, "get", args);
        assert_eq!(other["error"]["code"], "NOT_FOUND", "{other}");
    }
    drop(srv);
    std::fs::remove_dir_all(&memory).unwrap();
}

#[test]
fn cli_mcp_check_verifies_transport_authentication_and_memory_tools() {
    let srv = serve("mcp-check", &["--tool-profile", "code-memory"]);
    let endpoint = format!("http://127.0.0.1:{}/mcp", srv.port);
    let probe = |token: &str| {
        Command::new(bin())
            .args(["mcp-check", &endpoint])
            .env("AIKOQL_MCP_BEARER_TOKEN", token)
            .output()
            .unwrap()
    };
    let denied = probe("wrong-probe-token");
    assert!(!denied.status.success());
    let reason = String::from_utf8_lossy(&denied.stderr);
    assert!(reason.contains("401") || reason.contains("403"), "{reason}");
    assert!(!reason.contains("wrong-probe-token"));
    let accepted = probe("http-tok");
    assert!(
        accepted.status.success(),
        "{}",
        String::from_utf8_lossy(&accepted.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&accepted.stdout).unwrap();
    assert_eq!(report["connected"], true);
    assert_eq!(report["advertised_on_first_page"]["recall"], true);
    assert_eq!(report["advertised_on_first_page"]["agent_memory"], true);
    assert_eq!(report["advertised_on_first_page"]["memory_store"], true);
}

#[test]
#[cfg(feature = "embedding-openai")]
fn cli_memory_doctor_checks_existing_workstream_evidence_without_writing() {
    let repo = tempfile::tempdir().unwrap();
    let memory = repo.path().join("mirrors");
    let srv = serve(
        "memory-doctor",
        &[
            "--tool-profile",
            "code-memory",
            "--tcp-token",
            "onboarding-agent-token:pilot-tenant:agent",
            "--memory-dir",
            memory.to_str().unwrap(),
            "--embedding-provider",
            "http",
            "--embedding-base-url",
            "http://127.0.0.1:9",
            "--embedding-model",
            "diagnostic-model",
        ],
    );
    let endpoint = format!("http://127.0.0.1:{}/mcp", srv.port);
    let bind = Command::new(bin())
        .current_dir(repo.path())
        .args([
            "memory",
            "init",
            "--endpoint",
            &endpoint,
            "--workstream",
            "release",
        ])
        .output()
        .unwrap();
    assert!(
        bind.status.success(),
        "{}",
        String::from_utf8_lossy(&bind.stderr)
    );

    let bearer = ("Authorization", "Bearer onboarding-agent-token");
    let sid = initialize_with(srv.port, bearer);
    let stored = tool_with(
        srv.port,
        &sid,
        bearer,
        2,
        "memory_store",
        json!({
            "name":"regional-routing",
            "description":"Zephyr routing",
            "content":"Zephyr uses regional routing.",
            "workstream":"release",
            "scope":"private",
            "trust":"user",
        }),
    );
    let evidence = stored["koid"].as_str().expect("stored KOID");
    let before = tool_with(srv.port, &sid, bearer, 3, "health", json!({}));

    let caller = tempfile::tempdir().unwrap();
    std::fs::write(
        repo.path().join(".mcp.json"),
        json!({"mcpServers":{"aikoql":{"type":"http","url":endpoint,"headers":{"Authorization":"Bearer ${AIKOQL_MCP_TOKEN}"}}}}).to_string(),
    )
    .unwrap();
    let doctor = |koid: &str| {
        Command::new(bin())
            .current_dir(caller.path())
            .env("CLAUDE_CONFIG_DIR", caller.path())
            .env("AIKOQL_MCP_TOKEN", "onboarding-agent-token")
            .args([
                "memory",
                "doctor",
                "--repository",
                repo.path().to_str().unwrap(),
                "--client",
                "claude-code",
                "--token-env",
                "AIKOQL_MCP_TOKEN",
                "--endpoint",
                &endpoint,
                "--query",
                "Zephyr routing",
                "--expect-koid",
                koid,
            ])
            .output()
            .unwrap()
    };
    let output = doctor(evidence);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: J = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["discovery"]["workstream_support"], true);
    assert_eq!(report["workspace_workstream"], "release");
    assert_eq!(report["client_configuration"]["state"], "configured");
    assert_eq!(report["discovery"]["evidence"]["found"], true);
    assert_eq!(report["embedding_provider"], "http");
    assert_eq!(report["embedding_model"], "diagnostic-model");
    assert!(report["discovery"]["evidence"]["retrieval_latency_ms"].is_number());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("onboarding-agent-token"));
    let absent = doctor("00000000000000000000000000000000");
    assert!(!absent.status.success());
    assert!(String::from_utf8_lossy(&absent.stderr).contains("expected evidence"));
    let after = tool_with(srv.port, &sid, bearer, 4, "health", json!({}));
    assert_eq!(
        after["journal_seq"], before["journal_seq"],
        "read-only probe changed the journal"
    );
}
