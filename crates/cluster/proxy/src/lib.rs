//! Tenant-routed cluster proxy for AIKOQL (Option A — experimental).
//!
//! Routes each tenant deterministically to one owning HA replica group using
//! [`aikoql_storage_v2::shard::ShardRouter`] (jump consistent hashing over
//! FNV-1a 64-bit), with optional explicit `tenant_overrides` for pinned
//! enterprise tenants. Transactions, joins, `AS_OF` snapshots, vector/BM25
//! indexes, and audit chains remain strictly local to each tenant's shard.
//!
//! Transport posture:
//! - Currently speaks plaintext HTTP/1.1 to upstreams; deploy behind a TLS-
//!   terminating sidecar/mesh or on loopback until native rustls upstream TLS
//!   is added.
//!
//! Security posture:
//! - Strict HTTP/1.x framing: rejects bare CR/LF/control chars, malformed
//!   request lines, duplicate `Content-Length`, and request `Transfer-Encoding`
//!   (`501 Not Implemented`). Strips RFC 9110 §7.6.1 hop-by-hop headers.
//! - Fail-closed tenant extraction: missing, malformed, or disagreeing
//!   `X-Aikoql-Tenant` / URL-decoded `?tenant=` values return `400 Bad Request`.
//! - Allowlisted `NOT_LEADER` failover: a leader hint (`X-Aikoql-Leader`,
//!   `error.leader`, or `leader`/`hint` on `409|421|503`) is followed **only**
//!   if it appears in that shard's configured `addrs` list (prevents SSRF).
//! - Non-idempotent requests (`POST`/`PUT`/`DELETE`) are NOT retried after
//!   bytes have been transmitted to an upstream.
//! - Bounded request/response sizes, chunked response decoding, total
//!   per-request deadlines, and capped concurrent connections.

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use aikoql_storage_v2::shard::ShardRouter;
use serde::{Deserialize, Serialize};

pub const DEFAULT_MAX_BODY_BYTES: usize = 8 << 20;
pub const MAX_CONFIGURED_BODY_BYTES: usize = 64 << 20;
pub const DEFAULT_TIMEOUT_MS: u64 = 15_000;
pub const DEFAULT_MAX_RETRIES: usize = 2;
pub const MAX_CONFIGURED_RETRIES: usize = 10;
pub const DEFAULT_MAX_CONNECTIONS: usize = 256;
pub const MAX_CONFIGURED_CONNECTIONS: usize = 4_096;
const MAX_HEADER_BYTES: usize = 65_536;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ShardGroup {
    pub id: String,
    pub addrs: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ProxyConfig {
    pub listen_addr: String,
    pub shards: Vec<ShardGroup>,
    #[serde(default)]
    pub tenant_overrides: BTreeMap<String, String>,
    #[serde(default = "default_max_body")]
    pub max_body_bytes: usize,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_max_retries")]
    pub max_retries: usize,
    #[serde(default = "default_max_connections")]
    pub max_connections: usize,
}

fn default_max_body() -> usize {
    DEFAULT_MAX_BODY_BYTES
}
fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}
fn default_max_retries() -> usize {
    DEFAULT_MAX_RETRIES
}
fn default_max_connections() -> usize {
    DEFAULT_MAX_CONNECTIONS
}

