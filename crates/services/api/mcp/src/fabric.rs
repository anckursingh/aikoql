//! The same-origin mount for a fabric control plane (ADR-0008 in the fabric repository).
//!
//! Studio's CSP is `connect-src 'self'`, and that is deliberate: browser code cannot call another
//! origin. So the browser calls `/fabric/...` and this module relays a *fixed, allowlisted* set of
//! paths to the fabric service named by `AIKOQL_FABRIC_URL`.
//!
//! Security posture:
//! - the upstream host comes from the process environment, never from the request;
//! - only the paths in [`allowed`] are relayed, and every dataset segment is validated;
//! - the Studio cookie is **never** forwarded; a signed per-user assertion is derived from
//!   `AIKOQL_FABRIC_TOKEN`;
//! - responses are capped, and timeouts are short.
//!
//! Without `AIKOQL_FABRIC_URL` the mount answers 503 with an actionable message instead of 404, so
//! the Fabric panel can explain how to configure it.

use std::collections::HashMap;
use std::io::Read;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use serde_json::json;
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

const MAX_BODY: usize = 8 << 20; // 8 MiB: a preview or a bounded query result, not a dump.
const MAX_IN_FLIGHT: usize = 8; // preserve HTTP workers for Studio, health and REST
const MAX_PER_TENANT: usize = 2;
static IN_FLIGHT: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();

fn flights() -> &'static Mutex<HashMap<String, usize>> {
    IN_FLIGHT.get_or_init(|| Mutex::new(HashMap::new()))
}
struct FabricPermit(String);
impl FabricPermit {
    fn acquire(tenant: &str) -> Option<Self> {
        let mut counts = flights().lock().ok()?;
        if counts.values().sum::<usize>() >= MAX_IN_FLIGHT
            || counts.get(tenant).copied().unwrap_or(0) >= MAX_PER_TENANT
        {
            return None;
        }
        *counts.entry(tenant.to_owned()).or_default() += 1;
        Some(Self(tenant.to_owned()))
    }
}
impl Drop for FabricPermit {
    fn drop(&mut self) {
        if let Ok(mut counts) = flights().lock() {
            if let Some(n) = counts.get_mut(&self.0) {
                *n -= 1;
                if *n == 0 {
                    counts.remove(&self.0);
                }
            }
        }
    }
}

/// The configured fabric base URL, without a trailing slash.
pub(crate) fn base_url() -> Option<String> {
    let raw = std::env::var("AIKOQL_FABRIC_URL").ok()?;
    validated_base_url(&raw)
}

fn validated_base_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = url::Url::parse(trimmed).ok()?;
    let host = parsed.host_str()?;
    let local = host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if !matches!(parsed.scheme(), "http" | "https")
        || (parsed.scheme() == "http" && !local)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    Some(trimmed.to_owned())
}

/// The bridge secret: the same value as the fabric's `FABRIC_TOKEN_SPEC` token. Studio uses it to
/// sign a per-user statement; it is never sent to the browser and never sent raw to the fabric.
pub(crate) fn bridge_secret() -> Option<String> {
    let raw = std::env::var("AIKOQL_FABRIC_TOKEN").ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

/// Bind the asserted organisation to the live Studio entitlement. A deployment default is
/// available only for community/config-file logins, which have no enterprise tenant directory.
pub(crate) fn select_org(
    requested: Option<&str>,
    admin: bool,
    grants: &[String],
    community_default: Option<&str>,
) -> Result<String, &'static str> {
    if let Some(t) = requested {
        if !crate::users::valid_tenant(t) {
            return Err("invalid tenant");
        }
        if admin
            || grants.iter().any(|g| g == t)
            || (grants.is_empty() && community_default == Some(t))
        {
            return Ok(t.to_owned());
        }
        return Err("tenant is not assigned to this user");
    }
    if !admin {
        match grants {
            [only] => return Ok(only.clone()),
            [_, _, ..] => return Err("select a tenant"),
            [] if community_default.is_none() => return Err("tenant is not assigned to this user"),
            [] => {}
        }
    }
    let org = community_default.unwrap_or("local");
    if !crate::users::valid_tenant(org) {
        return Err("invalid tenant");
    }
    Ok(org.to_owned())
}

