//! The remote client: MCP JSON-RPC over TCP — or the D-15 native framed
//! protocol (connect_native). Mirrors the Go SDK's wire layer
//! (crates/sdk/go/aikoql.go) — newline frames, id correlation, the
//! tools/call envelope — and the frozen §3.3 semantics: a response with a
//! smaller id is skipped, a larger id is PROTOCOL_ERROR, deadline reads
//! map to the retryable TIMEOUT, and a call on a closed client is
//! UNAVAILABLE before the transport is touched. The transport is private
//! to the Client: the D-15 native protocol replacement touches only this
//! file (the canonical API does not change when the transport changes).

use crate::error::{codes, Error, McpError};
use crate::fuzz::{
    decode_response, decode_tool_envelope, map_native_error, parse_response, parse_version,
    version_less,
};
use aikoql_native as nat;
use rustls::pki_types::{pem::PemObject, CertificateDer, ServerName};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Mutex};
use tokio_stream::wrappers::ReceiverStream;

/// The oldest aikoql server this SDK will talk to (the ND-12 version
/// contract, mirrored from the Go and Python SDKs).
pub const MIN_SERVER_VERSION: &str = "0.5.2";

const DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// A connection's byte stream: plain TCP, or TLS over it.
trait Conn: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Conn for T {}
type Io = BufReader<Box<dyn Conn>>;

/// The trust anchors for a server started with `--tls-cert/--tls-key`.
#[derive(Clone)]
pub struct Tls(Arc<rustls::ClientConfig>);

impl std::fmt::Debug for Tls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tls").finish_non_exhaustive()
    }
}

impl Tls {
    /// Trusts exactly the CA certificates in `ca_pem` — a private CA, or a
    /// self-signed server certificate.
    pub fn with_ca(ca_pem: &[u8]) -> Result<Tls, Error> {
        let mut roots = rustls::RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(ca_pem) {
            roots.add(cert.map_err(tls_err)?).map_err(tls_err)?;
        }
        if roots.is_empty() {
            return Err(tls_err("no CA certificate in the PEM"));
        }
        Ok(Self::with_roots(roots))
    }

    /// Trusts the public web PKI (Mozilla's roots) — a server with a
    /// publicly issued certificate.
    pub fn public() -> Tls {
        Self::with_roots(rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        })
    }

    fn with_roots(roots: rustls::RootCertStore) -> Tls {
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("ring supports the default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
        Tls(Arc::new(cfg))
    }
}

fn tls_err(e: impl std::fmt::Display) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!("tls: {e}"),
    ))
}

/// Dials `addr` ("host:port"); with `tls`, the handshake verifies the
/// server's certificate for that host (an IP or a DNS name).
async fn open(addr: &str, tls: Option<&Tls>) -> Result<Io, Error> {
    let stream = tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| McpError::deadline())?
        .map_err(Error::Io)?;
    let conn: Box<dyn Conn> = match tls {
        None => Box::new(stream),
        Some(t) => {
            let host = addr.rsplit_once(':').map_or(addr, |(h, _)| h);
            let host = host.trim_start_matches('[').trim_end_matches(']');
            let name = ServerName::try_from(host.to_string()).map_err(tls_err)?;
            let connector = tokio_rustls::TlsConnector::from(t.0.clone());
            let s = tokio::time::timeout(DIAL_TIMEOUT, connector.connect(name, stream))
                .await
                .map_err(|_| McpError::deadline())?
                .map_err(Error::Io)?;
            Box::new(s)
        }
    };
    Ok(BufReader::new(conn))
}

#[derive(Serialize)]
struct RpcRequest {
    jsonrpc: &'static str,
    id: u64,
    method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
}

#[derive(Debug, Clone, Default)]
struct ClientConfig {
    token: Option<String>,
    name: String,
    version: String,
}

struct Inner {
    io: Mutex<Option<Io>>,
    next_id: AtomicU64,
    closed: AtomicBool,
    /// Set once by connect_native — every call after that speaks §6 frames.
    native: AtomicBool,
    cfg: std::sync::Mutex<ClientConfig>,
    /// The TCP address dialed — moved by a NOT_LEADER leader hint.
    addr: std::sync::Mutex<String>,
    /// The trust a leader hint is dialed with too (None: plaintext).
    tls: Option<Tls>,
    /// SDK-07: the session identity the server last reported (initialize, session_init).
    /// With it, the request id it came from: an initialize sent sets that id (and clears the
    /// identity), and a reply to an earlier request is late and never replaces it.
    identity: std::sync::Mutex<(Option<crate::fuzz::SessionIdentity>, u64)>,
    /// SDK-06: the cached tools/list probe (query.rs).
    query_features: std::sync::Mutex<QueryFeatures>,
}

pub(crate) struct QueryFeatures {
    pub(crate) checked: bool,
    pub(crate) schema: Option<serde_json::Value>,
}

/// One MCP JSON-RPC connection to an aikoql server. Clone shares the
/// connection; calls serialize over one mutex (one in-flight call per
/// connection — a stream holds it for its whole life).
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

impl Client {
    pub(crate) fn is_native(&self) -> bool {
        self.inner.native.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn query_features(&self) -> &std::sync::Mutex<QueryFeatures> {
        &self.inner.query_features
    }
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client").finish_non_exhaustive()
    }
}

impl Client {
    /// Opens a TCP connection ("host:port"). The handshake is separate
    /// (initialize) so a pooled client can dial first and authenticate
    /// later; every aikoql TCP server requires the token.
    pub async fn dial(addr: &str) -> Result<Client, Error> {
        Self::dial_with(addr, None).await
    }

    /// `dial` over TLS, for a server started with `--tls-cert/--tls-key`:
    /// the certificate is verified against `tls` for the host in `addr`
    /// before the token is ever sent.
    pub async fn dial_tls(addr: &str, tls: &Tls) -> Result<Client, Error> {
        Self::dial_with(addr, Some(tls.clone())).await
    }

    async fn dial_with(addr: &str, tls: Option<Tls>) -> Result<Client, Error> {
        let io = open(addr, tls.as_ref()).await?;
        Ok(Client {
            inner: Arc::new(Inner {
                io: Mutex::new(Some(io)),
                next_id: AtomicU64::new(0),
                closed: AtomicBool::new(false),
                native: AtomicBool::new(false),
                cfg: std::sync::Mutex::new(ClientConfig {
                    token: None,
                    name: "aikoql-rust-sdk".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                }),
                addr: std::sync::Mutex::new(addr.to_string()),
                tls,
                identity: std::sync::Mutex::new((None, 0)),
                query_features: std::sync::Mutex::new(QueryFeatures {
                    checked: false,
                    schema: None,
                }),
            }),
        })
    }

    /// Opens a connection on the D-15 native framed protocol ("host:port")
    /// and performs the HELLO handshake: the protocol version and the
    /// ND-12 server version are both enforced here, before any call. The
    /// token still arrives at initialize (the AUTH frame) — the API surface
    /// is exactly dial + initialize, only the transport differs.
    pub async fn connect_native(addr: &str) -> Result<Client, Error> {
        Self::connect_native_with(addr, None).await
    }

    /// `connect_native` over TLS (see `dial_tls`).
    pub async fn connect_native_tls(addr: &str, tls: &Tls) -> Result<Client, Error> {
        Self::connect_native_with(addr, Some(tls.clone())).await
    }

