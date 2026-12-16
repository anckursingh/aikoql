//! The proposal envelope every discovery adapter produces, and the evidence behind it.
//!
//! A proposal is never a decision: it says what an adapter thinks the ontology could hold, why,
//! and how sure its policy is. Its id comes from its content (tenant, kind, target namespace,
//! candidate, policy version) and nothing else, so the same inputs always name the same proposal
//! and recording it twice is a no-op. Evidence ids come from content the same way.
//!
//! A score is what a policy computed; it is stored as `score` with its `policy_version` and its
//! per-signal parts, never as a confidence. A `confidence` is stored only with the calibration that
//! makes it one. Both records keep every key this server does not know, like the ontology codec.

use super::codec::encode_value;
use super::diagnostics::Diagnostic;
use super::ontology::{opt_list, opt_text, stored_schema_version, text_list, wrong, Extra};
use crate::{KError, KResult, KnowledgeObject, PropertyMap, Value, KOID};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// The type of a stored proposal.
pub const PROPOSAL_TYPE: &str = "aikoql:proposal";
/// The type of a stored piece of evidence.
pub const EVIDENCE_TYPE: &str = "aikoql:evidence";
/// The newest proposal and evidence schema this server writes.
pub const PROPOSAL_SCHEMA_VERSION: u32 = 1;
/// The type of a stored discovery run: what one run saw and which policies it ran.
pub const RUN_TYPE: &str = "aikoql:discovery_run";
/// The edge from a piece of evidence to the proposal it backs.
pub const EVIDENCES: &str = "EVIDENCES";

/// A closed set of names plus any other text, kept as written: a newer server may add names.
macro_rules! text_enum {
    ($(#[$doc:meta])* $name:ident, default $default:ident, { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum $name {
            $($variant,)+
            /// A name this server does not know, kept exactly.
            Other(String),
        }

        impl Default for $name {
            fn default() -> Self {
                $name::$default
            }
        }

        impl $name {
            pub fn as_str(&self) -> &str {
                match self {
                    $($name::$variant => $text,)+
                    $name::Other(s) => s,
                }
            }

            pub fn from_text(s: &str) -> Self {
                match s {
                    $($text => $name::$variant,)+
                    other => $name::Other(other.to_string()),
                }
            }
        }
    };
}

text_enum!(
    /// What a proposal would add to the ontology.
    ProposalKind, default Class, {
        Class => "class",
        Property => "property",
        Relationship => "relationship",
        Term => "term",
        Rule => "rule",
        Metric => "metric",
        Dimension => "dimension",
        Mapping => "mapping",
        Identity => "identity",
        Constraint => "constraint",
        OntologyMetadata => "ontology_metadata",
        SemanticType => "semantic_type",
    }
);

text_enum!(
    /// What a proposal rests on. These are kept apart so nothing inferred is read as observed.
    Basis, default DeterministicInference, {
        ObservedFact => "observed_fact",
        DeterministicInference => "deterministic_inference",
        ImportedDeclaration => "imported_declaration",
        ModelAssisted => "model_assisted",
        HumanAssertion => "human_assertion",
        Certified => "certified",
    }
);

text_enum!(
    /// Where a proposal is in its review. Only `proposed` is written today.
    ProposalStatus, default Proposed, {
        Proposed => "proposed",
    }
);

text_enum!(
    /// What publishing a proposal would do to the published ontology.
    CompatibilityImpact, default New, {
        New => "new",
        AlreadyPublished => "already_published",
        ConflictsWithPublished => "conflicts_with_published",
    }
);

text_enum!(
    /// What kind of observation a piece of evidence records.
    EvidenceKind, default DeclaredSchema, {
        DeclaredSchema => "declared_schema",
        ObservedProfile => "observed_profile",
        ValueOverlap => "value_overlap",
        NamingMatch => "naming_match",
        ModelOutput => "model_output",
        Documentation => "documentation",
        QueryHistory => "query_history",
        HumanAssertion => "human_assertion",
        ExecutionValidation => "execution_validation",
    }
);

/// A place in a source: the source, and optionally a container, a field and the snapshot seen.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SourceRef {
    pub source: String,
    pub container: Option<String>,
    pub field: Option<String>,
    /// What was observed: today the schema fingerprint the preview reports.
    pub snapshot: Option<String>,
    pub extra: Extra,
}

