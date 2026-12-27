//! Market-standard direct source connection support (host, port, database,
//! username, password, URI, SQLite file path, and TLS/mTLS PEM certificates).
//!
//! Security contract:
//! - Passwords, URIs, and client private keys are NEVER echoed in API replies,
//!   errors, audit lines, or `aikoql:source-registration` records.
//! - Secrets and PEM certificates are written atomically into an owner-only
//!   (`0700` dir, `0600` file) tenant-scoped directory under
//!   `<db_dir>/source-secrets/<tenant_hash>/<source_name>/`.
//! - Live connection test (`introspect_with(..., Mode::Schema)`) runs before
//!   anything is persisted; on failure the staged directory is deleted.
//! - Existing `connection: "env:NAME" | "file:/path"` registrations remain
//!   100% untouched and still enforce `refuse_literals` and allow-lists.

use super::SourceKind;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Maximum size of any single PEM certificate or private key (64 KiB).
pub(crate) const MAX_PEM_BYTES: usize = 64 * 1024;

/// Non-secret connection metadata stored on the registration and safe to display in Studio Next.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConnectionDisplayMeta {
    /// `"fields"` or `"uri"`
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default)]
    pub has_password: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssl_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_sni: Option<String>,
    #[serde(default)]
    pub has_ca_cert: bool,
    #[serde(default)]
    pub has_client_cert: bool,
    #[serde(default)]
    pub has_client_key: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct TlsCertInputs {
    pub ssl_mode: Option<String>,
    pub tls_sni: Option<String>,
    pub ca_cert_pem: Option<String>,
    pub client_cert_pem: Option<String>,
    pub client_key_pem: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct BuiltDirectConnection {
    pub uri: String,
    pub database: Option<String>,
    pub display: ConnectionDisplayMeta,
    pub tls: TlsCertInputs,
}

pub(crate) fn default_port(kind: SourceKind) -> Option<u16> {
    match kind {
        SourceKind::Postgres => Some(5432),
        SourceKind::Clickhouse => Some(8123),
        SourceKind::Mongodb => Some(27017),
        SourceKind::Neo4j => Some(7687),
        SourceKind::Sqlite => None,
    }
}

pub(crate) fn valid_ssl_mode(mode: &str) -> bool {
    matches!(
        mode,
        "disable" | "prefer" | "require" | "verify-ca" | "verify-full"
    )
}

pub(crate) fn validate_pem(label: &str, pem: &str) -> Result<String, String> {
    let trimmed = pem.trim();
    if trimmed.is_empty() {
        return Err(format!("{label} is empty"));
    }
    if trimmed.len() > MAX_PEM_BYTES {
        return Err(format!("{label} exceeds {MAX_PEM_BYTES} bytes"));
    }
    if trimmed.contains('\0') {
        return Err(format!("{label} must not contain NUL bytes"));
    }
    if !trimmed.starts_with("-----BEGIN ") || !trimmed.contains("-----END ") {
        return Err(format!(
            "{label} must be valid PEM (-----BEGIN ... -----END ...)"
        ));
    }
    Ok(format!("{trimmed}\n"))
}

pub(crate) fn validate_host(host: &str) -> Result<String, String> {
    let h = host.trim();
    if h.is_empty() || h.len() > 253 {
        return Err("host must be 1-253 characters".into());
    }
    if h.chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '@' | '?' | '#' | '\\'))
    {
        return Err("host contains invalid characters".into());
    }
    Ok(h.to_string())
}

fn percent_encode_userinfo(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_encode_query(s: &str) -> String {
    percent_encode_userinfo(s)
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']');
    matches!(h, "localhost" | "127.0.0.1" | "::1")
}

