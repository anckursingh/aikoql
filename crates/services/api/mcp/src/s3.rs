//! MRFC-0080 R5a-2 / R6 — a minimal S3 client: SigV4-signed requests
//! over ureq, shared by the S3 lease and the S3 archive store.

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone)]
pub(crate) struct Creds {
    pub(crate) akid: String,
    pub(crate) secret: String,
    pub(crate) token: Option<String>,
}

/// One bucket. `endpoint`: an S3-compatible store (path-style); `None`
/// is AWS (virtual-hosted).
pub(crate) struct S3 {
    base: String,
    host: String,
    /// "/bucket" for path-style, "" for virtual-hosted
    bucket_path: String,
    region: String,
    /// the credentials in use and when they expire (Unix seconds; `u64::MAX` for fixed keys)
    creds: Arc<Mutex<(Creds, u64)>>,
    /// where role credentials come from; `None` for fixed keys
    source: Option<Arc<Source>>,
    /// no background refresh is started before this (Unix seconds)
    retry_at: Arc<AtomicU64>,
    /// a background refresh is running
    refreshing: Arc<AtomicBool>,
    agent: ureq::Agent,
    /// credential fetches only, connect included
    cred_agent: ureq::Agent,
}

/// Where temporary role credentials come from: the AWS default chain minus the shared config files, in its order.
pub(crate) enum Source {
    /// a Kubernetes service account token exchanged at STS (EKS pod identity via IRSA)
    WebIdentity {
        token_file: String,
        role_arn: String,
        sts: String,
    },
    /// the ECS / pod-identity credential endpoint
    Container {
        url: String,
        auth: Option<String>,
        auth_file: Option<String>,
    },
    /// the EC2 instance profile, through IMDSv2
    Imds { base: String },
}

/// Refresh this long before the credentials expire.
const REFRESH_MARGIN_SECS: u64 = 300;
/// After a failed background refresh, wait this long before the next one.
const REFRESH_RETRY_SECS: u64 = 30;
/// The longest one credential request may take, connect included.
const CRED_TIMEOUT: Duration = Duration::from_secs(3);

fn agent_with(timeout: Duration) -> ureq::Agent {
    crate::tls::agent_builder(timeout).build()
}

fn cred_agent(timeout: Duration) -> ureq::Agent {
    agent_with(timeout.min(CRED_TIMEOUT))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Unix seconds of `YYYY-MM-DDTHH:MM:SS` (a trailing `Z` or fraction is ignored); days-from-civil, H. Hinnant.
fn iso_secs(s: &str) -> Option<u64> {
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d, h, mi, se) = (
        n(0..4)?,
        n(5..7)?,
        n(8..10)?,
        n(11..13)?,
        n(14..16)?,
        n(17..19)?,
    );
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    u64::try_from(days * 86_400 + h * 3600 + mi * 60 + se).ok()
}

fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let rest = xml.split_once(&format!("<{tag}>"))?.1;
    Some(rest.split_once(&format!("</{tag}>"))?.0.to_string())
}

/// A credential endpoint taken from the environment is trusted with a token or a role credential, so it is HTTPS, or plain HTTP only to loopback and the link-local addresses AWS itself uses.
fn allowed(url: &str) -> Result<(), String> {
    if url.starts_with("https://") {
        return Ok(());
    }
    let host = url
        .strip_prefix("http://")
        .map(|r| r.split(['/', '?', '#', '\\']).next().unwrap_or(""))
        // `user@host`: the request goes to the host after the `@`, so nothing before it may vouch for it
        .filter(|h| !h.contains('@'));
    let host = host.map(|h| {
        if h.starts_with('[') {
            h.split(']').next().map_or(h, |x| &x[1..])
        } else {
            h.split(':').next().unwrap_or(h)
        }
    });
    match host {
        Some("127.0.0.1" | "localhost" | "::1" | "169.254.169.254" | "169.254.170.2" | "169.254.170.23" | "fd00:ec2::23") => Ok(()),
        _ => Err("credentials: an endpoint must be https, or http to loopback or an AWS link-local address".into()),
    }
}

impl Source {
    /// The first source the environment configures. IMDS is the last resort and is skipped when `AWS_EC2_METADATA_DISABLED=true`.
    pub(crate) fn detect(env: &dyn Fn(&str) -> Option<String>, region: &str) -> Option<Self> {
        if let (Some(token_file), Some(role_arn)) =
            (env("AWS_WEB_IDENTITY_TOKEN_FILE"), env("AWS_ROLE_ARN"))
        {
            let sts = env("AWS_ENDPOINT_URL_STS")
                .unwrap_or_else(|| format!("https://sts.{region}.amazonaws.com"));
            return Some(Self::WebIdentity {
                token_file,
                role_arn,
                sts,
            });
        }
        let url = env("AWS_CONTAINER_CREDENTIALS_FULL_URI").or_else(|| {
            env("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI")
                .map(|p| format!("http://169.254.170.2{p}"))
        });
        if let Some(url) = url {
            // the token file is read at every fetch: pod identity rotates it
            return Some(Self::Container {
                url,
                auth: env("AWS_CONTAINER_AUTHORIZATION_TOKEN"),
                auth_file: env("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE"),
            });
        }
        if env("AWS_EC2_METADATA_DISABLED").is_some_and(|v| v.eq_ignore_ascii_case("true")) {
            return None;
        }
        let base = env("AWS_EC2_METADATA_SERVICE_ENDPOINT")
            .unwrap_or_else(|| "http://169.254.169.254".into());
        Some(Self::Imds {
            base: base.trim_end_matches('/').to_string(),
        })
    }

