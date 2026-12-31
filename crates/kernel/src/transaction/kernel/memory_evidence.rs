//! Durable, source-oriented observations and model-scoped hybrid retrieval.
use super::*;
use crate::knowledge::evidence::Evidence;
use crate::knowledge::scoring::cosine;
use sha2::{Digest, Sha256};
mod activation;
mod assessment;
mod backfill;
mod context;
mod identity;
mod identity_ops;
mod postings;
mod postings_ops;
mod postings_verify;
mod scope;
mod shadow;
pub(crate) use activation::{
    stage_opt_out_watermark, DirtyPublication, PendingIdentityContribution,
};
pub use activation::{
    EraseRecoveryBudget, EraseRecoveryReport, MemoryIdentityMetrics, MemoryIdentityMetricsSnapshot,
    MemoryScopeKeyConfig,
};
pub use assessment::{
    MemoryAssessmentPolicy, MemoryAssessmentQuery, MemoryAssessmentReference,
    MemoryAssessmentResult, MemoryCalibration, MemoryScoredEvidence, MemoryVerdict,
};
pub use backfill::{MemoryLexicalBackfill, MemoryLexicalBackfillQuery};
pub use identity::{IndexPhase, MemoryRecordClass, OwnerCapacity, OwnerScope, ParityReport};
pub use shadow::{
    canonical_contribution_for_ko, canonical_contribution_for_ko_with_size,
    stage_memory_identity_erase_with_ctx, IdentityLookupResult, ShadowIndexMeta,
    ShadowParityOutcome, TemporalIdentityProof,
};
mod index;
pub use context::{
    MemoryContextNode, MemoryContextQuery, MemoryContextRelation, MemoryContextResult,
};
pub(super) use index::encode_memory_lexical;
pub(super) use index::MemoryIndexCache;
pub use index::{MemorySearchDiagnostics, MemorySearchResult};

pub const MEMORY_EVIDENCE_TYPE: &str = "aikoql:memory_evidence";
pub const MEMORY_BATCH_TYPE: &str = "aikoql:memory_evidence_batch";
const KEY: &str = "memory_evidence_key";
const DIGEST: &str = "memory_evidence_digest";
const MAX_RECORDS: usize = 100_000;
const MAX_ENTITIES_PER_RECORD: usize = 256;
const MAX_SCAN_BYTES: usize = 64 * 1024 * 1024;

pub(super) fn reserved_memory_type(name: &str) -> bool {
    matches!(name, MEMORY_EVIDENCE_TYPE | MEMORY_BATCH_TYPE)
}

