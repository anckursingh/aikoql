//! P5-M11 (ND-11) — standalone database server: lifecycle + KOQL protocol.
//! sv000–011.
//!
//! The server is the repo-built `aikoql` binary (a plain-TCP listener
//! speaking framed JSON-RPC). The contract (docs/server-contract.md):
//! KOQL methods ride the same framed transport as MCP behind the same
//! fail-closed token gate; `shutdown` drains in-flight requests (cancelling
//! stragglers) and exits zero; every acked write is durable across clean
//! shutdown AND hard kill (the per-batch group-commit fsync is the
//! durability mechanism — no separate flush call exists); framing errors
//! are answered with -32700 or a dropped connection, never a crash.
//!
//! Observable contract pinned here:
//! - sv000 the contract doc exists and names the whole surface
//! - sv001 clean shutdown: `shutdown` → EOF → exit 0, zero-loss reopen
//! - sv002 restart recovery: a second server process sees the first's writes
//! - sv003 multiple clients: concurrent sessions are isolated, and
//!   --max-connections rejects the overflow connection with -32000
//! - sv004 authentication: unauthenticated/bad-token fail-closed (-32001 +
//!   drop); serve without --tcp-token exits 2
//! - sv005 authorization: KOQL queries are tenant-scoped by the verified
//!   token — one tenant never sees another's objects
//! - sv006 malformed frames: parse garbage → -32700 and the connection
//!   survives; an oversized line drops the connection; the server stays up
//! - sv007 cancellation: client disconnect cancels the in-flight query (the
//!   P5-M4 token) and the server keeps serving
//! - sv008 backpressure: a slow client never stalls or bloats the server —
//!   concurrent clients complete, oversized frames are rejected
//! - sv009 graceful shutdown mid-query: drain cancels parked queries and
//!   exits zero; acked writes survive
//! - sv010 crash recovery: a hard-killed server loses nothing that was
//!   acked (child-kill, rule 5)
//! - sv011 MCP transaction tools (the P5-M10 deferral): begin/stage/commit/
//!   rollback through tools/call with a server-side handle registry
//! - sv014 metrics-only serve (S-12): `serve --metrics-addr` with stdin at
//!   EOF must keep the HTTP surface up instead of exiting clean like stdio
//!
//! The binary must be built first: `cargo build --bin aikoql`
//! (cargo test does NOT build bins — the txn_crasher trap).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aikoql_kernel::*;
use serde_json::{json, Value as J};

// T-72 (POC-4): TLS sweep for scratch DBs + audit sidecars.
mod common;

// --- helpers ------------------------------------------------------------------

static PORT_SEQ: AtomicU64 = AtomicU64::new(0);

fn server_bin() -> PathBuf {
    let mut exe = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    exe.push("../../../../target/debug/aikoql");
    #[cfg(windows)]
    exe.set_extension("exe");
    assert!(
        exe.exists(),
        "aikoql binary not built at {:?}; run `cargo build --bin aikoql` first",
        exe
    );
    exe
}

fn free_port() -> u16 {
    // A mostly-free port: bind :0, read the port, drop the listener. The
    // server child retries are bounded by the connect deadline below.
    let l = TcpListener::bind("127.0.0.1:0").expect("bind :0");
    let port = l.local_addr().unwrap().port();
    drop(l);
    port
}

fn tmp_db(name: &str) -> PathBuf {
    let mut db = std::env::temp_dir();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    db.push(format!(
        "aikoql_sv_{name}_{}_{}.redb",
        std::process::id(),
        stamp
    ));
    let _ = std::fs::remove_dir_all(&db); // v2 database = directory
    common::register_temp_path(&db);
    db
}

fn tmp_marker(name: &str) -> PathBuf {
    let mut m = std::env::temp_dir();
    let seq = PORT_SEQ.fetch_add(1, Ordering::Relaxed);
    m.push(format!(
        "aikoql_sv_{name}_{}_{}.marker",
        std::process::id(),
        seq
    ));
    let _ = std::fs::remove_file(&m);
    common::register_temp_path(&m);
    m
}

fn hard_kill(child: &Child) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &child.id().to_string()])
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("kill")
            .args(["-9", &child.id().to_string()])
            .status();
    }
}

/// A spawned server child. Drop hard-kills a still-running child — without
/// this a panicked test leaks the process, and on Windows the leaked child
/// keeps the harness pipe open (the suite then never finishes).
struct Server {
    child: Child,
    port: u16,
}

impl Server {
    fn spawn(db: &std::path::Path, tokens: &[&str], extra: &[&str]) -> Self {
        let port = free_port();
        let mut cmd = Command::new(server_bin());
        cmd.arg("serve")
            .arg("--listen")
            .arg(format!("127.0.0.1:{port}"));
        for t in tokens {
            cmd.arg("--tcp-token").arg(t);
        }
        for e in extra {
            cmd.arg(e);
        }
        cmd.arg(db).stdout(Stdio::null()).stderr(Stdio::null());
        let child = cmd.spawn().expect("spawn aikoql serve");
        Server { child, port }
    }

    fn spawn_env(
        db: &std::path::Path,
        tokens: &[&str],
        extra: &[&str],
        envs: &[(&str, &str)],
    ) -> Self {
        let port = free_port();
        let mut cmd = Command::new(server_bin());
        cmd.arg("serve")
            .arg("--listen")
            .arg(format!("127.0.0.1:{port}"));
        for t in tokens {
            cmd.arg("--tcp-token").arg(t);
        }
        for e in extra {
            cmd.arg(e);
        }
        cmd.arg(db).stdout(Stdio::null()).stderr(Stdio::null());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let child = cmd.spawn().expect("spawn aikoql serve");
        Server { child, port }
    }

