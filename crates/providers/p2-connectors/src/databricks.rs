//! Databricks SQL Statement Execution REST API 2.0 read-only connector (`ureq`).

use crate::{
    http_agent, is_safe_ident, map_sql_type, read_bounded_json, scrub_secret, validate_http_base,
    ColumnSchema, ConnectorError, TableSchema, DEFAULT_TIMEOUT,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct DatabricksConfig {
    /// e.g. `https://<workspace>.cloud.databricks.com`
    pub host_url: String,
    pub warehouse_id: String,
    pub catalog: String,
    pub schema: String,
    /// Personal Access Token / OAuth token loaded from `DATABRICKS_TOKEN`.
    pub bearer_token: String,
}

pub struct DatabricksConnector {
    base: String,
    warehouse_id: String,
    catalog: String,
    schema: String,
    token: String,
    agent: ureq::Agent,
}

impl DatabricksConnector {
    pub fn new(cfg: DatabricksConfig) -> Result<Self, ConnectorError> {
        let base = validate_http_base(&cfg.host_url)?;
        if cfg.warehouse_id.trim().is_empty()
            || !is_safe_ident(&cfg.catalog)
            || !is_safe_ident(&cfg.schema)
        {
            return Err(ConnectorError::InvalidConfig(
                "invalid Databricks warehouse_id/catalog/schema".into(),
            ));
        }
        if cfg.bearer_token.trim().is_empty() {
            return Err(ConnectorError::InvalidConfig(
                "Databricks bearer_token must not be empty".into(),
            ));
        }
        Ok(Self {
            base,
            warehouse_id: cfg.warehouse_id,
            catalog: cfg.catalog,
            schema: cfg.schema,
            token: cfg.bearer_token,
            agent: http_agent(DEFAULT_TIMEOUT),
        })
    }

    #[allow(clippy::type_complexity)]
    pub fn execute_sql(
        &self,
        statement: &str,
        row_limit: usize,
    ) -> Result<(Vec<ColumnSchema>, Vec<BTreeMap<String, Value>>), ConnectorError> {
        let url = format!("{}/api/2.0/sql/statements", self.base);
        let body = json!({
            "statement": statement,
            "warehouse_id": self.warehouse_id,
            "catalog": self.catalog,
            "schema": self.schema,
            "wait_timeout": "30s",
            "row_limit": row_limit,
        });
        let secrets = [self.token.as_str()];
        let resp = match self
            .agent
            .post(&url)
            .set("Authorization", &format!("Bearer {}", self.token))
            .set("Content-Type", "application/json")
            .send_json(body)
        {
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
        let payload = read_bounded_json(resp, &secrets)?;
        let cols: Vec<ColumnSchema> = payload["manifest"]["schema"]["columns"]
            .as_array()
            .ok_or_else(|| {
                ConnectorError::InvalidResponse("missing manifest.schema.columns".into())
            })?
            .iter()
            .map(|c| {
                let name = c["name"].as_str().unwrap_or("").to_owned();
                let st = c["type_name"].as_str().unwrap_or("STRING").to_owned();
                ColumnSchema {
                    name,
                    canonical_type: map_sql_type(&st).to_owned(),
                    source_type: st,
                    nullable: c["nullable"].as_bool().unwrap_or(true),
                    in_primary_key: false,
                }
            })
            .collect();
        let mut rows = Vec::new();
        if let Some(arr) = payload["result"]["data_array"].as_array() {
            for r in arr {
                let Some(cells) = r.as_array() else {
                    continue;
                };
                let mut map = BTreeMap::new();
                for (i, col) in cols.iter().enumerate() {
                    map.insert(
                        col.name.clone(),
                        cells.get(i).cloned().unwrap_or(Value::Null),
                    );
                }
                rows.push(map);
            }
        }
        Ok((cols, rows))
    }

    pub fn discover_table(&self, table: &str) -> Result<TableSchema, ConnectorError> {
        if !is_safe_ident(table) {
            return Err(ConnectorError::InvalidConfig(
                "Databricks table name must be a safe ASCII identifier".into(),
            ));
        }
        let sql = format!(
            "DESCRIBE TABLE `{}`.`{}`.`{table}`",
            self.catalog, self.schema
        );
        let (_, rows) = self.execute_sql(&sql, 1000)?;
        let columns = rows
            .into_iter()
            .filter_map(|r| {
                let name = r.get("col_name").and_then(Value::as_str)?.trim().to_owned();
                if name.is_empty() || name.starts_with('#') {
                    return None;
                }
                let dtype = r
                    .get("data_type")
                    .and_then(Value::as_str)
                    .unwrap_or("STRING")
                    .to_owned();
                Some(ColumnSchema {
                    name,
                    canonical_type: map_sql_type(&dtype).to_owned(),
                    source_type: dtype,
                    nullable: true,
                    in_primary_key: false,
                })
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