impl ProxyConfig {
    pub fn from_toml(raw: &str) -> Result<Self, String> {
        let cfg: Self = toml::from_str(raw).map_err(|e| format!("invalid proxy TOML: {e}"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        if !valid_host_port(&self.listen_addr) && self.listen_addr != "127.0.0.1:0" {
            // Allow port 0 only for ephemeral loopback bindings.
            let is_ephemeral_loopback = self.listen_addr == "127.0.0.1:0"
                || self.listen_addr == "[::1]:0"
                || self.listen_addr == "0.0.0.0:0";
            if !is_ephemeral_loopback {
                return Err(format!("invalid listen_addr: {:?}", self.listen_addr));
            }
        }
        if self.shards.is_empty() {
            return Err("at least one shard group is required".into());
        }
        if self.shards.len() > usize::from(u16::MAX) {
            return Err("too many shard groups".into());
        }
        if self.max_body_bytes == 0 || self.max_body_bytes > MAX_CONFIGURED_BODY_BYTES {
            return Err(format!(
                "max_body_bytes must be between 1 and {MAX_CONFIGURED_BODY_BYTES}"
            ));
        }
        if self.timeout_ms == 0 {
            return Err("timeout_ms must be > 0".into());
        }
        if self.max_retries > MAX_CONFIGURED_RETRIES {
            return Err(format!("max_retries must be <= {MAX_CONFIGURED_RETRIES}"));
        }
        if self.max_connections == 0 || self.max_connections > MAX_CONFIGURED_CONNECTIONS {
            return Err(format!(
                "max_connections must be between 1 and {MAX_CONFIGURED_CONNECTIONS}"
            ));
        }
        let mut seen = HashSet::new();
        for s in &self.shards {
            if !valid_tenant(&s.id) {
                return Err(format!("invalid shard id: {:?}", s.id));
            }
            if !seen.insert(s.id.clone()) {
                return Err(format!("duplicate shard id: {}", s.id));
            }
            if s.addrs.is_empty() {
                return Err(format!("shard {} has no upstream addresses", s.id));
            }
            let mut seen_addrs = HashSet::new();
            for addr in &s.addrs {
                if !valid_host_port(addr) {
                    return Err(format!("shard {} has invalid addr: {:?}", s.id, addr));
                }
                if !seen_addrs.insert(addr.as_str()) {
                    return Err(format!("shard {} has duplicate addr: {:?}", s.id, addr));
                }
            }
        }
        for (tenant, target) in &self.tenant_overrides {
            if !valid_tenant(tenant) {
                return Err(format!("invalid override tenant: {:?}", tenant));
            }
            if !seen.contains(target) {
                return Err(format!(
                    "tenant override {:?} references unknown shard {:?}",
                    tenant, target
                ));
            }
        }
        Ok(())
    }
}

pub fn valid_tenant(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('.')
        && !s.ends_with('.')
        && !s.contains("..")
        && !s.starts_with("aikoql:")
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

fn valid_host_port(addr: &str) -> bool {
    if addr.is_empty()
        || addr.contains("://")
        || addr.contains('/')
        || addr.contains('@')
        || addr.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }
    let Some((host, port_str)) = addr.rsplit_once(':') else {
        return false;
    };
    if host.is_empty() || port_str.is_empty() || port_str.starts_with('0') {
        return false;
    }
    if port_str.parse::<u16>().is_err() {
        return false;
    }
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        !inner.is_empty() && !inner.contains('[') && !inner.contains(']')
    } else {
        !host.contains('[') && !host.contains(']') && !host.contains(':')
    }
}

fn url_decode_minimal(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub struct ProxyRouter {
    pub config: ProxyConfig,
    router: ShardRouter,
    shard_index: BTreeMap<String, usize>,
    leader_hints: RwLock<BTreeMap<usize, String>>,
}

impl ProxyRouter {
    pub fn new(config: ProxyConfig) -> Result<Self, String> {
        config.validate()?;
        let router = ShardRouter::new(config.shards.len() as u16);
        let shard_index = config
            .shards
            .iter()
            .enumerate()
            .map(|(i, s)| (s.id.clone(), i))
            .collect();
        Ok(Self {
            config,
            router,
            shard_index,
            leader_hints: RwLock::new(BTreeMap::new()),
        })
    }

    pub fn shard_for_tenant(&self, tenant: &str) -> Result<usize, String> {
        if !valid_tenant(tenant) {
            return Err("invalid tenant identifier".into());
        }
        if let Some(shard_id) = self.config.tenant_overrides.get(tenant) {
            if let Some(&idx) = self.shard_index.get(shard_id) {
                return Ok(idx);
            }
        }
        Ok(usize::from(self.router.shard_for_key(tenant.as_bytes()).0))
    }

    fn candidate_addrs(&self, shard_idx: usize) -> Vec<String> {
        let group = &self.config.shards[shard_idx];
        let hint = self
            .leader_hints
            .read()
            .ok()
            .and_then(|m| m.get(&shard_idx).cloned());
        let mut out = Vec::with_capacity(group.addrs.len());
        if let Some(h) = hint {
            if group.addrs.iter().any(|a| a == &h) {
                out.push(h);
            }
        }
        for a in &group.addrs {
            if !out.contains(a) {
                out.push(a.clone());
            }
        }
        out
    }

    fn remember_leader(&self, shard_idx: usize, hinted: &str) -> bool {
        let allowed = self.config.shards[shard_idx]
            .addrs
            .iter()
            .any(|a| a == hinted);
        if !allowed {
            return false;
        }
        if let Ok(mut m) = self.leader_hints.write() {
            m.insert(shard_idx, hinted.to_string());
        }
        true
    }
}

/// Extract and validate tenant from `X-Aikoql-Tenant` header and/or `?tenant=`.
/// Refuses missing, malformed, or disagreeing values fail-closed.
pub fn extract_tenant(headers: &[(String, String)], target: &str) -> Result<String, &'static str> {
    let hdr_vals: Vec<&str> = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("x-aikoql-tenant"))
        .map(|(_, v)| v.trim())
        .collect();
    if hdr_vals.len() > 1 {
        return Err("duplicate X-Aikoql-Tenant header");
    }
    let from_hdr = hdr_vals.first().copied();

    let mut from_query: Option<String> = None;
    if let Some((_, q)) = target.split_once('?') {
        for pair in q.split('&') {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            if url_decode_minimal(k).eq_ignore_ascii_case("tenant") {
                if from_query.is_some() {
                    return Err("duplicate tenant query parameter");
                }
                from_query = Some(url_decode_minimal(v).trim().to_string());
            }
        }
    }

