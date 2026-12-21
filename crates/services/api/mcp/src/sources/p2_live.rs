//! Real-time connection check and schema discovery for bundled P2 connectors.
//!
//! Accepts structured per-connector parameters over `POST /api/v1/sources/p2-connect`
//! (admin only). Secrets are resolved strictly from environment variable names via
//! [`aikoql_p2_connectors::env_secret`] — plaintext credentials in request bodies are
//! refused and never logged, stored, or echoed in errors.

use crate::Kernel;
use aikoql_p2_connectors::bigquery::{BigQueryConfig, BigQueryConnector};
use aikoql_p2_connectors::databricks::{DatabricksConfig, DatabricksConnector};
use aikoql_p2_connectors::http_rest::{HttpRestConfig, HttpRestConnector};
use aikoql_p2_connectors::iceberg_s3::{IcebergRestConfig, IcebergRestConnector};
use aikoql_p2_connectors::mysql::{MySqlConfig, MySqlConnector};
use aikoql_p2_connectors::snowflake::{SnowflakeConfig, SnowflakeConnector};
use aikoql_p2_connectors::{env_secret, TableSchema};
use serde_json::{json, Value as J};

const P2_SAVED_TYPE: &str = "aikoql:p2-source-config";
const SAVED_FIELDS: &[&str] = &[
    "name",
    "kind",
    "base_url",
    "resource",
    "auth_header",
    "bearer_prefix",
    "socrata_params",
    "host",
    "port",
    "database",
    "user",
    "password_env",
    "account_url",
    "schema",
    "warehouse",
    "project_id",
    "dataset_id",
    "host_url",
    "warehouse_id",
    "catalog",
    "catalog_url",
    "namespace",
    "table",
    "token_env",
];

fn sanitized_config(args: &J, name: &str, kind: &str) -> J {
    let mut obj = serde_json::Map::new();
    for &key in SAVED_FIELDS {
        if let Some(v) = args.get(key) {
            obj.insert(key.to_string(), v.clone());
        }
    }
    obj.insert("name".into(), json!(name));
    obj.insert("kind".into(), json!(kind));
    J::Object(obj)
}

/// Persist a verified, sanitized P2 connector configuration (env var refs only).
pub(crate) fn save_p2_config(k: &Kernel, args: &J, name: &str, kind: &str) -> Result<J, String> {
    let config = sanitized_config(args, name, kind);
    let mut remember_args = json!({
        "type_name": P2_SAVED_TYPE,
        "properties": config,
    });
    for key in ["subject", "roles", "tenant"] {
        if let Some(v) = args.get(key) {
            remember_args[key] = v.clone();
        }
    }
    crate::tools::tool_remember(k, &remember_args)
}

/// List saved P2 connector configurations for the caller's tenant.
pub(crate) fn list_saved_p2_connections(k: &Kernel, args: &J) -> Result<J, String> {
    let subject = crate::session::subject_of(args);
    let page = k
        .type_koids_page(P2_SAVED_TYPE, None, 200)
        .map_err(|e| e.to_string())?;
    let mut items = Vec::new();
    for id in page.koids {
        let Ok(ko) = k.get(&subject, &id) else {
            continue;
        };
        if ko.metadata.tenant.as_deref() != subject.tenant.as_deref() {
            continue;
        }
        let mut entry = serde_json::Map::new();
        entry.insert("koid".into(), json!(ko.koid.to_hex()));
        for (kname, val) in &ko.properties {
            let jv = match val {
                crate::Value::Text(s) => json!(s),
                crate::Value::Int(i) => json!(i),
                crate::Value::Float(f) => json!(f),
                crate::Value::Bool(b) => json!(b),
                _ => continue,
            };
            entry.insert(kname.clone(), jv);
        }
        items.push(J::Object(entry));
    }
    Ok(json!({ "saved": items }))
}