/// One signal's raw score, with the signal and its version.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Signal {
    pub name: String,
    pub version: String,
    pub score: f64,
    pub extra: Extra,
}

/// One proposed change to an ontology.
#[derive(Clone, Debug, PartialEq)]
pub struct ProposalDef {
    pub schema_version: Option<u32>,
    pub namespace: String,
    pub target_version: Option<String>,
    pub kind: ProposalKind,
    /// The proposed definition, normalized by its adapter so equal proposals are equal values.
    pub candidate: Value,
    pub source_refs: Vec<SourceRef>,
    pub evidence_refs: Vec<KOID>,
    pub method: String,
    pub method_version: String,
    pub basis: Basis,
    /// The policy's score; not a probability.
    pub score: Option<f64>,
    pub policy_version: String,
    pub signals: Vec<Signal>,
    /// A calibrated confidence, stored only with its `calibration`.
    pub confidence: Option<f64>,
    pub calibration: Option<String>,
    pub status: ProposalStatus,
    pub created_at: u64,
    /// The discovery run that produced it.
    pub run: KOID,
    /// Diagnostic codes.
    pub warnings: Vec<String>,
    pub impact: CompatibilityImpact,
    pub extra: Extra,
}

impl Default for ProposalDef {
    fn default() -> Self {
        ProposalDef {
            schema_version: None,
            namespace: String::new(),
            target_version: None,
            kind: ProposalKind::default(),
            candidate: Value::Null,
            source_refs: Vec::new(),
            evidence_refs: Vec::new(),
            method: String::new(),
            method_version: String::new(),
            basis: Basis::default(),
            score: None,
            policy_version: String::new(),
            signals: Vec::new(),
            confidence: None,
            calibration: None,
            status: ProposalStatus::default(),
            created_at: 0,
            run: KOID::ZERO,
            warnings: Vec::new(),
            impact: CompatibilityImpact::default(),
            extra: Extra::default(),
        }
    }
}

/// One observation behind a proposal. It holds references, categories and counts, never a raw
/// value read from a source.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EvidenceDef {
    pub schema_version: Option<u32>,
    /// What it is about: a `source.container.field` reference or a semantic name.
    pub subject: String,
    pub kind: EvidenceKind,
    pub source_ref: Option<SourceRef>,
    pub method: String,
    pub method_version: String,
    pub observed_at: u64,
    pub summary: BTreeMap<String, Value>,
    pub signals: Vec<Signal>,
    pub verification: Option<String>,
    pub extra: Extra,
}

const PROPOSAL_KEYS: &[&str] = &[
    "schema_version",
    "ontology_namespace",
    "target_ontology_version",
    "kind",
    "candidate_definition",
    "source_refs",
    "evidence_refs",
    "inference_method",
    "method_version",
    "basis",
    "score",
    "policy_version",
    "signals",
    "confidence",
    "calibration",
    "status",
    "created_at",
    "discovery_run_id",
    "warnings",
    "compatibility_impact",
];
const EVIDENCE_KEYS: &[&str] = &[
    "schema_version",
    "subject",
    "evidence_kind",
    "source_ref",
    "method",
    "method_version",
    "observed_at",
    "summary",
    "signal_scores",
    "verification",
];
const SOURCE_REF_KEYS: &[&str] = &["source", "container", "field", "snapshot"];
const SIGNAL_KEYS: &[&str] = &["name", "version", "score"];

// ---------------------------------------------------------------------------
// Ids
// ---------------------------------------------------------------------------

/// 128 bits of SHA-256 over length-prefixed parts, under a domain name so two kinds of id never
/// collide on the same parts.
pub(crate) fn content_koid(domain: &str, parts: &[&[u8]]) -> KOID {
    let mut h = Sha256::new();
    for part in std::iter::once(domain.as_bytes()).chain(parts.iter().copied()) {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part);
    }
    let digest = h.finalize();
    let mut id = [0u8; 16];
    id.copy_from_slice(&digest[..16]);
    KOID(id)
}

/// The tenant as id bytes: no tenant and an empty tenant name are different scopes.
pub(crate) fn tenant_bytes(tenant: Option<&str>) -> Vec<u8> {
    match tenant {
        None => vec![0],
        Some(t) => std::iter::once(1).chain(t.bytes()).collect(),
    }
}