    let chosen = match (from_hdr, from_query.as_deref()) {
        (Some(a), Some(b)) if a != b => return Err("conflicting header and query tenant"),
        (Some(a), _) => a,
        (None, Some(b)) => b,
        (None, None) => return Err("missing tenant (X-Aikoql-Tenant header or ?tenant=)"),
    };
    if !valid_tenant(chosen) {
        return Err("invalid tenant identifier");
    }
    Ok(chosen.to_string())
}

#[derive(Debug)]
struct HttpRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

#[derive(Debug)]
struct HttpResponse {
    status: u16,
    reason: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

enum ForwardError {
    PreSend(String),
    PostSend(String),
    TooLarge(String),
    BadUpstream(String),
}

fn is_idempotent_method(method: &str) -> bool {
    matches!(method, "GET" | "HEAD" | "OPTIONS")
}

fn has_ctl_or_crlf(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b > 0x20 && b < 0x7f && !matches!(b, b':' | b' ' | b'\t'))
}

fn is_standard_hop_by_hop(name: &str) -> bool {
    name.eq_ignore_ascii_case("connection")
        || name.eq_ignore_ascii_case("keep-alive")
        || name.eq_ignore_ascii_case("proxy-authenticate")
        || name.eq_ignore_ascii_case("proxy-authorization")
        || name.eq_ignore_ascii_case("te")
        || name.eq_ignore_ascii_case("trailer")
        || name.eq_ignore_ascii_case("transfer-encoding")
        || name.eq_ignore_ascii_case("upgrade")
}

fn connection_tokens(headers: &[(String, String)]) -> HashSet<String> {
    let mut tokens = HashSet::new();
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("connection") {
            for tok in v.split(',') {
                let t = tok.trim().to_ascii_lowercase();
                if !t.is_empty() {
                    tokens.insert(t);
                }
            }
        }
    }
    tokens
}

fn remaining_timeout(deadline: Instant) -> Result<Duration, &'static str> {
    let now = Instant::now();
    if now >= deadline {
        return Err("request deadline exceeded");
    }
    Ok(deadline.duration_since(now))
}

fn json_error(status: u16, reason: &str, msg: &str) -> Vec<u8> {
    let body = serde_json::json!({ "error": msg }).to_string();
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn read_http_request(
    stream: &mut TcpStream,
    max_body: usize,
    deadline: Instant,
) -> Result<HttpRequest, (u16, String)> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let rem = remaining_timeout(deadline).map_err(|m| (408, m.into()))?;
        let _ = stream.set_read_timeout(Some(rem));
        if buf.len() > MAX_HEADER_BYTES {
            return Err((431, "request headers too large".into()));
        }
        let n = stream
            .read(&mut tmp)
            .map_err(|e| (400, format!("read error: {e}")))?;
        if n == 0 {
            return Err((400, "empty request".into()));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let head = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| (400, "headers are not valid UTF-8".into()))?;
    let mut lines = head.split("\r\n");
    let req_line = lines.next().ok_or((400, "missing request line".into()))?;
    if has_ctl_or_crlf(req_line) {
        return Err((400, "invalid control characters in request line".into()));
    }
    let parts: Vec<&str> = req_line.split(' ').collect();
    if parts.len() != 3 {
        return Err((400, "malformed HTTP request line".into()));
    }
    let (method, target, version) = (parts[0], parts[1], parts[2]);
    if method.is_empty()
        || !method.bytes().all(|b| b.is_ascii_uppercase())
        || target.is_empty()
        || !matches!(version, "HTTP/1.0" | "HTTP/1.1")
    {
        return Err((400, "invalid method, target, or HTTP version".into()));
    }

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    for line in lines {
        if has_ctl_or_crlf(line) {
            return Err((400, "invalid control characters in header".into()));
        }
        let Some((k, v)) = line.split_once(':') else {
            return Err((400, "malformed header line".into()));
        };
        if !is_valid_header_name(k) {
            return Err((400, "invalid header name".into()));
        }
        let key = k.to_string();
        let val = v.trim().to_string();
        if key.eq_ignore_ascii_case("transfer-encoding") {
            return Err((501, "Transfer-Encoding on requests is not supported".into()));
        }
        if key.eq_ignore_ascii_case("content-length") {
            let parsed = val
                .parse::<usize>()
                .map_err(|_| (400, "invalid Content-Length".into()))?;
            if let Some(prev) = content_length {
                if prev != parsed {
                    return Err((400, "conflicting Content-Length headers".into()));
                }
            }
            if parsed > max_body {
                return Err((413, "request body exceeds proxy limit".into()));
            }
            content_length = Some(parsed);
        }
        headers.push((key, val));
    }
    let content_length = content_length.unwrap_or(0);
    let mut body = buf[header_end + 4..].to_vec();
    if body.len() > content_length && content_length == 0 {
        body.clear();
    }
    while body.len() < content_length {
        let rem = remaining_timeout(deadline).map_err(|m| (408, m.into()))?;
        let _ = stream.set_read_timeout(Some(rem));
        let to_read = (content_length - body.len()).min(tmp.len());
        let n = stream
            .read(&mut tmp[..to_read])
            .map_err(|e| (400, format!("read body error: {e}")))?;
        if n == 0 {
            return Err((400, "truncated request body".into()));
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);
    Ok(HttpRequest {
        method: method.to_string(),
        target: target.to_string(),
        headers,
        body,
    })
}

fn decode_chunked_body(raw: &[u8], max_body: usize) -> Result<Vec<u8>, String> {
    let mut pos = 0usize;
    let mut out = Vec::new();
    loop {
        let Some(crlf_rel) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            return Err("incomplete chunk size line".into());
        };
        let size_line = std::str::from_utf8(&raw[pos..pos + crlf_rel])
            .map_err(|_| "non-UTF-8 chunk size".to_string())?;
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let size =
            usize::from_str_radix(hex, 16).map_err(|_| format!("invalid chunk size: {hex:?}"))?;
        pos += crlf_rel + 2;
        if size == 0 {
            return Ok(out);
        }
        if out.len().saturating_add(size) > max_body {
            return Err("upstream response body exceeds proxy limit".into());
        }
        if pos.saturating_add(size).saturating_add(2) > raw.len() {
            return Err("truncated chunked upstream body".into());
        }
        out.extend_from_slice(&raw[pos..pos + size]);
        pos += size;
        if &raw[pos..pos + 2] != b"\r\n" {
            return Err("missing CRLF after chunk payload".into());
        }
        pos += 2;
    }
}