    fn port(&self) -> u16 {
        self.port
    }

    /// Wait for a graceful exit and assert it was zero.
    fn stop(&mut self, what: &str) {
        let st = wait_exit(&mut self.child, what);
        assert!(st.success(), "{what} must exit 0, got {st}");
    }

    /// Hard-kill the child (crash windows — sv010).
    fn crash(&mut self, what: &str) {
        hard_kill(&self.child);
        let st = self.child.wait().expect("reap child");
        assert!(
            !st.success(),
            "{what}: child should have been killed, not exited"
        );
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            hard_kill(&self.child);
            let _ = self.child.wait();
        }
    }
}

/// Connect with a deadline — the server takes a beat to bind + accept.
/// Every stream carries a read timeout so a missing frame can never hang
/// the suite (a missing frame is the expected RED state).
fn connect(port: u16) -> TcpStream {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => {
                s.set_read_timeout(Some(Duration::from_secs(30)))
                    .expect("read timeout");
                return s;
            }
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("server on {port} never accepted: {e}"),
        }
    }
}

struct Client {
    stream: TcpStream,
    reader: BufReader<std::net::TcpStream>,
    next_id: u64,
}

impl Client {
    fn new(port: u16, token: &str) -> Self {
        let stream = connect(port);
        let reader = BufReader::new(stream.try_clone().unwrap());
        let mut c = Client {
            stream,
            reader,
            next_id: 1,
        };
        c.init(token);
        c
    }

    fn send(&mut self, method: &str, params: J) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.stream, "{frame}").expect("write frame");
        self.stream.flush().expect("flush frame");
        id
    }

    /// Read one response frame (a single line). None = EOF.
    fn recv(&mut self) -> Option<J> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => serde_json::from_str(line.trim()).ok(),
            Err(_) => None,
        }
    }

    /// Send + read the matching response frame. Only a frame carrying
    /// `result` or `error` counts as the response — a stray frame with the
    /// right id but neither key (an echo, a racing notification) is skipped
    /// and the read keeps waiting for the real reply.
    fn call(&mut self, method: &str, params: J) -> J {
        let id = self.send(method, params);
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            assert!(Instant::now() < deadline, "no response to {method} in 30s");
            match self.recv() {
                Some(f)
                    if f.get("id").and_then(|i| i.as_u64()) == Some(id)
                        && (f.get("result").is_some() || f.get("error").is_some()) =>
                {
                    return f;
                }
                Some(_) => continue,
                None => panic!("connection EOF awaiting {method} response"),
            }
        }
    }

    /// Like `call`, but the server closing the connection instead of answering is a normal outcome (None).
    fn call_or_eof(&mut self, method: &str, params: J) -> Option<J> {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        // a connection the server already closed refuses the write: that is the same outcome as an EOF
        if writeln!(self.stream, "{frame}").is_err() || self.stream.flush().is_err() {
            return None;
        }
        self.recv()
    }

    fn init(&mut self, token: &str) {
        let r = self.call("initialize", json!({"token": token}));
        assert!(r.get("result").is_some(), "initialize failed: {r}");
    }
}

fn result_of(f: &J) -> &J {
    f.get("result")
        .unwrap_or_else(|| panic!("expected result frame, got {f}"))
}

fn error_code(f: &J) -> Option<i64> {
    f.get("error")
        .and_then(|e| e.get("code"))
        .and_then(|c| c.as_i64())
}

