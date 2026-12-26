#![allow(
    clippy::result_large_err,
    reason = "Rig 0.46 traits require its external VectorStoreError type."
)]

use crate::{AikoqlFilter, AikoqlRoute};
use aikoql_sdk::Client;
use rig_core::{
    embeddings::{Embed, Embedding},
    vector_store::{
        request::VectorSearchRequest, InsertDocuments, VectorSearchIdResult, VectorSearchResult,
        VectorStoreError, VectorStoreIndex,
    },
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io;

const DEFAULT_TYPE: &str = "rig_document";
const MAX_RESULTS: u64 = 100;

/// Rig result payload. The first matching hit carries the query-level graph context.
#[derive(Debug, Deserialize, Serialize)]
pub struct AikoqlDocument<T> {
    pub document: T,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub graph_context: Vec<Value>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AikoqlLink {
    pub rel_type: String,
    pub target: String,
}

/// A store bound to an authenticated SDK client and the server's embedding model.
#[derive(Clone)]
pub struct AikoqlVectorStore {
    client: Client,
    model: String,
    type_name: String,
    tenant: Option<String>,
    tags: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Hit {
    koid: String,
    version: u64,
    score: f64,
    #[serde(default)]
    graph: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct SearchResult {
    results: Vec<Hit>,
    graph_context: Vec<Hit>,
}

pub(crate) fn invalid(message: &'static str) -> VectorStoreError {
    VectorStoreError::DatastoreError(Box::new(io::Error::new(
        io::ErrorKind::InvalidInput,
        message,
    )))
}

pub(crate) fn valid_koid(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl AikoqlVectorStore {
    pub fn new(client: Client, embedding_model: impl Into<String>) -> Self {
        Self {
            client,
            model: embedding_model.into(),
            type_name: DEFAULT_TYPE.to_owned(),
            tenant: None,
            tags: Vec::new(),
        }
    }

    /// Override the AIKOQL record `type_name` (defaults to `"rig_document"`).
    pub fn with_type_name(mut self, type_name: impl Into<String>) -> Self {
        self.type_name = type_name.into();
        self
    }

    /// Return the configured AIKOQL record `type_name`.
    pub fn type_name(&self) -> &str {
        &self.type_name
    }

    /// Bind application-side tenant hints to the authenticated session's tenant.
    pub fn with_tenant(mut self, tenant: impl Into<String>) -> Self {
        self.tenant = Some(tenant.into());
        self
    }

    pub fn with_tags(mut self, tags: Vec<String>) -> Self {
        self.tags = tags;
        self
    }

    pub(crate) async fn call(
        &self,
        name: &str,
        mut args: Value,
    ) -> Result<Value, VectorStoreError> {
        if let Some(tenant) = &self.tenant {
            if tenant.trim().is_empty()
                || self
                    .client
                    .identity()
                    .is_some_and(|identity| identity.tenant.as_deref() != Some(tenant.as_str()))
            {
                return Err(invalid("tenant must match the authenticated session"));
            }
            args["tenant"] = json!(tenant);
        }
        self.client
            .call_tool(name, Some(args))
            .await
            .map_err(|error| VectorStoreError::DatastoreError(Box::new(error)))
    }

    fn prepare<Doc: Serialize>(
        &self,
        document: &Doc,
        embedding: &Embedding,
        links: &[AikoqlLink],
    ) -> Result<Value, VectorStoreError> {
        if self.type_name.trim().is_empty() {
            return Err(invalid("a non-empty type name is required"));
        }
        if self.model.trim().is_empty()
            || embedding.vec.is_empty()
            || !embedding.vec.iter().all(|v| (*v as f32).is_finite())
        {
            return Err(invalid(
                "a model name and a nonempty finite f32 embedding are required",
            ));
        }
        if links
            .iter()
            .any(|link| link.rel_type.trim().is_empty() || !valid_koid(&link.target))
        {
            return Err(invalid(
                "relationships require a type and a valid target KOID",
            ));
        }
        let mut args = json!({
            "type_name": self.type_name,
            "properties": {"rig_document": serde_json::to_string(document)?,
                           "text": embedding.document, "rig_tags": self.tags},
            "tags": self.tags,
            "semantic": {"embedding_model": self.model, "embedding": embedding.vec}
        });
        if !links.is_empty() {
            args["relationships"] = serde_json::to_value(links)?;
        }
        if let Some(identity) = self
            .client
            .identity()
            .filter(|identity| identity.identity_source == "token" && !identity.agent_id.is_empty())
        {
            let digest = Sha256::digest(serde_json::to_vec(&(
                identity.tenant,
                identity.agent_id,
                &args,
            ))?);
            args["idempotency_key"] = json!(format!("rig-aikoql:{digest:x}"));
        }
        Ok(args)
    }

    /// Store the document, vector, and outbound links in one AIKOQL record commit.
    pub async fn insert_with_links<Doc: Serialize>(
        &self,
        document: &Doc,
        embedding: &Embedding,
        links: &[AikoqlLink],
    ) -> Result<String, VectorStoreError> {
        self.remember(self.prepare(document, embedding, links)?)
            .await
    }

    async fn remember(&self, args: Value) -> Result<String, VectorStoreError> {
        let result = self.call("remember", args).await?;
        result["koid"]
            .as_str()
            .filter(|id| valid_koid(id))
            .map(str::to_owned)
            .ok_or_else(|| invalid("remember did not return a valid KOID"))
    }

    async fn hydrated(&self, hit: &Hit) -> Result<Value, VectorStoreError> {
        let record = self.call("get", json!({"koid":hit.koid})).await?;
        if record["koid"].as_str() != Some(hit.koid.as_str())
            || record["version"].as_u64() != Some(hit.version)
        {
            return Err(invalid("record changed during search; retry the read"));
        }
        Ok(record)
    }

    async fn graph_document(&self, hit: Hit) -> Result<Value, VectorStoreError> {
        let record = self.hydrated(&hit).await?;
        Ok(graph_payload(&hit, &record))
    }

    pub(crate) async fn lineage(
        &self,
        seed: &str,
        relation: Option<&str>,
        limit: u64,
    ) -> Result<Vec<Value>, VectorStoreError> {
        if !valid_koid(seed) || !(1..=MAX_RESULTS).contains(&limit) {
            return Err(invalid(
                "lineage requires a valid seed and a limit in 1..=100",
            ));
        }
        let mut args =
            json!({"text":seed,"linked_entities":[seed],"route":"graph","max_hops":1,"k":limit});
        if let Some(relation) = relation {
            args["rel_type"] = json!(relation);
        }
        let rows: SearchResult = serde_json::from_value(self.call("find_similar", args).await?)?;
        let mut context = Vec::with_capacity(rows.results.len());
        for hit in rows.results {
            context.push(self.graph_document(hit).await?);
        }
        Ok(context)
    }

    fn request_args(
        &self,
        req: &VectorSearchRequest<AikoqlFilter>,
    ) -> Result<Value, VectorStoreError> {
        let filter = req.filter().cloned().unwrap_or_default();
        if filter.unsupported
            || filter
                .tenant
                .as_ref()
                .is_some_and(|tenant| self.tenant.as_ref() != Some(tenant))
        {
            return Err(invalid("unsupported filter or tenant outside this store"));
        }
        if self.type_name.trim().is_empty() {
            return Err(invalid("a non-empty type name is required"));
        }
        if self.model.trim().is_empty()
            || !(1..=MAX_RESULTS).contains(&req.samples())
            || req
                .threshold()
                .is_some_and(|threshold| !threshold.is_finite())
        {
            return Err(invalid(
                "a model, a result count in 1..=100, and a finite threshold are required",
            ));
        }
        let candidates = if filter.tags.is_empty() {
            req.samples()
        } else {
            MAX_RESULTS
        };
        Ok(
            json!({"text":req.query(),"k":candidates,"type_name":self.type_name,
                  "embedding_model":self.model,"route":filter.route.unwrap_or(AikoqlRoute::Auto)}),
        )
    }

    async fn ranked_hit(
        &self,
        hit: Hit,
        tags: &[String],
        context: Option<&mut Vec<Value>>,
    ) -> Result<Option<VectorSearchResult<Value>>, VectorStoreError> {
        let record = self.hydrated(&hit).await?;
        let props = &record["properties"];
        if !matches_tags(props, tags) {
            return Ok(None);
        }
        let document = if let Some(context) = context {
            if hit.graph.is_some() {
                context.push(graph_payload(&hit, &record));
            }
            let serialized = props["rig_document"]
                .as_str()
                .ok_or_else(|| invalid("stored document is missing or masked"))?;
            let document: Value = serde_json::from_str(serialized)?;
            json!({"document":document})
        } else {
            Value::Null
        };
        Ok(Some(VectorSearchResult {
            score: hit.score,
            id: hit.koid,
            document,
        }))
    }

    async fn query(
        &self,
        req: VectorSearchRequest<AikoqlFilter>,
        with_context: bool,
    ) -> Result<Vec<VectorSearchResult<Value>>, VectorStoreError> {
        let args = self.request_args(&req)?;
        let rows: SearchResult = serde_json::from_value(self.call("find_similar", args).await?)?;
        let tags = req
            .filter()
            .map_or(&[][..], |filter| filter.tags.as_slice());
        let mut hits = Vec::new();
        let mut context = Vec::new();
        for hit in rows.results {
            if req
                .threshold()
                .is_some_and(|threshold| hit.score < threshold)
            {
                continue;
            }
            if let Some(result) = self
                .ranked_hit(hit, tags, with_context.then_some(&mut context))
                .await?
            {
                hits.push(result);
            }
            if hits.len() as u64 == req.samples() {
                break;
            }
        }
        if let Some(first) = hits.first_mut().filter(|_| with_context) {
            for hit in rows.graph_context {
                let node = self.graph_document(hit).await?;
                if matches_tags(&node["properties"], tags) {
                    context.push(node);
                }
            }
            if !context.is_empty() {
                first.document["graph_context"] = json!(context);
            }
        }
        Ok(hits)
    }
}

fn graph_payload(hit: &Hit, record: &Value) -> Value {
    json!({"koid":hit.koid,"edge":hit.graph,"type_name":record["type_name"],
           "properties":record["properties"]})
}

fn matches_tags(properties: &Value, tags: &[String]) -> bool {
    tags.iter().all(|tag| {
        properties["rig_tags"]
            .as_array()
            .is_some_and(|values| values.iter().any(|value| value.as_str() == Some(tag)))
    })
}

impl InsertDocuments for AikoqlVectorStore {
    async fn insert_documents<Doc: Serialize + Embed + Send>(
        &self,
        documents: Vec<(Doc, Vec<Embedding>)>,
    ) -> Result<(), VectorStoreError> {
        let staged = documents
            .iter()
            .map(|(doc, embeddings)| match embeddings.as_slice() {
                [embedding] => self.prepare(doc, embedding, &[]),
                _ => Err(invalid(
                    "AIKOQL requires exactly one embedding per document",
                )),
            })
            .collect::<Result<Vec<_>, _>>()?;
        for document in staged {
            self.remember(document).await?;
        }
        Ok(())
    }
}

impl VectorStoreIndex for AikoqlVectorStore {
    type Filter = AikoqlFilter;

    async fn top_n<T: DeserializeOwned + Send>(
        &self,
        req: VectorSearchRequest<Self::Filter>,
    ) -> Result<Vec<VectorSearchResult<T>>, VectorStoreError> {
        self.query(req, true)
            .await?
            .into_iter()
            .map(|hit| {
                Ok(VectorSearchResult {
                    score: hit.score,
                    id: hit.id,
                    document: serde_json::from_value(hit.document)?,
                })
            })
            .collect()
    }

    async fn top_n_ids(
        &self,
        req: VectorSearchRequest<Self::Filter>,
    ) -> Result<Vec<VectorSearchIdResult>, VectorStoreError> {
        Ok(self
            .query(req, false)
            .await?
            .into_iter()
            .map(|hit| VectorSearchIdResult {
                score: hit.score,
                id: hit.id,
            })
            .collect())
    }
}