fn forward_once(
    addr: &str,
    req: &HttpRequest,
    deadline: Instant,
    max_body: usize,
) -> Result<HttpResponse, ForwardError> {
    let addrs: Vec<_> = addr
        .to_socket_addrs()
        .map_err(|e| ForwardError::PreSend(format!("resolve {addr}: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(ForwardError::PreSend(format!("no address for {addr}")));
    }
    let mut upstream = None;
    let mut last_conn_err = String::new();
    for sock in addrs {
        let rem = remaining_timeout(deadline).map_err(|m| ForwardError::PreSend(m.into()))?;
        match TcpStream::connect_timeout(&sock, rem) {
            Ok(s) => {
                upstream = Some(s);
                break;
            }
            Err(e) => last_conn_err = format!("connect {addr}: {e}"),
        }
    }
    let Some(mut upstream) = upstream else {
        return Err(ForwardError::PreSend(last_conn_err));
    };

    let rem = remaining_timeout(deadline).map_err(|m| ForwardError::PreSend(m.into()))?;
    let _ = upstream.set_read_timeout(Some(rem));
    let _ = upstream.set_write_timeout(Some(rem));

    let conn_drop = connection_tokens(&req.headers);
    let mut out = format!(
        "{} {} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n",
        req.method, req.target
    );
    for (k, v) in &req.headers {
        if k.eq_ignore_ascii_case("host")
            || k.eq_ignore_ascii_case("content-length")
            || is_standard_hop_by_hop(k)
            || conn_drop.contains(&k.to_ascii_lowercase())
        {
            continue;
        }
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str(&format!("Content-Length: {}\r\n\r\n", req.body.len()));
    upstream
        .write_all(out.as_bytes())
        .and_then(|_| upstream.write_all(&req.body))
        .map_err(|e| ForwardError::PostSend(format!("write {addr}: {e}")))?;

    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    let max_total = max_body.saturating_add(MAX_HEADER_BYTES);
    let mut header_end_opt = None;
    let mut expected_len: Option<usize> = None;
    let mut is_chunked = false;

    loop {
        let rem = remaining_timeout(deadline).map_err(|m| ForwardError::PostSend(m.into()))?;
        let _ = upstream.set_read_timeout(Some(rem));
        let n = upstream
            .read(&mut chunk)
            .map_err(|e| ForwardError::PostSend(format!("read {addr}: {e}")))?;
        if n == 0 {
            break;
        }
        if raw.len().saturating_add(n) > max_total {
            return Err(ForwardError::TooLarge(
                "upstream response exceeds proxy limit".into(),
            ));
        }
        raw.extend_from_slice(&chunk[..n]);

        if header_end_opt.is_none() {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end_opt = Some(pos);
                let head = std::str::from_utf8(&raw[..pos])
                    .map_err(|_| ForwardError::BadUpstream("non-UTF-8 response headers".into()))?;
                for line in head.split("\r\n").skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        let key = k.trim();
                        let val = v.trim();
                        if key.eq_ignore_ascii_case("content-length") {
                            if let Ok(len) = val.parse::<usize>() {
                                expected_len = Some(len);
                            }
                        } else if key.eq_ignore_ascii_case("transfer-encoding")
                            && val.to_ascii_lowercase().contains("chunked")
                        {
                            is_chunked = true;
                        }
                    }
                }
            }
        }
        if let (Some(hend), Some(cl)) = (header_end_opt, expected_len) {
            if !is_chunked && raw.len() >= hend.saturating_add(4).saturating_add(cl) {
                break;
            }
        }
    }

    let header_end = header_end_opt
        .ok_or_else(|| ForwardError::BadUpstream(format!("malformed response from {addr}")))?;
    let head = std::str::from_utf8(&raw[..header_end]).map_err(|_| {
        ForwardError::BadUpstream(format!("non-UTF-8 response headers from {addr}"))
    })?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    if has_ctl_or_crlf(status_line) {
        return Err(ForwardError::BadUpstream(
            "invalid control chars in status line".into(),
        ));
    }
    let mut sp = status_line.splitn(3, ' ');
    let _proto = sp.next();
    let status: u16 = sp
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| ForwardError::BadUpstream(format!("invalid status line from {addr}")))?;
    let reason = sp.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    let mut te_header: Option<String> = None;
    for line in lines {
        if has_ctl_or_crlf(line) {
            return Err(ForwardError::BadUpstream(
                "invalid control chars in response header".into(),
            ));
        }
        let Some((k, v)) = line.split_once(':') else {
            return Err(ForwardError::BadUpstream(
                "malformed response header".into(),
            ));
        };
        let key = k.trim();
        let val = v.trim();
        if !is_valid_header_name(key) {
            return Err(ForwardError::BadUpstream(
                "invalid response header name".into(),
            ));
        }
        if key.eq_ignore_ascii_case("transfer-encoding") {
            te_header = Some(val.to_ascii_lowercase());
        }
        headers.push((key.to_string(), val.to_string()));
    }

    let raw_body = &raw[header_end + 4..];
    let body = match te_header.as_deref() {
        Some("chunked") => {
            decode_chunked_body(raw_body, max_body).map_err(ForwardError::BadUpstream)?
        }
        Some(_) => {
            return Err(ForwardError::BadUpstream(
                "unsupported upstream Transfer-Encoding".into(),
            ));
        }
        None => {
            let sliced = match expected_len {
                Some(cl) if raw_body.len() >= cl => &raw_body[..cl],
                _ => raw_body,
            };
            if sliced.len() > max_body {
                return Err(ForwardError::TooLarge(
                    "upstream response body exceeds proxy limit".into(),
                ));
            }
            sliced.to_vec()
        }
    };
    Ok(HttpResponse {
        status,
        reason,
        headers,
        body,
    })
}

