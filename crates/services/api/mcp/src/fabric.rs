//! The same-origin mount for a fabric control plane (ADR-0008 in the fabric repository).
//!
//! Studio's CSP is `connect-src 'self'`, and that is deliberate: browser code cannot call another
//! origin. So the browser calls `/fabric/...` and this module relays a *fixed, allowlisted* set of
//! paths to the fabric service named by `AIKOQL_FABRIC_URL`.
//!
//! Security posture:
//! - the upstream host comes from the process environment, never from the request;
//! - only the paths in [`allowed`] are relayed, and every dataset segment is validated;
//! - the Studio cookie is **never** forwarded; an optional service credential is added from
//!   `AIKOQL_FABRIC_TOKEN`;
//! - responses are capped, and timeouts are short.
//!
//! Without `AIKOQL_FABRIC_URL` the mount answers 503 with an actionable message instead of 404, so
//! the Fabric panel can explain how to configure it.

use std::io::Read;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use serde_json::json;
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

const MAX_BODY: usize = 8 << 20; // 8 MiB: a preview or a bounded query result, not a dump.

/// The configured fabric base URL, without a trailing slash.
pub(crate) fn base_url() -> Option<String> {
    let raw = std::env::var("AIKOQL_FABRIC_URL").ok()?;
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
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

/// The organisation a Studio session asserts. The session's tenant wins; a deployment default is
/// next; `local` is the single-machine case, where there is no tenant directory.
pub(crate) fn resolve_org(tenant: Option<&str>, configured: Option<&str>) -> String {
    if let Some(t) = tenant.map(str::trim).filter(|t| !t.is_empty()) {
        return t.to_string();
    }
    if let Some(c) = configured.map(str::trim).filter(|c| !c.is_empty()) {
        return c.to_string();
    }
    "local".to_string()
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

/// The allowlist. `route` is the normalised path (no query string).
pub(crate) fn allowed(method: &str, route: &str) -> bool {
    let Some(rest) = route.strip_prefix("/fabric/") else {
        return false;
    };
    match (method, rest) {
        (
            "GET",
            "healthz" | "v1/catalog" | "v1/audit" | "v1/sources" | "v1/capabilities" | "v1/gaps"
            | "v1/aikoql/schema",
        ) => true,
        ("GET", r) if r.starts_with("v1/schemas/") => safe_segment(&r["v1/schemas/".len()..]),
        ("GET", r) if r.starts_with("v1/sources/") => {
            let tail = &r["v1/sources/".len()..];
            match tail.strip_suffix("/rows/stream") {
                Some(id) => safe_segment(id),
                None => safe_segment(tail),
            }
        }
        ("POST", "v1/query" | "v1/query/stream") => true,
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
    Some(format!("{base}{rest}"))
}

/// Map an upstream status to the `&'static str` the HTTP writer needs.
fn status_line(code: u16) -> &'static str {
    match code {
        200 => "200 OK",
        201 => "201 Created",
        204 => "204 No Content",
        400 => "400 Bad Request",
        401 => "401 Unauthorized",
        403 => "403 Forbidden",
        404 => "404 Not Found",
        405 => "405 Method Not Allowed",
        409 => "409 Conflict",
        413 => "413 Payload Too Large",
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
    if !allowed(method, route) {
        return error_reply(
            "404 Not Found",
            "path is not mounted",
            "the Studio fabric mount relays only the paths the Fabric panel uses",
        );
    }
    let Some(url) = target(&base, path) else {
        return error_reply("400 Bad Request", "invalid fabric path", "");
    };

    let configured_org = std::env::var("AIKOQL_FABRIC_TENANT").ok();
    let org = resolve_org(subject.tenant.as_deref(), configured_org.as_deref());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let assertion = match bridge_assertion(&secret, &subject.name, &org, &subject.roles, now, 60) {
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
            Vec::new(),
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
    fn tenant_binding_requires_a_grant_and_an_unambiguous_selection() {
        assert_eq!(select_org(Some("alpha"), false, &["alpha".into(), "beta".into()], None), Ok("alpha".into()));
        assert!(select_org(Some("beta"), false, &["alpha".into()], None).is_err());
        assert!(select_org(None, false, &["alpha".into(), "beta".into()], None).is_err());
        assert_eq!(select_org(None, false, &["alpha".into()], None), Ok("alpha".into()));
        assert_eq!(select_org(Some("beta"), true, &[], None), Ok("beta".into()));
        assert!(select_org(Some("aikoql:catalog"), true, &[], None).is_err());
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
    fn the_asserted_org_has_an_explicit_default() {
        assert_eq!(resolve_org(Some("acme"), Some("fallback")), "acme");
        assert_eq!(resolve_org(None, Some("fallback")), "fallback");
        assert_eq!(resolve_org(Some("   "), None), "local");
        assert_eq!(resolve_org(None, None), "local");
    }

    #[test]
    fn the_bridge_secret_is_never_sent_raw() {
        // The mount sends X-Fabric-Assertion and no Authorization header; this is the property the
        // fabric relies on to treat the Studio user, not a service, as the caller.
        let src = include_str!("fabric.rs");
        assert!(src.contains("X-Fabric-Assertion"));
        assert!(!src.contains("format!(\"Bearer"));
    }
}
