//! Apache Iceberg REST Catalog v1 (S3 / Parquet lakehouse) read-only connector.

use crate::{
    http_agent, is_safe_ident, map_sql_type, read_bounded_json, scrub_secret, validate_http_base,
    ColumnSchema, ConnectorError, TableSchema, DEFAULT_TIMEOUT,
};
use serde_json::Value;

#[derive(Clone, Debug)]
pub struct IcebergRestConfig {
    /// e.g. `https://catalog.example.com` or local Polaris/Nessie/Tabular REST endpoint.
    pub catalog_url: String,
    pub namespace: String,
    /// Optional OAuth/Bearer token loaded from `ICEBERG_TOKEN`.
    pub bearer_token: Option<String>,
}

pub struct IcebergRestConnector {
    base: String,
    namespace: String,
    token: Option<String>,
    agent: ureq::Agent,
}

impl IcebergRestConnector {
    pub fn new(cfg: IcebergRestConfig) -> Result<Self, ConnectorError> {
        let base = validate_http_base(&cfg.catalog_url)?;
        if !is_safe_ident(&cfg.namespace) {
            return Err(ConnectorError::InvalidConfig(
                "Iceberg namespace must be a safe ASCII identifier".into(),
            ));
        }
        Ok(Self {
            base,
            namespace: cfg.namespace,
            token: cfg.bearer_token,
            agent: http_agent(DEFAULT_TIMEOUT),
        })
    }

    fn get(&self, url: &str) -> Result<Value, ConnectorError> {
        let mut req = self.agent.get(url);
        if let Some(tok) = &self.token {
            req = req.set("Authorization", &format!("Bearer {tok}"));
        }
        let secrets: Vec<&str> = self.token.as_deref().into_iter().collect();
        let resp = match req.call() {
            Ok(r) => r,
            Err(ureq::Error::Status(status, r)) => {
                return Err(ConnectorError::HttpStatus {
                    status,
                    detail: scrub_secret(&r.into_string().unwrap_or_default(), &secrets),
                });
            }
            Err(e) => {
                return Err(ConnectorError::Network(scrub_secret(
                    &e.to_string(),
                    &secrets,
                )))
            }
        };
        read_bounded_json(resp, &secrets)
    }

    pub fn list_tables(&self) -> Result<Vec<String>, ConnectorError> {
        let url = format!("{}/v1/namespaces/{}/tables", self.base, self.namespace);
        let payload = self.get(&url)?;
        let ids = payload["identifiers"]
            .as_array()
            .ok_or_else(|| ConnectorError::InvalidResponse("missing identifiers array".into()))?;
        Ok(ids
            .iter()
            .filter_map(|id| id["name"].as_str().map(str::to_owned))
            .collect())
    }

    pub fn discover_table(&self, table: &str) -> Result<TableSchema, ConnectorError> {
        if !is_safe_ident(table) {
            return Err(ConnectorError::InvalidConfig(
                "Iceberg table name must be a safe ASCII identifier".into(),
            ));
        }
        let url = format!(
            "{}/v1/namespaces/{}/tables/{}",
            self.base, self.namespace, table
        );
        let payload = self.get(&url)?;
        let meta = &payload["metadata"];
        let current_schema_id = meta["current-schema-id"].as_i64();
        let schemas = meta["schemas"]
            .as_array()
            .ok_or_else(|| ConnectorError::InvalidResponse("missing metadata.schemas".into()))?;
        let active = schemas
            .iter()
            .find(|s| current_schema_id.is_some() && s["schema-id"].as_i64() == current_schema_id)
            .or_else(|| schemas.first())
            .ok_or_else(|| ConnectorError::InvalidResponse("empty metadata.schemas".into()))?;
        let fields = active["fields"]
            .as_array()
            .ok_or_else(|| ConnectorError::InvalidResponse("missing schema fields".into()))?;
        let columns = fields
            .iter()
            .map(|f| {
                let name = f["name"].as_str().unwrap_or("").to_owned();
                let st = match &f["type"] {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                let required = f["required"].as_bool().unwrap_or(false);
                ColumnSchema {
                    name,
                    canonical_type: map_sql_type(&st).to_owned(),
                    source_type: st,
                    nullable: !required,
                    in_primary_key: false,
                }
            })
            .collect();
        Ok(TableSchema {
            name: table.to_owned(),
            columns,
            primary_key: Vec::new(),
            row_count_estimate: None,
        })
    }
}
