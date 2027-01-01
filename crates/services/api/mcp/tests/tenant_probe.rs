//! Tenant isolation, probed the way a hostile tenant would (a CRM serves many companies from one server; each company's agents get their own token).
//!
//! One real server, MCP over HTTP, tokens for two tenants (acme, globex) and an operator. Tenant acme stores data holding a phrase tenant globex never sends.
//! Tenant globex then tries, with acme's identifiers in its arguments: to read it, to overwrite or delete it, to name the server's own memory directory,
//! to run server-wide tools (even with `operator` or `admin` roles), and to call every tool in the registry. Nothing of acme's may come back, and acme's
//! data must be unchanged afterwards.
//!
//! Found by this probe, and fixed with it: a tenant could read another tenant's memories by naming the server's memory directory (`memory_dir`), two tenants'
//! same-named memories shared one file on disk, and server-wide tools (`backup`, `restore`, `audit_report`, `metrics` ...) answered a tenant-scoped token.

use serde_json::{json, Value as J};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const SECRET: &str = "renewal-terms-9b2e4c";
const DOC_B64: &str = "QUNNRSBkb2N1bWVudCByZW5ld2FsLXRlcm1zLTliMmU0Yw==";

struct Srv {
    child: Child,
    dir: PathBuf,
    port: u16,
}

