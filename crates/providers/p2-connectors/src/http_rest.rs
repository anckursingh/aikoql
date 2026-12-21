//! Read-only HTTP / Socrata / REST JSON connector.

use crate::{
    http_agent, infer_json_type, json_obj_to_row, read_bounded_json, scrub_secret,
    validate_http_base, ColumnSchema, ConnectorError, TableSchema, DEFAULT_TIMEOUT,
};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct HttpRestConfig {
    pub base_url: String,
    /// Optional auth header name (e.g. `"Authorization"` or `"X-App-Token"`).
    pub auth_header: Option<String>,
    /// Optional bearer/token secret value (loaded from env by caller).
    pub auth_token: Option<String>,
    /// Optional `"Bearer "` prefix (true for OAuth/Bearer tokens, false for Socrata `X-App-Token`).
    pub bearer_prefix: bool,
    /// Whether the endpoint uses Socrata `$limit`/`$offset` params (vs `limit`/`offset`).
    pub socrata_params: bool,
}

pub struct HttpRestConnector {
    base: String,
    auth_header: Option<String>,
    auth_token: Option<String>,
    bearer_prefix: bool,
    socrata_params: bool,
    agent: ureq::Agent,
}

impl HttpRestConnector {
    pub fn new(cfg: HttpRestConfig) -> Result<Self, ConnectorError> {
        let base = validate_http_base(&cfg.base_url)?;
        if let Some(ref h) = cfg.auth_header {
            if h.trim().is_empty() || h.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return Err(ConnectorError::InvalidConfig(
                    "auth_header must not be empty or contain whitespace".into(),
                ));
            }
        }
        Ok(Self {
            base,
            auth_header: cfg.auth_header,
            auth_token: cfg.auth_token,
            bearer_prefix: cfg.bearer_prefix,
            socrata_params: cfg.socrata_params,
            agent: http_agent(DEFAULT_TIMEOUT),
        })
    }

    fn apply_auth(&self, mut req: ureq::Request) -> ureq::Request {
        if let (Some(h), Some(tok)) = (&self.auth_header, &self.auth_token) {
            let val = if self.bearer_prefix {
                format!("Bearer {tok}")
            } else {
                tok.clone()
            };
            req = req.set(h, &val);
        }
        req
    }

    fn secrets(&self) -> Vec<&str> {
        self.auth_token.as_deref().into_iter().collect()
    }

    /// Fetch a bounded page of JSON objects from `{base_url}/{resource}`.
    pub fn read_resource(
        &self,
        resource: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<BTreeMap<String, Value>>, ConnectorError> {
        let path = resource.trim().trim_start_matches('/');
        if path.is_empty()
            || path.contains("..")
            || path.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(ConnectorError::InvalidConfig(
                "resource path must be non-empty without '..' or whitespace".into(),
            ));
        }
        let url = format!("{}/{}", self.base, path);
        let (lk, ok) = if self.socrata_params {
            ("$limit", "$offset")
        } else {
            ("limit", "offset")
        };
        let req = self
            .apply_auth(self.agent.get(&url))
            .query(lk, &limit.to_string())
            .query(ok, &offset.to_string());
        let secrets = self.secrets();
        let resp = match req.call() {
            Ok(r) => r,
            Err(ureq::Error::Status(status, r)) => {
                use std::io::Read as _;
                let mut buf = Vec::new();
                let _ = r.into_reader().take(4096).read_to_end(&mut buf);
                let body = String::from_utf8_lossy(&buf);
                return Err(ConnectorError::HttpStatus {
                    status,
                    detail: scrub_secret(body.trim(), &secrets),
                });
            }
            Err(e) => {
                return Err(ConnectorError::Network(scrub_secret(
                    &e.to_string(),
                    &secrets,
                )))
            }
        };
        let json = read_bounded_json(resp, &secrets)?;
        let rows = match json {
            Value::Array(arr) => arr,
            Value::Object(mut obj) => match obj
                .remove("data")
                .or_else(|| obj.remove("rows"))
                .or_else(|| obj.remove("results"))
            {
                Some(Value::Array(arr)) => arr,
                _ => vec![Value::Object(obj)],
            },
            _ => {
                return Err(ConnectorError::InvalidResponse(
                    "expected JSON array or object with data/rows/results array".into(),
                ));
            }
        };
        let mut out = Vec::with_capacity(rows.len());
        for row in rows.into_iter().take(limit) {
            let Value::Object(obj) = row else {
                return Err(ConnectorError::InvalidResponse(
                    "each row must be a JSON object".into(),
                ));
            };
            out.push(json_obj_to_row(&obj));
        }
        Ok(out)
    }

    /// Infer a table schema from a bounded sample of rows.
    pub fn discover_resource(
        &self,
        resource: &str,
        sample_limit: usize,
    ) -> Result<TableSchema, ConnectorError> {
        let rows = self.read_resource(resource, sample_limit.clamp(1, 500), 0)?;
        let mut cols = BTreeMap::<String, ColumnSchema>::new();
        for row in &rows {
            for (k, v) in row {
                let inferred = infer_json_type(v);
                cols.entry(k.clone())
                    .and_modify(|c| {
                        if v.is_null() {
                            c.nullable = true;
                        }
                    })
                    .or_insert_with(|| ColumnSchema {
                        name: k.clone(),
                        source_type: inferred.to_ascii_lowercase(),
                        canonical_type: inferred.to_owned(),
                        nullable: v.is_null(),
                        in_primary_key: false,
                    });
            }
        }
        Ok(TableSchema {
            name: resource.trim_start_matches('/').to_owned(),
            columns: cols.into_values().collect(),
            primary_key: Vec::new(),
            row_count_estimate: Some(rows.len() as u64),
        })
    }
}