/// Build the short-lived assertion the fabric verifies:
///
/// `base64url({"v":1,"aud":"fabric","sub":…,"org":…,"roles":[…],"iat":…,"exp":…}) "." base64url(hmac)`
///
/// The HMAC key is domain-separated from the bearer token, and the signature covers the exact
/// payload segment, so the two implementations never need to agree on JSON key order.
pub(crate) fn bridge_assertion(
    secret: &str,
    subject: &str,
    org: &str,
    roles: &[String],
    issued_at: u64,
    ttl_secs: u64,
) -> Result<String, String> {
    let payload = json!({
        "v": 1,
        "aud": "fabric",
        "sub": subject,
        "org": org,
        "roles": roles,
        "iat": issued_at,
        "exp": issued_at.saturating_add(ttl_secs),
    })
    .to_string();
    let segment = URL_SAFE_NO_PAD.encode(payload.as_bytes());
    let mut mac = HmacSha256::new_from_slice(format!("fabric-bridge-v1:{secret}").as_bytes())
        .map_err(|_| "bridge secret is not a usable HMAC key".to_string())?;
    mac.update(segment.as_bytes());
    let signature = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    Ok(format!("{segment}.{signature}"))
}

/// A single path segment we are willing to append to the upstream URL.
fn safe_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Resource/product/certification IDs may contain single dots (e.g. `dp.audit`, `ndg.registry`),
/// never leading/trailing dots or `..`.
fn safe_resource_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('.')
        && !s.ends_with('.')
        && !s.contains("..")
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

/// Positive canonical integer version segment (no leading zero, minus, or alpha).
fn safe_version(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 12
        && !s.starts_with('0')
        && s.chars().all(|c| c.is_ascii_digit())
        && s.parse::<u64>().is_ok_and(|n| n > 0)
}

/// The allowlist. `route` is the normalised path (no query string).
///
/// Plugin-host HMAC ingestion routes (`POST v1/insights/runs`, `POST v1/insights/check-results`,
/// `POST v1/insights/findings`) are intentionally excluded: they are server-to-server endpoints.
pub(crate) fn allowed(method: &str, route: &str) -> bool {
    let Some(rest) = route.strip_prefix("/fabric/") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('/').collect();
    match (method, parts.as_slice()) {
        (
            "GET",
            ["healthz"]
            | ["v1", "catalog"]
            | ["v1", "audit"]
            | ["v1", "sources"]
            | ["v1", "capabilities"]
            | ["v1", "gaps"]
            | ["v1", "aikoql", "schema"]
            | ["v1", "fabric", "overview"]
            | ["v1", "data-products"]
            | ["v1", "insights", "check-results"]
            | ["v1", "insights", "findings"]
            | ["v1", "plugins"],
        ) => true,
        (
            "POST",
            ["v1", "query"]
            | ["v1", "query", "stream"]
            | ["v1", "data-products"]
            | ["v1", "plugins", "run"],
        ) => true,
        ("GET", ["v1", "schemas", id]) => safe_segment(id),
        ("GET", ["v1", "sources", id]) | ("GET", ["v1", "sources", id, "rows", "stream"]) => {
            safe_segment(id)
        }
        // Data products, versions, manifests, certifications (PR #4 control plane).
        ("GET", ["v1", "data-products", id])
        | ("GET" | "POST", ["v1", "data-products", id, "versions"]) => safe_resource_segment(id),
        ("GET", ["v1", "data-products", id, "versions", ver])
        | ("GET", ["v1", "data-products", id, "versions", ver, "manifest"])
        | ("GET" | "POST", ["v1", "data-products", id, "versions", ver, "certifications"]) => {
            safe_resource_segment(id) && safe_version(ver)
        }
        ("GET", ["v1", "certifications", id])
        | ("POST", ["v1", "certifications", id, "revoke"]) => safe_resource_segment(id),
        // Layer registry versions & manifests (read-only from browser).
        ("GET", ["v1", "registry", "resources", id, "versions"]) => safe_resource_segment(id),
        ("GET", ["v1", "registry", "resources", id, "versions", ver])
        | ("GET", ["v1", "registry", "resources", id, "versions", ver, "manifest"]) => {
            safe_resource_segment(id) && safe_version(ver)
        }
        _ => false,
    }
}