    async fn connect_native_with(addr: &str, tls: Option<Tls>) -> Result<Client, Error> {
        let client = Self::dial_with(addr, tls).await?;
        let (name, version) = {
            let cfg = client.inner.cfg.lock().unwrap();
            (cfg.name.clone(), cfg.version.clone())
        };
        let mut guard = client.inner.io.lock().await;
        let io = guard
            .as_mut()
            .ok_or_else(|| Error::Mcp(McpError::unavailable()))?;
        let id = client.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let hello = serde_json::to_vec(&serde_json::json!({
            "protocol_version": nat::PROTOCOL_VERSION,
            "capabilities": [],
            "client": {"name": name, "version": version},
        }))
        .map_err(Error::Json)?;
        native_send(io, id, nat::HELLO, &hello).await?;
        let (mt, rid, payload) = native_recv(io).await?;
        if rid != id {
            return Err(Error::Mcp(McpError::protocol_error(id, rid)));
        }
        if mt == nat::ERROR {
            return Err(Error::Mcp(map_native_error(&payload)));
        }
        if mt != nat::HELLO {
            return Err(Error::Mcp(McpError::protocol_error(id, mt as u64)));
        }
        let hello: Value = serde_json::from_slice(&payload).map_err(Error::Json)?;
        if hello.get("protocol_version").and_then(|v| v.as_u64())
            != Some(nat::PROTOCOL_VERSION as u64)
        {
            return Err(Error::Mcp(McpError::version_mismatch(
                &hello
                    .get("protocol_version")
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
            )));
        }
        let server = hello
            .get("server_version")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if version_less(&parse_version(server), &parse_version(MIN_SERVER_VERSION)) {
            return Err(Error::Mcp(McpError::version_mismatch(server)));
        }
        drop(guard);
        client.inner.native.store(true, Ordering::Relaxed);
        Ok(client)
    }

    /// Sends the --tcp-token credential in the initialize handshake
    /// (required by every TCP server since P3-M1).
    pub fn with_token(self, token: impl Into<String>) -> Self {
        self.inner.cfg.lock().unwrap().token = Some(token.into());
        self
    }

    /// Sets the MCP client identity advertised at initialize.
    pub fn with_client_info(self, name: impl Into<String>, version: impl Into<String>) -> Self {
        let mut cfg = self.inner.cfg.lock().unwrap();
        cfg.name = name.into();
        cfg.version = version.into();
        drop(cfg);
        self
    }

    /// Closes the connection. Safe to call more than once.
    pub async fn close(&self) -> Result<(), Error> {
        if self.inner.native.load(Ordering::Relaxed) {
            // A best-effort CLOSE frame before dropping the socket — the
            // server acks it and closes; a dead peer must not fail the
            // close itself.
            let mut guard = self.inner.io.lock().await;
            if !self.inner.closed.swap(true, Ordering::Relaxed) {
                if let Some(io) = guard.as_mut() {
                    let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
                    let _ = native_send(io, id, nat::CLOSE, b"{}").await;
                }
            }
            // Taking the reader drops the TcpStream, closing the socket.
            *guard = None;
            return Ok(());
        }
        self.inner.closed.store(true, Ordering::Relaxed);
        // Taking the reader drops the TcpStream, closing the socket.
        let mut guard = self.inner.io.lock().await;
        *guard = None;
        Ok(())
    }

    /// Sends one JSON-RPC request and returns its result frame, skipping
    /// pushed notifications by id correlation (§3.3).
    pub async fn request(&self, method: &str, params: Option<Value>) -> Result<Value, Error> {
        Ok(self.request_id(method, params).await?.0)
    }

