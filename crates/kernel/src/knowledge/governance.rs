//! Governed ontology records: published ontology versions, their impact reports, the decisions
//! behind them and element certifications.
//!
//! These are written only by publication, which commits an ontology version, its impact report
//! and its decision in one batch. The kernel fills in what the records say about the change (the
//! previous version, the semantic version, the change level and the changed elements) from the head
//! it reads under its write lock, so no caller can claim them. Every other write of these types,
//! including forgetting one, is refused with `ONT-GOV-009`.

use super::evolution::{classify, ChangeKind, Level, SemanticVersion};
use super::kom::KOID;
use super::ontology::{diagnostic_at, OntologyDef, ONTOLOGY_TYPE};
use crate::{
    KError, KResult, KnowledgeContext, KnowledgeObject, Metadata, PropertyMap, SecurityDescriptor,
    Value,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// The impact report of one published ontology version.
pub const IMPACT_TYPE: &str = "aikoql:ontology-impact";
/// A recorded decision: who decided what, under which policy, on what evidence and why.
pub const DECISION_TYPE: &str = "aikoql:decision";
/// A certification of one ontology element.
pub const CERTIFICATION_TYPE: &str = "aikoql:certification";

/// A governance policy: the rules a decision is made under, one immutable version at a time.
pub const GOVERNANCE_POLICY_TYPE: &str = "aikoql:governance-policy";

/// The authoritative active version of one ontology: one record per (tenant, namespace,
/// ontology), moved only by publication. Its history is the ontology's activation log.
pub const ACTIVE_ONTOLOGY_TYPE: &str = "aikoql:active-ontology";

/// A runtime source registration (AIKOQL-001): one record per (tenant, source name), written only
/// by [`crate::Kernel::write_source_registration`]. It names its connection by reference, never by
/// value; removal is a new version, so its history is the registration's audit trail.
pub const SOURCE_REGISTRATION_TYPE: &str = "aikoql:source-registration";

/// A per-container import-freshness record (AIKOQL P1-1): one record per (tenant, source,
/// physical_type), written by the import path after a successful run, recording the run id,
/// whether the container was truncated, the row count and the wall-clock time. The record is
/// rewritten in place on each import, so its history is the container's freshness log.
pub const SOURCE_FRESHNESS_TYPE: &str = "aikoql:source-freshness";

/// The id of the freshness record for `source.physical_type` in `tenant`: deterministic, so the
/// next import meets the previous record at the kernel's version check and rewrites it.
pub fn source_freshness_koid(tenant: Option<&str>, source: &str, physical_type: &str) -> KOID {
    super::proposal::content_koid(
        "aikoql:source-freshness/1",
        &[
            &super::proposal::tenant_bytes(tenant),
            source.as_bytes(),
            physical_type.as_bytes(),
        ],
    )
}

/// The id of the registration of source `name` in `tenant`: one per name and scope, so a second
/// registration of a name meets the first at the kernel's version check.
pub fn source_registration_koid(tenant: Option<&str>, name: &str) -> KOID {
    super::proposal::content_koid(
        "aikoql:source-registration/1",
        &[&super::proposal::tenant_bytes(tenant), name.as_bytes()],
    )
}

/// Whether objects of `ty` are written only by publication (or, for governance policies, only by
/// the kernel's policy operations, and for source registrations only by the source registry).
pub fn is_governed_type(ty: &str) -> bool {
    matches!(
        ty,
        ONTOLOGY_TYPE
            | IMPACT_TYPE
            | DECISION_TYPE
            | CERTIFICATION_TYPE
            | GOVERNANCE_POLICY_TYPE
            | ACTIVE_ONTOLOGY_TYPE
            | SOURCE_REGISTRATION_TYPE
            | SOURCE_FRESHNESS_TYPE
    )
}

/// The id of the active-version record of `ontology` in `namespace` and `tenant`: the canonical
/// identity `tenant + namespace + ontology`.
pub fn active_pointer_koid(tenant: Option<&str>, namespace: &str, ontology: &KOID) -> KOID {
    super::proposal::content_koid(
        "aikoql:active-ontology/1",
        &[
            &super::proposal::tenant_bytes(tenant),
            namespace.as_bytes(),
            &ontology.0,
        ],
    )
}

/// The authoritative active version of an ontology, as its active-version record names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveOntology {
    pub pointer: KOID,
    pub ontology: KOID,
    pub namespace: String,
    pub version: u64,
    pub semantic_version: String,
    /// How the version became active: "publish" or "rollback".
    pub transition: String,
    pub decision: KOID,
    /// The record's own version: one per activation.
    pub generation: u64,
}

impl ActiveOntology {
    /// The active version a stored active-version record names; a malformed record is refused.
    pub fn of(ko: &KnowledgeObject) -> KResult<ActiveOntology> {
        let p = &ko.properties;
        let bad = || refusal(&ko.koid);
        let id = |k: &str| {
            text(p, k)
                .and_then(|h| KOID::from_hex(&h).ok())
                .ok_or_else(bad)
        };
        Ok(ActiveOntology {
            pointer: ko.koid,
            ontology: id("ontology")?,
            namespace: text(p, "namespace").ok_or_else(bad)?,
            version: match p.get("version") {
                Some(Value::Int(v)) if *v > 0 => *v as u64,
                _ => return Err(bad()),
            },
            semantic_version: text(p, "semantic_version").ok_or_else(bad)?,
            transition: text(p, "transition").ok_or_else(bad)?,
            decision: id("decision")?,
            generation: ko.version,
        })
    }
}

/// One governance policy version, as a decision or a proposal names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyRef {
    pub policy_id: String,
    /// The tenant the policy belongs to; `None` is the untenanted scope.
    pub scope: Option<String>,
    /// Assigned by the kernel; it rises only when the definition changes.
    pub policy_version: u64,
    /// SHA-256 of the canonical definition.
    pub policy_digest: String,
    /// The policy record's version: it rises on every change, retirement included. 0 is a
    /// built-in policy no one has deployed in this scope.
    pub generation: u64,
}

impl PolicyRef {
    pub(crate) fn to_value(&self) -> Value {
        let mut m = BTreeMap::new();
        m.insert("policy_id".into(), Value::Text(self.policy_id.clone()));
        m.insert(
            "policy_version".into(),
            Value::Int(self.policy_version as i64),
        );
        m.insert(
            "policy_digest".into(),
            Value::Text(self.policy_digest.clone()),
        );
        m.insert(
            "expected_policy_generation".into(),
            Value::Int(self.generation as i64),
        );
        Value::Map(m)
    }

    /// The policy a stored map names: `None` unless every field is well formed.
    pub fn from_value(v: &Value, scope: Option<&str>) -> Option<PolicyRef> {
        let Value::Map(m) = v else { return None };
        let int = |k: &str| match m.get(k) {
            Some(Value::Int(i)) if *i >= 0 => Some(*i as u64),
            _ => None,
        };
        Some(PolicyRef {
            policy_id: match m.get("policy_id") {
                Some(Value::Text(t)) => t.clone(),
                _ => return None,
            },
            scope: scope.map(String::from),
            policy_version: int("policy_version")?,
            policy_digest: match m.get("policy_digest") {
                Some(Value::Text(t)) => t.clone(),
                _ => return None,
            },
            generation: int("expected_policy_generation")?,
        })
    }
}

/// The stable id of the policy `policy_id` in `scope`.
pub fn policy_koid(scope: Option<&str>, policy_id: &str) -> KOID {
    super::proposal::content_koid(
        "aikoql:governance-policy/1",
        &[&super::proposal::tenant_bytes(scope), policy_id.as_bytes()],
    )
}

/// SHA-256 of a policy definition's canonical encoding (maps are key-ordered).
pub fn policy_digest(definition: &Value) -> String {
    Sha256::digest(super::codec::encode_value(definition))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The definition of a built-in policy, in force wherever no one deployed its id.
pub(crate) fn builtin_policy(policy_id: &str) -> Option<Value> {
    match policy_id {
        DIRECT_POLICY | REVIEW_POLICY | CERTIFICATION_POLICY | DISCOVERY_POLICY => {
            Some(Value::Map(
                [("builtin".to_string(), Value::Text(policy_id.into()))]
                    .into_iter()
                    .collect(),
            ))
        }
        _ => None,
    }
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
    /// The version each piece of evidence was checked at, where the caller checked it earlier; a
    /// publication is refused (`ONT-GOV-010`) if it is no longer the current one. Evidence not
    /// named here is pinned when the publication starts.
    pub evidence_versions: BTreeMap<KOID, u64>,
    /// The policy generation the decision was validated against; a publication is refused
    /// (`ONT-GOV-011`) once the policy changed. `None` takes the generation current when the
    /// publication starts; the kernel checks it again under the write lock.
    pub expected_policy_generation: Option<u64>,
    /// The term proposal an `adopt` decision puts into the ontology.
    pub proposal: Option<KOID>,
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
    /// Whether `dependents` was cut at its bound.
    pub dependents_truncated: bool,
    /// The version whose content a rollback reinstates.
    pub rolled_back_from: Option<u64>,
    /// A retry of a publication under the same key and body returns the first outcome; under the
    /// same key with another body it is refused.
    pub idempotency_key: Option<String>,
}

impl Publication {
    /// A direct publication: a person saving the ontology, under the `direct` policy.
    pub fn direct(
        context: impl Into<KnowledgeContext>,
        koid: Option<KOID>,
        expected_version: u64,
        metadata: Metadata,
        properties: PropertyMap,
    ) -> Publication {
        Publication {
            context: context.into(),
            koid,
            expected_version,
            metadata,
            properties,
            security: None,
            note: None,
            decision: DecisionInput {
                kind: "publish".into(),
                policy: DIRECT_POLICY.into(),
                policy_version: 1,
                rationale: None,
                evidence: vec![],
                evidence_versions: BTreeMap::new(),
                expected_policy_generation: None,
                proposal: None,
            },
            dependents: vec![],
            dependents_truncated: false,
            rolled_back_from: None,
            idempotency_key: None,
        }
    }
}

/// The policy of a save that takes effect at once.
pub const DIRECT_POLICY: &str = "direct";
/// The policy of a version discovery publishes from the stored objects.
pub const DISCOVERY_POLICY: &str = "discovery";

/// What a publication stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Published {
    pub koid: KOID,
    pub version: u64,
    pub semantic_version: String,
    pub impact: KOID,
    pub decision: KOID,
    /// The ontology's active-version record, which this publication moved.
    pub active: KOID,
}

