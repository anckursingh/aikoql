//! Typed wrappers — the canonical Database API surface over the MCP tools.
//! Mirrors crates/sdk/go/tools.go (the server's tool registry is the
//! schema source); the 19 conformance ops map onto these plus Tx and
//! query_stream. Anything without a wrapper here has call_tool.

use crate::client::Client;
use crate::error::{Error, McpError};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// One outbound relationship edge for a knowledge object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationshipInput {
    pub rel_type: String,
    pub target: String,
}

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
    pub tags: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relationships: Option<Vec<RelationshipInput>>,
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
    /// Optional pre-computed embedding vector for embedded/local hybrid recall.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedding: Option<Vec<f32>>,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relationships: Vec<RelationshipInput>,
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
    /// Optional point-in-time wall-clock millis for AS_OF recall (embedded mode).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub as_of_ms: Option<u64>,
    /// When true, embedded `find_similar` returns KO properties inline to avoid N+1 `get()` calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_properties: Option<bool>,
}

/// One recall hit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoredKO {
    pub koid: String,
    pub score: f64,
    /// Raw cosine similarity when the vector leg scored this hit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector_score: Option<f64>,
    /// Raw BM25 (when in-memory index maintainer is active) or Jaccard score
    /// when the text leg scored this hit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_score: Option<f64>,
    pub type_name: String,
    /// Recall scoring mode used (e.g. `"text_only"`, `"vector_only"`, `"hybrid"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fusion_mode: Option<String>,
    /// Optional inline properties when `include_properties` is requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub properties: Option<Map<String, Value>>,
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
    ///
    /// Deprecated: use `query` with `QueryParams` (SDK-05).
    pub async fn aikoql(&self, query: &str, subject: &str) -> Result<Value, Error> {
        self.query(QueryParams {
            query: query.into(),
            subject: (!subject.is_empty()).then(|| subject.into()),
            ..Default::default()
        })
        .await
    }

    /// Runs one typed query (SDK-05): canonical semantic rows by default,
    /// raw rows with `QueryMode::Raw`, a plan-only answer with `explain`.
    pub async fn query(&self, p: QueryParams) -> Result<Value, Error> {
        let args = query_args(&p)?; // client-side validation runs before the probe
        self.ensure_query_features(p.mode, p.explain).await?;
        self.call_tool("aikoql", Some(args)).await
    }

    /// SDK-10: one typed query as decoded StreamRow values, streamed
    /// lazily in chunk order. Explain is refused client-side.
    pub async fn query_rows(
        &self,
        p: QueryParams,
    ) -> Result<tokio_stream::wrappers::ReceiverStream<Result<StreamRow, Error>>, Error> {
        use tokio_stream::StreamExt;
        if p.explain {
            return Err(bad_query_args("query_rows does not accept explain"));
        }
        let args = query_args(&p)?; // validation before the probe
        self.ensure_query_features(p.mode, false).await?;
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        let raw = self.stream_with_args(args).await?;
        let task = tokio::spawn(async move {
            let mut expected: Option<usize> = None;
            let mut first = true;
            let mut rows = raw;
            loop {
                // the consumer dropping the stream must release the
                // connection: select on the outer channel's close, so the
                // inner pump observes its own receiver dropping too
                let frame = tokio::select! {
                    f = rows.next() => f,
                    _ = tx.closed() => return,
                };
                let Some(frame) = frame else { return };
                let frame = match frame {
                    Ok(f) => f,
                    Err(e) => {
                        let _ = tx.send(Err(e)).await;
                        return;
                    }
                };
                match decode_stream_chunk(&frame) {
                    Ok(ch) => {
                        if first {
                            if ch.chunk != 0 {
                                let _ = tx
                                    .send(Err(malformed_stream(
                                        "the stream's first chunk is not 0",
                                    )))
                                    .await;
                                return;
                            }
                            first = false;
                            expected = Some(0);
                        }
                        if let Some(exp) = expected {
                            if ch.chunk != exp {
                                let _ = tx.send(Err(malformed_stream("chunk out of order"))).await;
                                return;
                            }
                        }
                        expected = Some(ch.chunk + 1);
                        for (index, row) in ch.results.into_iter().enumerate() {
                            if tx
                                .send(Ok(StreamRow {
                                    chunk: ch.chunk,
                                    index,
                                    row,
                                }))
                                .await
                                .is_err()
                            {
                                return; // consumer gone
                            }
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e)).await;
                        return;
                    }
                }
            }
        });
        std::mem::drop(task);
        Ok(tokio_stream::wrappers::ReceiverStream::new(rx))
    }

    /// SDK-06: once per client, verify the server's aikoql tool declares
    /// the requested option fields. An old server (-32601) or a missing
    /// tool/property/schema is VERSION_MISMATCH and no query is sent.
    /// Plain queries never probe. Native transport: Mode rides the native
    /// QUERY frame, Explain is refused (no native explain frame).
    async fn ensure_query_features(
        &self,
        mode: Option<QueryMode>,
        explain: bool,
    ) -> Result<(), Error> {
        if mode.is_none() && !explain {
            return Ok(());
        }
        if self.is_native() {
            if explain {
                return Err(version_mismatch(
                    "the native transport has no explain frame — use the MCP transport for explain",
                ));
            }
            return Ok(()); // Mode is a native QUERY field, gated by the native handshake
        }
        // the guard drops before any await: read the cache, probe outside
        // the lock, then store (a concurrent probe is a benign duplicate)
        let cached_schema = self.query_features().lock().unwrap().schema.clone();
        let schema = match cached_schema {
            Some(v) => v,
            None => {
                let fresh = match self.list_tools().await {
                    Ok(tools) => tools
                        .iter()
                        .find(|t| t.name == "aikoql")
                        .map(|t| t.input_schema.clone()),
                    Err(e) => {
                        // a transport failure is not a schema mismatch —
                        // it must surface as itself
                        if matches!(&e, Error::Mcp(m) if m.code == crate::codes::UNAVAILABLE
                            || m.code == crate::codes::TIMEOUT)
                        {
                            return Err(e);
                        }
                        return Err(version_mismatch(&format!(
                            "tools/list failed, so the aikoql options cannot be verified: {e}"
                        )));
                    }
                };
                match fresh {
                    Some(v) => {
                        let mut cached = self.query_features().lock().unwrap();
                        cached.schema = Some(v.clone());
                        cached.checked = true;
                        v
                    }
                    None => return Err(version_mismatch(
                        "the server does not list the aikoql tool — the options cannot be verified",
                    )),
                }
            }
        };
        let props = schema
            .get("properties")
            .and_then(|p| p.as_object())
            .ok_or_else(|| {
                version_mismatch(
                    "the server's aikoql inputSchema declares no properties — the options cannot be verified",
                )
            })?;
        if let Some(mode) = mode {
            let m = props.get("mode").and_then(|m| m.as_object()).ok_or_else(|| {
                version_mismatch(
                    "the server's aikoql tool has no mode option — upgrade the server or omit the mode",
                )
            })?;
            let found = m.get("enum").and_then(|e| e.as_array()).is_some_and(|arr| {
                arr.iter()
                    .any(|v| v.as_str() == Some(mode.to_string().as_str()))
            });
            if !found {
                return Err(version_mismatch(&format!(
                    "the server's aikoql tool has no {:?} in its mode enum",
                    mode.to_string()
                )));
            }
        }
        if explain {
            let e = props.get("explain").and_then(|e| e.as_object()).ok_or_else(|| {
                version_mismatch(
                    "the server's aikoql tool declares no boolean explain option — upgrade the server or omit explain",
                )
            })?;
            if e.get("type").and_then(|t| t.as_str()) != Some("boolean") {
                return Err(version_mismatch(
                    "the server's aikoql tool declares no boolean explain option — upgrade the server or omit explain",
                ));
            }
        }
        Ok(())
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
        decode_schema_profile(&self.call_tool("discover_schema", None).await?)
    }

    /// Registers a source at runtime (admin only): name, kind and connection are required. The
    /// server tests the connection before it stores anything (AIKOQL-001).
    pub async fn source_register(&self, p: &crate::fuzz::SourceParams) -> Result<Value, Error> {
        self.source_call("register", p).await
    }

    /// Changes a registered source; `expected_version` makes a stale update a conflict.
    pub async fn source_update(&self, p: &crate::fuzz::SourceParams) -> Result<Value, Error> {
        self.source_call("update", p).await
    }

    /// Removes a registered source; one an ontology still maps is refused FAILED_PRECONDITION.
    pub async fn source_remove(&self, name: &str, tenant: Option<&str>) -> Result<Value, Error> {
        let p = crate::fuzz::SourceParams {
            name: name.into(),
            tenant: tenant.unwrap_or_default().into(),
            ..Default::default()
        };
        self.source_call("remove", &p).await
    }

    /// The scope's sources, configured and registered, without their secrets.
    pub async fn source_list(&self, tenant: Option<&str>) -> Result<Value, Error> {
        let p = crate::fuzz::SourceParams {
            tenant: tenant.unwrap_or_default().into(),
            ..Default::default()
        };
        self.source_call("list", &p).await
    }

    async fn source_call(&self, op: &str, p: &crate::fuzz::SourceParams) -> Result<Value, Error> {
        let (tool, args) = crate::fuzz::source_args(op, p)?;
        self.call_tool(&tool, Some(args)).await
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

/// SDK-10: one decoded row with its position (chunk order, then row
/// order).
#[derive(Debug, Clone, PartialEq)]
pub struct StreamRow {
    pub chunk: usize,
    pub index: usize,
    pub row: Value,
}

/// SDK-10: one decoded stream frame: the head result and every notify
/// params share the shape {stream_id, chunk, done?, total_chunks?,
/// results}.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamChunk {
    pub stream_id: String,
    pub chunk: usize,
    pub done: bool,
    pub total_chunks: Option<usize>,
    pub results: Vec<Value>,
}