    fn name(&self) -> &'static str {
        match self {
            Self::WebIdentity { .. } => "web identity",
            Self::Container { .. } => "container",
            Self::Imds { .. } => "instance profile",
        }
    }

    /// Temporary credentials and their expiry. An error names the source and the status, never a credential or token.
    pub(crate) fn fetch(&self, agent: &ureq::Agent) -> Result<(Creds, u64), String> {
        let fail = |what: &str, e: ureq::Error| {
            format!("{} credentials: {what}: {}", self.name(), describe(e).1)
        };
        let from_json = |body: &str| -> Result<(Creds, u64), String> {
            let v: serde_json::Value = serde_json::from_str(body)
                .map_err(|_| format!("{} credentials: not JSON", self.name()))?;
            let get = |k: &str| v[k].as_str().map(str::to_string);
            let creds = Creds {
                akid: get("AccessKeyId").ok_or("no AccessKeyId")?,
                secret: get("SecretAccessKey").ok_or("no SecretAccessKey")?,
                token: get("Token"),
            };
            Ok((
                creds,
                get("Expiration")
                    .and_then(|e| iso_secs(&e))
                    .ok_or("no valid Expiration")?,
            ))
        };
        match self {
            Self::Container {
                url,
                auth,
                auth_file,
            } => {
                allowed(url)?;
                let mut r = agent.get(url);
                let token = match auth_file {
                    Some(f) => Some(std::fs::read_to_string(f).map_err(|e| format!("container credentials: cannot read the authorization token file: {}", e.kind()))?.trim().to_string()),
                    None => auth.clone(),
                };
                if let Some(a) = token {
                    r = r.set("authorization", &a);
                }
                from_json(
                    &r.call()
                        .map_err(|e| fail("fetch", e))?
                        .into_string()
                        .map_err(|e| e.to_string())?,
                )
            }
            Self::Imds { base } => {
                allowed(base)?;
                let tok = agent
                    .put(&format!("{base}/latest/api/token"))
                    .set("x-aws-ec2-metadata-token-ttl-seconds", "21600")
                    .send_bytes(&[])
                    .map_err(|e| fail("session token", e))?
                    .into_string()
                    .map_err(|e| e.to_string())?;
                let get = |path: &str| -> Result<String, String> {
                    agent
                        .get(&format!(
                            "{base}/latest/meta-data/iam/security-credentials/{path}"
                        ))
                        .set("x-aws-ec2-metadata-token", tok.trim())
                        .call()
                        .map_err(|e| fail("fetch", e))?
                        .into_string()
                        .map_err(|e| e.to_string())
                };
                let role = get("")?;
                from_json(&get(role.lines().next().unwrap_or("").trim())?)
            }
            Self::WebIdentity {
                token_file,
                role_arn,
                sts,
            } => {
                allowed(sts)?;
                let jwt = std::fs::read_to_string(token_file).map_err(|e| {
                    format!(
                        "web identity credentials: cannot read the token file: {}",
                        e.kind()
                    )
                })?;
                let form = format!(
                    "Action=AssumeRoleWithWebIdentity&Version=2011-06-15&RoleSessionName=aikoql&RoleArn={}&WebIdentityToken={}",
                    uri_encode(role_arn, false),
                    uri_encode(jwt.trim(), false)
                );
                let xml = agent
                    .post(&format!("{}/", sts.trim_end_matches('/')))
                    .set("content-type", "application/x-www-form-urlencoded")
                    .send_string(&form)
                    .map_err(|e| fail("STS", e))?
                    .into_string()
                    .map_err(|e| e.to_string())?;
                let t = |k: &str| {
                    xml_tag(&xml, k)
                        .ok_or(format!("web identity credentials: STS answer has no {k}"))
                };
                Ok((
                    Creds {
                        akid: t("AccessKeyId")?,
                        secret: t("SecretAccessKey")?,
                        token: Some(t("SessionToken")?),
                    },
                    iso_secs(&t("Expiration")?)
                        .ok_or("web identity credentials: bad Expiration")?,
                ))
            }
        }
    }
}

