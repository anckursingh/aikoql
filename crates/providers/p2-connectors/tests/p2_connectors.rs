use aikoql_p2_connectors::{
    bigquery::{BigQueryConfig, BigQueryConnector},
    cdc::{CursorState, SyncMode},
    databricks::{DatabricksConfig, DatabricksConnector},
    http_rest::{HttpRestConfig, HttpRestConnector},
    iceberg_s3::{IcebergRestConfig, IcebergRestConnector},
    list_p2_connectors, mysql, oracle, scrub_secret,
    snowflake::{SnowflakeConfig, SnowflakeConnector},
    sqlserver, validate_http_base, ConnectorError,
};
use serde_json::json;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

static PRIVATE_URLS: std::sync::Once = std::sync::Once::new();

fn spawn_one_shot_http(status: &str, body: String) -> String {
    // Every local-HTTP test in this integration binary needs the same flag.
    PRIVATE_URLS.call_once(|| std::env::set_var("AIKOQL_ALLOW_PRIVATE_CONNECTOR_URLS", "1"));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let status_owned = status.to_owned();
    thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(200)));
            let mut buf = [0u8; 4096];
            let mut req = Vec::new();
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        req.extend_from_slice(&buf[..n]);
                        let s = String::from_utf8_lossy(&req);
                        if let Some(hdr_end) = s.find("\r\n\r\n") {
                            let body_len = req.len() - (hdr_end + 4);
                            let expected = s[..hdr_end]
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse::<usize>().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            if body_len >= expected {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let resp = format!(
                "HTTP/1.1 {status_owned}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            let _ = stream.shutdown(std::net::Shutdown::Write);
            // Wait briefly for client to read before dropping the socket (avoids Windows RST).
            let _ = stream.read(&mut buf);
        }
    });
    format!("http://{addr}")
}

#[test]
fn http_rest_discovers_and_reads_json_rows() {
    let url = spawn_one_shot_http(
        "200 OK",
        json!([{"id": 1, "name": "Alpha", "active": true}]).to_string(),
    );
    let conn = HttpRestConnector::new(HttpRestConfig {
        base_url: url,
        auth_header: Some("X-App-Token".into()),
        auth_token: Some("secret-tok".into()),
        bearer_prefix: false,
        socrata_params: true,
    })
    .unwrap();
    let schema = conn.discover_resource("dataset.json", 10).unwrap();
    assert_eq!(schema.columns.len(), 3);
    assert!(schema
        .columns
        .iter()
        .any(|c| c.name == "id" && c.canonical_type == "Int"));
    assert!(schema
        .columns
        .iter()
        .any(|c| c.name == "active" && c.canonical_type == "Bool"));
}

#[test]
fn snowflake_discovers_table_over_rest_v2() {
    let url = spawn_one_shot_http(
        "200 OK",
        json!({
            "resultSetMetaData": {
                "rowType": [
                    {"name": "COLUMN_NAME", "type": "TEXT", "nullable": false},
                    {"name": "DATA_TYPE", "type": "TEXT", "nullable": false},
                    {"name": "IS_NULLABLE", "type": "TEXT", "nullable": false}
                ]
            },
            "data": [["USER_ID", "NUMBER", "NO"], ["EMAIL", "VARCHAR", "YES"]]
        })
        .to_string(),
    );
    let conn = SnowflakeConnector::new(SnowflakeConfig {
        account_url: url,
        database: "ANALYTICS".into(),
        schema: "PUBLIC".into(),
        warehouse: "WH_XS".into(),
        bearer_token: "sf-secret".into(),
    })
    .unwrap();
    let schema = conn.discover_table("USERS").unwrap();
    assert_eq!(schema.columns.len(), 2);
    assert_eq!(schema.columns[0].canonical_type, "Float");
    assert!(!schema.columns[0].nullable);
}

#[test]
fn bigquery_discovers_table_over_rest_v2() {
    let url = spawn_one_shot_http(
        "200 OK",
        json!({
            "numRows": "42",
            "schema": {
                "fields": [
                    {"name": "id", "type": "INT64", "mode": "REQUIRED"},
                    {"name": "payload", "type": "JSON", "mode": "NULLABLE"}
                ]
            }
        })
        .to_string(),
    );
    let conn = BigQueryConnector::new(BigQueryConfig {
        base_url: url,
        project_id: "demo-proj".into(),
        dataset_id: "civic".into(),
        bearer_token: "bq-secret".into(),
    })
    .unwrap();
    let schema = conn.discover_table("events").unwrap();
    assert_eq!(schema.row_count_estimate, Some(42));
    assert_eq!(schema.columns[0].canonical_type, "Int");
    assert_eq!(schema.columns[1].canonical_type, "Json");
}