/// Turn `/fabric/<rest>?<query>` into `<base>/<rest>?<query>`.
///
/// Returns None for anything that could escape the fixed prefix: `..`, doubled slashes,
/// backslashes or control characters.
pub(crate) fn target(base: &str, path: &str) -> Option<String> {
    let rest = path.strip_prefix("/fabric")?;
    if !rest.starts_with('/') || rest.starts_with("//") {
        return None;
    }
    if rest.contains("..") || rest.contains('\\') || rest.chars().any(|c| c.is_control()) {
        return None;
    }
    if rest.split_once('?').is_some_and(|(_, query)| {
        query.split('&').any(|pair| {
            let key = pair.split_once('=').map_or(pair, |(key, _)| key);
            crate::http::url_decode(key).eq_ignore_ascii_case("token")
        })
    }) {
        return None;
    }
    Some(format!("{base}{rest}"))
}

/// Map an upstream status to the `&'static str` the HTTP writer needs.
fn status_line(code: u16) -> &'static str {
    match code {
        200 => "200 OK",
        201 => "201 Created",
        202 => "202 Accepted",
        204 => "204 No Content",
        304 => "304 Not Modified",
        400 => "400 Bad Request",
        401 => "401 Unauthorized",
        403 => "403 Forbidden",
        404 => "404 Not Found",
        405 => "405 Method Not Allowed",
        408 => "408 Request Timeout",
        409 => "409 Conflict",
        412 => "412 Precondition Failed",
        413 => "413 Payload Too Large",
        415 => "415 Unsupported Media Type",
        422 => "422 Unprocessable Entity",
        429 => "429 Too Many Requests",
        500 => "500 Internal Server Error",
        502 => "502 Bad Gateway",
        503 => "503 Service Unavailable",
        504 => "504 Gateway Timeout",
        _ => "502 Bad Gateway",
    }
}

fn content_type(upstream: Option<&str>) -> &'static str {
    match upstream.unwrap_or("") {
        ct if ct.starts_with("application/x-ndjson") => "application/x-ndjson",
        ct if ct.starts_with("application/json") => "application/json",
        _ => "text/plain; charset=utf-8",
    }
}

fn error_reply(status: &'static str, message: &str, detail: &str) -> crate::mcp_http::Reply {
    (
        status,
        Vec::new(),
        "application/json",
        json!({"error": message, "detail": detail}).to_string(),
    )
}

/// Relay one request. The caller has already authenticated the Studio session, and that session is
/// asserted to the fabric as *this user*: the mount never speaks as a shared service identity, so
/// the same login works for both products.
pub(crate) fn route(
    method: &str,
    route: &str,
    path: &str,
    body: &str,
    subject: &crate::Subject,
) -> crate::mcp_http::Reply {
    if !allowed(method, route) {
        return error_reply(
            "404 Not Found",
            "path is not mounted",
            "the Studio fabric mount relays only the paths the Fabric panel uses",
        );
    }
    let Some(base) = base_url() else {
        return error_reply(
            "503 Service Unavailable",
            "fabric is not configured",
            "set AIKOQL_FABRIC_URL to the fabric service (for example http://127.0.0.1:8088) and \
             restart Studio",
        );
    };
    let Some(secret) = bridge_secret() else {
        return error_reply(
            "503 Service Unavailable",
            "fabric bridge is not configured",
            "set AIKOQL_FABRIC_TOKEN to the same value as the fabric's FABRIC_TOKEN_SPEC token; \
             Studio signs a short-lived statement of the signed-in user with it",
        );
    };
    let Some(_permit) = FabricPermit::acquire(subject.tenant.as_deref().unwrap_or("local")) else {
        return error_reply(
            "429 Too Many Requests",
            "fabric relay busy",
            "retry after an in-flight request completes",
        );
    };
    route_configured(method, route, path, body, subject, &base, &secret)
}

