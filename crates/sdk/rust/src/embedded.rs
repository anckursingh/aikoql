//! Embedded mode (§25): the kernel in-process, no server, no MCP. The same
//! canonical ops as the remote Client (CRUD + vector + lineage) with an
//! admin Subject (ACL parity with the server's TOKEN::admin).

use crate::error::{Error, McpError};
use crate::tools::{
    FindSimilarParams, KnowledgeObject, RelationshipInput, RememberParams, Remembered, ScoredKO,
};
use aikoql_kernel::eval::EvalContradictionQuery;
use aikoql_kernel::kernel::{
    ConflictResolutionRequest, ForgetMode, PropertyFilter, RememberRequest, SimilarityQuery,
    Subject,
};
use aikoql_kernel::kom::{
    ConflictResolution, Direction, Metadata, PropertyMap, RelationshipRef, SemanticBlock,
    Value as KomValue, KOID,
};
use aikoql_kernel::security::crypto::{Aes256Gcm, ChaCha20Poly1305, Crypto};
use aikoql_kernel::storage::encrypted::EncryptedStore;
use aikoql_kernel::{AsyncKernel, Fusion, Kernel, SystemClock};
use aikoql_scheduler::IndexMaintainer;
use aikoql_vector::{ModelAwareVectorIndex, TantivyTextIndex};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A detected contradiction between two same-type knowledge objects.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContradictionRecord {
    pub koid_a: String,
    pub koid_b: String,
    pub field: String,
    pub score: f32,
    pub reason: String,
    pub resolved: bool,
}

/// Symmetric AEAD cipher for `Embedded::open_encrypted`.
/// Both provide 256-bit keys (128-bit post-quantum Grover security) with
/// 12-byte random nonces and storage-key AAD binding to block key-swapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmbeddedCipher {
    /// AES-256-GCM (version byte `0x01`, hardware-accelerated on ARM64 / x86 AES-NI).
    Aes256Gcm,
    /// ChaCha20-Poly1305 (version byte `0x02`, constant-time software crypto agility).
    ChaCha20Poly1305,
}

/// An embedded connection: the kernel runs in this process. Not Clone —
/// the kernel behind it is shared; wrap in Arc to share.
pub struct Embedded {
    kernel: AsyncKernel,
    subject: Subject,
    /// Optional bounded in-memory BM25 (Tantivy) + HNSW (ANN) maintainer.
    /// The kernel holds only a `Weak` handle so dropping this value stops the
    /// background thread synchronously and frees all index RAM immediately.
    maintainer: Mutex<Option<Arc<IndexMaintainer>>>,
}

impl Embedded {
    /// Opens (creating if needed) the database at `path` — the runtime's
    /// one opener, the same engine+clock the server uses.
    pub fn open(path: &str) -> Result<Embedded, Error> {
        let (engine, _admin) = aikoql_runtime::backend::open_engine(Path::new(path))
            .map_err(|e| Error::Kernel(format!("open_engine: {e:?}")))?;
        let kernel = Kernel::open(engine, Arc::new(SystemClock), 0xA9C9)
            .map_err(|e| Error::Kernel(format!("kernel: {e:?}")))?;
        Ok(Embedded {
            kernel: AsyncKernel::new(kernel),
            subject: Subject::with_roles("embedded", &["admin"]),
            maintainer: Mutex::new(None),
        })
    }