impl S3 {
    /// `timeout` bounds every request.
    pub(crate) fn new(
        endpoint: Option<String>,
        bucket: String,
        region: String,
        creds: Creds,
        timeout: Duration,
    ) -> Self {
        let (base, bucket_path) = match endpoint {
            Some(e) => (e.trim_end_matches('/').to_string(), format!("/{bucket}")),
            None => (
                format!("https://{bucket}.s3.{region}.amazonaws.com"),
                String::new(),
            ),
        };
        let host = base.split("://").nth(1).unwrap_or(&base).to_string();
        Self {
            base,
            host,
            bucket_path,
            region,
            creds: Arc::new(Mutex::new((creds, u64::MAX))),
            source: None,
            retry_at: Arc::new(AtomicU64::new(0)),
            refreshing: Arc::new(AtomicBool::new(false)),
            agent: agent_with(timeout),
            cred_agent: cred_agent(timeout),
        }
    }

    /// The credentials to sign with now. Within five minutes of expiry, role credentials are refreshed on a background
    /// thread while requests go on with the ones in hand (a slow metadata service must not hold a lease renewal);
    /// a request waits for a fetch only once they have expired.
    pub(crate) fn current_creds(&self) -> Result<Creds, String> {
        let mut g = self.creds.lock().unwrap_or_else(|p| p.into_inner());
        let Some(src) = &self.source else {
            return Ok(g.0.clone());
        };
        let now = now_secs();
        if g.1 > now + REFRESH_MARGIN_SECS {
            return Ok(g.0.clone());
        }
        if g.1 > now {
            if now >= self.retry_at.load(Ordering::Relaxed)
                && !self.refreshing.swap(true, Ordering::AcqRel)
            {
                let (src, creds, retry_at, busy, agent) = (
                    src.clone(),
                    self.creds.clone(),
                    self.retry_at.clone(),
                    self.refreshing.clone(),
                    self.cred_agent.clone(),
                );
                std::thread::spawn(move || {
                    // wait before asking again, after a failure and after credentials that are themselves close to
                    // expiry; never past half of what those have left, so the next refresh comes before they lapse
                    let pause = match src.fetch(&agent) {
                        Ok(fresh) => {
                            let left = fresh.1.saturating_sub(now_secs());
                            *creds.lock().unwrap_or_else(|p| p.into_inner()) = fresh;
                            REFRESH_RETRY_SECS.min(left / 2).max(1)
                        }
                        Err(_) => REFRESH_RETRY_SECS,
                    };
                    retry_at.store(now_secs() + pause, Ordering::Relaxed);
                    busy.store(false, Ordering::Release);
                });
            }
            return Ok(g.0.clone());
        }
        *g = src.fetch(&self.cred_agent)?;
        Ok(g.0.clone())
    }

    /// The standard AWS credential and region variables, else role credentials (web identity, container, instance profile) that refresh before they expire;
    /// `AIKOQL_S3_ENDPOINT` selects an S3-compatible store. Role credentials are fetched once here, so a missing role fails at start.
    pub(crate) fn from_env(bucket: String, timeout: Duration) -> Result<Self, String> {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let region = env("AWS_REGION")
            .or_else(|| env("AWS_DEFAULT_REGION"))
            .unwrap_or_else(|| "us-east-1".into());
        let fixed = match (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
            (Some(akid), Some(secret)) => Some(Creds {
                akid,
                secret,
                token: env("AWS_SESSION_TOKEN"),
            }),
            (None, None) => None,
            (Some(_), None) => return Err("an s3:// location needs AWS_SECRET_ACCESS_KEY".into()),
            (None, Some(_)) => return Err("an s3:// location needs AWS_ACCESS_KEY_ID".into()),
        };
        let endpoint = env("AIKOQL_S3_ENDPOINT");
        let Some(creds) = fixed else {
            let src = Source::detect(&env, &region).ok_or("an s3:// location needs AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, or a role (AWS_WEB_IDENTITY_TOKEN_FILE, AWS_CONTAINER_CREDENTIALS_*)")?;
            // a short timeout for the metadata service so a host without a role fails fast
            let first = src.fetch(&cred_agent(timeout)).map_err(|e| format!("an s3:// location needs AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY or a role: {e}"))?;
            let mut s3 = Self::new(endpoint, bucket, region, first.0.clone(), timeout);
            s3.source = Some(Arc::new(src));
            *s3.creds.lock().unwrap_or_else(|p| p.into_inner()) = first;
            return Ok(s3);
        };
        Ok(Self::new(endpoint, bucket, region, creds, timeout))
    }

