//! P2 external data connectors for AIKOQL.
//!
//! Every connector in this crate obeys the same safety invariants:
//! - Strictly read-only discovery and bounded row reads.
//! - Credentials are read from environment variable references (never in URLs,
//!   logs, or error strings) and scrubbed from every error message.
//! - Response bodies are capped at [`MAX_BODY`] bytes before JSON parsing.
//! - Identifiers are validated fail-closed before quoting into any query.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Read;
use std::time::Duration;

pub mod bigquery;
pub mod cdc;
pub mod databricks;
pub mod http_rest;
pub mod iceberg_s3;
pub mod mysql;
pub mod oracle;
pub mod snowflake;
pub mod sqlserver;

/// Maximum accepted HTTP response body size (8 MiB).
pub const MAX_BODY: usize = 8 * 1024 * 1024;
/// Default HTTP request timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// Default maximum rows per bounded read.
pub const DEFAULT_MAX_ROWS: usize = 10_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnSchema {
    pub name: String,
    pub source_type: String,
    pub canonical_type: String,
    pub nullable: bool,
    pub in_primary_key: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableSchema {
    pub name: String,
    pub columns: Vec<ColumnSchema>,
    pub primary_key: Vec<String>,
    pub row_count_estimate: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectorError {
    InvalidConfig(String),
    MissingEnv(String),
    DriverUnavailable(String),
    Network(String),
    HttpStatus { status: u16, detail: String },
    TooLarge(usize),
    InvalidResponse(String),
    QueryFailed(String),
}

impl std::fmt::Display for ConnectorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidConfig(m) => write!(f, "invalid connector config: {m}"),
            Self::MissingEnv(v) => write!(f, "missing required credential env var: {v}"),
            Self::DriverUnavailable(m) => write!(f, "driver unavailable: {m}"),
            Self::Network(m) => write!(f, "network error: {m}"),
            Self::HttpStatus { status, detail } => write!(f, "HTTP {status}: {detail}"),
            Self::TooLarge(n) => write!(f, "response exceeded MAX_BODY ({n} > {MAX_BODY} bytes)"),
            Self::InvalidResponse(m) => write!(f, "invalid response: {m}"),
            Self::QueryFailed(m) => write!(f, "query failed: {m}"),
        }
    }
}

impl std::error::Error for ConnectorError {}

/// Remove any credential value from an error string before returning it.
pub fn scrub_secret(msg: &str, secrets: &[&str]) -> String {
    let mut out = msg.to_owned();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "[REDACTED]");
        }
    }
    out
}

/// Resolve a non-empty environment variable value by reference name.
pub fn env_secret(var_name: &str) -> Result<String, ConnectorError> {
    if var_name.trim().is_empty() || var_name != var_name.trim() || !is_safe_ident(var_name) {
        return Err(ConnectorError::InvalidConfig(
            "credential env var name must be an ASCII identifier".into(),
        ));
    }
    std::env::var(var_name)
        .ok()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| ConnectorError::MissingEnv(var_name.to_owned()))
}

