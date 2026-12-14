//! Typed wrappers — the canonical Database API surface over the MCP tools.
//! Mirrors crates/sdk/go/tools.go (the server's tool registry is the
//! schema source); the 19 conformance ops map onto these plus Tx and
//! query_stream. Anything without a wrapper here has call_tool.

use crate::client::Client;
use crate::error::{Error, McpError};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// RememberParams is one knowledge-object commit (create or new version).
#[derive(Debug, Clone, Default, Serialize)]
pub struct RememberParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    pub type_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub koid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub properties: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_version: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retention_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub semantic: Option<Map<String, Value>>,
}

/// The server's answer to remember.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Remembered {
    pub koid: String,
    pub version: u64,
    pub commit_ts: u64,
    /// P3-008: per-op journal marker (server >= the T-68 kernel); defaulted
    /// so an older server's response still decodes.
    #[serde(default)]
    pub journal_seq: u64,
}

/// A fetched KO (the wire shape — the canonical subset of the kernel's).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnowledgeObject {
    pub koid: String,
    pub version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default)]
    pub properties: Map<String, Value>,
}

/// FindSimilarParams is a hybrid recall query (vector + text + filters,
/// RRF/weighted fusion).
#[derive(Debug, Clone, Default, Serialize)]
pub struct FindSimilarParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vector: Option<Vec<f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub k: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fusion: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedding_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_for_freshness_ms: Option<i64>,
}

/// One recall hit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoredKO {
    pub koid: String,
    pub score: f64,
    pub type_name: String,
}

#[derive(Debug, Deserialize)]
struct FindSimilarResult {
    results: Vec<ScoredKO>,
}

/// The server's metrics payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Metrics {
    pub journal_seq: u64,
    pub total_objects: i64,
    pub active_objects: i64,
    pub uptime_seconds: f64,
    #[serde(default)]
    pub by_lifecycle: Map<String, Value>,
    #[serde(default)]
    pub by_type: Map<String, Value>,
}

fn args(pairs: &[(&str, Value)]) -> Option<Value> {
    if pairs.is_empty() {
        return None;
    }
    Some(Value::Object(
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect(),
    ))
}

impl Client {
    /// Commits a knowledge object (or a new version of one).
    pub async fn remember(&self, p: RememberParams) -> Result<Remembered, Error> {
        let raw = self
            .call_tool(
                "remember",
                Some(serde_json::to_value(p).map_err(Error::Json)?),
            )
            .await?;
        serde_json::from_value(raw).map_err(Error::Json)
    }

    /// Fetches a knowledge object by KOID.
    pub async fn get(&self, koid: &str, subject: &str) -> Result<KnowledgeObject, Error> {
        let mut pairs = vec![("koid", Value::String(koid.into()))];
        if !subject.is_empty() {
            pairs.push(("subject", Value::String(subject.into())));
        }
        let raw = self.call_tool("get", args(&pairs)).await?;
        serde_json::from_value(raw).map_err(Error::Json)
    }

    /// Tombstones ("tombstone") or legally erases ("erase") a knowledge
    /// object, audit-preserving.
    pub async fn forget(&self, koid: &str, mode: &str, subject: &str) -> Result<Value, Error> {
        let mut pairs = vec![
            ("koid", Value::String(koid.into())),
            ("mode", Value::String(mode.into())),
        ];
        if !subject.is_empty() {
            pairs.push(("subject", Value::String(subject.into())));
        }
        self.call_tool("forget", args(&pairs)).await
    }

    /// Runs hybrid recall and returns the scored hits.
    pub async fn find_similar(&self, p: FindSimilarParams) -> Result<Vec<ScoredKO>, Error> {
        let raw = self
            .call_tool(
                "find_similar",
                Some(serde_json::to_value(p).map_err(Error::Json)?),
            )
            .await?;
        let res: FindSimilarResult = serde_json::from_value(raw).map_err(Error::Json)?;
        Ok(res.results)
    }

    /// Runs an AikoQL query and returns the raw result rows.
    pub async fn aikoql(&self, query: &str, subject: &str) -> Result<Value, Error> {
        let mut pairs = vec![("query", Value::String(query.into()))];
        if !subject.is_empty() {
            pairs.push(("subject", Value::String(subject.into())));
        }
        self.call_tool("aikoql", args(&pairs)).await
    }

    /// Links two knowledge objects.
    pub async fn relate(
        &self,
        from_koid: &str,
        to_koid: &str,
        rel_type: &str,
        subject: &str,
    ) -> Result<Value, Error> {
        let mut pairs = vec![
            ("from", Value::String(from_koid.into())),
            ("to", Value::String(to_koid.into())),
            ("rel_type", Value::String(rel_type.into())),
        ];
        if !subject.is_empty() {
            pairs.push(("subject", Value::String(subject.into())));
        }
        self.call_tool("relate", args(&pairs)).await
    }