pub(crate) fn validate_tls_inputs(raw: &TlsCertInputs) -> Result<TlsCertInputs, String> {
    let ssl_mode = match raw.ssl_mode.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(m) if valid_ssl_mode(m) => Some(m.to_string()),
        Some(_) => {
            return Err(
                "ssl_mode must be one of: disable, prefer, require, verify-ca, verify-full".into(),
            )
        }
    };
    let tls_sni = match raw.tls_sni.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(s) => Some(validate_host(s)?),
    };
    let ca_cert_pem = match raw.ca_cert_pem.as_deref() {
        None => None,
        Some(s) if s.trim().is_empty() => None,
        Some(s) => Some(validate_pem("ca_cert_pem", s)?),
    };
    let client_cert_pem = match raw.client_cert_pem.as_deref() {
        None => None,
        Some(s) if s.trim().is_empty() => None,
        Some(s) => Some(validate_pem("client_cert_pem", s)?),
    };
    let client_key_pem = match raw.client_key_pem.as_deref() {
        None => None,
        Some(s) if s.trim().is_empty() => None,
        Some(s) => Some(validate_pem("client_key_pem", s)?),
    };
    if client_cert_pem.is_some() != client_key_pem.is_some() {
        return Err("Both client certificate and client private key are required for mTLS".into());
    }
    Ok(TlsCertInputs {
        ssl_mode,
        tls_sni,
        ca_cert_pem,
        client_cert_pem,
        client_key_pem,
    })
}

/// Build a canonical URI from structured host/port/db/user/password/path fields.
pub(crate) fn build_from_fields(
    kind: SourceKind,
    host: Option<&str>,
    port: Option<u16>,
    database: Option<&str>,
    username: Option<&str>,
    password: Option<&str>,
    path: Option<&str>,
    tls: TlsCertInputs,
) -> Result<BuiltDirectConnection, String> {
    let tls = validate_tls_inputs(&tls)?;
    if kind == SourceKind::Sqlite {
        let p = path
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "SQLite requires a database file path".to_string())?;
        if p.contains('\0') || p.len() > 4096 {
            return Err("invalid SQLite file path".into());
        }
        return Ok(BuiltDirectConnection {
            uri: p.to_string(),
            database: database
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            display: ConnectionDisplayMeta {
                mode: "fields".into(),
                path: Some(p.to_string()),
                database: database
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                ..Default::default()
            },
            tls,
        });
    }

    let host = validate_host(host.unwrap_or(""))?;
    let port = port
        .or_else(|| default_port(kind))
        .ok_or("port is required")?;
    if port == 0 {
        return Err("port must be between 1 and 65535".into());
    }
    let db_clean = database
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if db_clean.is_none() && matches!(kind, SourceKind::Mongodb | SourceKind::Clickhouse) {
        return Err(format!("database is required for {}", kind.as_str()));
    }
    let user_clean = username
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let pass_clean = password.filter(|s| !s.is_empty()).map(str::to_string);
    let has_password = pass_clean.is_some();

    let ssl_mode = tls.ssl_mode.clone().unwrap_or_else(|| {
        if is_loopback_host(&host) {
            "prefer".to_string()
        } else {
            "require".to_string()
        }
    });

    let scheme = match kind {
        SourceKind::Postgres => "postgresql",
        SourceKind::Clickhouse => {
            if matches!(ssl_mode.as_str(), "require" | "verify-ca" | "verify-full") {
                "https"
            } else {
                "http"
            }
        }
        SourceKind::Mongodb => "mongodb",
        SourceKind::Neo4j => match ssl_mode.as_str() {
            "require" | "verify-ca" | "verify-full" => "bolt+s",
            _ => "bolt",
        },
        SourceKind::Sqlite => unreachable!(),
    };

    let auth = match (&user_clean, &pass_clean) {
        (Some(u), Some(p)) => format!(
            "{}:{}@",
            percent_encode_userinfo(u),
            percent_encode_userinfo(p)
        ),
        (Some(u), None) => format!("{}@", percent_encode_userinfo(u)),
        (None, Some(p)) => format!(":{}@", percent_encode_userinfo(p)),
        (None, None) => String::new(),
    };
    let host_part = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let db_path = db_clean
        .as_deref()
        .map(|d| format!("/{}", percent_encode_userinfo(d)))
        .unwrap_or_default();
    let uri = format!("{scheme}://{auth}{host_part}:{port}{db_path}");

    let mut normalized_tls = tls;
    normalized_tls.ssl_mode = Some(ssl_mode.clone());

    let display = ConnectionDisplayMeta {
        mode: "fields".into(),
        host: Some(host),
        port: Some(port),
        database: db_clean.clone(),
        username: user_clean,
        path: None,
        has_password,
        ssl_mode: Some(ssl_mode),
        tls_sni: normalized_tls.tls_sni.clone(),
        has_ca_cert: normalized_tls.ca_cert_pem.is_some(),
        has_client_cert: normalized_tls.client_cert_pem.is_some(),
        has_client_key: normalized_tls.client_key_pem.is_some(),
    };

    Ok(BuiltDirectConnection {
        uri,
        database: db_clean,
        display,
        tls: normalized_tls,
    })
}

