//! Typed, validated vertical stores over `Embedded` for Niches #6, #7, #8, and #10
//! (Niche #9 lives in [`crate::guard`]).
//!
//! All stores validate caller inputs fail-closed before touching the kernel:
//! - Rejects empty/whitespace identifiers, NUL bytes, and oversized text fields.
//! - Rejects unsafe artifact URI schemes (`javascript:`, `file:`, `data:`) and `..` traversal.
//! - Rejects non-finite or out-of-range confidence values (`NaN`, `Inf`, `< 0.0`, `> 1.0`).
//! - Rejects negative contract monetary caps.

use crate::embedded::{ContradictionRecord, Embedded};
use crate::error::{Error, McpError};
use crate::guard::offline_embedding;
use crate::tools::{KnowledgeObject, RelationshipInput, RememberParams};
use serde_json::{json, Map, Value};

pub const MAX_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_ID_BYTES: usize = 256;

pub const POLICY_TYPE: &str = "compliance:policy";
pub const EVIDENCE_TYPE: &str = "compliance:evidence";
pub const ADR_TYPE: &str = "eng:adr";
pub const CLAUSE_TYPE: &str = "legal:clause";
pub const CLAIM_TYPE: &str = "research:claim";

fn invalid(msg: impl Into<String>) -> Error {
    Error::Mcp(McpError::invalid_argument(msg.into()))
}

fn validate_non_empty(val: &str, field: &str, max_bytes: usize) -> Result<String, Error> {
    if val.contains('\0') {
        return Err(invalid(format!("{field} must not contain NUL bytes")));
    }
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return Err(invalid(format!("{field} must not be empty")));
    }
    if trimmed.len() > max_bytes {
        return Err(invalid(format!(
            "{field} exceeds maximum length of {max_bytes} bytes"
        )));
    }
    Ok(trimmed.to_string())
}

fn validate_artifact_ref(raw: &str) -> Result<String, Error> {
    let clean = validate_non_empty(raw, "artifact_ref", 1024)?;
    let lower = clean.to_ascii_lowercase();
    if lower.contains("..") {
        return Err(invalid("artifact_ref must not contain '..' path traversal"));
    }
    for forbidden in ["javascript:", "data:", "file:", "vbscript:"] {
        if lower.starts_with(forbidden) {
            return Err(invalid(format!(
                "artifact_ref scheme '{forbidden}' is forbidden"
            )));
        }
    }
    if clean.contains('\\') || clean.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(invalid(
            "artifact_ref must not contain backslashes or control characters",
        ));
    }
    Ok(clean)
}

fn validate_confidence(conf: f64) -> Result<f64, Error> {
    if !conf.is_finite() || !(0.0..=1.0).contains(&conf) {
        return Err(invalid("confidence must be finite and within [0.0, 1.0]"));
    }
    Ok(conf)
}

// ---------------------------------------------------------------------------
// Niche #6 — Compliance, Audit & Regulatory Evidence Vault
// ---------------------------------------------------------------------------

pub struct ComplianceVault<'a> {
    emb: &'a Embedded,
}

impl<'a> ComplianceVault<'a> {
    pub fn new(emb: &'a Embedded) -> Self {
        Self { emb }
    }

    pub async fn record_policy(
        &self,
        framework: &str,
        control_id: &str,
        status: &str,
        summary: &str,
    ) -> Result<(String, u64), Error> {
        let fw = validate_non_empty(framework, "framework", MAX_ID_BYTES)?;
        let cid = validate_non_empty(control_id, "control_id", MAX_ID_BYTES)?;
        let st = validate_non_empty(status, "status", 64)?;
        let sum = validate_non_empty(summary, "summary", MAX_TEXT_BYTES)?;

        let mut props = Map::new();
        props.insert("framework".into(), json!(fw));
        props.insert("control_id".into(), json!(cid));
        props.insert("status".into(), json!(st));
        props.insert("summary".into(), json!(sum));

        let rem = self
            .emb
            .remember(RememberParams {
                type_name: POLICY_TYPE.into(),
                properties: Some(props),
                tags: Some(vec![format!("framework:{fw}"), format!("control:{cid}")]),
                ..Default::default()
            })
            .await?;
        Ok((rem.koid, rem.commit_ts >> 16))
    }