fn has_float(v: &Value) -> bool {
    match v {
        Value::Float(_) => true,
        Value::List(l) => l.iter().any(has_float),
        Value::Map(m) => m.values().any(has_float),
        _ => false,
    }
}

/// A proposal's id: `hash(tenant, kind, target namespace, candidate, policy version)`. A candidate
/// holding a float is refused: a float has no single text form, so it can't name anything.
pub fn proposal_id(
    tenant: Option<&str>,
    kind: &ProposalKind,
    namespace: &str,
    candidate: &Value,
    policy_version: &str,
) -> KResult<KOID> {
    if has_float(candidate) {
        return Err(KError::InvalidObject(
            "proposal candidate_definition: a float can't be part of an id".into(),
        ));
    }
    Ok(content_koid(
        "aikoql:proposal/1",
        &[
            &tenant_bytes(tenant),
            kind.as_str().as_bytes(),
            namespace.as_bytes(),
            &encode_value(candidate),
            policy_version.as_bytes(),
        ],
    ))
}

/// A piece of evidence's id: `hash(tenant, method, method version, snapshot, subject, payload)`,
/// the payload being its kind, its source reference and its summary. Its time and scores don't
/// name it.
pub fn evidence_id(tenant: Option<&str>, e: &EvidenceDef) -> KResult<KOID> {
    let mut payload = BTreeMap::new();
    payload.insert("kind".to_string(), Value::Text(e.kind.as_str().into()));
    if let Some(r) = &e.source_ref {
        payload.insert("source_ref".to_string(), Value::Map(encode_source_ref(r)));
    }
    payload.insert("summary".to_string(), Value::Map(e.summary.clone()));
    let snapshot = e
        .source_ref
        .as_ref()
        .and_then(|r| r.snapshot.as_deref())
        .unwrap_or("");
    Ok(content_koid(
        "aikoql:evidence/1",
        &[
            &tenant_bytes(tenant),
            e.method.as_bytes(),
            e.method_version.as_bytes(),
            snapshot.as_bytes(),
            e.subject.as_bytes(),
            &encode_value(&Value::Map(payload)),
        ],
    ))
}

impl ProposalDef {
    pub fn id(&self, tenant: Option<&str>) -> KResult<KOID> {
        proposal_id(
            tenant,
            &self.kind,
            &self.namespace,
            &self.candidate,
            &self.policy_version,
        )
    }
}

impl ProposalDef {
    /// Whether two records describe one proposal: what names it, apart from the tenant.
    fn same_proposal(&self, other: &ProposalDef) -> bool {
        (
            &self.kind,
            &self.namespace,
            &self.candidate,
            &self.policy_version,
        ) == (
            &other.kind,
            &other.namespace,
            &other.candidate,
            &other.policy_version,
        )
    }

    /// The order runs are merged in: the later run, then the content, breaks every tie.
    fn recency(&self) -> (u64, KOID, Vec<u8>) {
        (
            self.created_at,
            self.run,
            encode_value(&Value::Map(self.to_property_map())),
        )
    }

    /// One record of two that name the same proposal. Nothing either saw is lost: the evidence,
    /// the source references, the warnings and the unknown keys are their union. What a run
    /// computed (score, signals, status, impact, method) comes from the later run. The result
    /// does not depend on the order of the two, or of a chain of merges.
    pub fn merge(&self, other: &ProposalDef) -> KResult<ProposalDef> {
        if !self.same_proposal(other) {
            return Err(KError::InvalidObject(
                "proposal: only records of one proposal merge".into(),
            ));
        }
        let (early, late) = if self.recency() <= other.recency() {
            (self, other)
        } else {
            (other, self)
        };
        let mut out = late.clone();
        out.evidence_refs =
            sorted_union(&early.evidence_refs, &late.evidence_refs, |k| k.0.to_vec());
        out.warnings = sorted_union(&early.warnings, &late.warnings, |w| w.as_bytes().to_vec());
        out.source_refs = sorted_union(&early.source_refs, &late.source_refs, |r| {
            encode_value(&Value::Map(encode_source_ref(r)))
        });
        out.extra = early.extra.merged_under(&late.extra);
        Ok(out)
    }
}

/// The items of both lists, once each, in the order of their keys.
fn sorted_union<T: Clone>(a: &[T], b: &[T], key: impl Fn(&T) -> Vec<u8>) -> Vec<T> {
    let all: BTreeMap<Vec<u8>, T> = a.iter().chain(b).map(|x| (key(x), x.clone())).collect();
    all.into_values().collect()
}