/// Build a validated direct connection from a raw URI string (with optional TLS certs).
pub(crate) fn build_from_uri(
    kind: SourceKind,
    raw_uri: &str,
    database: Option<&str>,
    tls: TlsCertInputs,
) -> Result<BuiltDirectConnection, String> {
    let tls = validate_tls_inputs(&tls)?;
    let uri = raw_uri.trim();
    if uri.is_empty() || uri.len() > 8192 || uri.chars().any(char::is_control) {
        return Err("uri must be a non-empty string without control characters".into());
    }
    if kind != SourceKind::Sqlite && !uri.contains("://") {
        return Err(
            "uri must include a scheme (e.g. postgresql://, mongodb://, http://, bolt://)".into(),
        );
    }
    let db_clean = database
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if db_clean.is_none() && matches!(kind, SourceKind::Mongodb | SourceKind::Clickhouse) {
        return Err(format!("database is required for {}", kind.as_str()));
    }
    let display = ConnectionDisplayMeta {
        mode: "uri".into(),
        database: db_clean.clone(),
        has_password: uri.contains('@'),
        ssl_mode: tls.ssl_mode.clone(),
        tls_sni: tls.tls_sni.clone(),
        has_ca_cert: tls.ca_cert_pem.is_some(),
        has_client_cert: tls.client_cert_pem.is_some(),
        has_client_key: tls.client_key_pem.is_some(),
        ..Default::default()
    };
    Ok(BuiltDirectConnection {
        uri: uri.to_string(),
        database: db_clean,
        display,
        tls,
    })
}

/// Attach TLS/mTLS query parameters pointing at the persisted cert files in `dir`.
pub(crate) fn append_tls_query_params(
    kind: SourceKind,
    base_uri: &str,
    ssl_mode: Option<&str>,
    ca_path: Option<&Path>,
    client_cert_path: Option<&Path>,
    client_key_path: Option<&Path>,
    sni: Option<&str>,
) -> String {
    let mut params: Vec<(String, String)> = Vec::new();
    match kind {
        SourceKind::Postgres => {
            if let Some(m) = ssl_mode {
                if !base_uri.contains("sslmode=") {
                    params.push(("sslmode".into(), m.into()));
                }
            }
            if let Some(p) = ca_path {
                params.push(("sslrootcert".into(), p.to_string_lossy().into_owned()));
            }
            if let Some(p) = client_cert_path {
                params.push(("sslcert".into(), p.to_string_lossy().into_owned()));
            }
            if let Some(p) = client_key_path {
                params.push(("sslkey".into(), p.to_string_lossy().into_owned()));
            }
            if let Some(name) = sni {
                params.push(("options".into(), format!("-c ssl_sni={name}")));
            }
        }
        SourceKind::Mongodb => {
            if let Some(m) = ssl_mode {
                if matches!(m, "require" | "verify-ca" | "verify-full")
                    && !base_uri.contains("tls=")
                {
                    params.push(("tls".into(), "true".into()));
                }
            }
            if let Some(p) = ca_path {
                params.push(("tlsCAFile".into(), p.to_string_lossy().into_owned()));
            }
            if let Some(p) = client_cert_path {
                params.push((
                    "tlsCertificateKeyFile".into(),
                    p.to_string_lossy().into_owned(),
                ));
            }
        }
        _ => {}
    }
    if params.is_empty() {
        return base_uri.to_string();
    }
    let sep = if base_uri.contains('?') { '&' } else { '?' };
    let encoded: Vec<String> = params
        .into_iter()
        .map(|(k, v)| format!("{k}={}", percent_encode_query(&v)))
        .collect();
    format!("{base_uri}{sep}{}", encoded.join("&"))
}

