//! Extracted verbatim from server.rs (PRR-7). P5-M11 (ND-11) adds the
//! server lifecycle: graceful shutdown (drain → cancel → exit), the
//! connection cap, capped frame reads, and the request-timeout wrapper.

use crate::session::*;
use crate::tools::TxnRegistry;
use crate::{
    error, info, thread, warn, Arc, AtomicU64, BufRead, BufReader, HashMap, HashSet, Kernel, Mutex,
    Ordering, TcpListener, TcpStream, J, PROTOCOL_VERSION,
};
// Test-only (the stdio client below) — unused in the bin target.
#[cfg(test)]
use crate::{json, SystemClock};

use crate::dispatcher::*;
use crate::protocol::*;
use aikoql_runtime::streaming::CancellationToken;
use aikoql_storage_v2::engine::StorageAdminApi;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

pub(crate) static ACTIVE_CONNECTIONS: AtomicU64 = AtomicU64::new(0);
pub(crate) static STREAM_ID: AtomicU64 = AtomicU64::new(0);
/// P5-M11: live client sockets, keyed by stream id — the shutdown drain
/// shutdown(Both)s them so idle handlers blocked in fill_buf wake and close
/// instead of holding the drain to its deadline. Handlers remove their entry
/// on exit, so the registry stays bounded. Shared with the D-15 native
/// listener (its readers block on framed reads, the same drain wakes them).
pub(crate) static CLIENT_STREAMS: Mutex<Vec<(u64, TcpStream)>> = Mutex::new(Vec::new());
/// P5-M11: set by the `shutdown` method — stops the accept loop and makes
/// every handler close its connection after its current exchange.
pub(crate) static SHUTDOWN_FLAG: AtomicBool = AtomicBool::new(false);
/// P5-M11: tokens of in-flight koql requests — the drain cancels all of
/// them. `run_with_timeout` registers/unregisters; entries are per-query
/// and removed on completion, so the registry stays bounded.
static ACTIVE_QUERIES: Mutex<Vec<CancellationToken>> = Mutex::new(Vec::new());

/// P5-M11: run one request with a wall-clock deadline. On timeout the token
/// is cancelled and the caller gets -32002. The token is registered while
/// the request runs so the shutdown drain can cancel it.
///
/// ponytail: the synchronous interpreter cannot be force-killed mid-query —
/// a non-parking long query finishes on its own after the token is
/// cancelled; the caller is already gone (the rx side was dropped).
pub(crate) fn run_with_timeout<F, T>(request_timeout_secs: u64, f: F) -> Result<T, (i64, String)>
where
    F: FnOnce(CancellationToken) -> Result<T, (i64, String)> + Send + 'static,
    T: Send + 'static,
{
    let token = CancellationToken::new();
    {
        let mut active = ACTIVE_QUERIES.lock().unwrap(); // justified: Mutex poison is unrecoverable
        active.push(token.clone());
    }
    let (tx, rx) = std::sync::mpsc::channel::<Result<T, (i64, String)>>();
    let worker_token = token.clone();
    thread::spawn(move || {
        let r = f(worker_token);
        let _ = tx.send(r); // the waiter may already be gone (timeout)
    });
    match rx.recv_timeout(Duration::from_secs(request_timeout_secs)) {
        Ok(r) => {
            unregister(&token);
            r
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            token.cancel();
            unregister(&token);
            Err((
                -32002,
                format!("request timed out after {request_timeout_secs}s and was cancelled"),
            ))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            // The worker panicked or exited without sending.
            unregister(&token);
            Err((-32603, "request worker exited without a result".into()))
        }
    }
}