    /// Opens (creating if needed) an **AEAD-encrypted** `aikoql-v2` database at `path`.
    /// Every storage value is encrypted through [`EncryptedStore`] with the storage key
    /// bound as AAD; opening an existing database with a wrong key fails closed.
    pub fn open_encrypted(
        path: &str,
        key: [u8; 32],
        cipher: EmbeddedCipher,
    ) -> Result<Embedded, Error> {
        let (engine, _admin) = aikoql_runtime::backend::open_engine(Path::new(path))
            .map_err(|e| Error::Kernel(format!("open_engine: {e:?}")))?;
        let crypto = match cipher {
            EmbeddedCipher::Aes256Gcm => Arc::new(Crypto::new(Box::new(Aes256Gcm::new()))),
            EmbeddedCipher::ChaCha20Poly1305 => {
                Arc::new(Crypto::new(Box::new(ChaCha20Poly1305::new())))
            }
        };
        let encrypted: Arc<dyn aikoql_kernel::storage::store::StorageEngine> =
            Arc::new(EncryptedStore::new(engine, crypto, key));
        let kernel = Kernel::open(encrypted, Arc::new(SystemClock), 0xA9C9)
            .map_err(|e| Error::Kernel(format!("encrypted kernel open failed: {e:?}")))?;
        Ok(Embedded {
            kernel: AsyncKernel::new(kernel),
            subject: Subject::with_roles("embedded", &["admin"]),
            maintainer: Mutex::new(None),
        })
    }

    /// Attaches bounded **in-memory** Tantivy BM25 (1 writer thread) + HNSW (ANN)
    /// indexes rebuilt from the encrypted store journal. No plaintext index files
    /// are ever written to disk.
    ///
    /// Calling this when indexes are already active is a safe no-op (never spawns
    /// a duplicate maintainer thread).
    pub fn enable_in_memory_indexes(
        &self,
        vector_capacity: usize,
        tantivy_heap_bytes: usize,
    ) -> Result<(), Error> {
        let mut guard = self
            .maintainer
            .lock()
            .map_err(|_| Error::Kernel("maintainer lock poisoned".into()))?;
        if guard.is_some() {
            return Ok(());
        }
        let bounded_cap = vector_capacity.clamp(64, 50_000);
        let bounded_heap = tantivy_heap_bytes.clamp(15_000_000, 32_000_000);
        let vectors = Arc::new(ModelAwareVectorIndex::new(bounded_cap));
        let text = Arc::new(
            TantivyTextIndex::new_with_budget(1, bounded_heap)
                .map_err(|e| Error::Kernel(format!("tantivy init: {e:?}")))?,
        );
        let m = IndexMaintainer::start(self.kernel.raw(), vectors, text)
            .map_err(|e| Error::Kernel(format!("index maintainer start: {e:?}")))?;
        self.kernel.raw().attach_indexes(m.clone());
        *guard = Some(m);
        Ok(())
    }

    /// Synchronously stops the background index thread and frees all in-memory
    /// Tantivy BM25 + HNSW RAM. Safe to call repeatedly (idempotent).
    /// Queries automatically fall back to the exact zero-index path afterward.
    pub fn release_indexes(&self) {
        let old = self
            .maintainer
            .lock()
            .ok()
            .and_then(|mut g| g.take());
        drop(old);
    }