/// Remove a saved P2 connector configuration by `koid`.
/// Verifies both `type_name == P2_SAVED_TYPE` and matching tenant BEFORE deleting,
/// so arbitrary knowledge objects can never be deleted via this endpoint.
pub(crate) fn remove_saved_p2_connection(k: &Kernel, args: &J) -> Result<J, String> {
    let hex = req_str(args, "koid")?;
    let id = aikoql_kernel::KOID::from_hex(hex)
        .map_err(|_| "bad argument: invalid koid".to_string())?;
    let subject = crate::session::subject_of(args);
    let ko = k
        .get(&subject, &id)
        .map_err(|_| "NOT_FOUND: saved P2 connection not found".to_string())?;
    if ko.metadata.type_name != P2_SAVED_TYPE
        || ko.metadata.tenant.as_deref() != subject.tenant.as_deref()
    {
        return Err("NOT_FOUND: saved P2 connection not found".to_string());
    }
    let mut forget_args = json!({ "koid": hex });
    for key in ["subject", "roles", "tenant"] {
        if let Some(v) = args.get(key) {
            forget_args[key] = v.clone();
        }
    }
    crate::tools::tool_forget(k, &forget_args)?;
    Ok(json!({ "removed": true, "koid": hex }))
}

fn req_str<'a>(args: &'a J, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(J::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("bad argument: {key} is required"))
}