/// The proposals of one tenant by id. Adding a record of a proposal already held merges the two;
/// different candidates are different proposals, so conflicting ones all stay visible.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProposalSet {
    tenant: Option<String>,
    items: BTreeMap<KOID, ProposalDef>,
}

impl ProposalSet {
    pub fn new(tenant: Option<&str>) -> Self {
        ProposalSet {
            tenant: tenant.map(String::from),
            items: BTreeMap::new(),
        }
    }

    /// Adds `p`, merged with the record already held under its id; returns the id.
    pub fn add(&mut self, p: ProposalDef) -> KResult<KOID> {
        let id = p.id(self.tenant.as_deref())?;
        let merged = match self.items.get(&id) {
            Some(held) => held.merge(&p)?,
            None => p,
        };
        self.items.insert(id, merged);
        Ok(id)
    }

    pub fn get(&self, id: &KOID) -> Option<&ProposalDef> {
        self.items.get(id)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&KOID, &ProposalDef)> {
        self.items.iter()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

impl EvidenceDef {
    pub fn id(&self, tenant: Option<&str>) -> KResult<KOID> {
        evidence_id(tenant, self)
    }
}

// ---------------------------------------------------------------------------
// Codec
// ---------------------------------------------------------------------------

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

fn required(m: &BTreeMap<String, Value>, key: &str, what: &str) -> KResult<String> {
    opt_text(m, key, what)?.ok_or_else(|| KError::InvalidObject(format!("{what} {key}: required")))
}

fn opt_u64(m: &BTreeMap<String, Value>, key: &str, what: &str) -> KResult<Option<u64>> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Int(n)) => u64::try_from(*n).map(Some).map_err(|_| {
            KError::InvalidObject(format!("{what} {key}: expected a non-negative integer"))
        }),
        Some(v) => Err(wrong(what, key, "an integer", v)),
    }
}

fn opt_float(m: &BTreeMap<String, Value>, key: &str, what: &str) -> KResult<Option<f64>> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Float(f)) => Ok(Some(*f)),
        Some(v) => Err(wrong(what, key, "a float", v)),
    }
}

/// A KOID stored as hex. The stored text is never echoed.
fn koid_of(v: &Value, key: &str, what: &str) -> KResult<KOID> {
    match v {
        Value::Text(s) => KOID::from_hex(s)
            .map_err(|_| KError::InvalidObject(format!("{what} {key}: expected a KOID in hex"))),
        other => Err(wrong(what, key, "a KOID in hex", other)),
    }
}

fn item<'a>(v: &'a Value, key: &str, what: &str) -> KResult<&'a BTreeMap<String, Value>> {
    match v {
        Value::Map(m) => Ok(m),
        other => Err(wrong(what, key, "a list of maps", other)),
    }
}

fn encode_source_ref(r: &SourceRef) -> BTreeMap<String, Value> {
    let mut m = r.extra.base();
    m.insert("source".into(), text(&r.source));
    for (k, v) in [
        ("container", &r.container),
        ("field", &r.field),
        ("snapshot", &r.snapshot),
    ] {
        if let Some(v) = v {
            m.insert(k.into(), text(v));
        }
    }
    m
}

fn decode_source_ref(m: &BTreeMap<String, Value>, key: &str, what: &str) -> KResult<SourceRef> {
    let what = format!("{what} {key}");
    Ok(SourceRef {
        source: required(m, "source", &what)?,
        container: opt_text(m, "container", &what)?,
        field: opt_text(m, "field", &what)?,
        snapshot: opt_text(m, "snapshot", &what)?,
        extra: Extra::unknown(m, SOURCE_REF_KEYS),
    })
}

fn encode_signal(s: &Signal) -> Value {
    let mut m = s.extra.base();
    m.insert("name".into(), text(&s.name));
    m.insert("version".into(), text(&s.version));
    m.insert("score".into(), Value::Float(s.score));
    Value::Map(m)
}