/// Poll the child until it exits; hard-kill if the deadline passes.
fn wait_exit(child: &mut Child, what: &str) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(st) = child.try_wait().expect("try_wait") {
            return st;
        }
        assert!(Instant::now() < deadline, "{what} never exited");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_marker(marker: &std::path::Path, server: &mut Server, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if marker.exists() {
            return;
        }
        if Instant::now() > deadline {
            let died = server.child.try_wait().ok().flatten();
            server.crash(what);
            panic!(
                "{what} never reached its marker (marker {:?} absent); child status: {died:?}",
                marker
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Reopen the store after a hard kill (Windows may release the directory
/// lock a beat after taskkill — the txn_contract retry pattern).
fn reopen_after_kill(path: &std::path::Path) -> Kernel {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(engine) = aikoql_storage_v2::AikoqlStorageEngineV2::open(path) {
            if let Ok(k) = Kernel::open(Arc::new(engine), Arc::new(SystemClock), 0xBEEF) {
                return k;
            }
        }
        assert!(
            Instant::now() <= deadline,
            "store must reopen after a hard kill (fail-safe)"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

// The server's default backend on a fresh path is aikoql-v2 (a database
// DIRECTORY, not a redb file) — the reopen helper must match that format.
fn reopen(path: &std::path::Path) -> Kernel {
    let engine = aikoql_storage_v2::AikoqlStorageEngineV2::open(path).expect("reopen store");
    Kernel::open(Arc::new(engine), Arc::new(SystemClock), 0xBEEF).expect("reopen kernel")
}

fn node_count(k: &Kernel) -> usize {
    k.type_koids("Node").expect("type_koids").len()
}

fn create_node(c: &mut Client, i: i64) -> J {
    let r = c.call(
        "koql/execute",
        json!({"query": format!("CREATE Node i == {i}")}),
    );
    let res = result_of(&r);
    assert_eq!(res.get("version"), Some(&json!(1)), "create lost: {r}");
    res.clone()
}

fn query_nodes(c: &mut Client) -> usize {
    let r = c.call("koql/query", json!({"query": "MATCH Node RETURN *"}));
    // AIKOQL-004: with no Node it can read, Node is unknown to the caller: none visible
    if r["error"]["data"]["code"] == "UNKNOWN_ONTOLOGY_CONCEPT" {
        assert_eq!(error_code(&r), Some(-32602), "{r}");
        return 0;
    }
    let res = result_of(&r);
    res.get("results")
        .and_then(|a| a.as_array())
        .map(|a| a.len())
        .unwrap_or_else(|| panic!("expected results array, got {r}"))
}

// --- sv000 — the contract doc ---------------------------------------------------

#[test]
fn sv000_server_contract_doc() {
    let manifest = env!("CARGO_MANIFEST_DIR");
    let doc = std::fs::read_to_string(format!("{manifest}/../../../../docs/server-contract.md"))
        .expect("docs/server-contract.md");
    for needle in [
        "# Server Contract",
        "shutdown",
        "koql/query",
        "koql/execute",
        "request timeout",
        "max_connections",
        "graceful",
        "drain",
        "AIKOQL_QUERY_PARK",
    ] {
        assert!(
            doc.contains(needle),
            "server-contract.md must document {needle:?}"
        );
    }
}

// --- sv001 — clean shutdown, zero loss ------------------------------------------

#[test]
fn sv001_clean_shutdown_is_zero_loss() {
    let db = tmp_db("sv001");
    let mut server = Server::spawn(&db, &["tok1:tenA:user"], &[]);
    let mut c = Client::new(server.port(), "tok1");
    create_node(&mut c, 1);

    let r = c.call("shutdown", json!({}));
    assert_eq!(
        result_of(&r).get("shutting_down"),
        Some(&json!(true)),
        "{r}"
    );

    // EOF follows the shutdown ack, then the process exits zero. The
    // contract: the ack is the LAST frame — anything after it is a failure.
    // (recv's 30s read timeout bounds the wait; stop() below bounds exit.)
    match c.recv() {
        None => {}
        Some(f) => panic!("unexpected frame after shutdown: {f}"),
    }
    server.stop("server after shutdown");

    let k = reopen(&db);
    assert_eq!(node_count(&k), 1, "acked write lost across clean shutdown");
    let _ = std::fs::remove_dir_all(&db); // v2 database = directory
}

// --- sv002 — restart recovery ----------------------------------------------------

#[test]
fn sv002_restart_recovery_sees_previous_writes() {
    let db = tmp_db("sv002");
    let mut s1 = Server::spawn(&db, &["tok1:tenA:user"], &[]);
    {
        let mut c = Client::new(s1.port(), "tok1");
        create_node(&mut c, 2);
        eprintln!("t2 {}", std::time::Instant::now().elapsed().as_secs_f32());
        c.call("shutdown", json!({}));
        let _ = c.recv(); // drain to EOF
    }
    s1.stop("sv002 first server");

    let mut s2 = Server::spawn(&db, &["tok1:tenA:user"], &[]);
    let mut c2 = Client::new(s2.port(), "tok1");
    assert_eq!(query_nodes(&mut c2), 1, "restart lost the write");
    c2.call("shutdown", json!({}));
    s2.stop("sv002 second server");
    let _ = std::fs::remove_dir_all(&db); // v2 database = directory
}

// --- sv003 — multiple clients + connection limit ---------------------------------

#[test]
fn sv003b_koql_query_binds_named_params_and_keeps_the_read_only_guard() {
    let db = tmp_db("sv003b");
    let mut server = Server::spawn(&db, &["tokA:tenA:user"], &[]);
    let mut a = Client::new(server.port(), "tokA");
    create_node(&mut a, 7);
    // a :name read with params runs (the guard parses the bound query)
    let r = a.call(
        "koql/query",
        json!({"query": "MATCH Node WHERE i == :n RETURN *", "params": {"n": 7}}),
    );
    let rows = result_of(&r)["results"].as_array().expect("results").len();
    assert_eq!(rows, 1, "bound read: {r}");
    // a write bound through params is still refused by the read-only guard
    let w = a.call(
        "koql/query",
        json!({"query": "DELETE Node :k", "params": {"k": "x"}}),
    );
    assert_eq!(error_code(&w), Some(-32602), "write via koql/query: {w}");
    a.call("shutdown", json!({}));
    server.stop("sv003b server");
    let _ = std::fs::remove_dir_all(&db);
}

#[test]
fn sv003_concurrent_clients_are_isolated_and_limited() {
    let db = tmp_db("sv003");
    let mut server = Server::spawn(
        &db,
        &["tokA:tenA:user", "tokB:tenB:user"],
        &["--max-connections", "2"],
    );
    let mut a = Client::new(server.port(), "tokA");
    let mut b = Client::new(server.port(), "tokB");

    // Concurrent writes in two tenants…
    create_node(&mut a, 1);
    create_node(&mut b, 2);
    // …stay isolated: each tenant sees exactly its own object.
    assert_eq!(query_nodes(&mut a), 1);
    assert_eq!(query_nodes(&mut b), 1);

    // The third connection is refused at the connection limit with -32000.
    let stream = connect(server.port());
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    let n = reader.read_line(&mut line).unwrap_or(0);
    assert!(n > 0, "limit rejection must send a frame");
    let f: J = serde_json::from_str(line.trim()).expect("rejection frame is JSON");
    assert_eq!(error_code(&f), Some(-32000), "connection-limit frame: {f}");

    a.call("shutdown", json!({}));
    server.stop("sv003 server");
    let _ = std::fs::remove_dir_all(&db); // v2 database = directory
}

// --- sv004 — authentication --------------------------------------------------------

#[test]
fn sv004_authentication_fails_closed() {
    let db = tmp_db("sv004");
    let mut server = Server::spawn(&db, &["tok1:tenA:user"], &[]);

    // (a) An unauthenticated call is refused and the connection dropped.
    let stream = connect(server.port());
    let mut raw = Client {
        stream: stream.try_clone().unwrap(),
        reader: BufReader::new(stream),
        next_id: 1,
    };
    raw.send("koql/query", json!({"query": "MATCH Node RETURN *"}));
    let f = raw.recv().expect("fail-closed frame");
    assert_eq!(error_code(&f), Some(-32001), "{f}");
    // The connection is dropped — the next read is EOF.
    assert!(raw.recv().is_none(), "connection must be dropped");

    // (b) A bad token is refused the same way.
    let stream = connect(server.port());
    let mut raw = Client {
        stream: stream.try_clone().unwrap(),
        reader: BufReader::new(stream),
        next_id: 1,
    };
    raw.send("initialize", json!({"token": "wrong"}));
    let f = raw.recv().expect("bad-token frame");
    assert_eq!(error_code(&f), Some(-32001), "{f}");
    assert!(raw.recv().is_none(), "bad-token connection must be dropped");

    // (c) serve over TCP without any --tcp-token refuses to start (exit 2).
    let port = free_port();
    let db2 = tmp_db("sv004b");
    let out = Command::new(server_bin())
        .args(["serve", "--listen", &format!("127.0.0.1:{port}")])
        .arg(&db2)
        .output()
        .expect("spawn token-less serve");
    assert_eq!(
        out.status.code(),
        Some(2),
        "token-less TCP serve must exit 2"
    );
    let _ = std::fs::remove_file(&db2);

    // The real server is untouched by all of the above.
    let mut ok = Client::new(server.port(), "tok1");
    assert_eq!(query_nodes(&mut ok), 0);
    ok.call("shutdown", json!({}));
    server.stop("sv004 server");
    let _ = std::fs::remove_dir_all(&db); // v2 database = directory
}

// --- sv005 — authorization: tenant-scoped KOQL ------------------------------------

#[test]
fn sv005_koql_query_is_tenant_scoped_by_the_token() {
    let db = tmp_db("sv005");
    let mut server = Server::spawn(&db, &["ta:tenA:user", "tb:tenB:user"], &[]);
    let mut a = Client::new(server.port(), "ta");
    let mut b = Client::new(server.port(), "tb");

    create_node(&mut a, 1);
    assert_eq!(query_nodes(&mut a), 1, "tenA must see its own object");
    assert_eq!(query_nodes(&mut b), 0, "tenB must not see tenA's object");
    // and tenB cannot tell tenA's type from one nobody uses
    let theirs = b.call("koql/query", json!({"query": "MATCH Node RETURN *"}));
    let never = b.call(
        "koql/query",
        json!({"query": "MATCH NoSuchTypeEver RETURN *"}),
    );
    let shape = |f: &J, name: &str| {
        let mut e = f["error"].clone();
        e["message"] = json!(e["message"].as_str().unwrap_or("").replace(name, "<T>"));
        e
    };
    assert_eq!(shape(&theirs, "Node"), shape(&never, "NoSuchTypeEver"));

    a.call("shutdown", json!({}));
    server.stop("sv005 server");
    let _ = std::fs::remove_dir_all(&db); // v2 database = directory
}

// --- sv006 — malformed frames never crash the server -------------------------------

#[test]
fn sv006_malformed_frames_never_crash() {
    let db = tmp_db("sv006");
    let mut server = Server::spawn(&db, &["tok1:tenA:user"], &[]);
    let mut c = Client::new(server.port(), "tok1");

    // Garbage line → -32700, and the connection survives. No request is in
    // flight, so the -32700 frame is deterministically the next one (the
    // stream's 30s read timeout bounds the wait).
    writeln!(c.stream, "this is not json").unwrap();
    c.stream.flush().unwrap();
    let f = match c.recv() {
        Some(f) if error_code(&f) == Some(-32700) => f,
        Some(f) => panic!("expected -32700, got {f}"),
        None => panic!("EOF after garbage — must not drop"),
    };
    assert!(f.get("error").unwrap().get("message").is_some());
    // The same connection still works.
    assert_eq!(query_nodes(&mut c), 0);

    // A JSON frame with no method → error, connection survives.
    writeln!(c.stream, "{{\"jsonrpc\":\"2.0\",\"id\":9}}").unwrap();
    c.stream.flush().unwrap();
    let f = c.call("ping", json!({}));
    let _ = result_of(&f);

    // An oversized line (over the frame cap) drops the connection — but the
    // server keeps serving others. The server drops mid-line, so on Windows
    // the write can fail with ConnectionReset (RST) — tolerated, the point
    // is the drop, not the delivery.
    let big = "x".repeat(2 * 1024 * 1024);
    let _ = writeln!(c.stream, "{big}");
    let _ = c.stream.flush();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if c.recv().is_none() {
            break; // dropped, as specified
        }
        if Instant::now() > deadline {
            panic!("oversized line must drop the connection");
        }
    }
    let mut d = Client::new(server.port(), "tok1");
    assert_eq!(
        query_nodes(&mut d),
        0,
        "server must still serve after malformed frames"
    );

    d.call("shutdown", json!({}));
    server.stop("sv006 server");
    let _ = std::fs::remove_dir_all(&db); // v2 database = directory
}

// --- sv007 — disconnect cancels the in-flight query ---------------------------------

#[test]
fn sv007_client_disconnect_cancels_the_query() {
    let db = tmp_db("sv007");
    let park = tmp_marker("sv007park");
    let exited = tmp_marker("sv007exit");
    let mut server = Server::spawn_env(
        &db,
        &["tok1:tenA:user"],
        &["--request-timeout-secs", "2"],
        &[
            ("AIKOQL_QUERY_PARK", "armed"),
            ("AIKOQL_QUERY_PARK_MARKER", park.to_str().unwrap()),
            ("AIKOQL_QUERY_EXIT_MARKER", exited.to_str().unwrap()),
        ],
    );

    let mut a = Client::new(server.port(), "tok1");
    create_node(&mut a, 1);
    // This query parks inside the server.
    a.send("koql/query", json!({"query": "MATCH Node RETURN *"}));
    wait_for_marker(&park, &mut server, "sv007 parked query");
    // Client disconnects without reading the response.
    drop(a);

    // Cancellation reaches the query thread (exit marker), and the server
    // keeps serving new clients.
    let deadline = Instant::now() + Duration::from_secs(15);
    while !exited.exists() {
        assert!(
            Instant::now() < deadline,
            "query never cancelled after disconnect"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut b = Client::new(server.port(), "tok1");
    assert_eq!(
        query_nodes(&mut b),
        1,
        "server must keep serving after a cancelled query"
    );

    b.call("shutdown", json!({}));
    server.stop("sv007 server");
    let _ = std::fs::remove_dir_all(&db); // v2 database = directory
    let _ = std::fs::remove_file(&park);
    let _ = std::fs::remove_file(&exited);
}

// --- sv008 — backpressure: a slow client is bounded ----------------------------------

#[test]
fn sv008_slow_client_never_blocks_others() {
    let db = tmp_db("sv008");
    let mut server = Server::spawn(&db, &["tok1:tenA:user"], &[]);

    // A slow client fires 30 queries and never reads a byte.
    let mut slow = Client::new(server.port(), "tok1");
    for _ in 0..30 {
        slow.send("koql/query", json!({"query": "MATCH Node RETURN *"}));
    }

    // A concurrent client gets full service.
    let mut fast = Client::new(server.port(), "tok1");
    create_node(&mut fast, 1);
    assert_eq!(
        query_nodes(&mut fast),
        1,
        "slow client must not stall the server"
    );

    fast.call("shutdown", json!({}));
    server.stop("sv008 server");
    let _ = std::fs::remove_dir_all(&db); // v2 database = directory
}

// --- sv009 — graceful shutdown mid-query -----------------------------------------------

#[test]
fn sv009_shutdown_drains_and_cancels_mid_query() {
    let db = tmp_db("sv009");
    let park = tmp_marker("sv009park");
    let exited = tmp_marker("sv009exit");
    let mut server = Server::spawn_env(
        &db,
        &["tok1:tenA:user"],
        &["--request-timeout-secs", "3"],
        &[
            ("AIKOQL_QUERY_PARK", "armed"),
            ("AIKOQL_QUERY_PARK_MARKER", park.to_str().unwrap()),
            ("AIKOQL_QUERY_EXIT_MARKER", exited.to_str().unwrap()),
        ],
    );

    // Connection A writes (acked) and then parks a query.
    let mut a = Client::new(server.port(), "tok1");
    create_node(&mut a, 9);
    a.send("koql/query", json!({"query": "MATCH Node RETURN *"}));
    wait_for_marker(&park, &mut server, "sv009 parked query");

    // Connection B requests shutdown while A's query is in flight.
    let mut b = Client::new(server.port(), "tok1");
    b.call("shutdown", json!({}));

    // The drain cancels the parked query and the process exits zero.
    let deadline = Instant::now() + Duration::from_secs(15);
    while !exited.exists() {
        assert!(
            Instant::now() < deadline,
            "drain never cancelled the parked query"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    server.stop("sv009 server");

    // The acked write survived.
    let k = reopen(&db);
    assert_eq!(
        node_count(&k),
        1,
        "acked write lost across drained shutdown"
    );
    let _ = std::fs::remove_dir_all(&db); // v2 database = directory
    let _ = std::fs::remove_file(&park);
    let _ = std::fs::remove_file(&exited);
}

// --- sv010 — crash recovery (child-kill, rule 5) ------------------------------------------

#[test]
fn sv010_hard_kill_loses_no_acked_write() {
    let db = tmp_db("sv010");
    let park = tmp_marker("sv010park");
    let mut server = Server::spawn_env(
        &db,
        &["tok1:tenA:user"],
        &[],
        &[
            ("AIKOQL_QUERY_PARK", "armed"),
            ("AIKOQL_QUERY_PARK_MARKER", park.to_str().unwrap()),
        ],
    );

    // Acked write, then park a query in flight.
    let mut a = Client::new(server.port(), "tok1");
    create_node(&mut a, 10);
    a.send("koql/query", json!({"query": "MATCH Node RETURN *"}));
    wait_for_marker(&park, &mut server, "sv010 parked query");

    server.crash("sv010");

    // The acked write is durable across the kill.
    let k = reopen_after_kill(&db);
    assert_eq!(node_count(&k), 1, "acked write lost across a hard kill");
    let _ = std::fs::remove_dir_all(&db); // v2 database = directory
    let _ = std::fs::remove_file(&park);
}

// --- sv010b — a network session cannot name server paths outside the server's directories ---

#[test]
fn sv010b_a_network_token_cannot_reach_server_paths_outside_its_directories() {
    // the database in a directory of its own, so "next to the database" excludes `out`
    let home = std::env::temp_dir().join(format!("aikoql-sv010b-home-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let db = home.join("kb");
    let out = std::env::temp_dir().join(format!("aikoql-sv010b-outside-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(
        out.join("planted.md"),
        "---\nname: planted\ndescription: should never be read over the network\ntype: project\n---\nbody\n",
    )
    .unwrap();
    let mut server = Server::spawn(&db, &["tok1:tenA:admin", "tok2::admin"], &[]);
    let mut c = Client::new(server.port(), "tok1");
    let mut op = Client::new(server.port(), "tok2");
    let out_s = out.to_str().unwrap();
    // an admin token, a real TCP session: every path tool refuses the outside directory
    for (tool, args) in [
        (
            "memory_search",
            json!({"query": "planted", "memory_dir": out_s}),
        ),
        (
            "memory_store",
            json!({"name": "pwned", "description": "d", "content": "c", "memory_dir": out_s}),
        ),
        (
            "memory_update",
            json!({"name": "planted", "content": "changed", "memory_dir": out_s}),
        ),
        (
            "memory_delete",
            json!({"name": "planted", "memory_dir": out_s}),
        ),
    ] {
        let r = c.call("tools/call", json!({"name": tool, "arguments": args}));
        assert!(r.to_string().contains("outside"), "{tool} must refuse: {r}");
        assert!(
            !r.to_string().contains("should never be read"),
            "{tool} leaked: {r}"
        );
    }
    // the backup tools act on the whole store: the tenant-scoped token is refused outright, and the untenanted network admin token is held to the same
    // directories. Live restore refuses before it examines a backup path.
    for tool in ["verify_backup", "restore"] {
        let args = json!({"backup": out_s});
        let r = c.call("tools/call", json!({"name": tool, "arguments": args}));
        assert!(
            r.to_string().contains("tenant-scoped"),
            "{tool} must refuse a tenant token: {r}"
        );
        let r = op.call("tools/call", json!({"name": tool, "arguments": args}));
        let expected = if tool == "restore" {
            "live restore is unavailable"
        } else {
            "outside"
        };
        assert!(r.to_string().contains(expected), "{tool} must refuse: {r}");
    }
    // nothing was written, changed or deleted out there
    assert!(!out.join("pwned.md").exists());
    let kept = std::fs::read_to_string(out.join("planted.md")).unwrap();
    assert!(kept.contains("body") && !kept.contains("changed"));
    c.call("shutdown", json!({}));
    server.stop("sv010b server");
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&out);
}

// --- sv010c — AK-5: a tenant's token is added and revoked on a running server -----------------------------

/// Is `token` admitted by the server right now? (a fresh connection: initialize and read the answer)
fn admitted(port: u16, token: &str) -> bool {
    let mut s = connect(port);
    let frame =
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"token": token}});
    if writeln!(s, "{frame}").is_err() {
        return false;
    }
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).is_ok_and(|n| n > 0)
        && serde_json::from_str::<J>(line.trim()).is_ok_and(|f| f.get("result").is_some())
}

fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !cond() {
        assert!(Instant::now() < deadline, "{what}: not true after 20 s");
        std::thread::sleep(Duration::from_millis(300));
    }
}

#[test]
fn sv010c_tokens_are_added_and_revoked_while_the_server_runs() {
    let home = std::env::temp_dir().join(format!("aikoql-sv010c-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let file = home.join("tokens");
    std::fs::write(&file, "# one spec per line\ntok-a:acme:agent\n").unwrap();
    let mut server = Server::spawn_env(
        &home.join("kb"),
        &[],
        &[],
        &[("AIKOQL_TCP_TOKEN_FILE", file.to_str().unwrap())],
    );
    let port = server.port();
    let mut a = Client::new(port, "tok-a");
    let mut listener = Client::new(port, "tok-a"); // sends nothing after it is admitted
    assert!(!admitted(port, "tok-b"), "tok-b is not in the file yet");

    // a tenant is added: no restart, the connection that exists is untouched
    std::fs::write(&file, "tok-a:acme:agent\ntok-b:globex:agent\n").unwrap();
    wait_until("tok-b admitted after the file gained it", || {
        admitted(port, "tok-b")
    });
    assert!(a
        .call(
            "tools/call",
            json!({"name": "list_programs", "arguments": {}})
        )
        .get("result")
        .is_some());

    // a malformed or empty file revokes nothing
    for bad in ["tok-a:acme:\n", "", "# nothing\n"] {
        std::fs::write(&file, bad).unwrap();
        std::thread::sleep(Duration::from_millis(2600));
        assert!(
            admitted(port, "tok-b"),
            "a bad token file ({bad:?}) must not revoke tokens"
        );
    }

    // a tenant is removed: new connections are refused, and the connection it already opened stops working
    std::fs::write(&file, "tok-b:globex:agent\n").unwrap();
    wait_until("tok-a refused after the file dropped it", || {
        !admitted(port, "tok-a")
    });
    let reply = a.call_or_eof(
        "tools/call",
        json!({"name": "list_programs", "arguments": {}}),
    );
    assert!(
        reply.as_ref().is_none_or(|f| f.get("result").is_none()),
        "a revoked token's open connection still works: {reply:?}"
    );
    assert!(
        listener.recv().is_none(),
        "a connection that only listens must be closed once its token is revoked"
    );
    assert!(admitted(port, "tok-b"));
    server.crash("sv010c");
    let _ = std::fs::remove_dir_all(&home);
}

/// One native frame out: header, payload, CRC (the same layout the server reads).
fn nat_send(s: &mut TcpStream, request_id: u64, msg_type: u16, payload: &[u8]) {
    use aikoql_native as nat;
    let mut frame = nat::header_bytes(0, request_id, msg_type, payload.len() as u32).to_vec();
    frame.extend_from_slice(payload);
    frame.extend_from_slice(&nat::crc32(&frame).to_le_bytes());
    s.write_all(&frame).expect("write native frame");
}

/// One native frame in: its type, or None when the server closed the connection.
fn nat_recv(s: &mut TcpStream) -> Option<u16> {
    use aikoql_native as nat;
    let mut h = [0u8; nat::HEADER_LEN];
    s.read_exact(&mut h).ok()?;
    let parsed = nat::parse_header(&h).ok()?;
    let mut rest = vec![0u8; parsed.payload_len + 4];
    s.read_exact(&mut rest).ok()?;
    Some(parsed.msg_type)
}

#[test]
fn sv010d_a_revoked_token_ends_its_native_connection() {
    use aikoql_native as nat;
    let home = std::env::temp_dir().join(format!("aikoql-sv010d-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let file = home.join("tokens");
    std::fs::write(&file, "tok-a:acme:agent\ntok-b:globex:agent\n").unwrap();
    let native_port = free_port();
    let native_arg = format!("127.0.0.1:{native_port}");
    let mut server = Server::spawn_env(
        &home.join("kb"),
        &[],
        &["--native-port", &native_arg],
        &[("AIKOQL_TCP_TOKEN_FILE", file.to_str().unwrap())],
    );
    let mut n = connect(native_port);
    nat_send(&mut n, 1, nat::HELLO, b"{\"protocol_version\":1,\"capabilities\":[],\"client\":{\"name\":\"sv010d\",\"version\":\"0\"}}");
    assert_eq!(nat_recv(&mut n), Some(nat::HELLO));
    nat_send(&mut n, 2, nat::AUTH, b"{\"token\":\"tok-a\"}");
    assert_eq!(nat_recv(&mut n), Some(nat::AUTH), "tok-a authenticates");
    nat_send(&mut n, 3, nat::PING, b"{}");
    assert_eq!(
        nat_recv(&mut n),
        Some(nat::PING),
        "an authenticated connection is served"
    );

    std::fs::write(&file, "tok-b:globex:agent\n").unwrap();
    wait_until(
        "tok-a refused on the line transport once the file dropped it",
        || !admitted(server.port(), "tok-a"),
    );
    // the client sends nothing: the server closes the connection by itself (the idle read wakes every 200 ms)
    let reply = nat_recv(&mut n);
    assert!(
        reply.is_none(),
        "a revoked token's native connection was still open and answered: {reply:?}"
    );
    server.crash("sv010d");
    let _ = std::fs::remove_dir_all(&home);
}

// --- sv011 — the MCP transaction tools (P5-M10 deferral) ---------------------------------

#[test]
fn sv011_mcp_transaction_tools_round_trip() {
    let db = tmp_db("sv011");
    let mut server = Server::spawn(&db, &["tok1:tenA:user"], &[]);
    let mut c = Client::new(server.port(), "tok1");

    // begin → stage a create → commit.
    let r = c.call(
        "tools/call",
        json!({"name": "txn_begin", "arguments": {"txn_id": "sv011-t1"}}),
    );
    let res = result_of(&r);
    assert_eq!(res.get("txn_id"), Some(&json!("sv011-t1")), "{r}");
    assert!(res.get("snapshot_ts").is_some(), "{r}");

    let r = c.call(
        "tools/call",
        json!({"name": "txn_stage", "arguments": {
            "txn_id": "sv011-t1",
            "op": {"action": "create", "type_name": "Node", "properties": {"i": 7}}
        }}),
    );
    assert!(result_of(&r).get("staged").is_some(), "{r}");

    // Nothing is visible before commit.
    assert_eq!(query_nodes(&mut c), 0, "staged writes must not be visible");

    let r = c.call(
        "tools/call",
        json!({"name": "txn_commit", "arguments": {"txn_id": "sv011-t1"}}),
    );
    let res = result_of(&r);
    let results = res
        .get("results")
        .and_then(|a| a.as_array())
        .expect("commit results");
    assert_eq!(results.len(), 1, "{r}");
    assert_eq!(res.get("deduped"), Some(&json!(false)), "{r}");
    assert_eq!(query_nodes(&mut c), 1, "committed write must be visible");

    // The idempotent retry: same txn id, SAME body (P5-M20: retry identity
    // is id + body) — recorded no-op.
    let r = c.call(
        "tools/call",
        json!({"name": "txn_begin", "arguments": {"txn_id": "sv011-t1"}}),
    );
    let _ = result_of(&r);
    let r = c.call(
        "tools/call",
        json!({"name": "txn_stage", "arguments": {
            "txn_id": "sv011-t1",
            "op": {"action": "create", "type_name": "Node", "properties": {"i": 7}}
        }}),
    );
    let _ = result_of(&r);
    let r = c.call(
        "tools/call",
        json!({"name": "txn_commit", "arguments": {"txn_id": "sv011-t1"}}),
    );
    let res = result_of(&r);
    assert_eq!(res.get("deduped"), Some(&json!(true)), "{r}");
    assert_eq!(query_nodes(&mut c), 1, "retry must not re-apply");

    // rollback is pure.
    let r = c.call(
        "tools/call",
        json!({"name": "txn_begin", "arguments": {"txn_id": "sv011-t2"}}),
    );
    let _ = result_of(&r);
    let r = c.call(
        "tools/call",
        json!({"name": "txn_stage", "arguments": {
            "txn_id": "sv011-t2",
            "op": {"action": "create", "type_name": "Node", "properties": {"i": 5}}
        }}),
    );
    let _ = result_of(&r);
    let r = c.call(
        "tools/call",
        json!({"name": "txn_rollback", "arguments": {"txn_id": "sv011-t2"}}),
    );
    assert_eq!(result_of(&r).get("rolled_back"), Some(&json!(true)), "{r}");
    assert_eq!(query_nodes(&mut c), 1, "rollback must leave no residue");

    eprintln!("t2 {}", std::time::Instant::now().elapsed().as_secs_f32());
    c.call("shutdown", json!({}));
    server.stop("sv011 server");
    let _ = std::fs::remove_dir_all(&db); // v2 database = directory
}

// --- sv012 — the connection cap is CAS-admitted, never exceeded (PR6 P1-19) ------

/// The accept loop checks `active >= max` and then spawns a handler that
/// increments — a burst of queued accepts all passes the check before the
/// first handler's increment lands, so the served count exceeds the cap (and
/// the clone-failure early return inside the handler leaks the slot for
/// good). Pin: the cap is reserved at admission (CAS) — a burst can never
/// push the live count past max.
#[test]
fn sv012_connection_cap_is_never_exceeded() {
    let db = tmp_db("sv012");
    let mut server = Server::spawn(&db, &["tokA:tenA:user"], &["--max-connections", "2"]);
    let mut a = Client::new(server.port(), "tokA");

    // The burst: every socket connects before any handler can increment.
    let burst: Vec<TcpStream> = (0..8).map(|_| connect(server.port())).collect();
    // Let the handlers settle, then probe the live count via health.
    std::thread::sleep(Duration::from_millis(400));
    let h = a.call("tools/call", json!({"name": "health", "arguments": {}}));
    // The health tool returns its payload as a JSON string inside
    // result.content[0].text — parse that, not the result frame itself.
    let text = result_of(&h)["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("health carries text content: {h}"));
    let body: J =
        serde_json::from_str(text).unwrap_or_else(|e| panic!("health text is JSON: {e}: {text}"));
    let pool = body["connection_pool"]
        .as_str()
        .unwrap_or_else(|| panic!("health carries connection_pool: {body}"))
        .to_string();
    let served: u64 = pool.split('/').next().unwrap().parse().unwrap();
    assert!(
        served <= 2,
        "the cap is never exceeded (served {served}): {pool}"
    );

    drop(burst);
    a.call("shutdown", json!({}));
    server.stop("sv012 server");
    let _ = std::fs::remove_dir_all(&db);
}

// --- sv013 — one server, both transports (D-20 §30) --------------------------

/// D-20 (§30): the tier certification runs ONE server on both transports —
/// `--listen` plus `--native-port`. Both accept loops must serve. The
/// native loop is the second blocking loop in main(), so an unspawned
/// sequence binds only --listen and the native port never opens (RED: the
/// connect deadline fires).
#[test]
fn sv013_both_transports_serve_on_one_server() {
    use aikoql_native as nat;

    let db = tmp_db("sv013");
    let mcp_port = free_port();
    let native_port = loop {
        let p = free_port();
        if p != mcp_port {
            break p;
        }
    };
    let mut cmd = Command::new(server_bin());
    cmd.arg("serve")
        .arg("--listen")
        .arg(format!("127.0.0.1:{mcp_port}"))
        .arg("--native-port")
        .arg(format!("127.0.0.1:{native_port}"))
        .arg("--tcp-token")
        .arg("tokA:tenA:user")
        .arg(&db)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = cmd.spawn().expect("spawn aikoql serve");
    let mut server = Server {
        child,
        port: mcp_port,
    };

    // Both loops bound and serving: MCP answers initialize on --listen ...
    let mut c = Client::new(server.port(), "tokA");
    // ... and the framed wire answers HELLO on --native-port.
    let mut native = connect(native_port);
    let hello = b"{\"protocol_version\":1,\"capabilities\":[],\"client\":{\"name\":\"sv013\",\"version\":\"0\"}}";
    let header = nat::header_bytes(0, 1, nat::HELLO, hello.len() as u32);
    let mut frame = header.to_vec();
    frame.extend_from_slice(hello);
    frame.extend_from_slice(&nat::crc32(&frame).to_le_bytes());
    native.write_all(&frame).expect("write HELLO");
    let mut h = [0u8; nat::HEADER_LEN];
    native
        .read_exact(&mut h)
        .expect("read the HELLO answer header");
    let parsed = nat::parse_header(&h).expect("valid response header");
    assert_eq!(parsed.msg_type, nat::HELLO, "HELLO must answer HELLO");
    assert_ne!(
        parsed.flags & nat::FLAG_RESPONSE,
        0,
        "the HELLO answer is a response frame"
    );
    // The shutdown must drain even with the native connection STILL OPEN
    // (native.rs: shutdown() on a duplicated socket handle does not wake
    // the blocked read on Windows — the read timeout is the wake). Without
    // the wake the drain stalls for its whole deadline (~30s); with it the
    // exit lands well inside this bound.
    let t0 = std::time::Instant::now();
    c.call("shutdown", json!({}));
    server.stop("sv013 server");
    assert!(
        t0.elapsed() < std::time::Duration::from_secs(15),
        "the drain must not stall on the open native connection ({:?})",
        t0.elapsed()
    );
    drop(native);
    let _ = std::fs::remove_dir_all(&db);
}

// POC-4 S-12: `serve --metrics-addr` alone (no --listen/--native-port) fell
// into the stdio branch, so in a background/service context the instant
// stdin EOF was treated as shutdown — a clean exit 0 right after boot. A
// metrics-only serve must stay up with stdin closed.
#[test]
fn sv014_metrics_only_serve_survives_stdin_eof() {
    let db = tmp_db("s12");
    let port = free_port();
    let mut cmd = Command::new(server_bin());
    cmd.arg("serve")
        .arg("--metrics-addr")
        .arg(format!("127.0.0.1:{port}"))
        .arg(&db)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().expect("spawn metrics-only serve");

    // Boot takes a few seconds (journal replay + enrichment); the EOF
    // shutdown lands right after it. Poll: the child must never exit.
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Some(st) = child.try_wait().expect("poll child") {
            panic!("metrics-only serve must not exit on stdin EOF (exit {st})");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut s = connect(port);
    write!(
        s,
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    assert!(
        out.starts_with("HTTP/1.0 200"),
        "the HTTP surface must answer: {out}"
    );

    hard_kill(&child);
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&db);
}