    /// One signed request on `key` ("" is the bucket root) with `query`
    /// pairs (unencoded) and an optional extra header.
    pub(crate) fn send(
        &self,
        method: &str,
        key: &str,
        query: &[(&str, &str)],
        body: &[u8],
        header: Option<(&str, &str)>,
    ) -> Result<ureq::Response, (Option<u16>, String)> {
        let creds = self.current_creds().map_err(|e| (None, e))?;
        let (url, path, query) = self.target(key, query);
        let payload = format!("{:x}", Sha256::digest(body));
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let date = amz_date(secs);
        let mut headers = vec![
            ("host", self.host.as_str()),
            ("x-amz-content-sha256", payload.as_str()),
            ("x-amz-date", date.as_str()),
        ];
        if let Some(t) = &creds.token {
            headers.push(("x-amz-security-token", t.as_str()));
        }
        headers.sort();
        let auth = authorization(
            &creds,
            &self.region,
            method,
            &path,
            &query,
            &headers,
            &payload,
        );
        let mut req = self.agent.request(method, &url).set("authorization", &auth);
        for (k, v) in headers.iter().filter(|(k, _)| *k != "host") {
            req = req.set(k, v);
        }
        if let Some((k, v)) = header {
            req = req.set(k, v);
        }
        let sent = if method == "GET" {
            req.call()
        } else {
            req.send_bytes(body)
        };
        sent.map_err(describe)
    }
}

impl S3 {
    /// (URL, canonical path, canonical query) for `key` ("" is the bucket
    /// root) and unencoded `query` pairs. Virtual-hosted on AWS (the bucket
    /// is in the host), path-style on an endpoint (it leads the path).
    fn target(&self, key: &str, query: &[(&str, &str)]) -> (String, String, String) {
        let path = format!("{}/{}", self.bucket_path, uri_encode(key, true));
        let mut pairs: Vec<(String, String)> = query
            .iter()
            .map(|(k, v)| (uri_encode(k, false), uri_encode(v, false)))
            .collect();
        pairs.sort();
        let query = pairs
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");
        let url = if query.is_empty() {
            format!("{}{path}", self.base)
        } else {
            format!("{}{path}?{query}", self.base)
        };
        (url, path, query)
    }
}

/// (HTTP status, if any; a description) — ureq's error is too large to
/// carry around.
pub(crate) fn describe(e: ureq::Error) -> (Option<u16>, String) {
    match e {
        ureq::Error::Status(code, resp) => {
            let body = resp.into_string().unwrap_or_default();
            let body: String = body.chars().take(200).collect();
            (Some(code), format!("S3 {code}: {body}"))
        }
        ureq::Error::Transport(t) => (None, format!("S3 transport: {t}")),
    }
}

/// SigV4 URI encoding: unreserved bytes stay; `/` too in a path.
fn uri_encode(s: &str, path: bool) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            b'/' if path => "/".to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn hmac(key: &[u8], msg: &[u8]) -> Vec<u8> {
    // justified: HMAC accepts keys of any length
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("HMAC key");
    m.update(msg);
    m.finalize().into_bytes().to_vec()
}

/// The SigV4 `Authorization` header. `query` is the canonical query
/// string (sorted, encoded; "" for none); `headers` sorted, lowercase,
/// `x-amz-date` among them.
pub(crate) fn authorization(
    creds: &Creds,
    region: &str,
    method: &str,
    path: &str,
    query: &str,
    headers: &[(&str, &str)],
    payload: &str,
) -> String {
    let date = headers
        .iter()
        .find(|(k, _)| *k == "x-amz-date")
        .map_or("", |(_, v)| *v);
    let day = date.get(..8).unwrap_or_default();
    let canonical: String = headers
        .iter()
        .map(|(k, v)| format!("{k}:{}\n", v.trim()))
        .collect();
    let signed = headers
        .iter()
        .map(|(k, _)| *k)
        .collect::<Vec<_>>()
        .join(";");
    let request = format!("{method}\n{path}\n{query}\n{canonical}\n{signed}\n{payload}");
    let scope = format!("{day}/{region}/s3/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{date}\n{scope}\n{:x}",
        Sha256::digest(request.as_bytes())
    );
    let mut key = hmac(format!("AWS4{}", creds.secret).as_bytes(), day.as_bytes());
    for part in [region, "s3", "aws4_request"] {
        key = hmac(&key, part.as_bytes());
    }
    let sig: String = hmac(&key, to_sign.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={sig}",
        creds.akid
    )
}

