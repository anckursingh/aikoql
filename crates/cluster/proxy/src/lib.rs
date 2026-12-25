//! Tenant-routed cluster proxy for AIKOQL (Option A).
//!
//! Routes each tenant deterministically to one owning HA replica group using
//! [`aikoql_storage_v2::shard::ShardRouter`] (jump consistent hashing over
//! FNV-1a 64-bit), with optional explicit `tenant_overrides` for pinned
//! enterprise tenants. Transactions, joins, `AS_OF` snapshots, vector/BM25
//! indexes, and audit chains remain strictly local to each tenant's shard.
//!
//! Security posture:
//! - Fail-closed tenant extraction: missing, malformed, or disagreeing
//!   `X-Aikoql-Tenant` / `?tenant=` values are rejected with `400 Bad Request`.
//! - Allowlisted `NOT_LEADER` failover: a leader hint (`X-Aikoql-Leader` or JSON
//!   `leader`/`hint`) is followed **only** if it appears in that shard's
//!   configured `addrs` list (prevents SSRF).
//! - Bounded request and response sizes, per-hop timeouts, no redirect following.

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::Duration;

use aikoql_storage_v2::shard::ShardRouter;
use serde::{Deserialize, Serialize};

pub const DEFAULT_MAX_BODY_BYTES: usize = 8 << 20;
pub const DEFAULT_TIMEOUT_MS: u64 = 15_000;
pub const DEFAULT_MAX_RETRIES: usize = 2;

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