/// Root directory under `db_path` holding server-managed UI source secrets.
pub(crate) fn managed_root(db_path: &str) -> PathBuf {
    let p = Path::new(db_path);
    let base = if p.is_dir() {
        p.to_path_buf()
    } else {
        p.parent()
            .filter(|d| !d.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    };
    base.join("source-secrets")
}

/// Tenant-scoped directory for one named source's managed secret URI and TLS certs.
pub(crate) fn secret_dir(db_path: &str, tenant: Option<&str>, name: &str) -> PathBuf {
    let mut h = Sha256::new();
    h.update(tenant.unwrap_or("__default__").as_bytes());
    let bucket: String = h.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    managed_root(db_path).join(bucket).join(name)
}

fn write_secret_file(path: &Path, content: &str) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp)
        .map_err(|e| format!("failed to write managed secret file: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("failed to secure managed secret file: {e}"))?;
    }
    f.write_all(content.as_bytes())
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("failed to sync managed secret file: {e}"))?;
    std::fs::rename(&tmp, path)
        .map_err(|e| format!("failed to commit managed secret file: {e}"))?;
    Ok(())
}

/// Atomically persist the built URI and optional TLS cert/key files into the owner-only
/// managed directory. Returns the canonical `secret.url` path.
pub(crate) fn persist_managed_secret(
    db_path: &str,
    tenant: Option<&str>,
    name: &str,
    kind: SourceKind,
    built: &BuiltDirectConnection,
) -> Result<(PathBuf, PathBuf), String> {
    let dir = secret_dir(db_path, tenant, name);
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create managed secret dir: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let ca_path = match &built.tls.ca_cert_pem {
        Some(pem) => {
            let p = dir.join("ca.pem");
            write_secret_file(&p, pem)?;
            Some(p)
        }
        None => None,
    };
    let client_cert_path = match &built.tls.client_cert_pem {
        Some(pem) => {
            let p = dir.join("client.crt");
            write_secret_file(&p, pem)?;
            Some(p)
        }
        None => None,
    };
    let client_key_path = match &built.tls.client_key_pem {
        Some(pem) => {
            let p = dir.join("client.key");
            write_secret_file(&p, pem)?;
            Some(p)
        }
        None => None,
    };
    let final_uri = append_tls_query_params(
        kind,
        &built.uri,
        built.tls.ssl_mode.as_deref(),
        ca_path.as_deref(),
        client_cert_path.as_deref(),
        client_key_path.as_deref(),
        built.tls.tls_sni.as_deref(),
    );
    let url_path = dir.join("secret.url");
    write_secret_file(&url_path, &final_uri)?;
    if let Ok(meta_json) = serde_json::to_string(&built.display) {
        let _ = write_secret_file(&dir.join("meta.json"), &meta_json);
    }
    let canon = std::fs::canonicalize(&url_path).unwrap_or(url_path);
    Ok((dir, canon))
}

static MANAGED_ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Register the canonical managed secret root once at server startup (or first direct connect).
pub(crate) fn install_managed_root(db_path: &str) {
    let root = managed_root(db_path);
    let _ = std::fs::create_dir_all(&root);
    let canon = std::fs::canonicalize(&root).unwrap_or(root);
    let _ = MANAGED_ROOT.set(canon);
}

/// Returns `true` if `path` (canonicalized) is strictly inside the server's managed secret root.
pub(crate) fn is_under_managed_root(path: &str) -> bool {
    let Some(root) = MANAGED_ROOT.get() else {
        return false;
    };
    std::fs::canonicalize(path)
        .ok()
        .is_some_and(|p| p.starts_with(root) && p != *root)
}