/// `YYYYMMDD'T'HHMMSS'Z'` for Unix seconds (civil-from-days, H. Hinnant).
pub(crate) fn amz_date(secs: u64) -> String {
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// The real-S3 certs' target: an S3-compatible endpoint
/// (AIKOQL_TEST_S3_ENDPOINT) or AWS itself (AIKOQL_TEST_S3_AWS=1 — no
/// endpoint, virtual-hosted URLs), with AIKOQL_TEST_S3_BUCKET, the AWS_*
/// credentials and AWS_REGION (default us-east-1). None — the certs skip —
/// when neither target is set.
#[cfg(test)]
pub(crate) struct RealS3 {
    pub(crate) endpoint: Option<String>,
    pub(crate) bucket: String,
    pub(crate) region: String,
    pub(crate) creds: Creds,
}

#[cfg(test)]
pub(crate) fn real_s3() -> Option<RealS3> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let endpoint = match (env("AIKOQL_TEST_S3_AWS"), env("AIKOQL_TEST_S3_ENDPOINT")) {
        (Some(_), _) => None,
        (None, Some(e)) => Some(e),
        (None, None) => return None,
    };
    Some(RealS3 {
        endpoint,
        bucket: env("AIKOQL_TEST_S3_BUCKET")?,
        region: env("AWS_REGION")
            .or_else(|| env("AWS_DEFAULT_REGION"))
            .unwrap_or_else(|| "us-east-1".into()),
        creds: Creds {
            akid: env("AWS_ACCESS_KEY_ID")?,
            secret: env("AWS_SECRET_ACCESS_KEY")?,
            token: env("AWS_SESSION_TOKEN"),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds() -> Creds {
        Creds {
            akid: "AKID".into(),
            secret: "secret".into(),
            token: None,
        }
    }

    /// AWS (no endpoint): virtual-hosted — the bucket is in the host, the
    /// signed path is the key alone; a bucket-root list signs "/".
    #[test]
    fn aws_targets_are_virtual_hosted() {
        let s3 = S3::new(
            None,
            "my-bkt".into(),
            "eu-west-1".into(),
            creds(),
            Duration::from_secs(1),
        );
        assert_eq!(s3.host, "my-bkt.s3.eu-west-1.amazonaws.com");
        let (url, path, query) = s3.target("ha/lease json.json", &[]);
        assert_eq!(
            url,
            "https://my-bkt.s3.eu-west-1.amazonaws.com/ha/lease%20json.json"
        );
        assert_eq!(
            (path.as_str(), query.as_str()),
            ("/ha/lease%20json.json", "")
        );
        let (url, path, query) = s3.target("", &[("prefix", "a/b"), ("list-type", "2")]);
        assert_eq!(
            url,
            "https://my-bkt.s3.eu-west-1.amazonaws.com/?list-type=2&prefix=a%2Fb"
        );
        assert_eq!(
            (path.as_str(), query.as_str()),
            ("/", "list-type=2&prefix=a%2Fb")
        );
    }

    /// An S3-compatible endpoint: path-style — the bucket leads the path.
    #[test]
    fn endpoint_targets_are_path_style() {
        let s3 = S3::new(
            Some("http://127.0.0.1:9000/".into()),
            "bkt".into(),
            "us-east-1".into(),
            creds(),
            Duration::from_secs(1),
        );
        assert_eq!(s3.host, "127.0.0.1:9000");
        let (url, path, _) = s3.target("k", &[]);
        assert_eq!(
            (url.as_str(), path.as_str()),
            ("http://127.0.0.1:9000/bkt/k", "/bkt/k")
        );
        let (url, path, _) = s3.target("", &[("list-type", "2")]);
        assert_eq!(
            (url.as_str(), path.as_str()),
            ("http://127.0.0.1:9000/bkt/?list-type=2", "/bkt/")
        );
    }

    /// A one-thread HTTP server for the credential endpoints: `routes` maps "METHOD /path" to a body; every request line and its headers are recorded.
    fn fake(
        routes: Vec<(&'static str, String)>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let mut buf = Vec::new();
                loop {
                    let mut chunk = [0u8; 4096];
                    let n = c.read(&mut chunk).unwrap_or(0);
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_lowercase();
                    let want = text
                        .split_once("content-length: ")
                        .and_then(|(_, r)| r.split_once("\r\n")?.0.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if n == 0
                        || text
                            .split_once("\r\n\r\n")
                            .is_some_and(|(_, b)| b.len() >= want)
                    {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&buf).to_string();
                let line = req.lines().next().unwrap_or("").to_string();
                let key = line.rsplit_once(' ').map_or("", |x| x.0).to_string();
                log.lock().unwrap().push(req.to_lowercase());
                let (code, body) = match routes.iter().find(|(k, _)| *k == key) {
                    Some((_, b)) => ("200 OK", b.clone()),
                    None => ("404 Not Found", String::new()),
                };
                let _ = write!(
                    c,
                    "HTTP/1.1 {code}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (base, seen)
    }

    fn json(token_key: &str, exp: &str) -> String {
        format!(
            r#"{{"AccessKeyId":"ROLEAKID","SecretAccessKey":"rolesecret","{token_key}":"rolesession","Expiration":"{exp}"}}"#
        )
    }

    #[test]
    fn an_iso_expiry_is_read_as_unix_seconds() {
        assert_eq!(iso_secs("2026-11-30T12:00:00Z"), Some(1_796_040_000));
        assert_eq!(iso_secs("2026-11-30T12:00:00.000Z"), Some(1_796_040_000));
        assert_eq!(iso_secs("garbage"), None);
    }

    #[test]
    fn the_instance_profile_is_read_with_a_session_token_first() {
        let (base, seen) = fake(vec![
            ("PUT /latest/api/token", "TOK123".into()),
            (
                "GET /latest/meta-data/iam/security-credentials/",
                "my-role\n".into(),
            ),
            (
                "GET /latest/meta-data/iam/security-credentials/my-role",
                json("Token", "2026-11-30T12:00:00Z"),
            ),
        ]);
        let (c, exp) = Source::Imds { base }.fetch(&ureq::agent()).unwrap();
        assert_eq!(
            (c.akid.as_str(), c.secret.as_str(), c.token.as_deref(), exp),
            ("ROLEAKID", "rolesecret", Some("rolesession"), 1_796_040_000)
        );
        let seen = seen.lock().unwrap();
        assert!(
            seen[0].starts_with("put ") && seen[0].contains("x-aws-ec2-metadata-token-ttl-seconds")
        );
        assert!(
            seen[2].contains("x-aws-ec2-metadata-token: tok123"),
            "{}",
            seen[2]
        );
    }

    #[test]
    fn the_container_endpoint_gets_its_authorization_token() {
        let (base, seen) = fake(vec![("GET /creds", json("Token", "2026-11-30T12:00:00Z"))]);
        let s = Source::Container {
            url: format!("{base}/creds"),
            auth: Some("Bearer abc".into()),
            auth_file: None,
        };
        assert_eq!(s.fetch(&ureq::agent()).unwrap().0.akid, "ROLEAKID");
        assert!(seen.lock().unwrap()[0].contains("authorization: bearer abc"));
    }

    #[test]
    fn web_identity_exchanges_the_token_file_for_role_credentials() {
        let xml = "<R><AccessKeyId>ROLEAKID</AccessKeyId><SecretAccessKey>rolesecret</SecretAccessKey><SessionToken>rolesession</SessionToken><Expiration>2026-11-30T12:00:00Z</Expiration></R>";
        let (base, seen) = fake(vec![("POST /", xml.into())]);
        let dir = std::env::temp_dir().join(format!("aikoql-wi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("token");
        std::fs::write(&file, "jwt.value+/=\n").unwrap();
        let s = Source::WebIdentity {
            token_file: file.display().to_string(),
            role_arn: "arn:aws:iam::1:role/r".into(),
            sts: base,
        };
        let (c, exp) = s.fetch(&ureq::agent()).unwrap();
        assert_eq!(
            (c.token.as_deref(), exp),
            (Some("rolesession"), 1_796_040_000)
        );
        let req = seen.lock().unwrap()[0].clone();
        assert!(
            req.contains("action=assumerolewithwebidentity")
                && req.contains("rolearn=arn%3aaws%3aiam%3a%3a1%3arole%2fr"),
            "{req}"
        );
        assert!(
            req.contains("webidentitytoken=jwt.value%2b%2f%3d"),
            "the token is read from the file, trimmed and form-encoded: {req}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_failed_fetch_names_the_source_and_never_the_secret() {
        let (base, _) = fake(vec![]);
        let e = Source::Container {
            url: format!("{base}/none"),
            auth: Some("Bearer SECRETVALUE".into()),
            auth_file: None,
        }
        .fetch(&ureq::agent())
        .err()
        .unwrap();
        assert!(e.contains("container") && !e.contains("SECRETVALUE"), "{e}");
    }

    #[test]
    fn detection_follows_the_aws_order_and_can_turn_imds_off() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        let wi = env(&[
            ("AWS_WEB_IDENTITY_TOKEN_FILE", "/t"),
            ("AWS_ROLE_ARN", "arn"),
            ("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI", "/x"),
        ]);
        assert!(matches!(
            Source::detect(&wi, "eu-north-1"),
            Some(Source::WebIdentity { .. })
        ));
        let c = env(&[(
            "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
            "/v2/credentials/1",
        )]);
        assert!(
            matches!(Source::detect(&c, "r"), Some(Source::Container { url, .. }) if url == "http://169.254.170.2/v2/credentials/1")
        );
        assert!(matches!(
            Source::detect(&env(&[]), "r"),
            Some(Source::Imds { .. })
        ));
        assert!(Source::detect(&env(&[("AWS_EC2_METADATA_DISABLED", "true")]), "r").is_none());
    }

    #[test]
    fn credentials_are_fetched_again_only_when_close_to_expiry() {
        let far = json("Token", "2099-01-01T00:00:00Z");
        let (base, seen) = fake(vec![("GET /c", far)]);
        let mut s3 = S3::new(
            None,
            "b".into(),
            "r".into(),
            creds(),
            Duration::from_secs(1),
        );
        s3.source = Some(Arc::new(Source::Container {
            url: format!("{base}/c"),
            auth: None,
            auth_file: None,
        }));
        *s3.creds.lock().unwrap() = (creds(), 0); // expired
        assert_eq!(s3.current_creds().unwrap().akid, "ROLEAKID");
        assert_eq!(s3.current_creds().unwrap().akid, "ROLEAKID");
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "valid for decades: one fetch"
        );
        let soon = json("Token", "2000-01-01T00:00:00Z"); // already past: every call refreshes
        let (base, seen) = fake(vec![("GET /c", soon)]);
        s3.source = Some(Arc::new(Source::Container {
            url: format!("{base}/c"),
            auth: None,
            auth_file: None,
        }));
        *s3.creds.lock().unwrap() = (creds(), 0);
        s3.current_creds().unwrap();
        s3.current_creds().unwrap();
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[test]
    fn the_container_token_file_is_read_again_at_every_fetch() {
        let (base, seen) = fake(vec![("GET /creds", json("Token", "2000-01-01T00:00:00Z"))]);
        let f = std::env::temp_dir().join(format!("aikoql-ctok-{}", std::process::id()));
        let s = Source::Container {
            url: format!("{base}/creds"),
            auth: None,
            auth_file: Some(f.display().to_string()),
        };
        std::fs::write(&f, "first\n").unwrap();
        s.fetch(&ureq::agent()).unwrap();
        std::fs::write(&f, "rotated\n").unwrap();
        s.fetch(&ureq::agent()).unwrap();
        let seen = seen.lock().unwrap();
        assert!(
            seen[0].contains("authorization: first") && seen[1].contains("authorization: rotated"),
            "{seen:?}"
        );
        std::fs::remove_file(f).ok();
    }

    #[test]
    fn a_failed_refresh_keeps_valid_credentials_and_fails_once_they_expire() {
        let (base, _) = fake(vec![]); // every fetch answers 404
        let mut s3 = S3::new(
            None,
            "b".into(),
            "r".into(),
            creds(),
            Duration::from_secs(1),
        );
        s3.source = Some(Arc::new(Source::Container {
            url: format!("{base}/c"),
            auth: None,
            auth_file: None,
        }));
        *s3.creds.lock().unwrap() = (creds(), now_secs() + 60); // inside the refresh margin, not yet expired
        assert_eq!(s3.current_creds().unwrap().akid, "AKID");
        *s3.creds.lock().unwrap() = (creds(), now_secs().saturating_sub(1));
        assert!(s3.current_creds().is_err());
    }

    #[test]
    fn a_hanging_credential_endpoint_neither_holds_a_request_for_the_s3_timeout_nor_is_asked_again_at_once(
    ) {
        // accepts and never answers: the metadata service hanging, not refusing
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = accepted.clone();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for c in l.incoming().flatten() {
                n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                held.push(c);
            }
        });
        let mut s3 = S3::new(
            None,
            "b".into(),
            "r".into(),
            creds(),
            Duration::from_secs(60), // the S3 request timeout: a refresh must not take this long
        );
        s3.source = Some(Arc::new(Source::Container {
            url: format!("{base}/c"),
            auth: None,
            auth_file: None,
        }));
        *s3.creds.lock().unwrap() = (creds(), now_secs() + 60); // inside the refresh margin, still valid
        let t = std::time::Instant::now();
        assert_eq!(s3.current_creds().unwrap().akid, "AKID");
        assert_eq!(s3.current_creds().unwrap().akid, "AKID");
        assert!(
            t.elapsed() < Duration::from_secs(1),
            "valid credentials never wait on a refresh: {:?}",
            t.elapsed()
        );
        // the one background refresh connects, hangs, and gives up within the credential timeout
        let until = std::time::Instant::now() + Duration::from_secs(8);
        while s3.refreshing.load(Ordering::SeqCst) && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            !s3.refreshing.load(Ordering::SeqCst),
            "the refresh is bounded"
        );
        assert_eq!(s3.current_creds().unwrap().akid, "AKID");
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            1,
            "one refresh at a time, and a failed one is not retried at once"
        );
    }

    #[test]
    fn a_background_refresh_replaces_credentials_close_to_expiry() {
        let (base, seen) = fake(vec![("GET /c", json("Token", "2099-01-01T00:00:00Z"))]);
        let mut s3 = S3::new(
            None,
            "b".into(),
            "r".into(),
            creds(),
            Duration::from_secs(5),
        );
        s3.source = Some(Arc::new(Source::Container {
            url: format!("{base}/c"),
            auth: None,
            auth_file: None,
        }));
        *s3.creds.lock().unwrap() = (creds(), now_secs() + 60);
        assert_eq!(
            s3.current_creds().unwrap().akid,
            "AKID",
            "the ones in hand, at once"
        );
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while s3.current_creds().unwrap().akid != "ROLEAKID" && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(s3.current_creds().unwrap().akid, "ROLEAKID");
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_refresh_that_returns_short_lived_credentials_is_not_repeated_on_every_request() {
        // the endpoint keeps answering with credentials inside the refresh margin: ask again only after the retry pause
        let a = amz_date(now_secs() + 60);
        let iso = format!(
            "{}-{}-{}T{}:{}:{}Z",
            &a[0..4],
            &a[4..6],
            &a[6..8],
            &a[9..11],
            &a[11..13],
            &a[13..15]
        );
        let (base, seen) = fake(vec![("GET /c", json("Token", &iso))]);
        let mut s3 = S3::new(
            None,
            "b".into(),
            "r".into(),
            creds(),
            Duration::from_secs(5),
        );
        s3.source = Some(Arc::new(Source::Container {
            url: format!("{base}/c"),
            auth: None,
            auth_file: None,
        }));
        *s3.creds.lock().unwrap() = (creds(), now_secs() + 60);
        for _ in 0..50 {
            s3.current_creds().unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "asked again on every request"
        );
    }

    #[test]
    fn the_pause_after_a_refresh_never_outlasts_the_credentials_it_returned() {
        // credentials valid for 10 s: the next refresh must be allowed before they expire, not 30 s later
        let a = amz_date(now_secs() + 10);
        let iso = format!(
            "{}-{}-{}T{}:{}:{}Z",
            &a[0..4],
            &a[4..6],
            &a[6..8],
            &a[9..11],
            &a[11..13],
            &a[13..15]
        );
        let (base, _seen) = fake(vec![("GET /c", json("Token", &iso))]);
        let mut s3 = S3::new(
            None,
            "b".into(),
            "r".into(),
            creds(),
            Duration::from_secs(5),
        );
        s3.source = Some(Arc::new(Source::Container {
            url: format!("{base}/c"),
            auth: None,
            auth_file: None,
        }));
        *s3.creds.lock().unwrap() = (creds(), now_secs() + 60);
        s3.current_creds().unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while s3.refreshing.load(Ordering::Acquire) || s3.retry_at.load(Ordering::Relaxed) == 0 {
            assert!(
                std::time::Instant::now() < until,
                "the refresh never finished"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let pause = s3
            .retry_at
            .load(Ordering::Relaxed)
            .saturating_sub(now_secs());
        assert!(
            pause < 10,
            "a pause of {pause} s outlasts credentials valid for 10 s"
        );
    }

    #[test]
    fn a_secret_is_never_sent_to_an_endpoint_that_is_not_https_or_local() {
        let seen_none = |s: Source| {
            let e = s.fetch(&ureq::agent()).err().unwrap();
            assert!(e.contains("endpoint must be https"), "{e}");
        };
        seen_none(Source::Container {
            url: "http://evil.example/c".into(),
            auth: Some("Bearer T".into()),
            auth_file: None,
        });
        seen_none(Source::Container {
            url: "http://127.0.0.1.evil.example/c".into(),
            auth: None,
            auth_file: None,
        });
        seen_none(Source::Imds {
            base: "http://10.0.0.5".into(),
        });
        // what comes before an `@` is a user name: the request goes to the host after it
        for userinfo in [
            "http://127.0.0.1:1@evil.example/c",
            "http://localhost@evil.example/c",
            "http://169.254.170.2:80@evil.example",
        ] {
            seen_none(Source::Container {
                url: userinfo.into(),
                auth: Some("Bearer T".into()),
                auth_file: None,
            });
        }
        seen_none(Source::WebIdentity {
            token_file: "/none".into(),
            role_arn: "a".into(),
            sts: "http://sts.evil.example".into(),
        });
        for ok in [
            "https://sts.eu-north-1.amazonaws.com",
            "http://169.254.170.2/v2",
            "http://[fd00:ec2::23]/x",
            "http://localhost:1/x",
            "http://127.0.0.1:8/x",
        ] {
            assert!(allowed(ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn static_credentials_are_never_refreshed() {
        let s3 = S3::new(
            None,
            "b".into(),
            "r".into(),
            creds(),
            Duration::from_secs(1),
        );
        assert_eq!(s3.current_creds().unwrap().akid, "AKID");
    }

    /// Real role credentials: set `AIKOQL_TEST_S3_ROLE_BUCKET` on a host whose role (instance profile, task role or web identity) may write to that bucket, with no AWS_ACCESS_KEY_ID in the environment.
    #[test]
    fn a_role_signs_a_real_put_get_delete() {
        let Some(bucket) = std::env::var("AIKOQL_TEST_S3_ROLE_BUCKET")
            .ok()
            .filter(|b| !b.is_empty())
        else {
            return;
        };
        assert!(
            std::env::var("AWS_ACCESS_KEY_ID").is_err(),
            "this test is for role credentials only"
        );
        let s3 = S3::from_env(bucket, Duration::from_secs(20)).unwrap();
        assert!(s3.source.is_some(), "no role source was found");
        let key = format!("aikoql-role-test/{}", now_secs());
        s3.send("PUT", &key, &[], b"role-ok", None).unwrap();
        assert_eq!(
            s3.send("GET", &key, &[], b"", None)
                .unwrap()
                .into_string()
                .unwrap(),
            "role-ok"
        );
        s3.send("DELETE", &key, &[], b"", None).unwrap();
    }
}
