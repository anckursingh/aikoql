//! Google BigQuery REST API v2 read-only connector (`ureq`).

use crate::{
    http_agent, is_safe_ident, map_sql_type, read_bounded_json, scrub_secret, validate_http_base,
    ColumnSchema, ConnectorError, TableSchema, DEFAULT_TIMEOUT,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct BigQueryConfig {
    /// Default: `https://bigquery.googleapis.com`
    pub base_url: String,
    pub project_id: String,
    pub dataset_id: String,
    /// OAuth2 bearer token loaded from `BIGQUERY_TOKEN`.
    pub bearer_token: String,
}

pub struct BigQueryConnector {
    base: String,
    project_id: String,
    dataset_id: String,
    token: String,
    agent: ureq::Agent,
}

impl BigQueryConnector {
    pub fn new(cfg: BigQueryConfig) -> Result<Self, ConnectorError> {
        let base = validate_http_base(&cfg.base_url)?;
        if cfg.project_id.trim().is_empty()
            || cfg
                .project_id
                .chars()
                .any(|c| !c.is_ascii_alphanumeric() && c != '-' && c != ':')
            || !is_safe_ident(&cfg.dataset_id)
        {
            return Err(ConnectorError::InvalidConfig(
                "invalid BigQuery project_id or dataset_id".into(),
            ));
        }
        if cfg.bearer_token.trim().is_empty() {
            return Err(ConnectorError::InvalidConfig(
                "BigQuery bearer_token must not be empty".into(),
            ));
        }
        Ok(Self {
            base,
            project_id: cfg.project_id,
            dataset_id: cfg.dataset_id,
            token: cfg.bearer_token,
            agent: http_agent(DEFAULT_TIMEOUT),
        })
    }

    pub fn discover_table(&self, table: &str) -> Result<TableSchema, ConnectorError> {
        if !is_safe_ident(table) {
            return Err(ConnectorError::InvalidConfig(
                "BigQuery table name must be a safe ASCII identifier".into(),
            ));
        }
        let url = format!(
            "{}/bigquery/v2/projects/{}/datasets/{}/tables/{}",
            self.base, self.project_id, self.dataset_id, table
        );
        let secrets = [self.token.as_str()];
        let resp = match self
            .agent
            .get(&url)
            .set("Authorization", &format!("Bearer {}", self.token))
            .call()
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
        let fields = payload["schema"]["fields"]
            .as_array()
            .ok_or_else(|| ConnectorError::InvalidResponse("missing schema.fields".into()))?;
        let columns = fields
            .iter()
            .map(|f| {
                let name = f["name"].as_str().unwrap_or("").to_owned();
                let st = f["type"].as_str().unwrap_or("STRING").to_owned();
                let nullable = f["mode"].as_str() != Some("REQUIRED");
                ColumnSchema {
                    name,
                    canonical_type: map_sql_type(&st).to_owned(),
                    source_type: st,
                    nullable,
                    in_primary_key: false,
                }
            })
            .collect();
        let row_est = payload["numRows"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .or_else(|| payload["numRows"].as_u64());
        Ok(TableSchema {
            name: table.to_owned(),
            columns,
            primary_key: Vec::new(),
            row_count_estimate: row_est,
        })
    }

    pub fn query(
        &self,
        sql: &str,
        max_results: usize,
    ) -> Result<Vec<BTreeMap<String, Value>>, ConnectorError> {
        let url = format!(
            "{}/bigquery/v2/projects/{}/queries",
            self.base, self.project_id
        );
        let body = json!({
            "query": sql,
            "useLegacySql": false,
            "maxResults": max_results,
            "defaultDataset": { "projectId": self.project_id, "datasetId": self.dataset_id },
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
        let fields = payload["schema"]["fields"]
            .as_array()
            .ok_or_else(|| ConnectorError::InvalidResponse("missing schema.fields".into()))?;
        let names: Vec<&str> = fields.iter().filter_map(|f| f["name"].as_str()).collect();
        let mut out = Vec::new();
        if let Some(rows) = payload["rows"].as_array() {
            for r in rows {
                let Some(cells) = r["f"].as_array() else {
                    continue;
                };
                let mut map = BTreeMap::new();
                for (i, name) in names.iter().enumerate() {
                    let v = cells
                        .get(i)
                        .and_then(|c| c.get("v"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    map.insert((*name).to_owned(), v);
                }
                out.push(map);
            }
        }
        Ok(out)
    }
}