fn query_tenant_conflicts(path: &str, org: &str) -> bool {
    let Some((_, query)) = path.split_once('?') else {
        return false;
    };
    query.split('&').any(|pair| {
        let Some((key, val)) = pair.split_once('=') else {
            return false;
        };
        crate::http::url_decode(key).eq_ignore_ascii_case("tenant")
            && crate::http::url_decode(val) != org
    })
}

fn route_configured(
    method: &str,
    route: &str,
    path: &str,
    body: &str,
    subject: &crate::Subject,
    base: &str,
    secret: &str,
) -> crate::mcp_http::Reply {
    if !allowed(method, route) {
        return error_reply(
            "404 Not Found",
            "path is not mounted",
            "the Studio fabric mount relays only the paths the Fabric panel uses",
        );
    }
    let Some(url) = target(base, path) else {
        return error_reply("400 Bad Request", "invalid fabric path", "");
    };

    let org = subject.tenant.as_deref().unwrap_or("local");
    if query_tenant_conflicts(path, org) {
        return error_reply(
            "400 Bad Request",
            "tenant query parameter conflicts with authenticated tenant",
            "use the X-Aikoql-Tenant header to select a tenant",
        );
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let assertion = match bridge_assertion(secret, &subject.name, org, &subject.roles, now, 60) {
        Ok(a) => a,
        Err(e) => {
            return error_reply(
                "500 Internal Server Error",
                "fabric assertion could not be signed",
                &e,
            );
        }
    };

    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(2))
        .timeout(Duration::from_secs(20))
        .build();
    let req = agent
        .request(method, &url)
        .set("Accept", "application/json, application/x-ndjson")
        .set("X-Fabric-Assertion", &assertion);
    let sent = if method == "POST" {
        req.set("Content-Type", "application/json")
            .send_string(body)
    } else {
        req.call()
    };

    let resp = match sent {
        Ok(r) => r,
        // The fabric's own error body is useful (code, rule, reasons); relay it, do not replace it.
        Err(ureq::Error::Status(_, r)) => r,
        Err(ureq::Error::Transport(t)) => {
            return error_reply("502 Bad Gateway", "fabric is unreachable", &format!("{t}"));
        }
    };
    if (300..400).contains(&resp.status()) {
        return error_reply(
            "502 Bad Gateway",
            "fabric redirect refused",
            "the configured fabric endpoint returned a redirect",
        );
    }

    let status = status_line(resp.status());
    let ct = content_type(resp.header("Content-Type"));
    let mut buf = Vec::new();
    let read = resp
        .into_reader()
        .take((MAX_BODY + 1) as u64)
        .read_to_end(&mut buf);
    match read {
        Ok(_) if buf.len() > MAX_BODY => error_reply(
            "502 Bad Gateway",
            "fabric response is too large",
            "the fabric response exceeded the Studio mount's 8 MiB cap",
        ),
        Ok(_) => (
            status,
            vec![("X-Aikoql-Fabric-Upstream", "1".to_string())],
            ct,
            String::from_utf8_lossy(&buf).into_owned(),
        ),
        Err(e) => error_reply(
            "502 Bad Gateway",
            "fabric response could not be read",
            &format!("{e}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_admits_the_panel_paths_and_nothing_else() {
        for (m, p) in [
            ("GET", "/fabric/healthz"),
            ("GET", "/fabric/v1/catalog"),
            ("GET", "/fabric/v1/audit"),
            ("GET", "/fabric/v1/sources"),
            ("GET", "/fabric/v1/schemas/LGD_DISTRICTS"),
            ("GET", "/fabric/v1/sources/LGD_DISTRICTS"),
            ("GET", "/fabric/v1/sources/LGD_DISTRICTS/rows/stream"),
            ("POST", "/fabric/v1/query"),
            ("POST", "/fabric/v1/query/stream"),
        ] {
            assert!(allowed(m, p), "{m} {p} should be relayed");
        }
        for (m, p) in [
            ("GET", "/fabric/v1/query"),
            ("DELETE", "/fabric/v1/query"),
            ("POST", "/fabric/v1/catalog"),
            ("GET", "/fabric/v1/schemas/.."),
            ("GET", "/fabric/v1/schemas/a/b"),
            ("GET", "/fabric/v1/sources/a/rows"),
            ("GET", "/v1/catalog"),
            ("GET", "/fabric/"),
        ] {
            assert!(!allowed(m, p), "{m} {p} must not be relayed");
        }
    }

    #[test]
    fn query_tokens_never_reach_the_fabric_upstream() {
        assert!(target("http://localhost:9000", "/fabric/v1/catalog?token=stolen").is_none());
        assert!(target("http://localhost:9000", "/fabric/v1/catalog?%74oken=stolen").is_none());
    }

    #[test]
    fn configured_fabric_url_refuses_embedded_credentials_and_query() {
        assert_eq!(
            validated_base_url("http://localhost:9000"),
            Some("http://localhost:9000".into())
        );
        for raw in [
            "http://user:pass@localhost:9000",
            "http://localhost:9000?token=x",
            "http://localhost:9000/#fragment",
            "file:///tmp/fabric",
            "http://example.org:9000",
        ] {
            assert!(validated_base_url(raw).is_none(), "{raw}");
        }
        assert_eq!(
            validated_base_url("https://example.org:9000"),
            Some("https://example.org:9000".into())
        );
    }

    #[test]
    fn one_tenant_cannot_fill_the_fabric_relay_capacity() {
        let a1 = FabricPermit::acquire("capacity-a").unwrap();
        let a2 = FabricPermit::acquire("capacity-a").unwrap();
        assert!(FabricPermit::acquire("capacity-a").is_none());
        let b = FabricPermit::acquire("capacity-b").expect("another tenant retains admission");
        drop(a1);
        assert!(FabricPermit::acquire("capacity-a").is_some());
        drop(a2);
        drop(b);
    }

    #[test]
    fn tenant_binding_requires_a_grant_and_an_unambiguous_selection() {
        assert_eq!(
            select_org(Some("alpha"), false, &["alpha".into(), "beta".into()], None),
            Ok("alpha".into())
        );
        assert!(select_org(Some("beta"), false, &["alpha".into()], None).is_err());
        assert!(select_org(None, false, &["alpha".into(), "beta".into()], None).is_err());
        assert_eq!(
            select_org(None, false, &["alpha".into()], None),
            Ok("alpha".into())
        );
        assert_eq!(select_org(Some("beta"), true, &[], None), Ok("beta".into()));
        assert!(select_org(Some("aikoql:catalog"), true, &[], None).is_err());
    }

    #[test]
    fn relay_sends_only_a_signed_identity_and_refuses_a_redirect() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        let destination = TcpListener::bind("127.0.0.1:0").unwrap();
        destination.set_nonblocking(true).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let location = format!("http://{}/stolen", destination.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            let wire = String::from_utf8_lossy(&buf[..n]);
            let lower = wire.to_ascii_lowercase();
            assert!(lower.contains("x-fabric-assertion:"));
            assert!(!lower.contains("cookie:"));
            assert!(!lower.contains("authorization:"));
            let assertion = wire
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("x-fabric-assertion")
                        .then_some(value.trim())
                })
                .unwrap();
            let payload = assertion.split_once('.').unwrap().0;
            let claims: serde_json::Value =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
            assert_eq!(claims["sub"], "priya");
            assert_eq!(claims["org"], "alpha");
            let response =
                format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n");
            stream.write_all(response.as_bytes()).unwrap();
        });
        let subject =
            crate::Subject::scoped("priya".into(), vec!["analyst".into()], Some("alpha".into()));
        let reply = route_configured(
            "GET",
            "/fabric/v1/catalog",
            "/fabric/v1/catalog",
            "",
            &subject,
            &base,
            "bridge-secret",
        );
        server.join().unwrap();
        assert_eq!(reply.0, "502 Bad Gateway");
        assert!(
            destination.accept().is_err(),
            "redirect leaked assertion to another origin"
        );
    }

    #[test]
    fn relay_caps_an_upstream_response_before_returning_it() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = [0u8; 1024];
            assert!(stream.read(&mut request).unwrap() > 0);
            let payload = vec![b'x'; MAX_BODY + 1];
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                payload.len()
            );
            stream.write_all(header.as_bytes()).unwrap();
            stream.write_all(&payload).unwrap();
        });
        let subject =
            crate::Subject::scoped("priya".into(), vec!["analyst".into()], Some("alpha".into()));
        let reply = route_configured(
            "GET",
            "/fabric/v1/catalog",
            "/fabric/v1/catalog",
            "",
            &subject,
            &base,
            "bridge-secret",
        );
        server.join().unwrap();
        assert_eq!(reply.0, "502 Bad Gateway");
        assert!(reply.3.contains("too large"));
        assert!(!reply.3.contains(&"x".repeat(1024)));
    }

    #[test]
    fn target_keeps_the_query_and_refuses_escapes() {
        let base = "http://127.0.0.1:8088";
        assert_eq!(
            target(base, "/fabric/v1/audit?limit=5&actor=svc").as_deref(),
            Some("http://127.0.0.1:8088/v1/audit?limit=5&actor=svc")
        );
        assert_eq!(
            target(base, "/fabric/healthz").as_deref(),
            Some("http://127.0.0.1:8088/healthz")
        );
        for bad in [
            "/fabric/../etc/passwd",
            "/fabric//evil",
            "/fabric\\evil",
            "/fabric",
            "/other",
        ] {
            assert!(target(base, bad).is_none(), "{bad} must be refused");
        }
    }

    #[test]
    fn status_and_content_type_are_static_and_bounded() {
        assert_eq!(status_line(403), "403 Forbidden");
        assert_eq!(status_line(418), "502 Bad Gateway");
        assert_eq!(
            content_type(Some("application/x-ndjson")),
            "application/x-ndjson"
        );
        assert_eq!(
            content_type(Some("application/json; charset=utf-8")),
            "application/json"
        );
        assert_eq!(content_type(Some("text/html")), "text/plain; charset=utf-8");
    }

    #[test]
    fn the_assertion_carries_the_studio_user_and_is_signed() {
        let roles = vec!["admin".to_string(), "viewer".to_string()];
        let assertion =
            bridge_assertion("s3cret", "priya", "local", &roles, 1_700_000_000, 60).unwrap();
        let (segment, signature) = assertion.split_once('.').expect("payload.signature");

        let raw = URL_SAFE_NO_PAD.decode(segment).expect("payload base64url");
        let v: serde_json::Value = serde_json::from_slice(&raw).expect("payload json");
        assert_eq!(v["v"].as_i64(), Some(1));
        assert_eq!(v["aud"].as_str(), Some("fabric"));
        assert_eq!(v["sub"].as_str(), Some("priya"));
        assert_eq!(v["org"].as_str(), Some("local"));
        assert_eq!(v["iat"].as_i64(), Some(1_700_000_000));
        assert_eq!(v["exp"].as_i64(), Some(1_700_000_060));
        assert_eq!(v["roles"][0].as_str(), Some("admin"));
        assert_eq!(v["roles"][1].as_str(), Some("viewer"));

        let mut mac = HmacSha256::new_from_slice(b"fabric-bridge-v1:s3cret").unwrap();
        mac.update(segment.as_bytes());
        assert_eq!(
            URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()),
            signature,
            "the signature must cover the exact payload segment"
        );

        // A different secret produces a different signature: the fabric would refuse it.
        let other = bridge_assertion(
            "not-the-secret",
            "priya",
            "local",
            &roles,
            1_700_000_000,
            60,
        )
        .unwrap();
        assert_ne!(assertion, other);
    }

    #[test]
    fn the_bridge_secret_is_never_sent_raw() {
        // The mount sends X-Fabric-Assertion and no Authorization header; this is the property the
        // fabric relies on to treat the Studio user, not a service, as the caller.
        let src = include_str!("fabric.rs");
        assert!(src.contains("X-Fabric-Assertion"));
        assert!(!src.contains("format!(\"Bearer"));
    }

    #[test]
    fn red_team_control_plane_allowlist_accepts_valid_and_blocks_attacks() {
        for (method, route) in [
            ("GET", "/fabric/v1/fabric/overview"),
            ("GET", "/fabric/v1/data-products"),
            ("POST", "/fabric/v1/data-products"),
            ("GET", "/fabric/v1/data-products/dp.nyc360"),
            ("GET", "/fabric/v1/data-products/dp.nyc360/versions"),
            ("POST", "/fabric/v1/data-products/dp.nyc360/versions"),
            ("GET", "/fabric/v1/data-products/dp.nyc360/versions/1"),
            (
                "GET",
                "/fabric/v1/data-products/dp.nyc360/versions/1/manifest",
            ),
            (
                "GET",
                "/fabric/v1/data-products/dp.nyc360/versions/1/certifications",
            ),
            (
                "POST",
                "/fabric/v1/data-products/dp.nyc360/versions/1/certifications",
            ),
            ("GET", "/fabric/v1/certifications/cert-1"),
            ("POST", "/fabric/v1/certifications/cert-1/revoke"),
            ("GET", "/fabric/v1/registry/resources/ndg.registry/versions"),
            (
                "GET",
                "/fabric/v1/registry/resources/ndg.registry/versions/2/manifest",
            ),
            ("GET", "/fabric/v1/insights/check-results"),
            ("GET", "/fabric/v1/insights/findings"),
        ] {
            assert!(allowed(method, route), "expected allow: {method} {route}");
        }

        // Red-team attack matrix: plugin-host HMAC routes, path traversal, method confusion,
        // leading/trailing dots, dot-dot, invalid version strings, and extra segments.
        for (method, route) in [
            ("POST", "/fabric/v1/insights/runs"),
            ("POST", "/fabric/v1/insights/check-results"),
            ("POST", "/fabric/v1/insights/findings"),
            ("POST", "/fabric/v1/fabric/overview"),
            ("DELETE", "/fabric/v1/data-products/dp.nyc360"),
            ("GET", "/fabric/v1/certifications/cert-1/revoke"),
            ("GET", "/fabric/v1/data-products/.."),
            ("GET", "/fabric/v1/data-products/.hidden"),
            ("GET", "/fabric/v1/data-products/trailing."),
            ("GET", "/fabric/v1/data-products/dp..evil"),
            ("GET", "/fabric/v1/data-products/dp%2f..%2fadmin"),
            ("GET", "/fabric/v1/data-products/dp.a/versions/0/manifest"),
            ("GET", "/fabric/v1/data-products/dp.a/versions/01/manifest"),
            ("GET", "/fabric/v1/data-products/dp.a/versions/-1/manifest"),
            ("GET", "/fabric/v1/data-products/dp.a/versions/abc/manifest"),
            (
                "GET",
                "/fabric/v1/data-products/dp.a/versions/1/manifest/extra",
            ),
            ("GET", "/fabric/v1/certifications/cert-1/extra"),
            (
                "GET",
                "/fabric/v1/registry/resources/ndg.registry/versions/0",
            ),
            ("POST", "/fabric/v1/registry/promotion-candidates"),
            (
                "POST",
                "/fabric/v1/registry/promotion-candidates/cand-1/promote",
            ),
        ] {
            assert!(!allowed(method, route), "expected block: {method} {route}");
        }
        assert!(target(
            "http://127.0.0.1:8088",
            "/fabric/v1/data-products?token=secret"
        )
        .is_none());
    }

    #[test]
    fn query_tenant_must_match_authenticated_org_and_extra_statuses_map() {
        assert!(!query_tenant_conflicts("/fabric/v1/data-products", "alpha"));
        assert!(!query_tenant_conflicts(
            "/fabric/v1/data-products?tenant=alpha",
            "alpha"
        ));
        assert!(query_tenant_conflicts(
            "/fabric/v1/data-products?tenant=beta",
            "alpha"
        ));
        assert!(query_tenant_conflicts(
            "/fabric/v1/data-products?limit=10&TENANT=beta",
            "alpha"
        ));
        assert_eq!(status_line(202), "202 Accepted");
        assert_eq!(status_line(304), "304 Not Modified");
        assert_eq!(status_line(408), "408 Request Timeout");
        assert_eq!(status_line(412), "412 Precondition Failed");
        assert_eq!(status_line(415), "415 Unsupported Media Type");
    }
}