    /// `request`, also returning the request's id (ids are assigned under the io lock in send
    /// order; 0 over the native protocol, which reports no identity).
    async fn request_id(&self, method: &str, params: Option<Value>) -> Result<(Value, u64), Error> {
        if self.inner.native.load(Ordering::Relaxed) {
            return Ok((self.native_request(method, params).await?, 0));
        }
        let mut guard = self.inner.io.lock().await;
        if self.inner.closed.load(Ordering::Relaxed) {
            return Err(Error::Mcp(McpError::unavailable()));
        }
        let io = guard
            .as_mut()
            .ok_or_else(|| Error::Mcp(McpError::unavailable()))?;
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        if method == "initialize" {
            // a handshake sent replaces the identity: until its reply there is none, and a reply
            // to any earlier request is late
            *self.inner.identity.lock().unwrap() = (None, id);
        }
        let frame = serde_json::to_string(&RpcRequest {
            jsonrpc: "2.0",
            id,
            method: method.to_string(),
            params,
        })
        .map_err(Error::Json)?;
        io.write_all(frame.as_bytes()).await.map_err(Error::Io)?;
        io.write_all(b"\n").await.map_err(Error::Io)?;
        io.flush().await.map_err(Error::Io)?;
        let mut line = String::new();
        loop {
            line.clear();
            let n = io.read_line(&mut line).await.map_err(Error::Io)?;
            if n == 0 {
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "connection closed by the server",
                )));
            }
            // Tolerate non-JSON noise frames and non-numeric ids (the
            // frozen §3.3 skip) — decode_response is the shared pure parse.
            let Some((rid, err, result)) = decode_response(line.trim()) else {
                continue;
            };
            if rid < id {
                continue; // id-less, notification, duplicate, or late — never an error
            }
            if rid > id {
                return Err(Error::Mcp(McpError::protocol_error(id, rid)));
            }
            if let Some(e) = err {
                return Err(Error::Mcp(e));
            }
            return Ok((result.unwrap_or(Value::Null), id));
        }
    }

    /// The native transport for one call: initialize maps to the AUTH
    /// frame, tools/call unwraps {name, arguments}, anything else is an
    /// EXECUTE with the method as the tool. The response is the {ok, data,
    /// error} envelope — an ERROR frame or ok:false is an McpError, and
    /// everything else returns data (the whole payload when there is no
    /// data field).
    async fn native_request(&self, method: &str, params: Option<Value>) -> Result<Value, Error> {
        let (msg_type, payload) = if method == "initialize" {
            let token = self
                .inner
                .cfg
                .lock()
                .unwrap()
                .token
                .clone()
                .unwrap_or_default();
            (
                nat::AUTH,
                serde_json::to_vec(&serde_json::json!({"token": token})).map_err(Error::Json)?,
            )
        } else if method == "tools/call" {
            let p = params.unwrap_or(Value::Null);
            (
                nat::EXECUTE,
                serde_json::to_vec(&serde_json::json!({
                    "tool": p.get("name").cloned().unwrap_or(Value::Null),
                    "args": p.get("arguments").cloned().unwrap_or(Value::Null),
                }))
                .map_err(Error::Json)?,
            )
        } else {
            (
                nat::EXECUTE,
                serde_json::to_vec(&serde_json::json!({
                    "tool": method,
                    "args": params.unwrap_or(Value::Null),
                }))
                .map_err(Error::Json)?,
            )
        };
        let mut guard = self.inner.io.lock().await;
        if self.inner.closed.load(Ordering::Relaxed) {
            return Err(Error::Mcp(McpError::unavailable()));
        }
        let io = guard
            .as_mut()
            .ok_or_else(|| Error::Mcp(McpError::unavailable()))?;
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        if let Err(e) = native_send(io, id, msg_type, &payload).await {
            self.inner.closed.store(true, Ordering::Relaxed);
            return Err(e);
        }
        loop {
            let (mt, rid, payload) = match native_recv(io).await {
                Ok(f) => f,
                Err(e) => {
                    // A transport or integrity failure on a live connection
                    // (mid-frame EOF, checksum mismatch, over-cap frame):
                    // the stream cannot be trusted again — latch closed so
                    // subsequent calls fail fast with UNAVAILABLE instead
                    // of touching a poisoned socket (§18 close/truncate/
                    // corrupt/half-close).
                    self.inner.closed.store(true, Ordering::Relaxed);
                    return Err(e);
                }
            };
            if rid < id {
                continue; // a late frame from a dropped stream — never an error
            }
            if rid > id {
                return Err(Error::Mcp(McpError::protocol_error(id, rid)));
            }
            if mt == nat::ERROR {
                return Err(Error::Mcp(map_native_error(&payload)));
            }
            let env: Value = serde_json::from_slice(&payload).map_err(Error::Json)?;
            if env.get("ok") == Some(&serde_json::json!(false)) {
                if let Some(e) = env.get("error") {
                    let m: McpError = serde_json::from_value(e.clone()).map_err(Error::Json)?;
                    return Err(Error::Mcp(m));
                }
                return Err(Error::Mcp(McpError {
                    code: codes::INTERNAL.into(),
                    message: format!("tool {method} failed without an error envelope"),
                    retryable: false,
                    suggestion: String::new(),
                    leader: None,
                    raw: None,
                    rpc_code: 0,
                }));
            }
            return Ok(env.get("data").cloned().unwrap_or(env));
        }
    }

    /// Performs the MCP handshake (protocol version, client info, token)
    /// and enforces the ND-12 version contract: a server older than
    /// MIN_SERVER_VERSION fails fast with VERSION_MISMATCH.
    pub async fn initialize(&self) -> Result<(), Error> {
        if self.inner.native.load(Ordering::Relaxed) {
            // The version contract was already enforced at connect_native
            // (the HELLO response); initialize is the AUTH frame carrying
            // the token.
            self.request("initialize", None).await?;
            return Ok(());
        }
        let (name, version, token) = {
            let cfg = self.inner.cfg.lock().unwrap();
            (cfg.name.clone(), cfg.version.clone(), cfg.token.clone())
        };
        let mut params = Map::new();
        params.insert("protocolVersion".into(), Value::String("2024-11-05".into()));
        params.insert("capabilities".into(), Value::Object(Map::new()));
        params.insert(
            "clientInfo".into(),
            serde_json::json!({
                "name": name,
                "version": version,
            }),
        );
        if let Some(token) = token {
            params.insert("token".into(), Value::String(token));
        }
        // a handshake replaces the identity: until it succeeds there is none
        self.inner.identity.lock().unwrap().0 = None;
        let (raw, id) = self
            .request_id("initialize", Some(Value::Object(params)))
            .await?;
        let reported = raw.clone();
        let res: InitResponse = serde_json::from_value(raw).map_err(Error::Json)?;
        let server = &res.server_info.version;
        if version_less(&parse_version(server), &parse_version(MIN_SERVER_VERSION)) {
            return Err(Error::Mcp(McpError::version_mismatch(server)));
        }
        self.remember_identity(&reported, id);
        Ok(())
    }

    /// Keeps the identity a successful handshake result reports (none leaves none), unless the
    /// reply is late: its request (id) was sent before the one the current identity came from,
    /// or before the latest initialize.
    fn remember_identity(&self, result: &Value, id: u64) {
        let identity = crate::fuzz::decode_session_identity(result);
        let mut me = self.inner.identity.lock().unwrap();
        if id >= me.1 {
            *me = (identity, id);
        }
    }

    /// The session identity the server last reported (initialize, session_init); None before the
    /// handshake, and over the native protocol, which does not report one. Makes no request
    /// (SDK-07).
    pub fn identity(&self) -> Option<crate::fuzz::SessionIdentity> {
        self.inner.identity.lock().unwrap().0.clone()
    }

    /// Establishes session identity (MRFC-0040); subsequent calls inherit
    /// it. On TCP the identity is server-assigned by --tcp-token, so
    /// agent_id must be omitted there — only run_id is per-session.
    pub async fn session_init(&self, p: SessionParams) -> Result<(), Error> {
        let (raw, id) = self
            .request_id(
                "session/init",
                Some(serde_json::to_value(p).map_err(Error::Json)?),
            )
            .await?;
        if !self.inner.native.load(Ordering::Relaxed) {
            self.remember_identity(&raw, id);
        }
        Ok(())
    }

    /// Every tool the server lists for this session (MCP tools/list), following nextCursor
    /// across pages (SDK-02). A server without tools/list answers an error with rpc_code -32601,
    /// never an empty list. On a server running the core tool profile, a tool outside the listed
    /// groups is not listed (it can still be called). Over the native protocol it refuses the
    /// same way (rpc_code -32601) without sending a request.
    pub async fn list_tools(&self) -> Result<Vec<crate::fuzz::ToolInfo>, Error> {
        if self.inner.native.load(Ordering::Relaxed) {
            // the native protocol has no tools/list: refuse as an old server does, before sending
            let mut e = crate::fuzz::map_rpc_error(
                &Value::from(-32601),
                "tools/list is not available over the native protocol",
            );
            e.rpc_code = -32601;
            return Err(Error::Mcp(e));
        }
        let mut tools = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            pages += 1;
            let params = cursor.take().map(|c| serde_json::json!({ "cursor": c }));
            let (page, next) =
                crate::fuzz::decode_tools_page(&self.request("tools/list", params).await?)?;
            tools.extend(page);
            let Some(next) = next else {
                return Ok(tools);
            };
            if !seen.insert(next.clone()) {
                return Err(Error::Mcp(McpError::internal(format!(
                    "tools/list repeated the cursor {next:?}"
                ))));
            }
            if pages >= crate::fuzz::MAX_TOOL_PAGES {
                return Err(Error::Mcp(McpError::internal(format!(
                    "tools/list sent more than {} pages",
                    crate::fuzz::MAX_TOOL_PAGES
                ))));
            }
            cursor = Some(next);
        }
    }

    /// The names in `required` the server does not list, in the order given, each once; empty
    /// means every tool is there. Calls none of them (SDK-02).
    pub async fn preflight(&self, required: &[&str]) -> Result<Vec<String>, Error> {
        Ok(crate::fuzz::missing_tools(
            &self.list_tools().await?,
            required,
        ))
    }

    /// Calls any registered MCP tool by name and returns its data payload —
    /// the escape hatch for tools without a typed wrapper here.
    ///
    /// MRFC-0080 R5b: refused with NOT_LEADER and a leader hint, a
    /// JSON-RPC client reconnects to that leader, re-runs initialize and
    /// retries the call once; the client then stays on the leader. Session
    /// identity from session_init is not replayed; a native-protocol
    /// client returns the error.
    pub async fn call_tool(&self, name: &str, arguments: Option<Value>) -> Result<Value, Error> {
        match self.call_tool_once(name, arguments.clone()).await {
            Err(Error::Mcp(e))
                if e.code == codes::NOT_LEADER && !self.inner.native.load(Ordering::Relaxed) =>
            {
                let Some(leader) = e.leader.clone() else {
                    return Err(Error::Mcp(e));
                };
                self.follow(&leader).await?;
                self.call_tool_once(name, arguments).await
            }
            other => other,
        }
    }

    /// Replaces the connection with one to the leader at `addr` and
    /// re-runs the handshake.
    async fn follow(&self, addr: &str) -> Result<(), Error> {
        let io = open(addr, self.inner.tls.as_ref()).await?;
        *self.inner.io.lock().await = Some(io);
        *self.inner.addr.lock().unwrap() = addr.to_string();
        self.initialize().await?;
        // the new leader may list a different aikoql schema (SDK-06)
        *self.inner.query_features.lock().unwrap() = QueryFeatures {
            checked: false,
            schema: None,
        };
        Ok(())
    }

    async fn call_tool_once(&self, name: &str, arguments: Option<Value>) -> Result<Value, Error> {
        let mut params = Map::new();
        params.insert("name".into(), Value::String(name.into()));
        if let Some(a) = arguments {
            params.insert("arguments".into(), a);
        }
        let raw = self
            .request("tools/call", Some(Value::Object(params)))
            .await?;
        if self.inner.native.load(Ordering::Relaxed) {
            // request() already unwrapped the {ok:true, data} envelope.
            return Ok(raw);
        }
        decode_tool_envelope(name, raw)
    }

    /// Runs a streaming query. Yields the response frame (the first data
    /// chunk — for total_chunks == 1 there is no notify at all), then each
    /// notify chunk until its done flag. Dropping the stream cancels the
    /// read: the connection is released for the next call. The Client must
    /// not be shared while the stream is open (clones serialize on the
    /// same mutex) — the Go SDK's caveat, inherited.
    pub async fn query_stream(
        &self,
        query: &str,
        subject: &str,
    ) -> Result<ReceiverStream<Result<Value, Error>>, Error> {
        let mut params = Map::new();
        params.insert("query".into(), Value::String(query.into()));
        if !subject.is_empty() {
            params.insert("subject".into(), Value::String(subject.into()));
        }
        self.stream_with_args(Value::Object(params)).await
    }

    /// The stream pump over explicit wire arguments (SDK-10: query_rows
    /// carries params/mode through this).
    pub(crate) async fn stream_with_args(
        &self,
        args: Value,
    ) -> Result<ReceiverStream<Result<Value, Error>>, Error> {
        if self.inner.native.load(Ordering::Relaxed) {
            return self.native_stream_with_args(args).await;
        }
        let (tx, rx) = mpsc::channel(16);
        let inner = self.inner.clone();
        tokio::spawn(async move {
            if let Err(e) = stream_call(inner, args, &tx).await {
                let _ = tx.send(Err(e)).await;
            }
        });
        Ok(ReceiverStream::new(rx))
    }

    /// The native stream pump over explicit wire arguments.
    async fn native_stream_with_args(
        &self,
        args: Value,
    ) -> Result<ReceiverStream<Result<Value, Error>>, Error> {
        let mut params = match args {
            Value::Object(m) => m,
            other => {
                return Err(Error::Mcp(McpError {
                    code: crate::codes::INVALID_ARGUMENT.into(),
                    message: format!("aikoql: stream args are not an object: {other}"),
                    retryable: false,
                    suggestion: String::new(),
                    leader: None,
                    rpc_code: 0,
                    raw: None,
                }))
            }
        };
        params.insert("stream".into(), serde_json::json!(true));
        let payload = serde_json::to_vec(&Value::Object(params)).map_err(Error::Json)?;
        // A 2-slot channel bounds the read-ahead: the pump can buffer at most
        // 2 frames ahead of the consumer, so backpressure stalls it while the
        // server is mid-stream — a disconnect or cancel surfaces within a
        // couple of chunks instead of draining the whole stream first
        // (worst-case buffered memory is 2 × MAX_PAYLOAD).
        let (tx, rx) = mpsc::channel(2);
        let inner = self.inner.clone();
        tokio::spawn(async move {
            if let Err(e) = native_stream_pump(inner, payload, &tx).await {
                let _ = tx.send(Err(e)).await;
            }
        });
        Ok(ReceiverStream::new(rx))
    }
}