    pub async fn update_policy_status(
        &self,
        policy_koid: &str,
        framework: &str,
        control_id: &str,
        status: &str,
        summary: &str,
    ) -> Result<(String, u64), Error> {
        let fw = validate_non_empty(framework, "framework", MAX_ID_BYTES)?;
        let cid = validate_non_empty(control_id, "control_id", MAX_ID_BYTES)?;
        let st = validate_non_empty(status, "status", 64)?;
        let sum = validate_non_empty(summary, "summary", MAX_TEXT_BYTES)?;

        let mut props = Map::new();
        props.insert("framework".into(), json!(fw));
        props.insert("control_id".into(), json!(cid));
        props.insert("status".into(), json!(st));
        props.insert("summary".into(), json!(sum));

        let rem = self
            .emb
            .remember(RememberParams {
                type_name: POLICY_TYPE.into(),
                koid: Some(policy_koid.to_string()),
                properties: Some(props),
                ..Default::default()
            })
            .await?;
        Ok((rem.koid, rem.commit_ts >> 16))
    }

    pub async fn attach_evidence(
        &self,
        policy_koid: &str,
        artifact_ref: &str,
        summary: &str,
    ) -> Result<String, Error> {
        let _ = validate_non_empty(policy_koid, "policy_koid", MAX_ID_BYTES)?;
        let art = validate_artifact_ref(artifact_ref)?;
        let sum = validate_non_empty(summary, "summary", MAX_TEXT_BYTES)?;
        // Verify target policy exists before creating an orphaned evidence edge.
        let _ = self.emb.get(policy_koid).await?;

        let mut props = Map::new();
        props.insert("artifact_ref".into(), json!(art));
        props.insert("summary".into(), json!(sum));

        let rem = self
            .emb
            .remember(RememberParams {
                type_name: EVIDENCE_TYPE.into(),
                properties: Some(props),
                relationships: Some(vec![RelationshipInput {
                    rel_type: "evidences".into(),
                    target: policy_koid.to_string(),
                }]),
                ..Default::default()
            })
            .await?;
        Ok(rem.koid)
    }

    pub async fn audit_snapshot_as_of(
        &self,
        policy_koid: &str,
        ts_ms: u64,
    ) -> Result<Option<KnowledgeObject>, Error> {
        self.emb.get_as_of(policy_koid, ts_ms).await
    }

    pub async fn erase_policy_and_evidence(&self, policy_koid: &str) -> Result<Value, Error> {
        self.emb
            .forget_cascade(policy_koid, "erase", EVIDENCE_TYPE, "evidences")
            .await
    }
}

// ---------------------------------------------------------------------------
// Niche #7 — Contradiction-Aware Engineering Decision Memory
// ---------------------------------------------------------------------------

pub struct DecisionMemory<'a> {
    emb: &'a Embedded,
}

impl<'a> DecisionMemory<'a> {
    pub fn new(emb: &'a Embedded) -> Self {
        Self { emb }
    }

    pub async fn record_adr(
        &self,
        title: &str,
        field_key: &str,
        field_value: &str,
        status: &str,
        summary: &str,
    ) -> Result<String, Error> {
        let t = validate_non_empty(title, "title", MAX_ID_BYTES)?;
        let fk = validate_non_empty(field_key, "field_key", 128)?;
        let fv = validate_non_empty(field_value, "field_value", MAX_ID_BYTES)?;
        let st = validate_non_empty(status, "status", 64)?;
        let sum = validate_non_empty(summary, "summary", MAX_TEXT_BYTES)?;

        let mut props = Map::new();
        props.insert("title".into(), json!(t));
        props.insert(fk, json!(fv));
        props.insert("status".into(), json!(st));
        props.insert("summary".into(), json!(sum));

        let embed_text = format!("{t} {sum}");
        let rem = self
            .emb
            .remember(RememberParams {
                type_name: ADR_TYPE.into(),
                properties: Some(props),
                embedding: Some(offline_embedding(&embed_text)),
                ..Default::default()
            })
            .await?;
        Ok(rem.koid)
    }