fn unregister(token: &CancellationToken) {
    let mut active = ACTIVE_QUERIES.lock().unwrap(); // justified: Mutex poison is unrecoverable
    active.retain(|t| !t.ptr_eq(token));
}
pub(crate) fn handle_tcp_client(
    kernel: &Arc<Kernel>,
    stream: TcpStream,
    db_path: Arc<String>,
    auth: &Arc<TcpAuthTable>,
    rate_limit: Arc<Mutex<crate::rate_limiter::RateLimiter>>,
    admin: Option<Arc<dyn StorageAdminApi>>,
    request_timeout_secs: u64,
    max_connections: u64,
    tls: Option<Arc<rustls::ServerConfig>>,
) {
    let peer = stream
        .peer_addr()
        .map(|a| a.to_string())
        // justified: log-only cosmetic — unknown peer on failure
        .unwrap_or_default();
    // D-20 (sv013, as the native listener): the read timeout is the
    // shutdown wake — on Windows the drain's shutdown() on the registered
    // clone does not wake a read blocked on another handle (a plain recv or
    // the TLS reader's peek), so without it an idle connection stalls the
    // drain for its whole deadline. Set before the split: every clone shares
    // it, and a TLS handshake restores it after its own bound.
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    // the drain's handle on the raw socket (closing it wakes a TLS reader too)
    let reg_stream = stream.try_clone();
    let (read_half, mut write_half) = match crate::tls::split(stream, tls.as_ref()) {
        Ok(h) => h,
        Err(e) => {
            warn!(%peer, %e, "client connection setup failed (TLS handshake?) — dropping it");
            return;
        }
    };
    // P1-19: CAS admission (the P0-04 pattern) — the slot is RESERVED
    // atomically here, so an accept burst can never push the served count
    // over the cap (sv012). Rejection keeps sv003's frame-before-drop order.
    let admitted = ACTIVE_CONNECTIONS
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
            (cur < max_connections).then_some(cur + 1)
        })
        .is_ok();
    if !admitted {
        write_frame(
            &mut write_half,
            err_frame(
                &J::Null,
                -32000,
                &format!("server connection limit reached ({max_connections})"),
            ),
        );
        warn!(%peer, "client rejected: connection limit reached ({max_connections})");
        return;
    }
    info!(%peer, "client connected");
    // Register for the shutdown drain (active close wakes idle handlers).
    let sid = STREAM_ID.fetch_add(1, Ordering::Relaxed);
    if let Ok(reg_stream) = reg_stream {
        CLIENT_STREAMS.lock().unwrap().push((sid, reg_stream)); // justified: Mutex poison is unrecoverable
    }
    let mut reader = BufReader::new(read_half);
    let writer = Arc::new(Mutex::new(write_half));
    let mut sub_ids: HashSet<String> = HashSet::new();
    // R5 (review round 3): the limiter is process-shared and keyed by
    // principal in the dispatcher — not created per connection here.
    // PRR-2: TCP identity comes exclusively from a verified --tcp-token.
    let mut session = McpSession {
        trust_mode: TrustMode::Tcp,
        tool_groups: Default::default(),
        ..Default::default()
    };
    // P5-M11: connection-scoped transaction handles (sv011).
    let txns: TxnRegistry = Mutex::new(HashMap::new());
    let mut authenticated = false;
    // AK-5: the token and identity this connection was admitted as; checked before every request, so revoking or re-issuing the token ends the
    // sessions it opened and not only new ones
    let mut admitted_as: Option<(String, crate::session::TcpIdentity)> = None;
    // P5-M11: capped frame reads — an oversized line drops the connection
    // (bounded allocation, never a crash), and a trickling line can still
    // complete. `reader.lines()` reads unbounded, so this replaces it.
    const MAX_FRAME_BYTES: usize = 1024 * 1024;
    let mut line_buf: Vec<u8> = Vec::new();
    'conn: loop {
        line_buf.clear();
        loop {
            let available = match reader.fill_buf() {
                Ok(a) => a,
                // the 200 ms wake: stop for the drain, else keep waiting (a
                // partial line stays in line_buf)
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if SHUTDOWN_FLAG.load(Ordering::Relaxed) {
                        break 'conn;
                    }
                    // AK-5: a connection that only listens (a live-query subscriber) is dropped too once its token is revoked
                    if let Some((token, ident)) = &admitted_as {
                        if !auth.still_holds(token, ident) {
                            warn!(%peer, "TCP client dropped: its token was revoked or changed");
                            break 'conn;
                        }
                    }
                    continue;
                }
                Err(_) => break 'conn,
            };
            if available.is_empty() {
                break 'conn; // EOF
            }
            match available.iter().position(|&b| b == b'\n') {
                Some(pos) => {
                    line_buf.extend_from_slice(&available[..pos]);
                    reader.consume(pos + 1);
                    break; // one complete line in line_buf
                }
                None => {
                    let len = available.len();
                    line_buf.extend_from_slice(available);
                    reader.consume(len);
                    if line_buf.len() > MAX_FRAME_BYTES {
                        warn!(%peer, bytes = line_buf.len(), "oversized frame — dropping connection");
                        break 'conn;
                    }
                    // partial line — re-fill (blocks for the next bytes)
                }
            }
        }
        let line = String::from_utf8_lossy(&line_buf);
        if line.trim().is_empty() {
            continue;
        }
        let msg: J = match crate::protocol::parse_json_unique_keys(line.trim()) {
            Ok(v) => v,
            Err(e) => {
                let mut out = writer.lock().unwrap(); // justified: Mutex poison is unrecoverable
                write_frame(
                    &mut *out,
                    err_frame(&J::Null, -32700, &format!("parse error: {}", e)),
                );
                continue;
            }
        };
        // PRR-2 auth gate: only initialize (token check) and ping are allowed
        // before authentication; everything else is rejected and the
        // connection dropped (fail-closed).
        if !authenticated {
            let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
            if method == "initialize" {
                let params = msg.get("params").cloned().unwrap_or(J::Null);
                let token = params.get("token").and_then(|t| t.as_str()).unwrap_or("");
                match auth.lookup(token) {
                    Some(ident) => {
                        session.agent_id = ident.agent.clone();
                        session.tenant = ident.tenant.clone();
                        session.roles = ident.roles.clone();
                        authenticated = true;
                        admitted_as = Some((token.to_string(), ident));
                        info!(%peer, roles = %session.roles.join(","), "TCP client authenticated");
                    }
                    None => {
                        let mut out = writer.lock().unwrap(); // justified: Mutex poison is unrecoverable
                        if let Some(id) = msg.get("id").cloned() {
                            write_frame(
                                &mut *out,
                                err_frame(
                                    &id,
                                    -32001,
                                    "invalid or missing token — pass a --tcp-token value as params.token to initialize",
                                ),
                            );
                        }
                        warn!(%peer, "TCP client rejected: invalid token");
                        break 'conn;
                    }
                }
            } else if method != "ping" {
                let mut out = writer.lock().unwrap(); // justified: Mutex poison is unrecoverable
                if let Some(id) = msg.get("id").cloned() {
                    write_frame(
                        &mut *out,
                        err_frame(
                            &id,
                            -32001,
                            "authentication required — call initialize with a valid token first",
                        ),
                    );
                }
                warn!(%peer, method = %method, "TCP client rejected: unauthenticated");
                break 'conn;
            }
        }
        if let Some((token, ident)) = &admitted_as {
            if !auth.still_holds(token, ident) {
                let mut out = writer.lock().unwrap(); // justified: Mutex poison is unrecoverable
                if let Some(id) = msg.get("id").cloned() {
                    write_frame(
                        &mut *out,
                        err_frame(
                            &id,
                            -32001,
                            "token revoked or changed: connect again with a current token",
                        ),
                    );
                }
                warn!(%peer, "TCP client dropped: its token was revoked or changed");
                break 'conn;
            }
        }
        handle_message(
            kernel,
            &mut sub_ids,
            &writer,
            &rate_limit,
            &db_path,
            &mut session,
            msg,
            admin.as_deref(),
            request_timeout_secs,
            &txns,
        );
        // P5-M11: after a shutdown ack the handler closes its connection —
        // the caller sees EOF right after {"shutting_down": true}.
        if SHUTDOWN_FLAG.load(Ordering::Relaxed) {
            break 'conn;
        }
    }
    ACTIVE_CONNECTIONS.fetch_sub(1, Ordering::Relaxed);
    CLIENT_STREAMS.lock().unwrap().retain(|(id, _)| *id != sid); // justified: Mutex poison is unrecoverable
    info!(%peer, "client disconnected");
}
pub(crate) fn run_tcp_listener(
    kernel: Arc<Kernel>,
    listener: TcpListener,
    auth: Arc<TcpAuthTable>,
    db_path: Arc<String>,
    rate_limit: Arc<Mutex<crate::rate_limiter::RateLimiter>>,
    admin: Option<Arc<dyn StorageAdminApi>>,
    request_timeout_secs: u64,
    max_connections: u64,
    tls: Option<Arc<rustls::ServerConfig>>,
) {
    info!(
        addr = %listener.local_addr().map(|a| a.to_string()).unwrap_or_default(),
        db = %db_path,
        tls = tls.is_some(),
        "aikoql-mcp TCP server ready (token auth required)"
    );
    // P5-M11: nonblocking accept so the shutdown flag can stop the loop —
    // `listener.incoming()` blocks forever and would hang sv001's exit wait.
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    while !SHUTDOWN_FLAG.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                // Windows accepts inherit nonblocking from the listener —
                // the handler's reads must block, so reset it per socket.
                let _ = stream.set_nonblocking(false);
                // P5-M11 connection cap: the handler admits via CAS — the
                // -32000 frame (sv003) is sent from handle_tcp_client.
                let k = kernel.clone();
                let db = db_path.clone();
                let auth = auth.clone();
                let rl = rate_limit.clone();
                let admin = admin.clone();
                let tls = tls.clone();
                thread::spawn(move || {
                    handle_tcp_client(
                        &k,
                        stream,
                        db,
                        &auth,
                        rl,
                        admin,
                        request_timeout_secs,
                        max_connections,
                        tls,
                    )
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => error!("accept error: {}", e),
        }
    }
    // P5-M11 drain: cancel in-flight queries, actively close every remaining
    // socket (wakes idle handlers blocked in fill_buf), then wait for the
    // handlers to exit. The deadline is a backstop only — the handlers are
    // all unblocked now and close promptly.
    drain_listener(request_timeout_secs);
    info!(
        connections = ACTIVE_CONNECTIONS.load(Ordering::Relaxed),
        "TCP server drained and stopped"
    );
}

