//! v0.3 K4 — Knowledge transactions: the seven semantic ops plus conflict
//! resolution, implemented as first-class kernel operations.
//!
//! Anti-CRUD-cosplay (reviewer H6): each op enforces its own semantics —
//! - `observe` / `assert`: evidence (and authority) are REQUIRED — an
//!   unbacked claim is rejected, not silently downgraded;
//! - `verify_knowledge`: never reduces to a status flip — requires evidence,
//!   bumps the confidence context (confirmations + last_verified), records
//!   the epistemic transition;
//! - `contradict`: registers the counter-claim AND a persisted Conflict KO
//!   (Unresolved) with per-assertion authority/evidence/timestamp/scope
//!   snapshots — the original claim's status is untouched until a decision;
//! - `supersede`: new claim + old → Superseded + SUPERSEDES edge + valid_to
//!   stamping + dependent sweep, all under one pipe lock;
//! - `merge`: property folding per strategy over ≥2 sources, wired as a
//!   first-class derivation (operation "merge");
//! - `invalidate`: target → Contradicted (where legal) + invalidation stamp +
//!   valid_to=now, then BFS-propagates the stamp through DERIVED_FROM
//!   dependents — the K4 answer to "what derived knowledge became stale".
//!
//! Composite ops preflight everything (heads, versions, transitions, ACL)
//! before the first commit, then commit sequentially under the pipe lock —
//! the same validate-then-commit transaction discipline as `transact()`.
//!
//! v0.3 K5 adds the agent-experience pair:
//! - `record_experience`: an execution outcome captured as a first-class
//!   `aikoql:experience` KO (agent_derived authority, evidence mandatory,
//!   TTL-gated valid time, confidence context);
//! - `match_experiences`: reuse-condition gating over an ACL-filtered scan,
//!   confidence-weighted ranking, expired/invalidated experiences filtered.

use super::*;
use crate::knowledge::evidence::{Evidence, EvidenceMethod};
use crate::knowledge::scope::Scope;
use std::collections::{BTreeMap, HashSet, VecDeque};

// ---------------------------------------------------------------------------
// Requests & results
// ---------------------------------------------------------------------------

/// Record a direct observation of the world. Evidence is mandatory.
pub struct ObservationRequest {
    pub context: KnowledgeContext,
    pub type_name: String,
    pub properties: PropertyMap,
    pub evidence: Vec<Evidence>,
    /// Observation instant (epoch millis). Defaults to now.
    pub valid_from: Option<u64>,
    /// Optional ACL override. Defaults to owner-only.
    pub security: Option<SecurityDescriptor>,
    pub note: Option<String>,
}

impl ObservationRequest {
    pub fn new(context: impl Into<KnowledgeContext>, type_name: impl Into<String>) -> Self {
        ObservationRequest {
            context: context.into(),
            type_name: type_name.into(),
            properties: PropertyMap::new(),
            evidence: Vec::new(),
            valid_from: None,
            security: None,
            note: None,
        }
    }
}

/// First-party trusted ingestion (ingest-dir of a reviewed local tree).
/// Evidence is mandatory. The kernel-managed extensions are DERIVED from the
/// evidence method, never taken from the caller: Ast/DocExtraction stamp
/// epistemic `extracted` + source_code/documentation authority, anything
/// else stamps `observed` + its method's authority; content_trust is stamped
/// `trusted` (the reviewed-repo path — uploads go through deploy_document,
/// which stamps untrusted); scope is Repository. This is the sanctioned
/// ingestion counterpart to `remember()`: the P0-1 guard rejects caller-set
/// epistemic state, and like the other semantic ops this op constructs it
/// itself from non-forgeable inputs.
pub struct IngestRequest {
    pub context: KnowledgeContext,
    pub type_name: String,
    pub properties: PropertyMap,
    pub evidence: Vec<Evidence>,
    /// Exact-once replay key — a re-ingest resolves to the original KO.
    pub idempotency_key: Option<String>,
    pub tags: Vec<String>,
    /// Ingestion instant (epoch millis). Defaults to now.
    pub valid_from: Option<u64>,
    /// Optional ACL override. Defaults to owner-only.
    pub security: Option<SecurityDescriptor>,
    pub note: Option<String>,
}

impl IngestRequest {
    pub fn new(context: impl Into<KnowledgeContext>, type_name: impl Into<String>) -> Self {
        IngestRequest {
            context: context.into(),
            type_name: type_name.into(),
            properties: PropertyMap::new(),
            evidence: Vec::new(),
            idempotency_key: None,
            tags: Vec::new(),
            valid_from: None,
            security: None,
            note: None,
        }
    }
}

/// Assert knowledge on explicit authority. Evidence and a valid authority are
/// mandatory.
pub struct AssertionRequest {
    pub context: KnowledgeContext,
    pub type_name: String,
    pub properties: PropertyMap,
    /// Authority level (e.g. "owner", "architect"). Required.
    pub authority: Option<String>,
    pub evidence: Vec<Evidence>,
    /// Assertion instant (epoch millis). Defaults to now.
    pub valid_from: Option<u64>,
    /// Optional ACL override. Defaults to owner-only.
    pub security: Option<SecurityDescriptor>,
    pub note: Option<String>,
}

impl AssertionRequest {
    pub fn new(context: impl Into<KnowledgeContext>, type_name: impl Into<String>) -> Self {
        AssertionRequest {
            context: context.into(),
            type_name: type_name.into(),
            properties: PropertyMap::new(),
            authority: None,
            evidence: Vec::new(),
            valid_from: None,
            security: None,
            note: None,
        }
    }
}

/// Independently verify a KO. Evidence is mandatory — `VERIFY X` must not
/// reduce to `X.status = VERIFIED`.
pub struct VerificationRequest {
    pub context: KnowledgeContext,
    pub koid: KOID,
    pub evidence: Vec<Evidence>,
    /// Optional verification confidence; never lowers the existing score.
    pub confidence: Option<f32>,
    pub note: Option<String>,
}