/// Validate an HTTP/HTTPS base URL (no embedded credentials, no whitespace).
pub fn validate_http_base(raw: &str) -> Result<String, ConnectorError> {
    let trimmed = raw.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .ok_or_else(|| {
            ConnectorError::InvalidConfig("endpoint URL must start with https:// or http://".into())
        })?;
    if rest.is_empty() || rest.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(ConnectorError::InvalidConfig(
            "endpoint URL is empty or contains whitespace".into(),
        ));
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.contains('@') {
        return Err(ConnectorError::InvalidConfig(
            "credentials must never be embedded in endpoint URLs; use an env var ref".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Strict ASCII identifier check for SQL table/column/schema/env names.
pub fn is_safe_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    s.len() <= 128 && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Read an HTTP response body with a hard [`MAX_BODY`] byte cap before parsing JSON.
pub fn read_bounded_json(resp: ureq::Response, secrets: &[&str]) -> Result<Value, ConnectorError> {
    let mut buf = Vec::new();
    let mut reader = resp.into_reader().take((MAX_BODY + 1) as u64);
    reader
        .read_to_end(&mut buf)
        .map_err(|e| ConnectorError::Network(scrub_secret(&e.to_string(), secrets)))?;
    if buf.len() > MAX_BODY {
        return Err(ConnectorError::TooLarge(buf.len()));
    }
    serde_json::from_slice(&buf)
        .map_err(|e| ConnectorError::InvalidResponse(scrub_secret(&e.to_string(), secrets)))
}

/// Convert a JSON value to an AIKOQL canonical type label.
pub fn infer_json_type(v: &Value) -> &'static str {
    match v {
        Value::Bool(_) => "Bool",
        Value::Number(n) if n.is_i64() || n.is_u64() => "Int",
        Value::Number(_) => "Float",
        Value::String(_) => "Text",
        Value::Array(_) | Value::Object(_) => "Json",
        Value::Null => "Text",
    }
}

/// Map a SQL-ish data type string to AIKOQL's canonical type vocabulary.
pub fn map_sql_type(raw: &str) -> &'static str {
    let up = raw.trim().to_ascii_uppercase();
    if up.contains("BOOL") {
        "Bool"
    } else if up.contains("INT") || up == "SERIAL" || up == "BIGSERIAL" {
        "Int"
    } else if up.contains("FLOAT")
        || up.contains("DOUBLE")
        || up.contains("REAL")
        || up.contains("DECIMAL")
        || up.contains("NUMERIC")
        || up.contains("NUMBER")
    {
        "Float"
    } else if up.contains("TIMESTAMP") || up.contains("DATETIME") {
        "DateTime"
    } else if up == "DATE" {
        "Date"
    } else if up.contains("JSON")
        || up.contains("VARIANT")
        || up.contains("ARRAY")
        || up.contains("MAP")
        || up.contains("STRUCT")
    {
        "Json"
    } else {
        "Text"
    }
}

/// Build a `ureq::Agent` with bounded timeout.
pub fn http_agent(timeout: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new().timeout(timeout).build()
}

/// Convert a generic JSON object row into a sorted map.
pub fn json_obj_to_row(obj: &serde_json::Map<String, Value>) -> BTreeMap<String, Value> {
    obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// Shared catalog descriptor returned by `list_p2_connectors()`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ConnectorDescriptor {
    pub kind: &'static str,
    pub protocol: &'static str,
    pub live_driver_bundled: bool,
    pub required_env: &'static [&'static str],
    pub supports_incremental_watermark: bool,
}

/// Machine-readable manifest of all P2 connectors in this crate.
pub fn list_p2_connectors() -> Vec<ConnectorDescriptor> {
    vec![
        ConnectorDescriptor {
            kind: "http_rest",
            protocol: "HTTP/HTTPS JSON (Socrata / REST)",
            live_driver_bundled: true,
            required_env: &["optional bearer/app token env var"],
            supports_incremental_watermark: true,
        },
        ConnectorDescriptor {
            kind: "mysql",
            protocol: "MySQL / MariaDB wire protocol (mysql 28)",
            live_driver_bundled: true,
            required_env: &["MYSQL_URL or MYSQL_PASSWORD env var"],
            supports_incremental_watermark: true,
        },
        ConnectorDescriptor {
            kind: "snowflake",
            protocol: "Snowflake SQL REST API v2",
            live_driver_bundled: true,
            required_env: &["SNOWFLAKE_TOKEN"],
            supports_incremental_watermark: true,
        },
        ConnectorDescriptor {
            kind: "bigquery",
            protocol: "Google BigQuery REST API v2",
            live_driver_bundled: true,
            required_env: &["BIGQUERY_TOKEN"],
            supports_incremental_watermark: true,
        },
        ConnectorDescriptor {
            kind: "databricks",
            protocol: "Databricks SQL Statement Execution API 2.0",
            live_driver_bundled: true,
            required_env: &["DATABRICKS_TOKEN"],
            supports_incremental_watermark: true,
        },
        ConnectorDescriptor {
            kind: "iceberg_s3",
            protocol: "Apache Iceberg REST Catalog v1 (S3/Parquet tables)",
            live_driver_bundled: true,
            required_env: &["optional ICEBERG_TOKEN env var"],
            supports_incremental_watermark: true,
        },
        ConnectorDescriptor {
            kind: "sqlserver",
            protocol: "SQL Server TDS (contract + discovery SQL)",
            live_driver_bundled: false,
            required_env: &["SQLSERVER_PASSWORD"],
            supports_incremental_watermark: true,
        },
        ConnectorDescriptor {
            kind: "oracle",
            protocol: "Oracle OCI/ODPI-C (contract + discovery SQL)",
            live_driver_bundled: false,
            required_env: &["ORACLE_PASSWORD"],
            supports_incremental_watermark: true,
        },
    ]
}