/// Writes one native request frame — header, payload, checksum (§6).
async fn native_send(
    io: &mut Io,
    request_id: u64,
    msg_type: u16,
    payload: &[u8],
) -> Result<(), Error> {
    if payload.len() > nat::MAX_PAYLOAD {
        return Err(Error::Mcp(McpError {
            code: codes::FRAME_TOO_LARGE.into(),
            message: format!(
                "payload of {} bytes exceeds the {} byte frame cap — use a stream",
                payload.len(),
                nat::MAX_PAYLOAD
            ),
            retryable: false,
            suggestion: String::new(),
            leader: None,
            raw: None,
            rpc_code: 0,
        }));
    }
    let header = nat::header_bytes(0, request_id, msg_type, payload.len() as u32);
    let mut buf = Vec::with_capacity(nat::HEADER_LEN + payload.len() + 4);
    buf.extend_from_slice(&header);
    buf.extend_from_slice(payload);
    let crc = nat::crc32(&buf);
    buf.extend_from_slice(&crc.to_le_bytes());
    io.write_all(&buf).await.map_err(Error::Io)?;
    io.flush().await.map_err(Error::Io)?;
    Ok(())
}

/// Reads the next native response frame. A mid-frame EOF is
/// UnexpectedEof (the same "connection closed by the server" shape the
/// MCP path reports), a decode failure is InvalidData — §3.3 transport
/// errors. An over-cap frame is rejected from its header, before a byte
/// of payload is read, as the classified FRAME_TOO_LARGE (§19 — a
/// malicious server cannot make the client allocate what it claims).
/// A well-formed frame without the response flag is skipped (the §6 wire
/// has no notification class; MCP parity — CI-16's "call() skips
/// non-response frames").
async fn native_recv(io: &mut Io) -> Result<(u16, u64, Vec<u8>), Error> {
    loop {
        let mut header = [0u8; nat::HEADER_LEN];
        io.read_exact(&mut header).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                Error::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "connection closed by the server",
                ))
            } else {
                Error::Io(e)
            }
        })?;
        let h = nat::parse_header(&header).map_err(|e| match e {
            nat::DecodeError::Oversized { claimed } => Error::Mcp(McpError {
                code: codes::FRAME_TOO_LARGE.into(),
                message: format!(
                    "server claimed a {claimed} byte payload — exceeds the {} byte frame cap",
                    nat::MAX_PAYLOAD
                ),
                retryable: false,
                suggestion: String::new(),
                leader: None,
                raw: None,
                rpc_code: 0,
            }),
            other => Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                other.to_string(),
            )),
        })?;
        if h.flags & nat::FLAG_RESPONSE == 0 {
            // Not a response: read the rest of the frame so the stream
            // stays aligned, then keep looking for the actual response.
            let mut rest = vec![0u8; h.payload_len + 4];
            io.read_exact(&mut rest).await.map_err(Error::Io)?;
            continue;
        }
        let mut payload = vec![0u8; h.payload_len];
        io.read_exact(&mut payload).await.map_err(Error::Io)?;
        let mut crc = [0u8; 4];
        io.read_exact(&mut crc).await.map_err(Error::Io)?;
        if !nat::verify(&header, &payload, u32::from_le_bytes(crc)) {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "native frame checksum mismatch",
            )));
        }
        return Ok((h.msg_type, h.request_id, payload));
    }
}

/// The native stream read loop (the §6 mirror of stream_call): QUERY head →
/// yield, QUERY_CHUNK → yield, QUERY_END → done. Holds the connection
/// mutex for the stream's whole life; dropping the receiver cancels the
/// read and releases the connection.
async fn native_stream_pump(
    inner: Arc<Inner>,
    payload: Vec<u8>,
    tx: &mpsc::Sender<Result<Value, Error>>,
) -> Result<(), Error> {
    let mut guard = inner.io.lock().await;
    if inner.closed.load(Ordering::Relaxed) {
        return Err(Error::Mcp(McpError::unavailable()));
    }
    let io = guard
        .as_mut()
        .ok_or_else(|| Error::Mcp(McpError::unavailable()))?;
    let id = inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
    native_send(io, id, nat::QUERY, &payload).await?;
    loop {
        let (mt, rid, payload) = tokio::select! {
            r = native_recv(io) => r?,
            _ = tx.closed() => return Ok(()),
        };
        if rid < id {
            continue; // a late frame from a dropped stream — never an error
        }
        if rid > id {
            return Err(Error::Mcp(McpError::protocol_error(id, rid)));
        }
        match mt {
            nat::QUERY => {
                let head: Value = serde_json::from_slice(&payload).map_err(Error::Json)?;
                let _ = tx.send(Ok(head)).await;
            }
            nat::QUERY_CHUNK => {
                let chunk: Value = serde_json::from_slice(&payload).map_err(Error::Json)?;
                let _ = tx.send(Ok(chunk)).await;
            }
            nat::QUERY_END => return Ok(()),
            nat::ERROR => return Err(Error::Mcp(map_native_error(&payload))),
            _ => continue, // unrelated frames mid-stream
        }
    }
}

