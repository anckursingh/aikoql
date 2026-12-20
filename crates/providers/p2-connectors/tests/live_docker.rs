//! Live Docker / HTTP integration tests for `aikoql-p2-connectors`.
//! Run with:
//! `cargo test -p aikoql-p2-connectors --test live_docker -- --ignored --nocapture`

use aikoql_p2_connectors::{
    http_rest::{HttpRestConfig, HttpRestConnector},
    iceberg_s3::{IcebergRestConfig, IcebergRestConnector},
    mysql::{MySqlConfig, MySqlConnector},
};

#[test]
#[ignore]
fn live_mysql_discovers_and_reads_table() {
    let host = std::env::var("MYSQL_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port: u16 = std::env::var("MYSQL_PORT")
        .unwrap_or_else(|_| "53306".into())
        .parse()
        .unwrap();
    let database = std::env::var("MYSQL_DATABASE").unwrap_or_else(|_| "nyc_demo".into());
    let user = std::env::var("MYSQL_USER").unwrap_or_else(|_| "root".into());
    let password = std::env::var("MYSQL_PASSWORD").unwrap_or_else(|_| "testpass".into());

    let conn = MySqlConnector::connect(MySqlConfig {
        host,
        port,
        database,
        user,
        password,
    })
    .unwrap();
    let tables = conn.discover_tables().unwrap();
    let agencies = tables
        .iter()
        .find(|t| t.name == "agencies")
        .expect("agencies table discovered");
    assert_eq!(agencies.primary_key, vec!["agency_id"]);
    assert!(agencies.columns.len() >= 3);

    let rows = conn.read_table("agencies", 10, 0).unwrap();
    assert_eq!(rows.len(), 2);
    println!(
        "live_mysql OK: tables={}, rows={}",
        tables.len(),
        rows.len()
    );
}

#[test]
#[ignore]
fn live_iceberg_rest_lists_and_discovers_table() {
    let catalog_url =
        std::env::var("ICEBERG_CATALOG_URL").unwrap_or_else(|_| "http://127.0.0.1:58181".into());
    let namespace = std::env::var("ICEBERG_NAMESPACE").unwrap_or_else(|_| "nyc".into());
    let conn = IcebergRestConnector::new(IcebergRestConfig {
        catalog_url,
        namespace,
        bearer_token: std::env::var("ICEBERG_TOKEN").ok(),
    })
    .unwrap();
    let tables = conn.list_tables().unwrap();
    assert!(tables.iter().any(|t| t == "tax_lots"), "{tables:?}");
    let schema = conn.discover_table("tax_lots").unwrap();
    assert_eq!(schema.columns.len(), 3);
    assert!(!schema.columns[0].nullable);
    println!(
        "live_iceberg_rest OK: tables={tables:?}, cols={}",
        schema.columns.len()
    );
}

#[test]
#[ignore]
fn live_http_rest_reads_docker_endpoint() {
    let base_url =
        std::env::var("HTTP_REST_URL").unwrap_or_else(|_| "http://127.0.0.1:58181/v1".into());
    let resource = std::env::var("HTTP_REST_RESOURCE").unwrap_or_else(|_| "config".into());
    let conn = HttpRestConnector::new(HttpRestConfig {
        base_url,
        auth_header: None,
        auth_token: None,
        bearer_prefix: false,
        socrata_params: false,
    })
    .unwrap();
    let schema = conn.discover_resource(&resource, 5).unwrap();
    assert!(!schema.columns.is_empty(), "{schema:?}");
    println!("live_http_rest (Docker) OK: cols={}", schema.columns.len());
}

#[test]
#[ignore]
fn live_http_rest_reads_nyc_socrata() {
    let conn = HttpRestConnector::new(HttpRestConfig {
        base_url: "https://data.cityofnewyork.us/resource".into(),
        auth_header: std::env::var("SOCRATA_APP_TOKEN")
            .ok()
            .map(|_| "X-App-Token".into()),
        auth_token: std::env::var("SOCRATA_APP_TOKEN").ok(),
        bearer_prefix: false,
        socrata_params: true,
    })
    .unwrap();
    let schema = conn.discover_resource("erm2-nwe9.json", 5).unwrap();
    assert!(schema.columns.len() >= 5, "{schema:?}");
    println!(
        "live_http_rest (NYC Open Data Socrata) OK: cols={}",
        schema.columns.len()
    );
}