pub(crate) fn malformed_stream_for_loop(field: &str) -> Error {
    malformed_stream(field)
}

fn malformed_stream(field: &str) -> Error {
    Error::Mcp(McpError {
        code: crate::codes::PROTOCOL_ERROR.into(),
        message: format!("aikoql: stream frame {field}"),
        retryable: false,
        suggestion: String::new(),
        leader: None,
        rpc_code: 0,
        raw: None,
    })
}

/// Decodes one head/notify frame strictly (SDK-10): malformed is
/// PROTOCOL_ERROR, never skipped.
pub fn decode_stream_chunk(payload: &Value) -> Result<StreamChunk, Error> {
    let doc = payload
        .as_object()
        .ok_or_else(|| malformed_stream("is not an object"))?;
    let stream_id = doc
        .get("stream_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| malformed_stream("stream_id is not a non-empty string"))?
        .to_string();
    let chunk = doc
        .get("chunk")
        .and_then(Value::as_u64)
        .ok_or_else(|| malformed_stream("chunk is not a non-negative integer"))?
        as usize;
    let results = doc
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(|| malformed_stream("results is not an array"))?
        .clone();
    let done = match doc.get("done") {
        Some(v) => v
            .as_bool()
            .ok_or_else(|| malformed_stream("done is not a boolean"))?,
        None => false,
    };
    let total_chunks = match doc.get("total_chunks") {
        Some(v) => Some(
            v.as_u64()
                .ok_or_else(|| malformed_stream("total_chunks is not a non-negative integer"))?
                as usize,
        ),
        None => None,
    };
    Ok(StreamChunk {
        stream_id,
        chunk,
        done,
        total_chunks,
        results,
    })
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
            let count = entry.get("count").and_then(Value::as_u64).ok_or_else(|| {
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

/// SDK-05: the query projection — semantic (canonical names) or raw
/// (physical names).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueryMode {
    Semantic,
    Raw,
}

impl std::fmt::Display for QueryMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            QueryMode::Semantic => "semantic",
            QueryMode::Raw => "raw",
        })
    }
}