    /// Walks the relationship graph from a KOID.
    pub async fn traverse(
        &self,
        koid: &str,
        rel_type: &str,
        subject: &str,
        depth: i64,
    ) -> Result<Value, Error> {
        let mut pairs = vec![
            ("koid", Value::String(koid.into())),
            ("depth", Value::from(depth)),
        ];
        if !rel_type.is_empty() {
            pairs.push(("rel_type", Value::String(rel_type.into())));
        }
        if !subject.is_empty() {
            pairs.push(("subject", Value::String(subject.into())));
        }
        self.call_tool("traverse", args(&pairs)).await
    }

    /// Returns the server health payload.
    pub async fn health(&self) -> Result<Value, Error> {
        self.call_tool("health", None).await
    }

    /// Returns the typed schema-discovery profile (SDK-04); the raw
    /// payload stays reachable through [`SchemaProfile::raw`].
    pub async fn discover_schema(&self) -> Result<SchemaProfile, Error> {
        Ok(decode_schema_profile(
            &self.call_tool("discover_schema", None).await?,
        )?)
    }

    /// Returns the server's metrics.
    pub async fn metrics(&self) -> Result<Metrics, Error> {
        let raw = self.call_tool("metrics", None).await?;
        serde_json::from_value(raw).map_err(Error::Json)
    }

    /// Returns the full lineage of a fact (versions + events).
    pub async fn trace(&self, koid: &str, subject: &str) -> Result<Value, Error> {
        let mut pairs = vec![("koid", Value::String(koid.into()))];
        if !subject.is_empty() {
            pairs.push(("subject", Value::String(subject.into())));
        }
        self.call_tool("trace", args(&pairs)).await
    }

    /// Returns the explanation payload for a KO version.
    pub async fn explain(
        &self,
        koid: &str,
        subject: &str,
        version: Option<u64>,
    ) -> Result<Value, Error> {
        let mut pairs = vec![("koid", Value::String(koid.into()))];
        if let Some(v) = version {
            pairs.push(("version", Value::from(v)));
        }
        if !subject.is_empty() {
            pairs.push(("subject", Value::String(subject.into())));
        }
        self.call_tool("explain", args(&pairs)).await
    }
}


/// SDK-04: one type_info entry — the stored row count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaTypeInfo {
    pub count: u64,
}

/// SDK-04: the typed discover_schema answer. The server shape is
/// `{types, type_info?: {type: {count}}, total_types?}`; absent type_info
/// means empty, absent total_types means types.len(), and unknown fields
/// stay reachable only through `raw`. There is no version field
/// server-side.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SchemaProfile {
    pub types: Vec<String>,
    pub type_info: std::collections::BTreeMap<String, SchemaTypeInfo>,
    pub total_types: u64,
    pub raw: Value,
}

fn malformed_schema(field: &str) -> Error {
    Error::Mcp(McpError {
        code: crate::codes::INTERNAL.into(),
        message: format!("discover_schema answered a malformed payload: {field}"),
        retryable: false,
        suggestion: String::new(),
        leader: None,
        rpc_code: 0,
        raw: None,
    })
}

/// Decodes the server shape strictly: a malformed payload is an error,
/// never a partial or empty success.
pub fn decode_schema_profile(payload: &Value) -> Result<SchemaProfile, Error> {
    let doc = payload
        .as_object()
        .ok_or_else(|| malformed_schema("the payload is not an object"))?;
    let types = doc
        .get("types")
        .ok_or_else(|| malformed_schema("types is missing"))?
        .as_array()
        .ok_or_else(|| malformed_schema("types is not an array of strings"))?
        .iter()
        .map(|v| {
            v.as_str()
                .map(String::from)
                .ok_or_else(|| malformed_schema("types is not an array of strings"))
        })
        .collect::<Result<Vec<String>, Error>>()?;
    let mut type_info = std::collections::BTreeMap::new();
    if let Some(ti) = doc.get("type_info") {
        let ti = ti
            .as_object()
            .ok_or_else(|| malformed_schema("type_info is not an object"))?;
        for (name, entry) in ti {
            let entry = entry
                .as_object()
                .ok_or_else(|| malformed_schema("a type_info entry is not an object"))?;
            let count = entry
                .get("count")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    malformed_schema("a type_info count is not a non-negative integer")
                })?;
            type_info.insert(name.clone(), SchemaTypeInfo { count });
        }
    }
    let total_types = match doc.get("total_types") {
        Some(tt) => tt
            .as_u64()
            .ok_or_else(|| malformed_schema("total_types is not a non-negative integer"))?,
        None => types.len() as u64,
    };
    Ok(SchemaProfile {
        types,
        type_info,
        total_types,
        raw: payload.clone(),
    })
}