/// P5-M11 drain, shared by the MCP and D-15 native listeners: cancel
/// in-flight queries, actively close every registered socket, then wait for
/// the handlers to exit (bounded by the request-timeout deadline).
pub(crate) fn drain_listener(request_timeout_secs: u64) {
    {
        let mut active = ACTIVE_QUERIES.lock().unwrap(); // justified: Mutex poison is unrecoverable
        for t in active.iter() {
            t.cancel();
        }
        active.clear();
    }
    {
        let streams = CLIENT_STREAMS.lock().unwrap(); // justified: Mutex poison is unrecoverable
        for (_, s) in streams.iter() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(request_timeout_secs);
    while ACTIVE_CONNECTIONS.load(Ordering::Relaxed) > 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
}
pub(crate) fn run_stdio(
    kernel: &Arc<Kernel>,
    db_path: &Arc<String>,
    rate_limit: Arc<Mutex<crate::rate_limiter::RateLimiter>>,
    admin: Option<Arc<dyn StorageAdminApi>>,
    request_timeout_secs: u64,
) {
    info!(db = %db_path, protocol = PROTOCOL_VERSION, "aikoql-mcp ready");
    // A bare terminal run looks like a hang — this is a server, not a REPL.
    // stderr only: stdout carries MCP protocol frames.
    eprintln!(
        "waiting for an MCP client on stdin/stdout \
         (connect one, e.g. `claude mcp add aikoql -- aikoql serve <db>`; \
         for an interactive prompt run: aikoql shell)"
    );
    let stdout = Arc::new(Mutex::new(std::io::stdout()));
    // AG-12b: server-initiated frames (sampling) leave via this stdout.
    crate::sampling::register_sink(stdout.clone());
    let mut sub_ids: HashSet<String> = HashSet::new();
    let mut session = McpSession::default();
    // P5-M11: the stdio connection gets its own txn handle registry.
    let txns: TxnRegistry = Mutex::new(HashMap::new());
    let stdin = std::io::stdin();
    // AG-12b: a reader thread owns stdin, so replies to server-initiated
    // requests (sampling) reach their waiter while a tool is still running.
    let (tx, rx) = std::sync::mpsc::channel::<J>();
    let read_stdout = stdout.clone();
    std::thread::spawn(move || {
        for line in stdin.lock().lines() {
            let line = match line {
                Ok(l) => l,
                Err(e) => {
                    info!("stdio loop ended: read error: {e}");
                    break;
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            let msg: J = match crate::protocol::parse_json_unique_keys(line.trim()) {
                Ok(v) => v,
                Err(e) => {
                    let mut out = read_stdout.lock().unwrap(); // justified: Mutex poison is unrecoverable
                    write_frame(
                        &mut *out,
                        err_frame(&J::Null, -32700, &format!("parse error: {}", e)),
                    );
                    continue;
                }
            };
            // a frame with an id but no method is a reply to a
            // server-initiated request (sampling): deliver it, not dispatch
            if msg.get("method").is_none() {
                if let Some(id) = msg.get("id").and_then(|i| i.as_u64()) {
                    if crate::sampling::deliver(id, msg.clone()) {
                        continue;
                    }
                }
            }
            if tx.send(msg).is_err() {
                break; // the main loop is gone
            }
        }
    });
    while let Ok(msg) = rx.recv() {
        handle_message(
            kernel,
            &mut sub_ids,
            &stdout,
            &rate_limit,
            db_path,
            &mut session,
            msg,
            admin.as_deref(),
            request_timeout_secs,
            &txns,
        );
        // P5-M11: a shutdown ack ends the stdio loop too — the client's
        // stdin close (EOF) then exits the process cleanly.
        if SHUTDOWN_FLAG.load(Ordering::Relaxed) {
            info!("stdio loop ended: shutdown flag");
            break;
        }
    }
    info!("stdio loop ended: eof");
}

#[cfg(test)]
#[cfg(test)]
mod tcp_auth_tests {
    // PRR-2 acceptance matrix: unauthenticated → reject; wrong token → reject;
    // user token → server identity, no escalation; admin → privileged tools;
    // tenant A cannot read tenant B; per-call roles never elevate.
    use super::*;
    use crate::session::TcpAuthTable;
    use std::io::{BufRead, BufReader, Write};

    static DB_SEQ: AtomicU64 = AtomicU64::new(0);

    fn spawn_server(token_specs: &[&str]) -> std::net::SocketAddr {
        spawn_server_with_limit(token_specs, 1000)
    }

    fn spawn_server_with_limit(token_specs: &[&str], max_per_minute: u64) -> std::net::SocketAddr {
        spawn_server_at(token_specs, max_per_minute).0
    }

    /// The server's address and its database path (the audit log sits beside it).
    fn spawn_server_at(
        token_specs: &[&str],
        max_per_minute: u64,
    ) -> (std::net::SocketAddr, String) {
        // ponytail: this db stays open in the detached listener thread for
        // the process lifetime, so no sweeper can remove it (Windows locks
        // the dir) — a pid-unique dir per spawn is the accepted leak.
        let db = std::env::temp_dir().join(format!(
            "mcp-tcp-auth-{}-{}",
            std::process::id(),
            DB_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&db);
        let engine = aikoql_storage_v2::AikoqlStorageEngineV2::open(&db).expect("open engine");
        let kernel =
            Kernel::open(Arc::new(engine), Arc::new(SystemClock), 0xA9C9).expect("open kernel");
        let specs: Vec<String> = token_specs.iter().map(|s| s.to_string()).collect();
        let auth = Arc::new(TcpAuthTable::parse(&specs).expect("valid token specs"));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().unwrap();
        let db_path = Arc::new(db.to_str().unwrap().to_string());
        let db_str = db_path.to_string();
        let rate_limit = Arc::new(Mutex::new(crate::rate_limiter::RateLimiter::new(
            true,
            max_per_minute,
        )));
        thread::spawn(move || {
            run_tcp_listener(
                Arc::new(kernel),
                listener,
                auth,
                db_path,
                rate_limit,
                None,
                30,
                1000,
                None,
            )
        });
        (addr, db_str)
    }

    struct TcpClient {
        stream: TcpStream,
        reader: BufReader<TcpStream>,
        next_id: u64,
    }

    impl TcpClient {
        fn connect(addr: std::net::SocketAddr) -> Self {
            let stream = TcpStream::connect(addr).expect("connect");
            // a server that never answers fails the test instead of hanging the run
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(60)))
                .unwrap();
            let reader = BufReader::new(stream.try_clone().unwrap());
            TcpClient {
                stream,
                reader,
                next_id: 1,
            }
        }

        /// Send one request, read one frame. Panics if the connection closes.
        fn req(&mut self, method: &str, params: J) -> J {
            let id = self.next_id;
            self.next_id += 1;
            let line =
                json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string() + "\n";
            self.stream.write_all(line.as_bytes()).unwrap();
            self.stream.flush().unwrap();
            let mut resp = String::new();
            let n = self.reader.read_line(&mut resp).unwrap();
            if n == 0 {
                panic!("server closed connection before responding to {method}");
            }
            serde_json::from_str(&resp).unwrap()
        }

        fn init(&mut self, token: &str) -> J {
            self.req("initialize", json!({"token": token}))
        }

        fn call(&mut self, tool: &str, args: J) -> J {
            self.req("tools/call", json!({"name": tool, "arguments": args}))
        }

        /// Returns 0 on EOF (server dropped the connection).
        fn read_line_or_eof(&mut self) -> usize {
            let mut buf = String::new();
            self.reader.read_line(&mut buf).unwrap()
        }
    }

    #[test]
    fn tcp_rate_limit_rejects_excess_tool_calls() {
        let addr = spawn_server_with_limit(&["user1:acme:viewer"], 3);
        let mut c = TcpClient::connect(addr);
        let init = c.init("user1");
        assert!(init.get("error").is_none(), "expected auth ok, got {init}");
        for _ in 0..3 {
            let r = c.call("list_programs", json!({}));
            assert!(
                r.get("error").is_none(),
                "call under limit must pass, got {r}"
            );
        }
        let r = c.call("list_programs", json!({}));
        let msg = r
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .unwrap_or_default();
        assert!(msg.contains("rate limit exceeded"), "got {r}");
        // Error frame, not a drop — the next call is also rejected, not EOF.
        assert!(c.call("list_programs", json!({})).get("error").is_some());
    }

    #[test]
    fn tcp_rate_limit_is_shared_across_connections() {
        // R5 (review round 3): the budget is per PRINCIPAL (agent_id:tenant),
        // not per connection — one principal on two sockets still gets one
        // budget, so a second connection cannot double the allowance.
        // the limiter counts per wall-clock minute: a run that crosses one gets a fresh budget
        // halfway through, so such a run is repeated rather than judged
        let minute = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                / 60
        };
        for _ in 0..3 {
            let start = minute();
            let outcome = rate_limit_scenario();
            if minute() == start {
                outcome.unwrap();
                return;
            }
        }
        panic!("three runs in a row crossed a minute");
    }

    /// Two connections of one principal spend one budget of three calls.
    fn rate_limit_scenario() -> Result<(), String> {
        let addr = spawn_server_with_limit(&["user1:acme:viewer"], 3);
        let mut a = TcpClient::connect(addr);
        let mut b = TcpClient::connect(addr);
        for c in [&mut a, &mut b] {
            let init = c.init("user1");
            assert!(init.get("error").is_none(), "expected auth ok, got {init}");
        }
        for _ in 0..2 {
            assert!(
                a.call("list_programs", json!({})).get("error").is_none(),
                "conn A under limit"
            );
        }
        // Conn B shares the same principal budget — one call fills it.
        assert!(
            b.call("list_programs", json!({})).get("error").is_none(),
            "conn B shares the remaining budget"
        );
        // Budget exhausted: BOTH connections are now rejected.
        let msg = b
            .call("metrics", json!({}))
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .unwrap_or_default()
            .to_string();
        if !msg.contains("rate limit exceeded") {
            return Err(format!("got {msg}"));
        }
        if a.call("list_programs", json!({})).get("error").is_none() {
            return Err("conn A was not refused once the budget was spent".into());
        }
        Ok(())
    }

    #[test]
    fn tcp_unauthenticated_rejected_and_dropped() {
        let addr = spawn_server(&["s3cret:acme:viewer"]);
        let mut c = TcpClient::connect(addr);
        let resp = c.req("tools/list", J::Null);
        assert!(
            resp.get("error").is_some(),
            "expected auth error, got {resp}"
        );
        assert_eq!(
            c.read_line_or_eof(),
            0,
            "connection must be dropped after rejection"
        );
    }

    #[test]
    fn tcp_wrong_token_rejected_and_dropped() {
        let addr = spawn_server(&["s3cret:acme:viewer"]);
        let mut c = TcpClient::connect(addr);
        let resp = c.init("wrong-token");
        assert!(
            resp.get("error").is_some(),
            "expected auth error, got {resp}"
        );
        assert_eq!(c.read_line_or_eof(), 0, "connection must be dropped");
    }

    #[test]
    fn tcp_user_token_gets_server_identity_and_cannot_elevate() {
        let addr = spawn_server(&["user1:acme:viewer"]);
        let mut c = TcpClient::connect(addr);
        // Correct token → initialize succeeds.
        let resp = c.init("user1");
        assert!(resp.get("result").is_some(), "expected success, got {resp}");
        // Ping still works after auth.
        assert!(c.req("ping", J::Null).get("result").is_some());
        // session/init cannot set tenant/roles (method path, raw params).
        let r = c.req(
            "session/init",
            json!({"agent_id": "mallory", "tenant": "other", "roles": ["admin"]}),
        );
        assert!(
            r.get("error").is_some(),
            "session/init must reject identity fields: {r}"
        );
        // Privileged tool (deploy_program → developer) denied for viewer.
        let r = c.call("deploy_program", json!({"name": "p", "body": "x"}));
        assert!(
            r.get("error").is_some(),
            "viewer must be denied deploy_program: {r}"
        );
        // Per-call roles:["admin"] in arguments must not elevate.
        let r = c.call(
            "deploy_program",
            json!({"name": "p", "body": "x", "roles": ["admin"]}),
        );
        assert!(
            r.get("error").is_some(),
            "per-call admin roles must not elevate: {r}"
        );
        // Non-privileged tool works.
        let r = c.call("list_programs", json!({}));
        assert!(
            r.get("result").is_some(),
            "list_programs should succeed: {r}"
        );
    }

    /// SDK-07: a TCP client learns the identity its token gives it from initialize, named as
    /// token-assigned; an attempt to set identity per session is a coded INVALID_ARGUMENT.
    #[test]
    fn sdk07_tcp_identity_is_the_tokens_and_an_override_is_a_coded_refusal() {
        let addr = spawn_server(&["userA:tenantA:editor"]);
        let mut c = TcpClient::connect(addr);
        let resp = c.init("userA");
        let s = &resp["result"]["_meta"]["session"];
        assert_eq!(s["tenant"], "tenantA", "{resp}");
        assert_eq!(s["roles"], json!(["editor"]), "{resp}");
        assert_eq!(s["identity_source"], "token", "{resp}");
        for over in [
            json!({"tenant": "tenantB"}),
            json!({"roles": ["admin"]}),
            json!({"agent_id": "mallory"}),
        ] {
            let r = c.req("session/init", over.clone());
            assert_eq!(r["error"]["code"], -32602, "{over}: {r}");
            assert_eq!(
                r["error"]["data"]["code"], "INVALID_ARGUMENT",
                "{over}: {r}"
            );
        }
        let r = c.req("session/init", json!({"run_id": "r1"}));
        assert_eq!(r["result"]["session"]["tenant"], "tenantA", "{r}");
        assert_eq!(r["result"]["session"]["identity_source"], "token", "{r}");
    }

    /// A network call naming another tenant is refused before anything else is checked, on every
    /// method that takes arguments (tools/call incl. a txn_stage op, resources/read, prompts/get),
    /// and the refused attempt is audited.
    #[test]
    fn a_foreign_tenant_is_refused_first_on_every_method_and_audited() {
        let (addr, db) = spawn_server_at(&["userA:tenantA:editor"], 1000);
        let mut c = TcpClient::connect(addr);
        c.init("userA");
        let denied = |r: &J, what: &str| {
            assert_eq!(r["error"]["code"], -32001, "{what}: {r}");
            assert_eq!(r["error"]["data"]["code"], "ACCESS_DENIED", "{what}: {r}");
        };
        // before argument validation: an undeclared argument does not mask the refusal
        let r = c.call(
            "get",
            json!({"koid": "01a2", "tenant": "tenantB", "zz_unknown": 1}),
        );
        denied(&r, "get");
        let t = c.call("txn_begin", json!({}));
        let text = t["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let txn: J = serde_json::from_str(&text).unwrap_or(J::Null);
        let r = c.call(
            "txn_stage",
            json!({"txn_id": txn["txn_id"], "op": {"action": "create", "type_name": "n",
                   "properties": {}, "tenant": "tenantB"}}),
        );
        denied(&r, "txn_stage op");
        let r = c.req(
            "resources/read",
            json!({"uri": "aikoql://ko/01a2", "tenant": "tenantB"}),
        );
        denied(&r, "resources/read");
        let r = c.req("prompts/get", json!({"name": "x", "tenant": "tenantB"}));
        denied(&r, "prompts/get");
        let log = std::fs::read_to_string(crate::audit::audit_log_path(&db)).unwrap_or_default();
        assert!(
            log.lines()
                .any(|l| l.contains("\"tool\":\"get\"") && l.contains("ACCESS_DENIED")),
            "the refused cross-tenant call left no audit line: {log}"
        );
    }

    /// Every refusal of a foreign tenant over TCP is audited exactly once (`denied:tenant`), on
    /// every method that takes params: tools/call (top level, a txn_stage op, a batch operation),
    /// resources/read, prompts/get, koql/query, koql/execute, aikoql/stream and koql/subscribe.
    #[test]
    fn every_tenant_refusal_is_audited_exactly_once() {
        let (addr, db) = spawn_server_at(&["userA:tenantA:editor"], 1000);
        let mut c = TcpClient::connect(addr);
        c.init("userA");
        let b = "tenantB";
        let attempts: Vec<(&str, J)> = vec![
            (
                "tools/call",
                json!({"name": "get", "arguments": {"koid": "01a2", "tenant": b}}),
            ),
            (
                "tools/call",
                json!({"name": "txn_stage", "arguments": {"txn_id": "t",
                "op": {"action": "create", "type_name": "n", "tenant": b}}}),
            ),
            (
                "tools/call",
                json!({"name": "batch", "arguments": {"operations": [
                {"op": "remember", "type_name": "n", "tenant": b}]}}),
            ),
            (
                "resources/read",
                json!({"uri": "aikoql://ko/01a2", "tenant": b}),
            ),
            ("prompts/get", json!({"name": "x", "tenant": b})),
            (
                "koql/query",
                json!({"query": "MATCH n RETURN *", "tenant": b}),
            ),
            (
                "koql/execute",
                json!({"query": "MATCH n RETURN *", "tenant": b}),
            ),
            (
                "aikoql/stream",
                json!({"query": "MATCH n RETURN *", "tenant": b}),
            ),
            (
                "koql/subscribe",
                json!({"query": "MATCH n RETURN *", "tenant": b}),
            ),
        ];
        let count = || {
            std::fs::read_to_string(crate::audit::audit_log_path(&db))
                .unwrap_or_default()
                .lines()
                .filter(|l| l.contains("\"denied:tenant\""))
                .count()
        };
        for (method, params) in attempts {
            let before = count();
            let r = c.req(method, params.clone());
            assert_eq!(
                r["error"]["data"]["code"], "ACCESS_DENIED",
                "{method} {params}: {r}"
            );
            assert_eq!(
                count() - before,
                1,
                "{method} {params}: audited {} times",
                count() - before
            );
        }
    }

    /// The tenant member's value over TCP: null or the token's own goes through; "", a number, an
    /// object or another tenant is refused; a token with no tenant naming any tenant is refused.
    #[test]
    fn tenant_values_and_a_tenantless_token() {
        let (addr, _db) = spawn_server_at(&["userA:tenantA:editor", "ops::editor"], 1000);
        let mut c = TcpClient::connect(addr);
        c.init("userA");
        for (tenant, refused) in [
            (J::Null, false),
            (json!("tenantA"), false),
            (json!(""), true),
            (json!(5), true),
            (json!({"t": "tenantA"}), true),
            (json!("tenanta"), true),
        ] {
            let r = c.call("health", json!({"tenant": tenant}));
            let denied = r["error"]["data"]["code"] == "ACCESS_DENIED";
            assert_eq!(denied, refused, "tenant {tenant}: {r}");
        }
        let mut ops = TcpClient::connect(addr);
        ops.init("ops");
        for tenant in [json!("tenantA"), json!(""), json!("x")] {
            let r = ops.call("health", json!({"tenant": tenant}));
            assert_eq!(
                r["error"]["data"]["code"], "ACCESS_DENIED",
                "tenant-less token, {tenant}: {r}"
            );
        }
        assert!(ops
            .call("health", json!({"tenant": null}))
            .get("result")
            .is_some());
    }

    /// A batch with one foreign-tenant operation writes nothing (refused before any runs); a batch
    /// operation in the key shape ({"remember": {...}}) cannot carry another tenant into the store.
    #[test]
    fn a_batch_naming_a_foreign_tenant_writes_nothing() {
        let (addr, _db) = spawn_server_at(&["userA:tenantA:editor", "userB:tenantB:editor"], 1000);
        let mut a = TcpClient::connect(addr);
        a.init("userA");
        let r = a.call("batch", json!({"operations": [
            {"op": "remember", "type_name": "BatchProbe", "properties": {"body": "first"}},
            {"op": "remember", "type_name": "BatchProbe", "properties": {"body": "second"}, "tenant": "tenantB"},
        ]}));
        assert_eq!(r["error"]["data"]["code"], "ACCESS_DENIED", "{r}");
        let r = a.call(
            "batch",
            json!({"operations": [
                {"remember": {"type_name": "KeyProbe", "properties": {}, "tenant": "tenantB"},
                 "type_name": "KeyProbe", "properties": {"body": "key"}},
            ]}),
        );
        let text = r["result"]["content"][0]["text"].as_str().unwrap_or("");
        let koid = serde_json::from_str::<J>(text).unwrap_or(J::Null)["results"][0]["result"]
            ["koid"]
            .as_str()
            .unwrap_or_else(|| panic!("the key-shape op wrote nothing: {r}"))
            .to_string();
        // control: the probe query shows a property written in this tenant
        a.call(
            "remember",
            json!({"type_name": "BatchProbe", "properties": {"body": "control"}}),
        );
        let seen = a.req("koql/query", json!({"query": "MATCH BatchProbe RETURN *"}));
        assert!(
            seen.to_string().contains("control"),
            "the probe query cannot see properties: {seen}"
        );
        let mut b = TcpClient::connect(addr);
        b.init("userB");
        for (who, cl) in [("A", &mut a), ("B", &mut b)] {
            let q = cl.req("koql/query", json!({"query": "MATCH BatchProbe RETURN *"}));
            assert!(
                q.get("result").is_some()
                    || q["error"]["data"]["code"] == "UNKNOWN_ONTOLOGY_CONCEPT",
                "{who}: the probe query must run: {q}"
            );
            assert!(
                !q.to_string().contains("first"),
                "{who}: a refused batch ran its first op: {q}"
            );
        }
        let mine = a.call("get", json!({"koid": koid}));
        assert!(
            mine.to_string().contains("\\\"key\\\""),
            "the key-shape op lands in the token's tenant: {mine}"
        );
        let theirs = b.call("get", json!({"koid": koid}));
        assert!(
            !theirs.to_string().contains("\\\"key\\\""),
            "the key-shape op is readable from tenantB: {theirs}"
        );
    }

    fn audit_lines(db: &str, outcome: &str) -> Vec<String> {
        std::fs::read_to_string(crate::audit::audit_log_path(db))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains(&format!("\"outcome\":\"{outcome}\"")))
            .map(String::from)
            .collect()
    }

    /// A TCP session/init naming a tenant, roles or an agent, or an empty run_id, is refused
    /// INVALID_ARGUMENT and audited exactly once: denied:tenant, denied:identity, denied:run_id.
    #[test]
    fn session_init_refusals_are_audited_exactly_once() {
        let (addr, db) = spawn_server_at(&["userA:tenantA:editor"], 1000);
        let mut c = TcpClient::connect(addr);
        c.init("userA");
        for (params, outcome) in [
            (json!({"tenant": "tenantB"}), "denied:tenant"),
            (json!({"tenant": "tenantA", "run_id": "r"}), "denied:tenant"),
            (json!({"roles": ["admin"]}), "denied:identity"),
            (json!({"agent_id": "root"}), "denied:identity"),
            (json!({"run_id": ""}), "denied:run_id"),
        ] {
            let before = audit_lines(&db, outcome).len();
            let r = c.req("session/init", params.clone());
            assert_eq!(
                r["error"]["data"]["code"], "INVALID_ARGUMENT",
                "{params}: {r}"
            );
            assert_eq!(
                audit_lines(&db, outcome).len() - before,
                1,
                "{params}: {outcome}"
            );
        }
        let ok = c.req("session/init", json!({"run_id": "r1"}));
        assert_eq!(ok["result"]["session"]["run_id"], "r1", "{ok}");
    }

    /// The subscription methods take their scope from the session; one that names another tenant
    /// is refused ACCESS_DENIED and audited once, as koql/subscribe is.
    #[test]
    fn subscription_methods_refuse_a_foreign_tenant_audited_once() {
        let (addr, db) = spawn_server_at(&["userA:tenantA:editor"], 1000);
        let mut c = TcpClient::connect(addr);
        c.init("userA");
        for method in [
            "resources/subscribe",
            "resources/unsubscribe",
            "notifications/subscribe",
            "notifications/unsubscribe",
            "notifications/ack",
            "koql/unsubscribe",
        ] {
            let before = audit_lines(&db, "denied:tenant").len();
            let r = c.req(
                method,
                json!({"uri": "aikoql://ko/01a2", "subscription_id": "s", "tenant": "tenantB"}),
            );
            assert_eq!(r["error"]["data"]["code"], "ACCESS_DENIED", "{method}: {r}");
            assert_eq!(
                audit_lines(&db, "denied:tenant").len() - before,
                1,
                "{method}"
            );
        }
    }

    /// An unknown method is refused -32601 with a reply that repeats nothing the caller sent, and
    /// audited exactly once (denied:unknown-method) under the method as a label: a plain one as
    /// sent, a 200 000-char one as <invalid>. A known method's label keeps its slash
    /// (session/init, koql/subscribe): a method name is plain text.
    #[test]
    fn an_unknown_method_is_refused_without_echo_and_audited_once() {
        let (addr, db) = spawn_server_at(&["userA:tenantA:editor"], 1000);
        let mut c = TcpClient::connect(addr);
        c.init("userA");
        let huge = "m".repeat(200_000);
        for (i, method) in ["koql/no_such_method", huge.as_str()].iter().enumerate() {
            let r = c.req(method, json!({}));
            assert_eq!(
                r["error"]["code"],
                -32601,
                "{}",
                &r.to_string()[..200.min(r.to_string().len())]
            );
            let text = r.to_string();
            assert!(
                !text.contains("no_such_method") && !text.contains("mmmmmmmm") && text.len() < 512,
                "the reply echoed the method: {}",
                &text[..200.min(text.len())]
            );
            let lines = audit_lines(&db, "denied:unknown-method");
            assert_eq!(lines.len(), i + 1, "audited once each");
            assert!(lines.iter().all(|l| l.len() < 1024));
        }
        let lines = audit_lines(&db, "denied:unknown-method");
        assert!(
            lines[0].contains("\"tool\":\"koql/no_such_method\""),
            "{}",
            lines[0]
        );
        assert!(
            lines[1].contains("\"tool\":\"<invalid>\""),
            "{}",
            &lines[1][..200.min(lines[1].len())]
        );
        // a known method's audit label keeps its slash
        let r = c.req("koql/subscribe", json!({"tenant": "tenantB"}));
        assert_eq!(r["error"]["data"]["code"], "ACCESS_DENIED", "{r}");
        let lines = audit_lines(&db, "denied:tenant");
        assert!(
            lines
                .last()
                .is_some_and(|l| l.contains("\"tool\":\"koql/subscribe\"")),
            "{lines:?}"
        );
    }

    /// A request (it has an id) to a `notifications/` method the server does not handle is an
    /// unknown method: refused -32601 without echo and audited once, never left unanswered. A
    /// notification (no id) still gets no reply and no audit line.
    #[test]
    fn an_unknown_notifications_request_is_answered_and_audited_once() {
        let (addr, db) = spawn_server_at(&["userA:tenantA:editor"], 1000);
        let mut c = TcpClient::connect(addr);
        c.init("userA");
        for method in ["notifications/initialized", "notifications/no_such_thing"] {
            let line = json!({"jsonrpc":"2.0","method":method,"params":{}}).to_string() + "\n";
            c.stream.write_all(line.as_bytes()).unwrap();
        }
        // the first frame read answers the first request sent after the notifications
        let r = c.req("notifications/no_such_thing", json!({}));
        assert_eq!(r["error"]["code"], -32601, "{r}");
        assert!(!r.to_string().contains("no_such_thing"), "{r}");
        let r = c.req("ping", json!({}));
        assert!(r.get("error").is_none(), "the session goes on: {r}");
        let lines = audit_lines(&db, "denied:unknown-method");
        assert_eq!(
            lines.len(),
            1,
            "the request audited once, the notifications not: {lines:?}"
        );
        assert!(
            lines[0].contains("\"tool\":\"notifications/no_such_thing\""),
            "{}",
            lines[0]
        );
    }

    /// An audit line never carries the caller's raw text unbounded: a tool name that is not plain
    /// or longer than 64 chars is <invalid>, a tenant that is not plain or longer than 64 chars is
    /// <not plain> in the audit; a plain one is recorded there. The refusal itself is a generic
    /// ACCESS_DENIED that repeats no tenant at all.
    #[test]
    fn audit_lines_and_refusals_never_echo_unbounded_caller_text() {
        let (addr, db) = spawn_server_at(&["userA:tenantA:editor"], 1000);
        let mut c = TcpClient::connect(addr);
        c.init("userA");
        let huge = "x".repeat(200_000);
        let r = c.call(&huge, json!({"tenant": "tenantB"}));
        assert_eq!(
            r["error"]["data"]["code"], "ACCESS_DENIED",
            "huge tool name"
        );
        let r = c.call("health", json!({"tenant": "evil\ntenant\u{202e}"}));
        let msg = r["error"]["message"].as_str().unwrap_or("").to_string();
        assert!(
            !msg.contains("evil") && !msg.contains("<not plain>"),
            "{msg}"
        );
        let long = "t".repeat(65);
        let r = c.call("health", json!({"tenant": long}));
        assert!(
            !r.to_string().contains(&long),
            "a 65-char tenant was echoed: {r}"
        );
        let r = c.call("health", json!({"tenant": "tenantB"}));
        assert_eq!(r["error"]["data"]["code"], "ACCESS_DENIED", "{r}");
        assert!(
            !r.to_string().contains("tenantB"),
            "the refusal echoed the tenant: {r}"
        );
        let lines = audit_lines(&db, "denied:tenant");
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert!(
            lines.iter().all(|l| l.len() < 1024),
            "an audit line grew with caller text"
        );
        assert!(
            lines[0].contains("\"tool\":\"<invalid>\""),
            "{}",
            &lines[0][..200.min(lines[0].len())]
        );
        assert!(
            lines[1].contains("<not plain>") && !lines[1].contains("evil"),
            "{}",
            lines[1]
        );
        assert!(
            lines[2].contains("<not plain>") && !lines[2].contains(&long),
            "{}",
            lines[2]
        );
        assert!(lines[3].contains("tenantB"), "{}", lines[3]);
    }

    #[test]
    fn tcp_admin_token_allows_privileged_tools() {
        let addr = spawn_server(&["boss::admin", "user1:acme:viewer"]);
        let mut c = TcpClient::connect(addr);
        let resp = c.init("boss");
        assert!(resp.get("result").is_some(), "expected success, got {resp}");
        // Admin (tenant-less token) may deploy programs.
        let r = c.call("deploy_program", json!({"name": "p", "body": "RETURN 1"}));
        assert!(
            r.get("result").is_some(),
            "admin deploy should succeed: {r}"
        );
        // session/init with only run_id is allowed in TCP mode.
        let r = c.req("session/init", json!({"run_id": "r42"}));
        assert!(
            r.get("result").is_some(),
            "run_id-only session/init should succeed: {r}"
        );
        assert_eq!(r["result"]["session"]["agent_id"], "tcp-agent");
        assert_eq!(r["result"]["session"]["roles"], json!(["admin"]));
    }

    #[test]
    fn tcp_tenant_isolation_across_tokens() {
        // writer tokens: the isolation is by tenant, and a viewer is read-only (MEM-VIEWER)
        let addr = spawn_server(&["userA:tenantA:editor", "userB:tenantB:editor"]);
        // Tenant A creates a KO.
        let mut a = TcpClient::connect(addr);
        let resp = a.init("userA");
        assert!(resp.get("result").is_some());
        let r = a.call(
            "remember",
            json!({"type_name": "Note", "properties": {"body": "secret-a"}}),
        );
        assert!(r.get("result").is_some(), "remember should succeed: {r}");
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        let koid: J = serde_json::from_str(text).unwrap();
        let koid = koid["koid"]
            .as_str()
            .unwrap_or_else(|| panic!("remember payload has no koid — call failed: {koid}"))
            .to_string();
        // Tenant A can read it back.
        let r = a.call("get", json!({"koid": koid}));
        assert!(
            r.get("result").is_some(),
            "tenant A must read its own KO: {r}"
        );
        drop(a);
        // Tenant B cannot read it.
        let mut b = TcpClient::connect(addr);
        let resp = b.init("userB");
        assert!(resp.get("result").is_some());
        let r = b.call("get", json!({"koid": koid}));
        assert!(
            r.get("error").is_some() || r["result"]["isError"] == true,
            "tenant B must not read tenant A's KO: {r}"
        );
    }

    // ---- AIKOQL-011: an unknown tool is the caller's error, with a stable code ------------------

    #[test]
    fn an_unknown_tool_is_invalid_params_with_a_stable_code_never_internal() {
        let addr = spawn_server(&["adm:acme:admin", "view:acme:viewer"]);
        for token in ["adm", "view"] {
            let mut c = TcpClient::connect(addr);
            assert!(c.init(token).get("error").is_none());
            let r = c.call("this_tool_does_not_exist", json!({}));
            assert_eq!(r["error"]["code"], -32602, "{token}: {r}");
            assert_eq!(r["error"]["data"]["code"], "UNKNOWN_TOOL", "{token}: {r}");
            assert!(
                r.get("result").is_none(),
                "no tool envelope for an unknown name: {r}"
            );
            assert!(!r.to_string().contains("INTERNAL"), "{r}");
            // the name is the caller's text: the reply never repeats it
            assert!(!r.to_string().contains("this_tool_does_not_exist"), "{r}");
            assert!(
                r["error"]["message"]
                    .as_str()
                    .unwrap_or("")
                    .contains("tools/list"),
                "the reply points at tools/list: {r}"
            );
            // a real tool still runs
            let h = c.call("health", json!({}));
            assert_eq!(h["result"]["isError"], false, "{token}: {h}");
        }
    }

    #[test]
    fn a_denied_tool_keeps_its_denial_and_a_protocol_error_names_its_code() {
        let addr = spawn_server(&["view:acme:viewer"]);
        let mut c = TcpClient::connect(addr);
        assert!(c.init("view").get("error").is_none());
        // a viewer may not write: the refusal is a denial, not an unknown tool
        let r = c.call(
            "remember",
            json!({"type_name": "Note", "properties": {"t": "x"}}),
        );
        let code = r["error"]["data"]["code"].as_str().unwrap_or("");
        assert_eq!(code, "ACCESS_DENIED", "{r}");
        assert_eq!(r["error"]["code"], -32001, "{r}");
    }

    #[test]
    fn every_listed_tool_and_tools_more_is_known() {
        let listed = crate::tool_registry::tools_list();
        for t in listed["tools"].as_array().unwrap() {
            let name = t["name"].as_str().unwrap();
            assert!(crate::tool_registry::is_known_tool(name), "{name}");
        }
        assert!(crate::tool_registry::is_known_tool("tools_more"));
        for bad in ["", "tools/list", "Health", "health ", "no_such_tool"] {
            assert!(!crate::tool_registry::is_known_tool(bad), "{bad:?}");
        }
    }

    // ---- AIKOQL-003: an argument a tool does not declare is refused, never ignored ----------

    #[test]
    fn every_tool_refuses_an_argument_it_does_not_declare() {
        let addr = spawn_server(&["adm:acme:admin"]);
        let mut c = TcpClient::connect(addr);
        assert!(c.init("adm").get("error").is_none());
        let listed = crate::tool_registry::tools_list();
        let mut names: Vec<String> = listed["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        names.push("tools_more".into());
        for name in &names {
            let r = c.call(name, json!({"aikoql_no_such_argument": 1}));
            assert_eq!(r["error"]["code"], -32602, "{name}: {r}");
            assert_eq!(
                r["error"]["data"]["code"], "INVALID_ARGUMENT",
                "{name}: {r}"
            );
            let m = r["error"]["message"].as_str().unwrap_or("");
            // the tool is named; the undeclared argument (the caller's text) is not
            assert!(
                m.contains(name)
                    && m.contains("does not declare")
                    && !m.contains("aikoql_no_such_argument"),
                "{name}: {m}"
            );
        }
        // an unknown tool stays UNKNOWN_TOOL whatever its arguments
        let r = c.call("no_such_tool", json!({"aikoql_no_such_argument": 1}));
        assert_eq!(r["error"]["data"]["code"], "UNKNOWN_TOOL", "{r}");
    }

    #[test]
    fn a_wrong_type_or_value_is_refused_and_declared_arguments_run() {
        let addr = spawn_server(&["adm:acme:admin"]);
        let mut c = TcpClient::connect(addr);
        assert!(c.init("adm").get("error").is_none());
        for (args, key) in [
            (
                json!({"query": "MATCH X RETURN *", "mode": "semantik"}),
                "mode",
            ),
            (
                json!({"query": "MATCH X RETURN *", "explain": "yes"}),
                "explain",
            ),
            (json!({"query": 7}), "query"),
        ] {
            let r = c.call("aikoql", args.clone());
            assert_eq!(
                r["error"]["data"]["code"], "INVALID_ARGUMENT",
                "{args}: {r}"
            );
            let m = r["error"]["message"].as_str().unwrap_or("");
            assert!(m.contains(key), "{args}: {m}");
            // the refusal names the argument, never the value it was sent
            assert!(!m.contains("semantik") && !m.contains("yes"), "{m}");
        }
        // the identity a client may send, and every declared argument, still run
        let r = c.call(
            "aikoql",
            json!({"query": "MATCH X RETURN *", "explain": true, "mode": "raw",
                   "subject": "adm", "roles": ["admin"], "tenant": "acme"}),
        );
        assert!(r["result"]["isError"] == false, "{r}");
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        let body: J = serde_json::from_str(text).unwrap();
        assert!(
            body.get("semantic").is_some(),
            "explain gives the plan: {body}"
        );
        assert!(body.get("results").is_none(), "and no rows: {body}");
        let r = c.call("tools_more", json!({"group": "nope"}));
        assert_eq!(r["error"]["data"]["code"], "INVALID_ARGUMENT", "{r}");
    }
}