    pub async fn supersede_adr(
        &self,
        old_koid: &str,
        new_title: &str,
        field_key: &str,
        field_value: &str,
        summary: &str,
    ) -> Result<String, Error> {
        let fk = validate_non_empty(field_key, "field_key", 128)?;
        let fv = validate_non_empty(field_value, "field_value", MAX_ID_BYTES)?;
        let t = validate_non_empty(new_title, "new_title", MAX_ID_BYTES)?;
        let sum = validate_non_empty(summary, "summary", MAX_TEXT_BYTES)?;

        let old = self.emb.get(old_koid).await?;
        let old_embed_text = format!(
            "{} {}",
            old.properties
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or(""),
            old.properties
                .get("summary")
                .and_then(|v| v.as_str())
                .unwrap_or("")
        );
        let mut old_props = old.properties;
        old_props.insert("status".into(), json!("deprecated"));
        self.emb
            .remember(RememberParams {
                type_name: ADR_TYPE.into(),
                koid: Some(old_koid.to_string()),
                properties: Some(old_props),
                embedding: Some(offline_embedding(&old_embed_text)),
                ..Default::default()
            })
            .await?;

        let mut new_props = Map::new();
        new_props.insert("title".into(), json!(t));
        new_props.insert(fk, json!(fv));
        new_props.insert("status".into(), json!("accepted"));
        new_props.insert("summary".into(), json!(sum));

        let rem = self
            .emb
            .remember(RememberParams {
                type_name: ADR_TYPE.into(),
                properties: Some(new_props),
                relationships: Some(vec![RelationshipInput {
                    rel_type: "supersedes".into(),
                    target: old_koid.to_string(),
                }]),
                embedding: Some(offline_embedding(&format!("{t} {sum}"))),
                ..Default::default()
            })
            .await?;
        Ok(rem.koid)
    }

    pub async fn find_conflicts(
        &self,
        field_key: &str,
        threshold: f32,
    ) -> Result<Vec<ContradictionRecord>, Error> {
        let fk = validate_non_empty(field_key, "field_key", 128)?;
        self.emb
            .list_contradictions(ADR_TYPE, &fk, threshold, 50, None)
            .await
    }

    pub async fn lineage(&self, koid: &str) -> Result<Value, Error> {
        self.emb.trace(koid).await
    }
}

// ---------------------------------------------------------------------------
// Niche #8 — Legal, Contract & Due-Diligence Redline Graph
// ---------------------------------------------------------------------------

pub struct ContractGraph<'a> {
    emb: &'a Embedded,
}

impl<'a> ContractGraph<'a> {
    pub fn new(emb: &'a Embedded) -> Self {
        Self { emb }
    }

    pub async fn record_clause(
        &self,
        deal: &str,
        clause_id: &str,
        text: &str,
        cap_usd: i64,
    ) -> Result<(String, u64), Error> {
        let d = validate_non_empty(deal, "deal", MAX_ID_BYTES)?;
        let c = validate_non_empty(clause_id, "clause_id", MAX_ID_BYTES)?;
        let txt = validate_non_empty(text, "text", MAX_TEXT_BYTES)?;
        if cap_usd < 0 {
            return Err(invalid("cap_usd must not be negative"));
        }

        let mut props = Map::new();
        props.insert("deal".into(), json!(d));
        props.insert("clause_id".into(), json!(c));
        props.insert("text".into(), json!(txt));
        props.insert("cap_usd".into(), json!(cap_usd));

        let rem = self
            .emb
            .remember(RememberParams {
                type_name: CLAUSE_TYPE.into(),
                properties: Some(props),
                ..Default::default()
            })
            .await?;
        Ok((rem.koid, rem.commit_ts >> 16))
    }