/// SDK-05/06: one typed query. `None` values are omitted on the wire;
/// `subject` is the ACL calling principal only — tenant/roles/agent_id are
/// not exposed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueryParams {
    pub query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<QueryMode>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explain: bool,
}

fn bad_query_args(reason: &str) -> Error {
    Error::Mcp(McpError {
        code: crate::codes::INVALID_ARGUMENT.into(),
        message: format!("aikoql: {reason}"),
        retryable: false,
        suggestion: String::new(),
        leader: None,
        rpc_code: 0,
        raw: None,
    })
}

/// Renders the wire arguments for one query; an invalid value is
/// INVALID_ARGUMENT before any wire call.
pub fn query_args(p: &QueryParams) -> Result<Value, Error> {
    if p.query.is_empty() {
        return Err(bad_query_args("query must be a non-empty string"));
    }
    if p.params.as_ref().is_some_and(|v| !v.is_object()) {
        return Err(bad_query_args("params must be an object"));
    }
    if p.subject
        .as_ref()
        .is_some_and(|s| !s.is_empty() && !s.chars().all(char::is_alphanumeric))
    {
        // any string is a valid subject — no rejection here
    }
    let mut m = serde_json::Map::new();
    m.insert("query".into(), Value::String(p.query.clone()));
    if let Some(params) = &p.params {
        m.insert("params".into(), params.clone());
    }
    if let Some(subject) = &p.subject {
        if !subject.is_empty() {
            m.insert("subject".into(), Value::String(subject.clone()));
        }
    }
    if let Some(mode) = p.mode {
        m.insert("mode".into(), Value::String(mode.to_string()));
    }
    if p.explain {
        m.insert("explain".into(), Value::Bool(true));
    }
    Ok(Value::Object(m))
}

fn version_mismatch(message: &str) -> Error {
    Error::Mcp(McpError {
        code: crate::codes::VERSION_MISMATCH.into(),
        message: message.into(),
        retryable: false,
        suggestion: String::new(),
        leader: None,
        rpc_code: 0,
        raw: None,
    })
}