impl ProxyConfig {
    pub fn from_toml(raw: &str) -> Result<Self, String> {
        let cfg: Self = toml::from_str(raw).map_err(|e| format!("invalid proxy TOML: {e}"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.listen_addr.trim().is_empty() {
            return Err("listen_addr must not be empty".into());
        }
        if self.shards.is_empty() {
            return Err("at least one shard group is required".into());
        }
        if self.shards.len() > usize::from(u16::MAX) {
            return Err("too many shard groups".into());
        }
        if self.max_body_bytes == 0 || self.timeout_ms == 0 {
            return Err("max_body_bytes and timeout_ms must be > 0".into());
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
            for addr in &s.addrs {
                if !valid_host_port(addr) {
                    return Err(format!("shard {} has invalid addr: {:?}", s.id, addr));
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
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

fn valid_host_port(addr: &str) -> bool {
    !addr.is_empty()
        && !addr.contains("://")
        && !addr.contains('/')
        && !addr.contains('@')
        && !addr.chars().any(|c| c.is_whitespace() || c.is_control())
        && addr
            .rsplit_once(':')
            .is_some_and(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok_and(|port| port > 0))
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

    let mut from_query: Option<&str> = None;
    if let Some((_, q)) = target.split_once('?') {
        for pair in q.split('&') {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            if k.eq_ignore_ascii_case("tenant") {
                if from_query.is_some() {
                    return Err("duplicate tenant query parameter");
                }
                from_query = Some(v.trim());
            }
        }
    }

    let chosen = match (from_hdr, from_query) {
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
) -> Result<HttpRequest, (u16, String)> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if buf.len() > 65_536 {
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
    let mut parts = req_line.split_whitespace();
    let method = parts
        .next()
        .ok_or((400, "missing method".into()))?
        .to_string();
    let target = parts
        .next()
        .ok_or((400, "missing target".into()))?
        .to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_string();
            let val = v.trim().to_string();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val
                    .parse::<usize>()
                    .map_err(|_| (400, "invalid Content-Length".into()))?;
                if content_length > max_body {
                    return Err((413, "request body exceeds proxy limit".into()));
                }
            }
            headers.push((key, val));
        }
    }
    let mut body = buf[header_end + 4..].to_vec();
    if body.len() > content_length && content_length == 0 {
        body.clear();
    }
    while body.len() < content_length {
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
        method,
        target,
        headers,
        body,
    })
}

fn forward_once(
    addr: &str,
    req: &HttpRequest,
    timeout: Duration,
    max_body: usize,
) -> Result<HttpResponse, String> {
    let sock = addr
        .to_socket_addrs()
        .map_err(|e| format!("resolve {addr}: {e}"))?
        .next()
        .ok_or_else(|| format!("no address for {addr}"))?;
    let mut upstream =
        TcpStream::connect_timeout(&sock, timeout).map_err(|e| format!("connect {addr}: {e}"))?;
    let _ = upstream.set_read_timeout(Some(timeout));
    let _ = upstream.set_write_timeout(Some(timeout));

    let mut out = format!(
        "{} {} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n",
        req.method, req.target
    );
    for (k, v) in &req.headers {
        if k.eq_ignore_ascii_case("host")
            || k.eq_ignore_ascii_case("connection")
            || k.eq_ignore_ascii_case("content-length")
        {
            continue;
        }
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str(&format!("Content-Length: {}\r\n\r\n", req.body.len()));
    upstream
        .write_all(out.as_bytes())
        .and_then(|_| upstream.write_all(&req.body))
        .map_err(|e| format!("write {addr}: {e}"))?;

    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = upstream
            .read(&mut chunk)
            .map_err(|e| format!("read {addr}: {e}"))?;
        if n == 0 {
            break;
        }
        if raw.len() + n > max_body + 65_536 {
            return Err("upstream response exceeds proxy limit".into());
        }
        raw.extend_from_slice(&chunk[..n]);
    }
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| format!("malformed response from {addr}"))?;
    let head = std::str::from_utf8(&raw[..header_end])
        .map_err(|_| format!("non-UTF-8 response headers from {addr}"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut sp = status_line.splitn(3, ' ');
    let _proto = sp.next();
    let status: u16 = sp
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("invalid status line from {addr}"))?;
    let reason = sp.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let body = raw[header_end + 4..].to_vec();
    if body.len() > max_body {
        return Err("upstream response body exceeds proxy limit".into());
    }
    Ok(HttpResponse {
        status,
        reason,
        headers,
        body,
    })
}

fn extract_leader_hint(resp: &HttpResponse) -> Option<String> {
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
    if resp.status == 409 || resp.status == 421 || resp.status == 503 {
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&resp.body) {
            if let Some(h) = v
                .get("leader")
                .or_else(|| v.get("hint"))
                .and_then(|x| x.as_str())
            {
                return Some(h.trim().to_string());
            }
        }
    }
    None
}

fn is_not_leader(resp: &HttpResponse) -> bool {
    resp.headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("x-aikoql-leader"))
        || (matches!(resp.status, 409 | 421 | 503)
            && resp
                .body
                .windows("NOT_LEADER".len())
                .any(|w| w == b"NOT_LEADER"))
}

pub fn handle_connection(router: Arc<ProxyRouter>, mut stream: TcpStream) {
    let timeout = Duration::from_millis(router.config.timeout_ms);
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let req = match read_http_request(&mut stream, router.config.max_body_bytes) {
        Ok(r) => r,
        Err((code, msg)) => {
            let reason = match code {
                413 => "Payload Too Large",
                431 => "Request Header Fields Too Large",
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
    let max_attempts = router.config.max_retries + 1;

    let mut last_err = "no upstream available".to_string();
    while attempts < max_attempts {
        let Some(addr) = queue.iter().find(|a| !tried.contains(*a)).cloned() else {
            break;
        };
        tried.insert(addr.clone());
        attempts += 1;

        match forward_once(&addr, &req, timeout, router.config.max_body_bytes) {
            Ok(resp) => {
                if is_not_leader(&resp) {
                    if let Some(hint) = extract_leader_hint(&resp) {
                        if router.remember_leader(shard_idx, &hint) && !tried.contains(&hint) {
                            queue.insert(0, hint);
                            continue;
                        }
                    }
                    // Reject unallowlisted leader hints fail-closed by returning 502.
                    if extract_leader_hint(&resp).is_some() {
                        let _ = stream.write_all(&json_error(
                            502,
                            "Bad Gateway",
                            "refused unallowlisted NOT_LEADER hint",
                        ));
                        return;
                    }
                }
                let mut out = format!(
                    "HTTP/1.1 {} {}\r\nX-Aikoql-Shard: {shard_id}\r\n",
                    resp.status, resp.reason
                );
                for (k, v) in &resp.headers {
                    if k.eq_ignore_ascii_case("connection")
                        || k.eq_ignore_ascii_case("content-length")
                        || k.eq_ignore_ascii_case("transfer-encoding")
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
            Err(e) => {
                if e.contains("exceeds proxy limit") {
                    let _ = stream.write_all(&json_error(502, "Bad Gateway", &e));
                    return;
                }
                last_err = e;
            }
        }
    }

    let _ = stream.write_all(&json_error(
        503,
        "Service Unavailable",
        &format!("shard {shard_id} unreachable: {last_err}"),
    ));
}

pub fn serve(config: ProxyConfig) -> Result<(), String> {
    let addr = config.listen_addr.clone();
    let router = Arc::new(ProxyRouter::new(config)?);
    let listener = TcpListener::bind(&addr).map_err(|e| format!("bind {addr}: {e}"))?;
    eprintln!(
        "aikoql-proxy: listening on http://{addr} ({} shards)",
        router.config.shards.len()
    );
    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                let r = router.clone();
                thread::spawn(move || handle_connection(r, stream));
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
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 14\r\n\r\n{\"ok\":\"leader\"}".into()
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
}