fn decode_signals(m: &BTreeMap<String, Value>, key: &str, what: &str) -> KResult<Vec<Signal>> {
    opt_list(m, key, what)?
        .iter()
        .map(|v| {
            let s = item(v, key, what)?;
            let what = format!("{what} {key}");
            Ok(Signal {
                name: required(s, "name", &what)?,
                version: required(s, "version", &what)?,
                score: opt_float(s, "score", &what)?
                    .ok_or_else(|| KError::InvalidObject(format!("{what} score: required")))?,
                extra: Extra::unknown(s, SIGNAL_KEYS),
            })
        })
        .collect()
}

impl ProposalDef {
    pub fn to_property_map(&self) -> PropertyMap {
        let mut m = self.extra.base();
        if let Some(v) = self.schema_version {
            m.insert("schema_version".into(), Value::Int(i64::from(v)));
        }
        m.insert("ontology_namespace".into(), text(&self.namespace));
        if let Some(v) = &self.target_version {
            m.insert("target_ontology_version".into(), text(v));
        }
        m.insert("kind".into(), text(self.kind.as_str()));
        m.insert("candidate_definition".into(), self.candidate.clone());
        m.insert(
            "source_refs".into(),
            Value::List(
                self.source_refs
                    .iter()
                    .map(|r| Value::Map(encode_source_ref(r)))
                    .collect(),
            ),
        );
        m.insert(
            "evidence_refs".into(),
            Value::List(
                self.evidence_refs
                    .iter()
                    .map(|k| text(&k.to_hex()))
                    .collect(),
            ),
        );
        m.insert("inference_method".into(), text(&self.method));
        m.insert("method_version".into(), text(&self.method_version));
        m.insert("basis".into(), text(self.basis.as_str()));
        if let Some(s) = self.score {
            m.insert("score".into(), Value::Float(s));
        }
        m.insert("policy_version".into(), text(&self.policy_version));
        m.insert(
            "signals".into(),
            Value::List(self.signals.iter().map(encode_signal).collect()),
        );
        if let Some(c) = self.confidence {
            m.insert("confidence".into(), Value::Float(c));
        }
        if let Some(c) = &self.calibration {
            m.insert("calibration".into(), text(c));
        }
        m.insert("status".into(), text(self.status.as_str()));
        // a u64 time past i64::MAX can't be stored; it is far past any clock
        m.insert(
            "created_at".into(),
            Value::Int(i64::try_from(self.created_at).unwrap_or(i64::MAX)),
        );
        m.insert("discovery_run_id".into(), text(&self.run.to_hex()));
        m.insert(
            "warnings".into(),
            Value::List(self.warnings.iter().map(|w| text(w)).collect()),
        );
        m.insert("compatibility_impact".into(), text(self.impact.as_str()));
        m
    }

    pub fn from_property_map(m: &PropertyMap) -> KResult<Self> {
        const W: &str = "proposal";
        let schema_version = stored_schema_version(m, None)?;
        let candidate = match m.get("candidate_definition") {
            None => {
                return Err(KError::InvalidObject(format!(
                    "{W} candidate_definition: required"
                )))
            }
            Some(v) => v.clone(),
        };
        let source_refs = opt_list(m, "source_refs", W)?
            .iter()
            .map(|v| decode_source_ref(item(v, "source_refs", W)?, "source_refs", W))
            .collect::<KResult<_>>()?;
        let evidence_refs = opt_list(m, "evidence_refs", W)?
            .iter()
            .map(|v| koid_of(v, "evidence_refs", W))
            .collect::<KResult<_>>()?;
        let confidence = opt_float(m, "confidence", W)?;
        let calibration = opt_text(m, "calibration", W)?;
        if confidence.is_some() && calibration.is_none() {
            return Err(KError::InvalidObject(format!(
                "{W} confidence: a confidence needs its calibration"
            )));
        }
        let run = match m.get("discovery_run_id") {
            None | Some(Value::Null) => {
                return Err(KError::InvalidObject(format!(
                    "{W} discovery_run_id: required"
                )))
            }
            Some(v) => koid_of(v, "discovery_run_id", W)?,
        };
        Ok(ProposalDef {
            schema_version,
            namespace: required(m, "ontology_namespace", W)?,
            target_version: opt_text(m, "target_ontology_version", W)?,
            kind: ProposalKind::from_text(&required(m, "kind", W)?),
            candidate,
            source_refs,
            evidence_refs,
            method: required(m, "inference_method", W)?,
            method_version: required(m, "method_version", W)?,
            basis: Basis::from_text(&required(m, "basis", W)?),
            score: opt_float(m, "score", W)?,
            policy_version: required(m, "policy_version", W)?,
            signals: decode_signals(m, "signals", W)?,
            confidence,
            calibration,
            status: ProposalStatus::from_text(&required(m, "status", W)?),
            created_at: opt_u64(m, "created_at", W)?
                .ok_or_else(|| KError::InvalidObject(format!("{W} created_at: required")))?,
            run,
            warnings: text_list(m, "warnings", W)?,
            impact: CompatibilityImpact::from_text(&required(m, "compatibility_impact", W)?),
            extra: Extra::unknown(m, PROPOSAL_KEYS),
        })
    }
}

