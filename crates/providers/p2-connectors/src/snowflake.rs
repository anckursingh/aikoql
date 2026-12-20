//! Snowflake SQL REST API v2 read-only connector (`ureq`).

use crate::{
    http_agent, is_safe_ident, map_sql_type, read_bounded_json, scrub_secret, validate_http_base,
    ColumnSchema, ConnectorError, TableSchema, DEFAULT_TIMEOUT,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct SnowflakeConfig {
    /// e.g. `https://<account>.snowflakecomputing.com`
    pub account_url: String,
    pub database: String,
    pub schema: String,
    pub warehouse: String,
    /// OAuth/JWT bearer token loaded from `SNOWFLAKE_TOKEN`.
    pub bearer_token: String,
}

pub struct SnowflakeConnector {
    base: String,
    database: String,
    schema: String,
    warehouse: String,
    token: String,
    agent: ureq::Agent,
}

impl SnowflakeConnector {
    pub fn new(cfg: SnowflakeConfig) -> Result<Self, ConnectorError> {
        let base = validate_http_base(&cfg.account_url)?;
        if !is_safe_ident(&cfg.database)
            || !is_safe_ident(&cfg.schema)
            || !is_safe_ident(&cfg.warehouse)
        {
            return Err(ConnectorError::InvalidConfig(
                "Snowflake database/schema/warehouse must be safe ASCII identifiers".into(),
            ));
        }
        if cfg.bearer_token.trim().is_empty() {
            return Err(ConnectorError::InvalidConfig(
                "Snowflake bearer_token must not be empty".into(),
            ));
        }
        Ok(Self {
            base,
            database: cfg.database,
            schema: cfg.schema,
            warehouse: cfg.warehouse,
            token: cfg.bearer_token,
            agent: http_agent(DEFAULT_TIMEOUT),
        })
    }

    /// Execute a strictly read-only SQL statement via `/api/v2/statements`.
    #[allow(clippy::type_complexity)]
    pub fn execute_statement(
        &self,
        statement: &str,
        bindings: Option<Value>,
    ) -> Result<(Vec<ColumnSchema>, Vec<BTreeMap<String, Value>>), ConnectorError> {
        let url = format!("{}/api/v2/statements", self.base);
        let mut body = json!({
            "statement": statement,
            "database": self.database,
            "schema": self.schema,
            "warehouse": self.warehouse,
            "timeout": 30,
        });
        if let Some(b) = bindings {
            body["bindings"] = b;
        }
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
        let cols: Vec<ColumnSchema> = payload["resultSetMetaData"]["rowType"]
            .as_array()
            .ok_or_else(|| {
                ConnectorError::InvalidResponse("missing resultSetMetaData.rowType".into())
            })?
            .iter()
            .map(|c| {
                let name = c["name"].as_str().unwrap_or("").to_owned();
                let st = c["type"].as_str().unwrap_or("TEXT").to_owned();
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
        if let Some(arr) = payload["data"].as_array() {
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
                "Snowflake table name must be a safe ASCII identifier".into(),
            ));
        }
        let sql = "SELECT COLUMN_NAME, DATA_TYPE, IS_NULLABLE \
                   FROM INFORMATION_SCHEMA.COLUMNS \
                   WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION";
        let bindings = json!({
            "1": { "type": "TEXT", "value": self.schema.to_ascii_uppercase() },
            "2": { "type": "TEXT", "value": table.to_ascii_uppercase() },
        });
        let (_, rows) = self.execute_statement(sql, Some(bindings))?;
        let columns = rows
            .into_iter()
            .map(|r| {
                let name = r
                    .get("COLUMN_NAME")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let dtype = r
                    .get("DATA_TYPE")
                    .and_then(Value::as_str)
                    .unwrap_or("TEXT")
                    .to_owned();
                let nullable = r.get("IS_NULLABLE").and_then(Value::as_str) != Some("NO");
                ColumnSchema {
                    name,
                    canonical_type: map_sql_type(&dtype).to_owned(),
                    source_type: dtype,
                    nullable,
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
