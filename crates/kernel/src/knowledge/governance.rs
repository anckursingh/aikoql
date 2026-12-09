//! Governed ontology records: published ontology versions, their impact reports, the decisions
//! behind them and element certifications.
//!
//! These are written only by publication, which commits an ontology version, its impact report
//! and its decision in one batch. The kernel fills in what the records say about the change (the
//! previous version, the semantic version, the change level and the changed elements) from the head
//! it reads under its write lock, so no caller can claim them. Every other write of these types,
//! including forgetting one, is refused with `ONT-GOV-009`.

use super::kom::KOID;
use super::ontology::ONTOLOGY_TYPE;
use crate::{KnowledgeContext, Metadata, PropertyMap, SecurityDescriptor};

/// The impact report of one published ontology version.
pub const IMPACT_TYPE: &str = "aikoql:ontology-impact";
/// A recorded decision: who decided what, under which policy, on what evidence and why.
pub const DECISION_TYPE: &str = "aikoql:decision";
/// A certification of one ontology element.
pub const CERTIFICATION_TYPE: &str = "aikoql:certification";

/// Whether objects of `ty` are written only by publication.
pub fn is_governed_type(ty: &str) -> bool {
    matches!(
        ty,
        ONTOLOGY_TYPE | IMPACT_TYPE | DECISION_TYPE | CERTIFICATION_TYPE
    )
}

/// Something outside the ontology that uses it: a saved query, view, report, agent or program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dependent {
    /// What it is: "view", "report", "agent", "program", "workflow", "trigger" or "query".
    pub kind: String,
    pub koid: KOID,
    /// The changed elements it uses, as `section/element`.
    pub uses: Vec<String>,
}

/// Why a version is published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecisionInput {
    /// What was decided: "publish", "rediscover" or "rollback".
    pub kind: String,
    /// The policy the decision was made under, and its version.
    pub policy: String,
    pub policy_version: u32,
    pub rationale: Option<String>,
    /// The objects the decision rests on (proposals, evidence, a prior version).
    pub evidence: Vec<KOID>,
}

/// One ontology version to publish.
#[derive(Clone, Debug)]
pub struct Publication {
    pub context: KnowledgeContext,
    /// The ontology to append a version to; `None` creates one.
    pub koid: Option<KOID>,
    /// The head version the caller read; 0 when creating.
    pub expected_version: u64,
    pub metadata: Metadata,
    pub properties: PropertyMap,
    pub security: Option<SecurityDescriptor>,
    pub note: Option<String>,
    pub decision: DecisionInput,
    pub dependents: Vec<Dependent>,
    /// The version whose content a rollback reinstates.
    pub rolled_back_from: Option<u64>,
}

/// What a publication stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Published {
    pub koid: KOID,
    pub version: u64,
    pub semantic_version: String,
    pub impact: KOID,
    pub decision: KOID,
}