impl EvidenceDef {
    pub fn to_property_map(&self) -> PropertyMap {
        let mut m = self.extra.base();
        if let Some(v) = self.schema_version {
            m.insert("schema_version".into(), Value::Int(i64::from(v)));
        }
        m.insert("subject".into(), text(&self.subject));
        m.insert("evidence_kind".into(), text(self.kind.as_str()));
        if let Some(r) = &self.source_ref {
            m.insert("source_ref".into(), Value::Map(encode_source_ref(r)));
        }
        m.insert("method".into(), text(&self.method));
        m.insert("method_version".into(), text(&self.method_version));
        m.insert(
            "observed_at".into(),
            Value::Int(i64::try_from(self.observed_at).unwrap_or(i64::MAX)),
        );
        m.insert("summary".into(), Value::Map(self.summary.clone()));
        m.insert(
            "signal_scores".into(),
            Value::List(self.signals.iter().map(encode_signal).collect()),
        );
        if let Some(v) = &self.verification {
            m.insert("verification".into(), text(v));
        }
        m
    }

    pub fn from_property_map(m: &PropertyMap) -> KResult<Self> {
        const W: &str = "evidence";
        let source_ref = match m.get("source_ref") {
            None | Some(Value::Null) => None,
            Some(Value::Map(r)) => Some(decode_source_ref(r, "source_ref", W)?),
            Some(v) => return Err(wrong(W, "source_ref", "a map", v)),
        };
        let summary = match m.get("summary") {
            None | Some(Value::Null) => BTreeMap::new(),
            Some(Value::Map(s)) => s.clone(),
            Some(v) => return Err(wrong(W, "summary", "a map", v)),
        };
        Ok(EvidenceDef {
            schema_version: stored_schema_version(m, None)?,
            subject: required(m, "subject", W)?,
            kind: EvidenceKind::from_text(&required(m, "evidence_kind", W)?),
            source_ref,
            method: required(m, "method", W)?,
            method_version: required(m, "method_version", W)?,
            observed_at: opt_u64(m, "observed_at", W)?
                .ok_or_else(|| KError::InvalidObject(format!("{W} observed_at: required")))?,
            summary,
            signals: decode_signals(m, "signal_scores", W)?,
            verification: opt_text(m, "verification", W)?,
            extra: Extra::unknown(m, EVIDENCE_KEYS),
        })
    }
}

// ---------------------------------------------------------------------------
// Discovery runs
// ---------------------------------------------------------------------------

/// One discovery run: the sources it read, each at the snapshot it saw, and the policies it ran.
/// Those name it; its time and counts don't, so running again on the same inputs is the same run.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunDef {
    pub schema_version: Option<u32>,
    pub sources: Vec<SourceRef>,
    pub policies: Vec<String>,
    pub created_at: u64,
    pub proposal_count: u64,
    /// Exact proposal IDs recorded atomically with this run. Import adoption
    /// checks membership, since a count alone permits later substitutions.
    pub proposal_ids: Vec<KOID>,
    /// Input order sealed with exact imports. This matters when an ontology
    /// lookup gives precedence to the first mapping for a physical type.
    pub proposal_order: Vec<KOID>,
    pub evidence_count: u64,
    /// What a run skipped and why (bounded, no source values).
    pub warnings: Vec<String>,
    pub extra: Extra,
}