#[test]
fn databricks_discovers_table_over_sql_api() {
    let url = spawn_one_shot_http(
        "200 OK",
        json!({
            "manifest": {
                "schema": {
                    "columns": [
                        {"name": "col_name", "type_name": "STRING"},
                        {"name": "data_type", "type_name": "STRING"}
                    ]
                }
            },
            "result": {
                "data_array": [
                    ["order_id", "bigint"],
                    ["created_at", "timestamp"],
                    ["# Partition Information", ""]
                ]
            }
        })
        .to_string(),
    );
    let conn = DatabricksConnector::new(DatabricksConfig {
        host_url: url,
        warehouse_id: "wh123".into(),
        catalog: "main".into(),
        schema: "sales".into(),
        bearer_token: "dbx-secret".into(),
    })
    .unwrap();
    let schema = conn.discover_table("orders").unwrap();
    assert_eq!(schema.columns.len(), 2);
    assert_eq!(schema.columns[0].canonical_type, "Int");
    assert_eq!(schema.columns[1].canonical_type, "DateTime");
}

#[test]
fn iceberg_rest_discovers_table_schema() {
    let url = spawn_one_shot_http(
        "200 OK",
        json!({
            "metadata": {
                "current-schema-id": 1,
                "schemas": [
                    {
                        "schema-id": 1,
                        "fields": [
                            {"id": 1, "name": "lot_id", "required": true, "type": "long"},
                            {"id": 2, "name": "note", "required": false, "type": "string"}
                        ]
                    }
                ]
            }
        })
        .to_string(),
    );
    let conn = IcebergRestConnector::new(IcebergRestConfig {
        catalog_url: url,
        namespace: "nyc".into(),
        bearer_token: Some("ice-tok".into()),
    })
    .unwrap();
    let schema = conn.discover_table("tax_lots").unwrap();
    assert_eq!(schema.columns.len(), 2);
    assert!(!schema.columns[0].nullable);
    assert!(schema.columns[1].nullable);
}

#[test]
fn sql_builders_cdc_cursor_and_secret_scrubbing_fail_closed() {
    assert!(validate_http_base("https://user:pass@example.com").is_err());
    assert_eq!(
        scrub_secret("boom secret123!", &["secret123"]),
        "boom [REDACTED]!"
    );
    assert_eq!(
        mysql::build_read_sql("app", "users").unwrap(),
        "SELECT * FROM `app`.`users` LIMIT ? OFFSET ?"
    );
    assert!(mysql::build_read_sql("app; DROP TABLE x", "users").is_err());
    assert!(sqlserver::read_table_sql("dbo", "orders", 100)
        .unwrap()
        .contains("[dbo].[orders]"));
    assert!(sqlserver::discovery_columns_sql("dbo; --").is_err());
    assert!(oracle::read_table_sql("HR", "EMPLOYEES", 50)
        .unwrap()
        .contains("FETCH FIRST 50 ROWS ONLY"));
    assert!(oracle::discovery_columns_sql("HR' OR 1=1").is_err());

    let mut cursor = CursorState {
        source: "mysql".into(),
        container: "orders".into(),
        watermark_column: Some("updated_at".into()),
        ..CursorState::default()
    };
    cursor.advance_watermark("2026-12-01T00:00:00Z").unwrap();
    cursor.advance_watermark("2026-12-02T00:00:00Z").unwrap();
    assert!(cursor.advance_watermark("2026-11-30T00:00:00Z").is_err());

    assert!(SyncMode::Incremental {
        watermark_column: "updated_at".into(),
        since: Some("2026-12-01".into()),
    }
    .validate()
    .is_ok());
    assert!(SyncMode::Incremental {
        watermark_column: "bad; col".into(),
        since: None,
    }
    .validate()
    .is_err());

    assert_eq!(list_p2_connectors().len(), 8);
    let ss = sqlserver::SqlServerConnector::new(sqlserver::SqlServerConfig {
        host: "localhost".into(),
        port: 1433,
        database: "master".into(),
        schema: "dbo".into(),
        user: "sa".into(),
        password_env: "SQLSERVER_PASSWORD".into(),
    })
    .unwrap();
    assert!(matches!(
        ss.discover_tables(),
        Err(ConnectorError::DriverUnavailable(_))
    ));
}