/// The edge from a decision or a certification to the object it is about.
pub const DECIDES: &str = "DECIDES";
/// The edge from an impact report to the ontology whose version it describes.
pub const DESCRIBES: &str = "DESCRIBES";
/// The policy of a review decision on a proposal.
pub const REVIEW_POLICY: &str = "review";
/// The role that may approve or reject a proposal, besides `admin`.
pub const REVIEWER_ROLE: &str = "ontology-reviewer";

/// What a reviewer decided about a proposal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewKind {
    RequestReview,
    Approve,
    Reject,
}

impl ReviewKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ReviewKind::RequestReview => "request_review",
            ReviewKind::Approve => "approve",
            ReviewKind::Reject => "reject",
        }
    }

    pub fn from_text(s: &str) -> Option<ReviewKind> {
        [
            ReviewKind::RequestReview,
            ReviewKind::Approve,
            ReviewKind::Reject,
        ]
        .into_iter()
        .find(|k| k.as_str() == s)
    }
}

/// A review decision on one proposal.
#[derive(Clone, Debug)]
pub struct Review {
    pub context: KnowledgeContext,
    pub target: KOID,
    pub kind: ReviewKind,
    pub rationale: Option<String>,
    pub evidence: Vec<KOID>,
}

/// What a review stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reviewed {
    pub decision: KOID,
    /// The proposal's state after it: `review_required`, `approved` or `rejected`.
    pub state: String,
}

/// The decision kind that adopts an approved term proposal into the ontology.
pub const ADOPT: &str = "adopt";

/// Adopting one approved term proposal into an ontology's next version.
#[derive(Clone, Debug)]
pub struct Adoption {
    pub context: KnowledgeContext,
    pub ontology: KOID,
    pub proposal: KOID,
    /// What the term means: discovery saw the words, a person says what they refer to.
    pub refers_to: super::definitions::SemanticRef,
    pub description: Option<String>,
    pub rationale: Option<String>,
}

/// Publish a reviewed set of imported declarations as one ontology version.
#[derive(Clone, Debug)]
pub struct ImportBatchAdoption {
    pub context: KnowledgeContext,
    pub ontology: Option<KOID>,
    pub expected_version: u64,
    pub namespace: String,
    pub version: String,
    pub proposals: Vec<KOID>,
    pub rationale: Option<String>,
}

/// The definition id of a discovered term: lower case, every run of other characters one `_`,
/// starting with a letter.
pub fn term_id(term: &str) -> String {
    let mut id = String::new();
    for c in term.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-') {
            id.push(c.to_ascii_lowercase());
        } else if !id.is_empty() && !id.ends_with('_') {
            id.push('_');
        }
    }
    let id = id.trim_end_matches('_');
    let mut id = if id.starts_with(|c: char| c.is_ascii_alphabetic()) {
        id.to_string()
    } else {
        format!("t_{id}")
    };
    // ids are at most 128 ASCII characters
    id.truncate(128);
    id
}

/// The edge from a certification record to the ontology whose element it certifies.
pub const CERTIFIES: &str = "CERTIFIES";

/// What a certification record does to an element's certification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CertificationKind {
    /// Certify an element that is not certified (or whose certification was revoked).
    Certify,
    /// Certify again an element that is certified, expired or stale.
    Renew,
    /// Withdraw a certification.
    Revoke,
}

impl CertificationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CertificationKind::Certify => "certify",
            CertificationKind::Renew => "renew",
            CertificationKind::Revoke => "revoke",
        }
    }

    pub fn from_text(s: &str) -> Option<CertificationKind> {
        [
            CertificationKind::Certify,
            CertificationKind::Renew,
            CertificationKind::Revoke,
        ]
        .into_iter()
        .find(|k| k.as_str() == s)
    }
}

/// One certification act on one element of an ontology's current version.
#[derive(Clone, Debug)]
pub struct Certification {
    pub context: KnowledgeContext,
    pub ontology: KOID,
    /// The element's section and identity, as the impact report names them.
    pub section: String,
    pub element: String,
    pub kind: CertificationKind,
    /// The certification level, such as "gold"; required to certify or renew.
    pub level: String,
    pub rationale: Option<String>,
    pub evidence: Vec<KOID>,
    /// How long a certify or renew holds, from the kernel clock.
    pub valid_for_millis: u64,
}

/// What a certification act stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Certified {
    pub record: KOID,
}

/// An element's certification as of now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertificationStatus {
    /// `uncertified`, `certified`, `expired`, `stale` (the element changed or went away since) or
    /// `revoked`.
    pub state: String,
    /// The newest record, if any.
    pub record: Option<KOID>,
    /// The ontology version the newest record certified.
    pub ontology_version: Option<u64>,
    pub expires_at: Option<u64>,
    /// Codes that apply: `ONT-GOV-006` once expired.
    pub diagnostics: Vec<String>,
}

fn refusal(koid: &KOID) -> KError {
    diagnostic_at("ONT-GOV-009", Some(koid), "record")
}

/// Refuses a write that creates, changes or retypes a governed record outside publication.
pub fn check_governed_write(
    incoming: &KnowledgeObject,
    head: Option<&KnowledgeObject>,
    publication: bool,
) -> KResult<()> {
    let touches = is_governed_type(&incoming.metadata.type_name)
        || head.is_some_and(|h| is_governed_type(&h.metadata.type_name));
    if touches && !publication {
        return Err(refusal(&incoming.koid));
    }
    Ok(())
}

/// Refuses forgetting, erasing or moving a governed record through its lifecycle: its history is
/// the publication record.
pub fn check_governed_head(head: &KnowledgeObject) -> KResult<()> {
    if is_governed_type(&head.metadata.type_name) {
        return Err(refusal(&head.koid));
    }
    Ok(())
}

/// One write of a publication batch, as the kernel resolved it under its write lock.
pub(crate) struct Sealing<'a> {
    pub type_name: &'a str,
    pub koid: KOID,
    pub head: Option<&'a KnowledgeObject>,
    pub cur_v: u64,
    pub tenant: Option<&'a str>,
    pub actor: &'a str,
    pub roles: &'a [String],
    pub props: &'a mut PropertyMap,
}

/// What sealing reads from the store, under the same write lock as the batch.
pub(crate) trait SealReads {
    /// The current head of `koid`, if it exists.
    fn head(&self, koid: &KOID) -> KResult<Option<KnowledgeObject>>;
    /// The objects with an edge of type `rel` to `koid`.
    fn referrers(&self, koid: &KOID, rel: &str) -> KResult<Vec<KOID>>;
}

fn policy_not_in_force(koid: &KOID) -> KError {
    diagnostic_at("ONT-GOV-011", Some(koid), "record")
}

/// The version of the governance policy `policy_id` in force in `scope`: its deployed active
/// version, or its built-in definition (generation 0) where no one deployed that id. A retired or
/// unknown policy is not in force (`ONT-GOV-011`).
pub(crate) fn policy_in_force(
    reads: &dyn SealReads,
    scope: Option<&str>,
    policy_id: &str,
) -> KResult<PolicyRef> {
    let koid = policy_koid(scope, policy_id);
    match reads.head(&koid)? {
        Some(h) => {
            let active = h.lifecycle.state != crate::LifecycleState::Deleted
                && text(&h.properties, "state").as_deref() == Some(POLICY_ACTIVE)
                && h.metadata.tenant.as_deref() == scope;
            let version = match h.properties.get("policy_version") {
                Some(Value::Int(v)) if *v > 0 => *v as u64,
                _ => return Err(policy_not_in_force(&koid)),
            };
            match (active, text(&h.properties, "policy_digest")) {
                (true, Some(digest)) => Ok(PolicyRef {
                    policy_id: policy_id.into(),
                    scope: scope.map(String::from),
                    policy_version: version,
                    policy_digest: digest,
                    generation: h.version,
                }),
                _ => Err(policy_not_in_force(&koid)),
            }
        }
        None => builtin_policy(policy_id)
            .map(|d| PolicyRef {
                policy_id: policy_id.into(),
                scope: scope.map(String::from),
                policy_version: 1,
                policy_digest: policy_digest(&d),
                generation: 0,
            })
            .ok_or_else(|| policy_not_in_force(&koid)),
    }
}