fn is_not_leader(resp: &HttpResponse) -> bool {
    if !matches!(resp.status, 409 | 421 | 503) {
        return false;
    }
    if resp
        .headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("x-aikoql-leader"))
    {
        return true;
    }
    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&resp.body) {
        let code = v
            .get("error")
            .and_then(|e| e.get("code"))
            .or_else(|| v.get("code"))
            .and_then(|c| c.as_str());
        return code == Some("NOT_LEADER");
    }
    false
}

fn extract_leader_hint(resp: &HttpResponse) -> Option<String> {
    if !matches!(resp.status, 409 | 421 | 503) {
        return None;
    }
    if let Some((_, v)) = resp
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("x-aikoql-leader"))
    {
        let h = v.trim();
        if !h.is_empty() {
            return Some(h.to_string());
        }
    }
    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&resp.body) {
        let hint = v
            .get("error")
            .and_then(|e| e.get("leader"))
            .or_else(|| v.get("leader"))
            .or_else(|| v.get("hint"))
            .and_then(|x| x.as_str());
        if let Some(h) = hint {
            let trimmed = h.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub fn handle_connection(router: Arc<ProxyRouter>, mut stream: TcpStream) {
    let total_timeout = Duration::from_millis(router.config.timeout_ms);
    let deadline = Instant::now() + total_timeout;
    let _ = stream.set_read_timeout(Some(total_timeout));
    let _ = stream.set_write_timeout(Some(total_timeout));

    let req = match read_http_request(&mut stream, router.config.max_body_bytes, deadline) {
        Ok(r) => r,
        Err((code, msg)) => {
            let reason = match code {
                408 => "Request Timeout",
                413 => "Payload Too Large",
                431 => "Request Header Fields Too Large",
                501 => "Not Implemented",
                _ => "Bad Request",
            };
            let _ = stream.write_all(&json_error(code, reason, &msg));
            return;
        }
    };

    let route = req.target.split('?').next().unwrap_or(&req.target);
    if req.method == "GET" && route == "/proxy/healthz" {
        let body = serde_json::json!({
            "status": "ok",
            "shards": router.config.shards.len(),
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        return;
    }
    if req.method == "GET" && route == "/proxy/routes" {
        let summary: Vec<_> = router
            .config
            .shards
            .iter()
            .map(|s| serde_json::json!({ "id": s.id, "nodes": s.addrs.len() }))
            .collect();
        let body = serde_json::json!({ "shards": summary }).to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    let tenant = match extract_tenant(&req.headers, &req.target) {
        Ok(t) => t,
        Err(msg) => {
            let _ = stream.write_all(&json_error(400, "Bad Request", msg));
            return;
        }
    };
    let shard_idx = match router.shard_for_tenant(&tenant) {
        Ok(i) => i,
        Err(msg) => {
            let _ = stream.write_all(&json_error(400, "Bad Request", &msg));
            return;
        }
    };
    let shard_id = &router.config.shards[shard_idx].id;

    let mut tried = HashSet::new();
    let mut queue = router.candidate_addrs(shard_idx);
    let mut attempts = 0usize;
    let max_attempts = router.config.max_retries.saturating_add(1);
    let idempotent = is_idempotent_method(&req.method);

    while attempts < max_attempts {
        let Some(addr) = queue.iter().find(|a| !tried.contains(*a)).cloned() else {
            break;
        };
        tried.insert(addr.clone());
        attempts += 1;

        match forward_once(&addr, &req, deadline, router.config.max_body_bytes) {
            Ok(resp) => {
                if is_not_leader(&resp) {
                    if let Some(hint) = extract_leader_hint(&resp) {
                        if router.remember_leader(shard_idx, &hint) {
                            if !tried.contains(&hint) {
                                queue.insert(0, hint);
                                continue;
                            }
                            let _ = stream.write_all(&json_error(
                                503,
                                "Service Unavailable",
                                &format!("shard {shard_id} leader hint loop"),
                            ));
                            return;
                        }
                        // Reject unallowlisted leader hints fail-closed by returning 502.
                        let _ = stream.write_all(&json_error(
                            502,
                            "Bad Gateway",
                            "refused unallowlisted NOT_LEADER hint",
                        ));
                        return;
                    }
                }
                let resp_conn_drop = connection_tokens(&resp.headers);
                let mut out = format!(
                    "HTTP/1.1 {} {}\r\nX-Aikoql-Shard: {shard_id}\r\n",
                    resp.status, resp.reason
                );
                for (k, v) in &resp.headers {
                    if k.eq_ignore_ascii_case("content-length")
                        || is_standard_hop_by_hop(k)
                        || resp_conn_drop.contains(&k.to_ascii_lowercase())
                    {
                        continue;
                    }
                    out.push_str(&format!("{k}: {v}\r\n"));
                }
                out.push_str(&format!(
                    "Content-Length: {}\r\nConnection: close\r\n\r\n",
                    resp.body.len()
                ));
                let _ = stream.write_all(out.as_bytes());
                let _ = stream.write_all(&resp.body);
                return;
            }
            Err(ForwardError::TooLarge(e)) => {
                let _ = stream.write_all(&json_error(502, "Bad Gateway", &e));
                return;
            }
            Err(ForwardError::BadUpstream(e)) => {
                eprintln!("aikoql-proxy: bad upstream response on shard {shard_id}: {e}");
                let _ =
                    stream.write_all(&json_error(502, "Bad Gateway", "invalid upstream response"));
                return;
            }
            Err(ForwardError::PreSend(e)) => {
                eprintln!("aikoql-proxy: pre-send failure on shard {shard_id}: {e}");
            }
            Err(ForwardError::PostSend(e)) => {
                eprintln!("aikoql-proxy: post-send failure on shard {shard_id}: {e}");
                if !idempotent {
                    let _ = stream.write_all(&json_error(
                        502,
                        "Bad Gateway",
                        "upstream error after request transmitted (not retried)",
                    ));
                    return;
                }
            }
        }
    }

    let _ = stream.write_all(&json_error(
        503,
        "Service Unavailable",
        &format!("shard {shard_id} unreachable"),
    ));
}

struct ConnGuard(Arc<AtomicUsize>);
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub fn serve(config: ProxyConfig) -> Result<(), String> {
    let addr = config.listen_addr.clone();
    let max_conns = config.max_connections;
    let router = Arc::new(ProxyRouter::new(config)?);
    let active = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind(&addr).map_err(|e| format!("bind {addr}: {e}"))?;
    eprintln!(
        "aikoql-proxy: listening on http://{addr} ({} shards, max_connections={max_conns})",
        router.config.shards.len()
    );
    for incoming in listener.incoming() {
        match incoming {
            Ok(mut stream) => {
                let prev = active.fetch_add(1, Ordering::AcqRel);
                if prev >= max_conns {
                    active.fetch_sub(1, Ordering::AcqRel);
                    let _ = stream.write_all(&json_error(
                        503,
                        "Service Unavailable",
                        "proxy connection limit reached",
                    ));
                    continue;
                }
                let guard = ConnGuard(active.clone());
                let r = router.clone();
                thread::spawn(move || {
                    let _g = guard;
                    handle_connection(r, stream);
                });
            }
            Err(e) => eprintln!("aikoql-proxy: accept error: {e}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg(shards: Vec<ShardGroup>) -> ProxyConfig {
        ProxyConfig {
            listen_addr: "127.0.0.1:0".into(),
            shards,
            tenant_overrides: BTreeMap::new(),
            max_body_bytes: 1024,
            timeout_ms: 2_000,
            max_retries: 2,
            max_connections: 32,
        }
    }

    fn spawn_mock(handler: impl FnOnce(String) -> String + Send + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let resp = handler(req);
                let _ = s.write_all(resp.as_bytes());
            }
        });
        addr
    }

    fn send_raw(proxy_addr: &str, raw: &str) -> String {
        let mut s = TcpStream::connect(proxy_addr).unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        s.write_all(raw.as_bytes()).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    }

    fn spawn_proxy(router: Arc<ProxyRouter>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        thread::spawn(move || {
            for stream in listener.incoming().take(6).flatten() {
                let r = router.clone();
                thread::spawn(move || handle_connection(r, stream));
            }
        });
        addr
    }

    #[test]
    fn config_rejects_empty_duplicate_and_unknown_override() {
        assert!(test_cfg(vec![]).validate().is_err());
        let dup = vec![
            ShardGroup {
                id: "s0".into(),
                addrs: vec!["127.0.0.1:9001".into()],
            },
            ShardGroup {
                id: "s0".into(),
                addrs: vec!["127.0.0.1:9002".into()],
            },
        ];
        assert!(test_cfg(dup).validate().is_err());
        let mut bad_ovr = test_cfg(vec![ShardGroup {
            id: "s0".into(),
            addrs: vec!["127.0.0.1:9001".into()],
        }]);
        bad_ovr
            .tenant_overrides
            .insert("acme".into(), "missing".into());
        assert!(bad_ovr.validate().is_err());
    }

    #[test]
    fn jump_routing_is_deterministic_and_respects_overrides() {
        let mut cfg = test_cfg(vec![
            ShardGroup {
                id: "s0".into(),
                addrs: vec!["127.0.0.1:9001".into()],
            },
            ShardGroup {
                id: "s1".into(),
                addrs: vec!["127.0.0.1:9002".into()],
            },
        ]);
        cfg.tenant_overrides.insert("vip".into(), "s1".into());
        let router = ProxyRouter::new(cfg).unwrap();
        assert_eq!(
            router.shard_for_tenant("acme"),
            router.shard_for_tenant("acme")
        );
        assert_eq!(router.shard_for_tenant("vip").unwrap(), 1);
        assert!(router.shard_for_tenant("../evil").is_err());
    }

    #[test]
    fn red_team_tenant_extraction_blocks_missing_conflict_and_traversal() {
        assert!(extract_tenant(&[], "/v1/query").is_err());
        assert!(extract_tenant(
            &[("X-Aikoql-Tenant".into(), "alpha".into())],
            "/v1/query?tenant=beta"
        )
        .is_err());
        assert!(extract_tenant(
            &[("X-Aikoql-Tenant".into(), "../admin".into())],
            "/v1/query"
        )
        .is_err());
        assert_eq!(
            extract_tenant(
                &[("X-Aikoql-Tenant".into(), "alpha".into())],
                "/v1/query?tenant=alpha"
            )
            .unwrap(),
            "alpha"
        );
    }

    #[test]
    fn routes_to_owning_shard_and_follows_allowlisted_leader_hint() {
        let leader = spawn_mock(|req| {
            assert!(req.contains("X-Aikoql-Tenant: vip"));
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\n\r\n{\"ok\":\"leader\"}".into()
        });
        let leader_for_follower = leader.clone();
        let follower = spawn_mock(move |_| {
            format!(
                "HTTP/1.1 421 Misdirected\r\nX-Aikoql-Leader: {leader_for_follower}\r\nContent-Length: 10\r\n\r\nNOT_LEADER"
            )
        });
        let mut cfg = test_cfg(vec![ShardGroup {
            id: "s0".into(),
            addrs: vec![follower, leader],
        }]);
        cfg.tenant_overrides.insert("vip".into(), "s0".into());
        let proxy = spawn_proxy(Arc::new(ProxyRouter::new(cfg).unwrap()));

        let resp = send_raw(
            &proxy,
            "GET /livez HTTP/1.1\r\nHost: localhost\r\nX-Aikoql-Tenant: vip\r\nContent-Length: 0\r\n\r\n",
        );
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "got: {resp}");
        assert!(resp.contains("X-Aikoql-Shard: s0"));
        assert!(resp.contains("{\"ok\":\"leader\"}"));
    }

    #[test]
    fn red_team_refuses_unlisted_not_leader_hint_ssrf() {
        let bad_target = spawn_mock(|_| {
            panic!("SSRF: proxy followed unallowlisted leader hint");
        });
        let follower = spawn_mock(move |_| {
            format!(
                "HTTP/1.1 421 Misdirected\r\nX-Aikoql-Leader: {bad_target}\r\nContent-Length: 10\r\n\r\nNOT_LEADER"
            )
        });
        let cfg = test_cfg(vec![ShardGroup {
            id: "s0".into(),
            addrs: vec![follower],
        }]);
        let proxy = spawn_proxy(Arc::new(ProxyRouter::new(cfg).unwrap()));

        let resp = send_raw(
            &proxy,
            "GET /livez HTTP/1.1\r\nHost: localhost\r\nX-Aikoql-Tenant: alpha\r\nContent-Length: 0\r\n\r\n",
        );
        assert!(resp.starts_with("HTTP/1.1 502 Bad Gateway"), "got: {resp}");
        assert!(resp.contains("unallowlisted NOT_LEADER hint"));
    }

    #[test]
    fn red_team_caps_oversized_request_and_response() {
        let big_server = spawn_mock(|_| {
            let body = "x".repeat(4096);
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        });
        let cfg = test_cfg(vec![ShardGroup {
            id: "s0".into(),
            addrs: vec![big_server],
        }]);
        let proxy = spawn_proxy(Arc::new(ProxyRouter::new(cfg).unwrap()));

        let too_big_req = send_raw(
            &proxy,
            "POST /v1/query HTTP/1.1\r\nHost: localhost\r\nX-Aikoql-Tenant: alpha\r\nContent-Length: 2048\r\n\r\n",
        );
        assert!(
            too_big_req.starts_with("HTTP/1.1 413 Payload Too Large"),
            "got: {too_big_req}"
        );

        let too_big_resp = send_raw(
            &proxy,
            "GET /livez HTTP/1.1\r\nHost: localhost\r\nX-Aikoql-Tenant: alpha\r\nContent-Length: 0\r\n\r\n",
        );
        assert!(
            too_big_resp.starts_with("HTTP/1.1 502 Bad Gateway"),
            "got: {too_big_resp}"
        );
    }

    #[test]
    fn red_team_blocks_smuggling_conflicting_cl_and_request_te() {
        let cfg = test_cfg(vec![ShardGroup {
            id: "s0".into(),
            addrs: vec!["127.0.0.1:9001".into()],
        }]);
        let proxy = spawn_proxy(Arc::new(ProxyRouter::new(cfg).unwrap()));

        // Bare LF inside header value must be rejected.
        let bare_lf = send_raw(
            &proxy,
            "GET /livez HTTP/1.1\r\nHost: localhost\r\nX-Aikoql-Tenant: alpha\r\nX-Foo: a\nX-Aikoql-Tenant: beta\r\n\r\n",
        );
        assert!(
            bare_lf.starts_with("HTTP/1.1 400 Bad Request"),
            "got: {bare_lf}"
        );

        // Conflicting duplicate Content-Length must be rejected.
        let dup_cl = send_raw(
            &proxy,
            "POST /v1/query HTTP/1.1\r\nHost: localhost\r\nX-Aikoql-Tenant: alpha\r\nContent-Length: 2\r\nContent-Length: 4\r\n\r\nhi",
        );
        assert!(
            dup_cl.starts_with("HTTP/1.1 400 Bad Request"),
            "got: {dup_cl}"
        );

        // Transfer-Encoding on requests must be refused with 501.
        let te_req = send_raw(
            &proxy,
            "POST /v1/query HTTP/1.1\r\nHost: localhost\r\nX-Aikoql-Tenant: alpha\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        );
        assert!(
            te_req.starts_with("HTTP/1.1 501 Not Implemented"),
            "got: {te_req}"
        );
    }

    #[test]
    fn decodes_chunked_upstream_response_and_handles_structured_not_leader() {
        let chunked_srv = spawn_mock(|_| {
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nX-Aikoql-Leader: ignored-on-200\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n".into()
        });
        let cfg = test_cfg(vec![ShardGroup {
            id: "s0".into(),
            addrs: vec![chunked_srv],
        }]);
        let proxy = spawn_proxy(Arc::new(ProxyRouter::new(cfg).unwrap()));
        let resp = send_raw(
            &proxy,
            "GET /livez HTTP/1.1\r\nHost: localhost\r\nX-Aikoql-Tenant: alpha\r\n\r\n",
        );
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "got: {resp}");
        assert!(resp.contains("Content-Length: 11"), "got: {resp}");
        assert!(resp.ends_with("\r\n\r\nhello world"), "got: {resp}");

        let nested_resp = HttpResponse {
            status: 503,
            reason: "Service Unavailable".into(),
            headers: vec![],
            body: br#"{"error":{"code":"NOT_LEADER","leader":"127.0.0.1:9002"}}"#.to_vec(),
        };
        assert!(is_not_leader(&nested_resp));
        assert_eq!(
            extract_leader_hint(&nested_resp).as_deref(),
            Some("127.0.0.1:9002")
        );

        let false_pos = HttpResponse {
            status: 409,
            reason: "Conflict".into(),
            headers: vec![],
            body: br#"{"error":"NOT_LEADER record conflict","hint":"retry"}"#.to_vec(),
        };
        assert!(!is_not_leader(&false_pos));
    }

    #[test]
    fn config_and_tenant_edge_cases() {
        assert!(!valid_tenant("aikoql:catalog"));
        assert!(extract_tenant(
            &[("X-Aikoql-Tenant".into(), "alpha".into())],
            "/v1/query?%74enant=beta"
        )
        .is_err());
        let dup_addr = test_cfg(vec![ShardGroup {
            id: "s0".into(),
            addrs: vec!["127.0.0.1:9001".into(), "127.0.0.1:9001".into()],
        }]);
        assert!(dup_addr.validate().is_err());
    }
}