fn opt_str<'a>(args: &'a J, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(J::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn refuse_literal_secret(args: &J) -> Result<(), String> {
    if let Some(obj) = args.as_object() {
        for (k, _) in obj {
            let lower = k.to_ascii_lowercase();
            let is_env_ref = lower == "token_env" || lower == "password_env";
            if !is_env_ref
                && (matches!(
                    lower.as_str(),
                    "password"
                        | "passwd"
                        | "pwd"
                        | "token"
                        | "bearer_token"
                        | "auth_token"
                        | "access_token"
                        | "secret"
                        | "client_secret"
                        | "api_key"
                        | "apikey"
                        | "authorization"
                        | "private_key"
                ) || lower.contains("secret")
                    || lower.contains("password")
                    || lower.contains("token"))
            {
                return Err(format!(
                    "bad argument: plaintext '{k}' is refused; pass an env var name (e.g. token_env / password_env)"
                ));
            }
        }
    }
    // Refuse secret-like query parameters in resource paths so secrets are never persisted.
    if let Some(res) = args.get("resource").and_then(J::as_str) {
        if let Some((_, query)) = res.split_once('?') {
            for pair in query.split('&') {
                let key = pair.split('=').next().unwrap_or("").to_ascii_lowercase();
                if matches!(
                    key.as_str(),
                    "api_key"
                        | "apikey"
                        | "token"
                        | "access_token"
                        | "key"
                        | "secret"
                        | "password"
                        | "sig"
                        | "signature"
                ) {
                    return Err(format!(
                        "bad argument: secret-like query parameter '{key}' in resource is refused"
                    ));
                }
            }
        }
    }
    Ok(())
}

fn tables_summary(tables: &[TableSchema]) -> J {
    json!(tables
        .iter()
        .map(|t| json!({
            "name": t.name,
            "columns": t.columns.len(),
            "primary_key": t.primary_key,
            "row_count_estimate": t.row_count_estimate,
            "schema": t,
        }))
        .collect::<Vec<_>>())
}

/// `POST /api/v1/sources/p2-connect` — validate config, resolve env secrets, and run
/// a live read-only ping / schema discovery against a bundled P2 connector.
pub(crate) fn test_p2_connection(args: &J) -> Result<J, String> {
    refuse_literal_secret(args)?;
    let kind = req_str(args, "kind")?;
    let name = opt_str(args, "name").unwrap_or(kind);

    match kind {
        "http_rest" => {
            let base_url = req_str(args, "base_url")?;
            let resource = opt_str(args, "resource").unwrap_or("");
            let auth_header = opt_str(args, "auth_header").map(str::to_owned);
            let auth_token = match opt_str(args, "token_env") {
                Some(env_name) => Some(env_secret(env_name).map_err(|e| e.to_string())?),
                None => None,
            };
            let bearer_prefix = args
                .get("bearer_prefix")
                .and_then(J::as_bool)
                .unwrap_or(true);
            let socrata_params = args
                .get("socrata_params")
                .and_then(J::as_bool)
                .unwrap_or(false);
            let conn = HttpRestConnector::new(HttpRestConfig {
                base_url: base_url.to_owned(),
                auth_header,
                auth_token,
                bearer_prefix,
                socrata_params,
            })
            .map_err(|e| e.to_string())?;
            let schema = conn
                .discover_resource(resource, 5)
                .map_err(|e| e.to_string())?;
            Ok(json!({
                "connected": true,
                "name": name,
                "kind": kind,
                "tables": tables_summary(&[schema]),
                "message": format!("Connected to http_rest endpoint and inferred schema for '{}'.", if resource.is_empty() { base_url } else { resource }),
            }))
        }
        "mysql" => {
            let host = req_str(args, "host")?;
            let port = match args.get("port") {
                None | Some(J::Null) => 3306,
                Some(v) => v
                    .as_u64()
                    .and_then(|p| u16::try_from(p).ok())
                    .filter(|&p| p >= 1)
                    .ok_or_else(|| "bad argument: port must be an integer in 1..=65535".to_string())?,
            };
            let database = req_str(args, "database")?;
            let user = req_str(args, "user")?;
            let password_env = opt_str(args, "password_env").unwrap_or("MYSQL_PASSWORD");
            let password = env_secret(password_env).map_err(|e| e.to_string())?;
            let conn = MySqlConnector::connect(MySqlConfig {
                host: host.to_owned(),
                port,
                database: database.to_owned(),
                user: user.to_owned(),
                password,
            })
            .map_err(|e| e.to_string())?;
            let tables = conn.discover_tables().map_err(|e| e.to_string())?;
            Ok(json!({
                "connected": true,
                "name": name,
                "kind": kind,
                "tables": tables_summary(&tables),
                "message": format!("Connected to MySQL '{database}' and discovered {} table(s).", tables.len()),
            }))
        }
        "snowflake" => {
            let account_url = req_str(args, "account_url")?;
            let database = req_str(args, "database")?;
            let schema = opt_str(args, "schema").unwrap_or("PUBLIC");
            let warehouse = req_str(args, "warehouse")?;
            let token_env = opt_str(args, "token_env").unwrap_or("SNOWFLAKE_TOKEN");
            let bearer_token = env_secret(token_env).map_err(|e| e.to_string())?;
            let conn = SnowflakeConnector::new(SnowflakeConfig {
                account_url: account_url.to_owned(),
                database: database.to_owned(),
                schema: schema.to_owned(),
                warehouse: warehouse.to_owned(),
                bearer_token,
            })
            .map_err(|e| e.to_string())?;
            if let Some(table) = opt_str(args, "table") {
                let ts = conn.discover_table(table).map_err(|e| e.to_string())?;
                Ok(json!({
                    "connected": true,
                    "name": name,
                    "kind": kind,
                    "tables": tables_summary(&[ts]),
                    "message": format!("Connected to Snowflake '{database}.{schema}' and discovered table '{table}'."),
                }))
            } else {
                let _ = conn
                    .execute_statement("SELECT 1 AS ok", None)
                    .map_err(|e| e.to_string())?;
                Ok(json!({
                    "connected": true,
                    "name": name,
                    "kind": kind,
                    "tables": [],
                    "message": format!("Connected to Snowflake '{database}.{schema}' (SELECT 1 succeeded)."),
                }))
            }
        }
        "bigquery" => {
            let base_url = opt_str(args, "base_url").unwrap_or("https://bigquery.googleapis.com");
            let project_id = req_str(args, "project_id")?;
            let dataset_id = req_str(args, "dataset_id")?;
            let token_env = opt_str(args, "token_env").unwrap_or("BIGQUERY_TOKEN");
            let bearer_token = env_secret(token_env).map_err(|e| e.to_string())?;
            let conn = BigQueryConnector::new(BigQueryConfig {
                base_url: base_url.to_owned(),
                project_id: project_id.to_owned(),
                dataset_id: dataset_id.to_owned(),
                bearer_token,
            })
            .map_err(|e| e.to_string())?;
            if let Some(table) = opt_str(args, "table") {
                let ts = conn.discover_table(table).map_err(|e| e.to_string())?;
                Ok(json!({
                    "connected": true,
                    "name": name,
                    "kind": kind,
                    "tables": tables_summary(&[ts]),
                    "message": format!("Connected to BigQuery '{project_id}.{dataset_id}' and discovered table '{table}'."),
                }))
            } else {
                let _ = conn.query("SELECT 1 AS ok", 1).map_err(|e| e.to_string())?;
                Ok(json!({
                    "connected": true,
                    "name": name,
                    "kind": kind,
                    "tables": [],
                    "message": format!("Connected to BigQuery '{project_id}.{dataset_id}' (SELECT 1 succeeded)."),
                }))
            }
        }
        "databricks" => {
            let host_url = req_str(args, "host_url")?;
            let warehouse_id = req_str(args, "warehouse_id")?;
            let catalog = req_str(args, "catalog")?;
            let schema = opt_str(args, "schema").unwrap_or("default");
            let token_env = opt_str(args, "token_env").unwrap_or("DATABRICKS_TOKEN");
            let bearer_token = env_secret(token_env).map_err(|e| e.to_string())?;
            let conn = DatabricksConnector::new(DatabricksConfig {
                host_url: host_url.to_owned(),
                warehouse_id: warehouse_id.to_owned(),
                catalog: catalog.to_owned(),
                schema: schema.to_owned(),
                bearer_token,
            })
            .map_err(|e| e.to_string())?;
            if let Some(table) = opt_str(args, "table") {
                let ts = conn.discover_table(table).map_err(|e| e.to_string())?;
                Ok(json!({
                    "connected": true,
                    "name": name,
                    "kind": kind,
                    "tables": tables_summary(&[ts]),
                    "message": format!("Connected to Databricks '{catalog}.{schema}' and discovered table '{table}'."),
                }))
            } else {
                let _ = conn
                    .execute_sql("SELECT 1 AS ok", 1)
                    .map_err(|e| e.to_string())?;
                Ok(json!({
                    "connected": true,
                    "name": name,
                    "kind": kind,
                    "tables": [],
                    "message": format!("Connected to Databricks '{catalog}.{schema}' (SELECT 1 succeeded)."),
                }))
            }
        }
        "iceberg_s3" => {
            let catalog_url = req_str(args, "catalog_url")?;
            let namespace = req_str(args, "namespace")?;
            let bearer_token = match opt_str(args, "token_env") {
                Some(env_name) => Some(env_secret(env_name).map_err(|e| e.to_string())?),
                None => None,
            };
            let conn = IcebergRestConnector::new(IcebergRestConfig {
                catalog_url: catalog_url.to_owned(),
                namespace: namespace.to_owned(),
                bearer_token,
            })
            .map_err(|e| e.to_string())?;
            let table_names = conn.list_tables().map_err(|e| e.to_string())?;
            Ok(json!({
                "connected": true,
                "name": name,
                "kind": kind,
                "table_names": table_names,
                "message": format!("Connected to Iceberg REST namespace '{namespace}' and listed {} table(s).", table_names.len()),
            }))
        }
        "sqlserver" | "oracle" => Err(format!(
            "connector '{kind}' is contract/discovery-SQL only (no live driver bundled in this build)"
        )),
        other => Err(format!("bad argument: unknown P2 connector kind '{other}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn refuses_plaintext_secrets_and_contract_only_kinds() {
        let err = test_p2_connection(&json!({
            "kind": "snowflake",
            "account_url": "https://example.snowflakecomputing.com",
            "token": "literal-secret"
        }))
        .unwrap_err();
        assert!(err.contains("plaintext 'token' is refused"), "{err}");

        let err = test_p2_connection(&json!({ "kind": "oracle" })).unwrap_err();
        assert!(err.contains("contract/discovery-SQL only"), "{err}");

        let err = test_p2_connection(&json!({ "kind": "sqlserver" })).unwrap_err();
        assert!(err.contains("contract/discovery-SQL only"), "{err}");
    }

    #[test]
    fn missing_env_var_fails_cleanly_naming_only_the_var() {
        let err = test_p2_connection(&json!({
            "kind": "snowflake",
            "account_url": "https://example.snowflakecomputing.com",
            "database": "db",
            "warehouse": "wh",
            "token_env": "AIKOQL_TEST_DEFINITELY_MISSING_TOKEN_XYZ"
        }))
        .unwrap_err();
        assert!(
            err.contains("AIKOQL_TEST_DEFINITELY_MISSING_TOKEN_XYZ"),
            "{err}"
        );
    }

    #[test]
    fn http_rest_connects_live_and_infers_schema() {
        std::env::set_var("AIKOQL_ALLOW_PRIVATE_CONNECTOR_URLS", "1");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let body = r#"[{"id": 1, "name": "Acme", "active": true}]"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let res = test_p2_connection(&json!({
            "kind": "http_rest",
            "name": "mock_rest",
            "base_url": format!("http://{addr}"),
            "resource": "customers"
        }))
        .unwrap();

        assert_eq!(res["connected"], true);
        assert_eq!(res["kind"], "http_rest");
        assert_eq!(res["tables"][0]["columns"], 3);
        let _ = handle.join();
    }
}