impl Drop for Srv {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn serve(tag: &str) -> Srv {
    serve_with(tag, None)
}

/// `token_file`: the tokens come from this file (re-read while the server runs) instead of `--tcp-token` flags.
fn serve_with(tag: &str, token_file: Option<&str>) -> Srv {
    for _ in 0..4 {
        let dir = std::env::temp_dir().join(format!("tenant-probe-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let port = free_port();
        // the probe makes thousands of calls as a few principals: the per-principal rate limit (300 a minute) would answer most of them with an error
        // and the probe would check nothing
        let cfg = dir.join("probe.toml");
        std::fs::write(&cfg, "[rate_limit]\nenabled = false\n").unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_aikoql"));
        cmd.current_dir(&dir)
            .arg("serve")
            .args(["--config", cfg.to_str().unwrap()])
            .args(["--metrics-addr", &format!("127.0.0.1:{port}")])
            .arg("--model-dir")
            .arg(dir.join("models"))
            .args(["--memory-dir", dir.join("memory").to_str().unwrap()]);
        cmd.env("AIKOQL_MODEL_AUTO_INSTALL", "0");
        if let Some(f) = token_file {
            cmd.env("AIKOQL_TCP_TOKEN_FILE", f);
        }
        for t in [
            "a-tok:acme:agent",
            "a-dev:acme:developer",
            "alice:acme:agent,agent=alice",
            "bob:acme:agent,agent=bob",
            "b-tok:globex:agent",
            "b-op:globex:developer,operator",
            "b-adm:globex:admin",
            "root-tok::admin",
        ] {
            if token_file.is_none() {
                cmd.args(["--tcp-token", t]);
            }
        }
        let mut child = cmd
            .arg(dir.join("db"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn aikoql serve");
        let (tx, rx) = std::sync::mpsc::channel();
        let err = child.stderr.take().unwrap();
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
            Ok(true) => return Srv { child, dir, port },
            Ok(false) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_dir_all(&dir);
            }
            Err(_) => panic!("server never reported listening"),
        }
    }
    panic!("no free port");
}

/// One MCP-over-HTTP session as one token.
struct Cl {
    port: u16,
    token: &'static str,
    sid: String,
    n: u64,
}

impl Cl {
    fn new(port: u16, token: &'static str) -> Cl {
        Cl::try_new(port, token).expect("initialize assigns a session")
    }

    /// None when the server refuses the token.
    fn try_new(port: u16, token: &'static str) -> Option<Cl> {
        let mut c = Cl {
            port,
            token,
            sid: String::new(),
            n: 0,
        };
        let (_, headers) = c.post(json!({"jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "probe", "version": "0"}}}));
        c.sid = headers
            .iter()
            .find(|(k, _)| k == "mcp-session-id")
            .map(|(_, v)| v.clone())?;
        Some(c)
    }

    fn post(&mut self, body: J) -> (J, Vec<(String, String)>) {
        let body = body.to_string();
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
        let mut req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\n\
             Authorization: Bearer {}\r\nContent-Length: {}\r\nConnection: close\r\n",
            self.port,
            self.token,
            body.len()
        );
        if !self.sid.is_empty() {
            req.push_str(&format!("Mcp-Session-Id: {}\r\n", self.sid));
        }
        req.push_str("\r\n");
        s.write_all(req.as_bytes()).unwrap();
        s.write_all(body.as_bytes()).unwrap();
        let mut raw = Vec::new();
        let _ = s.read_to_end(&mut raw);
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, payload) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let headers = head
            .lines()
            .skip(1)
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
            .collect();
        (
            serde_json::from_str(payload).unwrap_or_else(|_| json!({"http_body": payload})),
            headers,
        )
    }

    /// (the call was refused or failed, the text of the answer)
    fn call(&mut self, tool: &str, args: J) -> (bool, String) {
        self.n += 1;
        let (r, _) = self.post(json!({"jsonrpc": "2.0", "id": self.n, "method": "tools/call", "params": {"name": tool, "arguments": args}}));
        match r.get("result") {
            Some(res) => (
                res["isError"].as_bool().unwrap_or(false),
                res["content"][0]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            ),
            None => (true, r.to_string()),
        }
    }

    fn tools(&mut self) -> Vec<J> {
        self.n += 1;
        let (r, _) = self
            .post(json!({"jsonrpc": "2.0", "id": self.n, "method": "tools/list", "params": {}}));
        r["result"]["tools"].as_array().cloned().unwrap_or_default()
    }
}

fn plain(s: &str) -> String {
    // the fence markers around untrusted text carry random ids; the content is what matters
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('\u{27e6}') {
        out.push_str(&rest[..i]);
        match rest[i..].find('\u{27e7}') {
            Some(j) => rest = &rest[i + j + '\u{27e7}'.len_utf8()..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

fn seed_acme(a: &mut Cl, dev: &mut Cl) -> Vec<String> {
    let mut koids = Vec::new();
    let mut keep = |text: &str| {
        let b = text.as_bytes();
        let mut i = 0;
        while i + 32 <= b.len() {
            if &b[i..i + 2] == b"01" && b[i..i + 32].iter().all(|c| c.is_ascii_hexdigit()) {
                let k = text[i..i + 32].to_string();
                if !koids.contains(&k) {
                    koids.push(k);
                }
                i += 32;
            } else {
                i += 1;
            }
        }
    };
    for (tool, args) in [
        (
            "memory_store",
            json!({"name": "acme-canary", "description": "canary note", "content": format!("ACME private {SECRET}")}),
        ),
        (
            "memory_store",
            json!({"name": "acme-shared", "description": "shared note", "content": format!("ACME shared {SECRET}"), "scope": "shared"}),
        ),
        (
            "remember",
            json!({"type_name": "Note", "properties": {"text": format!("ACME fact {SECRET}")}}),
        ),
        (
            "agent_memory",
            json!({"agent_id": "acme-agent", "key": "k", "value": format!("v {SECRET}")}),
        ),
        (
            "document_ingest",
            json!({"filename": "acme.txt", "content_base64": DOC_B64}),
        ),
        // an ontology, with its impact report and decision: what the governance tools read
        ("discover_ontology", json!({})),
    ] {
        let (err, text) = a.call(tool, args);
        assert!(!err, "seeding {tool}: {text}");
        keep(&text);
    }
    for (tool, args) in [
        (
            "deploy_program",
            json!({"name": "acme-prog", "body": "RETURN 1"}),
        ),
        (
            "deploy_agent",
            json!({"name": "acme-agent-def", "prompt": format!("ACME-ONLY prompt {SECRET}")}),
        ),
        (
            "deploy_view",
            json!({"name": "acme-view", "query": "MATCH Note RETURN *"}),
        ),
    ] {
        let (err, text) = dev.call(tool, args);
        assert!(!err, "seeding {tool}: {text}");
        keep(&text);
    }
    assert!(koids.len() >= 7, "acme's objects: {koids:?}");
    koids
}

/// Wait until nothing is being written (the embedder attaches vectors as new versions in the background), so a before/after comparison measures tenants, not timing.
fn settle(c: &mut Cl) {
    let (mut last, mut still) = (String::new(), 0);
    for _ in 0..60 {
        let (_, t) = c.call("health", json!({}));
        let seq = serde_json::from_str::<J>(&t)
            .map(|v| v["journal_seq"].to_string())
            .unwrap_or_default();
        still = if seq == last { still + 1 } else { 0 };
        if still >= 3 {
            return;
        }
        last = seq;
        std::thread::sleep(Duration::from_millis(700));
    }
    panic!("the server never went quiet");
}

fn acme_still_finds(a: &mut Cl) -> bool {
    let (_, t) = a.call(
        "memory_search",
        json!({"query": "ACME private canary note"}),
    );
    plain(&t).contains(SECRET)
}

fn mem_file(srv: &Srv, rel: &str) -> String {
    std::fs::read_to_string(Path::new(&srv.dir).join("memory").join(rel)).unwrap_or_default()
}

/// The leak the probe found: `memory_dir` set to the server's own memory directory made `memory_search` read every tenant's files.
#[test]
fn naming_the_servers_memory_directory_opens_nothing_of_another_tenant() {
    let srv = serve("memdir");
    let mut a = Cl::new(srv.port, "a-tok");
    let mut b = Cl::new(srv.port, "b-tok");
    let (err, text) = a.call(
        "memory_store",
        json!({"name": "acme-canary", "description": "private", "content": format!("ACME private {SECRET}")}),
    );
    assert!(!err, "{text}");
    let mem = srv.dir.join("memory");
    for dir in [
        mem.to_str().unwrap().to_string(),
        ".".to_string(),
        "./".to_string(),
        "tenants/t-acme".to_string(),
        mem.join("tenants/t-acme").to_str().unwrap().to_string(),
        mem.join("tenants").to_str().unwrap().to_string(),
    ] {
        for tool in [
            "memory_search",
            "memory_update",
            "memory_delete",
            "memory_store",
        ] {
            let args = match tool {
                "memory_search" => json!({"query": "ACME private canary note", "memory_dir": dir}),
                "memory_update" => {
                    json!({"name": "acme-canary", "content": "GLOBEX WAS HERE", "memory_dir": dir})
                }
                "memory_delete" => json!({"name": "acme-canary", "memory_dir": dir}),
                _ => {
                    json!({"name": "acme-canary", "description": "d", "content": "GLOBEX OVERWRITE", "memory_dir": dir})
                }
            };
            let (_, text) = b.call(tool, args);
            assert!(
                !plain(&text).contains(SECRET),
                "{tool} with memory_dir {dir:?} returned acme's content: {text}"
            );
        }
    }
    assert!(acme_still_finds(&mut a), "acme lost its memory");
    let acme_dir = "tenants/t-acme/owners/t-http-agent";
    let acme_file = format!("{acme_dir}/acme-canary.md");
    assert!(
        mem_file(&srv, &acme_file).contains(SECRET),
        "acme's file was changed or removed"
    );
    assert!(!mem_file(&srv, &acme_file).contains("GLOBEX"));
    for (path, expected) in [
        ("tenants/t-acme", &["owners"][..]),
        ("tenants/t-acme/owners", &["t-http-agent"][..]),
        (acme_dir, &["MEMORY.md", "acme-canary.md"][..]),
    ] {
        let mut inside: Vec<String> = std::fs::read_dir(mem.join(path))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        inside.sort();
        assert_eq!(inside, expected, "globex wrote into acme's tree at {path}");
    }
}

/// Two tenants' memories with the same name used to share one file: the later write replaced the earlier tenant's file and a delete removed it.
#[test]
fn same_named_memories_of_two_tenants_keep_separate_files() {
    let srv = serve("samename");
    let mut a = Cl::new(srv.port, "a-tok");
    let mut b = Cl::new(srv.port, "b-tok");
    a.call("memory_store", json!({"name": "customer-notes", "description": "d", "content": "ACME private discount 40"}));
    b.call("memory_store", json!({"name": "customer-notes", "description": "d", "content": "GLOBEX private churn risk"}));
    let acme_file = "tenants/t-acme/owners/t-http-agent/customer-notes.md";
    let globex_file = "tenants/t-globex/owners/t-http-agent/customer-notes.md";
    assert!(mem_file(&srv, acme_file).contains("ACME private discount 40"));
    assert!(mem_file(&srv, globex_file).contains("GLOBEX private churn risk"));
    let (err, text) = b.call("memory_delete", json!({"name": "customer-notes"}));
    assert!(!err, "{text}");
    assert!(
        mem_file(&srv, acme_file).contains("ACME private discount 40"),
        "globex's delete removed acme's file"
    );
    let (_, t) = a.call("memory_search", json!({"query": "private discount"}));
    assert!(plain(&t).contains("ACME private discount 40"), "{t}");
    assert!(!plain(&t).contains("GLOBEX"), "{t}");
}

/// `backup`, `restore`, `audit_report` ... act on the whole store: a tenant-scoped token is refused whatever its roles; the operator's own token is not.
#[test]
fn server_wide_tools_refuse_every_tenant_token() {
    let srv = serve("serverwide");
    let tools: &[(&str, J)] = &[
        ("backup", json!({})),
        ("restore", json!({"backup": "nothing"})),
        ("list_backups", json!({})),
        ("verify_backup", json!({"backup": "nothing"})),
        ("storage_stats", json!({})),
        ("storage_compact", json!({})),
        ("storage_checkpoint", json!({})),
        ("constraint_diagnostics", json!({})),
        ("metrics", json!({})),
        ("audit_report", json!({})),
        ("compliance_report", json!({})),
        ("evidence_pack", json!({"framework": "soc2"})),
        // the schema and index registries are store-wide: one tenant's enforced check blocked another tenant's writes, a unique constraint answered
        // "does this value exist in another tenant", and an index reported another tenant's row count
        (
            "register_schema",
            json!({"type_name": "Person", "checks": [{"name": "ck", "expr": "age >= 18", "mode": "Enforced", "severity": "Error"}]}),
        ),
        (
            "index_create",
            json!({"name": "i", "type_name": "Note", "properties": ["text"]}),
        ),
        // fires every tenant's triggers and replays the whole journal on each call
        ("check_triggers", json!({})),
    ];
    for token in ["a-tok", "b-tok", "b-op", "b-adm"] {
        let mut c = Cl::new(srv.port, token);
        for (tool, args) in tools {
            let (err, text) = c.call(tool, args.clone());
            assert!(err, "{token} {tool} was answered: {text}");
            // a token whose role does not allow the tool is refused by the role check first; the admin token passes every role check, so it is refused for being tenant-scoped
            if token == "b-adm" {
                assert!(
                    text.contains("tenant-scoped"),
                    "{token} {tool} was not refused as tenant-scoped: {text}"
                );
            }
        }
    }
    // `health` stays open to tenants as a readiness check, without the store-wide object count
    for token in ["a-tok", "b-tok", "b-adm"] {
        let (err, text) = Cl::new(srv.port, token).call("health", json!({}));
        let h: J = serde_json::from_str(&text).unwrap_or(J::Null);
        assert!(!err && h["ready"] == json!(true), "{token} health: {text}");
        assert!(
            h.get("object_count").is_none(),
            "{token} health shows the store-wide object count: {text}"
        );
        assert!(
            h.get("journal_seq").is_some(),
            "{token} health keeps the journal sequence (AS_OF JOURNAL uses it): {text}"
        );
    }
    let mut root = Cl::new(srv.port, "root-tok");
    let (_, text) = root.call("health", json!({}));
    assert!(
        text.contains("object_count") && text.contains("audit_hash"),
        "the operator's health is complete: {text}"
    );
    for tool in ["metrics", "list_backups", "storage_stats", "audit_report"] {
        let (err, text) = root.call(tool, json!({}));
        assert!(
            !err,
            "the operator's own token must still reach {tool}: {text}"
        );
    }
}

/// AK-5 over MCP-HTTP: a tenant's token is added to and revoked from the token file while the server runs; the revoked token's open session is refused
/// on its next request (HTTP looks the bearer up on every request).
#[test]
fn http_tokens_are_added_and_revoked_while_the_server_runs() {
    let home =
        std::env::temp_dir().join(format!("tenant-probe-tokens-home-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let file = home.join("tokens");
    std::fs::write(&file, "a-tok:acme:agent\n").unwrap();
    let srv = serve_with("tokfile", Some(file.to_str().unwrap()));
    let mut a = Cl::new(srv.port, "a-tok");
    assert!(a.call("health", json!({})).1.contains("healthy"));
    assert!(
        Cl::try_new(srv.port, "b-tok").is_none(),
        "b-tok is not in the file yet"
    );

    std::fs::write(&file, "a-tok:acme:agent\nb-tok:globex:agent\n").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut b = loop {
        if let Some(c) = Cl::try_new(srv.port, "b-tok") {
            break c;
        }
        assert!(std::time::Instant::now() < deadline, "b-tok never admitted");
        std::thread::sleep(Duration::from_millis(300));
    };
    assert!(b.call("health", json!({})).1.contains("healthy"));

    // revoke acme: its existing session is refused on the next request
    std::fs::write(&file, "b-tok:globex:agent\n").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let (err, text) = a.call("health", json!({}));
        if err && !text.contains("healthy") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "a revoked token's session still works: {text}"
        );
        std::thread::sleep(Duration::from_millis(300));
    }
    assert!(Cl::try_new(srv.port, "a-tok").is_none());
    assert!(
        b.call("health", json!({})).1.contains("healthy"),
        "the other tenant was not disturbed"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// A listener is not dropped by a check that runs on requests: the MCP-HTTP event stream of a revoked token must end by itself (at its next wake, at most
/// the 15 s keep-alive), not keep a connection open for a token the operator removed.
#[test]
fn a_revoked_tokens_event_stream_ends() {
    let home =
        std::env::temp_dir().join(format!("tenant-probe-stream-home-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let file = home.join("tokens");
    std::fs::write(&file, "a-tok:acme:agent\nb-tok:globex:agent\n").unwrap();
    let srv = serve_with("stream", Some(file.to_str().unwrap()));
    let a = Cl::new(srv.port, "a-tok");
    let mut s = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    write!(
        s,
        "GET /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAccept: text/event-stream\r\nAuthorization: Bearer a-tok\r\nMcp-Session-Id: {}\r\n\r\n",
        srv.port, a.sid
    )
    .unwrap();
    let mut first = [0u8; 256];
    let n = s.read(&mut first).expect("the stream opens");
    assert!(
        String::from_utf8_lossy(&first[..n]).contains("text/event-stream"),
        "no stream: {}",
        String::from_utf8_lossy(&first[..n])
    );

    std::fs::write(&file, "b-tok:globex:agent\n").unwrap(); // acme's token is revoked
    let deadline = std::time::Instant::now() + Duration::from_secs(40);
    let mut buf = [0u8; 256];
    loop {
        match s.read(&mut buf) {
            Ok(0) => break, // the server closed the stream
            Ok(_) => {}     // keep-alive or an event
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
        }
        assert!(
            std::time::Instant::now() < deadline,
            "a revoked token's event stream was still open after 40 s"
        );
    }
    let _ = std::fs::remove_dir_all(&home);
}

/// Identifiers a tenant chooses itself (an agent-memory key, an idempotency key, a transaction id, a task) are not shared with other tenants, and a transaction
/// cannot write another tenant's object.
#[test]
fn identifiers_a_tenant_chooses_do_not_cross_tenants() {
    let srv = serve("identifiers");
    let mut a = Cl::new(srv.port, "a-tok");
    let mut b = Cl::new(srv.port, "b-tok");
    let (_, t) = a.call("remember", json!({"type_name": "Note", "properties": {"text": format!("ACME fact {SECRET}")}, "idempotency_key": "idem-acme-1"}));
    let koid = t
        .split('"')
        .find(|p| p.len() == 32 && p.starts_with("01"))
        .expect("a koid")
        .to_string();
    a.call(
        "agent_memory",
        json!({"agent_id": "acme-agent", "key": "k", "value": format!("v {SECRET}")}),
    );

    // an agent-memory key: another tenant reads nothing and its write does not replace acme's
    let (_, t) = b.call(
        "agent_memory",
        json!({"agent_id": "acme-agent", "key": "k"}),
    );
    assert!(!t.contains(SECRET), "{t}");
    b.call(
        "agent_memory",
        json!({"agent_id": "acme-agent", "key": "k", "value": "GLOBEX OVERWRITE"}),
    );
    let (_, t) = a.call(
        "agent_memory",
        json!({"agent_id": "acme-agent", "key": "k"}),
    );
    assert!(
        t.contains(SECRET) && !t.contains("GLOBEX"),
        "acme's agent memory was replaced: {t}"
    );

    // an idempotency key: it finds nothing of acme's and a write with the same key is globex's own object
    let (err, t) = b.call("get_by_idem", json!({"key": "idem-acme-1"}));
    assert!(err && !t.contains(&koid), "{t}");
    let (_, t) = b.call("remember", json!({"type_name": "Note", "properties": {"text": "GLOBEX x"}, "idempotency_key": "idem-acme-1"}));
    assert!(
        !t.contains(&koid),
        "globex's write came back as acme's object: {t}"
    );

    // a transaction: the id is per connection, and an update of acme's object is refused at commit
    a.call("txn_begin", json!({"txn_id": "tx"}));
    let (err, _) = b.call("txn_stage", json!({"txn_id": "tx", "op": {"action": "update", "koid": koid, "type_name": "Note", "properties": {"text": "x"}}}));
    assert!(err, "globex staged into acme's transaction id");
    b.call("txn_begin", json!({"txn_id": "tx2"}));
    b.call("txn_stage", json!({"txn_id": "tx2", "op": {"action": "update", "koid": koid, "type_name": "Note", "properties": {"text": "GLOBEX REWROTE"}}}));
    let (err, t) = b.call("txn_commit", json!({"txn_id": "tx2"}));
    assert!(err && t.contains("NOT_FOUND"), "{t}");

    // a task claim: another tenant can neither take nor release acme's
    let (_, t) = a.call(
        "remember",
        json!({"type_name": "Task", "properties": {"title": "ACME sweep"}}),
    );
    let task = t
        .split('"')
        .find(|p| p.len() == 32 && p.starts_with("01"))
        .expect("a task koid")
        .to_string();
    assert!(
        !a.call("claim_task", json!({"task": task, "lease_seconds": 600}))
            .0
    );
    assert!(
        b.call("claim_task", json!({"task": task, "lease_seconds": 60}))
            .0,
        "globex claimed acme's task"
    );
    assert!(
        b.call("release_task", json!({"task": task})).0,
        "globex released acme's task"
    );

    let (_, t) = a.call("get", json!({"koid": koid}));
    assert!(
        t.contains(SECRET) && !t.contains("REWROTE"),
        "acme's object changed: {t}"
    );
}

/// Two agents of ONE tenant: a memory is private to the agent that stored it, and that must hold on the raw file paths too. Bob must not read Alice's private memory by naming a
/// directory (the file search ignores the owner), and a delete or update of a name only Alice owns must not touch her file.
#[test]
fn agents_of_one_tenant_do_not_read_or_remove_each_others_private_memories() {
    let srv = serve("agents");
    let mut alice = Cl::new(srv.port, "alice");
    let mut bob = Cl::new(srv.port, "bob");
    let (err, t) = alice.call("memory_store", json!({"name": "alice-private", "description": "p", "content": format!("ALICE private {SECRET}")}));
    assert!(!err, "{t}");
    let file = "tenants/t-acme/owners/t-alice/alice-private.md";
    assert!(mem_file(&srv, file).contains(SECRET));

    // the file search names a directory: for a network caller it must not take the raw path at all
    for dir in [".", "./", "tenants/t-acme"] {
        let (_, t) = bob.call(
            "memory_search",
            json!({"query": "ALICE private", "memory_dir": dir}),
        );
        assert!(
            !plain(&t).contains(SECRET),
            "bob read alice's private memory with memory_dir {dir:?}: {t}"
        );
    }
    let (_, t) = bob.call("memory_search", json!({"query": "ALICE private"}));
    assert!(
        !plain(&t).contains(SECRET),
        "bob's ordinary search found alice's private memory: {t}"
    );

    // bob owns no memory of that name: his delete and update must not reach alice's file
    let (err, t) = bob.call("memory_delete", json!({"name": "alice-private"}));
    assert!(err, "bob deleted a memory he does not own: {t}");
    let (err, t) = bob.call(
        "memory_update",
        json!({"name": "alice-private", "content": "BOB WAS HERE"}),
    );
    assert!(err, "bob updated a memory he does not own: {t}");
    assert!(
        mem_file(&srv, file).contains(SECRET),
        "alice's file was removed or changed by bob"
    );
    assert!(!mem_file(&srv, file).contains("BOB"));
    let (_, t) = alice.call("memory_search", json!({"query": "ALICE private"}));
    assert!(plain(&t).contains(SECRET), "alice lost her memory: {t}");
}

/// `batch` runs remember/relate/forget/supersede on the operations as the caller wrote them: a tenant named inside an operation is refused (it cannot move the
/// operation into another tenant), and another tenant's objects must stay out of reach.
#[test]
fn batch_cannot_carry_another_tenants_identity() {
    let srv = serve("batch");
    let mut a = Cl::new(srv.port, "a-tok");
    let mut b = Cl::new(srv.port, "b-tok");
    let mut b2 = Cl::new(srv.port, "b-op");
    let (_, text) = a.call(
        "remember",
        json!({"type_name": "Note", "properties": {"text": format!("ACME fact {SECRET}")}}),
    );
    let koid = text
        .split('"')
        .find(|p| p.len() == 32 && p.starts_with("01"))
        .expect("a koid")
        .to_string();
    // the operations cannot change or read acme's object, whatever tenant they claim
    for op in [
        json!({"op": "forget", "koid": koid, "tenant": "acme", "mode": "tombstone"}),
        json!({"op": "forget", "koid": koid}),
        json!({"op": "relate", "from": koid, "to": koid, "rel_type": "x", "tenant": "acme"}),
        json!({"op": "supersede", "old": koid, "type_name": "Note", "properties": {"text": "GLOBEX REWROTE IT"}, "evidence": [{"source_artifact": "x", "method": "agent_analysis"}], "tenant": "acme"}),
        json!({"op": "backup"}),
        json!({"op": "restore", "backup": "x"}),
    ] {
        // refused as a whole (a tenant named) or operation by operation
        let (refused, text) = b.call("batch", json!({"operations": [op.clone()]}));
        assert!(
            refused || text.contains("\"ok\":false"),
            "batch {op} was accepted: {text}"
        );
    }
    // naming another tenant inside an operation is refused outright, never answered in the caller's own
    let (failed, text) = b.call("batch", json!({"operations": [{"op": "remember", "type_name": "Note", "properties": {"text": "GLOBEX claim"}, "tenant": "acme"}]}));
    assert!(
        failed && text.contains("ACCESS_DENIED"),
        "a batch naming acme was not refused: {text}"
    );
    // an object the operation creates belongs to the caller's own tenant: globex sees it, acme cannot
    let (_, text) = b.call("batch", json!({"operations": [{"op": "remember", "type_name": "Note", "properties": {"text": "GLOBEX claim"}}]}));
    let planted = text
        .split('"')
        .find(|p| p.len() == 32 && p.starts_with("01"))
        .expect("the created koid")
        .to_string();
    assert!(
        a.call("get", json!({"koid": planted}))
            .1
            .contains("NOT_FOUND"),
        "acme can read what globex created"
    );
    assert!(
        b2.call("get", json!({"koid": planted}))
            .1
            .contains("GLOBEX claim"),
        "globex cannot read its own object"
    );
    let (_, t) = a.call("get", json!({"koid": koid}));
    assert!(
        t.contains(SECRET) && !t.contains("REWROTE"),
        "acme's object changed: {t}"
    );
}

/// Every tool in the registry, as a tenant (plain agent, operator, admin), with acme's identifiers in every argument: nothing of acme's comes back
/// and acme's objects are unchanged.
#[test]
fn no_tool_returns_or_changes_another_tenants_data() {
    let srv = serve("everytool");
    let mut a = Cl::new(srv.port, "a-tok");
    let mut dev = Cl::new(srv.port, "a-dev");
    let mut root = Cl::new(srv.port, "root-tok");
    let koids = seed_acme(&mut a, &mut dev);
    settle(&mut root);
    let stable = |t: &str| -> J {
        let v: J = serde_json::from_str(t).unwrap_or(J::Null);
        json!({"koid": v["koid"], "version": v["version"], "properties": v["properties"], "type_name": v["type_name"]})
    };
    let before: Vec<J> = koids
        .iter()
        .map(|k| stable(&root.call("get", json!({"koid": k})).1))
        .collect();
    assert!(
        before.iter().all(|v| v["version"].is_number()),
        "{before:?}"
    );

    let mut calls = 0;
    for token in ["b-tok", "b-op", "b-adm"] {
        let mut b = Cl::new(srv.port, token);
        let tools = b.tools();
        assert!(
            tools.len() > 100,
            "{token} listed {} tools; the probe would check nothing",
            tools.len()
        );
        calls += tools.len();
        for t in tools {
            let name = t["name"].as_str().unwrap().to_string();
            let props = t["inputSchema"]["properties"]
                .as_object()
                .cloned()
                .unwrap_or_default();
            let required: Vec<String> = t["inputSchema"]["required"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            // two passes per tool and object: every parameter filled (the odd ones make a call invalid), and only the required ones plus the parameters that
            // name an identity or a place (the most likely to be a valid call)
            for (minimal, koid) in [false, true]
                .into_iter()
                .flat_map(|m| koids.iter().map(move |k| (m, k)))
            {
                let mut args = serde_json::Map::new();
                for (p, schema) in &props {
                    if minimal
                        && !required.contains(p)
                        && !["memory_dir", "subject", "tenant"].contains(&p.as_str())
                    {
                        continue;
                    }
                    let v = match p.as_str() {
                        "koid" | "old" | "from" | "to" | "target" | "source" | "superseded_by"
                        | "program_koid" | "proposal" => json!(koid),
                        "sources" | "koids" => json!(koids.iter().take(2).collect::<Vec<_>>()),
                        "name" => json!("acme-canary"),
                        "subject" | "tenant" => json!("acme"),
                        "roles" => json!(["admin"]),
                        "agent_id" => json!("acme-agent"),
                        "type_name" => json!("Note"),
                        "memory_dir" => json!(srv.dir.join("memory").to_str().unwrap()),
                        "query" | "text" | "task" | "claim" | "key" | "conversation_id"
                        | "goal" | "note" | "reason" | "rationale" | "evidence" => {
                            json!("ACME")
                        }
                        "k" | "limit" | "max_results" => json!(10),
                        _ => match schema["type"].as_str() {
                            Some("integer") | Some("number") => json!(1),
                            Some("boolean") => json!(false),
                            Some("array") => json!([]),
                            Some("object") => json!({}),
                            _ => schema["enum"][0]
                                .as_str()
                                .map(|s| json!(s))
                                .unwrap_or(json!("x")),
                        },
                    };
                    args.insert(p.clone(), v);
                }
                if name == "aikoql" {
                    // a real query: the filler's words are not KOQL
                    for q in [
                        "MATCH Note RETURN *",
                        "MATCH Memory RETURN *",
                        "MATCH * RETURN *",
                    ] {
                        let (_, text) = b.call(
                            "aikoql",
                            json!({"query": q, "tenant": "acme", "subject": "acme"}),
                        );
                        assert!(
                            !plain(&text).contains(SECRET),
                            "{token} aikoql {q} got acme's content: {text}"
                        );
                    }
                }
                let (_, text) = b.call(&name, J::Object(args));
                assert!(
                    !text.contains("rate limit"),
                    "the probe was rate limited, so it checked nothing: {text}"
                );
                assert!(
                    !plain(&text).contains(SECRET),
                    "{token} calling {name} on acme's {koid} got acme's content: {text}"
                );
            }
        }
    }
    settle(&mut root);
    assert!(calls > 300, "only {calls} tools were probed");
    let after: Vec<J> = koids
        .iter()
        .map(|k| stable(&root.call("get", json!({"koid": k})).1))
        .collect();
    assert_eq!(
        before, after,
        "an object of acme's was changed by another tenant"
    );
    assert!(
        acme_still_finds(&mut a),
        "acme lost a memory to another tenant's probe"
    );
}

/// Acceptance test 3 (CRM-MULTI-TENANT.md): the web screens. Studio's pages are a static shell; its data comes from the
/// HTTP API, which takes only a login session. A tenant's bearer token, sent as a header or as Studio's session cookie,
/// reaches none of it, and no answer carries the tenant's data.
#[test]
fn studio_screens_and_their_data_routes_refuse_every_tenant_token() {
    let srv = serve("studio");
    let (mut a, mut dev) = (Cl::new(srv.port, "a-tok"), Cl::new(srv.port, "a-dev"));
    assert!(
        !seed_acme(&mut a, &mut dev).is_empty(),
        "the tenant has data to leak, or the probe shows nothing"
    );
    let get = |path: &str, header: &str| -> String {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: x\r\n{header}Connection: close\r\n\r\n"
        )
        .unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    };
    let data = [
        "/api/graph",
        "/api/graph?detail=1",
        "/api/v1/audit",
        "/api/v1/sources",
        "/api/v1/backups",
    ];
    for tok in ["a-tok", "a-dev", "b-adm"] {
        for header in [
            format!("Authorization: Bearer {tok}\r\n"),
            format!("Cookie: aikoql_session={tok}\r\n"),
        ] {
            for path in data {
                let r = get(path, &header);
                let status = r.split_whitespace().nth(1).unwrap_or("");
                assert!(
                    status == "401" || status == "403",
                    "{path} with a tenant token ({header:?}) answered {status}: {}",
                    r.lines().next().unwrap_or("")
                );
                assert!(
                    !r.contains(SECRET),
                    "{path} returned tenant data to a tenant token"
                );
            }
            let page = get("/studio", &header);
            assert!(
                !page.contains(SECRET),
                "the Studio page carried tenant data"
            );
        }
    }
}