/// The stream read loop, holding the connection mutex for the stream's
/// whole life.
async fn stream_call(
    inner: Arc<Inner>,
    params: Value,
    tx: &mpsc::Sender<Result<Value, Error>>,
) -> Result<(), Error> {
    let mut guard = inner.io.lock().await;
    if inner.closed.load(Ordering::Relaxed) {
        return Err(Error::Mcp(McpError::unavailable()));
    }
    let io = guard
        .as_mut()
        .ok_or_else(|| Error::Mcp(McpError::unavailable()))?;
    let id = inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
    let frame = serde_json::to_string(&RpcRequest {
        jsonrpc: "2.0",
        id,
        method: "aikoql/stream".into(),
        params: Some(params),
    })
    .map_err(Error::Json)?;
    io.write_all(frame.as_bytes()).await.map_err(Error::Io)?;
    io.write_all(b"\n").await.map_err(Error::Io)?;
    io.flush().await.map_err(Error::Io)?;
    let mut stream_id: Option<String> = None;
    let (mut total, mut received) = (0usize, 0usize);
    let mut line = String::new();
    loop {
        line.clear();
        // Dropping the receiver closes the channel: the read unblocks and
        // the connection is released (real cancellation, §4.3).
        let n = tokio::select! {
            n = io.read_line(&mut line) => n.map_err(Error::Io)?,
            _ = tx.closed() => return Ok(()),
        };
        if n == 0 {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed by the server",
            )));
        }
        let Some(resp) = parse_response(line.trim()) else {
            if stream_id.is_some() {
                // non-JSON while a stream is open is a protocol violation
                return Err(crate::tools::malformed_stream_for_loop(
                    "non-JSON frame while streaming",
                ));
            }
            continue;
        };
        let rid = resp.id.unwrap_or(0);
        if rid == id {
            if let Some(e) = resp.error {
                return Err(Error::Mcp(e.mcp_error()));
            }
            let head =
                crate::tools::decode_stream_chunk(&resp.result.clone().unwrap_or(Value::Null))?; // a malformed head is PROTOCOL_ERROR, never skipped
            if head.chunk != 0 {
                return Err(crate::tools::malformed_stream_for_loop(
                    "the stream's first chunk is not 0",
                ));
            }
            let total_chunks = head.total_chunks.ok_or_else(|| {
                crate::tools::malformed_stream_for_loop("the stream head has no total_chunks")
            })?;
            stream_id = Some(head.stream_id.clone());
            total = total_chunks;
            // The response frame IS the first chunk (it carries the data;
            // for total_chunks == 1 there is no notify at all) — the Go
            // and Python SDKs yield it too.
            let _ = tx.send(Ok(resp.result.unwrap_or(Value::Null))).await;
            received += 1;
            if total <= 1 || received >= total {
                return Ok(()); // total_chunks 0/1: the head is the whole stream
            }
            continue;
        }
        let Some(sid) = stream_id.as_ref() else {
            continue; // push before the response frame
        };
        if resp.method.as_deref() == Some("notifications/notify") {
            let ch =
                crate::tools::decode_stream_chunk(&resp.params.clone().unwrap_or(Value::Null))?; // a malformed notify while streaming is never skipped
            if ch.stream_id != *sid {
                continue; // another stream's frame — not ours
            }
            if ch.chunk != received {
                return Err(crate::tools::malformed_stream_for_loop(
                    "stream chunk out of order",
                ));
            }
            let params = resp.params.clone().unwrap_or(Value::Null);
            let _ = tx.send(Ok(params)).await;
            received += 1;
            if ch.done || (total > 0 && received >= total) {
                return Ok(()); // the Go exit condition: done, or received == total_chunks
            }
        }
        // an unrelated event while streaming is never an error
    }
}

#[derive(Deserialize)]
struct InitResponse {
    #[serde(default, rename = "serverInfo")]
    server_info: ServerInfo,
}

#[derive(Deserialize, Default)]
struct ServerInfo {
    #[serde(default)]
    version: String,
}