impl VerificationRequest {
    pub fn new(context: impl Into<KnowledgeContext>, koid: KOID) -> Self {
        VerificationRequest {
            context: context.into(),
            koid,
            evidence: Vec::new(),
            confidence: None,
            note: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VerificationResult {
    pub koid: KOID,
    pub version: u64,
    pub commit_ts: u64,
    pub status: EpistemicStatus,
    pub confirmations: u32,
    pub last_verified: Option<u64>,
}

/// Register a competing assertion against an existing claim. Creates the
/// counter-claim (CONTRADICTS edge) and a persisted Conflict KO — the
/// original claim is NOT touched until a resolution decision.
pub struct ContradictionRequest {
    pub context: KnowledgeContext,
    pub claim: KOID,
    /// Type of the counter-claim KO. Defaults to "Claim".
    pub counter_type: String,
    pub counter_props: PropertyMap,
    /// Authority level of the counter-assertion (e.g. "documentation").
    /// Defaults to the origin-derived authority for agent assertions.
    pub authority: Option<String>,
    pub evidence: Vec<Evidence>,
    pub note: Option<String>,
}

impl ContradictionRequest {
    pub fn new(context: impl Into<KnowledgeContext>, claim: KOID) -> Self {
        ContradictionRequest {
            context: context.into(),
            claim,
            counter_type: "Claim".into(),
            counter_props: PropertyMap::new(),
            authority: None,
            evidence: Vec::new(),
            note: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ContradictionResult {
    pub counter: KOID,
    pub conflict: KOID,
}

/// Replace a claim with a new generation. Preserves the old KO (history,
/// evidence, edges), transitions it to Superseded with valid_to=now, and
/// sweeps its derived dependents for staleness.
pub struct SupersedeRequest {
    pub context: KnowledgeContext,
    pub old: KOID,
    pub type_name: String,
    pub properties: PropertyMap,
    pub evidence: Vec<Evidence>,
    pub reason: Option<String>,
    pub note: Option<String>,
    /// Optional successor that already exists (e.g. asserted separately).
    /// When set, no new KO is created: the old claim is stamped Superseded +
    /// valid_to=now + SUPERSEDES → this KOID, the evidence is appended to the
    /// old claim (it backs the supersession decision), and the dependent
    /// sweep runs. The successor must exist, be readable, and be current.
    pub superseded_by: Option<KOID>,
    /// Asserted validity start of the successor (the observation/evidence
    /// instant). When set, a fresh successor's valid_from is this instant;
    /// when absent, it falls back to commit time (F7).
    pub observed_at_ms: Option<u64>,
    /// T-65 (POC-3 Stage B3-1): asserted closure instant for the
    /// predecessor's validity (the correction op's tx, corpus scale).
    /// Stored on its own extension key read only by the BETWEEN arm;
    /// the wall closure in valid_to stays untouched (AS_OF semantics).
    pub predecessor_valid_to_ms: Option<u64>,
    /// B3-3 (POC-3): end validity WITHOUT a successor. The old claim is
    /// stamped Superseded + valid_to=now with no SUPERSEDES edge, the
    /// evidence is appended to the old claim, and the dependent sweep runs —
    /// no new KO is created (the G-002 workaround shape used to leave an
    /// empty shell row). Mutually exclusive with `superseded_by` and with
    /// non-empty `properties`.
    pub retract: bool,
    /// T-57 (P3-008): per-op idempotency for ordered replay. The key is
    /// scoped by the row's own tenant (T-52) and stored only after the whole
    /// composition lands, so a replay converges instead of hitting the
    /// "already superseded" guard.
    pub idempotency_key: Option<String>,
}

impl SupersedeRequest {
    pub fn new(
        context: impl Into<KnowledgeContext>,
        old: KOID,
        type_name: impl Into<String>,
    ) -> Self {
        SupersedeRequest {
            context: context.into(),
            old,
            type_name: type_name.into(),
            properties: PropertyMap::new(),
            evidence: Vec::new(),
            reason: None,
            note: None,
            superseded_by: None,
            observed_at_ms: None,
            predecessor_valid_to_ms: None,
            retract: false,
            idempotency_key: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SupersedeResult {
    pub old: KOID,
    /// The successor generation; None for a retraction (no successor exists).
    pub new: Option<KOID>,
    /// Derived dependents stamped invalidated (stale) by the sweep.
    pub invalidated_dependents: Vec<KOID>,
    /// False when any dependent stamp failed (see `failed`, review P1-5).
    pub completed: bool,
    /// Per-dependent stamp failures: the KOID and the error it refused.
    pub failed: Vec<InvalidationFailure>,
    /// P3-008: the journal seq of this op's last commit event (the
    /// evidence-append event when one was minted, the transition otherwise).
    /// An idempotent replay returns the original value from the old row's
    /// event tail — the sweep stamps of the first apply ride on dependent
    /// rows, so replay omits them by design.
    pub journal_seq: u64,
}

/// Property-folding strategy for merge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeStrategy {
    /// Caller supplies the merged result (`properties` is required).
    Manual,
    /// Later commits win; sources folded in commit order.
    NewestWins,
    /// Stronger authority wins; sources folded weakest-first.
    AuthorityWins,
}

/// Merge ≥2 sources into one KO — a first-class derivation (operation
/// "merge") with DERIVED_FROM edges to every source.
pub struct MergeRequest {
    pub context: KnowledgeContext,
    pub type_name: String,
    pub sources: Vec<KOID>,
    /// Required for `MergeStrategy::Manual`.
    pub properties: Option<PropertyMap>,
    pub strategy: MergeStrategy,
    pub evidence: Vec<Evidence>,
    pub reason: Option<String>,
    pub note: Option<String>,
}

impl MergeRequest {
    pub fn new(
        context: impl Into<KnowledgeContext>,
        type_name: impl Into<String>,
        sources: Vec<KOID>,
    ) -> Self {
        MergeRequest {
            context: context.into(),
            type_name: type_name.into(),
            sources,
            properties: None,
            strategy: MergeStrategy::Manual,
            evidence: Vec::new(),
            reason: None,
            note: None,
        }
    }
}

/// Split a merged entity into two distinct entities (QA2-KNOW-006). The
/// original KO keeps its KOID and version lineage and becomes side A (its
/// properties/relationships minus the moved subset); side B is a new KO wired
/// as a first-class derivation of the original (operation "split").
#[derive(Clone)]
pub struct SplitRequest {
    pub context: KnowledgeContext,
    /// The merged entity to split.
    pub subject: KOID,
    /// Optimistic concurrency — must match the subject's head version.
    pub expected_version: Option<u64>,
    /// Side B's full property set (including its name). Every key must exist
    /// on the subject; the key (with B's value) leaves the subject.
    pub b_properties: PropertyMap,
    /// Caller-owned relationships that move to side B (identity match against
    /// the subject's edges). Kernel-managed lineage edges (supersedes /
    /// derived_from / contradicts) are not movable.
    pub b_relationships: Vec<RelationshipRef>,
    pub reason: String,
    /// Exact-once replay key — a replay returns the stored outcome without
    /// touching side A again.
    pub idempotency_key: Option<String>,
}

impl SplitRequest {
    pub fn new(context: impl Into<KnowledgeContext>, subject: KOID) -> Self {
        SplitRequest {
            context: context.into(),
            subject,
            expected_version: None,
            b_properties: PropertyMap::new(),
            b_relationships: vec![],
            reason: String::new(),
            idempotency_key: None,
        }
    }
}

/// Outcome of a split: the updated original (side A) and the new side B.
pub struct SplitResult {
    pub original: (KOID, u64),
    pub new_entity: (KOID, u64),
}

/// Withdraw support for a KO and everything derived from it. Evidence is
/// mandatory. The target transitions to Contradicted where legal; every
/// dependent gets the invalidation stamp + valid_to=now (stale, dropped from
/// current truth) but keeps its epistemic status — propagation is a
/// dependency effect, not a claim about the dependents themselves.
pub struct InvalidationRequest {
    pub context: KnowledgeContext,
    pub koid: KOID,
    pub evidence: Vec<Evidence>,
    pub reason: Option<String>,
    pub note: Option<String>,
}

impl InvalidationRequest {
    pub fn new(context: impl Into<KnowledgeContext>, koid: KOID) -> Self {
        InvalidationRequest {
            context: context.into(),
            koid,
            evidence: Vec::new(),
            reason: None,
            note: None,
        }
    }
}

/// One dependent stamp that refused to commit.
#[derive(Clone, Debug, PartialEq)]
pub struct InvalidationFailure {
    pub koid: KOID,
    pub error: String,
}

/// Internal outcome of `invalidate_dependents_locked`, flattened into the
/// public result structs.
struct SweepOutcome {
    stamped: Vec<KOID>,
    completed: bool,
    failed: Vec<InvalidationFailure>,
}

/// The KOIDs invalidated, in BFS order: target first, then its dependents.
#[derive(Clone, Debug, PartialEq)]
pub struct InvalidationResult {
    pub invalidated: Vec<KOID>,
    /// False when any dependent stamp failed (see `failed`, review P1-5).
    pub completed: bool,
    /// Per-dependent stamp failures: the KOID and the error it refused.
    pub failed: Vec<InvalidationFailure>,
}

/// Resolve a persisted Conflict KO. `decision` must be a resolved state and
/// `rationale` is mandatory — the kernel never silently picks a side.
pub struct ConflictResolutionRequest {
    pub context: KnowledgeContext,
    pub conflict: KOID,
    pub decision: ConflictResolution,
    pub rationale: String,
    /// Required for `ResolvedReplaced`.
    pub replacement: Option<KOID>,
    /// P2-2: epoch-millis validity partition, valid only with
    /// `ResolvedBothValid`. Claim A's interval closes at `split_at` and
    /// claim B's opens there; both stay current.
    pub split_at: Option<u64>,
}

/// What a resolution decision did to the claims.
#[derive(Clone, Debug, PartialEq)]
pub struct ConflictResolutionOutcome {
    pub conflict: KOID,
    pub decision: ConflictResolution,
    /// (koid, new epistemic status) for every claim the decision moved.
    pub effects: Vec<(KOID, EpistemicStatus)>,
    /// Derived dependents stamped invalidated by the replacement sweep
    /// (empty unless the decision was ResolvedReplaced).
    pub invalidated_dependents: Vec<KOID>,
    /// False when any dependent stamp failed (see `failed`, review P1-5).
    pub completed: bool,
    /// Per-dependent stamp failures: the KOID and the error it refused.
    pub failed: Vec<InvalidationFailure>,
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn require_evidence(ev: &[Evidence]) -> KResult<()> {
    if ev.is_empty() {
        return Err(KError::InvalidObject(
            "this knowledge operation requires at least one evidence record — an unbacked claim is rejected, not silently downgraded".into(),
        ));
    }
    Ok(())
}

fn evidence_value(ev: &[Evidence]) -> Value {
    KnowledgeObject::evidence_value(ev)
}

/// Deterministic key for one (verifier, evidence) confirmation (review
/// P2-4). Every field that distinguishes evidence participates, so two
/// records about the same artifact from different methods/locations/
/// revisions count independently.
fn confirmation_key(verifier: &str, ev: &Evidence) -> String {
    format!(
        "{verifier}|{}|{}|{}|{}",
        ev.source_artifact,
        ev.method.as_str(),
        ev.location.as_deref().unwrap_or(""),
        ev.revision.as_deref().unwrap_or("")
    )
}

/// Append evidence records to a KO's extension map, skipping entries whose
/// exact encoding is already present (review P2-3: repeated verify/supersede/
/// invalidate calls must not duplicate evidence entries). Equivalent to
/// `KnowledgeObject::add_evidence` for extension maps under construction.
fn append_evidence(extensions: &mut ExtensionMap, ev: &[Evidence]) {
    let fresh = match evidence_value(ev) {
        Value::List(list) => list,
        other => vec![other],
    };
    let mut merged: Vec<Value> = match extensions.get(KnowledgeObject::EXT_EVIDENCE) {
        Some(Value::List(list)) => list.clone(),
        _ => Vec::new(),
    };
    for f in fresh {
        if !merged.contains(&f) {
            merged.push(f);
        }
    }
    extensions.insert(KnowledgeObject::EXT_EVIDENCE.into(), Value::List(merged));
}

/// Rank of a KO's stamped authority (0 when absent/unparseable).
fn ko_authority_rank(ko: &KnowledgeObject) -> u32 {
    ko.extensions
        .get("authority")
        .and_then(|v| match v {
            Value::Text(s) => Authority::from_str(s),
            _ => None,
        })
        .map(|a| a.rank() as u32)
        .unwrap_or(0)
}

/// Per-assertion snapshot for a Conflict KO: authority/evidence/timestamp/
/// scope at contradiction time (the adversarial "3 observations ≠ 3 truths"
/// requirement — the conflict record carries what each side claimed and why).
fn assertion_snapshot(ko: &KnowledgeObject) -> Value {
    let mut m = PropertyMap::new();
    m.insert(
        "authority".into(),
        ko.extensions
            .get("authority")
            .cloned()
            .unwrap_or(Value::Null),
    );
    m.insert(
        "evidence".into(),
        ko.extensions
            .get(KnowledgeObject::EXT_EVIDENCE)
            .cloned()
            .unwrap_or(Value::Null),
    );
    m.insert("timestamp".into(), Value::Int(ko.commit_ts as i64));
    m.insert(
        "scope".into(),
        ko.extensions.get("scope").cloned().unwrap_or(Value::Null),
    );
    Value::Map(m)
}

fn snapshot_authority<'a>(conflict: &'a KnowledgeObject, side: &str) -> Option<&'a Value> {
    conflict.extensions.get("assertions").and_then(|v| match v {
        Value::Map(m) => m.get(side),
        _ => None,
    })
}

/// Rank of a snapshot's stamped authority. Review P1-4: None (not `0`) when
/// the assertion carries no authority — a missing rank must not silently
/// lose every comparison, it must force an explicit decision.
fn snapshot_authority_rank(snapshot: Option<&Value>) -> Option<u32> {
    snapshot
        .and_then(|v| match v {
            Value::Map(m) => m.get("authority"),
            _ => None,
        })
        .and_then(|a| match a {
            Value::Text(s) => Authority::from_str(s),
            _ => None,
        })
        .map(|a| a.rank() as u32)
}

/// The two claim KOIDs recorded on a Conflict KO.
fn conflict_claims(conflict: &KnowledgeObject) -> KResult<(KOID, KOID)> {
    let parse = |key: &str| {
        conflict
            .properties
            .get(key)
            .and_then(|v| match v {
                Value::Text(s) => KOID::from_hex(s).ok(),
                _ => None,
            })
            .ok_or_else(|| KError::InvalidObject(format!("conflict KO missing {}", key)))
    };
    Ok((parse("claim_a")?, parse("claim_b")?))
}

impl Kernel {
    // ---- observe ---------------------------------------------------------

    /// Record a direct observation. Evidence is mandatory; the KO is stamped
    /// epistemic Observed (regardless of the calling subject) and anchored at
    /// the observation instant.
    pub fn observe(&self, req: ObservationRequest) -> KResult<Remembered> {
        self.refuse_hidden_writes(
            &req.context.subject,
            req.context.tenant.as_deref(),
            &req.type_name,
            &req.properties,
        )?;
        require_evidence(&req.evidence)?;
        let at = self.clock_now();
        let mut extensions = ExtensionMap::new();
        extensions.insert(
            KnowledgeObject::EXT_EPISTEMIC_STATUS.into(),
            Value::Text("observed".into()),
        );
        extensions.insert(
            KnowledgeObject::EXT_EVIDENCE.into(),
            evidence_value(&req.evidence),
        );
        extensions.insert(
            KnowledgeObject::EXT_VALID_FROM.into(),
            Value::Int(req.valid_from.unwrap_or(at) as i64),
        );
        let rr = RememberRequest {
            context: req.context.clone(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: None,
            metadata: Metadata {
                type_name: req.type_name,
                tenant: req.context.tenant.clone(),
                schema_version: 1,
                tags: vec![],
            },
            properties: req.properties,
            semantic: None,
            relationships: vec![],
            security: req.security,
            extensions,
            origin: Origin::System,
            note: req.note,
            referential_policy: ReferentialPolicy::default(),
        };
        self.remember_trusted(rr)
    }

    /// Trusted first-party ingestion (ingest-dir): stamps the kernel-managed
    /// extensions from the evidence method, exactly as documented on
    /// [`IngestRequest`]. External callers keep going through the guarded
    /// `remember()` — only this op and the other semantic ops may write
    /// epistemic state, and this op derives it, it never accepts it.
    pub fn ingest_observation(&self, req: IngestRequest) -> KResult<Remembered> {
        self.refuse_hidden_writes(
            &req.context.subject,
            req.context.tenant.as_deref(),
            &req.type_name,
            &req.properties,
        )?;
        require_evidence(&req.evidence)?;
        let at = self.clock_now();
        // require_evidence guarantees non-empty.
        let method = req.evidence[0].method;
        let (status, authority) = match method {
            EvidenceMethod::AstExtraction | EvidenceMethod::DocExtraction => (
                EpistemicStatus::Extracted,
                Authority::for_evidence_method(method),
            ),
            _ => (
                EpistemicStatus::Observed,
                Authority::for_evidence_method(method),
            ),
        };
        let mut extensions = ExtensionMap::new();
        extensions.insert(
            KnowledgeObject::EXT_EPISTEMIC_STATUS.into(),
            Value::Text(status.as_str().into()),
        );
        extensions.insert(
            KnowledgeObject::EXT_EVIDENCE.into(),
            evidence_value(&req.evidence),
        );
        extensions.insert("authority".into(), Value::Text(authority.as_str().into()));
        extensions.insert(
            "scope".into(),
            Value::Text(Scope::Repository.as_str().into()),
        );
        extensions.insert(
            KnowledgeObject::EXT_CONTENT_TRUST.into(),
            Value::Text(ContentTrust::Trusted.as_str().into()),
        );
        extensions.insert(
            KnowledgeObject::EXT_VALID_FROM.into(),
            Value::Int(req.valid_from.unwrap_or(at) as i64),
        );
        let rr = RememberRequest {
            context: req.context.clone(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: req.idempotency_key,
            metadata: Metadata {
                type_name: req.type_name,
                tenant: req.context.tenant.clone(),
                schema_version: 1,
                tags: req.tags,
            },
            properties: req.properties,
            semantic: None,
            relationships: vec![],
            security: req.security,
            extensions,
            origin: Origin::System,
            note: req.note,
            referential_policy: ReferentialPolicy::Permissive,
        };
        self.remember_trusted(rr)
    }

    // ---- assert ----------------------------------------------------------

    /// Assert knowledge on explicit authority. Evidence AND a valid authority
    /// level are mandatory — an assertion without them is a bare claim.
    pub fn assert_knowledge(&self, req: AssertionRequest) -> KResult<Remembered> {
        self.refuse_hidden_writes(
            &req.context.subject,
            req.context.tenant.as_deref(),
            &req.type_name,
            &req.properties,
        )?;
        require_evidence(&req.evidence)?;
        let authority = req
            .authority
            .as_deref()
            .and_then(Authority::from_str)
            .ok_or_else(|| {
                KError::InvalidObject("assert requires a valid authority level".into())
            })?;
        let at = self.clock_now();
        let mut extensions = ExtensionMap::new();
        extensions.insert(
            KnowledgeObject::EXT_EPISTEMIC_STATUS.into(),
            Value::Text("asserted".into()),
        );
        extensions.insert("authority".into(), Value::Text(authority.as_str().into()));
        extensions.insert(
            KnowledgeObject::EXT_EVIDENCE.into(),
            evidence_value(&req.evidence),
        );
        extensions.insert(
            KnowledgeObject::EXT_VALID_FROM.into(),
            Value::Int(req.valid_from.unwrap_or(at) as i64),
        );
        let rr = RememberRequest {
            context: req.context.clone(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: None,
            metadata: Metadata {
                type_name: req.type_name,
                tenant: req.context.tenant.clone(),
                schema_version: 1,
                tags: vec![],
            },
            properties: req.properties,
            semantic: None,
            relationships: vec![],
            security: req.security,
            extensions,
            origin: Origin::Agent(req.context.subject.name.clone()),
            note: req.note,
            referential_policy: ReferentialPolicy::default(),
        };
        self.remember_trusted(rr)
    }

    // ---- verify ----------------------------------------------------------

    /// Independently verify a KO. Not a status flip: evidence is mandatory,
    /// the confidence context is bumped (confirmations + last_verified, score
    /// never lowered), and the epistemic transition is recorded. Verifying an
    /// already-Verified KO is a confirmation bump, not a no-op.
    pub fn verify_knowledge(&self, req: VerificationRequest) -> KResult<VerificationResult> {
        require_evidence(&req.evidence)?;
        let ctx = req.context.clone();
        let mut pipe = self.pipe.lock().unwrap();
        let head = self
            .head_object(&req.koid)?
            .ok_or(KError::NotFound(req.koid))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &head, Action::Write)?;
        memory_evidence::check_memory_head(&head)?;
        let cur_status = head.epistemic_status();
        let transitioning = cur_status != EpistemicStatus::Verified;
        if transitioning && !cur_status.can_transition(EpistemicStatus::Verified) {
            return Err(KError::InvalidEpistemic {
                from: cur_status,
                to: EpistemicStatus::Verified,
            });
        }
        let at = self.clock_now();
        let existing = head.confidence_context().unwrap_or_default();
        // Review P2-4: independent confirmations — each distinct
        // (verifier, evidence) key counts once; re-verifying with the same
        // evidence bumps the score but not the count.
        let verifier = ctx.subject.name.clone();
        let mut keys = existing.verification_keys;
        let mut added = 0u32;
        for ev in &req.evidence {
            let key = confirmation_key(&verifier, ev);
            if !keys.contains(&key) {
                keys.push(key);
                added += 1;
            }
        }
        let new_conf = ConfidenceContext {
            verification_keys: keys,
            ..ConfidenceContext::new(
                req.confidence.unwrap_or(existing.score).max(existing.score),
                existing.confirmations + added,
                Some(at),
            )?
        };
        let reason = req.note.clone();
        let mut version = head.version;
        let mut commit_ts = 0;
        if transitioning {
            let changed = self.transition_epistemic_locked(
                &mut pipe,
                &ctx,
                &req.koid,
                EpistemicStatus::Verified,
                Origin::Agent(ctx.subject.name.clone()),
                None,
                Some(head.version),
                reason.clone(),
                None,
            )?;
            version = changed.version;
            commit_ts = changed.commit_ts;
        }
        // Rebuild extensions from the POST-transition head so the update never
        // writes the pre-transition status back (carry-forward only fills
        // missing keys — a present-but-stale value would win).
        let new_head = self
            .head_object(&req.koid)?
            .ok_or(KError::NotFound(req.koid))?;
        let mut extensions = new_head.extensions.clone();
        extensions.insert(
            KnowledgeObject::EXT_CONFIDENCE.into(),
            confidence_to_value(&new_conf),
        );
        append_evidence(&mut extensions, &req.evidence);
        // P2-5: link the verification to its journal event. The final
        // remember below will commit with seq journal_head+1 — valid because
        // commits are single-writer and this op holds `pipe`.
        // ponytail: single-writer journal assumption; if commits ever fan
        // out, take the seq from remember_locked's result instead.
        let verify_seq = self.journal_head()?.0 + 1;
        extensions.insert(
            KnowledgeObject::EXT_VERIFIED_EVENT.into(),
            Value::Int(verify_seq as i64),
        );
        let rr = RememberRequest {
            context: ctx.clone(),
            koid: Some(req.koid),
            expected_version: Some(new_head.version),
            idempotency_key: None,
            metadata: new_head.metadata.clone(),
            properties: new_head.properties.clone(),
            semantic: None,
            relationships: new_head.relationships.clone(),
            security: None,
            extensions,
            origin: Origin::Agent(ctx.subject.name.clone()),
            note: reason,
            referential_policy: ReferentialPolicy::default(),
        };
        let rem = self.remember_locked(&mut pipe, &rr)?;
        Ok(VerificationResult {
            koid: req.koid,
            version: rem.version.max(version),
            commit_ts: rem.commit_ts.max(commit_ts),
            status: EpistemicStatus::Verified,
            confirmations: new_conf.confirmations,
            last_verified: new_conf.last_verified,
        })
    }

    // ---- contradict ------------------------------------------------------

    /// Register a competing assertion. Creates the counter-claim with a
    /// CONTRADICTS edge and a persisted Conflict KO (type `aikoql:conflict`,
    /// resolution `unresolved`) carrying per-assertion authority/evidence/
    /// timestamp/scope snapshots. The original claim's status is untouched —
    /// the conflict is symmetric until a decision.
    pub fn contradict(&self, req: ContradictionRequest) -> KResult<ContradictionResult> {
        self.refuse_hidden_writes(
            &req.context.subject,
            req.context.tenant.as_deref(),
            &req.counter_type,
            &req.counter_props,
        )?;
        require_evidence(&req.evidence)?;
        let ctx = req.context.clone();
        let mut pipe = self.pipe.lock().unwrap();
        let claim = self
            .head_object(&req.claim)?
            .ok_or(KError::NotFound(req.claim))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &claim, Action::Read)?;
        if is_recorded_source_type(&claim.metadata.type_name)
            || reserved_memory_type(&claim.metadata.type_name)
        {
            return Err(KError::InvalidObject(
                "recorded source schemas cannot be contradiction claims".into(),
            ));
        }
        if claim.properties == req.counter_props {
            return Err(KError::InvalidObject(
                "counter-claim must differ from the contradicted claim".into(),
            ));
        }
        if claim.invalidation().is_some() || claim.valid_to().is_some() {
            return Err(KError::InvalidObject(
                "cannot contradict non-current knowledge".into(),
            ));
        }
        let at = self.clock_now();
        // 1. Counter-claim: asserted, evidenced, CONTRADICTS edge to the claim.
        let mut counter_ext = ExtensionMap::new();
        counter_ext.insert(
            KnowledgeObject::EXT_EPISTEMIC_STATUS.into(),
            Value::Text("asserted".into()),
        );
        // Review P1-3: the counter-claim is ALWAYS authority-stamped. An
        // explicit level is validated; absent it the origin-derived default
        // (agent_derived for an agent actor) is recorded — a contradiction
        // never enters authority resolution with a missing rank.
        let authority = match &req.authority {
            Some(a) => {
                Authority::from_str(a).ok_or_else(|| {
                    KError::InvalidObject("contradict requires a valid authority level".into())
                })?;
                a.clone()
            }
            None => Authority::for_origin(&Origin::Agent(ctx.subject.name.clone()))
                .as_str()
                .into(),
        };
        counter_ext.insert("authority".into(), Value::Text(authority));
        counter_ext.insert(
            KnowledgeObject::EXT_EVIDENCE.into(),
            evidence_value(&req.evidence),
        );
        counter_ext.insert(
            KnowledgeObject::EXT_VALID_FROM.into(),
            Value::Int(at as i64),
        );
        let counter = self.remember_locked(
            &mut pipe,
            &RememberRequest {
                context: ctx.clone(),
                koid: None,
                expected_version: Some(0),
                idempotency_key: None,
                metadata: Metadata {
                    type_name: req.counter_type,
                    tenant: ctx.tenant.clone(),
                    schema_version: 1,
                    tags: vec![],
                },
                properties: req.counter_props,
                semantic: None,
                relationships: vec![RelationshipRef {
                    rel_type: CONTRADICTS.into(),
                    target: req.claim,
                    direction: Direction::Outbound,
                }],
                security: None,
                extensions: counter_ext,
                origin: Origin::Agent(ctx.subject.name.clone()),
                note: req.note.clone(),
                referential_policy: ReferentialPolicy::default(),
            },
        )?;
        // 2. Conflict KO: the persisted record of the contradiction.
        let counter_ko = self
            .head_object(&counter.koid)?
            .ok_or(KError::NotFound(counter.koid))?;
        let mut props = PropertyMap::new();
        props.insert(
            "description".into(),
            Value::Text(format!(
                "Contradictory claims: {} vs {}",
                req.claim.to_hex(),
                counter.koid.to_hex()
            )),
        );
        props.insert("claim_a".into(), Value::Text(req.claim.to_hex()));
        props.insert("claim_b".into(), Value::Text(counter.koid.to_hex()));
        let mut assertions = PropertyMap::new();
        assertions.insert("a".into(), assertion_snapshot(&claim));
        assertions.insert("b".into(), assertion_snapshot(&counter_ko));
        let mut conflict_ext = ExtensionMap::new();
        conflict_ext.insert("resolution".into(), Value::Text("unresolved".into()));
        conflict_ext.insert("assertions".into(), Value::Map(assertions));
        let conflict = self.remember_locked(
            &mut pipe,
            &RememberRequest {
                context: ctx.clone(),
                koid: None,
                expected_version: Some(0),
                idempotency_key: None,
                metadata: Metadata {
                    type_name: "aikoql:conflict".into(),
                    tenant: ctx.tenant.clone(),
                    schema_version: 1,
                    tags: vec![],
                },
                properties: props,
                semantic: None,
                relationships: vec![],
                security: None,
                extensions: conflict_ext,
                origin: Origin::System,
                note: req.note,
                referential_policy: ReferentialPolicy::default(),
            },
        )?;
        Ok(ContradictionResult {
            counter: counter.koid,
            conflict: conflict.koid,
        })
    }

    // ---- supersede -------------------------------------------------------

    /// Replace a claim with a new generation, preserving the old. Composes
    /// new-claim (or validation of the named successor) + supersession
    /// transition + dependent sweep under one lock.
    pub fn supersede(&self, req: SupersedeRequest) -> KResult<SupersedeResult> {
        self.refuse_hidden_writes(
            &req.context.subject,
            req.context.tenant.as_deref(),
            &req.type_name,
            &req.properties,
        )?;
        require_evidence(&req.evidence)?;
        // B3-3: retraction is its own shape — it can neither name a successor
        // nor carry the properties a fresh successor would need (dropping
        // them silently is how the shell-row bug class starts).
        if req.retract && req.superseded_by.is_some() {
            return Err(KError::InvalidObject(
                "retract cannot name a successor".into(),
            ));
        }
        if req.retract && !req.properties.is_empty() {
            return Err(KError::InvalidObject(
                "retract takes no successor properties".into(),
            ));
        }
        let ctx = req.context.clone();
        let mut pipe = self.pipe.lock().unwrap();
        // T-47: pin one HLC instant for the whole composition — the
        // successor's Created event and the predecessor's Superseded
        // transition share a commit time, so no AS_OF slice can show both
        // generations of the same link (device-eval residual 1).
        pipe.pair_pin = Some(self.snapshot_now());
        let result = self.supersede_composition(&ctx, &req, &mut pipe);
        pipe.pair_pin = None;
        let mut result = result?;
        // superseded_by / retract paths: the evidence backs the supersession
        // decision itself — append it to the old claim so it is never
        // silently dropped (review P0-1: evidence cannot disappear on a
        // semantic op). Runs OUTSIDE the pinned instant: a second version of
        // the old KO at the pair's commit_ts would collide with the
        // transition under MVCC.
        if req.superseded_by.is_some() || req.retract {
            let reason = req.reason.clone().unwrap_or_else(|| match result.new {
                Some(s) => format!("superseded by {}", s.to_hex()),
                None => "retracted".into(),
            });
            let new_head = self
                .head_object(&req.old)?
                .ok_or(KError::NotFound(req.old))?;
            let mut extensions = new_head.extensions.clone();
            append_evidence(&mut extensions, &req.evidence);
            let rr = RememberRequest {
                context: ctx.clone(),
                koid: Some(req.old),
                expected_version: Some(new_head.version),
                idempotency_key: None,
                metadata: new_head.metadata.clone(),
                properties: new_head.properties.clone(),
                semantic: None,
                relationships: new_head.relationships.clone(),
                security: None,
                extensions: extensions.clone(),
                origin: Origin::System,
                note: Some(reason),
                referential_policy: ReferentialPolicy::default(),
            };
            // P3-008: the evidence append is content-deduped, so when the
            // merged extensions already equal the head's (a re-sent retract
            // or superseded_by op) minting a version would churn the journal
            // for nothing — skip the remember, and keep the replay's
            // original journal_seq.
            if extensions != new_head.extensions {
                self.remember_locked(&mut pipe, &rr)?;
                result.journal_seq = pipe.seq;
            }
        }
        // T-57 (P3-008): the idempotency row doubles as the completion
        // marker — written only after the whole composition (transition +
        // sweep + evidence) landed, so a crash mid-supersede degrades to
        // today's "already superseded" refusal rather than replaying a
        // half-done outcome.
        if let Some(key) = &req.idempotency_key {
            let old = self
                .head_object(&req.old)?
                .ok_or(KError::NotFound(req.old))?;
            let scoped = idem_scope(old.metadata.tenant.as_deref(), key);
            let (cell, v) = match result.new {
                Some(n) => (n, 1u64),
                None => (result.old, 0u64),
            };
            let mut batch = WriteBatch::new();
            self.repo.put_idem(
                &mut batch,
                &scoped,
                &cell,
                v,
                self.clock_now(),
                crate::storage::repository::IDEM_KIND_SUPERSEDE,
                None,
                None,
            );
            self.repo.write_batch(&batch)?;
        }
        Ok(result)
    }

    /// supersede() with the atomic-pair pin armed and the pipe lock held:
    /// fresh-successor creation (or named-successor validation) +
    /// supersession transition + dependent sweep, all at one commit instant.
    fn supersede_composition(
        &self,
        ctx: &KnowledgeContext,
        req: &SupersedeRequest,
        pipe: &mut Pipeline,
    ) -> KResult<SupersedeResult> {
        let old = self
            .head_object(&req.old)?
            .ok_or(KError::NotFound(req.old))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &old, Action::Write)?;
        // The successor is committed before the old head transitions. Refuse protected
        // source records here so a rejected transition cannot leave a new claim behind.
        if is_recorded_source_type(&old.metadata.type_name)
            || reserved_memory_type(&old.metadata.type_name)
        {
            return Err(KError::InvalidObject(
                "recorded source schemas require the connector writer".into(),
            ));
        }
        // before the transition: a refusal after it would leave the supersession half applied
        crate::knowledge::ontology::refuse_newer_ontology(&old, self.known_ontology_schema())?;
        // T-57 (P3-008): an idempotent replay converges instead of tripping
        // the "already superseded" guard. The key is scoped by the row's own
        // tenant — the tenant the write carried (T-52/T-50). The stored cell
        // discriminates by version: 0 = retraction (cell is the old KOID),
        // >=1 = successor (cell is the new KOID); `old` is the caller's own
        // argument on replay, so the outcome reconstructs without a graph
        // walk. Sweep details are omitted on replay — the sweep ran at the
        // first apply.
        if let Some(key) = &req.idempotency_key {
            let scoped = idem_scope(old.metadata.tenant.as_deref(), key);
            if let Some((cell, v, _ts, kind)) = self.repo.get_idem_tagged(&scoped)? {
                // T-70 (POC-4): a key held by a different op kind is a
                // caller bug — replaying the foreign cell would return it
                // as this op's successor and the batch would append it as
                // the next $N handle, desyncing every later reference.
                // Legacy rows without a tag replay as they always did.
                if kind.is_some_and(|k| k != crate::storage::repository::IDEM_KIND_SUPERSEDE) {
                    return Err(KError::IdempotencyConflict(format!(
                        "supersede reuses idempotency key '{}' already held by {}",
                        key,
                        crate::storage::repository::idem_kind_name(kind)
                    )));
                }
                let new = (v != 0).then_some(cell);
                return Ok(SupersedeResult {
                    old: req.old,
                    new,
                    invalidated_dependents: vec![],
                    completed: true,
                    failed: vec![],
                    // P3-008: replay converges on the ORIGINAL seq — the old
                    // row's last event ref is this op's terminal event (its
                    // evidence-append mint).
                    journal_seq: old.event_refs.last().map(|r| r.seq).unwrap_or(pipe.seq),
                });
            }
        }
        if old.epistemic_status() == EpistemicStatus::Superseded {
            return Err(KError::InvalidObject(
                "already superseded — supersede the successor instead".into(),
            ));
        }
        // Successor: an existing KO named by the caller (superseded_by), a
        // fresh generation created right here, or None — B3-3 retraction
        // ends validity without creating any KO (the old G-002 workaround
        // shape left an empty shell row behind).
        let successor: Option<KOID> = match req.superseded_by {
            Some(s) => {
                self.validate_successor(ctx, s)?;
                Some(s)
            }
            None if req.retract => None,
            None => {
                let at = self.clock_now();
                let mut ext = ExtensionMap::new();
                ext.insert(
                    KnowledgeObject::EXT_EPISTEMIC_STATUS.into(),
                    Value::Text("asserted".into()),
                );
                ext.insert(
                    KnowledgeObject::EXT_EVIDENCE.into(),
                    evidence_value(&req.evidence),
                );
                ext.insert(
                    KnowledgeObject::EXT_VALID_FROM.into(),
                    // F7: the successor asserts validity from the observed
                    // instant when the caller provides one — commit time is
                    // only the fallback.
                    Value::Int(req.observed_at_ms.unwrap_or(at) as i64),
                );
                // F11: the generation replaces the claim, so it must be
                // visible wherever the claim was. Inherit scope/authority —
                // the Origin::Agent defaults (session / agent_derived) would
                // hide the successor from every cross-session consumer of
                // the superseded link.
                for key in ["scope", "authority"] {
                    if let Some(v) = old.extensions.get(key) {
                        ext.insert(key.into(), v.clone());
                    }
                }
                self.remember_locked(
                    pipe,
                    &RememberRequest {
                        context: ctx.clone(),
                        koid: None,
                        expected_version: Some(0),
                        idempotency_key: None,
                        metadata: Metadata {
                            type_name: req.type_name.clone(),
                            // B3-4 (POC-3): the generation replaces the
                            // claim, so it must stay inside the claim's
                            // tenant. An untenanted successor is shared
                            // (ACL R9) and escapes the row's confinement.
                            tenant: old.metadata.tenant.clone().or_else(|| ctx.tenant.clone()),
                            schema_version: 1,
                            tags: vec![],
                        },
                        properties: req.properties.clone(),
                        semantic: None,
                        relationships: vec![],
                        security: None,
                        extensions: ext,
                        origin: Origin::Agent(ctx.subject.name.clone()),
                        note: req.note.clone(),
                        referential_policy: ReferentialPolicy::default(),
                    },
                )?
                .koid
                .into()
            }
        };
        let reason = req.reason.clone().unwrap_or_else(|| match successor {
            Some(s) => format!("superseded by {}", s.to_hex()),
            None => "retracted".into(),
        });
        self.transition_epistemic_locked(
            pipe,
            ctx,
            &req.old,
            EpistemicStatus::Superseded,
            Origin::Agent(ctx.subject.name.clone()),
            successor,
            Some(old.version),
            Some(reason),
            req.predecessor_valid_to_ms,
        )?;
        let roots = self.outbound_edges(&req.old, Some(DERIVED_FROM))?;
        let sweep = self.invalidate_dependents_locked(
            pipe,
            ctx,
            roots,
            &format!("premise {} was superseded", req.old.to_hex()),
        )?;
        Ok(SupersedeResult {
            old: req.old,
            new: successor,
            invalidated_dependents: sweep.stamped,
            completed: sweep.completed,
            failed: sweep.failed,
            journal_seq: pipe.seq,
        })
    }

    // ---- merge -----------------------------------------------------------

    /// Merge ≥2 sources into one KO, folded per strategy, wired as a
    /// first-class derivation (operation "merge").
    pub fn merge(&self, req: MergeRequest) -> KResult<Remembered> {
        if let Some(props) = &req.properties {
            self.refuse_hidden_writes(
                &req.context.subject,
                req.context.tenant.as_deref(),
                &req.type_name,
                props,
            )?;
        }
        if req.sources.len() < 2 {
            return Err(KError::InvalidObject(
                "merge requires at least two sources".into(),
            ));
        }
        let ctx = req.context.clone();
        // Preflight: every source exists and is readable, and none is an ontology newer than
        // this kernel writes (refused here, before the first of the merge's several writes).
        for s in &req.sources {
            let ko = self.head_object(s)?.ok_or(KError::NotFound(*s))?;
            self.auth
                .read()
                .unwrap()
                .authorize(&ctx.subject, &ko, Action::Read)?;
            crate::knowledge::ontology::refuse_newer_ontology(&ko, self.known_ontology_schema())?;
        }
        let props = match req.strategy {
            MergeStrategy::Manual => req.properties.clone().ok_or_else(|| {
                KError::InvalidObject("Manual merge requires caller-provided properties".into())
            })?,
            MergeStrategy::NewestWins | MergeStrategy::AuthorityWins => {
                let mut heads = Vec::with_capacity(req.sources.len());
                for s in &req.sources {
                    heads.push((*s, self.head_object(s)?.ok_or(KError::NotFound(*s))?));
                }
                match req.strategy {
                    MergeStrategy::NewestWins => heads.sort_by_key(|(_, ko)| ko.commit_ts),
                    // weakest first so the strongest authority last-writes.
                    _ => heads.sort_by_key(|(_, ko)| ko_authority_rank(ko)),
                }
                let mut merged = PropertyMap::new();
                for (_, ko) in heads {
                    for (k, v) in &ko.properties {
                        merged.insert(k.clone(), v.clone());
                    }
                }
                merged
            }
        };
        let mut dr = DeriveRequest::new(ctx.clone(), req.type_name.clone());
        dr.properties = props;
        dr.sources = req.sources;
        dr.operation = "merge".into();
        dr.actor = ctx.subject.name.clone();
        dr.reason = req.reason;
        dr.evidence = req.evidence;
        self.derive(dr)
    }

    // ---- split ------------------------------------------------------------

    /// Split a merged entity into two (QA2-KNOW-006). The original keeps its
    /// KOID/version lineage as side A; side B is a new KO wired as a
    /// first-class derivation of the original, inheriting the full evidence
    /// trail (there is no safe evidence partition — both sides are backed by
    /// the same sources). Unrelated relationships and provenance stay on side
    /// A; the moved subset follows side B. One pipe-lock section: validate,
    /// create B, update A.
    pub fn split(&self, req: SplitRequest) -> KResult<SplitResult> {
        if req.reason.trim().is_empty() {
            return Err(KError::InvalidObject("split requires a reason".into()));
        }
        let ctx = req.context.clone();
        // Exact-once replay: the idempotency key is stored by side B's create.
        if let Some(key) = &req.idempotency_key {
            if let Some((b_koid, b_version, _, kind, request, a_version)) = self
                .repo
                .get_idem_request(&idem_scope(ctx.tenant.as_deref(), key))?
            {
                // T-70 (POC-4): same cross-kind guard — split's row is
                // stored by side B's remember, so any other kind is foreign.
                if kind.is_some_and(|k| k != crate::storage::repository::IDEM_KIND_REMEMBER) {
                    return Err(KError::IdempotencyConflict(format!(
                        "split reuses idempotency key '{}' already held by {}",
                        key,
                        crate::storage::repository::idem_kind_name(kind)
                    )));
                }
                // the replay answers only a caller who may still write the entity, with one
                // conflict that names no object otherwise
                let head = self.head_object(&req.subject)?;
                let may_write = head.as_ref().is_some_and(|h| {
                    self.auth
                        .read()
                        .unwrap()
                        .authorize(&ctx.subject, h, Action::Write)
                        .is_ok()
                });
                let Some(head) = head.filter(|_| may_write) else {
                    return Err(KError::IdempotencyConflict(format!(
                        "split reuses idempotency key '{key}' for a different request"
                    )));
                };
                // the same request the create stored: its b_request rebuilt here (the fingerprint
                // covers the caller, tenant, type, tags and target — a call the caller never made
                // is one conflict, never the stored outcome)
                let b_req = RememberRequest {
                    context: ctx.clone(),
                    koid: None,
                    expected_version: Some(0),
                    idempotency_key: req.idempotency_key.clone(),
                    metadata: Metadata {
                        type_name: head.metadata.type_name.clone(),
                        tenant: ctx.tenant.clone(),
                        schema_version: 1,
                        tags: vec![],
                    },
                    properties: req.b_properties.clone(),
                    semantic: None,
                    relationships: Vec::new(),
                    security: None,
                    extensions: ExtensionMap::new(),
                    origin: Origin::Reason,
                    note: Some(req.reason.clone()),
                    referential_policy: ReferentialPolicy::default(),
                };
                if request.is_some_and(|r| r != idem_fingerprint(&b_req, false)) {
                    return Err(KError::IdempotencyConflict(format!(
                        "split reuses idempotency key '{key}' for a different request"
                    )));
                }
                // the stored side B is a derivation of the named subject: a key replayed against
                // another subject is a different request (a plain remember row has no such edge)
                let bound = self
                    .inbound_edges(&b_koid, Some(DERIVED_FROM))?
                    .into_iter()
                    .any(|(_, s)| s == req.subject);
                if !bound {
                    return Err(KError::IdempotencyConflict(format!(
                        "split reuses idempotency key '{key}' for a different request"
                    )));
                }
                return Ok(SplitResult {
                    // rows without the tail predate it and replay with the live head
                    original: (req.subject, a_version.unwrap_or(head.version)),
                    new_entity: (b_koid, b_version),
                });
            }
        }
        let mut pipe = self.pipe.lock().unwrap();
        let head = self
            .head_object(&req.subject)?
            .ok_or(KError::NotFound(req.subject))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &head, Action::Write)?;
        self.refuse_hidden_names(
            &ctx.subject,
            head.metadata.tenant.as_deref(),
            &head.metadata.type_name,
            req.b_properties
                .keys()
                .map(String::as_str)
                .chain(req.b_relationships.iter().map(|r| r.rel_type.as_str())),
        )?;
        if head.invalidation().is_some() {
            return Err(KError::InvalidObject(
                "cannot split an invalidated entity".into(),
            ));
        }
        if let Some(ev) = req.expected_version {
            if head.version != ev {
                return Err(self.stale(&ctx.subject, Some(&head), req.subject, ev, head.version));
            }
        }
        if req.b_properties.is_empty() && req.b_relationships.is_empty() {
            return Err(KError::InvalidObject(
                "split requires at least one moved property or relationship".into(),
            ));
        }
        for key in req.b_properties.keys() {
            if !head.properties.contains_key(key) {
                return Err(KError::InvalidObject(format!(
                    "split cannot move property '{key}' — not on the subject"
                )));
            }
        }
        let lineage: [&str; 3] = [SUPERSEDES, DERIVED_FROM, CONTRADICTS];
        for r in &req.b_relationships {
            if lineage.contains(&r.rel_type.as_str()) {
                return Err(KError::InvalidObject(format!(
                    "split cannot move kernel-managed edge '{}'",
                    r.rel_type
                )));
            }
        }
        // Every moved edge must exist on the subject (multiset containment).
        {
            let mut remaining: Vec<&RelationshipRef> = head.relationships.iter().collect();
            for r in &req.b_relationships {
                let pos = remaining.iter().position(|x| *x == r).ok_or_else(|| {
                    KError::InvalidObject(format!(
                        "split cannot move relationship '{}-{}' — not on the subject",
                        r.rel_type, r.target
                    ))
                })?;
                remaining.remove(pos);
            }
        }

        // Side B: a new KO wired as a derivation of the original.
        let mut b_rels = req.b_relationships.clone();
        b_rels.push(RelationshipRef {
            rel_type: DERIVED_FROM.into(),
            target: req.subject,
            direction: Direction::Inbound,
        });
        let at = self.clock_now();
        let derivation = Derivation {
            operation: "split".into(),
            actor: ctx.subject.name.clone(),
            model: None,
            timestamp: at,
            sources: vec![req.subject],
            reason: Some(req.reason.clone()),
        };
        let mut b_ext = ExtensionMap::new();
        b_ext.insert(
            KnowledgeObject::EXT_DERIVATION.into(),
            derivation_to_value(&derivation),
        );
        if let Some(c) = head.confidence_context() {
            b_ext.insert(
                KnowledgeObject::EXT_CONFIDENCE.into(),
                confidence_to_value(&c),
            );
        }
        b_ext.insert(
            KnowledgeObject::EXT_EVIDENCE.into(),
            KnowledgeObject::evidence_value(&head.evidence()),
        );
        let b_req = RememberRequest {
            context: ctx.clone(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: req.idempotency_key.clone(),
            metadata: Metadata {
                type_name: head.metadata.type_name.clone(),
                tenant: ctx.tenant.clone(),
                schema_version: 1,
                tags: vec![],
            },
            properties: req.b_properties.clone(),
            semantic: None,
            relationships: b_rels,
            security: None,
            extensions: b_ext,
            origin: Origin::Reason,
            note: Some(req.reason.clone()),
            referential_policy: ReferentialPolicy::default(),
        };
        let b = self.remember_locked(&mut pipe, &b_req)?;

        // Side A: the original, restated without the moved subset. Extensions
        // are restated wholesale (the evidence trail must stay intact), and
        // the OCC check above is re-asserted by expected_version.
        let mut a_props = head.properties.clone();
        for key in req.b_properties.keys() {
            a_props.remove(key);
        }
        let mut removed: Vec<RelationshipRef> = req.b_relationships.clone();
        let a_rels: Vec<RelationshipRef> = head
            .relationships
            .iter()
            .filter(|r| {
                if let Some(pos) = removed.iter().position(|x| x == *r) {
                    removed.remove(pos);
                    false
                } else {
                    true
                }
            })
            .cloned()
            .collect();
        let a_req = RememberRequest {
            context: ctx.clone(),
            koid: Some(req.subject),
            expected_version: Some(head.version),
            idempotency_key: None,
            metadata: head.metadata.clone(),
            properties: a_props,
            semantic: None,
            relationships: a_rels,
            security: None,
            extensions: head.extensions.clone(),
            origin: Origin::Reason,
            note: Some(req.reason.clone()),
            referential_policy: ReferentialPolicy::default(),
        };
        let a = self.remember_locked(&mut pipe, &a_req)?;

        // the replay answers the stored outcome: append the subject's version at split time (a
        // lenient tail — a crash before this write leaves a row the replay answers with the live
        // head, as the rows before the tail did)
        if let Some(key) = &req.idempotency_key {
            let mut batch = WriteBatch::new();
            self.repo.put_idem(
                &mut batch,
                &idem_scope(ctx.tenant.as_deref(), key),
                &b.koid,
                b.version,
                b.commit_ts,
                crate::storage::repository::IDEM_KIND_REMEMBER,
                Some(&idem_fingerprint(&b_req, false)),
                Some(a.version),
            );
            self.repo.write_batch(&batch)?;
        }

        Ok(SplitResult {
            original: (req.subject, a.version),
            new_entity: (b.koid, b.version),
        })
    }

    // ---- invalidate ------------------------------------------------------

    /// Withdraw support for a KO and everything derived from it. The target
    /// transitions to Contradicted where legal and is stamped + valid_to=now;
    /// dependents are stamped the same way (BFS over DERIVED_FROM) but keep
    /// their epistemic status — propagation is a dependency effect.
    pub fn invalidate(&self, req: InvalidationRequest) -> KResult<InvalidationResult> {
        require_evidence(&req.evidence)?;
        let ctx = req.context.clone();
        let mut pipe = self.pipe.lock().unwrap();
        let head = self
            .head_object(&req.koid)?
            .ok_or(KError::NotFound(req.koid))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &head, Action::Write)?;
        memory_evidence::check_memory_head(&head)?;
        if head.invalidation().is_some() {
            return Err(KError::InvalidObject("already invalidated".into()));
        }
        let at = self.clock_now();
        let reason = req
            .reason
            .clone()
            .unwrap_or_else(|| format!("invalidated by {}", ctx.subject.name));
        let mut invalidated = Vec::new();
        // Target: epistemic transition where legal (a Superseded KO is already
        // non-current and gets the stamp only).
        if head
            .epistemic_status()
            .can_transition(EpistemicStatus::Contradicted)
        {
            self.transition_epistemic_locked(
                &mut pipe,
                &ctx,
                &req.koid,
                EpistemicStatus::Contradicted,
                Origin::Agent(ctx.subject.name.clone()),
                None,
                Some(head.version),
                Some(reason.clone()),
                None,
            )?;
        }
        let new_head = self
            .head_object(&req.koid)?
            .ok_or(KError::NotFound(req.koid))?;
        let mut ko = new_head.clone();
        ko.set_invalidated(at, &ctx.subject.name, &reason);
        ko.close_valid_time(at)?;
        let mut extensions = ko.extensions.clone();
        append_evidence(&mut extensions, &req.evidence);
        let rr = RememberRequest {
            context: ctx.clone(),
            koid: Some(req.koid),
            expected_version: Some(new_head.version),
            idempotency_key: None,
            metadata: ko.metadata.clone(),
            properties: ko.properties.clone(),
            semantic: None,
            relationships: ko.relationships.clone(),
            security: None,
            extensions,
            origin: Origin::System,
            note: req.note.clone().or_else(|| Some(reason.clone())),
            referential_policy: ReferentialPolicy::default(),
        };
        self.remember_locked(&mut pipe, &rr)?;
        invalidated.push(req.koid);
        let roots = self.outbound_edges(&req.koid, Some(DERIVED_FROM))?;
        let sweep = self.invalidate_dependents_locked(
            &mut pipe,
            &ctx,
            roots,
            &format!("premise {} was invalidated", req.koid.to_hex()),
        )?;
        invalidated.extend(sweep.stamped);
        Ok(InvalidationResult {
            invalidated,
            completed: sweep.completed,
            failed: sweep.failed,
        })
    }

    // ---- conflict resolution ---------------------------------------------

    /// Apply a resolution decision to a persisted Conflict KO and its claims.
    pub fn resolve_conflict(
        &self,
        req: ConflictResolutionRequest,
    ) -> KResult<ConflictResolutionOutcome> {
        if !req.decision.is_resolved() {
            return Err(KError::InvalidObject(
                "a resolution decision must be a resolved state".into(),
            ));
        }
        if req.rationale.trim().is_empty() {
            return Err(KError::InvalidObject(
                "a resolution requires a rationale".into(),
            ));
        }
        if req.decision == ConflictResolution::ResolvedReplaced {
            let replacement = req.replacement.ok_or_else(|| {
                KError::InvalidObject("ResolvedReplaced requires a replacement KO".into())
            })?;
            // Preflight the replacement before the lock: it must exist, be
            // readable, and be current — superseding both claims onto a dead
            // replacement is meaningless (re-checked under the lock).
            self.validate_successor(&req.context, replacement)?;
        }
        // P2-2: a temporal partition is only meaningful for coexistence —
        // any other decision carries its own validity policy.
        if req.split_at.is_some() && req.decision != ConflictResolution::ResolvedBothValid {
            return Err(KError::InvalidObject(
                "split_at is only valid with resolved_both_valid".into(),
            ));
        }
        let ctx = req.context.clone();
        let mut pipe = self.pipe.lock().unwrap();
        let conflict = self
            .head_object(&req.conflict)?
            .ok_or(KError::NotFound(req.conflict))?;
        if conflict.metadata.type_name != "aikoql:conflict" {
            return Err(KError::InvalidObject("not a conflict KO".into()));
        }
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &conflict, Action::Write)?;
        if conflict
            .extensions
            .get("resolution")
            .and_then(|v| match v {
                Value::Text(s) => ConflictResolution::from_str(s),
                _ => None,
            })
            .is_some_and(|c| c.is_resolved())
        {
            return Err(KError::InvalidObject("conflict already resolved".into()));
        }
        let (claim_a, claim_b) = conflict_claims(&conflict)?;
        for id in [claim_a, claim_b] {
            let claim = self.head_object(&id)?.ok_or(KError::NotFound(id))?;
            if is_recorded_source_type(&claim.metadata.type_name)
                || reserved_memory_type(&claim.metadata.type_name)
            {
                return Err(KError::InvalidObject(
                    "recorded source schemas cannot be contradiction claims".into(),
                ));
            }
        }
        let mut effects = Vec::new();
        let mut invalidated_dependents: Vec<KOID> = Vec::new();
        let mut sweep_completed = true;
        let mut sweep_failed: Vec<InvalidationFailure> = Vec::new();
        match req.decision {
            // P2-1: recorded selection of A as current truth — the loser is
            // demoted with the rationale, never silently dropped.
            ConflictResolution::ResolvedAPreferred => {
                self.transition_claim_if_legal(
                    &mut pipe,
                    &ctx,
                    &claim_b,
                    EpistemicStatus::Contradicted,
                    &req.rationale,
                    None,
                    &mut effects,
                )?;
            }
            // P2-1: mirror of A-preferred — B stands, A is demoted.
            ConflictResolution::ResolvedBPreferred => {
                self.transition_claim_if_legal(
                    &mut pipe,
                    &ctx,
                    &claim_a,
                    EpistemicStatus::Contradicted,
                    &req.rationale,
                    None,
                    &mut effects,
                )?;
            }
            // P2-1/P2-2: coexistence — neither claim is demoted. With a
            // split_at instant the validity intervals are partitioned along
            // the valid-time axis so "both valid" is queryable; without one
            // the resolution is a bare statement that both stand.
            ConflictResolution::ResolvedBothValid => {
                if let Some(split) = req.split_at {
                    self.partition_validity_locked(&mut pipe, &ctx, claim_a, claim_b, split)?;
                }
            }
            ConflictResolution::ResolvedReplaced => {
                let replacement = req.replacement.expect("preflighted above");
                // Re-check the replacement under the lock (a concurrent op
                // could have invalidated it after the preflight).
                self.validate_successor(&ctx, replacement)?;
                // The replacement is the semantic successor of BOTH claims:
                // reuse the supersede() machinery — transition with
                // superseded_by → SUPERSEDES edge + valid_to=now.
                for claim in [claim_a, claim_b] {
                    self.transition_claim_if_legal(
                        &mut pipe,
                        &ctx,
                        &claim,
                        EpistemicStatus::Superseded,
                        &req.rationale,
                        Some(replacement),
                        &mut effects,
                    )?;
                }
                // Downstream knowledge derived from either claim follows the
                // normal invalidation policy — the same sweep supersede() runs.
                for claim in [claim_a, claim_b] {
                    let roots = self.outbound_edges(&claim, Some(DERIVED_FROM))?;
                    let sweep = self.invalidate_dependents_locked(
                        &mut pipe,
                        &ctx,
                        roots,
                        &format!(
                            "premise {} was superseded by conflict replacement {}",
                            claim.to_hex(),
                            replacement.to_hex()
                        ),
                    )?;
                    invalidated_dependents.extend(sweep.stamped);
                    sweep_completed &= sweep.completed;
                    sweep_failed.extend(sweep.failed);
                }
            }
            ConflictResolution::Unresolved | ConflictResolution::UnderReview => unreachable!(),
        }
        // Record the decision on the Conflict KO itself (extensions — the
        // canonical storage for the resolution state machine).
        let new_conflict = self
            .head_object(&req.conflict)?
            .ok_or(KError::NotFound(req.conflict))?;
        let mut extensions = new_conflict.extensions.clone();
        extensions.insert(
            "resolution".into(),
            Value::Text(req.decision.as_str().into()),
        );
        extensions.insert(
            "resolution_rationale".into(),
            Value::Text(req.rationale.clone()),
        );
        if let Some(r) = req.replacement {
            extensions.insert("replacement".into(), Value::Text(r.to_hex()));
        }
        if let Some(split) = req.split_at {
            extensions.insert("resolution_split_at".into(), Value::Int(split as i64));
        }
        let rr = RememberRequest {
            context: ctx.clone(),
            koid: Some(req.conflict),
            expected_version: Some(new_conflict.version),
            idempotency_key: None,
            metadata: new_conflict.metadata.clone(),
            properties: new_conflict.properties.clone(),
            semantic: None,
            relationships: new_conflict.relationships.clone(),
            security: None,
            extensions,
            origin: Origin::System,
            note: Some(req.rationale.clone()),
            referential_policy: ReferentialPolicy::default(),
        };
        self.remember_locked(&mut pipe, &rr)?;
        Ok(ConflictResolutionOutcome {
            conflict: req.conflict,
            decision: req.decision,
            effects,
            invalidated_dependents,
            completed: sweep_completed,
            failed: sweep_failed,
        })
    }

    /// P2-2: partition the two claims along the valid-time axis — A's
    /// interval closes at `split_at` (its own valid_from preserved), B's
    /// opens there (its own valid_to preserved). No epistemic transition:
    /// coexistence is made queryable, not demoted. Caller holds the pipe
    /// lock. Both new intervals are validated before either is written, so
    /// an inverted split leaves the claims untouched.
    fn partition_validity_locked(
        &self,
        pipe: &mut Pipeline,
        ctx: &KnowledgeContext,
        claim_a: KOID,
        claim_b: KOID,
        split_at: u64,
    ) -> KResult<()> {
        let head_a = self
            .head_object(&claim_a)?
            .ok_or(KError::NotFound(claim_a))?;
        let head_b = self
            .head_object(&claim_b)?
            .ok_or(KError::NotFound(claim_b))?;
        let mut ko_a = head_a.clone();
        ko_a.set_valid_time(head_a.valid_from(), Some(split_at))?;
        let mut ko_b = head_b.clone();
        ko_b.set_valid_time(Some(split_at), head_b.valid_to())?;

        for ko in [ko_a, ko_b] {
            self.remember_locked(
                pipe,
                &RememberRequest {
                    context: ctx.clone(),
                    koid: Some(ko.koid),
                    expected_version: Some(ko.version),
                    idempotency_key: None,
                    metadata: ko.metadata.clone(),
                    properties: ko.properties.clone(),
                    semantic: None,
                    relationships: ko.relationships.clone(),
                    security: None,
                    extensions: ko.extensions,
                    origin: Origin::System,
                    note: Some(format!("validity partition at {split_at}")),
                    referential_policy: ReferentialPolicy::default(),
                },
            )?;
        }
        Ok(())
    }

    /// Resolve by the recorded authority of each assertion. Higher authority
    /// wins. A tie is an error — the kernel never silently picks a side.
    pub fn resolve_conflict_by_authority(
        &self,
        ctx: impl Into<KnowledgeContext>,
        conflict: KOID,
        rationale: String,
    ) -> KResult<ConflictResolutionOutcome> {
        let ctx = ctx.into();
        let ko = self.get(ctx.clone(), &conflict)?;
        if ko.metadata.type_name != "aikoql:conflict" {
            return Err(KError::InvalidObject("not a conflict KO".into()));
        }
        // Review P1-4: fail closed on missing authority — ranking two
        // assertions of which one has no stamped authority is not a tie, it
        // is undecidable; the kernel refuses rather than defaulting the
        // missing side to rank 0 and auto-picking the other.
        let rank_a = snapshot_authority_rank(snapshot_authority(&ko, "a")).ok_or_else(|| {
            KError::InvalidObject(
                "assertion 'a' has no recorded authority — an authority-ranked resolution requires an explicit authority on both sides"
                    .into(),
            )
        })?;
        let rank_b = snapshot_authority_rank(snapshot_authority(&ko, "b")).ok_or_else(|| {
            KError::InvalidObject(
                "assertion 'b' has no recorded authority — an authority-ranked resolution requires an explicit authority on both sides"
                    .into(),
            )
        })?;
        let decision = match rank_a.cmp(&rank_b) {
            std::cmp::Ordering::Greater => ConflictResolution::ResolvedAPreferred,
            std::cmp::Ordering::Less => ConflictResolution::ResolvedBPreferred,
            std::cmp::Ordering::Equal => {
                return Err(KError::InvalidObject(
                    "authority tie — an explicit decision is required; the kernel will not silently pick a side"
                        .into(),
                ))
            }
        };
        self.resolve_conflict(ConflictResolutionRequest {
            context: ctx,
            conflict,
            decision,
            rationale,
            replacement: None,
            split_at: None,
        })
    }

    // ---- internals -------------------------------------------------------

    /// A successor for supersession must exist, be readable by the actor, and
    /// still be current (not superseded/contradicted/invalidated).
    fn validate_successor(&self, ctx: &KnowledgeContext, s: KOID) -> KResult<KnowledgeObject> {
        let succ = self.head_object(&s)?.ok_or(KError::NotFound(s))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &succ, Action::Read)?;
        if matches!(
            succ.epistemic_status(),
            EpistemicStatus::Superseded | EpistemicStatus::Contradicted
        ) || succ.invalidation().is_some()
        {
            return Err(KError::InvalidObject(
                "successor is no longer current (superseded/contradicted/invalidated)".into(),
            ));
        }
        Ok(succ)
    }

    /// Transition a claim if the state machine allows; already-dead claims
    /// (Contradicted/Superseded) are skipped, anything illegal is an error.
    /// `superseded_by` names the successor — only legal for Superseded.
    fn transition_claim_if_legal(
        &self,
        pipe: &mut Pipeline,
        ctx: &KnowledgeContext,
        koid: &KOID,
        to: EpistemicStatus,
        reason: &str,
        superseded_by: Option<KOID>,
        effects: &mut Vec<(KOID, EpistemicStatus)>,
    ) -> KResult<()> {
        let head = self.head_object(koid)?.ok_or(KError::NotFound(*koid))?;
        let from = head.epistemic_status();
        if from == to
            || (to == EpistemicStatus::Contradicted && from == EpistemicStatus::Superseded)
            || (to == EpistemicStatus::Superseded && from == EpistemicStatus::Superseded)
        {
            return Ok(());
        }
        if !from.can_transition(to) {
            return Err(KError::InvalidEpistemic { from, to });
        }
        self.transition_epistemic_locked(
            pipe,
            ctx,
            koid,
            to,
            Origin::System,
            superseded_by,
            Some(head.version),
            Some(reason.into()),
            None,
        )?;
        effects.push((*koid, to));
        Ok(())
    }

    /// BFS over DERIVED_FROM dependents: stamp invalidation + valid_to=now on
    /// each. Kernel-enforced dependency effect. Each stamp routes through
    /// remember_locked, which authorizes Write on the dependent for the
    /// initiating subject — fail-closed: a subject that may not write a
    /// dependent cannot stamp it either. Caller holds the pipe lock.
    /// Cycle-safe via the visited set.
    fn invalidate_dependents_locked(
        &self,
        pipe: &mut Pipeline,
        ctx: &KnowledgeContext,
        roots: Vec<(String, KOID)>,
        reason: &str,
    ) -> KResult<SweepOutcome> {
        let at = pipe
            .pair_pin
            .map(|ts| ts >> 16)
            .unwrap_or_else(|| self.clock_now());
        // Phase 1 — collect: discover the full dependent closure WITHOUT
        // mutating anything (review P1-7: never mutate while discovering the
        // dependency graph). Cycle-safe via the visited set; duplicate edges
        // collapse to one stamp; already-stamped nodes stop the walk.
        let mut to_stamp: Vec<KOID> = Vec::new();
        let mut visited: HashSet<KOID> = HashSet::new();
        let mut queue: VecDeque<KOID> = roots.into_iter().map(|(_, k)| k).collect();
        while let Some(k) = queue.pop_front() {
            if !visited.insert(k) {
                continue;
            }
            let head = match self.head_object(&k)? {
                Some(h) => h,
                // dangling edge from a forgotten KO — nothing to sweep.
                None => continue,
            };
            if head.invalidation().is_some() {
                continue; // already stamped (idempotent sweep)
            }
            for (_, dep) in self.outbound_edges(&k, Some(DERIVED_FROM))? {
                queue.push_back(dep);
            }
            to_stamp.push(k);
        }
        // Phase 2 — stamp: one remember per collected dependent, re-reading
        // the head so the expected_version is fresh. The pipe lock keeps
        // concurrent ops out; a failure on one dependent (ACL denial, storage
        // error) is recorded and the sweep continues best-effort — the store
        // layer has no cross-KO transaction (documented limitation). Only
        // collect-phase errors above propagate (nothing was mutated yet);
        // per-stamp failures land in `failed` with `completed: false`
        // (review P1-5).
        let mut outcome = SweepOutcome {
            stamped: Vec::with_capacity(to_stamp.len()),
            completed: true,
            failed: Vec::new(),
        };
        for k in &to_stamp {
            match self.stamp_invalidated_locked(pipe, ctx, k, at, reason) {
                Ok(()) => outcome.stamped.push(*k),
                Err(e) => {
                    outcome.completed = false;
                    outcome.failed.push(InvalidationFailure {
                        koid: *k,
                        error: e.to_string(),
                    });
                }
            }
        }
        Ok(outcome)
    }

    /// Stamp one dependent invalidated: re-read the head, stamp the
    /// invalidation record, close the validity interval, commit.
    fn stamp_invalidated_locked(
        &self,
        pipe: &mut Pipeline,
        ctx: &KnowledgeContext,
        k: &KOID,
        at: u64,
        reason: &str,
    ) -> KResult<()> {
        let head = self.head_object(k)?.ok_or(KError::NotFound(*k))?;
        if head.invalidation().is_some() {
            return Ok(()); // stamped between phases — idempotent
        }
        let mut ko = head.clone();
        ko.set_invalidated(at, &ctx.subject.name, reason);
        ko.close_valid_time(at)?;
        let rr = RememberRequest {
            context: ctx.clone(),
            koid: Some(*k),
            expected_version: Some(head.version),
            idempotency_key: None,
            metadata: ko.metadata.clone(),
            properties: ko.properties.clone(),
            semantic: None,
            relationships: ko.relationships.clone(),
            security: None,
            extensions: ko.extensions.clone(),
            origin: Origin::System,
            note: Some(reason.into()),
            referential_policy: ReferentialPolicy::default(),
        };
        self.remember_locked(pipe, &rr)?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // v0.3 K5 — Agent Experience
    // -----------------------------------------------------------------------

    /// Record an agent execution outcome as a first-class KO
    /// (`aikoql:experience`). The kernel stamps status "asserted", authority
    /// "agent_derived" (a run outcome is evidence for that run, never a
    /// verified claim), the confidence context, and a valid-to bound from the
    /// TTL. Evidence is mandatory, same as every other knowledge op — an
    /// outcome nobody observed is not knowledge. Cross-agent reuse is opt-in
    /// via `shared_with` (Read Allow ACL entries); by default only the actor
    /// can match against it.
    pub fn record_experience(&self, req: ExperienceRequest) -> KResult<ExperienceRecord> {
        require_evidence(&req.evidence)?;
        if req.goal.trim().is_empty()
            || req.action.trim().is_empty()
            || req.outcome.trim().is_empty()
        {
            return Err(KError::InvalidObject(
                "an experience requires a goal, an action and an outcome".into(),
            ));
        }
        let at = self.clock_now();
        let ttl = req.ttl_seconds.unwrap_or(30 * 24 * 3600);
        // Review P1-6: checked arithmetic — a hostile/accidental u64::MAX TTL
        // must be rejected, not silently wrapped into an inverted interval.
        let ttl_ms = ttl.checked_mul(1000).ok_or_else(|| {
            KError::InvalidObject(format!("ttl_seconds {ttl} overflows the millisecond bound"))
        })?;
        let valid_to = at
            .checked_add(ttl_ms)
            .filter(|v| *v <= i64::MAX as u64)
            .ok_or_else(|| {
                KError::InvalidObject(
                    "ttl pushes valid_to past the representable epoch bound".into(),
                )
            })?;
        // Review P1-7: the model boundary validates the score — out-of-range
        // or non-finite confidence is rejected, never clamped silently.
        let confidence = ConfidenceContext::new(req.confidence.unwrap_or(0.5), 0, None)?;
        let mut extensions = ExtensionMap::new();
        extensions.insert(
            KnowledgeObject::EXT_EPISTEMIC_STATUS.into(),
            Value::Text("asserted".into()),
        );
        extensions.insert("authority".into(), Value::Text("agent_derived".into()));
        extensions.insert(
            KnowledgeObject::EXT_EVIDENCE.into(),
            evidence_value(&req.evidence),
        );
        extensions.insert(
            KnowledgeObject::EXT_VALID_FROM.into(),
            Value::Int(at as i64),
        );
        extensions.insert(
            KnowledgeObject::EXT_VALID_TO.into(),
            Value::Int(valid_to as i64),
        );
        extensions.insert(
            KnowledgeObject::EXT_CONFIDENCE.into(),
            confidence_to_value(&confidence),
        );

        // AG-14: the lesson KO re-uses these after the moves below.
        let (lesson_text, actor, goal) = (req.lesson.clone(), req.actor.clone(), req.goal.clone());

        let mut properties = PropertyMap::new();
        properties.insert("actor".into(), Value::Text(req.actor));
        properties.insert("goal".into(), Value::Text(req.goal));
        properties.insert("action".into(), Value::Text(req.action));
        properties.insert("outcome".into(), Value::Text(req.outcome));
        if !req.preconditions.is_empty() {
            properties.insert(
                "preconditions".into(),
                Value::List(req.preconditions.into_iter().map(Value::Text).collect()),
            );
        }
        if let Some(c) = req.causal_explanation {
            properties.insert("causal_explanation".into(), Value::Text(c));
        }
        if let Some(l) = req.lesson {
            properties.insert("lesson".into(), Value::Text(l));
        }
        if !req.reuse_conditions.is_empty() {
            properties.insert(
                "reuse_conditions".into(),
                Value::List(req.reuse_conditions.into_iter().map(Value::Text).collect()),
            );
        }

        let mut acl = Vec::new();
        for principal in &req.shared_with {
            acl.push(AclEntry {
                principal: principal.clone(),
                action: Action::Read,
                effect: Effect::Allow,
            });
        }
        let security = if acl.is_empty() {
            None
        } else {
            Some(SecurityDescriptor {
                owner: req.context.subject.name.clone(),
                acl,
                classification: None,
            })
        };

        // AG-14: the lesson KO carries the same provenance (extensions +
        // ACL) as its experience.
        let lesson_extensions = extensions.clone();
        let lesson_security = security.clone();

        let rr = RememberRequest {
            context: req.context.clone(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: None,
            metadata: Metadata {
                type_name: "aikoql:experience".into(),
                tenant: req.context.tenant.clone(),
                schema_version: 1,
                tags: vec![],
            },
            properties,
            semantic: None,
            relationships: vec![],
            security,
            extensions,
            origin: Origin::Agent(req.context.subject.name.clone()),
            note: req.note,
            referential_policy: ReferentialPolicy::default(),
        };
        let remembered = self.remember_trusted(rr)?;
        // AG-14: a carried lesson becomes a first-class `aikoql:lesson` KO
        // with the same provenance — recallable, not a buried property.
        // The experience commits first; a lesson failure would leave the
        // experience behind (unreachable in practice — the same context
        // and shape just succeeded).
        let lesson = match lesson_text {
            None => None,
            Some(statement) => {
                let mut props = PropertyMap::new();
                props.insert("statement".into(), Value::Text(statement));
                props.insert("experience".into(), Value::Text(remembered.koid.to_hex()));
                props.insert("actor".into(), Value::Text(actor));
                props.insert("goal".into(), Value::Text(goal));
                let lr = RememberRequest {
                    context: req.context.clone(),
                    koid: None,
                    expected_version: Some(0),
                    idempotency_key: None,
                    metadata: Metadata {
                        type_name: "aikoql:lesson".into(),
                        tenant: req.context.tenant.clone(),
                        schema_version: 1,
                        tags: vec![],
                    },
                    properties: props,
                    semantic: None,
                    relationships: vec![],
                    security: lesson_security,
                    extensions: lesson_extensions,
                    origin: Origin::Agent(req.context.subject.name.clone()),
                    note: Some(format!(
                        "distilled lesson from experience {}",
                        remembered.koid.to_hex()
                    )),
                    referential_policy: ReferentialPolicy::default(),
                };
                Some(self.remember_trusted(lr)?)
            }
        };
        Ok(ExperienceRecord {
            experience: remembered,
            lesson,
        })
    }

    /// Summarize a conversation into a structured summary KO (G13 §38–39).
    ///
    /// Extraction is deterministic and verbatim-only: sentences are
    /// classified into facts/decisions/actions/open issues/constraints/
    /// outcomes; capitalized mid-sentence phrases become entities. Every
    /// item carries provenance (speaker, message range, timestamp) and the
    /// KO carries the conversation_id + mandatory evidence, so each
    /// summarized fact traces back to its transcript.
    pub fn summarize_conversation(&self, req: SummarizeConversationRequest) -> KResult<Remembered> {
        require_evidence(&req.evidence)?;
        if req.conversation_id.trim().is_empty() {
            return Err(KError::InvalidObject(
                "a summary requires a conversation_id".into(),
            ));
        }
        if req.messages.is_empty() {
            return Err(KError::InvalidObject(
                "a summary requires at least one message".into(),
            ));
        }

        // ponytail: naive keyword classification — substring matches on a
        // fixed cue list. False positives only mislabel a bucket; the text is
        // always verbatim, so the no-invention property holds. Upgrade path:
        // a real intent classifier behind the same op signature.
        const DECISION_CUES: &[&str] = &[
            "decided", "decide", "decision", "agreed", "agree", "we will", "we'll", "plan to",
            "chose", "choose",
        ];
        const ACTION_CUES: &[&str] = &["todo", "action item", "next step", "will do", "assigned"];
        const CONSTRAINT_CUES: &[&str] = &[
            "must",
            "never",
            "always",
            "cannot",
            "can't",
            "should not",
            "required",
        ];
        const OUTCOME_CUES: &[&str] = &[
            "done",
            "finished",
            "completed",
            "resolved",
            "shipped",
            "passed",
            "result",
        ];
        let has_cue = |text: &str, cues: &[&str]| {
            let t = text.to_lowercase();
            cues.iter().any(|c| t.contains(c))
        };

        let mut facts = Vec::new();
        let mut decisions = Vec::new();
        let mut actions = Vec::new();
        let mut open_issues = Vec::new();
        let mut constraints = Vec::new();
        let mut outcomes = Vec::new();
        let mut entities = Vec::new();

        // provenance-bearing item: text + speaker + message range + timestamp
        let make_item = |text: String, m: &ConversationMessage, i: usize| {
            let mut map = BTreeMap::new();
            map.insert("text".into(), Value::Text(text));
            map.insert("speaker".into(), Value::Text(m.speaker.clone()));
            map.insert(
                "msg_range".into(),
                Value::List(vec![Value::Int(i as i64), Value::Int(i as i64)]),
            );
            map.insert("ts_ms".into(), Value::Int(m.timestamp_ms as i64));
            Value::Map(map)
        };

        for (i, m) in req.messages.iter().enumerate() {
            for sentence in m
                .text
                .split_inclusive(['.', '!', '?'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let is_open = sentence.ends_with('?')
                    || has_cue(sentence, &["open:", "unresolved", "question:"]);
                let mut bucketed = false;
                let push = |bucket: &mut Vec<Value>, bucketed: &mut bool| {
                    bucket.push(make_item(sentence.to_string(), m, i));
                    *bucketed = true;
                };
                if has_cue(sentence, DECISION_CUES) {
                    push(&mut decisions, &mut bucketed);
                }
                if has_cue(sentence, ACTION_CUES) {
                    push(&mut actions, &mut bucketed);
                }
                if is_open {
                    push(&mut open_issues, &mut bucketed);
                }
                if has_cue(sentence, CONSTRAINT_CUES) {
                    push(&mut constraints, &mut bucketed);
                }
                if has_cue(sentence, OUTCOME_CUES) {
                    push(&mut outcomes, &mut bucketed);
                }
                if !bucketed {
                    facts.push(make_item(sentence.to_string(), m, i));
                }
            }

            // entities: runs of capitalized words that are not
            // sentence-initial. ponytail: naive casing heuristic, not NER —
            // upgrade path: the extraction pipeline's entity detectors.
            let mut run: Vec<&str> = Vec::new();
            let mut flush = |run: &mut Vec<&str>| {
                if !run.is_empty() {
                    entities.push(make_item(run.join(" "), m, i));
                    run.clear();
                }
            };
            for sentence in m.text.split_inclusive(['.', '!', '?']) {
                for (pos, w) in sentence
                    .trim_end_matches(['.', '!', '?'])
                    .split_whitespace()
                    .enumerate()
                {
                    let cap_word = w.len() >= 2
                        && w.chars().next().is_some_and(|c| c.is_uppercase())
                        && w.chars().all(|c| c.is_alphabetic());
                    if pos > 0 && cap_word {
                        run.push(w);
                    } else {
                        flush(&mut run);
                    }
                }
                flush(&mut run);
            }
        }

        let mut properties = PropertyMap::new();
        properties.insert("conversation_id".into(), Value::Text(req.conversation_id));
        properties.insert(
            "message_count".into(),
            Value::Int(req.messages.len() as i64),
        );
        for (key, items) in [
            ("facts", facts),
            ("decisions", decisions),
            ("actions", actions),
            ("open_issues", open_issues),
            ("constraints", constraints),
            ("outcomes", outcomes),
            ("entities", entities),
        ] {
            properties.insert(key.into(), Value::List(items));
        }

        let mut extensions = ExtensionMap::new();
        extensions.insert(
            KnowledgeObject::EXT_EPISTEMIC_STATUS.into(),
            Value::Text("asserted".into()),
        );
        extensions.insert("authority".into(), Value::Text("agent_derived".into()));
        extensions.insert(
            KnowledgeObject::EXT_EVIDENCE.into(),
            evidence_value(&req.evidence),
        );

        let rr = RememberRequest {
            context: req.context.clone(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: None,
            metadata: Metadata {
                type_name: "aikoql:conversation_summary".into(),
                tenant: req.context.tenant.clone(),
                schema_version: 1,
                tags: vec![],
            },
            properties,
            semantic: None,
            relationships: vec![],
            security: None,
            extensions,
            origin: Origin::Agent(req.context.subject.name.clone()),
            note: req.note,
            referential_policy: ReferentialPolicy::default(),
        };
        self.remember_trusted(rr)
    }

    /// Match recorded experiences against a task description for reuse.
    ///
    /// Eligibility gate: with `reuse_conditions`, EVERY condition token must
    /// occur in the task tokens; without them, at least one goal token must
    /// overlap. Ranking: confidence-weighted overlap (condition mode is
    /// all-or-nothing, so its overlap is 1.0 and the score is the
    /// confidence). Expired, invalidated and superseded experiences are
    /// filtered out by `valid_at(now)` plus the invalidation stamp.
    ///
    /// The scan is ACL-filtered: an agent only ever matches experiences it is
    /// allowed to read, which is what makes `shared_with` the reuse boundary.
    pub fn match_experiences(
        &self,
        ctx: impl Into<KnowledgeContext>,
        task: &str,
        limit: usize,
    ) -> KResult<Vec<(KnowledgeObject, f32)>> {
        let ctx = ctx.into();
        let now = self.clock_now();
        let task_tokens = tokenize(task);
        let mut scored = Vec::new();
        for ko in self.scan_by_type(&ctx.subject, "aikoql:experience")? {
            if !ko.valid_at(now) || ko.invalidation().is_some() {
                continue;
            }
            let conditions = string_list(&ko.properties, "reuse_conditions").unwrap_or_default();
            let (eligible, overlap) = if conditions.is_empty() {
                let goal_tokens = tokenize(&prop_text(&ko.properties, "goal"));
                if goal_tokens.is_empty() {
                    continue;
                }
                let hits = goal_tokens
                    .iter()
                    .filter(|t| task_tokens.contains(*t))
                    .count();
                (hits > 0, hits as f32 / goal_tokens.len() as f32)
            } else {
                let mut needed: Vec<String> = Vec::new();
                for c in &conditions {
                    needed.extend(tokenize(c));
                }
                // Conditions that carry no tokens fail closed: an unreadable
                // gate must never open.
                if needed.is_empty() {
                    continue;
                }
                let hits = needed.iter().filter(|t| task_tokens.contains(*t)).count();
                (hits == needed.len(), hits as f32 / needed.len() as f32)
            };
            if !eligible {
                continue;
            }
            let confidence = ko
                .confidence_context()
                .map(|c| c.score.clamp(0.0, 1.0))
                .unwrap_or(0.0);
            // AG-14: outcome-weighted retrieval — successful procedures
            // rank first, failures last, unclassified between.
            let score = confidence * overlap * outcome_weight(ko.properties.get("outcome"));
            if score > 0.0 {
                scored.push((ko, score));
            }
        }
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        scored.truncate(limit);
        Ok(scored)
    }

    /// Retrieve current, authorized observations for answering a question.
    /// Scores measure lexical relevance across the recorded fields; they do
    /// not grant permission to reuse a procedure or certify its outcome.
    pub fn search_experience_evidence(
        &self,
        ctx: impl Into<KnowledgeContext>,
        query: &str,
        limit: usize,
    ) -> KResult<Vec<(KnowledgeObject, f32)>> {
        let query_tokens = tokenize(query);
        let limit = limit.min(50);
        if query_tokens.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let ctx = ctx.into();
        let now = self.clock_now();
        let mut scored: Vec<(KnowledgeObject, f32)> = Vec::with_capacity(limit);
        for ko in self.scan_by_type(&ctx.subject, "aikoql:experience")? {
            if !ko.valid_at(now)
                || ko.invalidation().is_some()
                || ko.evidence().is_empty()
                || ko.confidence_context().is_none()
                || ["goal", "action", "outcome"]
                    .iter()
                    .any(|field| prop_text(&ko.properties, field).trim().is_empty())
            {
                continue;
            }
            let score = experience_evidence_score(&ko, &query_tokens);
            if score <= 0.0 {
                continue;
            }
            let position = scored.partition_point(|(hit, relevance)| {
                relevance
                    .total_cmp(&score)
                    .then_with(|| ko.koid.cmp(&hit.koid))
                    .is_gt()
            });
            if position < limit {
                if scored.len() == limit {
                    scored.pop();
                }
                scored.insert(position, (ko, score));
            }
        }
        Ok(scored)
    }

    // ---- v0.3 AG-41: coordination primitives -------------------------------

    /// Claim a task KO for `lease_secs` — the CAS under the pipe lock means
    /// exactly one claimant wins; the wall-clock lease means an agent's
    /// death frees its tasks. The holder re-claiming renews the lease.
    pub fn claim_task(&self, req: ClaimRequest) -> KResult<ClaimResult> {
        let mut pipe = self.pipe.lock().unwrap();
        let head = self
            .head_object(&req.task)?
            .ok_or(KError::NotFound(req.task))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&req.context.subject, &head, Action::Write)?;
        if head.invalidation().is_some() {
            return Err(KError::InvalidObject(
                "cannot claim an invalidated task".into(),
            ));
        }
        let now = self.clock_now();
        let (holder, until) = claim_of(&head);
        let renewed = holder.as_deref() == Some(req.context.subject.name.as_str());
        if !renewed && until > now {
            return Err(KError::ClaimConflict {
                koid: req.task,
                holder: holder.unwrap_or_default(),
                until,
            });
        }
        let claim_until =
            now.checked_add(req.lease_secs.checked_mul(1000).ok_or_else(|| {
                KError::InvalidObject("lease overflows wall-clock millis".into())
            })?)
            .ok_or_else(|| KError::InvalidObject("lease overflows wall-clock millis".into()))?;
        let mut extensions = head.extensions.clone();
        extensions.insert(
            EXT_CLAIM_HOLDER.into(),
            Value::Text(req.context.subject.name.clone()),
        );
        extensions.insert(EXT_CLAIM_UNTIL.into(), Value::Int(claim_until as i64));
        let rr = RememberRequest {
            context: req.context.clone(),
            koid: Some(req.task),
            expected_version: Some(head.version),
            idempotency_key: None,
            metadata: head.metadata.clone(),
            properties: head.properties.clone(),
            semantic: None,
            relationships: head.relationships.clone(),
            security: None,
            extensions,
            origin: Origin::Agent(req.context.subject.name.clone()),
            note: Some(format!(
                "claim by {} until {claim_until}",
                req.context.subject.name
            )),
            referential_policy: ReferentialPolicy::default(),
        };
        let r = self.remember_locked(&mut pipe, &rr)?;
        Ok(ClaimResult {
            task: req.task,
            version: r.version,
            claim_until,
            renewed,
        })
    }

    /// Release a claim the caller holds. Only the holder releases a live
    /// claim; an expired or foreign claim is rejected.
    pub fn release_task(&self, req: ReleaseRequest) -> KResult<Remembered> {
        let mut pipe = self.pipe.lock().unwrap();
        let head = self
            .head_object(&req.task)?
            .ok_or(KError::NotFound(req.task))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&req.context.subject, &head, Action::Write)?;
        let (holder, until) = claim_of(&head);
        if holder.as_deref() != Some(req.context.subject.name.as_str()) {
            return match holder {
                Some(h) if until > self.clock_now() => Err(KError::ClaimConflict {
                    koid: req.task,
                    holder: h,
                    until,
                }),
                _ => Err(KError::InvalidObject(format!(
                    "task {} is not claimed",
                    req.task.to_hex()
                ))),
            };
        }
        let mut extensions = head.extensions.clone();
        // Null marks a deliberate removal — the carry-forward in
        // remember_locked skips and strips it.
        extensions.insert(EXT_CLAIM_HOLDER.into(), Value::Null);
        extensions.insert(EXT_CLAIM_UNTIL.into(), Value::Null);
        let rr = RememberRequest {
            context: req.context.clone(),
            koid: Some(req.task),
            expected_version: Some(head.version),
            idempotency_key: None,
            metadata: head.metadata.clone(),
            properties: head.properties.clone(),
            semantic: None,
            relationships: head.relationships.clone(),
            security: None,
            extensions,
            origin: Origin::Agent(req.context.subject.name.clone()),
            note: Some(format!("released by {}", req.context.subject.name)),
            referential_policy: ReferentialPolicy::default(),
        };
        self.remember_locked(&mut pipe, &rr)
    }

    /// Hand the caller's claim to `to` (same lease end) and record an
    /// `aikoql:handoff` KO with who/what/why provenance — the recipient
    /// can read it and renew or release from there.
    pub fn handoff_task(&self, req: HandoffRequest) -> KResult<Remembered> {
        self.handoff_task_with_context(req, None)
    }

    /// Hand off a task with caller-reported repository coordinates and work status.
    pub fn handoff_task_with_context(
        &self,
        req: HandoffRequest,
        engineering: Option<PropertyMap>,
    ) -> KResult<Remembered> {
        if let Some(fields) = &engineering {
            let text_ok = |value: &Value, limit| matches!(value, Value::Text(text) if !text.trim().is_empty() && text.len() <= limit);
            let valid = fields.contains_key("repository")
                && fields.contains_key("revision")
                && fields.iter().all(|(field, value)| match field.as_str() {
                    "repository" | "branch" | "revision" => text_ok(value, 200),
                    "objective" | "next_action" => text_ok(value, 1_024),
                    "completed" | "pending" | "failed_attempts" | "test_results" => {
                        matches!(value, Value::List(items) if items.len() <= 16 && items.iter().all(|item| text_ok(item, 256)))
                    }
                    _ => false,
                });
            if !valid {
                return Err(KError::InvalidObject(
                    "invalid engineering handoff context".into(),
                ));
            }
        }
        require_evidence(&req.evidence)?;
        let head = self
            .head_object(&req.task)?
            .ok_or(KError::NotFound(req.task))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&req.context.subject, &head, Action::Write)?;
        let protected = self.field_crypto.is_some() && {
            let policies = self.encryption_policies.read().unwrap();
            policies.contains_key(&head.metadata.type_name)
                || policies.contains_key("aikoql:handoff")
        };
        if protected && engineering.is_some() {
            return Err(KError::UnsupportedOperation(
                "engineering handoff is unavailable for field-encrypted task or receipt types"
                    .into(),
            ));
        }
        let (holder, until) = claim_of(&head);
        if until <= self.clock_now() || holder.as_deref() != Some(req.context.subject.name.as_str())
        {
            return match holder {
                Some(h) if until > self.clock_now() => Err(KError::ClaimConflict {
                    koid: req.task,
                    holder: h,
                    until,
                }),
                _ => Err(KError::InvalidObject(format!(
                    "task {} is not claimed by you",
                    req.task.to_hex()
                ))),
            };
        }
        // Transfer: the claim keys move to the recipient, lease end kept.
        let mut extensions = head.extensions.clone();
        extensions.insert(EXT_CLAIM_HOLDER.into(), Value::Text(req.to.clone()));
        let rr = RememberRequest {
            context: req.context.clone(),
            koid: Some(req.task),
            expected_version: Some(head.version),
            idempotency_key: None,
            metadata: head.metadata.clone(),
            properties: head.properties.clone(),
            semantic: None,
            relationships: head.relationships.clone(),
            security: None,
            extensions,
            origin: Origin::Agent(req.context.subject.name.clone()),
            note: Some(format!("handoff to {}", req.to)),
            referential_policy: ReferentialPolicy::default(),
        };
        // The handoff record: who handed what to whom, with evidence.
        let mut props = PropertyMap::new();
        props.insert("task".into(), Value::Text(req.task.to_hex()));
        props.insert("from".into(), Value::Text(req.context.subject.name.clone()));
        props.insert("to".into(), Value::Text(req.to.clone()));
        if let Some(engineering) = engineering {
            props.insert("engineering".into(), Value::Map(engineering));
        }
        let mut h_ext = ExtensionMap::new();
        append_evidence(&mut h_ext, &req.evidence);
        let hr = RememberRequest {
            context: req.context.clone(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: None,
            metadata: Metadata {
                type_name: "aikoql:handoff".into(),
                tenant: req.context.tenant.clone(),
                schema_version: 1,
                tags: vec![],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            security: Some(SecurityDescriptor {
                owner: req.context.subject.name.clone(),
                acl: vec![AclEntry {
                    principal: req.to,
                    action: Action::Read,
                    effect: Effect::Allow,
                }],
                classification: None,
            }),
            extensions: h_ext,
            origin: Origin::Agent(req.context.subject.name.clone()),
            note: req.note,
            referential_policy: ReferentialPolicy::default(),
        };
        let require_live_lease = || {
            if until <= self.clock_now() {
                return Err(KError::InvalidObject(
                    "task claim expired before handoff".into(),
                ));
            }
            Ok(())
        };
        if protected {
            // The transaction pipeline does not apply field-encryption policies.
            let mut pipe = self.pipe.lock().unwrap();
            require_live_lease()?;
            self.remember_locked(&mut pipe, &rr)?;
            return self.remember_locked(&mut pipe, &hr);
        }
        let ops = vec![
            TransactionOp::new(rr.context.clone(), rr),
            TransactionOp::new(hr.context.clone(), hr),
        ];
        let (mut committed, _) = self.transact_guarded(
            ops,
            None,
            None,
            Writer::Coordination,
            Some(&require_live_lease),
        )?;
        committed
            .pop()
            .ok_or_else(|| KError::Store("handoff receipt missing after commit".into()))
    }
}

fn experience_evidence_score(ko: &KnowledgeObject, query: &HashSet<String>) -> f32 {
    let mut matched = HashSet::new();
    let mut strongest: f32 = 0.0;
    for field in [
        "goal",
        "action",
        "outcome",
        "lesson",
        "causal_explanation",
        "preconditions",
    ] {
        let values = string_list(&ko.properties, field).unwrap_or_default();
        let tokens = tokenize(&values.join(" "));
        let hits: HashSet<_> = query.intersection(&tokens).cloned().collect();
        if !tokens.is_empty() {
            strongest = strongest.max(hits.len() as f32 / tokens.len() as f32);
        }
        matched.extend(hits);
    }
    if matched.is_empty() {
        return 0.0;
    }
    let coverage = matched.len() as f32 / query.len() as f32;
    0.8 * coverage + 0.2 * strongest
}

/// AG-14: the outcome class weight for experience ranking — a rank boost
/// from the outcome text, not a correctness claim (keyword-classified;
/// an unclassified outcome scores between success and failure).
fn outcome_weight(outcome: Option<&Value>) -> f32 {
    let text = match outcome {
        Some(Value::Text(t)) => t.to_lowercase(),
        _ => return 0.8,
    };
    const FAILURE: [&str; 10] = [
        "failed",
        "failure",
        "error",
        "exception",
        "crashed",
        "denied",
        "rejected",
        "refused",
        "unsuccessful",
        "did not",
    ];
    const SUCCESS: [&str; 7] = [
        "success",
        "succeeded",
        "completed",
        "worked",
        "passed",
        "resolved",
        "fixed",
    ];
    if FAILURE.iter().any(|m| text.contains(m)) {
        0.5
    } else if SUCCESS.iter().any(|m| text.contains(m)) {
        1.0
    } else {
        0.8
    }
}

// AG-41: the claim extension keys (kernel-managed — see
// KERNEL_MANAGED_EXTENSIONS).
pub const EXT_CLAIM_HOLDER: &str = "claim_holder";
pub const EXT_CLAIM_UNTIL: &str = "claim_until";

/// The current claim on a KO: (holder, wall-clock claim-until millis);
/// (None, 0) when unclaimed.
fn claim_of(ko: &KnowledgeObject) -> (Option<String>, u64) {
    let holder = ko.extensions.get(EXT_CLAIM_HOLDER).and_then(|v| match v {
        Value::Text(t) => Some(t.clone()),
        _ => None,
    });
    let until = ko
        .extensions
        .get(EXT_CLAIM_UNTIL)
        .and_then(|v| match v {
            Value::Int(i) if *i > 0 => Some(*i as u64),
            _ => None,
        })
        .unwrap_or(0);
    (holder, until)
}

/// A captured agent execution outcome (`aikoql:experience`), for reuse
/// matching by later tasks.
/// One utterance in a conversation to be summarized (G13 §38–39).
#[derive(Clone, Debug)]
pub struct ConversationMessage {
    pub speaker: String,
    pub timestamp_ms: u64,
    pub text: String,
}

/// Summarize a conversation into a structured, provenance-carrying
/// summary KO. Deterministic extraction — the summary NEVER invents
/// facts: every emitted item is a verbatim sentence or capitalized
/// phrase from the transcript.
#[derive(Clone, Debug)]
pub struct SummarizeConversationRequest {
    pub context: KnowledgeContext,
    /// Identity of the conversation being summarized (the §39 root).
    pub conversation_id: String,
    pub messages: Vec<ConversationMessage>,
    pub evidence: Vec<Evidence>,
    pub note: Option<String>,
}

pub struct ExperienceRequest {
    pub context: KnowledgeContext,
    /// Which agent the experience belongs to (properties.actor).
    pub actor: String,
    /// What the run was trying to achieve. Required.
    pub goal: String,
    /// What the agent did. Required.
    pub action: String,
    /// What happened. Required.
    pub outcome: String,
    /// Preconditions that held when this experience was earned.
    pub preconditions: Vec<String>,
    /// Why the action produced the outcome.
    pub causal_explanation: Option<String>,
    /// The distilled lesson.
    pub lesson: Option<String>,
    /// Tokens that must ALL appear in a new task before this experience may
    /// be reused. Empty means "reuse when the goal overlaps".
    pub reuse_conditions: Vec<String>,
    pub evidence: Vec<Evidence>,
    /// Confidence override. Defaults to 0.5 with 0 confirmations — a fresh
    /// capture is a hypothesis about the world, never full confidence.
    pub confidence: Option<f32>,
    /// Experience lifetime in seconds. Defaults to 30 days.
    pub ttl_seconds: Option<u64>,
    /// Other principals allowed to read (and therefore reuse) this experience.
    pub shared_with: Vec<String>,
    pub note: Option<String>,
}

/// AG-14: a recorded experience and — when the capture carried a distilled
/// lesson — its materialized `aikoql:lesson` KO.
#[derive(Debug)]
pub struct ExperienceRecord {
    pub experience: Remembered,
    pub lesson: Option<Remembered>,
}

// ---- AG-41 coordination request/result types ---------------------------------

/// AG-41: claim a task KO for the caller. The holder is the calling
/// subject; re-claiming renews the lease.
pub struct ClaimRequest {
    pub context: KnowledgeContext,
    pub task: KOID,
    pub lease_secs: u64,
}

impl ClaimRequest {
    pub fn new(context: impl Into<KnowledgeContext>, task: KOID, lease_secs: u64) -> Self {
        ClaimRequest {
            context: context.into(),
            task,
            lease_secs,
        }
    }
}

/// AG-41: the claim as it now stands.
#[derive(Debug)]
pub struct ClaimResult {
    pub task: KOID,
    pub version: u64,
    /// Wall-clock millis when the lease ends.
    pub claim_until: u64,
    /// True when the same holder re-claimed (lease extended from now).
    pub renewed: bool,
}

/// AG-41: release a claim the caller holds.
pub struct ReleaseRequest {
    pub context: KnowledgeContext,
    pub task: KOID,
}

impl ReleaseRequest {
    pub fn new(context: impl Into<KnowledgeContext>, task: KOID) -> Self {
        ReleaseRequest {
            context: context.into(),
            task,
        }
    }
}

/// AG-41: hand the caller's claim to `to` (same lease end) and record an
/// `aikoql:handoff` KO.
pub struct HandoffRequest {
    pub context: KnowledgeContext,
    pub task: KOID,
    pub to: String,
    pub evidence: Vec<Evidence>,
    pub note: Option<String>,
}

impl HandoffRequest {
    pub fn new(context: impl Into<KnowledgeContext>, task: KOID, to: String) -> Self {
        HandoffRequest {
            context: context.into(),
            task,
            to,
            evidence: Vec::new(),
            note: None,
        }
    }
}

impl ExperienceRequest {
    pub fn new(
        context: impl Into<KnowledgeContext>,
        goal: impl Into<String>,
        action: impl Into<String>,
        outcome: impl Into<String>,
    ) -> Self {
        let context = context.into();
        let actor = context.subject.name.clone();
        ExperienceRequest {
            context,
            actor,
            goal: goal.into(),
            action: action.into(),
            outcome: outcome.into(),
            preconditions: Vec::new(),
            causal_explanation: None,
            lesson: None,
            reuse_conditions: Vec::new(),
            evidence: Vec::new(),
            confidence: None,
            ttl_seconds: None,
            shared_with: Vec::new(),
            note: None,
        }
    }
}

/// Lowercase alphanumeric runs — the same token boundary as the context
/// compiler's tokenizer, kept dependency-free for the kernel. Common English
/// function words are dropped from both sides: without this the goal-overlap
/// gate would match on "the"/"and" and let every experience through.
fn tokenize(text: &str) -> HashSet<String> {
    const STOPWORDS: &[&str] = &[
        "a", "an", "and", "are", "as", "at", "be", "but", "by", "for", "from", "has", "have", "in",
        "into", "is", "it", "its", "of", "on", "or", "that", "the", "their", "these", "this",
        "those", "to", "was", "we", "were", "what", "when", "where", "which", "while", "with",
        "would", "you", "your",
    ];
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty() && !STOPWORDS.contains(t))
        .map(|t| t.to_string())
        .collect()
}

/// Property as a string list (List of Text, or a single Text). None when the
/// property is absent or of another shape.
fn string_list(props: &PropertyMap, key: &str) -> Option<Vec<String>> {
    match props.get(key)? {
        Value::List(items) => Some(
            items
                .iter()
                .filter_map(|v| match v {
                    Value::Text(s) => Some(s.clone()),
                    _ => None,
                })
                .collect(),
        ),
        Value::Text(s) => Some(vec![s.clone()]),
        _ => None,
    }
}

/// Property text, empty when absent.
fn prop_text(props: &PropertyMap, key: &str) -> String {
    match props.get(key) {
        Some(Value::Text(s)) => s.clone(),
        _ => String::new(),
    }
}