/// The state of a policy version decisions may be made under.
pub(crate) const POLICY_ACTIVE: &str = "active";
/// The state of a retired policy.
pub(crate) const POLICY_RETIRED: &str = "retired";

/// Stamps the policy in force on a decision or certification sealed now, refusing it
/// (`ONT-GOV-011`) when the caller validated against another generation.
fn stamp_policy(
    props: &mut PropertyMap,
    reads: &dyn SealReads,
    scope: Option<&str>,
    policy_id: &str,
) -> KResult<()> {
    let now = policy_in_force(reads, scope, policy_id)?;
    match props.remove("expected_policy_generation") {
        None => {}
        Some(Value::Int(g)) if g >= 0 && g as u64 == now.generation => {}
        Some(_) => return Err(policy_not_in_force(&policy_koid(scope, policy_id))),
    }
    props.insert("policy".into(), Value::Text(policy_id.into()));
    props.insert(
        "policy_version".into(),
        Value::Int(now.policy_version as i64),
    );
    props.insert("policy_digest".into(), Value::Text(now.policy_digest));
    props.insert(
        "policy_generation".into(),
        Value::Int(now.generation as i64),
    );
    Ok(())
}

fn text(props: &PropertyMap, key: &str) -> Option<String> {
    match props.get(key) {
        Some(Value::Text(t)) => Some(t.clone()),
        _ => None,
    }
}

fn level_text(level: Option<Level>) -> &'static str {
    match level {
        None | Some(Level::None) => "none",
        Some(Level::Patch) => "patch",
        Some(Level::Minor) => "minor",
        Some(Level::Major) => "major",
    }
}

fn kind_text(kind: ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Added => "added",
        ChangeKind::Removed => "removed",
        ChangeKind::Changed => "changed",
    }
}