    /// Returns `true` when the in-memory BM25 + HNSW maintainer is currently active.
    pub fn indexes_active(&self) -> bool {
        self.maintainer
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false)
    }

    /// Waits up to `timeout` for the active in-memory index maintainer to catch up
    /// with the latest committed journal event. No-op when indexes are inactive.
    pub fn wait_indexes_caught_up(&self, timeout: Duration) -> Result<(), Error> {
        let m = self
            .maintainer
            .lock()
            .map_err(|_| Error::Kernel("maintainer lock poisoned".into()))?
            .clone();
        if let Some(m) = m {
            m.wait_caught_up(self.kernel.raw(), timeout)
                .map_err(|e| Error::Kernel(format!("wait_caught_up: {e:?}")))?;
        }
        Ok(())
    }

    /// Commits a knowledge object; with a koid it is a new version.
    pub async fn remember(&self, p: RememberParams) -> Result<Remembered, Error> {
        let metadata = Metadata {
            type_name: p.type_name,
            tenant: None,
            schema_version: 1,
            tags: p.tags.unwrap_or_default(),
        };
        let mut req = match &p.koid {
            None => RememberRequest::create(self.subject.clone(), metadata),
            Some(k) => {
                let koid = koid(k)?;
                RememberRequest::update(self.subject.clone(), koid, metadata)
            }
        };
        if let Some(props) = p.properties {
            let mut out = PropertyMap::new();
            for (k, v) in props {
                out.insert(k, json_to_value(&v)?);
            }
            req.properties = out;
        }
        if let Some(vec) = p.embedding {
            req.semantic = Some(SemanticBlock {
                embedding_model: None,
                embedding: Some(vec),
                confidence: None,
                source: None,
                summary: None,
            });
        }
        if let Some(rels) = p.relationships {
            let mut out = Vec::with_capacity(rels.len());
            for r in rels {
                if r.rel_type.trim().is_empty() {
                    return Err(Error::Mcp(McpError::invalid_argument(
                        "relationship rel_type must be non-empty".to_string(),
                    )));
                }
                out.push(RelationshipRef {
                    rel_type: r.rel_type,
                    target: koid(&r.target)?,
                    direction: Direction::Outbound,
                });
            }
            req.relationships = out;
        }
        let rem = self
            .kernel
            .remember(req)
            .await
            .map_err(|e| Error::Kernel(format!("{e:?}")))?;
        Ok(Remembered {
            koid: rem.koid.to_string(),
            version: rem.version,
            commit_ts: rem.commit_ts,
            journal_seq: rem.journal_seq,
        })
    }

    /// Fetches a knowledge object by KOID.
    pub async fn get(&self, koid_str: &str) -> Result<KnowledgeObject, Error> {
        let ko = self
            .kernel
            .get(self.subject.clone(), koid(koid_str)?)
            .await
            .map_err(|e| Error::Kernel(format!("{e:?}")))?;
        Ok(ko_to_sdk(ko))
    }

    /// Fetches a specific historical version snapshot of a KO for diffing/restore.
    pub async fn get_version(
        &self,
        koid_str: &str,
        version: u64,
    ) -> Result<KnowledgeObject, Error> {
        let target = koid(koid_str)?;
        let subject = self.subject.clone();
        let raw = self.kernel.raw().clone();
        let ko = tokio::task::spawn_blocking(move || {
            let versions = raw
                .history(&subject, &target)
                .map_err(|e| Error::Kernel(format!("{e:?}")))?;
            versions
                .into_iter()
                .find(|(_, ko)| ko.version == version)
                .map(|(_, ko)| ko)
                .ok_or_else(|| Error::Kernel(format!("version {version} not found for {target}")))
        })
        .await
        .map_err(|e| Error::Kernel(format!("join: {e}")))??;
        Ok(ko_to_sdk(ko))
    }

    /// Point-in-time (transaction-time) read as of wall-clock millis `ts_ms`.
    pub async fn get_as_of(
        &self,
        koid_str: &str,
        ts_ms: u64,
    ) -> Result<Option<KnowledgeObject>, Error> {
        let target = koid(koid_str)?;
        let subject = self.subject.clone();
        let raw = self.kernel.raw().clone();
        let ko = tokio::task::spawn_blocking(move || {
            raw.get_as_of(&subject, &target, ts_ms)
                .map_err(|e| Error::Kernel(format!("{e:?}")))
        })
        .await
        .map_err(|e| Error::Kernel(format!("join: {e}")))??;
        Ok(ko.map(ko_to_sdk))
    }

    /// Tombstones ("tombstone") or legally erases ("erase") a KO.
    /// Note: `ForgetMode::Tombstone` is the kernel's soft-delete mode (sets state to `"deleted"`).
    pub async fn forget(&self, koid_str: &str, mode: &str) -> Result<Value, Error> {
        let mode = parse_forget_mode(mode)?;
        let f = self
            .kernel
            .forget(self.subject.clone(), koid(koid_str)?, mode, None, None)
            .await
            .map_err(|e| Error::Kernel(format!("{e:?}")))?;
        Ok(serde_json::json!({"koid": f.koid.to_string(), "version": f.version}))
    }

    /// Deletes a parent KO and any child KOs of `child_type` linked via outbound `parent_rel`
    /// edges pointing to `koid_str` (e.g. `child_type = "workspace.chunk"`, `parent_rel = "chunk_of"`).
    pub async fn forget_cascade(
        &self,
        koid_str: &str,
        mode: &str,
        child_type: &str,
        parent_rel: &str,
    ) -> Result<Value, Error> {
        let parsed_mode = parse_forget_mode(mode)?;
        let parent_id = koid(koid_str)?;
        let mut q = SimilarityQuery::new(self.subject.clone(), 10_000, Fusion::Exact);
        q = q.with_filter(PropertyFilter {
            type_name: Some(child_type.to_string()),
            required: vec![],
        });
        let children = self
            .kernel
            .find_similar(q)
            .await
            .map_err(|e| Error::Kernel(format!("{e:?}")))?;
        let mut deleted_children = 0usize;
        for hit in children {
            let is_child = hit
                .ko
                .relationships
                .iter()
                .any(|r| r.rel_type == parent_rel && r.target == parent_id);
            if is_child {
                self.kernel
                    .forget(self.subject.clone(), hit.ko.koid, parsed_mode, None, None)
                    .await
                    .map_err(|e| Error::Kernel(format!("{e:?}")))?;
                deleted_children += 1;
            }
        }
        let f = self
            .kernel
            .forget(self.subject.clone(), parent_id, parsed_mode, None, None)
            .await
            .map_err(|e| Error::Kernel(format!("{e:?}")))?;
        Ok(serde_json::json!({
            "koid": f.koid.to_string(),
            "version": f.version,
            "children_deleted": deleted_children,
        }))
    }

    /// Runs hybrid recall in-process (text, vector, type filter, AS_OF time-travel, inline props).
    pub async fn find_similar(&self, p: FindSimilarParams) -> Result<Vec<ScoredKO>, Error> {
        let has_text = p.text.as_deref().is_some_and(|t| !t.is_empty());
        let has_vec = p.vector.as_ref().is_some_and(|v| !v.is_empty());
        let (fusion, fusion_label) = match (has_text, has_vec, p.fusion.as_deref()) {
            (true, true, _) | (_, _, Some("hybrid")) => (Fusion::Rrf { k0: 60 }, "hybrid"),
            (false, true, _) | (_, _, Some("vector_only")) => (Fusion::VectorOnly, "vector_only"),
            _ => (Fusion::TextOnly, "text_only"),
        };
        let requested_k = p.k.unwrap_or(10);
        let mut q = SimilarityQuery::new(self.subject.clone(), requested_k, fusion);
        if let Some(text) = p.text {
            q = q.with_text(text);
        }
        if let Some(vec) = p.vector {
            q = q.with_vector(vec.into_iter().map(|x| x as f32).collect());
        }
        if let Some(type_name) = p.type_name {
            q = q.with_filter(PropertyFilter {
                type_name: Some(type_name),
                required: vec![],
            });
        }
        q.embedding_model = p.embedding_model;
        let include_props = p.include_properties.unwrap_or(false);
        let as_of_ms = p.as_of_ms;

        let hits = self
            .kernel
            .find_similar(q)
            .await
            .map_err(|e| Error::Kernel(format!("{e:?}")))?;

        let mut out = Vec::with_capacity(hits.len());
        for s in hits {
            let ko = if let Some(ts_ms) = as_of_ms {
                let target = s.ko.koid;
                let subject = self.subject.clone();
                let raw = self.kernel.raw().clone();
                let snap =
                    tokio::task::spawn_blocking(move || raw.get_as_of(&subject, &target, ts_ms))
                        .await
                        .map_err(|e| Error::Kernel(format!("join: {e}")))?
                        .map_err(|e| Error::Kernel(format!("{e:?}")))?;
                match snap {
                    Some(k) => k,
                    None => continue,
                }
            } else {
                s.ko
            };
            let properties = if include_props {
                Some(props_to_json(&ko.properties))
            } else {
                None
            };
            out.push(ScoredKO {
                koid: ko.koid.to_string(),
                score: s.score as f64,
                vector_score: s.vector_score.map(|v| v as f64),
                text_score: s.text_score.map(|t| t as f64),
                type_name: ko.metadata.type_name,
                fusion_mode: Some(fusion_label.to_string()),
                properties,
            });
        }
        Ok(out)
    }

    /// Lineage as `{koid, versions, revisions}` where `versions` is kept as the count
    /// for backward compatibility and `revisions` contains full per-version metadata.
    pub async fn trace(&self, koid_str: &str) -> Result<Value, Error> {
        let lineage = self
            .kernel
            .trace(self.subject.clone(), koid(koid_str)?)
            .await
            .map_err(|e| Error::Kernel(format!("{e:?}")))?;
        let revisions: Vec<Value> = lineage
            .versions
            .iter()
            .map(|v| {
                let parent_version = if v.version > 1 {
                    Some(v.version - 1)
                } else {
                    None
                };
                let op = if v.version == 1 {
                    "create"
                } else if v.state.to_string() == "deleted" {
                    "delete"
                } else {
                    "update"
                };
                serde_json::json!({
                    "version": v.version,
                    "timestamp_ms": v.commit_ts >> 16,
                    "commit_ts": v.commit_ts,
                    "parent_version": parent_version,
                    "op": op,
                    "state": v.state.to_string(),
                    "origin": format!("{:?}", v.origin),
                    "valid_from": v.valid_from,
                })
            })
            .collect();
        Ok(serde_json::json!({
            "koid": lineage.koid.to_string(),
            "versions": lineage.versions.len(),
            "revisions": revisions,
        }))
    }

    /// Explanation including full snapshot properties/tags/relationships for `version`
    /// (or current head when `version` is `None`).
    pub async fn explain(&self, koid_str: &str, version: Option<u64>) -> Result<Value, Error> {
        let e = self
            .kernel
            .explain(self.subject.clone(), koid(koid_str)?, version)
            .await
            .map_err(|e| Error::Kernel(format!("{e:?}")))?;
        let snapshot = self.get_version(koid_str, e.version).await.ok();
        let evidence: Vec<Value> = e
            .evidence
            .iter()
            .map(|(rel, target)| {
                serde_json::json!({ "rel_type": rel, "target": target.to_string() })
            })
            .collect();
        Ok(serde_json::json!({
            "koid": e.koid.to_string(),
            "version": e.version,
            "verified": e.verified,
            "origin": format!("{:?}", e.origin),
            "source": e.source,
            "confidence": e.confidence,
            "evidence": evidence,
            "snapshot": snapshot,
        }))
    }

    /// Lists detected contradictions among same-type objects whose embeddings exceed
    /// `similarity_threshold` while disagreeing on `property`.
    pub async fn list_contradictions(
        &self,
        type_name: &str,
        property: &str,
        similarity_threshold: f32,
        max_results: usize,
        koid_filter: Option<&str>,
    ) -> Result<Vec<ContradictionRecord>, Error> {
        let q = EvalContradictionQuery {
            context: self.subject.clone().into(),
            type_name: type_name.to_string(),
            property: property.to_string(),
            similarity_threshold,
            max_results: max_results.max(1),
        };
        let found = self
            .kernel
            .eval_contradictions(q)
            .await
            .map_err(|e| Error::Kernel(format!("{e:?}")))?;
        Ok(found
            .into_iter()
            .map(|c| ContradictionRecord {
                koid_a: c.left.to_string(),
                koid_b: c.right.to_string(),
                field: property.to_string(),
                score: c.score,
                reason: c.reason,
                resolved: false,
            })
            .filter(|r| match koid_filter {
                Some(target) => r.koid_a == target || r.koid_b == target,
                None => true,
            })
            .collect())
    }

    /// Resolves a persisted Conflict KO with a rationale and decision string.
    pub async fn resolve_contradiction(
        &self,
        conflict_koid: &str,
        decision: &str,
        rationale: &str,
        replacement: Option<&str>,
    ) -> Result<Value, Error> {
        let conflict = koid(conflict_koid)?;
        let parsed_decision = match decision {
            "resolved_a_preferred" | "resolved_keep_left" => ConflictResolution::ResolvedAPreferred,
            "resolved_b_preferred" | "resolved_keep_right" => {
                ConflictResolution::ResolvedBPreferred
            }
            "resolved_both_valid" => ConflictResolution::ResolvedBothValid,
            "resolved_replaced" => ConflictResolution::ResolvedReplaced,
            other => {
                return Err(Error::Mcp(McpError::invalid_argument(format!(
                    "unknown conflict resolution decision {other:?}"
                ))))
            }
        };
        let replacement_koid = match replacement {
            Some(r) => Some(koid(r)?),
            None => None,
        };
        let req = ConflictResolutionRequest {
            context: self.subject.clone().into(),
            conflict,
            decision: parsed_decision,
            rationale: rationale.to_string(),
            replacement: replacement_koid,
            split_at: None,
        };
        let raw = self.kernel.raw().clone();
        let outcome = tokio::task::spawn_blocking(move || raw.resolve_conflict(req))
            .await
            .map_err(|e| Error::Kernel(format!("join: {e}")))?
            .map_err(|e| Error::Kernel(format!("{e:?}")))?;
        Ok(serde_json::json!({
            "conflict": outcome.conflict.to_string(),
            "decision": format!("{:?}", outcome.decision),
        }))
    }
}