/// Older import runs predate the ordered manifest. Their per-construct
/// evidence subject still records the importer's section and list index.
/// This rank reconstructs the original order without trusting request order.
pub(crate) fn legacy_import_rank(kind: &ProposalKind, subject: &str) -> Option<(u8, usize)> {
    let (section, rank) = match kind {
        ProposalKind::Class => ("classes", 0),
        ProposalKind::Property => ("property_defs", 1),
        ProposalKind::Mapping => ("mappings", 2),
        ProposalKind::Relationship => ("relationships", 3),
        ProposalKind::Dimension => ("dimensions", 4),
        ProposalKind::Metric => ("metrics", 5),
        ProposalKind::Term => ("terms", 6),
        ProposalKind::Rule => ("rules", 7),
        ProposalKind::Constraint => ("constraints", 8),
        ProposalKind::Identity => ("crosswalks", 9),
        ProposalKind::OntologyMetadata if subject == "/ontology_metadata" => return Some((10, 0)),
        _ => return None,
    };
    let index = subject
        .strip_prefix('/')?
        .strip_prefix(section)?
        .strip_prefix('/')?;
    let parsed = index.parse::<usize>().ok()?;
    (parsed.to_string() == index).then_some((rank, parsed))
}

const RUN_KEYS: &[&str] = &[
    "schema_version",
    "sources",
    "policies",
    "created_at",
    "proposal_count",
    "proposal_ids",
    "proposal_order",
    "evidence_count",
    "warnings",
];

/// A run's id: `hash(tenant, sorted (source, snapshot), sorted policies)`.
pub fn run_id(tenant: Option<&str>, sources: &[SourceRef], policies: &[String]) -> KOID {
    let mut seen: Vec<Value> = sources
        .iter()
        .map(|r| {
            Value::List(vec![
                text(&r.source),
                text(r.snapshot.as_deref().unwrap_or("")),
            ])
        })
        .collect();
    seen.sort_by_key(encode_value);
    seen.dedup();
    let mut policies: Vec<&String> = policies.iter().collect();
    policies.sort();
    policies.dedup();
    let policies = Value::List(policies.into_iter().map(|p| text(p)).collect());
    content_koid(
        "aikoql:discovery_run/1",
        &[
            &tenant_bytes(tenant),
            &encode_value(&Value::List(seen)),
            &encode_value(&policies),
        ],
    )
}

impl RunDef {
    pub fn id(&self, tenant: Option<&str>) -> KOID {
        run_id(tenant, &self.sources, &self.policies)
    }

    pub fn to_property_map(&self) -> PropertyMap {
        let mut m = self.extra.base();
        if let Some(v) = self.schema_version {
            m.insert("schema_version".into(), Value::Int(i64::from(v)));
        }
        m.insert(
            "sources".into(),
            Value::List(
                self.sources
                    .iter()
                    .map(|r| Value::Map(encode_source_ref(r)))
                    .collect(),
            ),
        );
        m.insert(
            "policies".into(),
            Value::List(self.policies.iter().map(|p| text(p)).collect()),
        );
        for (k, v) in [
            ("created_at", self.created_at),
            ("proposal_count", self.proposal_count),
            ("evidence_count", self.evidence_count),
        ] {
            m.insert(k.into(), Value::Int(i64::try_from(v).unwrap_or(i64::MAX)));
        }
        if !self.proposal_ids.is_empty() {
            m.insert(
                "proposal_ids".into(),
                Value::List(
                    self.proposal_ids
                        .iter()
                        .map(|id| text(&id.to_hex()))
                        .collect(),
                ),
            );
        }
        if !self.proposal_order.is_empty() {
            m.insert(
                "proposal_order".into(),
                Value::List(
                    self.proposal_order
                        .iter()
                        .map(|id| text(&id.to_hex()))
                        .collect(),
                ),
            );
        }
        if !self.warnings.is_empty() {
            m.insert(
                "warnings".into(),
                Value::List(self.warnings.iter().map(|w| text(w)).collect()),
            );
        }
        m
    }

    pub fn from_property_map(m: &PropertyMap) -> KResult<Self> {
        const W: &str = "discovery run";
        let count = |k: &str| opt_u64(m, k, W).map(Option::unwrap_or_default);
        Ok(RunDef {
            schema_version: stored_schema_version(m, None)?,
            sources: opt_list(m, "sources", W)?
                .iter()
                .map(|v| decode_source_ref(item(v, "sources", W)?, "sources", W))
                .collect::<KResult<_>>()?,
            policies: text_list(m, "policies", W)?,
            created_at: count("created_at")?,
            proposal_count: count("proposal_count")?,
            proposal_ids: opt_list(m, "proposal_ids", W)?
                .iter()
                .map(|value| koid_of(value, "proposal_ids", W))
                .collect::<KResult<_>>()?,
            proposal_order: opt_list(m, "proposal_order", W)?
                .iter()
                .map(|value| koid_of(value, "proposal_order", W))
                .collect::<KResult<_>>()?,
            evidence_count: count("evidence_count")?,
            warnings: text_list(m, "warnings", W)?,
            extra: Extra::unknown(m, RUN_KEYS),
        })
    }
}