/// SessionParams establishes session identity (MRFC-0040).
#[derive(Debug, Clone, Default, Serialize)]
pub struct SessionParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roles: Option<Vec<String>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_stream::StreamExt;

    type Frame = (String, Duration);

    /// Accepts one client connection and drives `script`: for each
    /// incoming line, hands the parsed request to it and writes each
    /// returned frame back (after its delay). An empty frame list loops
    /// for the next request (a hung server).
    async fn scripted<F>(script: F) -> String
    where
        F: FnMut(Value) -> Vec<Frame> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let mut script = script;
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(stream);
            let mut lines = BufReader::new(r).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                let req: Value = serde_json::from_str(&line).unwrap();
                for (frame, delay) in script(req) {
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let _ = w.write_all(format!("{frame}\n").as_bytes()).await;
                }
            }
        });
        addr
    }

    fn respond(id: &Value, version: &str) -> String {
        serde_json::json!({"id": id, "result": {"serverInfo": {"version": version}}}).to_string()
    }

    fn tool_result(id: &Value, data: Value) -> String {
        // as the server writes a success: the bare data, isError false (SDK-03)
        let text = data.to_string();
        serde_json::json!({"id": id, "result": {"content": [{"text": text}], "isError": false}})
            .to_string()
    }

    async fn dial(addr: &str) -> Client {
        Client::dial(addr).await.unwrap()
    }

    /// The envelope a fenced server answers a write with (MRFC-0080 R4d).
    fn not_leader(id: &Value, leader: Option<&str>) -> String {
        let mut e =
            serde_json::json!({"code": "NOT_LEADER", "message": "not leader", "retryable": true});
        if let Some(l) = leader {
            e["leader"] = serde_json::json!(l);
        }
        let text = serde_json::json!({"ok": false, "error": e}).to_string();
        serde_json::json!({"id": id, "result": {"content": [{"text": text}], "isError": true}})
            .to_string()
    }

    /// MRFC-0080 R5b — a call refused with NOT_LEADER + leader is retried
    /// once against the leader over a fresh, initialized connection, and
    /// the client stays there.
    #[tokio::test]
    async fn not_leader_follows_the_leader_hint() {
        let saw = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let s = saw.clone();
        let leader = scripted(move |req| {
            s.lock()
                .unwrap()
                .push(req["method"].as_str().unwrap().to_string());
            let f = if req["method"] == "initialize" {
                respond(&req["id"], MIN_SERVER_VERSION)
            } else {
                tool_result(&req["id"], serde_json::json!({"koid": "ko-1"}))
            };
            vec![(f, Duration::ZERO)]
        })
        .await;
        let hint = leader.clone();
        let fenced = scripted(move |req| {
            let f = if req["method"] == "initialize" {
                respond(&req["id"], MIN_SERVER_VERSION)
            } else {
                not_leader(&req["id"], Some(&hint))
            };
            vec![(f, Duration::ZERO)]
        })
        .await;
        let c = dial(&fenced).await.with_token("t");
        c.initialize().await.unwrap();
        let got = c
            .call_tool("remember", Some(serde_json::json!({"type_name": "note"})))
            .await
            .unwrap();
        assert_eq!(got["koid"], "ko-1");
        c.call_tool("remember", None).await.unwrap();
        assert_eq!(
            *saw.lock().unwrap(),
            ["initialize", "tools/call", "tools/call"]
        );
    }

    #[tokio::test]
    async fn not_leader_without_a_hint_is_returned() {
        let addr = scripted(|req| vec![(not_leader(&req["id"], None), Duration::ZERO)]).await;
        let c = dial(&addr).await;
        match c.call_tool("remember", None).await {
            Err(Error::Mcp(e)) => {
                assert_eq!(e.code, "NOT_LEADER");
                assert!(e.retryable);
                assert_eq!(e.leader, None);
            }
            other => panic!("expected NOT_LEADER, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn initialize_ok() {
        let reqs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = reqs.clone();
        let addr = scripted(move |req| {
            seen.lock().unwrap().push(req.clone());
            vec![(respond(&req["id"], MIN_SERVER_VERSION), Duration::ZERO)]
        })
        .await;
        let c = dial(&addr).await;
        c.initialize().await.unwrap();
        let reqs = reqs.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["method"], "initialize");
    }

    #[tokio::test]
    async fn skips_stale_and_idless_frames() {
        let addr = scripted(|req| {
            vec![
                (serde_json::json!({}).to_string(), Duration::ZERO), // id-less push
                (
                    serde_json::json!({"id": 0, "result": {}}).to_string(),
                    Duration::ZERO,
                ), // stale
                (respond(&req["id"], MIN_SERVER_VERSION), Duration::ZERO),
            ]
        })
        .await;
        let c = dial(&addr).await;
        c.initialize().await.unwrap();
    }

    #[tokio::test]
    async fn protocol_error_on_foreign_id() {
        let addr = scripted(|_req| {
            vec![(
                serde_json::json!({"id": 99, "result": {}}).to_string(),
                Duration::ZERO,
            )]
        })
        .await;
        let c = dial(&addr).await;
        let err = c.initialize().await.unwrap_err();
        match err {
            Error::Mcp(m) => assert_eq!(m.code, "PROTOCOL_ERROR"),
            other => panic!("expected Mcp(PROTOCOL_ERROR), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rpc_error_envelope() {
        let addr = scripted(|req| {
            vec![(
                serde_json::json!({"id": req["id"], "error": {"code": -32602, "message": "nope", "data": {"code": "NOT_FOUND"}}})
                    .to_string(),
                Duration::ZERO,
            )]
        })
        .await;
        let c = dial(&addr).await;
        let err = c.initialize().await.unwrap_err();
        match err {
            Error::Mcp(m) => assert_eq!(m.code, "NOT_FOUND"),
            other => panic!("expected Mcp(NOT_FOUND), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn noise_frames_skipped() {
        let addr = scripted(|req| {
            vec![
                ("not json".to_string(), Duration::ZERO),
                (respond(&req["id"], MIN_SERVER_VERSION), Duration::ZERO),
            ]
        })
        .await;
        let c = dial(&addr).await;
        c.initialize().await.unwrap();
    }

    #[tokio::test]
    async fn deadline_maps_to_retryable_timeout() {
        let addr = scripted(|_req| vec![]).await; // accepts, never answers
        let c = dial(&addr).await;
        let err = crate::with_deadline(Duration::from_millis(200), c.initialize())
            .await
            .unwrap_err();
        match err {
            Error::Mcp(m) => {
                assert_eq!(m.code, "TIMEOUT");
                assert!(m.retryable);
            }
            other => panic!("expected Mcp(TIMEOUT), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn closed_client_is_unavailable() {
        let addr = scripted(|_req| vec![]).await;
        let c = dial(&addr).await;
        c.close().await.unwrap();
        let err = c.call_tool("health", None).await.unwrap_err();
        match err {
            Error::Mcp(m) => assert_eq!(m.code, "UNAVAILABLE"),
            other => panic!("expected Mcp(UNAVAILABLE), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn version_mismatch_fails_fast() {
        let addr = scripted(|req| vec![(respond(&req["id"], "0.0.1"), Duration::ZERO)]).await;
        let c = dial(&addr).await;
        let err = c.initialize().await.unwrap_err();
        match err {
            Error::Mcp(m) => assert_eq!(m.code, "VERSION_MISMATCH"),
            other => panic!("expected Mcp(VERSION_MISMATCH), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stream_single_chunk_total_1() {
        let addr = scripted(|req| {
            vec![(
                serde_json::json!({
                    "id": req["id"],
                    "result": {"stream_id": "s1", "chunk": 0, "total_chunks": 1,
                                "results": [{"koid": "k1"}]},
                })
                .to_string(),
                Duration::ZERO,
            )]
        })
        .await;
        let c = dial(&addr).await;
        let stream = c.query_stream("MATCH p RETURN *", "").await.unwrap();
        let chunks: Vec<_> = stream.map(|r| r.unwrap()).collect::<Vec<_>>().await;
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0]["results"][0]["koid"], "k1");
    }

    #[tokio::test]
    async fn stream_multi_chunk_ends_on_done() {
        let addr = scripted(|req| {
            vec![
                (
                    serde_json::json!({
                        "id": req["id"],
                        "result": {"stream_id": "s1", "chunk": 0, "total_chunks": 2,
                                    "results": [{"koid": "k1"}]},
                    })
                    .to_string(),
                    Duration::ZERO,
                ),
                (
                    serde_json::json!({
                        "method": "notifications/notify",
                        "params": {"stream_id": "s1", "chunk": 1, "done": true,
                                    "results": [{"koid": "k2"}]},
                    })
                    .to_string(),
                    Duration::ZERO,
                ),
            ]
        })
        .await;
        let c = dial(&addr).await;
        let stream = c.query_stream("MATCH p RETURN *", "").await.unwrap();
        let chunks: Vec<_> = stream.map(|r| r.unwrap()).collect::<Vec<_>>().await;
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[1]["results"][0]["koid"], "k2");
    }

    #[tokio::test]
    async fn dropped_stream_releases_the_connection() {
        let addr = scripted(|req| {
            if req["method"] == "aikoql/stream" {
                vec![(
                    serde_json::json!({
                        "id": req["id"],
                        "result": {"stream_id": "s1", "chunk": 0, "total_chunks": 2, "results": []},
                    })
                    .to_string(),
                    Duration::ZERO,
                )]
            } else {
                vec![(
                    tool_result(&req["id"], serde_json::json!({"status": "healthy"})),
                    Duration::ZERO,
                )]
            }
        })
        .await;
        let c = dial(&addr).await;
        let stream = c.query_stream("MATCH p RETURN *", "").await.unwrap();
        let mut stream = stream;
        let _first = stream.next().await.unwrap().unwrap();
        drop(stream); // cancel — the read unblocks, the mutex is released
        let health = c.call_tool("health", None).await.unwrap();
        assert_eq!(health["status"], "healthy");
    }

    #[tokio::test]
    async fn txn_done_guard_refuses_closed_handle() {
        let addr = scripted(|req| match req["params"]["name"].as_str() {
            Some("txn_begin") => {
                vec![(
                    tool_result(&req["id"], serde_json::json!({})),
                    Duration::ZERO,
                )]
            }
            Some("txn_commit") => vec![(
                tool_result(
                    &req["id"],
                    serde_json::json!({"results": [], "deduped": false}),
                ),
                Duration::ZERO,
            )],
            other => panic!("unexpected tool call {other:?}"),
        })
        .await;
        let c = dial(&addr).await;
        let mut tx = c.begin(None).await.unwrap();
        let res = tx.commit().await.unwrap();
        assert!(!res.deduped);
        let err = tx
            .execute(crate::tx::StagedOp {
                action: "create".into(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        match err {
            Error::Mcp(m) => assert_eq!(m.code, "INVALID_ARGUMENT"),
            other => panic!("expected Mcp(INVALID_ARGUMENT), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn late_response_after_timeout_is_skipped() {
        // The deadline kills call 1; its late frame arrives while call 2
        // waits and is skipped by id correlation (self-healing).
        let mut calls = 0;
        let addr = scripted(move |req| {
            calls += 1;
            let delay = if calls == 1 {
                Duration::from_millis(300)
            } else {
                Duration::ZERO
            };
            vec![(respond(&req["id"], MIN_SERVER_VERSION), delay)]
        })
        .await;
        let c = dial(&addr).await;
        let err = crate::with_deadline(Duration::from_millis(50), c.initialize())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Mcp(m) if m.code == "TIMEOUT"));
        // The late frame for request 1 arrives during this call and is
        // skipped (id 1 < id 2); the real answer for id 2 lands.
        c.initialize().await.unwrap();
    }

    fn tools_page(id: &Value, names: &[&str], next: Option<&str>) -> String {
        let tools: Vec<Value> = names
            .iter()
            .map(|n| serde_json::json!({"name": n, "description": n, "inputSchema": {"type": "object"}}))
            .collect();
        let mut page = serde_json::json!({"tools": tools});
        if let Some(c) = next {
            page["nextCursor"] = serde_json::json!(c);
        }
        serde_json::json!({"id": id, "result": page}).to_string()
    }

    /// SDK-02: list_tools follows the pages; preflight only lists, never calls a tool.
    #[tokio::test]
    async fn list_tools_follows_pages_and_preflight_calls_no_tool() {
        let saw = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let s = saw.clone();
        let addr = scripted(move |req| {
            let cursor = req["params"]["cursor"].as_str().unwrap_or("").to_string();
            s.lock()
                .unwrap()
                .push(format!("{}:{cursor}", req["method"].as_str().unwrap()));
            let f = if cursor.is_empty() {
                tools_page(&req["id"], &["health", "remember"], Some("c2"))
            } else {
                tools_page(&req["id"], &["get"], None)
            };
            vec![(f, Duration::ZERO)]
        })
        .await;
        let c = dial(&addr).await;
        let tools = c.list_tools().await.unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["health", "remember", "get"]);
        assert_eq!(tools[0].input_schema, serde_json::json!({"type": "object"}));
        let missing = c
            .preflight(&["remember", "no_such_tool", "get"])
            .await
            .unwrap();
        assert_eq!(missing, ["no_such_tool"]);
        for m in saw.lock().unwrap().iter() {
            assert!(
                m == "tools/list:" || m == "tools/list:c2",
                "preflight sent {m}; it must only list"
            );
        }
    }

    /// SDK-02: a cursor that repeats is an INTERNAL error, not a loop; an old server is -32601.
    #[tokio::test]
    async fn list_tools_refuses_a_repeated_cursor_and_names_an_old_server() {
        let looping = scripted(|req| {
            vec![(
                tools_page(&req["id"], &["health"], Some("same")),
                Duration::ZERO,
            )]
        })
        .await;
        let c = dial(&looping).await;
        match tokio::time::timeout(Duration::from_secs(5), c.list_tools()).await {
            Ok(Err(Error::Mcp(e))) => assert_eq!(e.code, "INTERNAL"),
            other => panic!("a repeating cursor: want INTERNAL, got {other:?}"),
        }
        let old = scripted(|req| {
            let f = serde_json::json!({"id": req["id"], "error": {"code": -32601, "message": "method not found"}});
            vec![(f.to_string(), Duration::ZERO)]
        })
        .await;
        let c2 = dial(&old).await;
        match c2.list_tools().await {
            Err(Error::Mcp(e)) => assert_eq!(e.rpc_code, -32601),
            other => panic!("an old server: want rpc_code -32601, got {other:?}"),
        }
    }

    /// SDK-02: a server that keeps sending new cursors is stopped at the page cap.
    #[tokio::test]
    async fn an_endless_listing_stops_at_the_page_cap() {
        let pages = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let p = pages.clone();
        let addr = scripted(move |req| {
            let n = p.fetch_add(1, Ordering::SeqCst) + 1;
            let f = if n > 2000 {
                // an uncapped client: stop it with a non-INTERNAL error
                serde_json::json!({"id": req["id"], "error": {"code": -32000, "message": "x"}})
                    .to_string()
            } else {
                tools_page(&req["id"], &["health"], Some(&format!("c{n}")))
            };
            vec![(f, Duration::ZERO)]
        })
        .await;
        let c = dial(&addr).await;
        match c.list_tools().await {
            Err(Error::Mcp(e)) => assert_eq!(e.code, "INTERNAL"),
            other => panic!("an endless listing: want INTERNAL, got {other:?}"),
        }
        assert_eq!(pages.load(Ordering::SeqCst), crate::fuzz::MAX_TOOL_PAGES);
    }

    /// SDK-02 paging edges, with the requests counted: exactly MAX_TOOL_PAGES pages end well; a
    /// repeated cursor is caught before another request; an empty nextCursor ends the listing; any
    /// other cursor (whitespace, long) is sent back verbatim.
    #[tokio::test]
    async fn list_tools_paging_edges_and_request_counts() {
        let cap = crate::fuzz::MAX_TOOL_PAGES;
        let long = "x".repeat(10000);
        let mut cap_sent = vec![String::new()];
        cap_sent.extend((1..cap).map(|p| format!("c{p}")));
        type Next = Box<dyn Fn(usize) -> Option<String> + Send + Sync>;
        let l2 = long.clone();
        let cases: Vec<(&str, Next, i64, Vec<String>)> = vec![
            (
                "exactly the cap",
                Box::new(move |p| (p < cap).then(|| format!("c{p}"))),
                cap as i64,
                cap_sent,
            ),
            (
                "a repeated cursor",
                Box::new(|_| Some("same".into())),
                -1,
                vec!["".into(), "same".into()],
            ),
            (
                "an empty cursor ends",
                Box::new(|_| Some(String::new())),
                1,
                vec!["".into()],
            ),
            (
                "cursors go back verbatim",
                Box::new(move |p| match p {
                    1 => Some(" ".into()),
                    2 => Some(l2.clone()),
                    _ => None,
                }),
                3,
                vec!["".into(), " ".into(), long.clone()],
            ),
        ];
        for (name, next, tools, sent) in cases {
            let got = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let g = got.clone();
            let addr = scripted(move |req| {
                let mut g = g.lock().unwrap();
                g.push(req["params"]["cursor"].as_str().unwrap_or("").to_string());
                let n = g.len();
                let f = tools_page(&req["id"], &[&format!("t{n}")], next(n).as_deref());
                vec![(f, Duration::ZERO)]
            })
            .await;
            let c = dial(&addr).await;
            match (tools, c.list_tools().await) {
                (-1, Err(Error::Mcp(e))) => assert_eq!(e.code, "INTERNAL", "{name}"),
                (n, Ok(t)) if n >= 0 => assert_eq!(t.len() as i64, n, "{name}"),
                (_, other) => panic!("{name}: got {other:?}"),
            }
            assert_eq!(*got.lock().unwrap(), sent, "{name}");
        }
    }
    /// A JSON-RPC error whose code, data or message is not the expected shape is still the answer to
    /// its request: never skipped as noise (the call would wait out its deadline). data.code counts
    /// only as a non-empty string; otherwise the protocol number stands.
    #[tokio::test]
    async fn a_malformed_error_frame_is_still_the_answer_never_noise() {
        let cases: [(&str, &str, i64); 6] = [
            (
                r#"{"code":-32602,"message":"bad args","data":{"code":17}}"#,
                "-32602",
                -32602,
            ),
            (
                r#"{"code":-32602,"message":"bad args","data":"unexpected"}"#,
                "-32602",
                -32602,
            ),
            (
                r#"{"code":-32602,"message":7,"data":{"code":"INVALID_ARGUMENT"}}"#,
                "INVALID_ARGUMENT",
                -32602,
            ),
            (
                r#"{"code":-32602,"data":{"code":"INVALID_ARGUMENT"}}"#,
                "INVALID_ARGUMENT",
                -32602,
            ),
            (r#"{"message":"no code"}"#, "INTERNAL", 0),
            (r#""boom""#, "INTERNAL", 0),
        ];
        for (err, code, rpc) in cases {
            let addr = scripted(move |req| {
                vec![(
                    format!(r#"{{"id":{},"error":{err}}}"#, req["id"]),
                    Duration::ZERO,
                )]
            })
            .await;
            let c = dial(&addr).await;
            match tokio::time::timeout(Duration::from_secs(2), c.call_tool("health", None)).await {
                Ok(Err(Error::Mcp(e))) => {
                    assert_eq!((e.code.as_str(), e.rpc_code), (code, rpc), "{err}")
                }
                other => panic!("{err}: want Mcp({code}, {rpc}), got {other:?}"),
            }
        }
    }
    fn session(agent: &str, run: Option<&str>) -> Value {
        serde_json::json!({"agent_id": agent, "run_id": run, "tenant": "A", "roles": ["viewer"],
                           "identity_source": "token"})
    }

    fn init_reply(id: &Value, version: &str, session: Option<Value>) -> String {
        let mut r = serde_json::json!({"serverInfo": {"name": "aikoql-mcp", "version": version}});
        if let Some(s) = session {
            r["_meta"] = serde_json::json!({"session": s});
        }
        serde_json::json!({"id": id, "result": r}).to_string()
    }

    fn session_reply(req: &Value) -> String {
        let s = session("tok", req["params"]["run_id"].as_str());
        serde_json::json!({"id": req["id"], "result": {"session": s, "established": true}})
            .to_string()
    }

    fn tok(run: Option<&str>) -> Option<crate::fuzz::SessionIdentity> {
        crate::fuzz::decode_session_identity(&serde_json::json!({"session": session("tok", run)}))
    }

    fn run(r: &str) -> SessionParams {
        SessionParams {
            run_id: Some(r.into()),
            ..Default::default()
        }
    }

    /// SDK-07: identity() follows every handshake; a handshake that fails clears it.
    #[tokio::test]
    async fn identity_follows_every_handshake_and_a_failed_one_clears_it() {
        let mut inits = 0;
        let addr = scripted(move |req| {
            if req["method"] == "session/init" {
                return vec![(session_reply(&req), Duration::ZERO)];
            }
            inits += 1;
            let f = match inits {
                1 => init_reply(&req["id"], MIN_SERVER_VERSION, Some(session("tok", None))),
                2 => init_reply(&req["id"], MIN_SERVER_VERSION, None),
                _ => init_reply(&req["id"], "0.0.1", Some(session("old", None))),
            };
            vec![(f, Duration::ZERO)]
        })
        .await;
        let c = dial(&addr).await;
        assert_eq!(c.identity(), None);
        c.initialize().await.unwrap();
        assert_eq!(c.identity(), tok(None));
        for r in ["r1", "r2"] {
            // a repeated session/init replaces the identity
            c.session_init(run(r)).await.unwrap();
            assert_eq!(c.identity(), tok(Some(r)));
        }
        c.initialize().await.unwrap();
        assert_eq!(c.identity(), None, "an initialize reporting no session");
        c.session_init(run("r3")).await.unwrap();
        assert_eq!(c.identity(), tok(Some("r3")));
        match c.initialize().await {
            Err(Error::Mcp(e)) => assert_eq!(e.code, "VERSION_MISMATCH"),
            other => panic!("want VERSION_MISMATCH, got {other:?}"),
        }
        assert_eq!(
            c.identity(),
            None,
            "a failed initialize clears the identity"
        );
    }

    /// A reply lands after a newer handshake: an identity is kept only from a request sent no
    /// earlier than the one the current identity came from, and an initialize sent clears it. The
    /// request id is the clock. The late replies are applied directly (a scripted server cannot
    /// time the gap between a reply and its remember step).
    #[tokio::test]
    async fn a_late_identity_reply_never_replaces_a_newer_one() {
        let mut inits = 0;
        let addr = scripted(move |req| {
            if req["method"] == "session/init" {
                return vec![(session_reply(&req), Duration::ZERO)];
            }
            inits += 1; // the third handshake fails
            let version = if inits == 3 {
                "0.0.1"
            } else {
                MIN_SERVER_VERSION
            };
            let f = init_reply(&req["id"], version, Some(session("tok", None)));
            vec![(f, Duration::ZERO)]
        })
        .await;
        let c = dial(&addr).await;
        c.initialize().await.unwrap(); // request 1
        assert_eq!(c.identity(), tok(None));
        c.session_init(run("r1")).await.unwrap(); // request 2
        c.initialize().await.unwrap(); // request 3
        c.remember_identity(
            &serde_json::json!({"session": session("tok", Some("stale"))}),
            2,
        );
        assert_eq!(
            c.identity(),
            tok(None),
            "a session/init reply after a newer initialize"
        );
        c.session_init(run("r2")).await.unwrap(); // request 4
        c.remember_identity(
            &serde_json::json!({"_meta": {"session": session("late", None)}}),
            3,
        );
        assert_eq!(
            c.identity(),
            tok(Some("r2")),
            "an initialize reply after a newer session/init"
        );
        assert!(c.initialize().await.is_err(), "request 5, refused");
        c.remember_identity(
            &serde_json::json!({"session": session("tok", Some("r2"))}),
            4,
        );
        assert_eq!(
            c.identity(),
            None,
            "a session/init reply after a failed initialize"
        );
    }

    /// SDK-07: a leader redirect re-runs initialize on the leader: identity() is the leader's report
    /// and the run_id set on the old server is not replayed (documented).
    #[tokio::test]
    async fn a_leader_redirect_shows_the_leaders_identity() {
        let leader = scripted(|req| {
            let f = if req["method"] == "initialize" {
                init_reply(&req["id"], MIN_SERVER_VERSION, Some(session("tok", None)))
            } else {
                tool_result(&req["id"], serde_json::json!({"koid": "ko-1"}))
            };
            vec![(f, Duration::ZERO)]
        })
        .await;
        let hint = leader.clone();
        let fenced = scripted(move |req| {
            let f = match req["method"].as_str() {
                Some("initialize") => {
                    init_reply(&req["id"], MIN_SERVER_VERSION, Some(session("tok", None)))
                }
                Some("session/init") => session_reply(&req),
                _ => not_leader(&req["id"], Some(&hint)),
            };
            vec![(f, Duration::ZERO)]
        })
        .await;
        let c = dial(&fenced).await.with_token("t");
        c.initialize().await.unwrap();
        c.session_init(run("r1")).await.unwrap();
        assert_eq!(c.identity(), tok(Some("r1")));
        c.call_tool("remember", None).await.unwrap();
        assert_eq!(c.identity(), tok(None));
    }

    /// SDK-07: identity() may be read from other tasks while session_init runs; each read is a
    /// whole snapshot (a clone under the lock).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn identity_reads_are_snapshots_during_session_init() {
        let addr = scripted(|req| {
            let f = if req["method"] == "initialize" {
                init_reply(&req["id"], MIN_SERVER_VERSION, Some(session("tok", None)))
            } else {
                session_reply(&req)
            };
            vec![(f, Duration::ZERO)]
        })
        .await;
        let c = Arc::new(dial(&addr).await);
        c.initialize().await.unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let (c, stop) = (c.clone(), stop.clone());
                tokio::spawn(async move {
                    while !stop.load(Ordering::SeqCst) {
                        let id = c.identity().expect("an identity is always set");
                        assert_eq!((id.agent_id.as_str(), id.roles.len()), ("tok", 1));
                        tokio::task::yield_now().await;
                    }
                })
            })
            .collect();
        for i in 0..50 {
            c.session_init(run(&format!("r{i}"))).await.unwrap();
        }
        stop.store(true, Ordering::SeqCst);
        for r in readers {
            r.await.unwrap();
        }
    }
}