pub(super) fn check_memory_head(head: &KnowledgeObject) -> KResult<()> {
    if reserved_memory_type(&head.metadata.type_name) {
        return Err(invalid("memory evidence is immutable"));
    }
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub struct MemoryEvidenceRecord {
    pub source_id: String,
    pub event_id: Option<String>,
    pub content: String,
    pub modality: String,
    pub kind: Option<String>,
    pub observed_at_ms: Option<u64>,
    pub entities: Vec<String>,
    pub asset_sha256: Option<String>,
    pub evidence: Vec<Evidence>,
    pub vector: Option<MemoryVector>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MemoryVector {
    pub model: String,
    pub values: Vec<f32>,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct MemoryEvidenceQuery {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub vectors: Vec<MemoryVector>,
    pub observed_from_ms: Option<u64>,
    pub observed_before_ms: Option<u64>,
    pub source_id: Option<String>,
    pub source_key: Option<String>,
    pub limit: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct MemoryAppendResult {
    pub inserted: usize,
    pub deduplicated: usize,
}

#[derive(Clone, Debug)]
pub struct MemorySourceHit {
    pub source_id: String,
    pub source_key: String,
    pub score: f32,
    pub passages: Vec<KnowledgeObject>,
}

fn invalid(message: &str) -> KError {
    KError::InvalidObject(message.into())
}

fn digest(value: &serde_json::Value) -> String {
    format!("{:x}", Sha256::digest(value.to_string().as_bytes()))
}

fn bounded(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max
}

fn vector_valid(vector: &MemoryVector) -> bool {
    bounded(&vector.model, 512)
        && !vector.values.is_empty()
        && vector.values.len() <= 4096
        && vector
            .values
            .iter()
            .all(|v| v.is_finite() && v.abs() <= 1e6)
        && vector.values.iter().any(|v| v.abs() >= 1e-12)
}

impl MemoryEvidenceRecord {
    fn validate(&self) -> KResult<()> {
        if !bounded(&self.source_id, 1024)
            || self.event_id.as_ref().is_some_and(|id| !bounded(id, 1024))
            || !bounded(&self.content, 128 * 1024)
            || !matches!(
                self.modality.as_str(),
                "text" | "image" | "ocr" | "audio" | "video"
            )
            || self.kind.as_deref().is_some_and(|kind| {
                !matches!(
                    kind,
                    "observation" | "action" | "workflow" | "agent_thought"
                )
            })
            || self.observed_at_ms.is_some_and(|at| at > i64::MAX as u64)
            || self.entities.len() > MAX_ENTITIES_PER_RECORD
            || self.entities.iter().any(|e| !bounded(e, 1024))
            || self.asset_sha256.as_ref().is_some_and(|s| {
                s.len() != 64
                    || !s
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            || self.evidence.is_empty()
            || self.evidence.len() > 32
            || self.evidence.iter().any(|e| {
                !bounded(&e.source_artifact, 4096)
                    || !e.confidence.is_finite()
                    || !(0.0..=1.0).contains(&e.confidence)
                    || e.location.as_ref().is_some_and(|s| s.len() > 4096)
                    || e.revision.as_ref().is_some_and(|s| s.len() > 4096)
            })
            || self.vector.as_ref().is_some_and(|v| !vector_valid(v))
        {
            return Err(invalid("invalid memory evidence record"));
        }
        Ok(())
    }

    fn fingerprint(&self) -> String {
        let evidence: Vec<_> = self
            .evidence
            .iter()
            .map(|e| {
                serde_json::json!([
                    e.source_artifact,
                    e.location,
                    e.revision,
                    e.method.as_str(),
                    e.confidence
                ])
            })
            .collect();
        digest(&serde_json::json!([
            1,
            self.source_id,
            self.event_id,
            self.content,
            self.modality,
            self.kind,
            self.observed_at_ms,
            self.entities,
            self.asset_sha256,
            evidence,
            self.vector
        ]))
    }

    fn request(self, subject: &Subject, key: String, fingerprint: String) -> RememberRequest {
        let mut req = new_request(subject, MEMORY_EVIDENCE_TYPE, key, fingerprint);
        req.properties
            .insert("source_id".into(), Value::Text(self.source_id));
        req.properties
            .insert("content".into(), Value::Text(self.content));
        req.properties
            .insert("modality".into(), Value::Text(self.modality));
        req.properties.insert(
            "kind".into(),
            Value::Text(self.kind.unwrap_or_else(|| "observation".into())),
        );
        if let Some(id) = self.event_id {
            req.properties.insert("event_id".into(), Value::Text(id));
        }
        if let Some(at) = self.observed_at_ms {
            req.properties
                .insert("observed_at_ms".into(), Value::Int(at as i64));
        }
        if let Some(hash) = self.asset_sha256 {
            req.properties
                .insert("asset_sha256".into(), Value::Text(hash));
        }
        req.properties.insert(
            "entities".into(),
            Value::List(self.entities.into_iter().map(Value::Text).collect()),
        );
        req.extensions.insert(
            KnowledgeObject::EXT_EVIDENCE.into(),
            KnowledgeObject::evidence_value(&self.evidence),
        );
        req.extensions.insert(
            KnowledgeObject::EXT_CONTENT_TRUST.into(),
            Value::Text("untrusted".into()),
        );
        req.semantic = self.vector.map(|v| SemanticBlock {
            embedding_model: Some(v.model),
            embedding: Some(v.values),
            confidence: None,
            source: None,
            summary: None,
        });
        req
    }
}

fn new_request(subject: &Subject, ty: &str, key: String, fingerprint: String) -> RememberRequest {
    let mut req = RememberRequest::create(
        subject.clone(),
        Metadata {
            type_name: ty.into(),
            tenant: subject.tenant.clone(),
            schema_version: 1,
            tags: vec![],
        },
    );
    req.origin = Origin::Agent(subject.name.clone());
    req.extensions.insert(KEY.into(), Value::Text(key));
    req.extensions
        .insert(DIGEST.into(), Value::Text(fingerprint));
    req
}

fn text_value<'a>(map: &'a BTreeMap<String, Value>, key: &str) -> Option<&'a str> {
    match map.get(key) {
        Some(Value::Text(value)) => Some(value),
        _ => None,
    }
}

fn int_value(map: &BTreeMap<String, Value>, key: &str) -> Option<u64> {
    match map.get(key) {
        Some(Value::Int(value)) => u64::try_from(*value).ok(),
        _ => None,
    }
}

fn request_bytes(request: &RememberRequest) -> usize {
    let properties = codec::encode_value(&Value::Map(request.properties.clone())).len();
    let extensions = codec::encode_value(&Value::Map(request.extensions.clone())).len();
    let semantic = request.semantic.as_ref().map_or(0, |block| {
        block
            .embedding
            .as_ref()
            .map_or(0, |vector| vector.len() * 4)
            + block.embedding_model.as_ref().map_or(0, String::len)
    });
    // Reserve room for metadata, authority, event references and field encryption overhead.
    properties
        .saturating_mul(2)
        .saturating_add(extensions)
        .saturating_add(semantic)
        .saturating_add(request.context.subject.name.len().saturating_mul(4))
        .saturating_add(request.metadata.tenant.as_ref().map_or(0, String::len))
        .saturating_add(4096)
}

fn check_inventory_capacity(
    existing: &[KnowledgeObject],
    pending: &[TransactionOp],
) -> KResult<()> {
    let count = existing.len().saturating_add(pending.len());
    let bytes = existing
        .iter()
        .map(|ko| codec::encode_ko(ko).len())
        .sum::<usize>()
        .saturating_add(pending.iter().map(|op| request_bytes(&op.request)).sum());
    if count > MAX_RECORDS || bytes > MAX_SCAN_BYTES {
        return Err(invalid("owner memory capacity exceeded"));
    }
    Ok(())
}

fn operation(request: RememberRequest) -> TransactionOp {
    TransactionOp {
        context: request.context.clone(),
        request,
    }
}

impl Kernel {
    pub(super) fn memory_writer_recorded(&self, id: &KOID) -> KResult<bool> {
        self.repo.memory_evidence_written(id)
    }

    fn retry_changed_memory_projection(
        &self,
        fence: &activation::MemoryProjectionFence,
    ) -> KResult<bool> {
        let _pipe = self.pipe.lock().unwrap();
        match self.check_projection_fence(fence) {
            Err(KError::Retryable(message)) if message == "memory identity projection changed" => {
                self.memory_identity_metrics
                    .fence_retries
                    .fetch_add(1, Ordering::Relaxed);
                Ok(true)
            }
            result => result.map(|_| false),
        }
    }

    /// Append one atomic batch. Explicit event identities survive independent retries;
    /// anonymous observations remain distinct across batches and ordinals.
    pub fn append_memory_evidence(
        &self,
        subject: Subject,
        batch_id: &str,
        records: Vec<MemoryEvidenceRecord>,
    ) -> KResult<MemoryAppendResult> {
        if !bounded(batch_id, 1024) || records.is_empty() || records.len() > 500 {
            return Err(invalid("invalid memory batch size or identity"));
        }
        for record in &records {
            record.validate()?;
        }
        let fingerprints: Vec<_> = records
            .iter()
            .map(MemoryEvidenceRecord::fingerprint)
            .collect();
        let batch_digest = digest(&serde_json::json!(fingerprints));
        let batch_key = digest(&serde_json::json!([1, batch_id]));
        let mut force_canonical = false;
        const MAX_ATTEMPTS: usize = 8;
        for _ in 0..MAX_ATTEMPTS {
            let head = self.journal_head()?;
            let strategy = if force_canonical {
                activation::MemoryInventoryStrategy::Canonical
            } else {
                self.resolve_memory_inventory_strategy(&subject, head.0)?
            };
            let fence = match &strategy {
                activation::MemoryInventoryStrategy::Indexed { fence, .. } => Some(*fence),
                activation::MemoryInventoryStrategy::Canonical => None,
            };
            let prepared = match &strategy {
                activation::MemoryInventoryStrategy::Canonical => self.prepare_memory_batch(
                    &subject,
                    &batch_key,
                    &batch_digest,
                    &records,
                    &fingerprints,
                )?,
                activation::MemoryInventoryStrategy::Indexed {
                    fence,
                    evidence_capacity,
                    receipt_capacity,
                } => match self.prepare_memory_batch_indexed(
                    &subject,
                    &batch_key,
                    &batch_digest,
                    &records,
                    &fingerprints,
                    fence,
                    evidence_capacity,
                    receipt_capacity,
                ) {
                    Ok(p) => p,
                    Err(KError::Retryable(s)) if s == "memory identity projection inconsistent" => {
                        self.memory_identity_metrics
                            .fallback_count
                            .fetch_add(1, Ordering::Relaxed);
                        force_canonical = true;
                        continue;
                    }
                    Err(KError::InvalidObject(message))
                        if message == "owner memory capacity exceeded" =>
                    {
                        if self.retry_changed_memory_projection(fence)? {
                            continue;
                        }
                        return Err(KError::InvalidObject(message));
                    }
                    Err(err) => return Err(err),
                },
            };
            let Some((ops, result)) = prepared else {
                // The replay manifest is immutable. Re-read the original result, with current ACL.
                let replayed = match &strategy {
                    activation::MemoryInventoryStrategy::Indexed { fence, .. } => {
                        match self.memory_batch_result_indexed(
                            &subject,
                            fence,
                            &batch_key,
                            &batch_digest,
                        ) {
                            Ok(r) => r,
                            Err(KError::Retryable(s))
                                if s == "memory identity projection inconsistent" =>
                            {
                                self.memory_identity_metrics
                                    .fallback_count
                                    .fetch_add(1, Ordering::Relaxed);
                                force_canonical = true;
                                continue;
                            }
                            Err(err) => return Err(err),
                        }
                    }
                    activation::MemoryInventoryStrategy::Canonical => {
                        self.memory_batch_result(&subject, &batch_key, &batch_digest)?
                    }
                };
                if let Some(fence) = fence.filter(|_| replayed.is_none()) {
                    if self.retry_changed_memory_projection(&fence)? {
                        continue;
                    }
                }
                return replayed.ok_or_else(|| invalid("memory batch no longer available"));
            };
            let guard = || {
                if self.journal_head()? != head {
                    return Err(invalid("memory batch concurrent write"));
                }
                if let Some(ref f) = fence {
                    self.check_projection_fence(f)?;
                }
                Ok(())
            };
            match self.transact_guarded(ops, None, None, Writer::MemoryEvidence, Some(&guard)) {
                Ok(_) => return Ok(result),
                Err(KError::InvalidObject(s)) if s == "memory batch concurrent write" => continue,
                Err(KError::Retryable(s)) if s == "memory identity projection changed" => {
                    self.memory_identity_metrics
                        .fence_retries
                        .fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
        Err(invalid("memory batch concurrent write; retry"))
    }

    fn owned_memory(&self, subject: &Subject, ty: &str) -> KResult<Vec<KnowledgeObject>> {
        self.memory_identity_metrics
            .canonical_scans
            .fetch_add(1, Ordering::Relaxed);
        let ids = self.repo.scan_tenant_type(subject.tenant.as_deref(), ty)?;
        let mut result = Vec::new();
        let mut bytes = 0usize;
        let fresh = AuthManager::load(&self.repo)?;
        for id in ids {
            if let Some(ko) = self.head_object(&id)? {
                if ko.metadata.type_name == ty
                    && ko.security.owner == subject.name
                    && ko.metadata.tenant == subject.tenant
                    && self.memory_writer_recorded(&id)?
                {
                    fresh.authorize(subject, &ko, Action::Read)?;
                    self.auth
                        .read()
                        .unwrap()
                        .authorize(subject, &ko, Action::Read)?;
                    bytes = bytes.saturating_add(codec::encode_ko(&ko).len());
                    if bytes > MAX_SCAN_BYTES {
                        return Err(invalid("owner memory scan exceeds byte bound"));
                    }
                    result.push(ko);
                    if result.len() > MAX_RECORDS {
                        return Err(invalid("owner memory scan exceeds supported bound"));
                    }
                }
            }
        }
        Ok(result)
    }

    fn memory_batch_result_indexed(
        &self,
        subject: &Subject,
        fence: &activation::MemoryProjectionFence,
        key: &str,
        fingerprint: &str,
    ) -> KResult<Option<MemoryAppendResult>> {
        let ko =
            match self.indexed_point_lookup_ko(subject, fence, MemoryRecordClass::Receipt, key)? {
                activation::IdentityProbe::Miss => return Ok(None),
                activation::IdentityProbe::Inconsistent(fault) => {
                    self.invalidate_projection_on_fault(fence, fault);
                    return Err(KError::Retryable(
                        "memory identity projection inconsistent".into(),
                    ));
                }
                activation::IdentityProbe::Hit(ko) => *ko,
            };
        if text_value(&ko.extensions, DIGEST) != Some(fingerprint) {
            return Err(invalid(
                "batch identity already used with different content",
            ));
        }
        let mut ko = self.get(subject.clone(), &ko.koid)?;
        let fresh = AuthManager::load(&self.repo)?;
        fresh.authorize(subject, &ko, Action::Read)?;
        fresh.masker(subject).apply(&mut ko);
        let inserted = int_value(&ko.properties, "inserted")
            .ok_or_else(|| invalid("batch result unavailable"))?;
        let deduplicated = int_value(&ko.properties, "deduplicated")
            .ok_or_else(|| invalid("batch result unavailable"))?;
        Ok(Some(MemoryAppendResult {
            inserted: inserted as usize,
            deduplicated: deduplicated as usize,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_memory_batch_indexed(
        &self,
        subject: &Subject,
        batch_key: &str,
        batch_digest: &str,
        records: &[MemoryEvidenceRecord],
        fingerprints: &[String],
        fence: &activation::MemoryProjectionFence,
        evidence_capacity: &OwnerCapacity,
        receipt_capacity: &OwnerCapacity,
    ) -> KResult<Option<(Vec<TransactionOp>, MemoryAppendResult)>> {
        if self
            .memory_batch_result_indexed(subject, fence, batch_key, batch_digest)?
            .is_some()
        {
            return Ok(None);
        }
        let mut seen_in_batch: HashMap<String, String> = HashMap::new();
        let mut ops = Vec::new();
        for (index, (record, fp)) in records.iter().zip(fingerprints).enumerate() {
            let key = match &record.event_id {
                Some(id) => digest(&serde_json::json!([1, record.source_id, id])),
                None => digest(&serde_json::json!([2, batch_key, index])),
            };
            if let Some(prev) = seen_in_batch.get(&key) {
                if prev != fp {
                    return Err(invalid(
                        "event identity already used with different content",
                    ));
                }
                continue;
            }
            match self.indexed_point_lookup_ko(subject, fence, MemoryRecordClass::Evidence, &key)? {
                activation::IdentityProbe::Miss => {}
                activation::IdentityProbe::Inconsistent(fault) => {
                    self.invalidate_projection_on_fault(fence, fault);
                    return Err(KError::Retryable(
                        "memory identity projection inconsistent".into(),
                    ));
                }
                activation::IdentityProbe::Hit(existing_ko) => {
                    let old_fp = text_value(&existing_ko.extensions, DIGEST)
                        .ok_or_else(|| invalid("indexed event missing digest"))?;
                    if old_fp != fp {
                        return Err(invalid(
                            "event identity already used with different content",
                        ));
                    }
                    seen_in_batch.insert(key, fp.clone());
                    continue;
                }
            }
            seen_in_batch.insert(key.clone(), fp.clone());
            ops.push(operation(record.clone().request(subject, key, fp.clone())));
        }
        activation::check_indexed_capacity(evidence_capacity, &ops)?;
        let result = MemoryAppendResult {
            inserted: ops.len(),
            deduplicated: records.len() - ops.len(),
        };
        let mut manifest = new_request(
            subject,
            MEMORY_BATCH_TYPE,
            batch_key.into(),
            batch_digest.into(),
        );
        manifest
            .properties
            .insert("inserted".into(), Value::Int(result.inserted as i64));
        manifest.properties.insert(
            "deduplicated".into(),
            Value::Int(result.deduplicated as i64),
        );
        let manifest = operation(manifest);
        activation::check_indexed_capacity(receipt_capacity, std::slice::from_ref(&manifest))?;
        ops.push(manifest);
        Ok(Some((ops, result)))
    }

    fn memory_batch_result(
        &self,
        subject: &Subject,
        key: &str,
        fingerprint: &str,
    ) -> KResult<Option<MemoryAppendResult>> {
        for ko in self.owned_memory(subject, MEMORY_BATCH_TYPE)? {
            if text_value(&ko.extensions, KEY) != Some(key) {
                continue;
            }
            if text_value(&ko.extensions, DIGEST) != Some(fingerprint) {
                return Err(invalid(
                    "batch identity already used with different content",
                ));
            }
            let mut ko = self.get(subject.clone(), &ko.koid)?;
            let fresh = AuthManager::load(&self.repo)?;
            fresh.authorize(subject, &ko, Action::Read)?;
            fresh.masker(subject).apply(&mut ko);
            let inserted = int_value(&ko.properties, "inserted")
                .ok_or_else(|| invalid("batch result unavailable"))?;
            let deduplicated = int_value(&ko.properties, "deduplicated")
                .ok_or_else(|| invalid("batch result unavailable"))?;
            return Ok(Some(MemoryAppendResult {
                inserted: inserted as usize,
                deduplicated: deduplicated as usize,
            }));
        }
        Ok(None)
    }

    fn prepare_memory_batch(
        &self,
        subject: &Subject,
        batch_key: &str,
        batch_digest: &str,
        records: &[MemoryEvidenceRecord],
        fingerprints: &[String],
    ) -> KResult<Option<(Vec<TransactionOp>, MemoryAppendResult)>> {
        if self
            .memory_batch_result(subject, batch_key, batch_digest)?
            .is_some()
        {
            return Ok(None);
        }
        let mut existing = HashMap::new();
        let inventory = self.owned_memory(subject, MEMORY_EVIDENCE_TYPE)?;
        for ko in &inventory {
            if let (Some(key), Some(fp)) = (
                text_value(&ko.extensions, KEY),
                text_value(&ko.extensions, DIGEST),
            ) {
                existing.insert(key.to_owned(), fp.to_owned());
            }
        }
        let mut ops = Vec::new();
        for (index, (record, fp)) in records.iter().zip(fingerprints).enumerate() {
            let key = match &record.event_id {
                Some(id) => digest(&serde_json::json!([1, record.source_id, id])),
                None => digest(&serde_json::json!([2, batch_key, index])),
            };
            if let Some(old) = existing.get(&key) {
                if old != fp {
                    return Err(invalid(
                        "event identity already used with different content",
                    ));
                }
                continue;
            }
            existing.insert(key.clone(), fp.clone());
            ops.push(operation(record.clone().request(subject, key, fp.clone())));
        }
        check_inventory_capacity(&inventory, &ops)?;
        let result = MemoryAppendResult {
            inserted: ops.len(),
            deduplicated: records.len() - ops.len(),
        };
        let mut manifest = new_request(
            subject,
            MEMORY_BATCH_TYPE,
            batch_key.into(),
            batch_digest.into(),
        );
        manifest
            .properties
            .insert("inserted".into(), Value::Int(result.inserted as i64));
        manifest.properties.insert(
            "deduplicated".into(),
            Value::Int(result.deduplicated as i64),
        );
        let manifest = operation(manifest);
        check_inventory_capacity(
            &self.owned_memory(subject, MEMORY_BATCH_TYPE)?,
            std::slice::from_ref(&manifest),
        )?;
        ops.push(manifest);
        Ok(Some((ops, result)))
    }

    /// Retrieve evidence using source BM25, passage BM25 and model-matched dense retrieval.
    pub fn search_memory_evidence(
        &self,
        subject: Subject,
        query: &MemoryEvidenceQuery,
    ) -> KResult<Vec<MemorySourceHit>> {
        Ok(self
            .search_memory_evidence_with_diagnostics(subject, query)?
            .sources)
    }

    pub fn search_memory_evidence_with_diagnostics(
        &self,
        subject: Subject,
        query: &MemoryEvidenceQuery,
    ) -> KResult<MemorySearchResult> {
        validate_memory_query(query)?;
        if let Some(result) = self.indexed_memory_search(&subject, query)? {
            return Ok(result);
        }
        self.search_memory_evidence_reference(subject, query)
    }

    /// Exact, authorization-aware reference path; useful for regression checks and cache bypass.
    pub fn search_memory_evidence_reference(
        &self,
        subject: Subject,
        query: &MemoryEvidenceQuery,
    ) -> KResult<MemorySearchResult> {
        validate_memory_query(query)?;
        for _ in 0..4 {
            let head = self.journal_head()?;
            let generation = self.memory_auth_generation.load(Ordering::Acquire);
            let result = self.exact_memory_search(&subject, query)?;
            if self.journal_head()? == head
                && self.memory_auth_generation.load(Ordering::Acquire) == generation
            {
                return Ok(result);
            }
        }
        Err(KError::Retryable(
            "memory reference changed during lookup".into(),
        ))
    }

    fn exact_memory_search(
        &self,
        subject: &Subject,
        query: &MemoryEvidenceQuery,
    ) -> KResult<MemorySearchResult> {
        let fresh = AuthManager::load(&self.repo)?;
        let mut fresh_masker = fresh.masker(subject);
        let ids = self
            .repo
            .scan_tenant_type(subject.tenant.as_deref(), MEMORY_EVIDENCE_TYPE)?;
        let mut owned_count = 0;
        let mut bytes = 0usize;
        let now = self.clock.millis();
        let mut masker = self.masker(subject);
        let mut sources = BTreeMap::new();
        for id in ids {
            let Some(mut ko) =
                self.readable_object(subject, &mut masker, MEMORY_EVIDENCE_TYPE, &id)?
            else {
                continue;
            };
            if !self.memory_writer_recorded(&id)?
                || !ko.valid_at(now)
                || ko.security.owner != subject.name
                || ko.metadata.tenant != subject.tenant
                || fresh.authorize(subject, &ko, Action::Read).is_err()
            {
                continue;
            }
            fresh_masker.apply(&mut ko);
            owned_count += 1;
            if owned_count > MAX_RECORDS {
                return Err(invalid("owner memory scan exceeds supported bound"));
            }
            if !matches_query(&ko, query) {
                continue;
            }
            let Some(source) = text_value(&ko.properties, "source_id") else {
                continue;
            };
            if text_value(&ko.properties, "content").is_none() {
                continue;
            }
            bytes = bytes.saturating_add(codec::encode_ko(&ko).len());
            if bytes > MAX_SCAN_BYTES {
                return Err(invalid("owner memory scan exceeds byte bound"));
            }
            sources
                .entry(source.to_owned())
                .or_insert_with(Vec::new)
                .push(ko);
        }
        let materialized = sources.values().map(Vec::len).sum();
        Ok(MemorySearchResult {
            sources: rank_sources(sources, query),
            diagnostics: MemorySearchDiagnostics {
                records_indexed: owned_count,
                materialized,
                ..Default::default()
            },
        })
    }
}

fn validate_memory_query(query: &MemoryEvidenceQuery) -> KResult<()> {
    if query.limit == 0
        || query.limit > 100
        || query.text.len() > 16384
        || query.vectors.len() > 4
        || query.vectors.iter().any(|v| !vector_valid(v))
        || query
            .observed_from_ms
            .zip(query.observed_before_ms)
            .is_some_and(|(a, b)| a >= b)
    {
        return Err(invalid("invalid memory search"));
    }
    Ok(())
}

fn source_identity(source: &str) -> String {
    digest(&serde_json::json!(["source", 1, source]))
}

fn matches_query(ko: &KnowledgeObject, query: &MemoryEvidenceQuery) -> bool {
    if query
        .source_id
        .as_deref()
        .is_some_and(|source| text_value(&ko.properties, "source_id") != Some(source))
    {
        return false;
    }
    if query.source_key.as_ref().is_some_and(|key| {
        text_value(&ko.properties, "source_id").is_none_or(|source| source_identity(source) != *key)
    }) {
        return false;
    }
    let at = int_value(&ko.properties, "observed_at_ms");
    query
        .observed_from_ms
        .is_none_or(|from| at.is_some_and(|t| t >= from))
        && query
            .observed_before_ms
            .is_none_or(|before| at.is_some_and(|t| t < before))
}

// Preserve mixed alphanumeric tokens and normalize Latin inflections and accents
// consistently at indexing and query time. Compound identifiers remain phrases.
const PHRASE_SEPARATOR: char = '\u{1f}';
const MAX_LEXICAL_CACHE: usize = 32_768;

fn lexical_words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric() && !unicode_normalization::char::is_combining_mark(c))
        .filter(|s| !s.is_empty())
}

fn memory_term(raw: &str, stemmer: &frostem::Stemmer) -> String {
    use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};
    let mut lower = raw.to_lowercase();
    if !lower.is_ascii() {
        let mut latin = false;
        let normalized: String = lower
            .nfd()
            .filter(|&c| {
                if is_combining_mark(c) {
                    return !latin;
                }
                latin = c.is_ascii_alphabetic();
                true
            })
            .collect();
        lower = normalized.nfc().collect();
    }
    if lower.len() > 2 && lower.bytes().all(|b| b.is_ascii_alphabetic()) {
        return stemmer.stem(&lower).into_owned();
    }
    lower
}

struct MemoryLexicon {
    stemmer: frostem::Stemmer,
    cache: HashMap<String, String>,
}

impl MemoryLexicon {
    fn new() -> Self {
        Self {
            stemmer: frostem::Stemmer::new(frostem::Algorithm::Porter),
            cache: HashMap::new(),
        }
    }

    fn normalize(&mut self, raw: &str) -> String {
        if let Some(term) = self.cache.get(raw) {
            return term.clone();
        }
        let term = memory_term(raw, &self.stemmer);
        if self.cache.len() < MAX_LEXICAL_CACHE {
            self.cache.insert(raw.to_owned(), term.clone());
        }
        term
    }
}

fn memory_query_terms(text: &str, lexicon: &mut MemoryLexicon) -> BTreeSet<String> {
    // The established SDK removes conversational scaffolding before FTS ranking.
    const STOP: &str = "a an the of to and or in on at for from by with is are was were be been being it its this that these those which what where when how do does did have has had can could would should i we you my our your please answer final question based given using use mark following option options select true false";
    let stop: HashSet<_> = STOP.split_whitespace().collect();
    let mut terms = BTreeSet::new();
    for raw in text
        .split(|c: char| {
            !c.is_alphanumeric()
                && !matches!(c, '-' | '_')
                && !unicode_normalization::char::is_combining_mark(c)
        })
        .filter(|s| !s.is_empty())
    {
        let words: Vec<_> = lexical_words(raw).collect();
        if words.is_empty() {
            continue;
        }
        if words.len() == 1 {
            let lower = words[0].to_lowercase();
            if stop.contains(lower.as_str())
                || (lower.chars().count() == 1 && !lower.bytes().all(|b| b.is_ascii_digit()))
            {
                continue;
            }
        }
        let term = words
            .into_iter()
            .map(|word| lexicon.normalize(word))
            .collect::<Vec<_>>()
            .join(&PHRASE_SEPARATOR.to_string());
        terms.insert(term);
        if terms.len() == 24 {
            break;
        }
    }
    terms
}

#[derive(Default)]
struct Terms {
    frequencies: HashMap<String, usize>,
    length: usize,
}
impl Terms {
    fn extend(&mut self, text: &str, query: &BTreeSet<String>, lexicon: &mut MemoryLexicon) {
        let tokens: Vec<_> = lexical_words(text)
            .map(|raw| lexicon.normalize(raw))
            .collect();
        self.length += tokens.len();
        for term in &tokens {
            if query.contains(term) {
                *self.frequencies.entry(term.clone()).or_default() += 1;
            }
        }
        for phrase in query.iter().filter(|term| term.contains(PHRASE_SEPARATOR)) {
            let parts: Vec<_> = phrase.split(PHRASE_SEPARATOR).collect();
            let count = tokens
                .windows(parts.len())
                .filter(|window| window.iter().map(String::as_str).eq(parts.iter().copied()))
                .count();
            if count > 0 {
                *self.frequencies.entry(phrase.clone()).or_default() += count;
            }
        }
    }
    fn from_ko(
        ko: &KnowledgeObject,
        query: &BTreeSet<String>,
        lexicon: &mut MemoryLexicon,
    ) -> Self {
        let mut terms = Self::default();
        if let Some(text) = text_value(&ko.properties, "content") {
            terms.extend(text, query, lexicon);
        }
        if let Some(Value::List(entities)) = ko.properties.get("entities") {
            for entity in entities {
                if let Value::Text(text) = entity {
                    terms.extend(text, query, lexicon);
                }
            }
        }
        terms
    }
    fn add(&mut self, other: &Self) {
        self.length += other.length;
        for (term, count) in &other.frequencies {
            *self.frequencies.entry(term.clone()).or_default() += count;
        }
    }
}

fn bm25(docs: &[Terms], query: &BTreeSet<String>) -> Vec<f32> {
    let count = docs.len() as f32;
    let avg = (docs.iter().map(|d| d.length).sum::<usize>() as f32 / count.max(1.0)).max(1.0);
    let weights: Vec<_> = query
        .iter()
        .map(|term| {
            let df = docs
                .iter()
                .filter(|d| d.frequencies.contains_key(term))
                .count() as f32;
            (term, ((count - df + 0.5) / (df + 0.5)).ln().max(1e-6))
        })
        .collect();
    docs.iter()
        .map(|doc| {
            weights
                .iter()
                .map(|(term, idf)| {
                    let tf = *doc.frequencies.get(*term).unwrap_or(&0) as f32;
                    idf * tf * 2.2 / (tf + 1.2 * (0.25 + 0.75 * doc.length as f32 / avg))
                })
                .sum()
        })
        .collect()
}

fn dense_score(ko: &KnowledgeObject, query: &MemoryVector) -> f32 {
    let Some(semantic) = &ko.semantic else {
        return 0.0;
    };
    let Some(vector) = &semantic.embedding else {
        return 0.0;
    };
    if semantic.embedding_model.as_deref() != Some(query.model.as_str())
        || vector.len() != query.values.len()
    {
        return 0.0;
    }
    cosine(vector, &query.values).max(0.0)
}

fn add_rrf(scores: &mut [f32], channel: &[f32], weight: f32) {
    let mut rank: Vec<_> = (0..scores.len()).filter(|&i| channel[i] > 0.0).collect();
    rank.sort_by(|&a, &b| channel[b].total_cmp(&channel[a]).then(a.cmp(&b)));
    for (r, i) in rank.into_iter().enumerate() {
        scores[i] += weight / (60.0 + r as f32 + 1.0);
    }
}

fn memory_filter_only(query: &MemoryEvidenceQuery) -> bool {
    query.text.trim().is_empty()
        && query.vectors.is_empty()
        && (query.source_id.is_some()
            || query.source_key.is_some()
            || query.observed_from_ms.is_some()
            || query.observed_before_ms.is_some())
}

/// Shared P0 source and passage rank fusion for indexed and exact-scan paths.
fn fuse_memory_channels(
    lexical: &[f32],
    passages: &[f32],
    offsets: &[usize],
    mut dense: Vec<Vec<f32>>,
) -> (Vec<f32>, Vec<Vec<f32>>) {
    let maxima = |scores: &[f32]| {
        offsets
            .windows(2)
            .map(|w| scores[w[0]..w[1]].iter().copied().fold(0.0, f32::max))
            .collect::<Vec<_>>()
    };
    let mut fused = vec![0.0; lexical.len()];
    add_rrf(&mut fused, lexical, 1.0);
    dense.retain(|scores| scores.iter().any(|score| *score > 0.0));
    let dense_weight = 2.0 / dense.len().max(1) as f32;
    if !dense.is_empty() {
        add_rrf(&mut fused, &maxima(passages), 0.5);
        for scores in &dense {
            add_rrf(&mut fused, &maxima(scores), dense_weight);
        }
    }
    let ranks = offsets
        .windows(2)
        .map(|w| {
            let mut ranks = vec![0.0; w[1] - w[0]];
            add_rrf(&mut ranks, &passages[w[0]..w[1]], 1.0);
            for scores in &dense {
                add_rrf(&mut ranks, &scores[w[0]..w[1]], dense_weight);
            }
            ranks
        })
        .collect();
    (fused, ranks)
}

fn rank_sources(
    sources: BTreeMap<String, Vec<KnowledgeObject>>,
    query: &MemoryEvidenceQuery,
) -> Vec<MemorySourceHit> {
    let mut lexicon = MemoryLexicon::new();
    let terms = memory_query_terms(&query.text, &mut lexicon);
    let filter_only = memory_filter_only(query);
    let (mut output, mut source_docs, mut passage_docs, mut offsets) =
        (Vec::new(), Vec::new(), Vec::new(), vec![0]);
    let mut dense = vec![Vec::new(); query.vectors.len()];
    for (source_id, mut passages) in sources {
        passages.sort_by_key(|ko| ko.koid);
        let mut source = Terms::default();
        for ko in &passages {
            let doc = Terms::from_ko(ko, &terms, &mut lexicon);
            source.add(&doc);
            passage_docs.push(doc);
            for (scores, model_query) in dense.iter_mut().zip(&query.vectors) {
                scores.push(dense_score(ko, model_query));
            }
        }
        offsets.push(passage_docs.len());
        source_docs.push(source);
        output.push(MemorySourceHit {
            source_key: source_identity(&source_id),
            source_id,
            score: 0.0,
            passages,
        });
    }
    let lexical = bm25(&source_docs, &terms);
    let passages = bm25(&passage_docs, &terms);
    let (fused, passage_ranks) = fuse_memory_channels(&lexical, &passages, &offsets, dense);
    for (i, hit) in output.iter_mut().enumerate() {
        hit.score = if filter_only { 1.0 } else { fused[i] };
        let mut ranked: Vec<_> = std::mem::take(&mut hit.passages)
            .into_iter()
            .zip(passage_ranks[i].iter().copied())
            .collect();
        ranked.sort_by(|(a, sa), (b, sb)| {
            sb.total_cmp(sa)
                .then_with(|| {
                    if filter_only {
                        int_value(&b.properties, "observed_at_ms")
                            .cmp(&int_value(&a.properties, "observed_at_ms"))
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .then(a.koid.cmp(&b.koid))
        });
        hit.passages = ranked.into_iter().take(3).map(|(ko, _)| ko).collect();
    }
    output.retain(|hit| hit.score > 0.0);
    output.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(a.source_id.cmp(&b.source_id))
    });
    output.truncate(query.limit);
    output
}