// ---------------------------------------------------------------------------
// The kernel's write check
// ---------------------------------------------------------------------------

/// A proposal, evidence or run record may be stored only if it decodes, its schema is at most
/// `known`, and it sits under the id its content names for its tenant. A stored record of a newer
/// schema may only be written again unchanged. Other types pass.
pub fn check_record_write(
    incoming: &KnowledgeObject,
    head: Option<&KnowledgeObject>,
    known: u32,
) -> KResult<()> {
    let koid = Some(&incoming.koid);
    if let Some(h) = head.filter(|h| is_record_type(&h.metadata.type_name)) {
        let same = h.metadata.type_name == incoming.metadata.type_name
            && h.properties == incoming.properties;
        if same {
            return Ok(());
        }
        if matches!(stored_schema_version(&h.properties, None), Ok(Some(v)) if v > known) {
            return Err(record_diagnostic("ONT-CODEC-001", koid, "schema_version"));
        }
        if h.metadata.type_name == RUN_TYPE {
            return Err(record_diagnostic("ONT-STRUCT-001", koid, "record"));
        }
    }
    let ty = incoming.metadata.type_name.as_str();
    if !is_record_type(ty) {
        return Ok(());
    }
    let malformed = |_| record_diagnostic("ONT-STRUCT-001", koid, "record");
    let tenant = incoming.metadata.tenant.as_deref();
    let props = &incoming.properties;
    let (version, id) = match ty {
        PROPOSAL_TYPE => {
            let p = ProposalDef::from_property_map(props).map_err(malformed)?;
            (p.schema_version, p.id(tenant).map_err(malformed)?)
        }
        EVIDENCE_TYPE => {
            let e = EvidenceDef::from_property_map(props).map_err(malformed)?;
            (e.schema_version, e.id(tenant).map_err(malformed)?)
        }
        _ => {
            let r = RunDef::from_property_map(props).map_err(malformed)?;
            (r.schema_version, r.id(tenant))
        }
    };
    if version.is_some_and(|v| v > known) {
        return Err(record_diagnostic("ONT-CODEC-001", koid, "schema_version"));
    }
    if id != incoming.koid {
        return Err(record_diagnostic("ONT-STRUCT-002", koid, "record"));
    }
    Ok(())
}

/// A refusal about a record, named as one.
fn record_diagnostic(code: &str, koid: Option<&KOID>, section: &str) -> KError {
    let d = Diagnostic::new(code, koid, section).expect("a code and section in the table");
    KError::InvalidObject(d.on_record().to_string())
}

/// Whether objects of this type are proposal, evidence or discovery run records.
pub fn is_record_type(ty: &str) -> bool {
    matches!(ty, PROPOSAL_TYPE | EVIDENCE_TYPE | RUN_TYPE)
}

/// Outside discovery's own write path, no write may create or change a record, turn one into
/// another type, or add, drop or change an `EVIDENCES` edge. A write that leaves an object's
/// edges as stored (a schema migration, say) is not discovery's concern. `discovery` is true only
/// on that path.
pub fn check_reserved_write(
    incoming: &KnowledgeObject,
    head: Option<&KnowledgeObject>,
    discovery: bool,
) -> KResult<()> {
    fn evidences(ko: Option<&KnowledgeObject>) -> Vec<&crate::RelationshipRef> {
        ko.map_or_else(Vec::new, |ko| {
            ko.relationships
                .iter()
                .filter(|r| r.rel_type == EVIDENCES)
                .collect()
        })
    }
    let touches = is_record_type(&incoming.metadata.type_name)
        || head.is_some_and(|h| is_record_type(&h.metadata.type_name))
        || evidences(Some(incoming)) != evidences(head);
    if touches && !discovery {
        return Err(record_diagnostic(
            "ONT-SEC-001",
            Some(&incoming.koid),
            "record",
        ));
    }
    Ok(())
}