/// Checks a publication batch and fills in what its records say about the change: exactly one
/// ontology version, one new impact report and one new decision, both naming that ontology. The
/// semantic version, the change and the decision's version come from the head read under the
/// write lock; whatever the request said about them is replaced.
pub(crate) fn seal(
    batch: &mut [Sealing<'_>],
    now_millis: u64,
    reads: &dyn SealReads,
) -> KResult<()> {
    let Some(first) = batch.first().map(|s| s.koid) else {
        return Err(KError::InvalidObject("an empty publication".into()));
    };
    if let [one] = batch {
        if one.type_name == DECISION_TYPE && one.head.is_none() {
            return seal_review(one, now_millis, reads);
        }
        if one.type_name == CERTIFICATION_TYPE && one.head.is_none() {
            return seal_certification(one, now_millis, reads);
        }
        return Err(refusal(&first));
    }
    let one = |ty: &str| {
        let mut it = batch.iter().enumerate().filter(|(_, s)| s.type_name == ty);
        match (it.next(), it.next()) {
            (Some((i, _)), None) => Ok(i),
            _ => Err(refusal(&first)),
        }
    };
    let (o, i, d) = (one(ONTOLOGY_TYPE)?, one(IMPACT_TYPE)?, one(DECISION_TYPE)?);
    let a = one(ACTIVE_ONTOLOGY_TYPE)?;
    if batch.len() != 4 || batch[i].head.is_some() || batch[d].head.is_some() {
        return Err(refusal(&first));
    }
    let (koid, cur_v, version) = (batch[o].koid, batch[o].cur_v, batch[o].cur_v + 1);
    let hex = koid.to_hex();
    if text(batch[i].props, "ontology").as_deref() != Some(&hex)
        || text(batch[d].props, "target").as_deref() != Some(&hex)
    {
        return Err(refusal(&koid));
    }

    // the change, from the head read under the write lock
    let mut new = OntologyDef::from_property_map(batch[o].props)?;
    if matches!(new.origin, Some(super::ontology::OntologyOrigin::Imported))
        && text(batch[d].props, "kind").as_deref() != Some("import_batch")
    {
        return Err(diagnostic_at("ONT-GOV-008", Some(&batch[o].koid), "record"));
    }
    // the canonical identity is tenant + namespace + ontology: one active-version record each
    let namespace = new.namespace.clone();
    if batch[a].koid != active_pointer_koid(batch[o].tenant, &namespace, &koid)
        || batch[a].tenant != batch[o].tenant
    {
        return Err(refusal(&koid));
    }
    if let Some(h) = batch[o].head {
        let stored = text(&h.properties, "namespace");
        if stored
            .as_deref()
            .unwrap_or(crate::knowledge::ontology::DEFAULT_NAMESPACE)
            != namespace
        {
            return Err(diagnostic_at("ONT-GOV-012", Some(&koid), "namespace"));
        }
    }
    // certification is recorded by a reviewer (`Kernel::certify`), never claimed in a definition
    if new.metrics.iter().any(|m| m.certification.is_some()) {
        for m in &mut new.metrics {
            m.certification = None;
        }
        if let Some(metrics) = new.to_property_map().remove("metrics") {
            batch[o].props.insert("metrics".into(), metrics);
        }
    }
    let head = batch[o].head;
    let previous = head.map(|h| {
        text(&h.properties, "semantic_version")
            .and_then(|v| SemanticVersion::parse(&v))
            // a version stored before semantic versions counts as the first
            .unwrap_or(SemanticVersion::FIRST)
    });
    let evolution = head.map(|h| match OntologyDef::from_property_map(&h.properties) {
        Ok(old) => classify(&old, &new),
        // a head this server cannot read: nothing can be promised about the change
        Err(_) => super::evolution::Evolution {
            changes: vec![],
            level: Some(Level::Major),
        },
    });
    check_adoption(batch, (o, d), &new, evolution.as_ref(), reads)?;
    let semantic = match (previous, &evolution) {
        (Some(prev), Some(e)) => prev.next(e.level.unwrap_or(Level::None)).ok_or_else(|| {
            KError::InvalidObject("the semantic version cannot grow further".into())
        })?,
        _ => SemanticVersion::FIRST,
    };
    let semantic_text = Value::Text(semantic.to_string());
    batch[o]
        .props
        .insert("semantic_version".into(), semantic_text.clone());

    let impact = &mut *batch[i].props;
    impact.insert("ontology_version".into(), Value::Int(version as i64));
    impact.insert("previous_version".into(), Value::Int(cur_v as i64));
    impact.insert("semantic_version".into(), semantic_text.clone());
    impact.remove("previous_semantic_version");
    if let Some(prev) = previous {
        impact.insert(
            "previous_semantic_version".into(),
            Value::Text(prev.to_string()),
        );
    }
    let level = match &evolution {
        None => "initial",
        Some(e) => level_text(e.level),
    };
    impact.insert("level".into(), Value::Text(level.into()));
    let e = evolution.unwrap_or_default();
    let changes = e
        .changes
        .iter()
        .map(|c| {
            let mut m = PropertyMap::new();
            m.insert("section".into(), Value::Text(c.section.into()));
            m.insert("element".into(), Value::Text(c.element.clone()));
            m.insert("kind".into(), Value::Text(kind_text(c.kind).into()));
            m.insert(
                "level".into(),
                Value::Text(level_text(Some(c.level)).into()),
            );
            m.insert(
                "fields".into(),
                Value::List(c.fields.iter().cloned().map(Value::Text).collect()),
            );
            Value::Map(m)
        })
        .collect();
    impact.insert("changes".into(), Value::List(changes));
    let mut codes: Vec<Value> = e
        .diagnostics()
        .iter()
        .map(|d| Value::Text(d.code().into()))
        .collect();
    if matches!(impact.get("dependents"), Some(Value::List(l)) if !l.is_empty()) {
        codes.push(Value::Text("ONT-COMPAT-003".into()));
    }
    impact.insert("diagnostics".into(), Value::List(codes));

    let actor = batch[d].actor.to_string();
    let scope = batch[d].tenant;
    let decision = &mut *batch[d].props;
    let policy = text(decision, "policy").ok_or_else(|| refusal(&koid))?;
    stamp_policy(decision, reads, scope, &policy)?;
    decision.insert("actor".into(), Value::Text(actor));
    decision.insert("target_version".into(), Value::Int(version as i64));
    decision.insert("semantic_version".into(), semantic_text);
    decision.insert("decided_at".into(), Value::Int(now_millis as i64));
    let mut evidence: Vec<String> = match decision.get("evidence") {
        None => vec![],
        Some(Value::List(l)) => l
            .iter()
            .map(|v| match v {
                Value::Text(t) if KOID::from_hex(t).is_ok() => Ok(t.clone()),
                _ => Err(refusal(&koid)),
            })
            .collect::<KResult<_>>()?,
        Some(_) => return Err(refusal(&koid)),
    };
    // the digest names each piece of evidence at the version the decision pinned
    if let Some(Value::Map(pins)) = decision.get("evidence_versions") {
        for id in evidence.iter_mut() {
            if let Some(Value::Int(v)) = pins.get(id.as_str()) {
                *id = format!("{id}@{v}");
            }
        }
    }
    evidence.sort();
    let mut h = Sha256::new();
    for part in [hex.as_str(), &version.to_string(), &semantic.to_string()] {
        h.update(part.as_bytes());
        h.update([0]);
    }
    for id in &evidence {
        h.update(id.as_bytes());
        h.update([0]);
    }
    let digest: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    decision.insert("evidence_digest".into(), Value::Text(digest));

    let rollback = text(batch[d].props, "kind").as_deref() == Some("rollback")
        || batch[i].props.contains_key("rolled_back_from");
    let decision_hex = batch[d].koid.to_hex();
    let active = &mut *batch[a].props;
    active.insert("ontology".into(), Value::Text(hex));
    active.insert("namespace".into(), Value::Text(namespace));
    active.insert("version".into(), Value::Int(version as i64));
    active.insert("semantic_version".into(), Value::Text(semantic.to_string()));
    active.insert(
        "transition".into(),
        Value::Text(if rollback { "rollback" } else { "publish" }.into()),
    );
    active.insert("decision".into(), Value::Text(decision_hex));
    active.insert("activated_at".into(), Value::Int(now_millis as i64));
    Ok(())
}

fn digest(parts: &[&str], evidence: &[String]) -> String {
    let mut h = Sha256::new();
    for part in parts
        .iter()
        .copied()
        .chain(evidence.iter().map(String::as_str))
    {
        h.update(part.as_bytes());
        h.update([0]);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// The evidence ids a decision names, sorted; anything but a list of ids is refused.
fn evidence_ids(props: &PropertyMap, koid: &KOID) -> KResult<Vec<String>> {
    let mut ids: Vec<String> = match props.get("evidence") {
        None => vec![],
        Some(Value::List(l)) => l
            .iter()
            .map(|v| match v {
                Value::Text(t) if KOID::from_hex(t).is_ok() => Ok(t.clone()),
                _ => Err(refusal(koid)),
            })
            .collect::<KResult<_>>()?,
        Some(_) => return Err(refusal(koid)),
    };
    ids.sort();
    Ok(ids)
}

/// Entries for the review-state index. Only decisions that the existing review-state reader
/// recognizes are indexed; unrelated `DECIDES` edges cannot displace a valid decision.
pub(crate) fn review_decision_index_entries(ko: &KnowledgeObject) -> Option<(i64, Vec<KOID>)> {
    if ko.metadata.type_name != DECISION_TYPE {
        return None;
    }
    let at = match ko.properties.get("decided_at") {
        Some(Value::Int(at)) => *at,
        _ => return None,
    };
    let kind = text(&ko.properties, "kind");
    let batch_evidence: Option<std::collections::HashSet<&str>> =
        (kind.as_deref() == Some("import_batch")).then(|| match ko.properties.get("evidence") {
            Some(Value::List(ids)) => ids
                .iter()
                .filter_map(|id| match id {
                    Value::Text(id) => Some(id.as_str()),
                    _ => None,
                })
                .collect(),
            _ => std::collections::HashSet::new(),
        });
    let mut targets = Vec::new();
    for rel in &ko.relationships {
        if rel.rel_type != DECIDES || rel.direction != crate::Direction::Outbound {
            continue;
        }
        let hex = rel.target.to_hex();
        let valid = (kind.as_deref() == Some(ADOPT)
            && text(&ko.properties, "proposal").as_deref() == Some(hex.as_str()))
            || batch_evidence
                .as_ref()
                .is_some_and(|ids| ids.contains(hex.as_str()))
            || (text(&ko.properties, "policy").as_deref() == Some(REVIEW_POLICY)
                && text(&ko.properties, "target").as_deref() == Some(hex.as_str()));
        if valid {
            targets.push(rel.target);
        }
    }
    (!targets.is_empty()).then_some((at, targets))
}

/// A proposal's review state and, while a review is pending, who asked for it: from its newest
/// review decision.
pub(crate) fn review_state(reads: &dyn SealReads, target: &KOID) -> KResult<ReviewState> {
    let mut newest: Option<(i64, KOID, String, String)> = None;
    let mut adopted: Option<(i64, KOID)> = None;
    for d in reads.referrers(target, DECIDES)? {
        let Some(ko) = reads.head(&d)? else { continue };
        if ko.metadata.type_name != DECISION_TYPE {
            continue;
        }
        // an adoption is a decision too: a review decided after it is the newer state, so a
        // removal and a re-approval can re-adopt
        let kind = text(&ko.properties, "kind");
        let adopted_here = (kind.as_deref() == Some(ADOPT)
            && text(&ko.properties, "proposal").as_deref() == Some(&target.to_hex()))
            || (kind.as_deref() == Some("import_batch")
                && matches!(ko.properties.get("evidence"), Some(Value::List(ids)) if ids.contains(&Value::Text(target.to_hex()))));
        if adopted_here {
            let at = match ko.properties.get("decided_at") {
                Some(Value::Int(i)) => *i,
                _ => continue,
            };
            if adopted.as_ref().is_none_or(|(t, k)| (at, d) > (*t, *k)) {
                adopted = Some((at, d));
            }
            continue;
        }
        if text(&ko.properties, "policy").as_deref() != Some(REVIEW_POLICY)
            || text(&ko.properties, "target").as_deref() != Some(&target.to_hex())
        {
            continue;
        }
        let at = match ko.properties.get("decided_at") {
            Some(Value::Int(i)) => *i,
            _ => continue,
        };
        let kind = text(&ko.properties, "kind").unwrap_or_default();
        let actor = text(&ko.properties, "actor").unwrap_or_default();
        if newest
            .as_ref()
            .is_none_or(|(t, k, _, _)| (at, d) > (*t, *k))
        {
            newest = Some((at, d, kind, actor));
        }
    }
    // the adoption wins only when it is the newest decision of all
    if let Some((at, d)) = adopted {
        if newest
            .as_ref()
            .is_none_or(|(t, k, _, _)| (at, d) > (*t, *k))
        {
            return Ok(ReviewState {
                state: "adopted".into(),
                requester: None,
                decision: Some(d),
            });
        }
    }
    let Some((_, d, kind, actor)) = newest else {
        return Ok(ReviewState {
            state: "proposed".into(),
            requester: None,
            decision: None,
        });
    };
    let (state, requester) = match ReviewKind::from_text(&kind) {
        Some(ReviewKind::RequestReview) => ("review_required".into(), Some(actor)),
        Some(ReviewKind::Approve) => ("approved".into(), None),
        Some(ReviewKind::Reject) => ("rejected".into(), None),
        // a decision kind this server does not know: nothing may follow from it
        None => (kind, None),
    };
    Ok(ReviewState {
        state,
        requester,
        decision: Some(d),
    })
}

/// Checks a publication that adopts a term proposal, and that only an adoption names one: the
/// proposal is an approved term of the ontology's tenant and namespace, and the version adds
/// exactly that term to an existing ontology.
fn check_adoption(
    batch: &[Sealing<'_>],
    (o, d): (usize, usize),
    new: &OntologyDef,
    evolution: Option<&super::evolution::Evolution>,
    reads: &dyn SealReads,
) -> KResult<()> {
    if text(batch[d].props, "kind").as_deref() == Some("import_batch") {
        return check_import_batch(batch, (o, d), new, reads);
    }
    let gov = || diagnostic_at("ONT-GOV-008", Some(&batch[o].koid), "record");
    // what the new version adds to crosswalks, order-free (PR 12): a crosswalk enters only
    // through the adoption of the approved identity proposal whose pair it is
    let key = |e: &super::ontology::CrosswalkEndpoint| {
        (e.source.clone(), e.container.clone(), e.field.clone())
    };
    let pair_key = |a: (String, String, String), b: (String, String, String)| {
        if a <= b {
            (a, b)
        } else {
            (b, a)
        }
    };
    // the previous head's crosswalks, read only from an ontology head: a crafted record of any
    // other type names none, so a retype publication cannot smuggle a crosswalk in as "unchanged"
    let prev_crosswalks = match reads.head(&batch[o].koid)? {
        Some(h) if h.metadata.type_name == super::ontology::ONTOLOGY_TYPE => {
            // a head whose crosswalks cannot be read fails the adoption gate, not the codec:
            // the publication itself is refused with the governance code
            super::ontology::OntologyDef::decode_crosswalks(&h.properties).map_err(|_| gov())?
        }
        _ => Vec::new(),
    };
    let added: Vec<&super::ontology::CrosswalkDef> = new
        .crosswalks
        .iter()
        .filter(|c| {
            let k = pair_key(key(&c.a), key(&c.b));
            !prev_crosswalks
                .iter()
                .any(|p| pair_key(key(&p.a), key(&p.b)) == k)
        })
        .collect();
    let kind = text(batch[d].props, "kind").unwrap_or_default();
    let adopts = kind == ADOPT;
    let proposal = match (adopts, batch[d].props.get("proposal")) {
        (false, None) if added.is_empty() => return Ok(()),
        // a rollback names the version it reinstates, and only that path may re-enter published
        // crosswalks without a fresh adoption
        (false, None)
            if kind == "rollback"
                && batch
                    .iter()
                    .any(|s| s.props.contains_key("rolled_back_from")) =>
        {
            return Ok(())
        }
        // version that was published legally: its crosswalks entered through their adoptions
        (false, None) => return Err(gov()), // added crosswalks without an adoption
        (true, Some(Value::Text(t))) => KOID::from_hex(t).map_err(|_| gov())?,
        _ => return Err(gov()),
    };
    let head = reads
        .head(&proposal)?
        .filter(|h| h.metadata.type_name == super::proposal::PROPOSAL_TYPE)
        .ok_or_else(gov)?;
    let def = super::proposal::ProposalDef::from_property_map(&head.properties)?;
    let in_scope = head.metadata.tenant.as_deref() == batch[o].tenant
        && def.namespace == new.namespace
        && review_state(reads, &proposal)?.state == "approved";
    match &def.kind {
        super::proposal::ProposalKind::Term => {
            let term = match &def.candidate {
                Value::Map(m) => match m.get("term") {
                    Some(Value::Text(t)) => t.clone(),
                    _ => return Err(gov()),
                },
                _ => return Err(gov()),
            };
            if !in_scope {
                return Err(gov());
            }
            let id = term_id(&term);
            let imported_to_hybrid = batch[o].head.is_some_and(|head| {
                text(&head.properties, "origin").as_deref() == Some("imported")
                    && new.origin == Some(super::ontology::OntologyOrigin::Hybrid)
            });
            let only_the_term = evolution.is_some_and(|e| {
                e.changes
                    .iter()
                    .filter(|change| {
                        change.section == "terms"
                            && change.element == id
                            && change.kind == ChangeKind::Added
                    })
                    .count()
                    == 1
                    && e.changes.iter().all(|change| {
                        (change.section == "terms"
                            && change.element == id
                            && change.kind == ChangeKind::Added)
                            || (imported_to_hybrid
                                && change.section == "origin"
                                && change.kind == ChangeKind::Changed)
                    })
            });
            if !only_the_term {
                return Err(gov());
            }
        }
        super::proposal::ProposalKind::Identity => {
            // the adopted pair: the candidate's endpoints, order-free (the class is the
            // publisher's; the proposal names the fields)
            let ep = |k: &str| -> Result<(String, String, String), ()> {
                let Value::Map(m) = &def.candidate else {
                    return Err(());
                };
                let Value::Map(e) = m.get(k).ok_or(())? else {
                    return Err(());
                };
                let t = |kk: &str| -> Option<String> {
                    match e.get(kk) {
                        Some(Value::Text(s)) => Some(s.clone()),
                        _ => None,
                    }
                };
                Ok((
                    t("source").ok_or(())?,
                    t("container").ok_or(())?,
                    t("field").ok_or(())?,
                ))
            };
            let pair = ep("a")
                .map_err(|_| gov())
                .and_then(|a| ep("b").map(|b| pair_key(a, b)).map_err(|_| gov()))?;
            if !in_scope || added.len() != 1 {
                return Err(gov());
            }
            let c = added[0];
            if pair_key(key(&c.a), key(&c.b)) != pair {
                return Err(gov());
            }
        }
        _ => return Err(gov()),
    }
    Ok(())
}

/// Seal an imported batch against the exact approved candidates while the
/// publication write lock is held. Direct publication cannot forge this kind.
fn check_import_batch(
    batch: &[Sealing<'_>],
    (o, d): (usize, usize),
    new: &OntologyDef,
    reads: &dyn SealReads,
) -> KResult<()> {
    use super::proposal::{
        legacy_import_rank, Basis, EvidenceDef, ProposalDef, ProposalKind, RunDef, EVIDENCE_TYPE,
        PROPOSAL_TYPE, RUN_TYPE,
    };
    use std::collections::BTreeSet;
    let gov = || diagnostic_at("ONT-GOV-008", Some(&batch[o].koid), "record");
    if text(batch[d].props, "policy").as_deref() != Some(REVIEW_POLICY) {
        return Err(gov());
    }
    let Some(Value::List(ids)) = batch[d].props.get("evidence") else {
        return Err(gov());
    };
    if ids.is_empty() || ids.len() > 10_000 {
        return Err(gov());
    }
    let previous = if let Some(head) = batch[o].head {
        if head.metadata.type_name != ONTOLOGY_TYPE {
            return Err(gov());
        }
        OntologyDef::from_property_map(&head.properties).map_err(|_| gov())?
    } else {
        OntologyDef {
            namespace: new.namespace.clone(),
            version: new.version.clone(),
            ..OntologyDef::default()
        }
    };
    let mut proposals = Vec::new();
    let mut seen = BTreeSet::new();
    let mut run = None;
    let policy = policy_in_force(reads, batch[o].tenant, REVIEW_POLICY).map_err(|_| gov())?;
    for value in ids {
        let Value::Text(hex) = value else {
            return Err(gov());
        };
        let id = KOID::from_hex(hex).map_err(|_| gov())?;
        if !seen.insert(id) {
            return Err(gov());
        }
        let head = reads.head(&id)?.ok_or_else(gov)?;
        if head.metadata.type_name != PROPOSAL_TYPE
            || head.metadata.tenant.as_deref() != batch[o].tenant
        {
            return Err(gov());
        }
        let proposal = ProposalDef::from_property_map(&head.properties).map_err(|_| gov())?;
        if proposal.id(batch[o].tenant).map_err(|_| gov())? != id
            || proposal.namespace != new.namespace
            || proposal.basis != Basis::ImportedDeclaration
            || !matches!(
                proposal.method.as_str(),
                "ossie_0_3_import" | "dbt_1_12_import"
            )
        {
            return Err(gov());
        }
        let review = review_state(reads, &id)?;
        let Some(approval_id) = review.decision.filter(|_| review.state == "approved") else {
            return Err(gov());
        };
        let approval = reads.head(&approval_id)?.ok_or_else(gov)?;
        if approval.metadata.type_name != DECISION_TYPE
            || approval.metadata.tenant.as_deref() != batch[o].tenant
            || approval.properties.get("policy_generation")
                != Some(&Value::Int(policy.generation as i64))
            || !matches!(approval.properties.get("target_version"),
                Some(Value::Int(version)) if *version >= 0 && *version as u64 == head.version)
        {
            return Err(gov());
        }
        if let Some(Value::Map(pins)) = approval.properties.get("evidence_versions") {
            for (hex, version) in pins {
                let id = KOID::from_hex(hex).map_err(|_| gov())?;
                let Some(evidence) = reads.head(&id)? else {
                    return Err(gov());
                };
                if evidence.metadata.tenant.as_deref() != batch[o].tenant
                    || !matches!(version, Value::Int(want) if *want >= 0 && evidence.version == *want as u64)
                {
                    return Err(gov());
                }
            }
            if proposal
                .evidence_refs
                .iter()
                .any(|id| !pins.contains_key(&id.to_hex()))
            {
                return Err(gov());
            }
        } else {
            return Err(gov());
        }
        if run.is_some_and(|prior| prior != proposal.run) {
            return Err(gov());
        }
        run = Some(proposal.run);
        match proposal.kind {
            ProposalKind::Class => "classes",
            ProposalKind::Property => "property_defs",
            ProposalKind::Mapping => "mappings",
            ProposalKind::Relationship => "relationships",
            ProposalKind::Dimension => "dimensions",
            ProposalKind::Metric => "metrics",
            ProposalKind::Term => "terms",
            ProposalKind::Rule => "rules",
            ProposalKind::Constraint => "constraints",
            ProposalKind::Identity => "crosswalks",
            ProposalKind::OntologyMetadata => "ontology_metadata",
            _ => return Err(gov()),
        };
        if !matches!(proposal.candidate, Value::Map(_)) {
            return Err(gov());
        }
        if proposal.kind == ProposalKind::Identity {
            let Value::Map(candidate) = &proposal.candidate else {
                return Err(gov());
            };
            for side in ["a", "b"] {
                let Some(Value::Map(endpoint)) = candidate.get(side) else {
                    return Err(gov());
                };
                let (Some(Value::Text(source)), Some(Value::Text(container))) =
                    (endpoint.get("source"), endpoint.get("container"))
                else {
                    return Err(gov());
                };
                if !proposal.source_refs.iter().any(|reference| {
                    reference.source == *source
                        && reference.container.as_deref() == Some(container.as_str())
                }) {
                    return Err(gov());
                }
            }
        }
        proposals.push(proposal);
    }
    let run_id = run.ok_or_else(gov)?;
    let run_head = reads.head(&run_id)?.ok_or_else(gov)?;
    if run_head.metadata.type_name != RUN_TYPE
        || run_head.metadata.tenant.as_deref() != batch[o].tenant
    {
        return Err(gov());
    }
    let run_def = RunDef::from_property_map(&run_head.properties).map_err(|_| gov())?;
    let recorded: BTreeSet<_> = run_def.proposal_ids.iter().copied().collect();
    let order: Vec<_> = proposals
        .iter()
        .map(|proposal| proposal.id(batch[o].tenant).map_err(|_| gov()))
        .collect::<KResult<_>>()?;
    let legacy_order_valid = if run_def.proposal_order.is_empty() {
        let mut last = None;
        let mut valid = true;
        for proposal in &proposals {
            let Some(evidence_id) = proposal
                .evidence_refs
                .first()
                .filter(|_| proposal.evidence_refs.len() == 1)
            else {
                valid = false;
                break;
            };
            let Some(evidence_head) = reads.head(evidence_id)? else {
                valid = false;
                break;
            };
            if evidence_head.metadata.type_name != EVIDENCE_TYPE
                || evidence_head.metadata.tenant.as_deref() != batch[o].tenant
            {
                valid = false;
                break;
            }
            let evidence =
                EvidenceDef::from_property_map(&evidence_head.properties).map_err(|_| gov())?;
            let Some(rank) = legacy_import_rank(&proposal.kind, &evidence.subject) else {
                valid = false;
                break;
            };
            if last.is_some_and(|previous| previous >= rank) {
                valid = false;
                break;
            }
            last = Some(rank);
        }
        valid
    } else {
        false
    };
    if run_def.id(batch[o].tenant) != run_id
        || run_def.proposal_count != ids.len() as u64
        || recorded.len() != run_def.proposal_ids.len()
        || recorded != seen
        || if run_def.proposal_order.is_empty() {
            !legacy_order_valid
        } else {
            run_def.proposal_order != order
        }
    {
        return Err(gov());
    }
    let ordered_pair = |a: (String, String, String), b: (String, String, String)| {
        if a <= b {
            (a, b)
        } else {
            (b, a)
        }
    };
    let endpoint_key = |endpoint: &super::ontology::CrosswalkEndpoint| {
        (
            endpoint.source.clone(),
            endpoint.container.clone(),
            endpoint.field.clone(),
        )
    };
    let prior_pairs: BTreeSet<_> = previous
        .crosswalks
        .iter()
        .map(|crosswalk| ordered_pair(endpoint_key(&crosswalk.a), endpoint_key(&crosswalk.b)))
        .collect();
    let new_pairs: BTreeSet<_> = new
        .crosswalks
        .iter()
        .map(|crosswalk| ordered_pair(endpoint_key(&crosswalk.a), endpoint_key(&crosswalk.b)))
        .collect();
    if new_pairs.len() != new.crosswalks.len() {
        return Err(gov());
    }
    let mut identities = BTreeSet::new();
    for proposal in &proposals {
        if proposal.kind != ProposalKind::Identity {
            continue;
        }
        let Value::Map(candidate) = &proposal.candidate else {
            return Err(gov());
        };
        let endpoint = |side| -> Option<(String, String, String)> {
            let Value::Map(part) = candidate.get(side)? else {
                return None;
            };
            let field = |key| match part.get(key) {
                Some(Value::Text(value)) => Some(value.clone()),
                _ => None,
            };
            Some((field("source")?, field("container")?, field("field")?))
        };
        let pair = ordered_pair(
            endpoint("a").ok_or_else(gov)?,
            endpoint("b").ok_or_else(gov)?,
        );
        if !identities.insert(pair.clone())
            || prior_pairs.contains(&pair)
            || !new_pairs.contains(&pair)
        {
            return Err(gov());
        }
    }
    if new_pairs.difference(&prior_pairs).count() != identities.len() {
        return Err(gov());
    }
    let expected =
        import_batch_definition(previous, &proposals, &new.version, batch[o].head.is_some())
            .map_err(|_| gov())?;
    if &expected != new {
        return Err(gov());
    }
    Ok(())
}

/// Build the only ontology shape an imported proposal batch may publish.
pub(crate) fn import_batch_definition(
    mut base: OntologyDef,
    proposals: &[super::proposal::ProposalDef],
    version: &str,
    extending: bool,
) -> KResult<OntologyDef> {
    use super::ontology::{OntologyOrigin, SCHEMA_VERSION, TOP_KEYS};
    use super::proposal::ProposalKind;
    use std::collections::BTreeSet;
    fn identity(section: &str, item: &Value) -> KResult<Vec<Option<String>>> {
        let fields: &[&str] = match section {
            "classes" | "property_defs" => &["name"],
            "relationships" => &["name", "domain"],
            // OntologyRegistry resolves this pair with last-write-wins.
            "mappings" => &["source", "physical_type"],
            "terms" | "metrics" | "dimensions" | "rules" | "constraints" => &["id"],
            _ => return Err(KError::InvalidObject("unsupported import section".into())),
        };
        let Value::Map(map) = item else {
            return Err(KError::InvalidObject(
                "import candidate is malformed".into(),
            ));
        };
        fields
            .iter()
            .map(|field| match map.get(*field) {
                Some(Value::Text(value)) => Ok(Some(value.clone())),
                None if *field == "domain" => Ok(None),
                _ => Err(KError::InvalidObject(
                    "import candidate identity is malformed".into(),
                )),
            })
            .collect()
    }
    base.version = version.into();
    base.origin = Some(if extending {
        OntologyOrigin::Hybrid
    } else {
        OntologyOrigin::Imported
    });
    base.origin_inferred = Some(false);
    let mut properties = base.to_property_map();
    let mut metadata_seen = false;
    let mut identities: BTreeMap<&str, BTreeSet<Vec<Option<String>>>> = BTreeMap::new();
    for proposal in proposals {
        let section = match proposal.kind {
            ProposalKind::Class => "classes",
            ProposalKind::Property => "property_defs",
            ProposalKind::Mapping => "mappings",
            ProposalKind::Relationship => "relationships",
            ProposalKind::Dimension => "dimensions",
            ProposalKind::Metric => "metrics",
            ProposalKind::Term => "terms",
            ProposalKind::Rule => "rules",
            ProposalKind::Constraint => "constraints",
            ProposalKind::Identity => "crosswalks",
            ProposalKind::OntologyMetadata => {
                if metadata_seen {
                    return Err(KError::InvalidObject("duplicate import metadata".into()));
                }
                metadata_seen = true;
                let Value::Map(metadata) = &proposal.candidate else {
                    return Err(KError::InvalidObject("invalid import metadata".into()));
                };
                if metadata
                    .keys()
                    .any(|key| key != "schema_version" && key != "extra")
                {
                    return Err(KError::InvalidObject("invalid import metadata".into()));
                }
                if let Some(schema) = metadata.get("schema_version") {
                    let Value::Int(version) = schema else {
                        return Err(KError::InvalidObject(
                            "invalid import schema version".into(),
                        ));
                    };
                    if *version < i64::from(base.effective_schema_version())
                        || *version > i64::from(SCHEMA_VERSION)
                    {
                        return Err(KError::InvalidObject(
                            "invalid import schema version".into(),
                        ));
                    }
                    properties.insert("schema_version".into(), schema.clone());
                }
                if let Some(extra) = metadata.get("extra") {
                    let Value::Map(extra) = extra else {
                        return Err(KError::InvalidObject("invalid import metadata".into()));
                    };
                    for (key, value) in extra {
                        if !key.starts_with("x_")
                            || TOP_KEYS.contains(&key.as_str())
                            || properties
                                .get(key)
                                .is_some_and(|existing| existing != value)
                        {
                            return Err(KError::InvalidObject(
                                "invalid import extension key".into(),
                            ));
                        }
                        properties.insert(key.clone(), value.clone());
                    }
                }
                continue;
            }
            _ => {
                return Err(KError::InvalidObject(
                    "unsupported imported proposal kind".into(),
                ))
            }
        };
        if section != "crosswalks" {
            if !identities.contains_key(section) {
                let mut held = BTreeSet::new();
                if let Some(value) = properties.get(section) {
                    let Value::List(items) = value else {
                        return Err(KError::InvalidObject(
                            "ontology section is malformed".into(),
                        ));
                    };
                    for item in items {
                        if !held.insert(identity(section, item)?) {
                            return Err(KError::InvalidObject(
                                "duplicate ontology identity".into(),
                            ));
                        }
                    }
                }
                identities.insert(section, held);
            }
            if !identities
                .get_mut(section)
                .expect("section initialized above")
                .insert(identity(section, &proposal.candidate)?)
            {
                return Err(KError::InvalidObject(
                    "import candidate collides with an existing declaration".into(),
                ));
            }
        }
        let Value::List(items) = properties
            .entry(section.into())
            .or_insert_with(|| Value::List(Vec::new()))
        else {
            return Err(KError::InvalidObject(
                "ontology section is malformed".into(),
            ));
        };
        items.push(proposal.candidate.clone());
    }
    let definition = OntologyDef::from_property_map(&properties)?;
    let mapped: BTreeSet<_> = definition
        .mappings
        .iter()
        .map(|mapping| {
            (
                mapping.source.clone(),
                mapping.physical_type.clone(),
                mapping.class.clone(),
            )
        })
        .collect();
    for crosswalk in &definition.crosswalks {
        for endpoint in [&crosswalk.a, &crosswalk.b] {
            if !mapped.contains(&(
                endpoint.source.clone(),
                endpoint.container.clone(),
                endpoint.class.clone(),
            )) {
                return Err(KError::InvalidObject(
                    "imported crosswalk endpoint has no mapped source".into(),
                ));
            }
        }
    }
    Ok(definition)
}

/// A proposal's review state, who asked for a pending review, and the decision that set it.
pub(crate) struct ReviewState {
    pub state: String,
    pub requester: Option<String>,
    pub decision: Option<KOID>,
}

/// The state a review decision leads to.
fn state_after(kind: ReviewKind) -> &'static str {
    match kind {
        ReviewKind::RequestReview => "review_required",
        ReviewKind::Approve => "approved",
        ReviewKind::Reject => "rejected",
    }
}

/// Checks one review decision against the proposal's current state and the reviewer, and fills
/// in its actor, the proposal version it decided, its time and its evidence digest.
fn seal_review(d: &mut Sealing<'_>, now_millis: u64, reads: &dyn SealReads) -> KResult<()> {
    let gov = |code: &str| diagnostic_at(code, Some(&d.koid), "record");
    let target = text(d.props, "target")
        .and_then(|t| KOID::from_hex(&t).ok())
        .ok_or_else(|| refusal(&d.koid))?;
    let proposal = reads
        .head(&target)?
        .filter(|h| h.metadata.type_name == super::proposal::PROPOSAL_TYPE)
        .ok_or_else(|| gov("ONT-GOV-008"))?;
    match d.props.get("expected_target_version") {
        None => {}
        Some(Value::Int(expected)) if *expected >= 0 && proposal.version == *expected as u64 => {}
        _ => return Err(gov("ONT-GOV-010")),
    }
    let kind = text(d.props, "kind")
        .and_then(|k| ReviewKind::from_text(&k))
        .ok_or_else(|| gov("ONT-GOV-008"))?;
    let ReviewState {
        state, requester, ..
    } = review_state(reads, &target)?;
    let follows = matches!(
        (state.as_str(), kind),
        ("proposed", _)
            | ("review_required", ReviewKind::Approve | ReviewKind::Reject)
            | ("rejected", ReviewKind::RequestReview)
            | ("approved", ReviewKind::Reject)
            | ("adopted", ReviewKind::Approve) // a removal clears the adoption; re-adoption re-approves
    );
    if !follows {
        return Err(gov("ONT-GOV-008"));
    }
    if kind != ReviewKind::RequestReview {
        let has = |r: &str| d.roles.iter().any(|x| x == r);
        if has("agent") {
            return Err(gov("ONT-GOV-007"));
        }
        if !(has("admin") || has(REVIEWER_ROLE)) {
            return Err(gov("ONT-GOV-004"));
        }
        if requester.as_deref() == Some(d.actor) {
            return Err(gov("ONT-GOV-005"));
        }
    }
    let evidence = evidence_ids(d.props, &d.koid)?;
    let version = proposal.version.to_string();
    let hex = target.to_hex();
    let sum = digest(&[&hex, &version, kind.as_str()], &evidence);
    let props = &mut *d.props;
    props.insert("actor".into(), Value::Text(d.actor.to_string()));
    stamp_policy(props, reads, d.tenant, REVIEW_POLICY)?;
    props.insert("target_version".into(), Value::Int(proposal.version as i64));
    props.insert("state".into(), Value::Text(state_after(kind).into()));
    props.insert("decided_at".into(), Value::Int(now_millis as i64));
    props.insert("evidence_digest".into(), Value::Text(sum));
    Ok(())
}

/// The certification policy every certification record names.
const CERTIFICATION_POLICY: &str = "certification";

/// The newest certification record of one element.
struct NewestCertification {
    koid: KOID,
    kind: Option<CertificationKind>,
    kind_text: String,
    sequence: i64,
    ontology_version: Option<u64>,
    expires_at: Option<u64>,
    element_digest: Option<String>,
}

fn int(props: &PropertyMap, key: &str) -> Option<i64> {
    match props.get(key) {
        Some(Value::Int(i)) => Some(*i),
        _ => None,
    }
}

/// A digest of one element's definition, so a later version that changes it is noticed.
fn element_digest(element: &PropertyMap) -> String {
    let mut element = element.clone();
    // a certification text stored before claims were stripped says nothing about the definition
    element.remove("certification");
    let bytes = super::codec::encode_value(&Value::Map(element));
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The newest record certifying each element of `ontology` (only `only`, when given), by the
/// sequence the kernel gave each record under its write lock. Each record is read once.
fn newest_certifications(
    reads: &dyn SealReads,
    ontology: &KOID,
    only: Option<(&str, &str)>,
) -> KResult<BTreeMap<(String, String), NewestCertification>> {
    let hex = ontology.to_hex();
    let mut newest: BTreeMap<(String, String), NewestCertification> = BTreeMap::new();
    for id in reads.referrers(ontology, CERTIFIES)? {
        let Some(ko) = reads.head(&id)? else { continue };
        let p = &ko.properties;
        if ko.metadata.type_name != CERTIFICATION_TYPE
            || text(p, "ontology").as_deref() != Some(&hex)
        {
            continue;
        }
        let (Some(section), Some(element)) = (text(p, "section"), text(p, "element")) else {
            continue;
        };
        if only.is_some_and(|(s, e)| s != section || e != element) {
            continue;
        }
        let Some(sequence) = int(p, "sequence") else {
            continue;
        };
        let key = (section, element);
        if newest.get(&key).is_some_and(|n| n.sequence >= sequence) {
            continue;
        }
        let kind_text = text(p, "kind").unwrap_or_default();
        newest.insert(
            key,
            NewestCertification {
                koid: id,
                kind: CertificationKind::from_text(&kind_text),
                kind_text,
                sequence,
                ontology_version: int(p, "ontology_version").map(|v| v as u64),
                expires_at: int(p, "expires_at").map(|v| v as u64),
                element_digest: text(p, "element_digest"),
            },
        );
    }
    Ok(newest)
}

/// The newest record certifying `section`/`element` of `ontology`.
fn newest_certification(
    reads: &dyn SealReads,
    ontology: &KOID,
    section: &str,
    element: &str,
) -> KResult<Option<NewestCertification>> {
    Ok(
        newest_certifications(reads, ontology, Some((section, element)))?
            .into_values()
            .next(),
    )
}

/// An element's certification as of `now_millis`, against the element as `head` defines it.
fn status_of(
    newest: Option<&NewestCertification>,
    current: Option<&PropertyMap>,
    now_millis: u64,
) -> KResult<CertificationStatus> {
    let Some(n) = newest else {
        return Ok(CertificationStatus {
            state: "uncertified".into(),
            record: None,
            ontology_version: None,
            expires_at: None,
            diagnostics: vec![],
        });
    };
    let mut diagnostics = vec![];
    let state = match n.kind {
        Some(CertificationKind::Revoke) => "revoked".to_string(),
        Some(_) => {
            let same = match current {
                Some(el) => n.element_digest.as_deref() == Some(element_digest(el).as_str()),
                None => false,
            };
            if !same {
                "stale".into()
            } else if n.expires_at.is_none_or(|t| now_millis >= t) {
                diagnostics.push("ONT-GOV-006".to_string());
                "expired".into()
            } else {
                "certified".into()
            }
        }
        // a kind this server does not know: nothing may follow from it
        None => n.kind_text.clone(),
    };
    Ok(CertificationStatus {
        state,
        record: Some(n.koid),
        ontology_version: n.ontology_version,
        expires_at: n.expires_at,
        diagnostics,
    })
}

/// The certification of `section`/`element` of the ontology `head` as of `now_millis`.
pub(crate) fn certification_status(
    reads: &dyn SealReads,
    head: &KnowledgeObject,
    section: &str,
    element: &str,
    now_millis: u64,
) -> KResult<CertificationStatus> {
    let newest = newest_certification(reads, &head.koid, section, element)?;
    let current = super::evolution::element(&head.properties, section, element);
    status_of(newest.as_ref(), current.as_ref(), now_millis)
}

/// Every element of the ontology `head` that has a certification record, with its status as of
/// `now_millis`, ordered by section and element.
pub(crate) fn certification_statuses(
    reads: &dyn SealReads,
    head: &KnowledgeObject,
    now_millis: u64,
) -> KResult<Vec<(String, String, CertificationStatus)>> {
    let newest = newest_certifications(reads, &head.koid, None)?;
    // each section's elements are read from the definition once
    let mut sections: BTreeMap<String, BTreeMap<String, PropertyMap>> = BTreeMap::new();
    let mut out = Vec::with_capacity(newest.len());
    for ((section, element), n) in newest {
        let elements = sections.entry(section.clone()).or_insert_with(|| {
            super::evolution::section_elements(&head.properties, &section).unwrap_or_default()
        });
        let status = status_of(Some(&n), elements.get(&element), now_millis)?;
        out.push((section, element, status));
    }
    Ok(out)
}

/// Checks one certification act against the certifier, the element in the ontology's current
/// version and the element's certification, and fills in its actor, the version it certified, its
/// order, its time, its expiry and its digests.
fn seal_certification(c: &mut Sealing<'_>, now_millis: u64, reads: &dyn SealReads) -> KResult<()> {
    let gov = |code: &str| diagnostic_at(code, Some(&c.koid), "record");
    let has = |r: &str| c.roles.iter().any(|x| x == r);
    if has("agent") {
        return Err(gov("ONT-GOV-007"));
    }
    if !(has("admin") || has(REVIEWER_ROLE)) {
        return Err(gov("ONT-GOV-004"));
    }
    let ontology = text(c.props, "ontology")
        .and_then(|t| KOID::from_hex(&t).ok())
        .ok_or_else(|| refusal(&c.koid))?;
    let (section, element) = match (text(c.props, "section"), text(c.props, "element")) {
        (Some(s), Some(e)) => (s, e),
        _ => return Err(refusal(&c.koid)),
    };
    let kind = text(c.props, "kind")
        .and_then(|k| CertificationKind::from_text(&k))
        .ok_or_else(|| gov("ONT-GOV-008"))?;
    let head = reads
        .head(&ontology)?
        .filter(|h| h.metadata.type_name == ONTOLOGY_TYPE)
        .ok_or_else(|| gov("ONT-GOV-008"))?;
    let current = super::evolution::element(&head.properties, &section, &element);
    let newest = newest_certification(reads, &ontology, &section, &element)?;
    let state = status_of(newest.as_ref(), current.as_ref(), now_millis)?.state;
    let follows = match kind {
        CertificationKind::Certify => matches!(state.as_str(), "uncertified" | "revoked"),
        CertificationKind::Renew | CertificationKind::Revoke => {
            matches!(state.as_str(), "certified" | "expired" | "stale")
        }
    };
    if !follows {
        return Err(gov("ONT-GOV-008"));
    }
    let props = &mut *c.props;
    props.remove("expires_at");
    props.remove("element_digest");
    if kind != CertificationKind::Revoke {
        // only an element of the current version is certified
        let el = current.ok_or_else(|| gov("ONT-GOV-008"))?;
        if text(props, "level").is_none_or(|l| l.trim().is_empty()) {
            return Err(KError::InvalidObject(
                "a certification needs a level".into(),
            ));
        }
        let expires = int(props, "valid_for")
            .filter(|v| *v > 0)
            .and_then(|v| (now_millis as i64).checked_add(v))
            .ok_or_else(|| {
                KError::InvalidObject("a certification needs a positive validity".into())
            })?;
        props.insert("expires_at".into(), Value::Int(expires));
        props.insert("element_digest".into(), Value::Text(element_digest(&el)));
    }
    let evidence = evidence_ids(props, &c.koid)?;
    let sequence = newest.map_or(1, |n| n.sequence + 1);
    let version = head.version.to_string();
    let sum = digest(
        &[
            &ontology.to_hex(),
            &version,
            &section,
            &element,
            kind.as_str(),
        ],
        &evidence,
    );
    props.insert("actor".into(), Value::Text(c.actor.to_string()));
    stamp_policy(props, reads, c.tenant, CERTIFICATION_POLICY)?;
    props.insert("ontology_version".into(), Value::Int(head.version as i64));
    props.insert("sequence".into(), Value::Int(sequence));
    props.insert("certified_at".into(), Value::Int(now_millis as i64));
    props.insert("evidence_digest".into(), Value::Text(sum));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge::ontology::{ClassDef, MappingEntry};
    use crate::knowledge::proposal::{ProposalDef, ProposalKind};
    use crate::{Metadata, SecurityDescriptor};
    use std::cell::Cell;
    use std::collections::HashMap;

    #[test]
    fn imported_mapping_cannot_redirect_a_registered_source_key() {
        let mut base = OntologyDef {
            namespace: "shop".into(),
            version: "1".into(),
            ..Default::default()
        };
        for class in ["Order", "ArchivedOrder"] {
            base.classes.insert(
                class.into(),
                ClassDef {
                    name: class.into(),
                    ..Default::default()
                },
            );
        }
        base.mappings.push(MappingEntry {
            source: "crm".into(),
            physical_type: "orders".into(),
            class: "Order".into(),
            ..Default::default()
        });
        let mut candidate = base.clone();
        candidate.mappings.clear();
        candidate.mappings.push(MappingEntry {
            source: "crm".into(),
            physical_type: "orders".into(),
            class: "ArchivedOrder".into(),
            ..Default::default()
        });
        let proposal = ProposalDef {
            kind: ProposalKind::Mapping,
            candidate: candidate
                .to_property_map()
                .get("mappings")
                .and_then(|value| match value {
                    Value::List(items) => items.first().cloned(),
                    _ => None,
                })
                .unwrap(),
            ..Default::default()
        };
        assert!(import_batch_definition(base, &[proposal], "2", true).is_err());
    }

    /// Reads from a map, counting every head read.
    struct Counting {
        objects: HashMap<KOID, KnowledgeObject>,
        refs: Vec<KOID>,
        heads: Cell<usize>,
    }

    impl SealReads for Counting {
        fn head(&self, koid: &KOID) -> KResult<Option<KnowledgeObject>> {
            self.heads.set(self.heads.get() + 1);
            Ok(self.objects.get(koid).cloned())
        }
        fn referrers(&self, _: &KOID, _: &str) -> KResult<Vec<KOID>> {
            Ok(self.refs.clone())
        }
    }

    fn ko(koid: KOID, ty: &str, props: PropertyMap) -> KnowledgeObject {
        let mut ko = KnowledgeObject::new(
            koid,
            Metadata {
                type_name: ty.into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            SecurityDescriptor {
                owner: "system".into(),
                acl: vec![],
                classification: None,
            },
        );
        ko.properties = props;
        ko
    }

    #[test]
    fn import_batch_index_handles_maximum_evidence_without_rescanning_each_target() {
        const N: u32 = 10_000;
        let decision_id = KOID::from_bytes([0x55; 16]);
        let mut props = PropertyMap::new();
        props.insert("kind".into(), Value::Text("import_batch".into()));
        props.insert("decided_at".into(), Value::Int(123));
        let mut decision = ko(decision_id, DECISION_TYPE, props);
        let mut evidence = Vec::with_capacity(N as usize);
        for i in 0..N {
            let mut bytes = [0; 16];
            bytes[12..].copy_from_slice(&i.to_be_bytes());
            let target = KOID::from_bytes(bytes);
            evidence.push(Value::Text(target.to_hex()));
            decision.relationships.push(crate::RelationshipRef {
                rel_type: DECIDES.into(),
                target,
                direction: crate::Direction::Outbound,
            });
        }
        decision
            .properties
            .insert("evidence".into(), Value::List(evidence));
        let (at, targets) = review_decision_index_entries(&decision).unwrap();
        assert_eq!(at, 123);
        assert_eq!(targets.len(), N as usize);
        assert_eq!(targets[0], decision.relationships[0].target);
        assert_eq!(
            targets[N as usize - 1],
            decision.relationships[N as usize - 1].target
        );
    }

    /// Listing every certification of an ontology reads each record once, however many
    /// elements are certified: not once per element.
    #[test]
    fn listing_certifications_reads_each_record_once() {
        const N: usize = 200;
        let ontology = KOID::from_bytes([1; 16]);
        let mut def = OntologyDef {
            namespace: "shop".into(),
            version: "1".into(),
            ..Default::default()
        };
        for i in 0..N {
            def.classes.insert(
                format!("C{i}"),
                super::super::ontology::ClassDef {
                    name: format!("C{i}"),
                    ..Default::default()
                },
            );
        }
        let head = ko(ontology, ONTOLOGY_TYPE, def.to_property_map());
        let mut objects = HashMap::new();
        let mut refs = vec![];
        for i in 0..N {
            let id = KOID::from_bytes([
                2,
                (i / 256) as u8,
                (i % 256) as u8,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                3,
            ]);
            let el =
                super::super::evolution::element(&head.properties, "classes", &format!("C{i}"))
                    .unwrap();
            let mut p = PropertyMap::new();
            p.insert("ontology".into(), Value::Text(ontology.to_hex()));
            p.insert("section".into(), Value::Text("classes".into()));
            p.insert("element".into(), Value::Text(format!("C{i}")));
            p.insert("kind".into(), Value::Text("certify".into()));
            p.insert("sequence".into(), Value::Int(i as i64 + 1));
            p.insert("expires_at".into(), Value::Int(10_000));
            p.insert("element_digest".into(), Value::Text(element_digest(&el)));
            objects.insert(id, ko(id, CERTIFICATION_TYPE, p));
            refs.push(id);
        }
        let reads = Counting {
            objects,
            refs,
            heads: Cell::new(0),
        };
        let listed = certification_statuses(&reads, &head, 1_000).unwrap();
        assert_eq!(listed.len(), N);
        assert!(listed.iter().all(|(_, _, s)| s.state == "certified"));
        assert!(
            reads.heads.get() <= N + 1,
            "{} head reads for {N} records",
            reads.heads.get()
        );
    }
}