fn parse_forget_mode(mode: &str) -> Result<ForgetMode, Error> {
    match mode {
        "tombstone" => Ok(ForgetMode::Tombstone),
        "erase" => Ok(ForgetMode::Erase),
        other => Err(Error::Mcp(McpError::invalid_argument(format!(
            "unknown forget mode {other:?}"
        )))),
    }
}

fn props_to_json(props: &PropertyMap) -> Map<String, Value> {
    props
        .iter()
        .map(|(k, v)| (k.clone(), value_to_json(v)))
        .collect()
}

fn ko_to_sdk(ko: aikoql_kernel::kom::KnowledgeObject) -> KnowledgeObject {
    KnowledgeObject {
        koid: ko.koid.to_string(),
        version: ko.version,
        state: Some(ko.lifecycle.state.to_string()),
        properties: props_to_json(&ko.properties),
        tags: ko.metadata.tags,
        relationships: ko
            .relationships
            .into_iter()
            .map(|r| RelationshipInput {
                rel_type: r.rel_type,
                target: r.target.to_string(),
            })
            .collect(),
    }
}

fn koid(s: &str) -> Result<KOID, Error> {
    KOID::from_hex(s).map_err(|e| Error::Kernel(format!("koid: {e:?}")))
}

// Mirror of crates/services/api/mcp/src/helpers.rs json_to_value/value_to_json
// (pub(crate) there — the SDK can't reach across without the server crate).
// The kernel Value's derived serde impl is externally tagged, so plain
// from_value/to_value is NOT wire-compatible: both directions are manual.
fn json_to_value(j: &Value) -> Result<KomValue, Error> {
    Ok(match j {
        Value::Null => KomValue::Null,
        Value::Bool(b) => KomValue::Bool(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                KomValue::Int(i)
            } else if let Some(f) = n.as_f64() {
                KomValue::Float(f)
            } else {
                return Err(Error::Kernel("unsupported number".into()));
            }
        }
        Value::String(s) => KomValue::Text(s.clone()),
        Value::Array(xs) => KomValue::List(
            xs.iter()
                .map(json_to_value)
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Value::Object(m) => {
            let mut out = BTreeMap::new();
            for (k, v) in m {
                out.insert(k.clone(), json_to_value(v)?);
            }
            KomValue::Map(out)
        }
    })
}

fn value_to_json(v: &KomValue) -> Value {
    match v {
        KomValue::Null => Value::Null,
        KomValue::Bool(b) => Value::Bool(*b),
        KomValue::Int(i) => Value::from(*i),
        KomValue::Float(f) => Value::from(*f),
        KomValue::Text(s) => Value::String(s.clone()),
        KomValue::Bytes(b) => Value::String(format!("{} bytes", b.len())),
        KomValue::List(xs) => Value::Array(xs.iter().map(value_to_json).collect()),
        KomValue::Map(m) => Value::Object(
            m.iter()
                .map(|(k, v)| (k.clone(), value_to_json(v)))
                .collect(),
        ),
    }
}