    pub async fn amend_clause(
        &self,
        original_koid: &str,
        deal: &str,
        amendment_id: &str,
        text: &str,
        new_cap_usd: i64,
    ) -> Result<(String, u64), Error> {
        let d = validate_non_empty(deal, "deal", MAX_ID_BYTES)?;
        let aid = validate_non_empty(amendment_id, "amendment_id", MAX_ID_BYTES)?;
        let txt = validate_non_empty(text, "text", MAX_TEXT_BYTES)?;
        if new_cap_usd < 0 {
            return Err(invalid("new_cap_usd must not be negative"));
        }
        let orig = self.emb.get(original_koid).await?;

        let mut amend_props = Map::new();
        amend_props.insert("deal".into(), json!(d));
        amend_props.insert("clause_id".into(), json!(aid));
        amend_props.insert("text".into(), json!(txt));
        amend_props.insert("cap_usd".into(), json!(new_cap_usd));

        let amend = self
            .emb
            .remember(RememberParams {
                type_name: CLAUSE_TYPE.into(),
                properties: Some(amend_props),
                relationships: Some(vec![RelationshipInput {
                    rel_type: "amends".into(),
                    target: original_koid.to_string(),
                }]),
                ..Default::default()
            })
            .await?;

        let mut updated = orig.properties;
        updated.insert("text".into(), json!(txt));
        updated.insert("cap_usd".into(), json!(new_cap_usd));
        let orig_up = self
            .emb
            .remember(RememberParams {
                type_name: CLAUSE_TYPE.into(),
                koid: Some(original_koid.to_string()),
                properties: Some(updated),
                ..Default::default()
            })
            .await?;
        Ok((amend.koid, orig_up.commit_ts >> 16))
    }

    pub async fn clause_at_closing(
        &self,
        clause_koid: &str,
        closing_ts_ms: u64,
    ) -> Result<Option<KnowledgeObject>, Error> {
        self.emb.get_as_of(clause_koid, closing_ts_ms).await
    }

    pub async fn clause_history(&self, clause_koid: &str) -> Result<Value, Error> {
        self.emb.trace(clause_koid).await
    }
}

// ---------------------------------------------------------------------------
// Niche #10 — Clinical & Lab Research Evidence Tracker
// ---------------------------------------------------------------------------

pub struct ResearchTracker<'a> {
    emb: &'a Embedded,
}

impl<'a> ResearchTracker<'a> {
    pub fn new(emb: &'a Embedded) -> Self {
        Self { emb }
    }

    pub async fn record_claim(
        &self,
        topic: &str,
        result: &str,
        confidence: f64,
        source: &str,
        summary: &str,
    ) -> Result<String, Error> {
        let top = validate_non_empty(topic, "topic", MAX_ID_BYTES)?;
        let res = validate_non_empty(result, "result", MAX_ID_BYTES)?;
        let conf = validate_confidence(confidence)?;
        let src = validate_non_empty(source, "source", MAX_ID_BYTES)?;
        let sum = validate_non_empty(summary, "summary", MAX_TEXT_BYTES)?;

        let mut props = Map::new();
        props.insert("topic".into(), json!(top));
        props.insert("result".into(), json!(res));
        props.insert("confidence".into(), json!(conf));
        props.insert("source".into(), json!(src));
        props.insert("summary".into(), json!(sum));

        let rem = self
            .emb
            .remember(RememberParams {
                type_name: CLAIM_TYPE.into(),
                properties: Some(props),
                embedding: Some(offline_embedding(&format!("{top} {sum}"))),
                ..Default::default()
            })
            .await?;
        Ok(rem.koid)
    }

    pub async fn find_conflicting_claims(
        &self,
        threshold: f32,
        koid_filter: Option<&str>,
    ) -> Result<Vec<ContradictionRecord>, Error> {
        self.emb
            .list_contradictions(CLAIM_TYPE, "result", threshold, 50, koid_filter)
            .await
    }

    pub async fn claim_at_version(
        &self,
        koid: &str,
        version: u64,
    ) -> Result<KnowledgeObject, Error> {
        self.emb.get_version(koid, version).await
    }
}