/// Load non-secret display metadata for a managed source registration, if present.
pub(crate) fn load_meta_for_url_file(url_file: &str) -> Option<ConnectionDisplayMeta> {
    let dir = Path::new(url_file).parent()?;
    let meta_path = dir.join("meta.json");
    if !meta_path.exists() {
        return None;
    }
    let text = std::fs::read_to_string(meta_path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Remove a source's managed secret directory (best-effort on failure/disconnect).
pub(crate) fn remove_managed_secret(db_path: &str, tenant: Option<&str>, name: &str) {
    let dir = secret_dir(db_path, tenant, name);
    if dir.exists() {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_postgres_uri_with_encoded_password_and_tls_params() {
        let built = build_from_fields(
            SourceKind::Postgres,
            Some("db.acme.com"),
            None,
            Some("analytics"),
            Some("ro_user"),
            Some("p@ss:word/1"),
            None,
            TlsCertInputs {
                ssl_mode: Some("verify-full".into()),
                tls_sni: Some("db.acme.com".into()),
                ca_cert_pem: Some(
                    "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----".into(),
                ),
                client_cert_pem: Some(
                    "-----BEGIN CERTIFICATE-----\nMIIC\n-----END CERTIFICATE-----".into(),
                ),
                client_key_pem: Some(
                    "-----BEGIN PRIVATE KEY-----\nMIIE\n-----END PRIVATE KEY-----".into(),
                ),
            },
        )
        .unwrap();
        assert_eq!(built.display.port, Some(5432));
        assert_eq!(built.display.host.as_deref(), Some("db.acme.com"));
        assert!(built.display.has_password);
        assert!(built.display.has_ca_cert);
        assert!(built.display.has_client_cert);
        assert!(built.display.has_client_key);
        assert!(built
            .uri
            .contains("ro_user:p%40ss%3Aword%2F1@db.acme.com:5432/analytics"));
        // Display meta must never contain password or PEM material
        let meta_json = serde_json::to_string(&built.display).unwrap();
        assert!(!meta_json.contains("p@ss"));
        assert!(!meta_json.contains("BEGIN PRIVATE KEY"));
    }

    #[test]
    fn mtls_requires_both_cert_and_key_and_rejects_bad_pem() {
        let err = validate_tls_inputs(&TlsCertInputs {
            client_cert_pem: Some(
                "-----BEGIN CERTIFICATE-----\nX\n-----END CERTIFICATE-----".into(),
            ),
            client_key_pem: None,
            ..Default::default()
        })
        .unwrap_err();
        assert!(err.contains("mTLS"));

        assert!(validate_pem("ca_cert_pem", "not a pem").is_err());
        assert!(validate_host("db.example.com/evil").is_err());
    }

    #[test]
    fn persists_managed_secret_and_cleans_up() {
        let tmp = std::env::temp_dir().join(format!(
            "aikoql-direct-src-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db_path = tmp.join("db").to_string_lossy().into_owned();
        let built = build_from_fields(
            SourceKind::Postgres,
            Some("127.0.0.1"),
            Some(5432),
            Some("app"),
            Some("u"),
            Some("pw"),
            None,
            TlsCertInputs {
                ca_cert_pem: Some(
                    "-----BEGIN CERTIFICATE-----\nTEST\n-----END CERTIFICATE-----".into(),
                ),
                ..Default::default()
            },
        )
        .unwrap();
        let (dir, url_path) =
            persist_managed_secret(&db_path, Some("t1"), "crm", SourceKind::Postgres, &built)
                .unwrap();
        assert!(url_path.exists());
        assert!(dir.join("ca.pem").exists());
        let saved = std::fs::read_to_string(&url_path).unwrap();
        assert!(saved.contains("sslrootcert="));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&url_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        remove_managed_secret(&db_path, Some("t1"), "crm");
        assert!(!dir.exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
