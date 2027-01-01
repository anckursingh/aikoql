//! The Knowledge Kernel: commit pipeline + KS-ABI Class A syscalls (MRFC-0011).
//!
//! Design invariants (conformance-tested):
//! - Single-writer pipeline: one mutex serializes validation -> OCC -> HLC
//!   assignment -> atomic write batch (KO version + KE + journal head) -> ack.
//!   This is where "zero committed loss" is won (review §4.3).
//! - MVCC: versions keyed by (koid, commit_ts); readers pin a snapshot ts.
//! - Determinism Law (MRFC-0011 §7): no wall-clock reads except via the
//!   injected `Clock`; no external calls anywhere in this file.
//! - ACL enforcement lives HERE (kernel boundary), not in adapters (MRFC-0001 §12).
//! - R4 remediation: all `.lock().unwrap()` on Mutex/RwLock are **justified** —
//!   Mutex poisoning means another thread panicked while holding the lock, the
//!   process is already unrecoverable, and crashing is the correct response.
//!   Similarly, `.as_ref().unwrap()` on head pointers inside `remember()` is
//!   **justified** — the preceding branch guarantees Some; a None here would be
//!   a logic bug that should crash. The two `.map(...).unwrap_or_default()`
//!   sites (scan/head-summary defaults) and the coordinator `.expect()` are
//!   also **justified** — inline `// justified:` comments mark each.

use crate::embedding::EmbeddingProvider;
use crate::event::EventManager;
use crate::index::coordinator::IndexCoordinator;
use crate::index::unified::Index;
use crate::jobs::{
    JobHandle, JobKind, JobRecord, JobScheduler, JobStatus, DEFAULT_MAX_RUNNING_JOBS,
};
use crate::knowledge::authority::Authority;
use crate::knowledge::codec::{self, Enc, ScoringRecord};
use crate::knowledge::kom::*;
use crate::knowledge::ontology::{Cardinality, OntologyRegistry};
use crate::knowledge::scope::Scope;
use crate::knowledge::scoring::{jaccard, ko_text, tokenize};
use crate::lifecycle::constraint::{ConstraintEvalStats, ConstraintEvaluator, InferenceEngine};
use crate::lifecycle::schema::SchemaRegistry;
use crate::object::ObjectManager;
use crate::relationship::RelationshipManager;
use crate::security::auth::{is_auth_type, AuthManager, Masker, PropertyMask};
#[cfg(test)]
use crate::security::auth::{POLICY_TYPE, ROLE_TYPE};
use crate::security::crypto::Crypto;
use crate::security::envelope::{
    Envelope, WrappedDek, CRYPTO_META_KEY, CRYPTO_META_V1, DEKS_NEXT_KEY, DEKS_PREV_KEY,
    DEKS_PREV_NEXT_KEY, DEKS_ROLL_PENDING_KEY, DEKS_STORAGE_KEY,
};
use crate::security::field_crypto::{ComplianceSummary, EncryptionPolicy, FieldCrypto};
use crate::security::tenant::{
    usage_head, usage_row_key, TenantManager, USAGE_HEAD_KEY, USAGE_PREFIX,
};
use crate::security::Signer;
use crate::statistics::Statistics;
pub use crate::storage::repository::DerivedIndexRebuild;
use crate::storage::repository::KnowledgeRepository;
use crate::storage::store::{ConstraintCapabilities, StorageEngine, WriteBatch};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};

// v0.3 K4: knowledge transactions (observe/assert/verify/contradict/supersede/
// merge/invalidate + conflict resolution). A child module so the ops share
// kernel.rs's private fields (pipe/auth/clock) without widening their scope.
mod ops;
pub use ops::*;
mod history_page;
mod memory_evidence;
mod memory_projection;
pub use history_page::{
    HistoryPage, HistoryPageRequest, DEFAULT_HISTORY_PAGE_LIMIT, MAX_HISTORY_PAGE_LIMIT,
};
use memory_evidence::reserved_memory_type;
pub use memory_evidence::*;
pub use memory_projection::MemoryProjectionCleanup;

// P5-M10 (ND-10): the public transaction contract (begin/stage/commit/
// rollback + idempotent retry + metrics). Child module — same pattern as ops.
mod txn;
pub use txn::{Transaction, TxnMetrics, TxnMetricsSnapshot};

// ---------------------------------------------------------------------------
// Clock & Hybrid Logical Clock (commit timestamps)
// ---------------------------------------------------------------------------

pub trait Clock: Send + Sync {
    fn millis(&self) -> u64;
}

pub struct SystemClock;
impl Clock for SystemClock {
    fn millis(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

/// Deterministic clock for conformance replay.
pub struct ManualClock {
    now: Mutex<u64>,
}
impl ManualClock {
    pub fn new(t: u64) -> Self {
        ManualClock { now: Mutex::new(t) }
    }
    pub fn set(&self, t: u64) {
        *self.now.lock().unwrap() = t;
    }
    pub fn tick(&self, d: u64) {
        *self.now.lock().unwrap() += d;
    }
}
impl Clock for ManualClock {
    fn millis(&self) -> u64 {
        *self.now.lock().unwrap()
    }
}

/// HLC packed as (millis << 16) | counter. Monotone even under clock regression.
///
/// Overflow (TDD-TIME-001, documented): within one millisecond the counter
/// may exhaust — 0xFFFF steps the packed value into the NEXT ms slot, a
/// forward jump that stays monotone and never re-issues a timestamp (the
/// ms component then reads equal and the counter continues from 0). The ms
/// component itself wraps only past 2^48 ms of wall time (~9 million
/// years) — this packing does not handle that.
struct Hlc {
    last: Mutex<u64>,
}
impl Hlc {
    #[cfg(test)]
    fn new() -> Self {
        Hlc {
            last: Mutex::new(0),
        }
    }
    /// Re-seed from the persisted journal head so commit timestamps stay
    /// monotone across process restarts (durability requirement).
    fn starting_at(ts: u64) -> Self {
        Hlc {
            last: Mutex::new(ts),
        }
    }
    fn now(&self, clock: &dyn Clock) -> u64 {
        let mut last = self.last.lock().unwrap();
        let ms = clock.millis();
        let cur_ms = *last >> 16;
        *last = if ms > cur_ms { ms << 16 } else { *last + 1 };
        *last
    }
    fn current(&self) -> u64 {
        *self.last.lock().unwrap()
    }
    /// Never behind `ts` — a standby's reads snapshot at its clock, so it
    /// must cover every replicated commit it caught up to.
    fn observe(&self, ts: u64) {
        let mut last = self.last.lock().unwrap();
        *last = (*last).max(ts);
    }
}

// ---------------------------------------------------------------------------
// Idempotency key namespacing (T-52, POC P3-009): the replay key is scoped
// by the write's tenant so tenant_b can never replay tenant_a's commit.
// Tenant-less writes (ingest-dir, catalog) keep the bare global namespace.
// ---------------------------------------------------------------------------
fn idem_scope(tenant: Option<&str>, key: &str) -> String {
    match tenant.filter(|t| !t.is_empty()) {
        Some(t) => format!("{}\u{0}{}", t, key),
        None => key.to_string(),
    }
}

/// What a remember retry must repeat to be answered from its idempotency row: the caller, the
/// path (importer or not), the tenant, type, tags as sent and the target. Properties are left
/// out: callers rebuild them on a retry.
fn idem_fingerprint(req: &RememberRequest, importer: bool) -> [u8; 32] {
    let mut e = Enc::new();
    e.str(&req.context.subject.name);
    e.opt_str(req.context.subject.tenant.as_deref());
    e.opt_str(req.metadata.tenant.as_deref());
    e.str(&req.metadata.type_name);
    e.u32(req.metadata.tags.len() as u32);
    for t in &req.metadata.tags {
        e.str(t);
    }
    e.raw(req.koid.unwrap_or(KOID::ZERO).as_bytes());
    e.u8(u8::from(req.koid.is_some()) | (u8::from(importer) << 1));
    sha256(&e.buf)
}

// ---------------------------------------------------------------------------
// Audit-chain preimage: covers every field an attacker might flip.
// ---------------------------------------------------------------------------
fn audit_hash_of(
    prev: [u8; 32],
    seq: u64,
    koid: &KOID,
    version: u64,
    kind: EventKind,
    commit_ts: u64,
    payload_hash: &[u8; 32],
    signature: Option<&[u8; 32]>,
    actor: &str,
    note: Option<&str>,
    note_hash: Option<&[u8; 32]>,
) -> [u8; 32] {
    let mut e = Enc::new();
    e.hash256(&prev);
    e.u64(seq);
    e.raw(koid.as_bytes());
    e.u64(version);
    e.u8(kind.tag());
    e.u64(commit_ts);
    e.hash256(payload_hash);
    e.opt_hash256(signature);
    e.str(actor);
    match note_hash {
        // AK-7: the chain binds the note's hash (tag 2, outside opt_str's 0/1), so the text can be erased later
        Some(h) => {
            e.u8(2);
            e.hash256(h);
        }
        // events written before: the text itself, verified as it always was
        None => e.opt_str(note),
    }
    sha256(&e.buf)
}

/// Check whether a uniqueness conflict exists in storage, respecting `UniquenessScope`.
/// MRFC-0060 AC-05: scope-aware lookup used by `check_uniqueness` and `evaluate_deferred`.
fn uniqueness_conflict(
    objects: &ObjectManager,
    scope: crate::kom::UniquenessScope,
    tenant: Option<&str>,
    type_name: &str,
    pairs: &[(String, crate::kom::Value)],
    exclude_koid: &crate::kom::KOID,
) -> bool {
    let Ok(heads) = objects.scan_heads() else {
        return false;
    };
    for (hkoid, _version, _ts, state) in &heads {
        if hkoid == exclude_koid {
            continue;
        }
        if *state == LifecycleState::Deleted {
            continue;
        }
        let Ok(Some(existing)) = objects.get(hkoid) else {
            continue;
        };
        // Scope-aware matching (MRFC-0060 AC-05).
        let in_scope = match scope {
            crate::kom::UniquenessScope::Type => existing.metadata.type_name == type_name,
            crate::kom::UniquenessScope::Tenant => match tenant {
                Some(t) => existing.metadata.tenant.as_deref() == Some(t),
                None => false, // un-tenanted: no Tenant-scope conflicts
            },
            crate::kom::UniquenessScope::Global => true,
        };
        if !in_scope {
            continue;
        }
        let all_match = pairs
            .iter()
            .all(|(pn, pv)| existing.properties.get(pn.as_str()) == Some(pv));
        if all_match {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Public request/response types (KS-ABI Class A)
// ---------------------------------------------------------------------------

/// Filesystem projection identity for a delete-authorized Memory record.
pub struct MemoryMirrorIdentity {
    pub tenant: Option<String>,
    pub owner: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subject {
    pub name: String,
    pub roles: Vec<String>,
    /// R9: tenant scope confinement. When set, `authorize` denies access to
    /// objects in any other tenant (untenanted objects remain shared). `None`
    /// means unscoped — the pre-R9 single-tenant behavior, unchanged.
    pub tenant: Option<String>,
    /// A service of this process acting for itself (an importer, a config
    /// read), not for a caller: property rules do not apply to it. Private,
    /// so only `Subject::internal` sets it — never a name, a role or a wire.
    internal: bool,
}

impl Subject {
    pub fn new(name: &str) -> Self {
        Subject {
            name: name.into(),
            roles: vec![],
            tenant: None,
            internal: false,
        }
    }
    pub fn with_roles(name: &str, roles: &[&str]) -> Self {
        Subject {
            name: name.into(),
            roles: roles.iter().map(|r| r.to_string()).collect(),
            tenant: None,
            internal: false,
        }
    }
    pub fn scoped(name: String, roles: Vec<String>, tenant: Option<String>) -> Self {
        Subject {
            name,
            roles,
            tenant,
            internal: false,
        }
    }
    /// This subject as one of the process's own services, held to no
    /// property rule. Use it only where nothing read flows back to a caller.
    pub fn internal(mut self) -> Self {
        self.internal = true;
        self
    }
    pub fn is_internal(&self) -> bool {
        self.internal
    }
    /// Confine this subject to one tenant (R9).
    pub fn in_tenant(mut self, tenant: impl Into<String>) -> Self {
        self.tenant = Some(tenant.into());
        self
    }
    pub(crate) fn is_admin(&self) -> bool {
        self.roles.iter().any(|r| r == "admin")
    }
}

/// Runtime context carried by every kernel operation.
///
/// Groups identity, tenancy, and snapshot so syscalls do not accumulate a long
/// parameter list. The kernel uses `subject` (including its R9 tenant scope),
/// `snapshot`, and — for field-level crypto key derivation — `tenant`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnowledgeContext {
    pub subject: Subject,
    pub tenant: Option<String>,
    pub agent: Option<String>,
    pub reasoning_mode: Option<String>,
    pub snapshot: Option<u64>,
}

impl KnowledgeContext {
    pub fn new(subject: Subject) -> Self {
        Self {
            subject,
            tenant: None,
            agent: None,
            reasoning_mode: None,
            snapshot: None,
        }
    }

    pub fn with_tenant(mut self, tenant: impl Into<String>) -> Self {
        self.tenant = Some(tenant.into());
        self
    }

    pub fn with_agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = Some(agent.into());
        self
    }

    pub fn with_reasoning_mode(mut self, mode: impl Into<String>) -> Self {
        self.reasoning_mode = Some(mode.into());
        self
    }

    pub fn with_snapshot(mut self, snapshot: u64) -> Self {
        self.snapshot = Some(snapshot);
        self
    }
}

impl From<Subject> for KnowledgeContext {
    fn from(subject: Subject) -> Self {
        // T-66 follow-through: the Subject carries R9's tenant scope, so the
        // boundary conversion must not drop it — tools that stamp
        // metadata.tenant from context.tenant (assert/observe/…) otherwise
        // write tenantless rows for scoped sessions, which strict isolation
        // then hides from their own reads. tool_remember maps args["tenant"]
        // explicitly; this makes every other tool consistent.
        Self {
            tenant: subject.tenant.clone(),
            ..Self::new(subject)
        }
    }
}

impl From<&Subject> for KnowledgeContext {
    fn from(subject: &Subject) -> Self {
        Self {
            tenant: subject.tenant.clone(),
            ..Self::new(subject.clone())
        }
    }
}

#[derive(Clone, Debug)]
pub struct RememberRequest {
    pub context: KnowledgeContext,
    /// None => create new KO.
    pub koid: Option<KOID>,
    /// OCC guard. Create: must be None/0. Update: defaults to current head.
    pub expected_version: Option<u64>,
    /// Retried calls with the same key commit exactly once (MRFC-0011 req 10).
    pub idempotency_key: Option<String>,
    pub metadata: Metadata,
    pub properties: PropertyMap,
    pub semantic: Option<SemanticBlock>,
    pub relationships: Vec<RelationshipRef>,
    /// Create: defaults to owner=subject. Update: None keeps existing.
    pub security: Option<SecurityDescriptor>,
    pub extensions: ExtensionMap,
    pub origin: Origin,
    pub note: Option<String>,
    pub referential_policy: ReferentialPolicy,
}

impl RememberRequest {
    pub fn create(context: impl Into<KnowledgeContext>, metadata: Metadata) -> Self {
        RememberRequest {
            context: context.into(),
            koid: None,
            // insert-only semantics: conflicts deterministically if the KOID exists
            expected_version: Some(0),
            idempotency_key: None,
            metadata,
            properties: PropertyMap::new(),
            semantic: None,
            relationships: vec![],
            security: None,
            extensions: ExtensionMap::new(),
            origin: Origin::Human,
            note: None,
            referential_policy: ReferentialPolicy::default(),
        }
    }
    pub fn update(context: impl Into<KnowledgeContext>, koid: KOID, metadata: Metadata) -> Self {
        RememberRequest {
            context: context.into(),
            koid: Some(koid),
            expected_version: None,
            idempotency_key: None,
            metadata,
            properties: PropertyMap::new(),
            semantic: None,
            relationships: vec![],
            security: None,
            extensions: ExtensionMap::new(),
            origin: Origin::Human,
            note: None,
            referential_policy: ReferentialPolicy::default(),
        }
    }
}

/// The store as governance sealing reads it, inside a write.
struct SealView<'a>(&'a Kernel);

impl crate::knowledge::governance::SealReads for SealView<'_> {
    fn head(&self, koid: &KOID) -> KResult<Option<KnowledgeObject>> {
        self.0.head_object(koid)
    }

    fn referrers(&self, koid: &KOID, rel: &str) -> KResult<Vec<KOID>> {
        if rel == crate::knowledge::governance::DECIDES {
            return Ok(self
                .0
                .repo
                .latest_review_decision(koid)?
                .into_iter()
                .collect());
        }
        Ok(self
            .0
            .inbound_edges(koid, Some(rel))?
            .into_iter()
            .map(|(_, from)| from)
            .collect())
    }
}

/// Which write path a batch came through: each may write only its own reserved types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Writer {
    Plain,
    Coordination,
    /// Discovery: proposal, evidence and discovery run records.
    Discovery,
    /// Publication: ontology versions with their impact reports and decisions.
    Publication,
    /// The governance policy operations: policy versions and retirements.
    Policy,
    /// The source registry: runtime source registrations (AIKOQL-001).
    SourceRegistry,
    /// The import path: per-container freshness records (AIKOQL P1-1).
    Freshness,
    /// Batched connector imports holding an [`ImportGrant`].
    Import,
    MemoryEvidence,
}

/// A recorded source-schema commit is reserved to the connector writer or kernel maintenance.
enum SourceCommit<'a> {
    None,
    Record(&'a str),
    Other,
    NoIndex,
}

/// One operation inside a multi-object transaction.
#[derive(Clone, Debug)]
pub struct TransactionOp {
    pub context: KnowledgeContext,
    pub request: RememberRequest,
}

/// The capability to write provenance tags, passed to [`Kernel::remember_imported`]. Holding one
/// is the trust signal: no request field (origin, tags, subject) is.
#[derive(Debug)]
pub struct ImportGrant {
    _private: (),
}

/// In-process connector capability for recorded source-schema writes. The in-process
/// embedder owns the store and is trusted; network callers never receive this grant.
/// The repository gate pins its constructor to the source store.
#[derive(Debug)]
pub struct SourceSchemaGrant {
    _private: (),
}

impl SourceSchemaGrant {
    pub fn for_connector() -> Self {
        Self { _private: () }
    }
}

impl ImportGrant {
    /// For the connector importers only. `scripts/check-governance-bypass.sh` fails any call
    /// outside the allow-listed importer modules.
    pub fn for_importer() -> Self {
        ImportGrant { _private: () }
    }
}

impl TransactionOp {
    pub fn new(context: impl Into<KnowledgeContext>, request: RememberRequest) -> Self {
        TransactionOp {
            context: context.into(),
            request,
        }
    }
}

/// Compliance report for encryption audit (MRFC-0020 Phase 4).
#[derive(Clone, Debug)]
pub struct ComplianceReport {
    pub encryption_enabled: bool,
    pub policies_registered: usize,
    pub policy_types: Vec<String>,
    pub field_crypto_summary: Option<ComplianceSummary>,
}

/// MRFC-0020 Phase 4: retention evidence for the compliance evidence pack.
/// Counts of heads carrying a kernel-stamped `valid_to` horizon
/// (`remember_retained`), split by expiry against the kernel clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetentionSummary {
    /// Heads carrying EXT_VALID_TO — objects under declarative retention.
    pub retained_objects: usize,
    /// Horizons still in the future (live retention windows).
    pub live_windows: usize,
    /// Horizons at or past the kernel clock — purge-eligible under the
    /// half-open validity interval.
    pub expired: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Remembered {
    pub koid: KOID,
    pub version: u64,
    pub commit_ts: u64,
    /// P3-008 (bulk ordered-replay): the journal seq of this op's last
    /// commit event — the driver checkpoints AS_OF JOURNAL slices from it
    /// with no sleeps and no marker synthesis. An idempotent replay returns
    /// the ORIGINAL seq (recovered from the row's event refs, no storage
    /// change), so a full re-send is a byte-for-byte no-op on the journal.
    pub journal_seq: u64,
}

/// v0.3 K3: a first-class derivation request — the anti-CRUD-cosplay form of
/// "create a KO that came from other KOs" (review H6: a bare write of a
/// DERIVED_FROM edge is not a derivation).
#[derive(Clone, Debug)]
pub struct DeriveRequest {
    pub context: KnowledgeContext,
    /// Type of the derived KO.
    pub type_name: String,
    pub properties: PropertyMap,
    /// Premise KOs — all must exist and be readable; each is wired as an
    /// inbound DERIVED_FROM edge on the derived KO, so `outbound_edges(src,
    /// "derived_from")` finds every dependent (K4 invalidation input).
    pub sources: Vec<KOID>,
    /// The derivation operation (rule_fired, inference, merge, extraction…).
    pub operation: String,
    /// Who (or which agent) performed the derivation.
    pub actor: String,
    /// The model used, if the derivation was model-assisted.
    pub model: Option<String>,
    /// Human-readable justification — the WHY.
    pub reason: Option<String>,
    /// Structured evidence trail (canonical Evidence extension).
    pub evidence: Vec<crate::knowledge::evidence::Evidence>,
    /// Confidence context override; None derives a baseline from the sources.
    pub confidence: Option<ConfidenceContext>,
}

impl DeriveRequest {
    pub fn new(context: impl Into<KnowledgeContext>, type_name: impl Into<String>) -> Self {
        let ctx = context.into();
        DeriveRequest {
            context: ctx.clone(),
            type_name: type_name.into(),
            properties: PropertyMap::new(),
            sources: Vec::new(),
            operation: "derivation".into(),
            actor: ctx.subject.name,
            model: None,
            reason: None,
            evidence: Vec::new(),
            confidence: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Evolved {
    pub koid: KOID,
    pub version: u64,
    pub commit_ts: u64,
    pub state: LifecycleState,
}

/// v0.3 K1: result of an epistemic status transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EpistemicChanged {
    pub koid: KOID,
    pub version: u64,
    pub commit_ts: u64,
    pub from: EpistemicStatus,
    pub to: EpistemicStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Forgotten {
    pub koid: KOID,
    pub version: u64,
    pub commit_ts: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForgetMode {
    Tombstone,
    Erase,
}

#[derive(Clone, Debug, Default)]
pub struct PropertyFilter {
    pub type_name: Option<String>,
    pub required: Vec<(String, Value)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fusion {
    VectorOnly,
    TextOnly,
    Weighted {
        wv: f32,
        wt: f32,
    },
    Rrf {
        k0: u32,
    },
    /// Bypass indexes entirely — exact scan-and-filter (MRFC-0009 §4).
    Exact,
}

/// The default for [`Kernel::with_masked_scan_cap`]. A reader a property rule binds searches
/// without the indexes, examining each object of the scope it searches.
pub const MASKED_SCAN_CAP: usize = 100_000;

#[derive(Clone, Debug)]
pub struct SimilarityQuery {
    pub context: KnowledgeContext,
    pub filter: Option<PropertyFilter>,
    pub text: Option<String>,
    pub vector: Option<Vec<f32>>,
    /// When set, only vectors from this embedding model are considered.
    /// When `None`, all models are searched (backward-compatible).
    pub embedding_model: Option<String>,
    pub k: usize,
    pub fusion: Fusion,
}

impl SimilarityQuery {
    pub fn new(context: impl Into<KnowledgeContext>, k: usize, fusion: Fusion) -> Self {
        Self {
            context: context.into(),
            filter: None,
            text: None,
            vector: None,
            embedding_model: None,
            k,
            fusion,
        }
    }

    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        self.text = Some(text.into());
        self
    }

    pub fn with_vector(mut self, vector: Vec<f32>) -> Self {
        self.vector = Some(vector);
        self
    }

    pub fn with_filter(mut self, filter: PropertyFilter) -> Self {
        self.filter = Some(filter);
        self
    }
}

#[derive(Clone, Debug)]
pub struct ScoredKO {
    pub ko: KnowledgeObject,
    pub score: f32,
    /// Raw cosine similarity when the vector leg scored this object.
    pub vector_score: Option<f32>,
    /// Raw BM25 (when index maintainer is attached) or Jaccard text score when
    /// the text leg scored this object.
    pub text_score: Option<f32>,
    /// Staleness of any consulted index. Inc-1 computes exact inline scores
    /// over committed state, so lag is 0; async indexes (Inc-2) report real lag.
    pub index_lag_ms: u64,
}

#[derive(Clone, Debug)]
pub struct VersionRecord {
    pub version: u64,
    pub commit_ts: u64,
    pub origin: Origin,
    pub state: LifecycleState,
    /// Asserted event-time start (`extensions.valid_from`), when the version
    /// carried one — the timeline's event-time column (POC-4 S-6).
    pub valid_from: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct Lineage {
    pub koid: KOID,
    pub versions: Vec<VersionRecord>,
    pub events: Vec<KnowledgeEvent>,
}

#[derive(Clone, Debug)]
pub struct Explanation {
    pub koid: KOID,
    pub version: u64,
    pub origin: Origin,
    pub source: Option<String>,
    pub confidence: Option<f32>,
    pub verified: bool,
    /// The object's edges (rel_type, target) — named before canonical
    /// evidence existed; kept for its callers.
    pub evidence: Vec<(String, KOID)>,
    /// The canonical evidence records (EXT_EVIDENCE) this version carries.
    pub records: Vec<crate::knowledge::evidence::Evidence>,
    pub event_refs: Vec<EventRef>,
}

#[derive(Clone, Debug)]
pub struct Proof {
    pub claim: KOID,
    pub events: u64,
    pub chain_valid: bool,
    pub head_audit_hash: [u8; 32],
    /// True when all KEs carrying a version signature verified against the
    /// configured signing key (or when no signatures are present).
    pub signatures_verified: bool,
}

pub use crate::knowledge::notify::{EventFilter, SubscriptionRecord};

// ---------------------------------------------------------------------------
// Kernel
// ---------------------------------------------------------------------------

pub(crate) struct Pipeline {
    seq: u64,
    audit: [u8; 32],
    /// AG-30: the last committed event's Ed25519 audit signature — the
    /// link the next event's signature chains through.
    prev_sig: [u8; 64],
    /// T-47 atomic-pair pin: while set, every commit in this pipe reuses the
    /// pinned instant so a composite op's events share one commit time.
    /// Armed and cleared by the wrapping op before the lock releases —
    /// never observable outside it.
    pair_pin: Option<u64>,
}

pub struct Kernel {
    repo: Arc<KnowledgeRepository>,
    /// Raw store handle for keys outside the repository (encryption DEKs).
    store: Arc<dyn StorageEngine>,
    clock: Arc<dyn Clock>,
    hlc: Arc<Hlc>,
    idgen: Arc<Mutex<IdGen>>,
    pipe: Arc<Mutex<Pipeline>>,
    /// Present only on a standby. Serialize catch-up across cloned handles.
    standby_catch_up: Option<Arc<Mutex<()>>>,
    events: Arc<Mutex<EventManager>>,
    auth: Arc<RwLock<AuthManager>>,
    memory_auth_generation: Arc<AtomicU64>,
    memory_index_cache: Arc<Mutex<memory_evidence::MemoryIndexCache>>,
    memory_scope_key: Option<Arc<memory_evidence::MemoryScopeKeyConfig>>,
    memory_identity_metrics: Arc<memory_evidence::MemoryIdentityMetrics>,
    history_cursors: Arc<Mutex<history_page::HistoryCursorStore>>,
    indexes: Arc<RwLock<Option<Arc<IndexCoordinator>>>>,
    /// P5-M8 — the live property-index registry: declarations load from the
    /// catalog at open; contents replay through the async maintainer and are
    /// never persisted (idx2-007).
    pub(crate) property_indexes: Arc<RwLock<Vec<Arc<dyn Index>>>>,
    schemas: Arc<RwLock<SchemaRegistry>>,
    ontologies: Arc<RwLock<OntologyRegistry>>,
    constraint_eval: ConstraintEvaluator,
    /// Bounded in-memory ring of recorded violation events (MRFC-0060 §32
    /// diagnostics surface; P3-M5 M5a). Shared across clones, oldest evicted.
    violation_events: Arc<Mutex<VecDeque<ViolationEvent>>>,
    /// Backend-native constraint capabilities snapshot at open time (C7).
    constraint_caps: ConstraintCapabilities,
    /// The highest ontology `schema_version` this kernel writes; see `with_known_ontology_schema`.
    known_ontology_schema: u32,
    /// The highest proposal, evidence and run record `schema_version` this kernel writes.
    known_record_schema: u32,
    /// Whether an ontology save may define one relationship name on two domains.
    shared_relationship_names: bool,
    /// Whether an ontology write is decoded and validated; see `with_unvalidated_ontology_writes`.
    validate_ontology_writes: bool,
    /// False only in tests standing in for a store written before publication records existed.
    govern_ontology_writes: bool,
    /// The most objects one search may examine for a reader a property rule binds.
    masked_scan_cap: usize,
    relationships: Arc<RelationshipManager>,
    objects: Arc<ObjectManager>,
    /// Optional 32-byte HMAC-SHA256 key for at-rest version signatures.
    signing_key: Option<[u8; 32]>,
    /// AG-30: the Ed25519 signer that chains a signature onto every
    /// committed journal event (empty = no per-commit signatures).
    audit_signer: Arc<Signer>,
    /// Per-tenant quota tracking and enforcement.
    tenants: Arc<TenantManager>,
    /// Optional field-level encryption (MRFC-0020 Phase 3).
    field_crypto: Option<Arc<FieldCrypto>>,
    /// AG-13: pending recall-access counts (KOID → count since the last
    /// decay flush). Process-local by design — a restart forgets them, and
    /// salience underestimates until the next accesses (heuristic input).
    access_counts: Arc<Mutex<HashMap<KOID, u64>>>,
    /// Per-type encryption policies: type_name → which fields to encrypt.
    encryption_policies: Arc<RwLock<HashMap<String, EncryptionPolicy>>>,
    /// Decrypt-only policies for governed types, whose records written before governed writes
    /// may hold ciphertext: applied on reads, never on a write.
    legacy_decrypt: Arc<RwLock<HashMap<String, EncryptionPolicy>>>,
    /// Optional embedding provider for query-time ANN search (USING EMBEDDING).
    embedding_provider: Option<Arc<dyn EmbeddingProvider>>,
    recall_embeddings: Arc<crate::embedding::RecallEmbeddingCache>,
    /// P3-M7 — the Class-B job scheduler (MRFC-0011 §6.10–6.13): persisted
    /// job table + admission control in the raw store.
    jobs: Arc<JobScheduler>,
    /// P5-M10 transaction counters — kernel-lifetime, shared across clones.
    txn_metrics: Arc<txn::TxnMetrics>,
    /// P5-M16 — number of KOs fully materialized by `find_similar`'s top-k
    /// candidate loop (the vs_scan probe seam). Kernel-lifetime, shared.
    pub(crate) similarity_materializations: Arc<AtomicU64>,
    /// AG-20 — list positions RRF fusion examined to rank its hits (the
    /// vs_scan_007 probe seam). Kernel-lifetime, shared.
    pub(crate) fusion_rank_probes: Arc<AtomicU64>,
    /// AG-20b — committed cosine scores the vector leg computed per query
    /// (the filtered-ANN sublinearity probe seam). Kernel-lifetime, shared.
    pub(crate) vector_distance_probes: Arc<AtomicU64>,
    /// P5-M17b — parsed statistics cache (type_name → Statistics). Populated
    /// by `analyze` and by first-read misses; reads never re-walk the heads
    /// (the default query path reads statistics per query). Freshness stays
    /// watermark-judged against the journal head, so a cached row from an
    /// earlier era reads stale — never silently fresh (cbo_a06).
    pub(crate) statistics_cache: Arc<RwLock<HashMap<String, Statistics>>>,
}

fn is_source_schema_type(ty: &str) -> bool {
    ty == "aikoql:source" || ty.starts_with("aikoql:source-") || ty == "aikoql:schema-run"
}

fn is_recorded_source_type(ty: &str) -> bool {
    matches!(
        ty,
        "aikoql:source"
            | "aikoql:source-table"
            | "aikoql:schema-run"
            | "aikoql:source-profile"
            | "aikoql:source-links"
    )
}

/// REC-002: the persisted schemas. Fail closed — a corrupt schema row
/// must not silently drop constraints.
fn load_schemas(repo: &KnowledgeRepository) -> KResult<SchemaRegistry> {
    let mut schemas = SchemaRegistry::new();
    for (type_name, bytes) in repo.schema_rows()? {
        let schema = crate::knowledge::codec::decode_schema(&bytes).map_err(|e| {
            KError::Store(format!("persisted schema '{}' corrupt: {}", type_name, e))
        })?;
        schemas.register(schema);
    }
    Ok(schemas)
}

impl Kernel {
    /// Open (or create) a kernel over `store`. Recovers the journal head so a
    /// restarted kernel continues the hash chain and sequence numbers.
    /// `id_seed` namespaces this kernel's KOID id-space (encoded into every
    /// KOID); it is not cryptographic material.
    pub fn open(
        store: Arc<dyn StorageEngine>,
        clock: Arc<dyn Clock>,
        id_seed: u64,
    ) -> KResult<Self> {
        Self::open_with(store, clock, id_seed, false, None)
    }

    /// AG-30: open with the audit signer attached from the start — the
    /// catalog bootstrap commits are inside the signed stream (every event
    /// from seq 1 carries a chained signature, anchored at zeros).
    /// shortcut: a restart re-anchors the chain at zeros (`prev_sig` is not
    /// recovered from the journal head) — tighten when the verifier runs
    /// against restarted databases.
    pub fn open_signed(
        store: Arc<dyn StorageEngine>,
        clock: Arc<dyn Clock>,
        id_seed: u64,
        signer: Arc<Signer>,
    ) -> KResult<Self> {
        Self::open_with(store, clock, id_seed, false, Some(signer))
    }

    /// MRFC-0080 standby reads — open over a store the replication stream
    /// writes: no backfill, no job recovery writes, no catalog bootstrap,
    /// in-memory subscriptions only. Not a single row is written; follow
    /// the stream with `catch_up`. Promotion opens a regular kernel.
    pub fn open_standby(
        store: Arc<dyn StorageEngine>,
        clock: Arc<dyn Clock>,
        id_seed: u64,
    ) -> KResult<Self> {
        Self::open_with(store, clock, id_seed, true, None)
    }

    fn open_with(
        store: Arc<dyn StorageEngine>,
        clock: Arc<dyn Clock>,
        id_seed: u64,
        standby: bool,
        signer: Option<Arc<Signer>>,
    ) -> KResult<Self> {
        let mut repo = KnowledgeRepository::new(store.clone());
        repo.ensure_source_table_secret(standby)?;
        // R9: one-time backfill of the type index for databases created before
        // it existed. Marker makes it a no-op on every subsequent open.
        if !standby && !repo.type_index_marker()? {
            let mut batch = WriteBatch::new();
            let mut indexed = 0usize;
            for (koid, _version, ts, state) in repo.scan_heads()? {
                if state == LifecycleState::Deleted {
                    continue;
                }
                if let Some(ko) = repo.get_object_version(&koid, ts)? {
                    repo.write_type_index(
                        &mut batch,
                        ko.metadata.tenant.as_deref(),
                        &ko.metadata.type_name,
                        &koid,
                    );
                    indexed += 1;
                }
            }
            repo.put_type_index_marker(&mut batch);
            repo.write_batch(&batch)?;
            if indexed > 0 {
                eprintln!("type index: backfilled {indexed} objects");
            }
        }
        // the tenant-scoped type index, once, for stores from before it; a standby cannot write,
        // so its tenant-index reads refuse until the primary's backfill replicates
        if !standby {
            let indexed = repo.backfill_tenant_type_index()?;
            if indexed > 0 {
                eprintln!("tenant type index: backfilled {indexed} objects");
            }
            repo.backfill_mcp_lookup()?;
        }
        // Prior releases found review state by scanning every DECIDES edge.
        // Backfill the ordered decision index once, in fixed pages, before any
        // request can use it. A crash repeats idempotent puts; the marker is
        // written only after the final page. New decisions maintain it in the
        // same atomic batch as their object and relationship entries.
        if !standby && !repo.review_decision_index_marker()? {
            let mut cursor: Option<Vec<u8>> = None;
            let mut indexed = 0usize;
            loop {
                let page = repo.scan_type_page(
                    crate::knowledge::governance::DECISION_TYPE,
                    cursor.as_deref(),
                    256,
                )?;
                if page.examined == 0 {
                    break;
                }
                let mut batch = WriteBatch::new();
                for id in page.koids {
                    if let Some((_, ts, _)) = repo.get_head(&id)? {
                        if let Some(ko) = repo.get_object_version(&id, ts)? {
                            if let Some((at, targets)) =
                                crate::knowledge::governance::review_decision_index_entries(&ko)
                            {
                                for target in targets {
                                    repo.write_review_decision_index(&mut batch, &target, at, &id);
                                    indexed += 1;
                                }
                            }
                        }
                    }
                }
                repo.write_batch(&batch)?;
                cursor = page.last;
            }
            let mut batch = WriteBatch::new();
            repo.put_review_decision_index_marker(&mut batch);
            repo.write_batch(&batch)?;
            if indexed > 0 {
                eprintln!("review decision index: backfilled {indexed} entries");
            }
        }
        // AG-32: per-tenant usage comes from the store. AG-32b: a clean
        // reopen loads the persisted usage rows instead of decoding every
        // head — the watermark rides every commit batch atomically with
        // the rows, so a match means the rows are exact. Missing or stale
        // (an older binary's database, a torn row) falls back to the full
        // rebuild, which re-persists both.
        let tenants = Arc::new(TenantManager::new());
        if !standby {
            let mut rows: Option<Vec<(String, usize)>> = None;
            if let Some((s, _a, t)) = repo.journal_head()? {
                if store.get(USAGE_HEAD_KEY)?.as_deref() == Some(usage_head(s, t).as_slice()) {
                    let mut r = Vec::new();
                    let mut ok = true;
                    for (k, v) in store.scan(USAGE_PREFIX)? {
                        if k.len() <= USAGE_PREFIX.len() || v.len() != 8 {
                            ok = false;
                            break;
                        }
                        let tenant = String::from_utf8_lossy(&k[USAGE_PREFIX.len()..]).into_owned();
                        r.push((
                            tenant,
                            usize::from_le_bytes(v.as_slice().try_into().unwrap()),
                        ));
                    }
                    if ok {
                        rows = Some(r);
                    }
                }
            }
            match rows {
                Some(r) => tenants.load(r),
                None => {
                    let heads = repo.scan_heads()?;
                    tenants.rebuild(&heads, |koid, ts| {
                        repo.get_object_version(koid, ts)
                            .ok()
                            .flatten()
                            .and_then(|ko| ko.metadata.tenant)
                    });
                    let mut b = WriteBatch::new();
                    for (t, n) in tenants.usage_rows() {
                        b.put(usage_row_key(&t), n.to_le_bytes().to_vec());
                    }
                    if let Some((s, _a, t)) = repo.journal_head()? {
                        b.put(USAGE_HEAD_KEY.to_vec(), usage_head(s, t));
                    }
                    store.write_batch(&b)?;
                }
            }
        }
        let (seq, audit, last_ts) = match repo.journal_head()? {
            Some((s, a, t)) => (s, a, t),
            None => (0, [0u8; 32], 0),
        };
        let mut events = EventManager::load(&repo)?;
        events.ephemeral = standby;
        if !standby {
            repo.prepare_auth_heads()?;
        }
        let repo = Arc::new(repo);
        let auth = AuthManager::load(&repo)?;
        let relationships = Arc::new(RelationshipManager::new(repo.clone()));
        let objects = Arc::new(ObjectManager::new(repo.clone()));
        let constraint_caps = repo.constraint_capabilities();
        // REC-002: reload persisted schemas. Fail closed — a corrupt schema row
        // must not silently drop constraints.
        let schemas = Arc::new(RwLock::new(load_schemas(&repo)?));
        // P3-M7 — Class-B job scheduler (recover marks interrupted jobs; a
        // standby only reads them).
        let jobs = Arc::new(JobScheduler::recover_with(
            store.clone(),
            DEFAULT_MAX_RUNNING_JOBS,
            !standby,
        )?);
        let kernel = Kernel {
            repo,
            store,
            clock,
            hlc: Arc::new(Hlc::starting_at(last_ts)),
            idgen: Arc::new(Mutex::new({
                let mut idgen = IdGen::new(id_seed);
                if last_ts > 0 {
                    idgen.skip_past(last_ts >> 16); // the HLC packs ms << 16
                }
                idgen
            })),
            pipe: Arc::new(Mutex::new(Pipeline {
                seq,
                audit,
                prev_sig: [0u8; 64],
                pair_pin: None,
            })),
            standby_catch_up: standby.then(|| Arc::new(Mutex::new(()))),
            events: Arc::new(Mutex::new(events)),
            auth: Arc::new(RwLock::new(auth)),
            memory_auth_generation: Arc::new(AtomicU64::new(0)),
            memory_index_cache: Arc::new(Mutex::new(memory_evidence::MemoryIndexCache::default())),
            memory_scope_key: None,
            memory_identity_metrics: Arc::new(memory_evidence::MemoryIdentityMetrics::default()),
            history_cursors: Arc::new(Mutex::new(history_page::HistoryCursorStore::default())),
            indexes: Arc::new(RwLock::new(Some(IndexCoordinator::new()))),
            property_indexes: Arc::new(RwLock::new(Vec::new())),
            schemas,
            ontologies: Arc::new(RwLock::new(OntologyRegistry::empty())),
            constraint_eval: ConstraintEvaluator::new(),
            violation_events: Arc::new(Mutex::new(VecDeque::new())),
            constraint_caps,
            known_ontology_schema: crate::knowledge::ontology::SCHEMA_VERSION,
            known_record_schema: crate::knowledge::proposal::PROPOSAL_SCHEMA_VERSION,
            shared_relationship_names:
                crate::knowledge::ontology::SHARED_RELATIONSHIP_NAMES_WRITABLE,
            validate_ontology_writes: true,
            govern_ontology_writes: true,
            masked_scan_cap: MASKED_SCAN_CAP,
            relationships,
            objects,
            access_counts: Arc::new(Mutex::new(HashMap::new())),
            signing_key: None,
            // AG-30: a signer plumbed into open signs the catalog bootstrap
            // (it commits right after this literal is built).
            audit_signer: signer.unwrap_or_default(),
            tenants,
            field_crypto: None,
            encryption_policies: Arc::new(RwLock::new(HashMap::new())),
            legacy_decrypt: Arc::new(RwLock::new(HashMap::new())),
            embedding_provider: None,
            recall_embeddings: Arc::default(),
            jobs,
            txn_metrics: Arc::new(txn::TxnMetrics::default()),
            similarity_materializations: Arc::new(AtomicU64::new(0)),
            fusion_rank_probes: Arc::new(AtomicU64::new(0)),
            vector_distance_probes: Arc::new(AtomicU64::new(0)),
            statistics_cache: Arc::new(RwLock::new(HashMap::new())),
        };
        // P5-M7 — database catalog: bootstrap/migrate the catalog rows, or
        // fail the open closed on a corrupt/unsupported catalog version.
        if standby {
            crate::catalog::check(&kernel)?;
        } else {
            crate::catalog::ensure(&kernel)?;
        }
        // P5-M8 — index declarations into the live registry; a corrupt index
        // row fails the open closed (idx2-010).
        crate::catalog::load_property_indexes_with(&kernel, standby)?;
        Ok(kernel)
    }

    /// MRFC-0080 standby reads — the replication stream writes this
    /// kernel's store underneath it. Reload what `open` caches (the journal
    /// head, auth, schemas) and broadcast the events committed since, once,
    /// so subscribers (the index maintainer) follow as if they were local.
    /// Returns the journal head. Index declarations are not reloaded (a
    /// replica sees a new one at restart).
    pub fn catch_up(&self) -> KResult<u64> {
        let _catch_up = self
            .standby_catch_up
            .as_ref()
            .map(|gate| gate.lock().unwrap());
        let Some((head, audit, last_ts)) = self.repo.journal_head()? else {
            return Ok(0);
        };
        // justified: Mutex poison is unrecoverable
        let from = self.pipe.lock().unwrap().seq;
        if head <= from {
            return Ok(from);
        }
        let events = self.repo.scan_events_after(from)?;
        self.reload_replicated_metadata()?;
        self.hlc.observe(last_ts);
        {
            let mut pipe = self.pipe.lock().unwrap();
            pipe.seq = head;
            pipe.audit = audit;
        }
        let mut subscribers = self.events.lock().unwrap();
        for ke in events.iter().filter(|ke| ke.seq <= head) {
            subscribers.broadcast(ke);
        }
        Ok(head)
    }

    fn reload_replicated_metadata(&self) -> KResult<()> {
        let auth = AuthManager::load(&self.repo)?;
        let schemas = load_schemas(&self.repo)?;
        {
            let mut current = self.auth.write().unwrap();
            current.require_available()?;
            current.install_loaded(auth);
            self.memory_auth_generation.fetch_add(1, Ordering::AcqRel);
        }
        *self.schemas.write().unwrap() = schemas;
        Ok(())
    }

    fn require_replicated_head(&self, applied: (u64, [u8; 32])) -> KResult<()> {
        if self.journal_head()? != applied {
            return Err(KError::Retryable("standby is catching up".into()));
        }
        Ok(())
    }

    /// Pin the journal state for a bounded read that uses the standby's
    /// cached authorization and the live replicated store. Primary reads
    /// continue to use their existing snapshot and per-scan consistency checks.
    pub fn bounded_read_checkpoint(&self) -> KResult<Option<(u64, [u8; 32])>> {
        if self.standby_catch_up.is_none() {
            return Ok(None);
        }
        let applied = {
            let pipe = self.pipe.lock().unwrap();
            (pipe.seq, pipe.audit)
        };
        self.require_replicated_head(applied)?;
        Ok(Some(applied))
    }

    /// Enable at-rest HMAC-SHA256 version signatures. Idempotent and safe to
    /// call on a `clone_handle` before handing to another subsystem.
    pub fn with_signing_key(mut self, key: [u8; 32]) -> Self {
        self.signing_key = Some(key);
        self
    }

    /// AG-30: attach the Ed25519 audit signer — every event committed from
    /// now on carries a signature chaining to the previous one. Events
    /// committed before this call are outside the signed stream.
    pub fn with_audit_signer(mut self, signer: Arc<Signer>) -> Self {
        self.audit_signer = signer;
        self
    }

    /// AG-30: the per-commit chain link — Sign(prev event's signature ||
    /// this event's audit hash), None when no signer is attached.
    fn sign_audit_event(&self, prev_sig: &[u8; 64], audit: &[u8; 32]) -> KResult<Option<[u8; 64]>> {
        let mut msg = Vec::with_capacity(96);
        msg.extend_from_slice(prev_sig);
        msg.extend_from_slice(audit);
        self.audit_signer.sign(&msg)
    }

    /// Enable an in-memory LRU cache for heads and object versions.
    /// Only effective when called on the originally opened kernel (before any
    /// `clone_handle` shares the repository).
    /// Writes ontologies up to `schema_version` `n` instead of this build's
    /// [`SCHEMA_VERSION`](crate::knowledge::ontology::SCHEMA_VERSION). Tests use it to stand in for
    /// a newer server writing to a store that this build then opens.
    pub fn with_known_ontology_schema(mut self, n: u32) -> Self {
        self.known_ontology_schema = n;
        self
    }

    /// Writes proposal, evidence and run records up to `schema_version` `n` instead of this build's
    /// [`PROPOSAL_SCHEMA_VERSION`](crate::knowledge::proposal::PROPOSAL_SCHEMA_VERSION). Tests use
    /// it to stand in for a newer server.
    pub fn with_known_record_schema(mut self, n: u32) -> Self {
        self.known_record_schema = n;
        self
    }

    /// Sets the most objects one search may examine for a reader a property rule binds
    /// (default [`MASKED_SCAN_CAP`]).
    pub fn with_masked_scan_cap(mut self, cap: usize) -> Self {
        self.masked_scan_cap = cap;
        self
    }

    pub(crate) fn masked_scan_cap(&self) -> usize {
        self.masked_scan_cap
    }

    /// Lets ontology saves define one relationship name on two domains, instead of this build's
    /// [`SHARED_RELATIONSHIP_NAMES_WRITABLE`](crate::knowledge::ontology::SHARED_RELATIONSHIP_NAMES_WRITABLE).
    /// Tests use it to stand in for a server past that release floor.
    pub fn with_shared_relationship_names_writable(mut self, on: bool) -> Self {
        self.shared_relationship_names = on;
        self
    }

    /// Stores ontology writes without decoding or validating them. Tests use it to stand in for
    /// a store holding an ontology this build refuses (written before a check existed, restored,
    /// or replicated); the server never sets it.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn with_unvalidated_ontology_writes(mut self, on: bool) -> Self {
        self.validate_ontology_writes = !on;
        self
    }

    /// Lets plain writes store ontologies without their publication records. Tests use it to stand
    /// in for a store written before publication records existed; the server never sets it.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn with_ungoverned_ontology_writes(mut self, on: bool) -> Self {
        self.govern_ontology_writes = !on;
        self
    }

    /// The highest ontology `schema_version` this kernel writes.
    pub fn known_ontology_schema(&self) -> u32 {
        self.known_ontology_schema
    }

    pub fn with_cache(mut self, capacity: usize) -> Self {
        if let Some(repo) = Arc::get_mut(&mut self.repo) {
            repo.with_cache(capacity);
        }
        self
    }

    /// The store under the repository — the encrypted one when encryption is
    /// on — for a server's own reserved `sys/` keys outside the repository
    /// (aikoql's OAuth grants under `sys/oauth/`): written through it
    /// they are encrypted at rest, replicated, backed up and durable like
    /// the knowledge itself. The repository never reads them.
    pub fn system_store(&self) -> Arc<dyn StorageEngine> {
        self.store.clone()
    }

    /// Enable field-level encryption (MRFC-0020 Phase 3).
    /// Only effective when called on the originally opened kernel.
    /// Loads persisted wrapped DEKs from the store. Fails closed on a corrupt
    /// DEK record: continuing would mint a fresh DEK for the tenant and orphan
    /// every field-encrypted value.
    pub fn with_field_encryption(
        mut self,
        crypto: Arc<Crypto>,
        envelope: Arc<Envelope>,
    ) -> KResult<Self> {
        // Crypto-version metadata: written on first open, verified on every
        // later open. An unknown record fails closed — we never silently
        // guess key material against a different crypto scheme.
        if let Some(meta) = self.store.get(CRYPTO_META_KEY)? {
            if meta != CRYPTO_META_V1 {
                return Err(KError::Store(format!(
                    "unsupported crypto metadata version: {:?}",
                    String::from_utf8_lossy(&meta)
                )));
            }
        } else {
            let mut batch = WriteBatch::new();
            batch.put(CRYPTO_META_KEY.to_vec(), CRYPTO_META_V1.to_vec());
            self.store
                .write_batch(&batch)
                .map_err(|e| KError::Store(format!("crypto meta persist: {}", e)))?;
        }
        // AG-31: the generation that unwraps under the installed KEK wins —
        // a NEXT set that authenticates is a committed rotation interrupted
        // before its promotion (finished here); one that does not is a
        // rotation that never committed (dropped).
        let decode = |raw: &[u8]| {
            Envelope::decode_wrapped_deks(raw).map_err(|e| KError::Store(format!("DEK load: {e}")))
        };
        let next = match self.store.get(DEKS_NEXT_KEY)? {
            Some(raw) => Some(decode(&raw)?),
            None => None,
        };
        let prev_next = match self.store.get(DEKS_PREV_NEXT_KEY)? {
            Some(raw) => decode(&raw)?,
            None => Vec::new(),
        };
        let deks = match next {
            Some(n) if envelope.unwraps_all(&n) => {
                self.promote_next_deks(&n, &prev_next)?;
                n
            }
            stale => {
                if stale.is_some() {
                    let mut b = WriteBatch::new();
                    b.del(DEKS_NEXT_KEY.to_vec());
                    b.del(DEKS_PREV_NEXT_KEY.to_vec());
                    self.store.write_batch(&b)?;
                }
                match self.store.get(DEKS_STORAGE_KEY)? {
                    Some(raw) => decode(&raw)?,
                    None => Vec::new(),
                }
            }
        };
        for d in &deks {
            envelope
                .load_dek(d)
                .map_err(|e| KError::Store(format!("DEK load: {}", e)))?;
        }
        // AG-31: the previous generation (a DEK roll's decrypt fallback)
        // loads too — an unwrap failure fails closed like the current set.
        if let Some(raw) = self.store.get(DEKS_PREV_KEY)? {
            for d in decode(&raw)? {
                envelope
                    .load_prev_dek(&d)
                    .map_err(|e| KError::Store(format!("DEK load: {}", e)))?;
            }
        }
        self.field_crypto = Some(Arc::new(FieldCrypto::new(crypto, envelope)));
        Ok(self)
    }

    /// AG-31 — the field-encryption envelope (None: no field encryption).
    pub fn field_envelope(&self) -> Option<Arc<Envelope>> {
        self.field_crypto.as_ref().map(|fc| fc.envelope().clone())
    }

    /// AG-31 rotation step 3 — the next generation's wraps, durable before
    /// the KMS commits the new KEK (the previous generation rides the same
    /// batch, so both switch at the commit point).
    pub fn persist_next_deks(&self, wraps: &[WrappedDek], prev: &[WrappedDek]) -> KResult<()> {
        let mut b = WriteBatch::new();
        b.put(DEKS_NEXT_KEY.to_vec(), Envelope::encode_wrapped_deks(wraps));
        if prev.is_empty() {
            b.del(DEKS_PREV_NEXT_KEY.to_vec());
        } else {
            b.put(
                DEKS_PREV_NEXT_KEY.to_vec(),
                Envelope::encode_wrapped_deks(prev),
            );
        }
        self.store
            .write_batch(&b)
            .map_err(|e| KError::Store(format!("DEK persist: {e}")))
    }

    /// AG-31 rotation step 5 — the next generation becomes the current one
    /// (and the previous generation, if any, rides the same batch).
    pub fn promote_next_deks(&self, wraps: &[WrappedDek], prev: &[WrappedDek]) -> KResult<()> {
        let mut b = WriteBatch::new();
        b.put(
            DEKS_STORAGE_KEY.to_vec(),
            Envelope::encode_wrapped_deks(wraps),
        );
        if prev.is_empty() {
            b.del(DEKS_PREV_KEY.to_vec());
        } else {
            b.put(DEKS_PREV_KEY.to_vec(), Envelope::encode_wrapped_deks(prev));
        }
        b.del(DEKS_NEXT_KEY.to_vec());
        b.del(DEKS_PREV_NEXT_KEY.to_vec());
        self.store
            .write_batch(&b)
            .map_err(|e| KError::Store(format!("DEK persist: {e}")))
    }

    /// AG-31 — mint a new generation of data keys and re-encrypt every encrypted field under it,
    /// one committed version per object (the journal hashes the ciphertext, so re-encryption is a
    /// commit, not a rewrite). Offline: stop the server first. Every completed roll is a real
    /// rotation: the next one mints another generation. A roll whose walk did not finish (a
    /// crash) is resumed by the next run under the same generation, migrating only what is left.
    /// Every retired generation stays for the history it encrypted. Returns the number of objects
    /// re-encrypted.
    pub fn roll_field_deks(&self) -> KResult<usize> {
        self.roll_field_deks_with(|_| Ok(()))
    }

    /// [`Self::roll_field_deks`] with `after(n)` called after the walk's n-th re-encrypted
    /// object is committed: an error stops the roll there, as a crash would (tests drive the
    /// resume through it).
    pub fn roll_field_deks_with(
        &self,
        mut after: impl FnMut(usize) -> KResult<()>,
    ) -> KResult<usize> {
        let fc = self
            .field_crypto
            .clone()
            .ok_or_else(|| KError::Store("DEK roll needs field encryption enabled".into()))?;
        let e = fc.envelope();
        // A roll re-encrypts by committing a version, and only publication versions a governed
        // record: a legacy ontology goes through the migration first, its one upgrade path (no
        // generation is ever retired, so the roll could not strand it; the order keeps the
        // upgrade one-way). Only ciphertext a retained key opens counts.
        let legacy = self.governed_ciphertext()?;
        if !legacy.is_empty() {
            return Err(KError::Store(format!(
                "DEK roll refused: {} governed record(s) still hold field ciphertext from before \
                 governed writes (first: {}); run `aikoql key migrate-governed` with \
                 [encryption.legacy_decrypt] configured, then roll",
                legacy.len(),
                legacy[0].to_hex()
            )));
        }
        // The guard covers the snapshot + swap + persist only: a tenant
        // minted after the batch already encrypts under the new generation
        // (nothing of theirs to walk), and the walk takes `pipe` — holding
        // `creation` across it would invert the write path's pipe→creation
        // order.
        {
            let _guard = e.creation_guard();
            let old_wraps = e.wrapped_deks();
            if old_wraps.is_empty() {
                return Ok(0); // no tenant has an encrypted field yet
            }
            // The pending row marks a roll whose walk did not finish: resume it with the loaded
            // generations. Without it the last roll completed (or none ran), and this run is a
            // new rotation.
            if self.store.get(DEKS_ROLL_PENDING_KEY)?.is_none() {
                // the retired list, newest first: the generation retiring now, then the older ones
                let mut retired = old_wraps;
                if let Some(raw) = self.store.get(DEKS_PREV_KEY)? {
                    retired.extend(
                        Envelope::decode_wrapped_deks(&raw)
                            .map_err(|x| KError::Store(format!("DEK load: {x}")))?,
                    );
                }
                let new_wraps = e
                    .roll_deks()
                    .map_err(|x| KError::Store(format!("DEK roll: {x}")))?;
                // Every generation durable BEFORE the walk, with the pending mark: a crash
                // anywhere leaves readers with current=new and the retired ones as fallbacks, and
                // the next run resumes this walk instead of minting again.
                let mut b = WriteBatch::new();
                b.put(
                    DEKS_PREV_KEY.to_vec(),
                    Envelope::encode_wrapped_deks(&retired),
                );
                b.put(
                    DEKS_STORAGE_KEY.to_vec(),
                    Envelope::encode_wrapped_deks(&new_wraps),
                );
                b.put(DEKS_ROLL_PENDING_KEY.to_vec(), Vec::new());
                self.store
                    .write_batch(&b)
                    .map_err(|x| KError::Store(format!("DEK persist: {x}")))?;
            }
        }

        let mut migrated = 0usize;
        let policies = self.encryption_policies.read().unwrap().clone();
        for (koid, _version, ts, state) in self.scan_heads()? {
            // a tombstone is never versioned again; its ciphertext stays under a kept generation
            if state == LifecycleState::Deleted {
                continue;
            }
            let Some(mut ko) = self.repo.get_object_version(&koid, ts)? else {
                continue;
            };
            // Only connector discovery versions recorded source schemas. Retired DEKs remain
            // readable, so their ciphertext does not need a semantic revision for rotation.
            if crate::knowledge::governance::is_governed_type(&ko.metadata.type_name)
                || is_recorded_source_type(&ko.metadata.type_name)
            {
                continue;
            }
            let Some(policy) = policies.get(&ko.metadata.type_name) else {
                continue;
            };
            let tenant = ko
                .metadata
                .tenant
                .clone()
                .unwrap_or_else(|| "default".into());
            let changed = fc
                .reencrypt_fields(&tenant, &ko.metadata.type_name, &mut ko.properties, policy)
                .map_err(|x| KError::Store(format!("DEK roll: {x}")))?;
            if changed == 0 {
                continue;
            }
            // justified: Mutex poison is unrecoverable
            let mut pipe = self.pipe.lock().unwrap();
            // The walk prepared this row unlocked. A newer head has its own encryption state.
            if self.repo.get_head(&koid)? != Some((ko.version, ts, state)) {
                continue;
            }
            ko.version += 1;
            self.commit_version(
                &mut pipe,
                ko,
                EventKind::Updated,
                Origin::System,
                "system",
                Some("ag-31 dek re-encryption".into()),
                None,
                None,
                None,
                SourceCommit::None,
            )?;
            drop(pipe);
            migrated += 1;
            after(migrated)?;
        }
        // the walk is complete: the next run is a new rotation
        let mut b = WriteBatch::new();
        b.del(DEKS_ROLL_PENDING_KEY.to_vec());
        self.store
            .write_batch(&b)
            .map_err(|x| KError::Store(format!("DEK persist: {x}")))?;
        Ok(migrated)
    }

    /// Register an encryption policy for a schema type. Fields listed in the
    /// policy are encrypted on `remember` and decrypted on `get`. A governed type is refused:
    /// only publication writes it, and publication never encrypts.
    pub fn set_encryption_policy(&self, type_name: &str, policy: EncryptionPolicy) -> KResult<()> {
        if crate::knowledge::governance::is_governed_type(type_name) {
            return Err(KError::Store(format!(
                "an encryption policy is refused for the governed type {type_name:?}: only \
                 publication writes it, and publication never encrypts"
            )));
        }
        self.encryption_policies
            .write()
            .unwrap()
            .insert(type_name.to_string(), policy);
        Ok(())
    }

    /// A field policy on any type, governed ones included: the shape a release before governed
    /// writes allowed. Tests use it, with [`Self::with_ungoverned_ontology_writes`], to build the
    /// data such a release left; the server never calls it.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn set_pre_governance_policy(&self, type_name: &str, policy: EncryptionPolicy) {
        self.encryption_policies
            .write()
            .unwrap()
            .insert(type_name.to_string(), policy);
    }

    /// Register a decrypt-only policy for a governed type: its fields decrypt on `get` (records
    /// stored before governed writes went through `remember`, which encrypted them) and are never
    /// encrypted, since governed records are written only by publication.
    pub fn set_legacy_decrypt_policy(
        &self,
        type_name: &str,
        policy: EncryptionPolicy,
    ) -> KResult<()> {
        if !crate::knowledge::governance::is_governed_type(type_name) {
            return Err(KError::Store(format!(
                "a decrypt-only policy is for governed types; {type_name:?} is not one"
            )));
        }
        self.legacy_decrypt
            .write()
            .unwrap()
            .insert(type_name.to_string(), policy);
        Ok(())
    }

    /// Live legacy ontologies: governed heads of the ontology type holding field ciphertext a
    /// retained key really opens. The migration clears exactly these and the DEK roll waits for
    /// them. See [`Self::legacy_ciphertext`] for what else is reported.
    pub fn governed_ciphertext(&self) -> KResult<Vec<KOID>> {
        Ok(self.legacy_ciphertext()?.ontologies)
    }

    /// What field ciphertext from before governed writes is left in live governed heads.
    /// Detection opens each top-level `Bytes` value with an existing key (the record's tenant,
    /// then the default one a tenant-less caller used; current and every retired generation):
    /// a value that only starts like ciphertext is plaintext, so no tenant's value can block
    /// anything. A forgotten record is left out: it gets no publication, and every generation is
    /// kept, so its ciphertext stays readable.
    pub fn legacy_ciphertext(&self) -> KResult<LegacyCiphertext> {
        let mut out = LegacyCiphertext::default();
        let Some(fc) = self.field_crypto.clone() else {
            return Ok(out);
        };
        for (koid, _version, ts, state) in self.scan_heads()? {
            if state == LifecycleState::Deleted {
                continue;
            }
            let Some(ko) = self.repo.get_object_version(&koid, ts)? else {
                continue;
            };
            if !crate::knowledge::governance::is_governed_type(&ko.metadata.type_name) {
                continue;
            }
            let (opened, unopened) = legacy_fields(&fc, &ko);
            if unopened {
                out.unopened.push(koid);
            }
            if opened.is_empty() {
                continue;
            }
            if ko.metadata.type_name == crate::knowledge::ontology::ONTOLOGY_TYPE {
                out.ontologies.push(koid);
            } else {
                out.other.push(koid);
            }
        }
        Ok(out)
    }

    /// The one writer other than a person's publication that versions a governed record: each
    /// governed head still holding legacy field ciphertext is decrypted with the decrypt-only
    /// policies and republished as plaintext through `publish_ontology` (a new version, its
    /// impact report and decision, the active record moved), never bumped in place. Offline.
    /// Every record is decoded before anything is written; one that does not decode refuses the
    /// whole run. Idempotent per version: a re-run after a crash republishes what is left.
    /// Returns the number republished.
    pub fn migrate_governed_ciphertext(&self) -> KResult<usize> {
        use crate::knowledge::governance::Publication;
        let ids = self.governed_ciphertext()?;
        if ids.is_empty() {
            return Ok(0);
        }
        let fc = self.field_crypto.clone().ok_or_else(|| {
            KError::Store("the governed migration needs field encryption enabled".into())
        })?;
        let refuse = |koid: &KOID, why: &str| {
            KError::Store(format!(
                "governed migration refused, nothing written: {} {why}; name its encrypted \
                 fields under [encryption.legacy_decrypt]",
                koid.to_hex()
            ))
        };
        let legacy = self.legacy_decrypt.read().unwrap().clone();
        let mut plain = Vec::with_capacity(ids.len());
        for koid in &ids {
            let Some(mut ko) = self.head_object(koid)? else {
                continue;
            };
            if !legacy.contains_key(&ko.metadata.type_name) {
                return Err(refuse(koid, "has no decrypt-only policy"));
            }
            // exactly what detection opened, so a counted record is never stranded
            let (opened, _) = legacy_fields(&fc, &ko);
            for (field, value) in opened {
                ko.properties.insert(field, value);
            }
            plain.push(ko);
        }
        for ko in &plain {
            // the process's own service: a tenant deny on aikoql-migrate cannot block the
            // operator's migration (check_denies holds internal subjects to no deployed policy)
            let mut subject = Subject::with_roles("aikoql-migrate", &["admin"]).internal();
            if let Some(t) = &ko.metadata.tenant {
                subject = subject.in_tenant(t);
            }
            let mut ctx = KnowledgeContext::new(subject);
            ctx.tenant = ko.metadata.tenant.clone();
            let mut p = Publication::direct(
                ctx,
                Some(ko.koid),
                ko.version,
                ko.metadata.clone(),
                ko.properties.clone(),
            );
            p.security = Some(ko.security.clone());
            p.note = Some("legacy field encryption removed".into());
            p.decision.rationale = Some(
                "aikoql key migrate-governed: the content is unchanged; field ciphertext written \
                 before governed writes is replaced by its plaintext"
                    .into(),
            );
            // the migration does not walk the dependents
            p.dependents_truncated = true;
            p.idempotency_key = Some(format!(
                "legacy-decrypt:{}:{}",
                ko.koid.to_hex(),
                ko.version
            ));
            self.publish_ontology(p)?;
        }
        Ok(plain.len())
    }

    /// Field-level decryption on a read: the type's policy under the reader's tenant, then a
    /// governed type's decrypt-only policy under the tenant the record was written in.
    fn decrypt_read(
        &self,
        fc: &FieldCrypto,
        ctx_tenant: Option<&str>,
        ko: &mut KnowledgeObject,
    ) -> KResult<()> {
        let ty = ko.metadata.type_name.clone();
        if let Some(policy) = self.encryption_policies.read().unwrap().get(&ty) {
            // An unscoped admin can read a tenant object. Its field key follows the
            // stored object's tenant, not the reader's (possibly absent) scope.
            let tenant = ko.metadata.tenant.as_deref().unwrap_or("default");
            if let Err(primary_error) = fc.decrypt_fields(tenant, &ty, &mut ko.properties, policy) {
                // Earlier releases encrypted under the writer's scope. An
                // unscoped admin could write tenant metadata with the default
                // key. Try only keys that authenticated the stored ciphertext;
                // corruption still fails the read.
                let prior = ctx_tenant.unwrap_or("default");
                let candidates = [tenant, prior, "default"];
                let mut recovered = false;
                for field in &policy.fields {
                    let Some(Value::Bytes(bytes)) = ko.properties.get(field) else {
                        continue;
                    };
                    if bytes.first() != Some(&0x01) {
                        continue;
                    }
                    let value = fc
                        .open_field(&candidates, field, bytes)
                        .ok_or_else(|| KError::Store(format!("field decrypt: {primary_error}")))?;
                    ko.properties.insert(field.clone(), value);
                    recovered = true;
                }
                if !recovered {
                    return Err(KError::Store(format!("field decrypt: {primary_error}")));
                }
            }
        }
        if let Some(policy) = self.legacy_decrypt.read().unwrap().get(&ty) {
            let tenants = legacy_tenants(ko);
            let tenants: Vec<&str> = tenants.iter().map(String::as_str).collect();
            for field in &policy.fields {
                let Some(Value::Bytes(b)) = ko.properties.get(field) else {
                    continue;
                };
                if b.first() != Some(&0x01) {
                    continue; // plaintext
                }
                let value = fc.open_field(&tenants, field, b).ok_or_else(|| {
                    KError::Store(format!(
                        "field decrypt: {field} of {} opens under no retained key",
                        ko.koid.to_hex()
                    ))
                })?;
                ko.properties.insert(field.clone(), value);
            }
        }
        Ok(())
    }

    /// Remove an encryption policy.
    pub fn remove_encryption_policy(&self, type_name: &str) {
        self.encryption_policies.write().unwrap().remove(type_name);
    }

    /// Generate a compliance report for encryption audit (MRFC-0020 Phase 4).
    /// Returns encryption status, policy inventory, and key audit event counts.
    pub fn compliance_report(&self) -> KResult<ComplianceReport> {
        let pol_count = self.encryption_policies.read().unwrap().len();
        let pol_types: Vec<String> = self
            .encryption_policies
            .read()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        let summary = self.field_crypto.as_ref().map(|fc| fc.compliance_summary());
        Ok(ComplianceReport {
            encryption_enabled: self.field_crypto.is_some(),
            policies_registered: pol_count,
            policy_types: pol_types,
            field_crypto_summary: summary.transpose().unwrap_or(None),
        })
    }

    /// Retention evidence (MRFC-0020 Phase 4): count the kernel-stamped
    /// `valid_to` horizons across all heads, split by expiry. Reads heads
    /// raw (no ACL) — this is auditor evidence, gated at the tool layer.
    pub fn retention_summary(&self) -> KResult<RetentionSummary> {
        let now = self.clock_now();
        let mut summary = RetentionSummary {
            retained_objects: 0,
            live_windows: 0,
            expired: 0,
        };
        for (koid, _version, _ts, _state) in self.scan_heads()? {
            let Some(ko) = self.head_object(&koid)? else {
                continue;
            };
            let Some(valid_to) = ko.valid_to() else {
                continue;
            };
            summary.retained_objects += 1;
            if valid_to > now {
                summary.live_windows += 1;
            } else {
                summary.expired += 1;
            }
        }
        Ok(summary)
    }

    pub fn new_koid(&self) -> KOID {
        self.idgen.lock().unwrap().next(self.clock.millis())
    }

    /// Current read timestamp (snapshot isolation anchor, MRFC-0001 §8).
    pub fn snapshot(&self) -> u64 {
        self.hlc.current()
    }

    /// Shared-state handle for auxiliary subsystems (e.g. index maintainer
    /// threads). All pipeline state is shared — commits stay single-writer.
    pub fn clone_handle(&self) -> Kernel {
        Kernel {
            repo: self.repo.clone(),
            store: self.store.clone(),
            clock: self.clock.clone(),
            hlc: self.hlc.clone(),
            idgen: self.idgen.clone(),
            pipe: self.pipe.clone(),
            standby_catch_up: self.standby_catch_up.clone(),
            events: self.events.clone(),
            auth: self.auth.clone(),
            memory_auth_generation: self.memory_auth_generation.clone(),
            memory_index_cache: self.memory_index_cache.clone(),
            memory_scope_key: self.memory_scope_key.clone(),
            memory_identity_metrics: self.memory_identity_metrics.clone(),
            history_cursors: self.history_cursors.clone(),
            indexes: self.indexes.clone(),
            property_indexes: self.property_indexes.clone(),
            schemas: self.schemas.clone(),
            ontologies: self.ontologies.clone(),
            constraint_eval: self.constraint_eval.clone(),
            violation_events: self.violation_events.clone(),
            constraint_caps: self.constraint_caps,
            known_ontology_schema: self.known_ontology_schema,
            known_record_schema: self.known_record_schema,
            shared_relationship_names: self.shared_relationship_names,
            validate_ontology_writes: self.validate_ontology_writes,
            govern_ontology_writes: self.govern_ontology_writes,
            masked_scan_cap: self.masked_scan_cap,
            relationships: self.relationships.clone(),
            objects: self.objects.clone(),
            access_counts: self.access_counts.clone(),
            signing_key: self.signing_key,
            audit_signer: self.audit_signer.clone(),
            tenants: self.tenants.clone(),
            field_crypto: self.field_crypto.clone(),
            encryption_policies: self.encryption_policies.clone(),
            legacy_decrypt: self.legacy_decrypt.clone(),
            embedding_provider: self.embedding_provider.clone(),
            recall_embeddings: self.recall_embeddings.clone(),
            jobs: self.jobs.clone(),
            txn_metrics: self.txn_metrics.clone(),
            similarity_materializations: self.similarity_materializations.clone(),
            fusion_rank_probes: self.fusion_rank_probes.clone(),
            vector_distance_probes: self.vector_distance_probes.clone(),
            statistics_cache: self.statistics_cache.clone(),
        }
    }
}

/// P3-M7 — a shared-handle clone for job workers (delegates to
/// `clone_handle`, which shares every subsystem).
impl Clone for Kernel {
    fn clone(&self) -> Self {
        self.clone_handle()
    }
}

impl Kernel {
    /// Attach an index maintainer; `find_similar` routes through it afterwards.
    /// The coordinator stores it WEAKLY (P5-M18): the caller must keep the
    /// `Arc` alive for the indexes to live — the maintainer's thread holds a
    /// kernel clone, so a strong edge here would never drop on either side.
    pub fn attach_indexes(&self, m: Arc<dyn crate::index::IndexMaintainerApi>) {
        *self.indexes.write().unwrap() = Some(IndexCoordinator::with_maintainer(m));
    }

    /// P5-M22: upgrade the coordinator's weak maintainer edge — the
    /// production accessor for hosts and tools. The host owns the strong
    /// Arc (SDK `Aikoql.maintainer`, MCP `DatabaseContext`); a dead
    /// maintainer degrades to the exact path (P5-M18).
    pub fn index_maintainer(&self) -> Option<Arc<dyn crate::index::IndexMaintainerApi>> {
        self.indexes
            .read()
            .unwrap()
            .as_ref()
            .and_then(|c| c.maintainer())
            .and_then(|w| w.upgrade())
    }

    /// Builder: attach an embedding provider for query-time ANN search
    /// (`MATCH ... USING EMBEDDING`).  Call after `Kernel::open()`.
    pub fn with_embedding_provider(mut self, p: Arc<dyn EmbeddingProvider>) -> Self {
        self.embedding_provider = Some(p);
        self.recall_embeddings = Arc::default();
        self
    }

    /// The configured embedding model's identity, when the provider can name it.
    pub fn embedding_identity(&self) -> Option<String> {
        self.embedding_provider
            .as_ref()
            .map(|p| p.identity())
            .filter(|i| !i.is_empty())
    }

    /// Embed query text using the configured provider.  Returns
    /// `UnsupportedOperation` when no provider is wired.
    pub fn embed_text(&self, text: &str, model: Option<&str>) -> KResult<Vec<f32>> {
        match &self.embedding_provider {
            Some(p) => p.embed(text, model),
            None => Err(KError::UnsupportedOperation(
                "no embedding provider configured — run `aikoql model install` for offline \
                 embeddings or set --embedding-provider openai"
                    .into(),
            )),
        }
    }

    /// Reuse a query embedding within the same provider installation and caller run.
    pub fn embed_recall_text(
        &self,
        subject: &Subject,
        run: Option<&str>,
        query: &str,
    ) -> KResult<Vec<f32>> {
        let key = run
            .filter(|run| !run.is_empty() && run.len() <= 256)
            .filter(|_| {
                query.len() <= 4096
                    && subject.name.len() <= 256
                    && subject
                        .tenant
                        .as_ref()
                        .is_none_or(|tenant| tenant.len() <= 256)
            })
            .and_then(|run| {
                self.embedding_identity()
                    .filter(|model| model.len() <= 256)
                    .map(|model| crate::embedding::RecallEmbeddingKey {
                        tenant: subject.tenant.clone(),
                        subject: subject.name.clone(),
                        run: run.into(),
                        model,
                        query: sha256(query.as_bytes()),
                    })
            });
        if let Some(vector) = key.as_ref().and_then(|key| self.recall_embeddings.get(key)) {
            return Ok(vector);
        }
        let vector = self.embed_text(query, None)?;
        if let Some(key) = key {
            self.recall_embeddings.insert(key, &vector);
        }
        Ok(vector)
    }

    /// Register a schema for automatic validation on `remember`.
    /// Persisted as a reserved row (REC-002) so backup/restore preserves
    /// constraints. A store failure leaves the registry unchanged.
    pub fn register_schema(&self, schema: Schema) -> KResult<()> {
        let bytes = crate::knowledge::codec::encode_schema(&schema);
        let mut batch = WriteBatch::new();
        self.repo
            .put_schema_row(&mut batch, &schema.type_name, &bytes);
        self.repo.write_batch(&batch)?;
        self.schemas.write().unwrap().register(schema);
        Ok(())
    }

    /// Register an ontology for relationship validation (MRFC-0060 Phase C3).
    pub fn register_ontology(&self, registry: OntologyRegistry) {
        *self.ontologies.write().unwrap() = registry;
    }

    /// Validate that existing data satisfies a proposed new schema (MRFC-0060 AC-22).
    ///
    /// Scans all committed objects of `new_schema.type_name` and runs every
    /// constraint (domain, check, unique) against each one.  Returns violations
    /// Record detected violations on the in-memory diagnostics ring
    /// (MRFC-0060 §32; P3-M5 M5a — oldest evicted past 256 entries).
    fn record_events<I>(&self, events: I)
    where
        I: IntoIterator<Item = ViolationEvent>,
    {
        let mut ring = self.violation_events.lock().unwrap();
        for v in events {
            if ring.len() >= 256 {
                ring.pop_front();
            }
            ring.push_back(v);
        }
    }

    /// Snapshot of the violation-event ring (MRFC-0060 §32 diagnostics surface).
    pub fn violation_events(&self) -> Vec<ViolationEvent> {
        self.violation_events
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect()
    }

    /// Snapshot of the incremental constraint-evaluation counters (MRFC-0060 §36–37).
    pub fn constraint_stats(&self) -> ConstraintEvalStats {
        self.constraint_eval.stats()
    }

    /// keyed by KOID so the caller can decide whether to proceed with the migration.
    pub fn validate_schema_migration(
        &self,
        _subject: &Subject,
        new_schema: &Schema,
    ) -> KResult<Vec<crate::kom::ConstraintViolation>> {
        let mut violations: Vec<crate::kom::ConstraintViolation> = Vec::new();
        let heads = self.objects.scan_heads()?;
        for (hkoid, _version, _ts, state) in &heads {
            if *state == crate::kom::LifecycleState::Deleted {
                continue;
            }
            let Some(existing) = self.objects.get(hkoid)? else {
                continue;
            };
            if existing.metadata.type_name != new_schema.type_name {
                continue;
            }
            let result = self.constraint_eval.evaluate_full(
                new_schema,
                &existing.properties,
                None,
                Some(*hkoid),
                None,
            );
            self.record_events(
                result
                    .violations
                    .iter()
                    .chain(result.warnings.iter())
                    .cloned(),
            );
            for v in result.violations {
                violations.push(v);
            }
            for w in result.warnings {
                violations.push(w);
            }
        }
        Ok(violations)
    }

    /// Apply a schema migration atomically (EVO-003 apply/migrate op).
    ///
    /// Every live object of `migration.schema.type_name` not yet stamped with
    /// the target version is rewritten: property transforms are applied, the
    /// `schema_version` stamp is bumped, and the batch commits through
    /// `transact` (per-object authz via the existing write path, OCC on every
    /// head, schema + constraint validation against the NEW schema). The
    /// target schema row commits in the SAME engine batch as the data rows
    /// (SCHEMA-006: no hybrid window). After a write error the durable
    /// schema row determines the registry version.
    ///
    /// Deterministic version gate: the new version must be prev+1, or — for an
    /// identical re-apply (idempotent retry) — equal to prev with the exact
    /// same schema. Warnings from constraint evaluation do not block; errors
    /// do (pre-validated on the transformed view, because `transact` skips
    /// check evaluation on empty write-sets).
    pub fn apply_schema_migration(
        &self,
        subject: &Subject,
        migration: &SchemaMigration,
    ) -> KResult<MigrationReport> {
        let new_schema = &migration.schema;
        let prev = {
            let schemas = self.schemas.read().unwrap();
            match schemas.get(&new_schema.type_name) {
                Some(s) => s.clone(),
                None => {
                    return Err(KError::InvalidSchema(format!(
                        "no schema registered for type '{}' — register an initial schema before migrating",
                        new_schema.type_name
                    )));
                }
            }
        };
        let new_version = new_schema.schema_version;
        if new_version != prev.schema_version + 1
            && (new_version != prev.schema_version || *new_schema != prev)
        {
            return Err(KError::InvalidSchema(format!(
                "schema migration for '{}' must bump version {} -> {}",
                new_schema.type_name, prev.schema_version, new_version
            )));
        }

        let heads = self.objects.scan_heads()?;
        let mut ops = Vec::new();
        let mut scanned = 0usize;
        let mut already_at_target = 0usize;
        for (hkoid, _version, _ts, state) in &heads {
            if *state == LifecycleState::Deleted {
                continue;
            }
            let Some(head) = self.objects.get(hkoid)? else {
                continue;
            };
            if head.metadata.type_name != new_schema.type_name {
                continue;
            }
            scanned += 1;
            if head.metadata.schema_version == new_version {
                already_at_target += 1;
                continue;
            }
            let mut props = head.properties.clone();
            for t in &migration.transforms {
                match t {
                    PropertyTransform::Rename { from, to } => match props.remove(from) {
                        Some(v) => {
                            props.insert(to.clone(), v);
                        }
                        None => {
                            return Err(KError::InvalidObject(format!(
                                "rename transform: property '{}' missing on {}",
                                from, hkoid
                            )));
                        }
                    },
                    PropertyTransform::SetDefault { property, value } => {
                        if !props.contains_key(property) {
                            props.insert(property.clone(), value.clone());
                        }
                    }
                }
            }
            // Pre-validate the transformed view against the new schema's
            // constraints (check/domain) — transact skips these on empty
            // write-sets, so a migration must evaluate them explicitly.
            let result =
                self.constraint_eval
                    .evaluate_full(new_schema, &props, None, Some(*hkoid), None);
            self.record_events(
                result
                    .violations
                    .iter()
                    .chain(result.warnings.iter())
                    .cloned(),
            );
            if !result.violations.is_empty() {
                return Err(KError::InvalidSchema(format!(
                    "schema migration of '{}' would violate constraints on {}: {}",
                    new_schema.type_name, hkoid, result.violations[0].message
                )));
            }
            let mut meta = head.metadata.clone();
            meta.schema_version = new_version;
            let mut req = RememberRequest::update(subject.clone(), *hkoid, meta);
            req.expected_version = Some(head.version);
            req.properties = props;
            // preserve everything the migration does not touch
            req.semantic = head.semantic.clone();
            req.relationships = head.relationships.clone();
            req.extensions = head.extensions.clone();
            req.origin = head.lifecycle.origin.clone();
            req.note = Some(format!(
                "schema migration {} -> {}",
                prev.schema_version, new_version
            ));
            ops.push(TransactionOp::new(subject.clone(), req));
        }
        let migrated = ops.len();

        // Validate against the staged schema. OCC rechecks the transformed heads
        // before persisting the schema row and data in the same commit.
        self.schemas.write().unwrap().register(new_schema.clone());
        if let Err(error) = self.transact_with_schema_row(ops, Some(new_schema)) {
            let _pipe = self.pipe.lock().unwrap();
            let recovery = {
                let mut schemas = self.schemas.write().unwrap();
                self.repo.schema_row(&new_schema.type_name).and_then(|row| {
                    let bytes = row
                        .ok_or_else(|| KError::Store("the durable schema row is missing".into()))?;
                    let schema = codec::decode_schema(&bytes)?;
                    if schema.type_name != new_schema.type_name {
                        return Err(KError::Codec(
                            "the durable schema names a different type".into(),
                        ));
                    }
                    schemas.register(schema);
                    Ok(())
                })
            };
            if let Err(probe_error) = recovery {
                self.fence_unconfirmed_commit(&mut self.auth.write().unwrap());
                return Err(KError::Store(format!(
                    "schema migration outcome is unknown: {probe_error}"
                )));
            }
            return Err(error);
        }
        Ok(MigrationReport {
            scanned,
            migrated,
            already_at_target,
        })
    }

    /// Version payload access for index maintenance (internal; bypasses ACL).
    #[doc(hidden)]
    pub fn raw_object_at(&self, koid: &KOID, commit_ts: u64) -> KResult<Option<KnowledgeObject>> {
        self.object_at(koid, commit_ts)
    }

    // ---- internal read helpers -------------------------------------------

    pub(crate) fn head_object(&self, koid: &KOID) -> KResult<Option<KnowledgeObject>> {
        self.objects.get(koid)
    }

    pub(crate) fn object_at(&self, koid: &KOID, snap_ts: u64) -> KResult<Option<KnowledgeObject>> {
        self.objects.get_at(koid, snap_ts)
    }

    /// P5-M16 — slim read for the vector leg of `find_similar`: the same
    /// predecessor walk as `object_at` but only the scoring-relevant fields
    /// are decoded (see `ScoringRecord`).
    pub(crate) fn object_scoring(
        &self,
        koid: &KOID,
        snap_ts: u64,
        required: &[String],
    ) -> KResult<Option<ScoringRecord>> {
        self.objects.get_scoring(koid, snap_ts, required)
    }

    pub fn scan_heads(&self) -> KResult<Vec<(KOID, u64, u64, LifecycleState)>> {
        self.objects.scan_heads()
    }

    /// `(koid, head_state)` for every object indexed under `type_name` in `subject`'s scope
    /// (R9, `koids_for`). Type-scoped similarity search iterates this instead of all heads.
    pub(crate) fn heads_of_type(
        &self,
        subject: &Subject,
        type_name: &str,
    ) -> KResult<Vec<(KOID, LifecycleState)>> {
        let mut out = Vec::new();
        for koid in self.koids_for(subject, type_name)? {
            let Some((_version, _ts, state)) = self.repo.get_head(&koid)? else {
                continue; // head erased under a stale index entry
            };
            out.push((koid, state));
        }
        Ok(out)
    }

    /// The properties of `type_name` in `tenant` that `subject` may not read
    /// (a deployed property rule). Empty when no rule applies.
    pub fn property_mask(
        &self,
        subject: &Subject,
        tenant: Option<&str>,
        type_name: &str,
    ) -> KResult<PropertyMask> {
        Ok(self
            .auth
            .read()
            .unwrap()
            .property_mask(subject, tenant, type_name))
    }

    /// Strict property mask matching `refuse_hidden_plan`: when `tenant` is `None`,
    /// unions rules across every tenant so an unscoped caller never bypasses tenant rules.
    pub fn property_mask_strict(
        &self,
        subject: &Subject,
        tenant: Option<&str>,
        type_name: &str,
    ) -> KResult<PropertyMask> {
        let mut masker = self.masker(subject);
        Ok(match tenant {
            Some(tn) => masker.mask_of(Some(tn), type_name).clone(),
            None => masker.mask_in_any_tenant(type_name),
        })
    }

    /// Enforce kernel ACL and `Deny` policies for `Action::Read` on a single object.
    pub fn authorize_read_object(&self, subject: &Subject, ko: &KnowledgeObject) -> KResult<()> {
        self.auth
            .read()
            .unwrap()
            .authorize(subject, ko, Action::Read)
    }

    /// A query may not name a property a rule hides from its subject — to
    /// filter, sort, group, aggregate, join or return it. Masking rows is not
    /// enough: an index narrows the scan before a row is masked, and a filter
    /// or an aggregate answers from the hidden values. Decided on the plan's
    /// names alone. A subject with no tenant is held to every tenant's rules.
    pub fn refuse_hidden_plan<'a>(
        &self,
        ops: impl IntoIterator<Item = &'a crate::ir::IrOp>,
    ) -> KResult<()> {
        use crate::ir::{IrOp, Predicate};
        fn walk(p: &Predicate, out: &mut Vec<String>) {
            match p {
                Predicate::Cmp { property, .. } => out.push(property.clone()),
                Predicate::And(a, b) | Predicate::Or(a, b) => {
                    walk(a, out);
                    walk(b, out);
                }
            }
        }
        let mut scan = None;
        let mut types: Vec<&str> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        for op in ops {
            match op {
                IrOp::Scan {
                    type_name,
                    subject,
                    roles,
                    tenant,
                } => {
                    scan.get_or_insert((subject, roles, tenant));
                    types.push(type_name);
                }
                IrOp::Filter { predicates } => predicates.iter().for_each(|p| walk(p, &mut names)),
                IrOp::Project { fields } => names.extend(fields.iter().cloned()),
                IrOp::Sort { keys } => names.extend(keys.iter().map(|k| k.field.clone())),
                IrOp::Aggregate { keys, aggs } => {
                    names.extend(keys.iter().cloned());
                    names.extend(aggs.iter().filter_map(|a| a.field.clone()));
                }
                IrOp::Join {
                    right_type,
                    on_left,
                    on_right,
                    also,
                    ..
                } => {
                    types.push(right_type);
                    names.push(on_left.clone());
                    names.push(on_right.clone());
                    for side in also {
                        types.push(&side.right_type);
                        names.push(side.on_right.clone());
                    }
                }
                _ => {}
            }
        }
        let Some((name, roles, tenant)) = scan else {
            return Ok(());
        };
        let roles: Vec<&str> = roles.iter().map(String::as_str).collect();
        let mut subject = Subject::with_roles(name, &roles);
        if let Some(t) = tenant {
            subject = subject.in_tenant(t);
        }
        let mut masker = self.masker(&subject);
        for t in types {
            let mask = match tenant {
                Some(tn) => masker.mask_of(Some(tn), t).clone(),
                None => masker.mask_in_any_tenant(t),
            };
            let mut hidden: Vec<String> = names.iter().filter(|n| mask.hides(n)).cloned().collect();
            if !hidden.is_empty() {
                hidden.sort();
                hidden.dedup();
                return Err(KError::PropertyDenied {
                    subject: subject.name.clone(),
                    type_name: t.to_string(),
                    properties: hidden,
                });
            }
        }
        Ok(())
    }

    /// Objects masked while answering since this kernel opened: a search or
    /// filtered scan masks every object it considers, not only those returned.
    pub fn masked_objects_served(&self) -> u64 {
        self.auth.read().unwrap().masked_objects_served()
    }

    /// One read call's mask (see `Masker`); apply it to everything the call
    /// returns, after the access check.
    pub(crate) fn masker(&self, subject: &Subject) -> Masker {
        self.auth.read().unwrap().masker(subject)
    }

    /// Whether any property rule binds `subject`. The audit chain head commits
    /// to every payload, so a server withholds it from such a reader (as
    /// `prove` does), whatever route would hand it out.
    pub fn reader_bound(&self, subject: &Subject) -> bool {
        self.masker(subject).binds()
    }

    pub(crate) fn check_access(
        &self,
        subject: &Subject,
        ko: &KnowledgeObject,
        action: Action,
    ) -> KResult<()> {
        self.auth.read().unwrap().authorize(subject, ko, action)
    }

    /// P5-M16 — the ACL pre-filter on the slim scoring record (same decision,
    /// KO parts only). The full-KO `check_access` on the materialized top-k
    /// stays the committed-bytes authority.
    pub(crate) fn check_access_parts(
        &self,
        subject: &Subject,
        rec: &ScoringRecord,
        action: Action,
    ) -> KResult<()> {
        self.auth.read().unwrap().authorize_parts(
            subject,
            &rec.tenant,
            rec.koid,
            &rec.security,
            &rec.type_name,
            action,
        )
    }

    /// P5-M16 probe — how many KOs `find_similar` fully materialized since
    /// open (the vs_scan observability seam).
    pub fn similarity_materializations(&self) -> u64 {
        self.similarity_materializations.load(Ordering::Relaxed)
    }

    /// AG-20 probe — list positions RRF fusion examined since open.
    pub fn fusion_rank_probes(&self) -> u64 {
        self.fusion_rank_probes.load(Ordering::Relaxed)
    }

    /// AG-20b probe — committed cosine scores the vector leg computed since
    /// open (one per candidate distance).
    pub fn vector_distance_probes(&self) -> u64 {
        self.vector_distance_probes.load(Ordering::Relaxed)
    }

    pub(crate) fn accessible_objects(
        &self,
        subject: &Subject,
        type_name: Option<&str>,
    ) -> KResult<Vec<KnowledgeObject>> {
        // R9: with a type filter, walk the type index; without one, fall back
        // to the full head scan (no narrower scope to seek).
        let mut masker = self.masker(subject);
        let Some(tn) = type_name else {
            let mut out = Vec::new();
            for (koid, _version, _ts, state) in self.repo.scan_heads()? {
                if state == LifecycleState::Deleted {
                    continue;
                }
                let Some(mut ko) = self.head_object(&koid)? else {
                    continue;
                };
                if self
                    .auth
                    .read()
                    .unwrap()
                    .authorize(subject, &ko, Action::Read)
                    .is_err()
                {
                    continue;
                }
                masker.apply(&mut ko);
                out.push(ko);
            }
            return Ok(out);
        };
        let mut out = Vec::new();
        for koid in self.koids_for(subject, tn)? {
            let Some(mut ko) = self.head_object(&koid)? else {
                continue;
            };
            if ko.metadata.type_name != tn {
                continue; // stale index entry (type changed after indexing)
            }
            if ko.lifecycle.state == LifecycleState::Deleted {
                continue;
            }
            if self
                .auth
                .read()
                .unwrap()
                .authorize(subject, &ko, Action::Read)
                .is_err()
            {
                continue;
            }
            masker.apply(&mut ko);
            out.push(ko);
        }
        Ok(out)
    }

    // ---- verify (MRFC-0011 §6.8) ------------------------------------------

    fn stage_auth_change(
        &self,
        batch: &mut WriteBatch,
        changes: &mut BTreeMap<KOID, Option<KnowledgeObject>>,
        ko: &KnowledgeObject,
        previous: Option<&KnowledgeObject>,
    ) {
        if is_auth_type(&ko.metadata.type_name) && ko.lifecycle.state != LifecycleState::Deleted {
            self.repo.put_auth_head(batch, ko);
            changes.insert(ko.koid, Some(ko.clone()));
        } else if previous.is_some_and(|head| is_auth_type(&head.metadata.type_name)) {
            self.repo.delete_auth_head(batch, &ko.koid);
            changes.insert(ko.koid, None);
        }
    }

    fn fence_unconfirmed_commit(&self, auth: &mut AuthManager) {
        auth.mark_unavailable();
        self.memory_auth_generation.fetch_add(1, Ordering::AcqRel);
    }

    /// The writer lock covers the predecessor check, local write, and outcome probe.
    /// A returned acknowledgement error still requires the caller to publish the commit.
    fn write_journal_batch(
        &self,
        pipe: &Pipeline,
        batch: &mut WriteBatch,
        changes: &BTreeMap<KOID, Option<KnowledgeObject>>,
    ) -> KResult<Option<KError>> {
        self.auth.read().unwrap().require_available()?;
        let loaded = if changes.is_empty() {
            None
        } else {
            Some(AuthManager::load_replacing(&self.repo, changes, batch)?)
        };
        let previous = self.repo.journal_predecessor(pipe.seq, pipe.audit)?;
        self.repo.advance_mcp_lookup(batch, previous.as_deref())?;
        let current = loaded.as_ref().map(|_| self.auth.write().unwrap());
        let acknowledgement_error = match self.repo.write_batch(batch) {
            Ok(()) => None,
            Err(error) => {
                match self
                    .repo
                    .batch_journal_committed(batch, previous.as_deref())
                {
                    Ok(true) => Some(error),
                    Ok(false) => return Err(error),
                    Err(probe_error) => {
                        let mut auth = current.unwrap_or_else(|| self.auth.write().unwrap());
                        self.fence_unconfirmed_commit(&mut auth);
                        return Err(KError::Store(format!(
                            "journal commit outcome is unknown: {probe_error}"
                        )));
                    }
                }
            }
        };
        if let (Some(mut auth), Some(loaded)) = (current, loaded) {
            auth.install_loaded(loaded);
            self.memory_auth_generation.fetch_add(1, Ordering::AcqRel);
        }
        Ok(acknowledgement_error)
    }

    pub fn verify(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koid: &KOID,
        action: Action,
    ) -> KResult<()> {
        let ctx = ctx.into();
        match self.head_object(koid)? {
            Some(ko) => self
                .auth
                .read()
                .unwrap()
                .authorize(&ctx.subject, &ko, action),
            None => {
                if action == Action::Write {
                    Ok(())
                } else {
                    Err(KError::NotFound(*koid))
                }
            }
        }
    }

    // ---- shared commit machinery -------------------------------------------

    fn check_managed_memory_identity(
        &self,
        previous: Option<&KnowledgeObject>,
        next: &KnowledgeObject,
    ) -> KResult<()> {
        let marker = KnowledgeObject::EXT_MANAGED_MEMORY_PROJECTION;
        let Some(previous) =
            previous.filter(|ko| ko.extensions.get(marker) == Some(&Value::Bool(true)))
        else {
            return Ok(());
        };
        let invalid = || KError::InvalidObject("managed memory identity is immutable".into());
        if previous.metadata.type_name != next.metadata.type_name
            || previous.metadata.tenant != next.metadata.tenant
            || previous.security.owner != next.security.owner
            || next.extensions.get(marker) != Some(&Value::Bool(true))
        {
            return Err(invalid());
        }
        if previous.properties.get("name") == next.properties.get("name") {
            return Ok(());
        }
        let Some(field_crypto) = &self.field_crypto else {
            return Err(invalid());
        };
        let name = |ko: &KnowledgeObject| -> KResult<String> {
            let mut decoded = ko.clone();
            self.decrypt_read(field_crypto, ko.metadata.tenant.as_deref(), &mut decoded)?;
            match decoded.properties.remove("name") {
                Some(Value::Text(name)) => Ok(name),
                _ => Err(invalid()),
            }
        };
        if name(previous)? != name(next)? {
            return Err(invalid());
        }
        Ok(())
    }

    /// Append one version + one KE atomically. Caller holds `pipe` lock.
    fn commit_version(
        &self,
        pipe: &mut Pipeline,
        mut ko: KnowledgeObject,
        kind: EventKind,
        origin: Origin,
        actor: &str,
        note: Option<String>,
        idem: Option<(&str, [u8; 32])>,
        previous: Option<&KnowledgeObject>,
        // AG-32b — a count-changing commit passes the tenant and its
        // post-change count; the row rides this batch (atomic with the
        // watermark and the event).
        usage: Option<(&str, usize)>,
        source_commit: SourceCommit<'_>,
    ) -> KResult<(u64, u64)> {
        self.check_managed_memory_identity(previous, &ko)?;
        let protected = is_recorded_source_type(&ko.metadata.type_name);
        let authorized = !matches!(source_commit, SourceCommit::None);
        if protected != authorized {
            return Err(KError::InvalidObject(
                "recorded source schemas require the connector writer".into(),
            ));
        }
        ko.validate()?;
        // T-47: a composite op may pin one instant for all its events —
        // the pin is armed only around that op's own commits.
        let commit_ts = pipe
            .pair_pin
            .unwrap_or_else(|| self.hlc.now(self.clock.as_ref()));
        let seq = pipe.seq + 1;
        ko.commit_ts = commit_ts;
        ko.event_refs.push(EventRef {
            seq,
            kind,
            commit_ts,
        });
        let payload = codec::encode_ko(&ko);
        let payload_hash = sha256(&payload);
        let signature = self.signing_key.map(|key| hmac_sha256(&key, &payload));
        let note_hash = note.as_deref().map(|t| sha256(t.as_bytes()));
        let audit = audit_hash_of(
            pipe.audit,
            seq,
            &ko.koid,
            ko.version,
            kind,
            commit_ts,
            &payload_hash,
            signature.as_ref(),
            actor,
            None,
            note_hash.as_ref(),
        );
        let audit_signature = self.sign_audit_event(&pipe.prev_sig, &audit)?;
        let ke = KnowledgeEvent {
            seq,
            koid: ko.koid,
            version: ko.version,
            kind,
            origin,
            actor: actor.into(),
            commit_ts,
            payload_hash,
            prev_audit_hash: pipe.audit,
            audit_hash: audit,
            signature,
            audit_signature,
            note,
            note_hash,
        };
        let mut batch = WriteBatch::new();
        if ko.lifecycle.state == LifecycleState::Deleted {
            if let Some(previous) =
                previous.filter(|head| head.lifecycle.state != LifecycleState::Deleted)
            {
                self.stage_memory_projection_cleanup(&mut batch, previous, seq, false)?;
            }
        }
        self.repo
            .put_object_version(&mut batch, &ko.koid, commit_ts, &ko);
        // Maintain relationship index: every edge in the KO gets an outbound
        // and inbound index entry keyed by (src, rel_type, dst). Idempotent
        // — re-writing the same edge is a no-op at the KV level.
        for rel in &ko.relationships {
            if self.erased_target(&rel.target)? {
                continue;
            }
            let (src, dst) = match rel.direction {
                Direction::Outbound => (ko.koid, rel.target),
                Direction::Inbound => (rel.target, ko.koid),
            };
            self.relationships
                .write_index(&mut batch, &src, &rel.rel_type, &dst);
        }
        // QA2-PROP-002: remove index entries for edges that were on the
        // previous head but are absent from this version (unrelate). The
        // removals land in the same batch as the commit, so the index and
        // the head can never drift — across a crash or otherwise. The diff
        // is a multiset subtraction: a removed-and-readded edge stays.
        if let Some(prev) = previous {
            let mut removed = prev.relationships.clone();
            for rel in &ko.relationships {
                if let Some(i) = removed.iter().position(|p| p == rel) {
                    removed.swap_remove(i);
                }
            }
            for rel in &removed {
                let (src, dst) = match rel.direction {
                    Direction::Outbound => (ko.koid, rel.target),
                    Direction::Inbound => (rel.target, ko.koid),
                };
                self.relationships
                    .delete_index(&mut batch, &src, &rel.rel_type, &dst);
            }
        }
        self.repo.put_head(
            &mut batch,
            &ko.koid,
            ko.version,
            commit_ts,
            ko.lifecycle.state,
        );
        // R9: maintain the type-scoped secondary index. Stale entries from a
        // later type change are harmless — scan_by_type re-checks the payload.
        self.repo.write_type_index(
            &mut batch,
            ko.metadata.tenant.as_deref(),
            &ko.metadata.type_name,
            &ko.koid,
        );
        self.repo
            .update_mcp_lookup(&mut batch, previous, Some(&ko))?;
        match source_commit {
            SourceCommit::Record(source) => {
                self.repo
                    .record_source_schema_trust(&mut batch, &ko.koid, ko.version)?;
                self.repo.write_source_table_index(
                    &mut batch,
                    ko.metadata.tenant.as_deref(),
                    source,
                    &ko.koid,
                )?;
            }
            SourceCommit::Other => {
                self.repo
                    .record_source_schema_trust(&mut batch, &ko.koid, ko.version)?;
            }
            SourceCommit::None | SourceCommit::NoIndex => {}
        }
        self.repo.put_event(&mut batch, seq, &ke);
        self.repo.put_journal(&mut batch, seq, audit, commit_ts);
        // AG-32b: the usage head watermark rides every commit so a clean
        // reopen can trust the persisted usage rows; a count change rides
        // its row in the same batch (atomic — a crash can leave a stale
        // watermark, never a stale row behind a fresh one).
        batch.put(USAGE_HEAD_KEY.to_vec(), usage_head(seq, commit_ts));
        if let Some((tenant, count)) = usage {
            batch.put(usage_row_key(tenant), count.to_le_bytes().to_vec());
        }
        if let Some((k, request)) = idem {
            self.repo.put_idem(
                &mut batch,
                k,
                &ko.koid,
                ko.version,
                commit_ts,
                crate::storage::repository::IDEM_KIND_REMEMBER,
                Some(&request),
                None,
            );
        }
        let staged_mem_dirty =
            if kind == EventKind::Forgotten && ko.metadata.type_name == MEMORY_EVIDENCE_TYPE {
                self.stage_memory_identity_tombstone_locked(&mut batch, &ko, seq)?
            } else {
                false
            };
        let mut auth_changes = BTreeMap::new();
        self.stage_auth_change(&mut batch, &mut auth_changes, &ko, previous);
        let write_res = self.write_journal_batch(pipe, &mut batch, &auth_changes);
        if staged_mem_dirty {
            let outcome = if write_res.is_ok() {
                memory_evidence::DirtyPublication::Persisted
            } else {
                memory_evidence::DirtyPublication::Failed
            };
            self.memory_identity_metrics.record_dirty(outcome);
        }
        let acknowledgement_error = write_res?;
        pipe.seq = seq;
        pipe.audit = audit;
        pipe.prev_sig = audit_signature.unwrap_or([0u8; 64]);
        self.broadcast(&ke);
        if let Some(error) = acknowledgement_error {
            if usage.is_some() {
                if ko.lifecycle.state == LifecycleState::Deleted {
                    self.tenants.record_delete(ko.metadata.tenant.as_deref());
                } else {
                    self.tenants.record_create(ko.metadata.tenant.as_deref());
                }
            }
            return Err(error);
        }
        Ok((commit_ts, seq))
    }

    fn broadcast(&self, ke: &KnowledgeEvent) {
        self.events.lock().unwrap().broadcast(ke);
    }

    // ---- remember (MRFC-0011 §6.1) -----------------------------------------

    /// Extension keys owned by the kernel: epistemic status/history, lifecycle,
    /// Extension keys owned by the kernel: epistemic status/history, lifecycle,
    /// invalidation, evidence, derivation, confidence, verified_event,
    /// valid_to, authority, scope, and content trust. Only the semantic
    /// operations may write them — a caller supplying them to remember()
    /// would forge epistemic state (review P0-1). `valid_from` is deliberately
    /// absent: callers declare their own claim's temporal start (and may not
    /// have written `valid_to`). Public so callers can strip these keys from a
    /// read-modify-write update instead of being rejected. P2-8: this is the
    /// complete enumeration — the typed-struct migration stays deferred, but
    /// every managed key lands here.
    pub const KERNEL_MANAGED_EXTENSIONS: &[&str] = &[
        KnowledgeObject::EXT_MANAGED_MEMORY_PROJECTION,
        KnowledgeObject::EXT_EPISTEMIC_STATUS,
        KnowledgeObject::EXT_EPISTEMIC_HISTORY,
        KnowledgeObject::EXT_LIFECYCLE_HISTORY,
        KnowledgeObject::EXT_INVALIDATION,
        KnowledgeObject::EXT_EVIDENCE,
        KnowledgeObject::EXT_DERIVATION,
        KnowledgeObject::EXT_CONFIDENCE,
        KnowledgeObject::EXT_VERIFIED_EVENT,
        KnowledgeObject::EXT_VALID_TO,
        KnowledgeObject::EXT_CONTENT_TRUST,
        KnowledgeObject::EXT_SALIENCE,
        "authority",
        "scope",
        // AG-41: coordination claims are kernel-owned — only the claim/
        // release/handoff ops write them, so no caller can forge a holder.
        "claim_holder",
        "claim_until",
        "memory_evidence_key",
        "memory_evidence_digest",
    ];

    /// AG-32: the live per-tenant object count the quota check enforces —
    /// the observation window for the accounting gate (create/forget/rebuild
    /// keep it in sync with the store).
    pub fn tenant_usage(&self, tenant: &str) -> usize {
        self.tenants.usage(tenant)
    }

    /// The extensions a write commits: the epistemic baseline stamped on a create (from the
    /// write's origin), the head's epistemic and provenance keys carried into an update that does
    /// not restate them, and the update rules on authority, validity and provenance enforced.
    /// `remember` and every transaction write share it.
    pub(crate) fn prepare_extensions(
        req: &RememberRequest,
        head: Option<&KnowledgeObject>,
    ) -> KResult<ExtensionMap> {
        let creating = head.is_none();
        // v0.3 K1: prepare extensions so every committed KO carries explicit
        // epistemic metadata, and updates never silently drop it.
        let mut extensions = req.extensions.clone();
        if creating {
            // Stamp defaults for writes that declare none — the kernel, not
            // the caller, owns the epistemic baseline.
            if !extensions.contains_key(KnowledgeObject::EXT_EPISTEMIC_STATUS) {
                extensions.insert(
                    KnowledgeObject::EXT_EPISTEMIC_STATUS.into(),
                    Value::Text(EpistemicStatus::for_origin(&req.origin).as_str().into()),
                );
            }
            if !extensions.contains_key("authority") {
                extensions.insert(
                    "authority".into(),
                    Value::Text(Authority::for_origin(&req.origin).as_str().into()),
                );
            }
            if !extensions.contains_key("scope") {
                extensions.insert(
                    "scope".into(),
                    Value::Text(Scope::for_origin(&req.origin).as_str().into()),
                );
            }
        } else {
            let head = head.expect("an update has a head");
            // Carry forward epistemic/provenance metadata the caller did not
            // restate — updates used to replace the whole extension map.
            for key in [
                KnowledgeObject::EXT_MANAGED_MEMORY_PROJECTION,
                KnowledgeObject::EXT_EPISTEMIC_STATUS,
                KnowledgeObject::EXT_EPISTEMIC_HISTORY,
                KnowledgeObject::EXT_EVIDENCE,
                KnowledgeObject::EXT_LIFECYCLE_HISTORY,
                KnowledgeObject::EXT_CONTENT_TRUST,
                KnowledgeObject::EXT_VALID_FROM,
                KnowledgeObject::EXT_VALID_TO,
                KnowledgeObject::EXT_DERIVATION,
                KnowledgeObject::EXT_CONFIDENCE,
                "authority",
                "scope",
                // AG-41: a generic update of a claimed KO must not silently
                // drop the coordination claim.
                "claim_holder",
                "claim_until",
            ] {
                if !extensions.contains_key(key) {
                    if let Some(v) = head.extensions.get(key) {
                        extensions.insert(key.into(), v.clone());
                    }
                }
            }
            // AG-41: a Null claim key is a deliberate removal (the
            // release op) — strip it after carry-forward so the claim is
            // not silently re-added.
            for key in ["claim_holder", "claim_until"] {
                if matches!(extensions.get(key), Some(Value::Null)) {
                    extensions.remove(key);
                }
            }
            // Authority is monotonic-up on ordinary updates; a downgrade
            // requires an admin (explicit escalation path).
            let parse_rank = |v: &Value| match v {
                Value::Text(s) => Authority::from_str(s).map(|a| a.rank()),
                _ => None,
            };
            if let (Some(head_a), Some(req_a)) = (
                head.extensions.get("authority").and_then(parse_rank),
                extensions.get("authority").and_then(parse_rank),
            ) {
                if req_a < head_a && !req.context.subject.is_admin() {
                    return Err(KError::InvalidObject(format!(
                        "authority downgrade ({} -> {}) requires admin",
                        head_a, req_a
                    )));
                }
            }
            // MRFC-0060 Phase R12: source_artifact/revision are immutable once
            // written; evidence is append-only — the head's list must be a
            // prefix of the request's (entries never change or vanish).
            // P1-1 (review): the effective interval must never invert —
            // valid_from <= valid_to, checked here so no caller or internal
            // op can commit a KO whose interval runs backwards. Equality is
            // legal: a claim superseded/invalidated at its own assertion
            // instant (or a future fact closed before it became valid) has a
            // zero-duration interval and is valid nowhere — by design.
            let int_of = |v: &Value| match v {
                Value::Int(i) if *i >= 0 => Some(*i as u64),
                _ => None,
            };
            if let (Some(f), Some(t)) = (
                extensions
                    .get(KnowledgeObject::EXT_VALID_FROM)
                    .and_then(int_of),
                extensions
                    .get(KnowledgeObject::EXT_VALID_TO)
                    .and_then(int_of),
            ) {
                if f > t {
                    return Err(KError::InvalidObject(format!(
                        "valid interval must satisfy valid_from <= valid_to (got {f} > {t})"
                    )));
                }
            }
            // MRFC-0060 Phase R12: source_artifact/revision are immutable once
            // written; evidence is append-only — the head's list must be a
            // prefix of the request's (entries never change or vanish).
            for key in &["source_artifact", "revision"] {
                if head.extensions.contains_key(*key)
                    && extensions.get(*key) != head.extensions.get(*key)
                {
                    return Err(KError::InvalidObject(format!(
                        "provenance field '{}' is immutable — cannot be changed after creation",
                        key
                    )));
                }
            }
            match head.extensions.get(KnowledgeObject::EXT_EVIDENCE) {
                Some(Value::List(head_ev)) => match extensions.get(KnowledgeObject::EXT_EVIDENCE) {
                    Some(Value::List(req_ev))
                        if req_ev.len() >= head_ev.len()
                            && req_ev[..head_ev.len()] == head_ev[..] => {}
                    _ => {
                        return Err(KError::InvalidObject(
                                "provenance field 'evidence' is append-only — existing entries cannot be changed or removed"
                                    .into(),
                            ));
                    }
                },
                // Legacy non-list evidence keeps the strict equality rule.
                Some(other) if extensions.get(KnowledgeObject::EXT_EVIDENCE) == Some(other) => {}
                Some(_) => {
                    return Err(KError::InvalidObject(
                        "provenance field 'evidence' is immutable — cannot be changed after creation"
                            .into(),
                    ));
                }
                None => {}
            }
        }
        Ok(extensions)
    }

    /// Public entry point: the epistemic-metadata boundary. Kernel-managed
    /// extension keys are rejected here so no external caller can mint a
    /// Verified claim, a forged authority, or a fabricated evidence trail.
    pub fn remember(&self, req: RememberRequest) -> KResult<Remembered> {
        Self::refuse_managed_extensions(&req)?;
        self.refuse_hidden_request(&req)?;
        self.remember_trusted(req)
    }

    /// Persists whether a named memory is mirrored in the server's managed directory.
    pub fn remember_named_memory(
        &self,
        mut req: RememberRequest,
        managed_projection: bool,
    ) -> KResult<Remembered> {
        Self::refuse_managed_extensions(&req)?;
        self.refuse_hidden_request(&req)?;
        if req.metadata.type_name != "Memory" || !req.relationships.is_empty() {
            return Err(KError::InvalidObject(
                "expected a named memory without links".into(),
            ));
        }
        req.extensions.insert(
            KnowledgeObject::EXT_MANAGED_MEMORY_PROJECTION.into(),
            Value::Bool(managed_projection),
        );
        self.remember_trusted(req)
    }

    /// The importer's write: the one path that may set provenance tags (`imported`,
    /// `source:<kind>`, `src:<name>`); every other write path refuses to add them
    /// (`system_columns::provenance_checked`, applied where `remember_locked` and
    /// `transact_inner` build the stored version, after the write check).
    ///
    /// Trust: the in-process embedder that opens a `Kernel` owns its storage files and could
    /// write them directly, so it is trusted to mint an [`ImportGrant`]. Network callers reach
    /// the kernel only through the server's REST and MCP handlers, which never hold one;
    /// `scripts/check-governance-bypass.sh` allow-lists the modules that mint it.
    pub fn remember_imported(
        &self,
        req: RememberRequest,
        grant: &ImportGrant,
    ) -> KResult<Remembered> {
        Self::refuse_managed_extensions(&req)?;
        self.refuse_hidden_request(&req)?;
        let mut pipe = self.pipe.lock().unwrap();
        self.remember_locked_as(&mut pipe, &req, Some(grant), false)
    }

    /// Commit multiple imported objects in one atomic `WriteBatch` (one WAL fsync
    /// per batch instead of one per row). Preserves every guarantee of
    /// [`Self::remember_imported`]:
    /// - per-row idempotency check, conflict rejection, and `put_idem` in the
    ///   same atomic `WriteBatch`;
    /// - `IMPORT_TARGET_REFUSED` ownership check before `expected_version`;
    /// - field-level encryption & wrapped DEK persistence (encrypted types route
    ///   through the single-row path until batch encryption parity lands);
    /// - managed-extension, hidden-property, ACL, provenance, and hash-chained
    ///   audit enforcement.
    pub fn remember_imported_batch(
        &self,
        reqs: Vec<RememberRequest>,
        grant: &ImportGrant,
    ) -> KResult<Vec<Remembered>> {
        if reqs.is_empty() {
            return Ok(Vec::new());
        }
        let mut any_encrypted = false;
        if self.field_crypto.is_some() {
            let policies = self.encryption_policies.read().unwrap();
            any_encrypted = reqs
                .iter()
                .any(|r| policies.contains_key(&r.metadata.type_name));
        }
        for req in &reqs {
            Self::refuse_managed_extensions(req)?;
            self.refuse_hidden_request(req)?;
            if reserved_memory_type(&req.metadata.type_name) {
                return Err(KError::InvalidObject(
                    "memory evidence requires its dedicated writer".into(),
                ));
            }
            if is_recorded_source_type(&req.metadata.type_name) {
                return Err(KError::InvalidObject(
                    "recorded source schemas require the connector writer".into(),
                ));
            }
        }
        if any_encrypted {
            let mut pipe = self.pipe.lock().unwrap();
            let mut out = Vec::with_capacity(reqs.len());
            for req in reqs {
                out.push(self.remember_locked_as(&mut pipe, &req, Some(grant), false)?);
            }
            return Ok(out);
        }
        let ops: Vec<TransactionOp> = reqs
            .into_iter()
            .map(|request| TransactionOp {
                context: request.context.clone(),
                request,
            })
            .collect();
        Ok(self.transact_inner(ops, None, None, Writer::Import)?.0)
    }

    /// Record a connector's source schema through the dedicated write path.
    pub fn remember_source_schema(
        &self,
        req: RememberRequest,
        _grant: &SourceSchemaGrant,
    ) -> KResult<Remembered> {
        Self::refuse_managed_extensions(&req)?;
        self.refuse_hidden_request(&req)?;
        let mut pipe = self.pipe.lock().unwrap();
        self.remember_locked_as(&mut pipe, &req, None, true)
    }

    /// A caller may not write a property a rule hides from them. Decided on the
    /// names alone, before any data is consulted, so the refusal says nothing
    /// about what the store holds (a uniqueness or constraint error would).
    pub(crate) fn refuse_hidden_writes(
        &self,
        subject: &Subject,
        tenant: Option<&str>,
        type_name: &str,
        props: &PropertyMap,
    ) -> KResult<()> {
        self.refuse_hidden_names(subject, tenant, type_name, props.keys().map(String::as_str))
    }

    /// `refuse_hidden_writes` over any names: property keys and edge types.
    pub(crate) fn refuse_hidden_names<'a>(
        &self,
        subject: &Subject,
        tenant: Option<&str>,
        type_name: &str,
        names: impl IntoIterator<Item = &'a str>,
    ) -> KResult<()> {
        let mut masker = self.masker(subject);
        let mask = masker.mask_of(tenant, type_name);
        let mut hidden: Vec<String> = names
            .into_iter()
            .filter(|k| mask.hides(k))
            .map(String::from)
            .collect();
        hidden.sort();
        hidden.dedup();
        if hidden.is_empty() {
            return Ok(());
        }
        Err(KError::PropertyDenied {
            subject: subject.name.clone(),
            type_name: type_name.into(),
            properties: hidden,
        })
    }

    fn refuse_hidden_request(&self, req: &RememberRequest) -> KResult<()> {
        self.refuse_hidden_names(
            &req.context.subject,
            req.metadata.tenant.as_deref(),
            &req.metadata.type_name,
            req.properties
                .keys()
                .map(String::as_str)
                .chain(req.relationships.iter().map(|r| r.rel_type.as_str())),
        )
    }

    /// A caller may not supply a kernel-managed extension key, on any public write path.
    fn refuse_managed_extensions(req: &RememberRequest) -> KResult<()> {
        for key in Self::KERNEL_MANAGED_EXTENSIONS {
            if req.extensions.contains_key(*key) {
                return Err(KError::InvalidObject(format!(
                    "extension '{key}' is kernel-managed — set it via the semantic \
                     operations (assert/verify/contradict/supersede/merge/invalidate/\
                     derive), not remember()"
                )));
            }
        }
        Ok(())
    }

    /// AG-13: recall records which KOs the agent saw. Counts are
    /// process-local and in-memory — a restart forgets them, so salience
    /// underestimates until the next accesses (heuristic input, not data).
    pub fn record_access(&self, koids: &[KOID]) {
        let mut counts = self.access_counts.lock().unwrap(); // justified: Mutex poison is unrecoverable
        for koid in koids {
            *counts.entry(*koid).or_insert(0) += 1;
        }
    }

    /// Drain the pending access counts (the decay job flushes them).
    pub fn take_access_counts(&self) -> Vec<(KOID, u64)> {
        std::mem::take(&mut *self.access_counts.lock().unwrap())
            .into_iter()
            .collect()
    }

    /// AG-13: recompute and store salience = recency × (1 + accesses) ×
    /// authority × links. Recency is 0.5^(age/TTL); an access bumps the
    /// version, which resets the age — recently used memories stay alive.
    /// Returns the new value, or None when nothing changed (no write, no
    /// version churn). A governed record is refused with `ONT-GOV-009`.
    pub fn refresh_salience(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koid: &KOID,
        access_count: u64,
        ttl_ms: u64,
    ) -> KResult<Option<f64>> {
        let ctx = ctx.into();
        let mut pipe = self.pipe.lock().unwrap();
        let head = self.head_object(koid)?.ok_or(KError::NotFound(*koid))?;
        // a tombstone is never versioned again: decay refreshes no salience for it
        if head.lifecycle.state == LifecycleState::Deleted {
            return Ok(None);
        }
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &head, Action::Write)?;
        // a governed record's version is its editors' compare-and-swap: only publication moves it
        memory_evidence::check_memory_head(&head)?;
        crate::knowledge::governance::check_governed_head(&head)?;
        if is_source_schema_type(&head.metadata.type_name) {
            return Err(KError::InvalidObject(
                "source schema records are not salience content".into(),
            ));
        }
        // HLC packs epoch_ms << 16 | counter — the raw clock compares in
        // plain millis, so the age must decode the packed timestamp.
        let age_ms = self.clock_now().saturating_sub(head.commit_ts >> 16);
        let recency = 0.5f64.powf(age_ms as f64 / ttl_ms.max(1) as f64);
        let links = 1.0
            + (self.outbound_edges(koid, None)?.len() + self.inbound_edges(koid, None)?.len())
                as f64;
        let salience =
            recency * (1.0 + access_count as f64) * authority_factor(&head.extensions) * links;
        // The epsilon absorbs recency float drift between clock ticks —
        // without it every refresh would churn a version.
        if let Some(Value::Float(stored)) = head.extensions.get(KnowledgeObject::EXT_SALIENCE) {
            if (salience - stored).abs() < 1e-3 {
                return Ok(None);
            }
        }
        let mut ko = head.clone();
        ko.version += 1;
        ko.extensions
            .insert(KnowledgeObject::EXT_SALIENCE.into(), Value::Float(salience));
        self.commit_version(
            &mut pipe,
            ko,
            EventKind::Updated,
            Origin::System,
            &ctx.subject.name,
            Some("ag-13 salience refresh".into()),
            None,
            Some(&head),
            None,
            SourceCommit::None,
        )?;
        Ok(Some(salience))
    }

    /// Attach a semantic block to an existing KO, mutating ONLY the semantic
    /// field (device-eval N2). Enrichment must never ride the remember-update
    /// path: a caller that does not restate its edges has them replaced
    /// wholesale there (remember() semantics), which silently destroyed the
    /// relationship graph when the semantic engine's catch-up rewrote the KB.
    /// Re-attaching the identical block is a no-op so catch-up restarts do
    /// not churn versions. A governed record (`is_governed_type`) is refused
    /// with `ONT-GOV-009`.
    pub fn attach_semantic(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koid: KOID,
        semantic: SemanticBlock,
        expected_version: Option<u64>,
    ) -> KResult<Remembered> {
        let ctx = ctx.into();
        let mut pipe = self.pipe.lock().unwrap();
        let head = self.head_object(&koid)?.ok_or(KError::NotFound(koid))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &head, Action::Write)?;
        // Enrichment never versions a governed record: its version is the compare-and-swap its
        // editors name, and only publication moves it. Checked after authorization, so a caller
        // out of the record's tenant gets the same NotFound as for an id nothing was stored under.
        memory_evidence::check_memory_head(&head)?;
        crate::knowledge::governance::check_governed_head(&head)?;
        if is_source_schema_type(&head.metadata.type_name) {
            return Err(KError::InvalidObject(
                "source schema records are not enrichment content".into(),
            ));
        }
        let cur_v = head.version;
        let expected = expected_version.unwrap_or(cur_v);
        if expected != cur_v {
            return Err(self.stale(&ctx.subject, Some(&head), koid, expected, cur_v));
        }
        if head.semantic.as_ref() == Some(&semantic) {
            return Ok(Remembered {
                koid,
                version: cur_v,
                commit_ts: head.commit_ts,
                journal_seq: pipe.seq,
            });
        }
        let mut ko = head.clone();
        ko.version = cur_v + 1;
        ko.semantic = Some(semantic);
        // prev_rels = the head's own edges: unchanged, so the relationship
        // index sees no removals and the graph survives byte-for-byte.
        let (commit_ts, seq) = self.commit_version(
            &mut pipe,
            ko,
            EventKind::ClaimAsserted,
            Origin::SemanticEnrichment,
            &ctx.subject.name,
            Some("semantic enrichment".into()),
            None,
            Some(&head),
            None,
            SourceCommit::None,
        )?;
        Ok(Remembered {
            koid,
            version: cur_v + 1,
            commit_ts,
            journal_seq: seq,
        })
    }

    /// Declarative retention (G13 / RET-CHAT-001): commit through the normal
    /// write path with an automatic expiry horizon. The kernel computes
    /// `valid_to = clock_now() + retention_ms` from its own clock, so callers
    /// can never forge the stamp (P0-1: EXT_VALID_TO stays kernel-managed).
    /// Updating an existing KO refreshes the horizon — the stamped value wins
    /// the update carry-forward. Expired KOs stay readable via get/lineage
    /// (RET-CHAT-003) but drop out of default-time retrieval.
    pub fn remember_retained(
        &self,
        mut req: RememberRequest,
        retention_ms: u64,
    ) -> KResult<Remembered> {
        self.stamp_retention(&mut req, retention_ms)?;
        self.remember_trusted(req)
    }

    fn stamp_retention(&self, req: &mut RememberRequest, retention_ms: u64) -> KResult<()> {
        let now = self.clock_now();
        // Same checked arithmetic as record_experience (Review P1-6): a
        // hostile u64::MAX retention must be rejected, not wrapped.
        let valid_to = now
            .checked_add(retention_ms)
            .filter(|v| *v <= i64::MAX as u64)
            .ok_or_else(|| {
                KError::InvalidObject(
                    "retention pushes valid_to past the representable epoch bound".into(),
                )
            })?;
        // The effective interval must never invert (P1-1), on create too:
        // remember_locked's inversion check only covers the update path.
        if let Some(f) = req
            .extensions
            .get(KnowledgeObject::EXT_VALID_FROM)
            .and_then(|v| match v {
                Value::Int(i) if *i >= 0 => Some(*i as u64),
                _ => None,
            })
        {
            if f > valid_to {
                return Err(KError::InvalidObject(format!(
                    "valid interval must satisfy valid_from <= valid_to (got {f} > {valid_to})"
                )));
            }
        }
        req.extensions.insert(
            KnowledgeObject::EXT_VALID_TO.into(),
            Value::Int(valid_to as i64),
        );
        Ok(())
    }

    /// Atomic public write with caller-authored outbound links to readable objects.
    pub fn remember_with_readable_links(
        &self,
        mut req: RememberRequest,
        retention_ms: Option<u64>,
    ) -> KResult<Remembered> {
        Self::refuse_managed_extensions(&req)?;
        self.refuse_hidden_request(&req)?;
        if let Some(retention_ms) = retention_ms {
            self.stamp_retention(&mut req, retention_ms)?;
        }
        let mut pipe = self.pipe.lock().unwrap();
        for link in &req.relationships {
            if link.direction != Direction::Outbound
                || link.rel_type.trim().is_empty()
                || link.rel_type.contains('/')
                || [DERIVED_FROM, SUPERSEDES, CONTRADICTS]
                    .iter()
                    .any(|managed| link.rel_type.eq_ignore_ascii_case(managed))
            {
                return Err(KError::InvalidObject(
                    "invalid or managed relationship type".into(),
                ));
            }
            self.get(req.context.subject.clone(), &link.target)
                .map_err(|_| KError::InvalidObject("relationship target is unavailable".into()))?;
        }
        self.remember_locked(&mut pipe, &req)
    }

    /// remember() without the managed-extension guard — for the semantic
    /// operations (K4) that construct extension maps with kernel-owned keys
    /// and commit through the same locked path.
    fn remember_trusted(&self, req: RememberRequest) -> KResult<Remembered> {
        let mut pipe = self.pipe.lock().unwrap();
        self.remember_locked(&mut pipe, &req)
    }

    /// remember() with the pipe lock already held — internal to composite
    /// knowledge ops (K4) so multi-KO operations commit under one lock.
    pub(crate) fn remember_locked(
        &self,
        pipe: &mut Pipeline,
        req: &RememberRequest,
    ) -> KResult<Remembered> {
        self.remember_locked_as(pipe, req, None, false)
    }

    /// `remember_locked`, with the importer's grant when the write comes through
    /// `remember_imported`: the one place a single write may set provenance tags.
    /// Whether `subject` may read `head` (a create has none to read). Only the yes/no is used:
    /// the refusal's own error names the object.
    fn may_read(&self, subject: &Subject, head: Option<&KnowledgeObject>) -> bool {
        head.is_none_or(|h| {
            self.auth
                .read()
                .unwrap()
                .authorize(subject, h, Action::Read)
                .is_ok()
        })
    }

    /// The answer to a stale `expected_version`: `found` only for a caller who may read the
    /// object (it retries with it); any other caller learns nothing about the version.
    fn stale(
        &self,
        subject: &Subject,
        head: Option<&KnowledgeObject>,
        koid: KOID,
        expected: u64,
        found: u64,
    ) -> KError {
        if self.may_read(subject, head) {
            KError::VersionConflict {
                koid,
                expected,
                found,
            }
        } else {
            KError::StaleVersion { koid, expected }
        }
    }

    /// The version check of a write that is not yet authorized: a caller who may not read the
    /// object is authorized first, whatever version it names, so a right guess and a wrong one
    /// take the same path and no answer depends on the stored version.
    fn check_version(
        &self,
        subject: &Subject,
        head: Option<&KnowledgeObject>,
        koid: KOID,
        expected: u64,
    ) -> KResult<()> {
        if let Some(h) = head.filter(|h| !self.may_read(subject, Some(h))) {
            self.auth
                .read()
                .unwrap()
                .authorize(subject, h, Action::Write)?;
        }
        let found = head.map_or(0, |h| h.version);
        if expected == found {
            return Ok(());
        }
        Err(self.stale(subject, head, koid, expected, found))
    }

    fn remember_locked_as(
        &self,
        pipe: &mut Pipeline,
        req: &RememberRequest,
        grant: Option<&ImportGrant>,
        source_grant: bool,
    ) -> KResult<Remembered> {
        if reserved_memory_type(&req.metadata.type_name) {
            return Err(KError::InvalidObject(
                "memory evidence requires its dedicated writer".into(),
            ));
        }
        if (is_recorded_source_type(&req.metadata.type_name) && !source_grant)
            || (source_grant && req.idempotency_key.is_some())
        {
            return Err(KError::InvalidObject(
                "recorded source schemas require the connector writer".into(),
            ));
        }
        // T-52 (POC P3-009): the replay key is namespaced by the write's
        // tenant — a foreign tenant must not receive this commit's koid.
        let scoped_idem: Option<String> = req
            .idempotency_key
            .as_deref()
            .map(|k| idem_scope(req.metadata.tenant.as_deref(), k));
        let fingerprint = idem_fingerprint(req, grant.is_some());
        if let Some(scoped) = &scoped_idem {
            if let Some((koid, version, commit_ts, kind, request, _tail)) =
                self.repo.get_idem_request(scoped)?
            {
                // T-70 (POC-4): a key held by a different op kind is a
                // caller bug — replaying the foreign cell would return a
                // koid this remember never minted (and in a batch, poison
                // the $N handle table). Legacy rows without a tag replay
                // as they always did.
                if kind.is_some_and(|k| k != crate::storage::repository::IDEM_KIND_REMEMBER) {
                    return Err(KError::IdempotencyConflict(format!(
                        "remember reuses idempotency key '{}' already held by {}",
                        req.idempotency_key.as_deref().unwrap_or_default(),
                        crate::storage::repository::idem_kind_name(kind)
                    )));
                }
                // a retry is answered only for the same request (rows without a fingerprint
                // predate it), from a caller who may still write the object; any other answer
                // is one conflict that names no object
                let head = self.head_object(&koid)?;
                if head
                    .as_ref()
                    .is_some_and(|h| is_recorded_source_type(&h.metadata.type_name))
                    && !source_grant
                {
                    return Err(KError::InvalidObject(
                        "recorded source schemas require the connector writer".into(),
                    ));
                }
                let may_write = head.as_ref().is_some_and(|h| {
                    self.auth
                        .read()
                        .unwrap()
                        .authorize(&req.context.subject, h, Action::Write)
                        .is_ok()
                });
                if !may_write || request.is_some_and(|r| r != fingerprint) {
                    return Err(KError::IdempotencyConflict(format!(
                        "remember reuses idempotency key '{}' for a different request",
                        req.idempotency_key.as_deref().unwrap_or_default()
                    )));
                }
                // P3-008: replay returns the ORIGINAL mint seq — each commit
                // pushed exactly one event ref, ordered by version, so the
                // stored row recovers it without a storage-format change.
                let journal_seq = head
                    .and_then(|h| h.event_refs.get(version as usize - 1).map(|r| r.seq))
                    .unwrap_or(pipe.seq);
                return Ok(Remembered {
                    koid,
                    version,
                    commit_ts,
                    journal_seq,
                }); // exact-once replay
            }
        }
        let koid = match req.koid {
            Some(k) => k,
            None => self.idgen.lock().unwrap().next(self.clock.millis()),
        };
        let head = self.head_object(&koid)?;
        if head.is_none() && req.koid.is_some() && req.expected_version.is_none() {
            // explicit target without an insert guard => update on missing object
            return Err(KError::NotFound(koid));
        }
        // the importer is trusted: it learns that an id holds an object it may not write over
        // before any version check (import ids are computed, so another writer may hold one)
        if let (Some(_), Some(h)) = (grant, &head) {
            if !self.may_read(&req.context.subject, Some(h))
                || !h.metadata.tags.iter().any(|t| t == "imported")
            {
                return Err(KError::InvalidObject(
                    crate::knowledge::system_columns::IMPORT_TARGET_REFUSED.into(),
                ));
            }
        }
        let cur_v = head.as_ref().map(|h| h.version).unwrap_or(0);
        let expected = req.expected_version.unwrap_or(cur_v);
        self.check_version(&req.context.subject, head.as_ref(), koid, expected)?;
        if let Some(h) = head
            .as_ref()
            .filter(|h| reserved_memory_type(&h.metadata.type_name))
        {
            self.auth
                .read()
                .unwrap()
                .authorize(&req.context.subject, h, Action::Write)?;
            return Err(KError::InvalidObject("memory evidence is immutable".into()));
        }
        let recorded_write = is_recorded_source_type(&req.metadata.type_name)
            || head
                .as_ref()
                .is_some_and(|h| is_recorded_source_type(&h.metadata.type_name));
        if recorded_write != source_grant {
            return Err(KError::InvalidObject(
                "recorded source schemas require the connector writer".into(),
            ));
        }
        if source_grant {
            let source = req.properties.get("source");
            let name = req.properties.get("name");
            let mut prior = head.clone();
            if let (Some(fc), Some(old)) = (&self.field_crypto, &mut prior) {
                let tenant = old.metadata.tenant.clone();
                self.decrypt_read(fc, tenant.as_deref(), old)?;
            }
            if !is_recorded_source_type(&req.metadata.type_name)
                || req.context.subject.name != "source-discovery"
                || req.security.as_ref().is_none_or(|s| {
                    s.owner != "system" || !s.acl.is_empty() || s.classification.is_some()
                })
                || prior.as_ref().is_some_and(|h| {
                    h.metadata.type_name != req.metadata.type_name
                        || h.metadata.tenant != req.metadata.tenant
                })
            {
                return Err(KError::InvalidObject(
                    "invalid connector source-schema write".into(),
                ));
            }
            if req.metadata.type_name == "aikoql:source-table"
                && (!matches!(source, Some(Value::Text(s)) if !s.is_empty())
                    || !matches!(name, Some(Value::Text(s)) if !s.is_empty())
                    || prior.as_ref().is_some_and(|h| {
                        h.properties.get("source") != source || h.properties.get("name") != name
                    }))
            {
                return Err(KError::InvalidObject(
                    "invalid connector source-table write".into(),
                ));
            }
        }
        let creating = head.is_none();
        // What a rule hides from the writer, they never saw: an update that
        // leaves it out keeps it (and the derived block built from it), so a
        // masked read written back loses nothing.
        let mut properties = req.properties.clone();
        let mut semantic = req.semantic.clone();
        let mut req_relationships = req.relationships.clone();
        if let Some(h) = &head {
            let mut masker = self.masker(&req.context.subject);
            if masker.masks(h) {
                let mask = masker.mask_of(h.metadata.tenant.as_deref(), &h.metadata.type_name);
                for (k, v) in &h.properties {
                    if mask.hides(k) && !properties.contains_key(k) {
                        properties.insert(k.clone(), v.clone());
                    }
                }
                for r in &h.relationships {
                    if mask.hides(&r.rel_type) && !req_relationships.contains(r) {
                        req_relationships.push(r.clone());
                    }
                }
                if semantic.is_none() {
                    semantic = h.semantic.clone();
                }
            }
        }
        let mut extensions = Self::prepare_extensions(req, head.as_ref())?;
        // MRFC-0060 Phase C6: compute write-set for incremental constraint evaluation.
        let write_set: Option<HashSet<String>> = if creating {
            // A create writes exactly the request's properties — that IS the write-set.
            Some(properties.keys().cloned().collect())
        } else {
            let head_props = &head.as_ref().unwrap().properties;
            let mut changed = HashSet::new();
            for k in properties.keys() {
                if head_props.get(k) != properties.get(k) {
                    changed.insert(k.clone());
                }
            }
            for k in head_props.keys() {
                if !properties.contains_key(k) {
                    changed.insert(k.clone());
                }
            }
            Some(changed)
        };
        let security = if creating {
            let s = req.security.clone().unwrap_or_else(|| SecurityDescriptor {
                owner: req.context.subject.name.clone(),
                acl: vec![],
                classification: None,
            });
            if s.owner != req.context.subject.name && !req.context.subject.is_admin() {
                return Err(KError::AccessDenied {
                    subject: req.context.subject.name.clone(),
                    action: Action::Write,
                    koid,
                });
            }
            // POLICY-ENF: a deployed Write deny on this type blocks the create
            self.auth.read().unwrap().check_create(
                &req.context.subject,
                &req.metadata.tenant,
                koid,
                &req.metadata.type_name,
            )?;
            s
        } else {
            let h = head.as_ref().unwrap();
            self.auth
                .read()
                .unwrap()
                .authorize(&req.context.subject, h, Action::Write)?;
            req.security.clone().unwrap_or_else(|| h.security.clone())
        };
        // after the write check: a refusal tells a caller who may not write nothing
        let tags = crate::knowledge::system_columns::provenance_checked(
            &req.metadata.tags,
            head.as_ref(),
            grant.is_some(),
            self.may_read(&req.context.subject, head.as_ref()),
        )?;
        if req.referential_policy == ReferentialPolicy::Strict {
            for rel in &req.relationships {
                if self.head_object(&rel.target)?.is_none() {
                    return Err(KError::InvalidObject(format!(
                        "relationship target {} does not exist under strict referential policy",
                        rel.target
                    )));
                }
            }
        }
        // AG-13: salience = recency × access × links × authority, stamped at
        // write time with the first three factors at 1.0 — refresh_salience
        // and the decay job update the snapshot as time passes and recall
        // records accesses.
        let salience = authority_factor(&extensions);
        extensions.insert(KnowledgeObject::EXT_SALIENCE.into(), Value::Float(salience));
        let mut ko = KnowledgeObject {
            koid,
            version: cur_v + 1,
            commit_ts: 0,
            metadata: Metadata {
                tags,
                ..req.metadata.clone()
            },
            properties,
            semantic,
            relationships: if creating {
                req_relationships
            } else {
                // Kernel-managed edges (written by derive/supersede/contradict)
                // survive updates the caller did not restate — dropping them
                // would break lineage BFS (DERIVED_FROM), supersession
                // traversal, and conflict resolution. Symmetric with the
                // extension carry-forward above. Caller-restated edges are
                // replaced wholesale as before (remember() semantics).
                let mut rels = req_relationships;
                let h = head.as_ref().unwrap();
                for hr in &h.relationships {
                    if (hr.rel_type == SUPERSEDES
                        || hr.rel_type == DERIVED_FROM
                        || hr.rel_type == CONTRADICTS)
                        && !rels.contains(hr)
                    {
                        rels.push(hr.clone());
                    }
                }
                rels
            },
            event_refs: head
                .as_ref()
                .map(|h| h.event_refs.clone())
                // justified: no prior head → empty event_refs (new KO)
                .unwrap_or_default(),
            security,
            lifecycle: head
                .as_ref()
                .map(|h| h.lifecycle.clone())
                .unwrap_or(Lifecycle {
                    state: LifecycleState::Draft,
                    origin: req.origin.clone(),
                }),
            extensions,
        };
        {
            crate::knowledge::ontology::check_ontology_write(
                &ko,
                head.as_ref(),
                self.known_ontology_schema,
                self.shared_relationship_names,
                self.validate_ontology_writes,
            )?;
            // remember is never discovery's path: it writes through transact_records
            crate::knowledge::proposal::check_reserved_write(&ko, head.as_ref(), false)?;
            // nor publication's: an ontology version is stored with its impact and decision
            let policy_record = |t: &str| t == crate::knowledge::governance::GOVERNANCE_POLICY_TYPE;
            let is_policy = policy_record(&ko.metadata.type_name)
                || head
                    .as_ref()
                    .is_some_and(|h| policy_record(&h.metadata.type_name));
            // nor the source registry's: no test hook unlocks a registration
            let is_registration =
                Self::is_source_registration(&ko.metadata.type_name, head.as_ref());
            crate::knowledge::governance::check_governed_write(
                &ko,
                head.as_ref(),
                !is_policy && !is_registration && !self.govern_ontology_writes,
            )?;
            crate::knowledge::proposal::check_record_write(
                &ko,
                head.as_ref(),
                self.known_record_schema,
            )?;
            let schemas = self.schemas.read().unwrap();
            schemas.validate(&ko, self.constraint_caps.not_null)?;
            // MRFC-0060 Phase C4/C5/C7: domain + check constraint evaluation (skip if backend native)
            if !self.constraint_caps.check {
                if let Some(schema) = schemas.get(&ko.metadata.type_name) {
                    // P3-M5 M5a (cst007): all-Disabled schemas skip the evaluator
                    // entirely — the zero-overhead path.
                    if schema.has_enabled_constraints() {
                        let mut result = self.constraint_eval.evaluate_full(
                            schema,
                            &ko.properties,
                            write_set.as_ref(),
                            Some(ko.koid),
                            ko.semantic.as_ref().and_then(|s| s.source.as_deref()),
                        );
                        // MRFC-0060 §16 (P3-M5 M5b): relationship cardinality.
                        let cardinality = self.constraint_eval.evaluate_cardinality(
                            schema,
                            &ko.relationships,
                            Some(ko.koid),
                        );
                        result.merge(&cardinality);
                        self.record_events(
                            result
                                .violations
                                .iter()
                                .chain(result.warnings.iter())
                                .cloned(),
                        );
                        result.into_kresult()?;
                    }
                }
            }
        }
        // MRFC-0060 Phase C2/C7: uniqueness check — skip if backend enforces unique natively
        if !self.constraint_caps.unique {
            let objects = &self.objects;
            let events = self.schemas.read().unwrap().check_uniqueness(
                &ko,
                |scope, tenant, type_name, pairs, exclude_koid| {
                    uniqueness_conflict(objects, scope, tenant, type_name, pairs, exclude_koid)
                },
                false, // remember() checks all constraints including deferred
                write_set.as_ref(),
            )?;
            self.record_events(events);
        }
        // MRFC-0060 Phase C3: ontology relationship validation.
        if req.referential_policy == ReferentialPolicy::Enforced {
            let ont = self.ontologies.read().unwrap();
            let mut req_rel_counts: HashMap<String, u32> = HashMap::new();
            for rel in &req.relationships {
                *req_rel_counts.entry(rel.rel_type.clone()).or_insert(0) += 1;
            }
            let mut checked_outbound: HashSet<String> = HashSet::new();
            for rel in &req.relationships {
                // this class's definition (or an ancestor's); with none, the name's first, whose
                // domain check below refuses the write
                let rel_def = ont
                    .resolve_relationship(&req.metadata.type_name, &rel.rel_type)
                    .or_else(|| ont.definition().relationships_named(&rel.rel_type).next());
                if let Some(rel_def) = rel_def {
                    // Domain: source type must match (with subclass support).
                    if let Some(ref domain) = rel_def.domain {
                        if req.metadata.type_name != *domain
                            && !ont.is_subclass_of(&req.metadata.type_name, domain)
                        {
                            return Err(KError::InvalidObject(format!(
                                "relationship '{}' domain mismatch: '{}' is not a '{}'",
                                rel.rel_type, req.metadata.type_name, domain
                            )));
                        }
                    }
                    // Range: target type must match (with subclass support).
                    if let Some(ref range) = rel_def.range {
                        if let Some(target_ko) = self.head_object(&rel.target)? {
                            if target_ko.metadata.type_name != *range
                                && !ont.is_subclass_of(&target_ko.metadata.type_name, range)
                            {
                                return Err(KError::InvalidObject(format!(
                                    "relationship '{}' range mismatch: target '{}' is not a '{}'",
                                    rel.rel_type, target_ko.metadata.type_name, range
                                )));
                            }
                        }
                    }
                    let is_one_to_one = rel_def.cardinality == Some(Cardinality::OneToOne);
                    let is_one_to_many = rel_def.cardinality == Some(Cardinality::OneToMany);
                    let is_many_to_one = rel_def.cardinality == Some(Cardinality::ManyToOne);

                    // 1:1 and 1:N: each target can only be referenced once for
                    // this relationship type (inbound exclusivity).
                    // shortcut: counts the name's edges from every source type, so with one name
                    // on two domains the other domain's edges count too. Only test registries
                    // (register_ontology) reach here today; filter by source class when one ships.
                    if is_one_to_one || is_one_to_many {
                        let inbound = self
                            .relationships
                            .inbound(&rel.target, Some(&rel.rel_type))?;
                        if inbound.iter().any(|(_, src)| src != &koid) {
                            return Err(KError::InvalidObject(format!(
                                "cardinality violated: target {} already has '{}' from another source",
                                rel.target, rel.rel_type
                            )));
                        }
                    }

                    // Outbound-side checks: run once per unique rel_type.
                    if checked_outbound.insert(rel.rel_type.clone()) {
                        let req_count = *req_rel_counts.get(&rel.rel_type).unwrap_or(&0);
                        // 1:1 and N:1: source can only emit one relationship of this type.
                        if (is_one_to_one || is_many_to_one) && req_count > 1 {
                            return Err(KError::InvalidObject(format!(
                                "{} cardinality violated: {} '{}' relationships in request (max 1)",
                                if is_one_to_one { "1:1" } else { "N:1" },
                                req_count,
                                rel.rel_type
                            )));
                        }
                        // User-defined max_count on outbound relationships.
                        if let Some(max) = rel_def.max_count {
                            if req_count > max {
                                return Err(KError::InvalidObject(format!(
                                    "max_count cardinality violated: {} '{}' relationships (max {})",
                                    req_count, rel.rel_type, max
                                )));
                            }
                        }
                    }
                }
            }
        }
        // Enforce tenant quota on creation (Phase 5 multi-tenancy).
        if creating {
            self.tenants.check_create(req.context.tenant.as_deref())?;
        }
        // Field-level encryption (MRFC-0020 Phase 3).
        if let Some(ref fc) = self.field_crypto {
            if let Some(policy) = self
                .encryption_policies
                .read()
                .unwrap()
                .get(&req.metadata.type_name)
            {
                // The ciphertext travels with the object across callers and restarts.
                // Its key must follow the stored tenant, including admin writes made
                // without a tenant-scoped subject.
                let tenant = req.metadata.tenant.as_deref().unwrap_or("default");
                let encrypted = fc
                    .encrypt_fields(tenant, &req.metadata.type_name, &mut ko.properties, policy)
                    .map_err(|e| KError::Store(format!("field encrypt: {}", e)))?;
                if encrypted > 0 {
                    // Persist wrapped DEKs BEFORE the object commit: a crash in
                    // between leaves an orphan DEK record (harmless); the
                    // reverse would leave field ciphertext with no recoverable
                    // key. ponytail: unconditional rewrite (tens of bytes);
                    // dirty-tracking if this path gets hot.
                    // AG-31: read-and-write under the creation guard, so a
                    // rotation's adopt cannot land between them (this would
                    // rewrite the old KEK's wraps after the switch)
                    let _no_rotation = fc.envelope().creation_guard();
                    let mut batch = WriteBatch::new();
                    batch.put(
                        DEKS_STORAGE_KEY.to_vec(),
                        Envelope::encode_wrapped_deks(&fc.wrapped_deks()),
                    );
                    self.store
                        .write_batch(&batch)
                        .map_err(|e| KError::Store(format!("DEK persist: {}", e)))?;
                }
            }
        }
        // claims via Class B keep ClaimAsserted kind
        let kind = match (&req.origin, creating) {
            (Origin::Reason, _) | (Origin::SemanticEnrichment, _) => EventKind::ClaimAsserted,
            (_, true) => EventKind::Created,
            (_, false) => EventKind::Updated,
        };
        // AG-32b: the create's post-count rides the commit batch (computed
        // under pipe — the same value record_create adds below).
        let usage_row = if creating {
            let t = req
                .metadata
                .tenant
                .clone()
                .unwrap_or_else(|| "default".into());
            Some((t.clone(), self.tenants.usage(&t) + 1))
        } else {
            None
        };
        let (commit_ts, seq) = self.commit_version(
            pipe,
            ko,
            kind,
            req.origin.clone(),
            &req.context.subject.name,
            req.note.clone(),
            scoped_idem.as_deref().map(|k| (k, fingerprint)),
            head.as_ref(),
            usage_row.as_ref().map(|(t, n)| (t.as_str(), *n)),
            if source_grant && req.metadata.type_name == "aikoql:source-table" {
                match req.properties.get("source") {
                    Some(Value::Text(s)) => SourceCommit::Record(s),
                    _ => unreachable!("validated source"),
                }
            } else if source_grant {
                SourceCommit::Other
            } else {
                SourceCommit::None
            },
        )?;
        if creating {
            // AG-32: the live counter follows the stored metadata.tenant —
            // the same value rebuild reads from the head. The idempotent
            // replay path returned above, so a retried create never
            // double-counts.
            self.tenants.record_create(req.metadata.tenant.as_deref());
        }
        Ok(Remembered {
            koid,
            version: cur_v + 1,
            commit_ts,
            journal_seq: seq,
        })
    }

    // ---- transact (multi-object atomic commit) ------------------------------

    /// Atomically commit multiple remember operations as one batch.
    ///
    /// Guarantees:
    /// - all-or-nothing persistence (single StorageEngine::write_batch);
    /// - OCC checks use the snapshot taken before any write;
    /// - strict referential integrity resolves targets created within the batch;
    /// - gapless, monotone journal sequence for the whole batch.
    ///
    /// Idempotency keys inside transaction requests are not supported: a batch
    /// is already atomic and the caller can use an external idempotency token.
    pub fn transact(&self, ops: Vec<TransactionOp>) -> KResult<Vec<Remembered>> {
        for op in &ops {
            Self::refuse_managed_extensions(&op.request)?;
            self.refuse_hidden_request(&op.request)?;
        }
        Ok(self.transact_inner(ops, None, None, Writer::Plain)?.0)
    }

    /// Every evidence id names a live record `subject` reads, in the record's own tenant `scope`
    /// or shared (untenanted): a record readable in one scope never names another scope's records,
    /// whoever writes it. Any other id answers as one nothing was stored under, so a refusal tells
    /// nothing about another scope.
    /// Checks that `subject` may cite each piece of evidence in `scope`, and pins each to the
    /// version read here, or to the version `preset` names, which must still be the current one.
    /// The pins are checked again under the write lock (`recheck_evidence`).
    fn check_evidence(
        &self,
        subject: &Subject,
        evidence: &[KOID],
        scope: Option<&str>,
        preset: &BTreeMap<KOID, u64>,
    ) -> KResult<Value> {
        let mut pins = BTreeMap::new();
        for id in evidence {
            let head = self.head_object(id)?;
            if let Some(want) = preset.get(id) {
                let same = head.as_ref().is_some_and(|h| {
                    h.version == *want && h.lifecycle.state != LifecycleState::Deleted
                });
                if !same {
                    return Err(evidence_changed(Some(id)));
                }
            }
            let readable = head.as_ref().is_some_and(|head| {
                head.lifecycle.state != LifecycleState::Deleted
                    && head
                        .metadata
                        .tenant
                        .as_deref()
                        .is_none_or(|t| Some(t) == scope)
                    && self
                        .auth
                        .read()
                        .unwrap()
                        .authorize(subject, head, Action::Read)
                        .is_ok()
            });
            match head {
                Some(h) if readable => {
                    pins.insert(id.to_hex(), Value::Int(h.version as i64));
                }
                _ => return Err(KError::NotFound(*id)),
            }
        }
        Ok(Value::Map(pins))
    }

    /// Under the write lock: every piece of evidence a governed record of this batch pins is
    /// still there, at the pinned version, in the record's tenant and readable by its writer.
    fn recheck_evidence(
        &self,
        subject: &Subject,
        tenant: Option<&str>,
        props: &PropertyMap,
    ) -> KResult<()> {
        let pins = match props.get(EVIDENCE_VERSIONS) {
            None => return Ok(()),
            Some(Value::Map(pins)) => pins,
            Some(_) => return Err(evidence_changed(None)),
        };
        for (hex, pinned) in pins {
            let id = KOID::from_hex(hex).map_err(|_| evidence_changed(None))?;
            let ok = self.head_object(&id)?.is_some_and(|h| {
                Value::Int(h.version as i64) == *pinned
                    && h.lifecycle.state != LifecycleState::Deleted
                    && h.metadata
                        .tenant
                        .as_deref()
                        .is_none_or(|t| Some(t) == tenant)
                    && self
                        .auth
                        .read()
                        .unwrap()
                        .authorize(subject, &h, Action::Read)
                        .is_ok()
            });
            if !ok {
                return Err(evidence_changed(Some(&id)));
            }
        }
        Ok(())
    }

    /// Record a review decision on a proposal. The proposal itself never changes: its state is
    /// its newest decision.
    ///
    /// The decision lives in the proposal's tenant and carries its security; the caller must be
    /// able to read the proposal. The kernel checks the transition, the reviewer's role and that
    /// the reviewer did not ask for the review, under its write lock.
    pub fn review(
        &self,
        r: crate::knowledge::governance::Review,
    ) -> KResult<crate::knowledge::governance::Reviewed> {
        self.review_with_expectations(r, None, &BTreeMap::new())
    }

    /// Record a review only if the proposal and evidence still have the versions shown to
    /// the reviewer. The proposal pin is checked by the governance seal under the publication
    /// lock; evidence pins are checked before and again under that lock.
    pub fn review_with_expectations(
        &self,
        r: crate::knowledge::governance::Review,
        expected_target_version: Option<u64>,
        expected_evidence_versions: &BTreeMap<KOID, u64>,
    ) -> KResult<crate::knowledge::governance::Reviewed> {
        use crate::knowledge::governance::{ReviewKind, DECIDES, DECISION_TYPE};
        use crate::knowledge::proposal::{Basis, ProposalDef, PROPOSAL_TYPE};
        const MAX_REVIEW_EVIDENCE: usize = 20_000;
        if r.evidence.len() > MAX_REVIEW_EVIDENCE
            || expected_evidence_versions.len() > MAX_REVIEW_EVIDENCE
        {
            return Err(KError::InvalidObject(
                "too many review evidence references".into(),
            ));
        }
        // Evidence pins without a target pin can be checked against an older
        // proposal before the publication lock, then sealed onto a newer
        // proposal whose evidence set changed. Callers using conditional
        // review must pin the proposal as well as its evidence. The legacy
        // unconditional `review` path supplies neither kind of pin.
        if !expected_evidence_versions.is_empty() && expected_target_version.is_none() {
            return Err(evidence_changed(Some(&r.target)));
        }
        let target = self
            .head_object(&r.target)?
            .ok_or(KError::NotFound(r.target))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&r.context.subject, &target, Action::Read)?;
        let mut evidence = r.evidence.clone();
        let conditional =
            expected_target_version.is_some() || !expected_evidence_versions.is_empty();
        if target.metadata.type_name == PROPOSAL_TYPE {
            let proposal = ProposalDef::from_property_map(&target.properties)?;
            if conditional
                || (r.kind == ReviewKind::Approve && proposal.basis == Basis::ImportedDeclaration)
            {
                evidence.extend(proposal.evidence_refs);
                evidence.sort();
                evidence.dedup();
            }
        }
        if evidence.len() > MAX_REVIEW_EVIDENCE {
            return Err(KError::InvalidObject(
                "too many review evidence references".into(),
            ));
        }
        let evidence_ids: BTreeSet<KOID> = evidence.iter().copied().collect();
        // A conditional decision must pin the whole evidence set, not just a
        // caller-chosen subset. Otherwise a forged request can omit a changed
        // observation and still approve the proposal shown in Studio.
        if conditional
            && expected_evidence_versions
                .keys()
                .copied()
                .collect::<BTreeSet<_>>()
                != evidence_ids
        {
            return Err(evidence_changed(None));
        }
        let pins = self.check_evidence(
            &r.context.subject,
            &evidence,
            target.metadata.tenant.as_deref(),
            expected_evidence_versions,
        )?;
        let mut props = PropertyMap::new();
        if let Some(version) = expected_target_version {
            props.insert(
                "expected_target_version".into(),
                Value::Int(i64::try_from(version).map_err(|_| evidence_changed(Some(&r.target)))?),
            );
        }
        props.insert(EVIDENCE_VERSIONS.into(), pins);
        props.insert("target".into(), Value::Text(r.target.to_hex()));
        props.insert("kind".into(), Value::Text(r.kind.as_str().into()));
        if let Some(why) = &r.rationale {
            props.insert("rationale".into(), Value::Text(why.clone()));
        }
        props.insert(
            "evidence".into(),
            Value::List(evidence.iter().map(|e| Value::Text(e.to_hex())).collect()),
        );
        let mut req = RememberRequest::create(
            r.context.clone(),
            Metadata {
                type_name: DECISION_TYPE.into(),
                tenant: target.metadata.tenant.clone(),
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties = props;
        // whoever reads the proposal reads its decisions; the reviewer owns the record, which no
        // one may change or forget
        let mut acl = target.security.acl.clone();
        acl.push(AclEntry {
            principal: target.security.owner.clone(),
            action: Action::Read,
            effect: Effect::Allow,
        });
        req.security = Some(SecurityDescriptor {
            owner: r.context.subject.name.clone(),
            acl,
            classification: target.security.classification.clone(),
        });
        req.relationships = vec![RelationshipRef {
            rel_type: DECIDES.into(),
            target: r.target,
            direction: Direction::Outbound,
        }];
        let op = TransactionOp::new(r.context.clone(), req);
        Self::refuse_managed_extensions(&op.request)?;
        self.refuse_hidden_request(&op.request)?;
        let out = self
            .transact_inner(vec![op], None, None, Writer::Publication)?
            .0;
        let decision = out[0].koid;
        let state = match self
            .head_object(&decision)?
            .and_then(|h| h.properties.get("state").cloned())
        {
            Some(Value::Text(s)) => s,
            _ => return Err(KError::Store("a review stored no state".into())),
        };
        Ok(crate::knowledge::governance::Reviewed { decision, state })
    }

    /// Record one certification act on an element of an ontology's current version.
    ///
    /// Each act is a new record that never changes: the element's certification is its newest
    /// record. The record lives in the ontology's tenant and carries its security; the caller must
    /// be able to read the ontology. The kernel checks the certifier, the element and the order of
    /// acts, and sets the expiry from its own clock, under its write lock.
    pub fn certify(
        &self,
        c: crate::knowledge::governance::Certification,
    ) -> KResult<crate::knowledge::governance::Certified> {
        use crate::knowledge::governance::{CERTIFICATION_TYPE, CERTIFIES};
        let target = self
            .head_object(&c.ontology)?
            .ok_or(KError::NotFound(c.ontology))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&c.context.subject, &target, Action::Read)?;
        let pins = self.check_evidence(
            &c.context.subject,
            &c.evidence,
            target.metadata.tenant.as_deref(),
            &BTreeMap::new(),
        )?;
        let valid_for = i64::try_from(c.valid_for_millis)
            .map_err(|_| KError::InvalidObject("the validity is too long".into()))?;
        let mut props = PropertyMap::new();
        props.insert("ontology".into(), Value::Text(c.ontology.to_hex()));
        props.insert("section".into(), Value::Text(c.section));
        props.insert("element".into(), Value::Text(c.element));
        props.insert("kind".into(), Value::Text(c.kind.as_str().into()));
        props.insert("level".into(), Value::Text(c.level));
        props.insert("valid_for".into(), Value::Int(valid_for));
        props.insert(EVIDENCE_VERSIONS.into(), pins);
        if let Some(why) = c.rationale {
            props.insert("rationale".into(), Value::Text(why));
        }
        props.insert(
            "evidence".into(),
            Value::List(c.evidence.iter().map(|e| Value::Text(e.to_hex())).collect()),
        );
        let mut req = RememberRequest::create(
            c.context.clone(),
            Metadata {
                type_name: CERTIFICATION_TYPE.into(),
                tenant: target.metadata.tenant.clone(),
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties = props;
        // whoever reads the ontology reads its certifications; the certifier owns the record,
        // which no one may change or forget
        let mut acl = target.security.acl.clone();
        acl.push(AclEntry {
            principal: target.security.owner.clone(),
            action: Action::Read,
            effect: Effect::Allow,
        });
        req.security = Some(SecurityDescriptor {
            owner: c.context.subject.name.clone(),
            acl,
            classification: target.security.classification.clone(),
        });
        req.relationships = vec![RelationshipRef {
            rel_type: CERTIFIES.into(),
            target: c.ontology,
            direction: Direction::Outbound,
        }];
        let op = TransactionOp::new(c.context, req);
        Self::refuse_managed_extensions(&op.request)?;
        self.refuse_hidden_request(&op.request)?;
        let out = self
            .transact_inner(vec![op], None, None, Writer::Publication)?
            .0;
        Ok(crate::knowledge::governance::Certified {
            record: out[0].koid,
        })
    }

    /// Adopt a reviewed imported declaration batch in one CAS publication.
    /// The sealing gate rechecks every approval and the exact candidate set
    /// under the publication write lock.
    pub fn adopt_import_batch(
        &self,
        mut a: crate::knowledge::governance::ImportBatchAdoption,
    ) -> KResult<crate::knowledge::governance::Published> {
        use crate::knowledge::governance::{
            import_batch_definition, DecisionInput, Publication, REVIEW_POLICY,
        };
        use crate::knowledge::ontology::{OntologyDef, ONTOLOGY_TYPE};
        use crate::knowledge::proposal::{
            legacy_import_rank, EvidenceDef, ProposalDef, RunDef, EVIDENCE_TYPE, PROPOSAL_TYPE,
            RUN_TYPE,
        };
        use sha2::{Digest, Sha256};
        if a.proposals.is_empty()
            || a.proposals.len() > 10_000
            || a.namespace.is_empty()
            || a.version.is_empty()
        {
            return Err(KError::InvalidObject("invalid import batch".into()));
        }
        // The request is a set of approvals, not a way to choose mapping
        // precedence. Restore the importer's sealed order before computing
        // the retry identity or building the ontology.
        let first = self.get(a.context.clone(), &a.proposals[0])?;
        if first.metadata.type_name != PROPOSAL_TYPE {
            return Err(KError::InvalidObject("invalid import proposal".into()));
        }
        let first = ProposalDef::from_property_map(&first.properties)?;
        let run = self.get(a.context.clone(), &first.run)?;
        if run.metadata.type_name != RUN_TYPE {
            return Err(KError::InvalidObject("invalid import run".into()));
        }
        let run = RunDef::from_property_map(&run.properties)?;
        let ordered = if run.proposal_order.is_empty() {
            let mut ranked = Vec::with_capacity(a.proposals.len());
            for id in &a.proposals {
                let head = self.get(a.context.clone(), id)?;
                if head.metadata.type_name != PROPOSAL_TYPE
                    || head.metadata.tenant != a.context.subject.tenant
                {
                    return Err(KError::InvalidObject(
                        "invalid legacy import proposal".into(),
                    ));
                }
                let proposal = ProposalDef::from_property_map(&head.properties)?;
                if proposal.run != first.run || proposal.evidence_refs.len() != 1 {
                    return Err(KError::InvalidObject(
                        "invalid legacy import evidence".into(),
                    ));
                }
                let evidence_head = self.get(a.context.clone(), &proposal.evidence_refs[0])?;
                if evidence_head.metadata.type_name != EVIDENCE_TYPE
                    || evidence_head.metadata.tenant != a.context.subject.tenant
                {
                    return Err(KError::InvalidObject(
                        "invalid legacy import evidence".into(),
                    ));
                }
                let evidence = EvidenceDef::from_property_map(&evidence_head.properties)?;
                let rank =
                    legacy_import_rank(&proposal.kind, &evidence.subject).ok_or_else(|| {
                        KError::InvalidObject("legacy import order is invalid".into())
                    })?;
                ranked.push((rank, *id));
            }
            ranked.sort_by_key(|(rank, _)| *rank);
            if ranked.windows(2).any(|pair| pair[0].0 == pair[1].0) {
                return Err(KError::InvalidObject(
                    "legacy import order is invalid".into(),
                ));
            }
            ranked.into_iter().map(|(_, id)| id).collect()
        } else {
            run.proposal_order
        };
        let supplied: std::collections::BTreeSet<_> = a.proposals.iter().copied().collect();
        let recorded: std::collections::BTreeSet<_> = ordered.iter().copied().collect();
        if ordered.len() != a.proposals.len()
            || supplied.len() != a.proposals.len()
            || supplied != recorded
        {
            return Err(KError::InvalidObject(
                "import proposal order is invalid".into(),
            ));
        }
        a.proposals = ordered;
        let mut digest = Sha256::new();
        for value in [&a.namespace, &a.version] {
            digest.update((value.len() as u64).to_le_bytes());
            digest.update(value.as_bytes());
        }
        digest.update(a.expected_version.to_le_bytes());
        digest.update(
            a.ontology
                .map_or_else(|| "new".into(), |id| id.to_hex())
                .as_bytes(),
        );
        for id in &a.proposals {
            digest.update(id.to_hex().as_bytes());
        }
        let retry_key = format!("import_batch:{:x}", digest.finalize());
        let current = if let Some(id) = a.ontology {
            let head = self.get(a.context.clone(), &id)?;
            let stale = || KError::VersionConflict {
                koid: id,
                expected: a.expected_version,
                found: head.version,
            };
            if head.metadata.type_name != ONTOLOGY_TYPE {
                return Err(KError::InvalidObject("ontology version changed".into()));
            }
            if head.version == a.expected_version {
                Some(head)
            } else if head.version > a.expected_version && a.expected_version > 0 {
                // A committed retry must rebuild the original transaction body.
                // Read one indexed historical version only when its transaction
                // record exists; the writer still compares the full body hash.
                let scope = a.context.subject.tenant.as_deref().unwrap_or("");
                let retry_id = format!("publication:{}:{scope}{retry_key}", scope.len());
                if self.repo.txn_record(&retry_id)?.is_none() {
                    return Err(stale());
                }
                let index = usize::try_from(a.expected_version - 1)
                    .map_err(|_| KError::InvalidObject("ontology version changed".into()))?;
                let timestamp = head
                    .event_refs
                    .get(index)
                    .ok_or_else(|| KError::InvalidObject("ontology version changed".into()))?
                    .commit_ts;
                let previous = self.get_at(a.context.clone(), &id, timestamp)?;
                if previous.version != a.expected_version {
                    return Err(KError::InvalidObject("ontology version changed".into()));
                }
                Some(previous)
            } else {
                return Err(stale());
            }
        } else {
            if a.expected_version != 0 {
                return Err(KError::InvalidObject(
                    "new ontology expects version zero".into(),
                ));
            }
            None
        };
        let base = if let Some(head) = &current {
            let def = OntologyDef::from_property_map(&head.properties)?;
            if def.namespace != a.namespace {
                return Err(KError::InvalidObject("ontology namespace changed".into()));
            }
            def
        } else {
            OntologyDef {
                namespace: a.namespace.clone(),
                version: a.version.clone(),
                ..OntologyDef::default()
            }
        };
        let mut proposals = Vec::with_capacity(a.proposals.len());
        for id in &a.proposals {
            let head = self.get(a.context.clone(), id)?;
            if head.metadata.type_name != PROPOSAL_TYPE
                || head.metadata.tenant != a.context.subject.tenant
            {
                return Err(KError::InvalidObject(
                    "import proposal is out of scope".into(),
                ));
            }
            proposals.push(ProposalDef::from_property_map(&head.properties)?);
        }
        let def = import_batch_definition(base, &proposals, &a.version, current.is_some())?;
        let metadata = current.as_ref().map_or_else(
            || Metadata {
                type_name: ONTOLOGY_TYPE.into(),
                tenant: a.context.subject.tenant.clone(),
                schema_version: 1,
                tags: Vec::new(),
            },
            |head| head.metadata.clone(),
        );
        let mut publication = Publication::direct(
            a.context,
            a.ontology,
            a.expected_version,
            metadata,
            def.to_property_map(),
        );
        publication.idempotency_key = Some(retry_key);
        if let Some(head) = current {
            publication.security = Some(head.security);
        }
        publication.decision = DecisionInput {
            kind: "import_batch".into(),
            policy: REVIEW_POLICY.into(),
            policy_version: 1,
            rationale: a.rationale,
            evidence: a.proposals,
            evidence_versions: BTreeMap::new(),
            expected_policy_generation: None,
            proposal: None,
        };
        self.publish_ontology(publication)
    }

    /// Adopt an approved term proposal: publish the ontology's next version with the term added.
    ///
    /// The kernel builds the term from the proposal (its label, spellings and evidence) and the
    /// meaning the caller gives it, and publishes against the head it read; under its write lock it
    /// checks the proposal is still approved, of the ontology's tenant and namespace, and that the
    /// version adds only that term. The proposal is adopted once and never changes.
    pub fn adopt_term(
        &self,
        a: crate::knowledge::governance::Adoption,
    ) -> KResult<crate::knowledge::governance::Published> {
        use crate::knowledge::definitions::{DefinitionStatus, TermAlias, TermDef};
        use crate::knowledge::governance::{
            review_state, term_id, DecisionInput, Publication, ADOPT, REVIEW_POLICY,
        };
        use crate::knowledge::proposal::{ProposalDef, ProposalKind, PROPOSAL_TYPE};
        let gov = |koid: &KOID| {
            crate::knowledge::ontology::diagnostic_at("ONT-GOV-008", Some(koid), "record")
        };
        let auth = |koid: &KOID| -> KResult<KnowledgeObject> {
            let head = self.head_object(koid)?.ok_or(KError::NotFound(*koid))?;
            self.auth
                .read()
                .unwrap()
                .authorize(&a.context.subject, &head, Action::Read)?;
            Ok(head)
        };
        let ontology = auth(&a.ontology)?;
        let proposal = auth(&a.proposal)?;
        if ontology.metadata.type_name != crate::knowledge::ontology::ONTOLOGY_TYPE
            || proposal.metadata.type_name != PROPOSAL_TYPE
        {
            return Err(gov(&a.proposal));
        }
        let p = ProposalDef::from_property_map(&proposal.properties)?;
        let Value::Map(candidate) = &p.candidate else {
            return Err(gov(&a.proposal));
        };
        let (ProposalKind::Term, Some(Value::Text(term))) = (&p.kind, candidate.get("term")) else {
            return Err(gov(&a.proposal));
        };
        let state = review_state(&SealView(self), &a.proposal)?;
        let approval = match (state.state.as_str(), state.decision) {
            ("approved", Some(d)) => d,
            _ => return Err(gov(&a.proposal)),
        };
        let mut def =
            crate::knowledge::ontology::OntologyDef::from_property_map(&ontology.properties)?;
        if def.origin == Some(crate::knowledge::ontology::OntologyOrigin::Imported) {
            // A reviewed local edit to an imported ontology makes its lineage hybrid.
            def.origin = Some(crate::knowledge::ontology::OntologyOrigin::Hybrid);
        }
        let id = term_id(term);
        if def.terms.iter().any(|t| t.id == id) {
            return Err(gov(&a.proposal));
        }
        let aliases = match candidate.get("spellings") {
            Some(Value::List(l)) => l
                .iter()
                .filter_map(|v| match v {
                    Value::Text(t) if t != term && !t.trim().is_empty() => Some(TermAlias {
                        text: t.clone(),
                        locale: None,
                        preferred: false,
                        source: None,
                    }),
                    _ => None,
                })
                .collect(),
            _ => vec![],
        };
        let mut evidence_refs: Vec<String> = p.evidence_refs.iter().map(KOID::to_hex).collect();
        evidence_refs.push(a.proposal.to_hex());
        def.terms.push(TermDef {
            id,
            label: term.clone(),
            aliases,
            description: a.description,
            refers_to: a.refers_to,
            locale: None,
            domain: None,
            evidence_refs,
            status: DefinitionStatus::Approved,
        });
        let mut publication = Publication::direct(
            a.context,
            Some(a.ontology),
            ontology.version,
            ontology.metadata.clone(),
            def.to_property_map(),
        );
        // the approval's own evidence, at the versions the approval checked: evidence changed
        // since the review refuses the adoption (`ONT-GOV-010`)
        let approval_pins: BTreeMap<KOID, u64> = match self
            .head_object(&approval)?
            .and_then(|d| d.properties.get(EVIDENCE_VERSIONS).cloned())
        {
            Some(Value::Map(m)) => m
                .iter()
                .filter_map(|(hex, v)| match (KOID::from_hex(hex), v) {
                    (Ok(id), Value::Int(v)) if *v >= 0 => Some((id, *v as u64)),
                    _ => None,
                })
                .collect(),
            _ => BTreeMap::new(),
        };
        let mut evidence = vec![a.proposal, approval];
        evidence.extend(approval_pins.keys().copied());
        publication.decision = DecisionInput {
            kind: ADOPT.into(),
            policy: REVIEW_POLICY.into(),
            policy_version: 1,
            rationale: a.rationale,
            evidence,
            evidence_versions: approval_pins,
            // the generation the approval was made under: a policy changed since needs a review
            expected_policy_generation: self.head_object(&approval)?.and_then(|d| {
                match d.properties.get("policy_generation") {
                    Some(Value::Int(g)) if *g >= 0 => Some(*g as u64),
                    _ => None,
                }
            }),
            proposal: Some(a.proposal),
        };
        self.publish_ontology(publication)
    }

    /// An element's certification as `subject` reads it, against the kernel clock and the
    /// element as the ontology's current version defines it.
    pub fn certification(
        &self,
        subject: &Subject,
        ontology: &KOID,
        section: &str,
        element: &str,
    ) -> KResult<crate::knowledge::governance::CertificationStatus> {
        let head = self
            .head_object(ontology)?
            .ok_or(KError::NotFound(*ontology))?;
        self.auth
            .read()
            .unwrap()
            .authorize(subject, &head, Action::Read)?;
        crate::knowledge::governance::certification_status(
            &SealView(self),
            &head,
            section,
            element,
            self.clock.millis(),
        )
    }

    /// Every element of the ontology's current version that has a certification record, with its
    /// certification as `subject` reads it, ordered by section and element. Each record is read
    /// once.
    pub fn certifications(
        &self,
        subject: &Subject,
        ontology: &KOID,
    ) -> KResult<
        Vec<(
            String,
            String,
            crate::knowledge::governance::CertificationStatus,
        )>,
    > {
        let head = self
            .head_object(ontology)?
            .ok_or(KError::NotFound(*ontology))?;
        self.auth
            .read()
            .unwrap()
            .authorize(subject, &head, Action::Read)?;
        crate::knowledge::governance::certification_statuses(
            &SealView(self),
            &head,
            self.clock.millis(),
        )
    }

    /// A proposal's review state as `subject` reads it: `proposed` until a decision is recorded.
    pub fn review_state(&self, subject: &Subject, target: &KOID) -> KResult<String> {
        let head = self.head_object(target)?.ok_or(KError::NotFound(*target))?;
        self.auth
            .read()
            .unwrap()
            .authorize(subject, &head, Action::Read)?;
        crate::knowledge::governance::review_state(&SealView(self), target).map(|r| r.state)
    }

    /// Publish one ontology version with its impact report and decision, in one batch.
    ///
    /// The ontology write goes through every check a write does (the ontology gate, the schema,
    /// property rules); the kernel then fills in the semantic version, the impact report's account
    /// of the change and the decision's actor and version from the head it reads under its write
    /// lock. A stale `expected_version` refuses the whole batch.
    /// Deploys a version of the governance policy `policy_id` in `subject`'s tenant scope. An
    /// unchanged definition returns the current version; a changed one, or one deployed after a
    /// retirement, is a new version. Only an administrator deploys.
    pub fn deploy_governance_policy(
        &self,
        subject: &Subject,
        policy_id: &str,
        definition: Value,
    ) -> KResult<crate::knowledge::governance::PolicyRef> {
        use crate::knowledge::governance::{policy_digest, POLICY_ACTIVE};
        let scope = subject.tenant.as_deref();
        let koid = self.policy_operation(subject, scope, policy_id)?;
        let digest = policy_digest(&definition);
        let head = self.head_object(&koid)?;
        if let Ok(now) =
            crate::knowledge::governance::policy_in_force(&SealView(self), scope, policy_id)
        {
            if now.generation > 0 && now.policy_digest == digest {
                return Ok(now);
            }
        }
        let last_version = head
            .as_ref()
            .and_then(|h| match h.properties.get("policy_version") {
                Some(Value::Int(v)) if *v > 0 => Some(*v as u64),
                _ => None,
            })
            .unwrap_or(0);
        let mut props = PropertyMap::new();
        props.insert("policy_id".into(), Value::Text(policy_id.into()));
        props.insert("definition".into(), definition);
        props.insert("policy_version".into(), Value::Int(last_version as i64 + 1));
        props.insert("policy_digest".into(), Value::Text(digest));
        props.insert("state".into(), Value::Text(POLICY_ACTIVE.into()));
        self.write_policy(subject, scope, koid, head.as_ref(), props)?;
        crate::knowledge::governance::policy_in_force(&SealView(self), scope, policy_id)
    }

    /// Retires the governance policy `policy_id`: no decision is made under it until a new
    /// version is deployed. `expected_generation` is the generation the caller read.
    pub fn retire_governance_policy(
        &self,
        subject: &Subject,
        policy_id: &str,
        expected_generation: u64,
    ) -> KResult<crate::knowledge::governance::PolicyRef> {
        use crate::knowledge::governance::POLICY_RETIRED;
        let scope = subject.tenant.as_deref();
        let koid = self.policy_operation(subject, scope, policy_id)?;
        let now = crate::knowledge::governance::policy_in_force(&SealView(self), scope, policy_id)?;
        let head = self.head_object(&koid)?;
        let Some(h) = head
            .as_ref()
            .filter(|_| now.generation == expected_generation && now.generation > 0)
        else {
            return Err(crate::knowledge::ontology::diagnostic_at(
                "ONT-GOV-011",
                Some(&koid),
                "record",
            ));
        };
        let mut props = h.properties.clone();
        props.insert("state".into(), Value::Text(POLICY_RETIRED.into()));
        let out = self.write_policy(subject, scope, koid, Some(h), props)?;
        Ok(crate::knowledge::governance::PolicyRef {
            generation: out.version,
            ..now
        })
    }

    /// The authoritative active version an active-version record names, as `subject` reads it.
    pub fn active_ontology(
        &self,
        subject: &Subject,
        pointer: &KOID,
    ) -> KResult<Option<crate::knowledge::governance::ActiveOntology>> {
        let Some(head) = self.head_object(pointer)? else {
            return Ok(None);
        };
        if head.metadata.type_name != crate::knowledge::governance::ACTIVE_ONTOLOGY_TYPE {
            return Ok(None);
        }
        self.auth
            .read()
            .unwrap()
            .authorize(subject, &head, Action::Read)?;
        crate::knowledge::governance::ActiveOntology::of(&head).map(Some)
    }

    /// The version of the governance policy `policy_id` in force in `subject`'s tenant scope.
    pub fn governance_policy(
        &self,
        subject: &Subject,
        policy_id: &str,
    ) -> KResult<crate::knowledge::governance::PolicyRef> {
        crate::knowledge::governance::policy_in_force(
            &SealView(self),
            subject.tenant.as_deref(),
            policy_id,
        )
    }

    /// The id of `policy_id` in `scope`, once `subject` may change governance policies there.
    fn policy_operation(
        &self,
        subject: &Subject,
        scope: Option<&str>,
        policy_id: &str,
    ) -> KResult<KOID> {
        let koid = crate::knowledge::governance::policy_koid(scope, policy_id);
        if !subject.is_admin() {
            return Err(KError::AccessDenied {
                subject: subject.name.clone(),
                action: Action::Write,
                koid,
            });
        }
        if policy_id.is_empty() || policy_id.len() > 128 || policy_id.chars().any(char::is_control)
        {
            return Err(KError::InvalidObject(
                "a governance policy id is 1 to 128 printable characters".into(),
            ));
        }
        Ok(koid)
    }

    /// Whether a write touches a source registration: it is one, or it replaces one.
    fn is_source_registration(ty: &str, head: Option<&KnowledgeObject>) -> bool {
        use crate::knowledge::governance::SOURCE_REGISTRATION_TYPE as T;
        ty == T || head.is_some_and(|h| h.metadata.type_name == T)
    }

    /// Whether a write touches a source-freshness record: it is one, or it replaces one.
    fn is_source_freshness(ty: &str, head: Option<&KnowledgeObject>) -> bool {
        use crate::knowledge::governance::SOURCE_FRESHNESS_TYPE as T;
        ty == T || head.is_some_and(|h| h.metadata.type_name == T)
    }

    /// AIKOQL-001: one version of the registration of source `name` in `subject`'s tenant, written
    /// by the source registry only, against `expected_version` (0 = a new registration). Admin
    /// only. The caller checks the configuration and tests its connection first; the kernel
    /// stores what it is given under the registration's id and refuses everything else.
    pub fn write_source_registration(
        &self,
        subject: &Subject,
        name: &str,
        expected_version: u64,
        props: PropertyMap,
    ) -> KResult<Remembered> {
        self.write_source_registration_checked(subject, name, expected_version, props, &|| Ok(()))
    }

    /// `write_source_registration`, with `check` run under the commit lock just before the write:
    /// every write that committed before is visible to it, and none can commit between it and
    /// the write. An `Err` from `check` stores nothing and is returned as it is. This is an
    /// embedded admin writer: its caller supplies the live connector check. The REST/MCP
    /// `source_register` path performs that check before invoking this method.
    pub fn write_source_registration_checked(
        &self,
        subject: &Subject,
        name: &str,
        expected_version: u64,
        props: PropertyMap,
        check: &dyn Fn() -> KResult<()>,
    ) -> KResult<Remembered> {
        use crate::knowledge::governance::{source_registration_koid, SOURCE_REGISTRATION_TYPE};
        let tenant = subject.tenant.as_deref();
        let deterministic = source_registration_koid(tenant, name);
        if !subject.is_admin() {
            return Err(KError::AccessDenied {
                subject: subject.name.clone(),
                action: Action::Write,
                koid: deterministic,
            });
        }
        let indexed = self.repo.source_registration_name_koid(tenant, name)?;
        let mut koid = indexed.unwrap_or(deterministic);
        // A caller on an older release could create an unrelated head at the predictable ID,
        // even in another tenant. The registry writer never overwrites it; a private name index
        // points to a fresh ID instead, atomically with the new registration.
        if expected_version == 0 && indexed.is_none() && self.head_object(&koid)?.is_some() {
            koid = self.idgen.lock().unwrap().next(self.clock.millis());
        }
        let named = matches!(props.get("name"), Some(Value::Text(n)) if n == name);
        if name.is_empty()
            || name.len() > 64
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            || !named
        {
            return Err(KError::InvalidObject(
                "a source registration names its source: 1-64 characters of [A-Za-z0-9_-]".into(),
            ));
        }
        validate_source_registration_properties(subject, name, &props)?;
        let mut req = RememberRequest::create(
            subject.clone(),
            Metadata {
                type_name: SOURCE_REGISTRATION_TYPE.into(),
                tenant: tenant.map(String::from),
                schema_version: 1,
                tags: vec![],
            },
        );
        req.koid = Some(koid);
        req.expected_version = Some(expected_version);
        req.properties = props;
        // only the system and admins read it: it names where a secret lives
        req.security = Some(SecurityDescriptor {
            owner: "system".into(),
            acl: vec![],
            classification: None,
        });
        req.origin = Origin::Human;
        let op = TransactionOp::new(subject.clone(), req);
        Self::refuse_managed_extensions(&op.request)?;
        let guarded = || {
            let current = self.repo.source_registration_name_koid(tenant, name)?;
            if current.is_some_and(|id| id != koid) || (expected_version == 0 && current.is_some())
            {
                return Err(KError::InvalidObject(
                    "source name was registered concurrently".into(),
                ));
            }
            if expected_version > 0 {
                let mut old = self.head_object(&koid)?.ok_or_else(|| {
                    KError::InvalidObject("source registration head is missing".into())
                })?;
                if old.metadata.type_name != SOURCE_REGISTRATION_TYPE
                    || old.metadata.tenant.as_deref() != tenant
                {
                    return Err(KError::InvalidObject(
                        "source registration update targets an unrelated object".into(),
                    ));
                }
                if let Some(fc) = &self.field_crypto {
                    self.decrypt_read(fc, tenant, &mut old)?;
                }
                if !matches!(old.properties.get("name"), Some(Value::Text(n)) if n == name) {
                    return Err(KError::InvalidObject(
                        "source registration update targets an unrelated object".into(),
                    ));
                }
            }
            check()
        };
        let mut out = self
            .transact_guarded(vec![op], None, None, Writer::SourceRegistry, Some(&guarded))?
            .0;
        out.pop()
            .ok_or_else(|| KError::Store("a source registration write stored nothing".into()))
    }

    /// AIKOQL P1-1: record per-container import freshness, rewritten in place on each import so
    /// its history is the container's freshness log. Written by the import path only; the record
    /// self-describes its source and physical type and is refused otherwise.
    pub fn write_source_freshness(
        &self,
        subject: &Subject,
        source: &str,
        physical_type: &str,
        props: PropertyMap,
    ) -> KResult<Remembered> {
        use crate::knowledge::governance::{source_freshness_koid, SOURCE_FRESHNESS_TYPE};
        let tenant = subject.tenant.as_deref();
        let koid = source_freshness_koid(tenant, source, physical_type);
        if !subject.is_admin() {
            return Err(KError::AccessDenied {
                subject: subject.name.clone(),
                action: Action::Write,
                koid,
            });
        }
        if source.is_empty()
            || source.len() > 64
            || physical_type.is_empty()
            || physical_type.len() > 256
        {
            return Err(KError::InvalidObject(
                "a freshness record names its source (1-64) and physical type (1-256)".into(),
            ));
        }
        if !matches!(props.get("source"), Some(Value::Text(s)) if s == source)
            || !matches!(props.get("physical_type"), Some(Value::Text(p)) if p == physical_type)
        {
            return Err(KError::InvalidObject(
                "a freshness record self-describes its source and physical_type".into(),
            ));
        }
        let expected_version = match self.head_object(&koid)? {
            Some(h) => {
                if h.metadata.type_name != SOURCE_FRESHNESS_TYPE
                    || h.metadata.tenant.as_deref() != tenant
                {
                    return Err(KError::InvalidObject(
                        "source freshness update targets an unrelated object".into(),
                    ));
                }
                h.version
            }
            None => 0,
        };
        let mut req = RememberRequest::create(
            subject.clone(),
            Metadata {
                type_name: SOURCE_FRESHNESS_TYPE.into(),
                tenant: tenant.map(String::from),
                schema_version: 1,
                tags: vec![],
            },
        );
        req.koid = Some(koid);
        req.expected_version = Some(expected_version);
        req.properties = props;
        req.security = Some(SecurityDescriptor {
            owner: "system".into(),
            acl: vec![],
            classification: None,
        });
        req.origin = Origin::Human;
        let op = TransactionOp::new(subject.clone(), req);
        Self::refuse_managed_extensions(&op.request)?;
        let mut out = self
            .transact_inner(vec![op], None, None, Writer::Freshness)?
            .0;
        out.pop()
            .ok_or_else(|| KError::Store("a source freshness write stored nothing".into()))
    }

    /// One policy record version, written by the policy writer only, against the head read.
    fn write_policy(
        &self,
        subject: &Subject,
        scope: Option<&str>,
        koid: KOID,
        head: Option<&KnowledgeObject>,
        props: PropertyMap,
    ) -> KResult<Remembered> {
        let mut req = RememberRequest::create(
            subject.clone(),
            Metadata {
                type_name: crate::knowledge::governance::GOVERNANCE_POLICY_TYPE.into(),
                tenant: scope.map(String::from),
                schema_version: 1,
                tags: vec![],
            },
        );
        req.koid = Some(koid);
        req.expected_version = Some(head.map_or(0, |h| h.version));
        req.properties = props;
        // everyone in the scope may read the rules decisions are made under
        req.security = Some(SecurityDescriptor {
            owner: subject.name.clone(),
            acl: vec![AclEntry {
                principal: "*".into(),
                action: Action::Read,
                effect: Effect::Allow,
            }],
            classification: None,
        });
        req.origin = Origin::Human;
        let op = TransactionOp::new(subject.clone(), req);
        Self::refuse_managed_extensions(&op.request)?;
        let mut out = self.transact_inner(vec![op], None, None, Writer::Policy)?.0;
        out.pop()
            .ok_or_else(|| KError::Store("a policy write stored nothing".into()))
    }

    pub fn publish_ontology(
        &self,
        p: crate::knowledge::governance::Publication,
    ) -> KResult<crate::knowledge::governance::Published> {
        use crate::knowledge::governance::{DECISION_TYPE, IMPACT_TYPE};
        let pins = self.check_evidence(
            &p.context.subject,
            &p.decision.evidence,
            p.metadata.tenant.as_deref(),
            &p.decision.evidence_versions,
        )?;
        let tenant = p.metadata.tenant.as_deref();
        // a retry under the same key must be the same body: its new records get ids from the key
        let keyed = |part: &str| {
            p.idempotency_key.as_deref().map(|key| {
                crate::knowledge::proposal::content_koid(
                    "aikoql:publication/1",
                    &[
                        &crate::knowledge::proposal::tenant_bytes(tenant),
                        key.as_bytes(),
                        part.as_bytes(),
                    ],
                )
            })
        };
        let koid = p
            .koid
            .or_else(|| keyed("ontology"))
            .unwrap_or_else(|| self.idgen.lock().unwrap().next(self.clock.millis()));
        let namespace = match p.properties.get("namespace") {
            Some(Value::Text(ns)) => ns.clone(),
            _ => crate::knowledge::ontology::DEFAULT_NAMESPACE.into(),
        };
        let pointer = crate::knowledge::governance::active_pointer_koid(tenant, &namespace, &koid);
        let hex = Value::Text(koid.to_hex());
        let record = |ty: &str, props: PropertyMap| {
            let mut r = RememberRequest::create(
                p.context.clone(),
                Metadata {
                    type_name: ty.into(),
                    tenant: p.metadata.tenant.clone(),
                    schema_version: 1,
                    tags: vec![],
                },
            );
            r.properties = props;
            r.security = p.security.clone();
            r
        };
        let mut ontology = RememberRequest::create(p.context.clone(), p.metadata.clone());
        ontology.metadata.type_name = crate::knowledge::ontology::ONTOLOGY_TYPE.into();
        ontology.koid = Some(koid);
        ontology.expected_version = Some(p.expected_version);
        ontology.properties = p.properties;
        ontology.security = p.security.clone();
        ontology.note = p.note;

        let mut impact = PropertyMap::new();
        impact.insert("ontology".into(), hex.clone());
        let dependents = p
            .dependents
            .iter()
            .map(|d| {
                let mut m = PropertyMap::new();
                m.insert("kind".into(), Value::Text(d.kind.clone()));
                m.insert("koid".into(), Value::Text(d.koid.to_hex()));
                m.insert(
                    "uses".into(),
                    Value::List(d.uses.iter().cloned().map(Value::Text).collect()),
                );
                Value::Map(m)
            })
            .collect();
        impact.insert("dependents".into(), Value::List(dependents));
        impact.insert(
            "dependents_truncated".into(),
            Value::Bool(p.dependents_truncated),
        );
        if let Some(v) = p.rolled_back_from {
            impact.insert("rolled_back_from".into(), Value::Int(v as i64));
        }

        let mut decision = PropertyMap::new();
        decision.insert("target".into(), hex);
        decision.insert("kind".into(), Value::Text(p.decision.kind.clone()));
        // the policy is read now, from a snapshot, and checked again under the write lock
        let in_force = crate::knowledge::governance::policy_in_force(
            &SealView(self),
            p.metadata.tenant.as_deref(),
            &p.decision.policy,
        )?;
        let expected = p
            .decision
            .expected_policy_generation
            .unwrap_or(in_force.generation);
        if expected != in_force.generation {
            return Err(crate::knowledge::ontology::diagnostic_at(
                "ONT-GOV-011",
                Some(&crate::knowledge::governance::policy_koid(
                    p.metadata.tenant.as_deref(),
                    &p.decision.policy,
                )),
                "record",
            ));
        }
        decision.insert("policy".into(), Value::Text(p.decision.policy.clone()));
        decision.insert(
            "expected_policy_generation".into(),
            Value::Int(expected as i64),
        );
        if let Some(r) = &p.decision.rationale {
            decision.insert("rationale".into(), Value::Text(r.clone()));
        }
        decision.insert(
            "evidence".into(),
            Value::List(
                p.decision
                    .evidence
                    .iter()
                    .map(|e| Value::Text(e.to_hex()))
                    .collect(),
            ),
        );

        decision.insert(EVIDENCE_VERSIONS.into(), pins);
        if let Some(proposal) = p.decision.proposal {
            decision.insert("proposal".into(), Value::Text(proposal.to_hex()));
        }
        let mut impact = record(IMPACT_TYPE, impact);
        if let Some(id) = keyed("impact") {
            impact.koid = Some(id);
            impact.expected_version = Some(0);
        }
        impact.relationships = vec![RelationshipRef {
            rel_type: crate::knowledge::governance::DESCRIBES.into(),
            target: koid,
            direction: Direction::Outbound,
        }];
        let mut decision = record(DECISION_TYPE, decision);
        if let Some(id) = keyed("decision") {
            decision.koid = Some(id);
            decision.expected_version = Some(0);
        }
        let import_targets: Vec<KOID> = if p.decision.kind == "import_batch" {
            p.decision.evidence.clone()
        } else {
            Vec::new()
        };
        decision.relationships = std::iter::once(koid)
            .chain(p.decision.proposal)
            .chain(import_targets)
            .map(|target| RelationshipRef {
                rel_type: crate::knowledge::governance::DECIDES.into(),
                target,
                direction: Direction::Outbound,
            })
            .collect();
        // the ontology's active version moves in the same commit; sealing fills it in under the
        // write lock, and the ontology's expected version orders publications of one ontology
        let mut active = PropertyMap::new();
        active.insert("ontology".into(), Value::Text(koid.to_hex()));
        active.insert("namespace".into(), Value::Text(namespace));
        let mut active = record(crate::knowledge::governance::ACTIVE_ONTOLOGY_TYPE, active);
        active.koid = Some(pointer);
        // it moves once per publication, in lockstep with the ontology: its version trails the
        // ontology's by a fixed gap (0 for one born published; more for one stored before it had
        // an active record). The gap never changes, so a retried publication sends the same body.
        active.expected_version = Some(match self.head_object(&pointer)? {
            None => 0,
            Some(ptr) => {
                let onto = self.head_object(&koid)?.map_or(0, |o| o.version);
                p.expected_version
                    .saturating_sub(onto.saturating_sub(ptr.version))
            }
        });
        let ops = vec![
            TransactionOp::new(p.context.clone(), ontology),
            TransactionOp::new(p.context.clone(), impact),
            TransactionOp::new(p.context.clone(), decision),
            TransactionOp::new(p.context.clone(), active),
        ];
        let retry_id = p.idempotency_key.as_deref().map(|key| {
            let t = tenant.unwrap_or("");
            format!("publication:{}:{t}{key}", t.len())
        });
        for op in &ops {
            Self::refuse_managed_extensions(&op.request)?;
            self.refuse_hidden_request(&op.request)?;
        }
        #[cfg(test)]
        if let Some(hook) = BEFORE_PUBLICATION_COMMIT.with(|h| h.borrow_mut().take()) {
            hook();
        }
        let out = self
            .transact_inner(ops, None, retry_id.as_deref(), Writer::Publication)?
            .0;
        #[cfg(test)]
        if let Some(hook) = AFTER_PUBLICATION_COMMIT.with(|h| h.borrow_mut().take()) {
            hook();
        }
        // the version this batch committed, never the head: a later publication may already be on it
        let committed = self
            .repo
            .scan_object_versions(&koid)?
            .into_iter()
            .find(|(_, ko)| ko.version == out[0].version);
        let semantic_version =
            match committed.and_then(|(_, ko)| ko.properties.get("semantic_version").cloned()) {
                Some(Value::Text(v)) => v,
                _ => {
                    return Err(KError::Store(
                        "a publication stored no semantic version".into(),
                    ))
                }
            };
        Ok(crate::knowledge::governance::Published {
            koid,
            version: out[0].version,
            semantic_version,
            impact: out[1].koid,
            decision: out[2].koid,
            active: out[3].koid,
        })
    }

    /// `transact` for discovery: the one path allowed to write proposal, evidence and discovery
    /// run records and the `EVIDENCES` edges between them. Every other check still applies.
    pub fn transact_records(&self, ops: Vec<TransactionOp>) -> KResult<Vec<Remembered>> {
        Ok(self.transact_inner(ops, None, None, Writer::Discovery)?.0)
    }

    /// Internal: `transact` with an optional schema row folded into the same
    /// commit batch (SCHEMA-006). The schema row must become durable in the
    /// SAME engine batch as the data rows it validates — two batches leave a
    /// kill window where the new schema row coexists with old-version data.
    fn transact_with_schema_row(
        &self,
        ops: Vec<TransactionOp>,
        schema_row: Option<&Schema>,
    ) -> KResult<Vec<Remembered>> {
        Ok(self.transact_inner(ops, schema_row, None, Writer::Plain)?.0)
    }

    /// P5-M10: commit a staged transaction. `txn_id` names the idempotency
    /// record — the outcome row lands in the same batch as the writes, so a
    /// retry after a crash re-reads it and re-applies nothing. The bool says
    /// whether the outcome came from a recorded retry (deduped) rather than
    /// a fresh commit.
    pub(crate) fn transact_with_txn(
        &self,
        ops: Vec<TransactionOp>,
        txn_id: &str,
    ) -> KResult<(Vec<Remembered>, bool)> {
        for op in &ops {
            Self::refuse_managed_extensions(&op.request)?;
            self.refuse_hidden_request(&op.request)?;
        }
        self.transact_inner(ops, None, Some(txn_id), Writer::Plain)
    }

    /// The shared commit pipeline. `txn_id.is_some()` arms the idempotent
    /// outcome record and the tx006 park windows; the plain remember/transact
    /// paths (txn_id None) stay unchanged — no record, no park.
    fn transact_inner(
        &self,
        ops: Vec<TransactionOp>,
        schema_row: Option<&Schema>,
        txn_id: Option<&str>,
        writer: Writer,
    ) -> KResult<(Vec<Remembered>, bool)> {
        self.transact_guarded(ops, schema_row, txn_id, writer, None)
    }

    /// `transact_inner`, with `guard` run first under the commit lock (reads only: it must not
    /// write or take the lock). An `Err` from it commits nothing.
    fn transact_guarded(
        &self,
        ops: Vec<TransactionOp>,
        schema_row: Option<&Schema>,
        txn_id: Option<&str>,
        writer: Writer,
        guard: Option<&dyn Fn() -> KResult<()>>,
    ) -> KResult<(Vec<Remembered>, bool)> {
        if ops.is_empty() && txn_id.is_none() {
            let Some(schema) = schema_row else {
                return Ok((Vec::new(), false));
            };
            // Idempotent re-apply with nothing left to migrate: persist the
            // schema row alone so the persisted registry never lags the
            // data stamps (all heads already at the target version).
            let mut batch = WriteBatch::new();
            let bytes = crate::knowledge::codec::encode_schema(schema);
            self.repo
                .put_schema_row(&mut batch, &schema.type_name, &bytes);
            self.repo.write_batch(&batch)?;
            return Ok((Vec::new(), false));
        }
        let mut pipe = self.pipe.lock().unwrap();
        if let Some(guard) = guard {
            guard()?;
        }

        // P5-M10/P5-M20: recorded retry. The check sits under the pipe lock
        // so a concurrent same-id commit can never slip between the check and
        // the record write — the second one always sees the outcome row. The
        // retry identity is id + body fingerprint (P0-03): an identical body
        // re-applies nothing; a different body fails closed (the id is
        // spent). An empty staged set still falls through to record its
        // (empty) outcome, so a re-begin of an already-committed id dedupes
        // identically.
        let body: Option<[u8; 32]> = txn_id.map(|_| txn::txn_body_fingerprint(&ops));
        if let Some(tid) = txn_id {
            if let Some(bytes) = self.repo.txn_record(tid)? {
                let (recorded, results) = txn::decode_txn_record(&bytes).map_err(|e| {
                    KError::Store(format!("transaction record '{tid}' corrupt: {e}"))
                })?;
                if recorded == body {
                    self.txn_metrics
                        .deduped_retries
                        .fetch_add(1, Ordering::Relaxed);
                    // P3-008: the txn record predates journal_seq — recover
                    // each outcome's seq from its row's event refs (the same
                    // recovery the idem path uses), so a recorded retry is
                    // the byte-for-byte original outcome.
                    let mut results = results;
                    for r in &mut results {
                        r.journal_seq = self
                            .head_object(&r.koid)?
                            .and_then(|h| h.event_refs.get(r.version as usize - 1).map(|e| e.seq))
                            .unwrap_or(r.journal_seq);
                    }
                    return Ok((results, true));
                }
                return Err(KError::InvalidObject(format!(
                    "transaction id '{tid}' already committed with a different body"
                )));
            }
        }

        // Phase 1: resolve KOIDs and heads (snapshot before any write).
        struct Resolved {
            op_idx: usize,
            koid: KOID,
            head: Option<KnowledgeObject>,
            cur_v: u64,
            creating: bool,
            op: TransactionOp,
            idem: Option<(String, [u8; 32])>,
        }
        let mut resolved = Vec::with_capacity(ops.len());
        let mut replayed: Vec<(usize, Remembered)> = Vec::new();
        let mut seen_idem: HashSet<String> = HashSet::new();
        for (op_idx, op) in ops.into_iter().enumerate() {
            let mut idem_entry: Option<(String, [u8; 32])> = None;
            if let Some(ref raw_key) = op.request.idempotency_key {
                if writer != Writer::Import {
                    return Err(KError::UnsupportedOperation(
                        "idempotency keys are not supported inside transactions".into(),
                    ));
                }
                let scoped = idem_scope(op.request.metadata.tenant.as_deref(), raw_key);
                if !seen_idem.insert(scoped.clone()) {
                    return Err(KError::IdempotencyConflict(format!(
                        "batch reuses idempotency key '{raw_key}' within the same batch"
                    )));
                }
                let fingerprint = idem_fingerprint(&op.request, true);
                if let Some((rkoid, rversion, rcommit_ts, rkind, rreq, _tail)) =
                    self.repo.get_idem_request(&scoped)?
                {
                    if rkind.is_some_and(|k| k != crate::storage::repository::IDEM_KIND_REMEMBER) {
                        return Err(KError::IdempotencyConflict(format!(
                            "remember reuses idempotency key '{raw_key}' already held by {}",
                            crate::storage::repository::idem_kind_name(rkind)
                        )));
                    }
                    let rhead = self.head_object(&rkoid)?;
                    let may_write = rhead.as_ref().is_some_and(|h| {
                        self.auth
                            .read()
                            .unwrap()
                            .authorize(&op.context.subject, h, Action::Write)
                            .is_ok()
                    });
                    if !may_write || rreq.is_some_and(|r| r != fingerprint) {
                        return Err(KError::IdempotencyConflict(format!(
                            "remember reuses idempotency key '{raw_key}' for a different request"
                        )));
                    }
                    let journal_seq = rhead
                        .and_then(|h| h.event_refs.get(rversion as usize - 1).map(|r| r.seq))
                        .unwrap_or(pipe.seq);
                    replayed.push((
                        op_idx,
                        Remembered {
                            koid: rkoid,
                            version: rversion,
                            commit_ts: rcommit_ts,
                            journal_seq,
                        },
                    ));
                    continue;
                }
                idem_entry = Some((scoped, fingerprint));
            }
            let koid = match op.request.koid {
                Some(k) => k,
                None => self.idgen.lock().unwrap().next(self.clock.millis()),
            };
            let head = self.head_object(&koid)?;
            if head.is_none() && op.request.koid.is_some() && op.request.expected_version.is_none()
            {
                return Err(KError::NotFound(koid));
            }
            // Mirror remember_locked_as: the importer learns that an id holds an object
            // it may not write over BEFORE any version check.
            if writer == Writer::Import {
                if let Some(h) = &head {
                    if !self.may_read(&op.context.subject, Some(h))
                        || !h.metadata.tags.iter().any(|t| t == "imported")
                    {
                        return Err(KError::InvalidObject(
                            crate::knowledge::system_columns::IMPORT_TARGET_REFUSED.into(),
                        ));
                    }
                }
            }
            let cur_v = head.as_ref().map(|h| h.version).unwrap_or(0);
            let expected = op.request.expected_version.unwrap_or(cur_v);
            self.check_version(&op.context.subject, head.as_ref(), koid, expected)?;
            if let Some(h) = head
                .as_ref()
                .filter(|h| reserved_memory_type(&h.metadata.type_name))
            {
                self.auth
                    .read()
                    .unwrap()
                    .authorize(&op.context.subject, h, Action::Write)?;
            }
            if (reserved_memory_type(&op.request.metadata.type_name)
                != (writer == Writer::MemoryEvidence))
                || head
                    .as_ref()
                    .is_some_and(|h| reserved_memory_type(&h.metadata.type_name))
                || (writer == Writer::MemoryEvidence && head.is_some())
            {
                return Err(KError::InvalidObject(
                    "memory evidence requires an immutable dedicated write".into(),
                ));
            }
            if is_recorded_source_type(&op.request.metadata.type_name)
                || head
                    .as_ref()
                    .is_some_and(|h| is_recorded_source_type(&h.metadata.type_name))
            {
                return Err(KError::InvalidObject(
                    "recorded source schemas require the connector writer".into(),
                ));
            }
            resolved.push(Resolved {
                op_idx,
                koid,
                head,
                cur_v,
                creating: cur_v == 0,
                op,
                idem: idem_entry,
            });
        }
        if resolved.is_empty() && !replayed.is_empty() {
            replayed.sort_by_key(|(idx, _)| *idx);
            let out: Vec<Remembered> = replayed.into_iter().map(|(_, r)| r).collect();
            return Ok((out, true));
        }

        // Detect duplicate KOIDs in the batch -> deterministic conflict.
        let mut seen = HashSet::new();
        for r in &resolved {
            if !seen.insert(r.koid) {
                let subject = &r.op.context.subject;
                if !self.may_read(subject, r.head.as_ref()) {
                    // only the number the caller sent: the stored version is not theirs to learn
                    let sent = r.op.request.expected_version.unwrap_or(0);
                    return Err(KError::StaleVersion {
                        koid: r.koid,
                        expected: sent,
                    });
                }
                let next = r.cur_v + 1;
                return Err(KError::VersionConflict {
                    koid: r.koid,
                    expected: next,
                    found: next,
                });
            }
        }

        // A publication's records say what changed, from the heads read here under the lock.
        if writer == Writer::Publication {
            let mut batch: Vec<_> = resolved
                .iter_mut()
                .map(|r| crate::knowledge::governance::Sealing {
                    type_name: &r.op.request.metadata.type_name,
                    koid: r.koid,
                    head: r.head.as_ref(),
                    cur_v: r.cur_v,
                    tenant: r.op.request.metadata.tenant.as_deref(),
                    actor: &r.op.context.subject.name,
                    roles: &r.op.context.subject.roles,
                    props: &mut r.op.request.properties,
                })
                .collect();
            crate::knowledge::governance::seal(&mut batch, self.clock.millis(), &SealView(self))?;
            for r in &resolved {
                self.recheck_evidence(
                    &r.op.context.subject,
                    r.op.request.metadata.tenant.as_deref(),
                    &r.op.request.properties,
                )?;
            }
        }
        // A proposal names the review policy in force when it is made; one already stored keeps
        // what it named.
        if writer == Writer::Discovery {
            for r in resolved.iter_mut() {
                if r.op.request.metadata.type_name != crate::knowledge::proposal::PROPOSAL_TYPE {
                    continue;
                }
                let named = match &r.head {
                    Some(h) => h.properties.get(PROPOSAL_POLICY).cloned(),
                    None => crate::knowledge::governance::policy_in_force(
                        &SealView(self),
                        r.op.request.metadata.tenant.as_deref(),
                        crate::knowledge::governance::REVIEW_POLICY,
                    )
                    .ok()
                    .map(|p| p.to_value()),
                };
                match named {
                    Some(v) => {
                        r.op.request.properties.insert(PROPOSAL_POLICY.into(), v);
                    }
                    None => {
                        r.op.request.properties.remove(PROPOSAL_POLICY);
                    }
                }
            }
        }

        // Set of KOIDs that will exist after the batch (for referential checks).
        let new_koids: HashSet<KOID> = resolved.iter().map(|r| r.koid).collect();

        // MRFC-0060 Phase C3: batch tracking for range + cardinality checks.
        let batch_types: HashMap<KOID, String> = resolved
            .iter()
            .map(|r| (r.koid, r.op.request.metadata.type_name.clone()))
            .collect();
        let mut batch_inbound: HashMap<(KOID, String), HashSet<KOID>> = HashMap::new();
        let mut txn_state = crate::lifecycle::constraint::TransactionConstraintState::new();

        // Phase 2: authorize, validate referential integrity, build object versions.
        let mut pending = Vec::with_capacity(resolved.len());
        // AG-32: batch creates are all-or-nothing — tenants are recorded
        // only after the batch write succeeds below.
        let mut created_tenants: Vec<Option<String>> = Vec::new();
        // Dedicated memory writes intersect live ACLs with the persisted policy view under the commit lock.
        let memory_auth = if writer == Writer::MemoryEvidence {
            Some(AuthManager::load(&self.repo)?)
        } else {
            None
        };
        for r in &resolved {
            let req = &r.op.request;
            if r.creating {
                created_tenants.push(req.metadata.tenant.clone());
            }
            let security = if r.creating {
                let s = req.security.clone().unwrap_or_else(|| SecurityDescriptor {
                    owner: r.op.context.subject.name.clone(),
                    acl: vec![],
                    classification: None,
                });
                if s.owner != r.op.context.subject.name && !r.op.context.subject.is_admin() {
                    return Err(KError::AccessDenied {
                        subject: r.op.context.subject.name.clone(),
                        action: Action::Write,
                        koid: r.koid,
                    });
                }
                if writer == Writer::Coordination {
                    self.refuse_hidden_request(req)?;
                    self.auth.read().unwrap().check_create(
                        &r.op.context.subject,
                        &req.metadata.tenant,
                        r.koid,
                        &req.metadata.type_name,
                    )?;
                    self.tenants.check_create(req.context.tenant.as_deref())?;
                }
                if let Some(fresh) = &memory_auth {
                    self.refuse_hidden_request(req)?;
                    fresh.check_create(
                        &r.op.context.subject,
                        &req.metadata.tenant,
                        r.koid,
                        &req.metadata.type_name,
                    )?;
                    let mask = fresh.property_mask(
                        &r.op.context.subject,
                        req.metadata.tenant.as_deref(),
                        &req.metadata.type_name,
                    );
                    let hidden: Vec<_> = req
                        .properties
                        .keys()
                        .filter(|k| mask.hides(k))
                        .cloned()
                        .collect();
                    if !hidden.is_empty() {
                        return Err(KError::PropertyDenied {
                            subject: r.op.context.subject.name.clone(),
                            type_name: req.metadata.type_name.clone(),
                            properties: hidden,
                        });
                    }
                    self.auth.read().unwrap().check_create(
                        &r.op.context.subject,
                        &req.metadata.tenant,
                        r.koid,
                        &req.metadata.type_name,
                    )?;
                }
                s
            } else {
                let h = r.head.as_ref().unwrap();
                self.auth
                    .read()
                    .unwrap()
                    .authorize(&r.op.context.subject, h, Action::Write)?;
                req.security.clone().unwrap_or_else(|| h.security.clone())
            };
            // after the write check, and before anything is written: a refused op commits
            // nothing, and no transaction may set provenance (only `remember_imported` can)
            let tags = crate::knowledge::system_columns::provenance_checked(
                &req.metadata.tags,
                r.head.as_ref(),
                writer == Writer::Import,
                self.may_read(&r.op.context.subject, r.head.as_ref()),
            )?;
            if req.referential_policy == ReferentialPolicy::Strict {
                for rel in &req.relationships {
                    if !new_koids.contains(&rel.target) && self.head_object(&rel.target)?.is_none()
                    {
                        return Err(KError::InvalidObject(format!(
                            "relationship target {} does not exist under strict referential policy",
                            rel.target
                        )));
                    }
                }
            }
            // the same epistemic baseline and update rules as a single write
            let mut extensions = Self::prepare_extensions(req, r.head.as_ref())?;
            let salience = authority_factor(&extensions);
            extensions.insert(KnowledgeObject::EXT_SALIENCE.into(), Value::Float(salience));
            let ko = KnowledgeObject {
                koid: r.koid,
                version: r.cur_v + 1,
                commit_ts: 0,
                metadata: Metadata {
                    tags,
                    ..req.metadata.clone()
                },
                properties: req.properties.clone(),
                semantic: req.semantic.clone(),
                relationships: req.relationships.clone(),
                event_refs: r
                    .head
                    .as_ref()
                    .map(|h| h.event_refs.clone())
                    // justified: no prior head → empty event_refs (new KO)
                    .unwrap_or_default(),
                security,
                lifecycle: r
                    .head
                    .as_ref()
                    .map(|h| h.lifecycle.clone())
                    .unwrap_or(Lifecycle {
                        state: LifecycleState::Draft,
                        origin: req.origin.clone(),
                    }),
                extensions,
            };
            // MRFC-0060 Phase C6: write-set for incremental constraint evaluation.
            let tx_write_set: Option<HashSet<String>> = if r.creating {
                // A create writes exactly the request's properties — that IS the write-set.
                Some(req.properties.keys().cloned().collect())
            } else {
                let head_props = &r.head.as_ref().unwrap().properties;
                let mut changed = HashSet::new();
                for k in req.properties.keys() {
                    if head_props.get(k) != req.properties.get(k) {
                        changed.insert(k.clone());
                    }
                }
                for k in head_props.keys() {
                    if !req.properties.contains_key(k) {
                        changed.insert(k.clone());
                    }
                }
                Some(changed)
            };
            {
                crate::knowledge::ontology::check_ontology_write(
                    &ko,
                    r.head.as_ref(),
                    self.known_ontology_schema,
                    self.shared_relationship_names,
                    self.validate_ontology_writes,
                )?;
                crate::knowledge::proposal::check_reserved_write(
                    &ko,
                    r.head.as_ref(),
                    writer == Writer::Discovery,
                )?;
                let policy_record =
                    |t: &str| t == crate::knowledge::governance::GOVERNANCE_POLICY_TYPE;
                let is_policy = policy_record(&ko.metadata.type_name)
                    || r.head
                        .as_ref()
                        .is_some_and(|h| policy_record(&h.metadata.type_name));
                crate::knowledge::governance::check_governed_write(
                    &ko,
                    r.head.as_ref(),
                    if Self::is_source_registration(&ko.metadata.type_name, r.head.as_ref()) {
                        writer == Writer::SourceRegistry
                    } else if Self::is_source_freshness(&ko.metadata.type_name, r.head.as_ref()) {
                        writer == Writer::Freshness
                    } else if is_policy {
                        writer == Writer::Policy
                    } else {
                        writer == Writer::Publication || !self.govern_ontology_writes
                    },
                )?;
                crate::knowledge::proposal::check_record_write(
                    &ko,
                    r.head.as_ref(),
                    self.known_record_schema,
                )?;
                let schemas = self.schemas.read().unwrap();
                schemas.validate(&ko, self.constraint_caps.not_null)?;
                // MRFC-0060 Phase C7: skip check constraint eval if backend native
                if !self.constraint_caps.check {
                    if let Some(schema) = schemas.get(&ko.metadata.type_name) {
                        let events = self.constraint_eval.evaluate(
                            schema,
                            &ko.properties,
                            tx_write_set.as_ref(),
                        )?;
                        self.record_events(events);
                    }
                }
            }
            // MRFC-0060 Phase C5: immediate uniqueness check + deferred constraint collection.
            {
                let schemas = self.schemas.read().unwrap();
                let objects = &self.objects;
                // MRFC-0060 Phase C7: skip immediate uniqueness check if backend native.
                // Deferred unique constraints are always evaluated in-kernel.
                if !self.constraint_caps.unique {
                    let events = schemas.check_uniqueness(
                        &ko,
                        |scope, tenant, type_name, pairs, exclude_koid| {
                            uniqueness_conflict(
                                objects,
                                scope,
                                tenant,
                                type_name,
                                pairs,
                                exclude_koid,
                            )
                        },
                        true, // skip deferred — collected below
                        tx_write_set.as_ref(),
                    )?;
                    self.record_events(events);
                }
                // Deferred constraints are never pushed down (StorageEngine has no txn handles).
                for (ci, pairs, scope) in schemas.collect_deferred_unique(&ko) {
                    txn_state.record_unique(
                        &ko.metadata.type_name,
                        ci,
                        pairs,
                        ko.koid,
                        scope,
                        ko.metadata.tenant.clone(),
                    );
                }
                if let Some(schema) = schemas.get(&ko.metadata.type_name) {
                    for (ci, cc) in schema.check_constraints.iter().enumerate() {
                        if cc.timing == ConstraintTiming::Deferred {
                            // P3-M5 M5a: Disabled deferred constraints are never recorded.
                            if cc.mode == EnforcementMode::Disabled {
                                continue;
                            }
                            // C6: skip deferred checks unaffected by write-set
                            if !crate::lifecycle::constraint::check_affected_by_write_set(
                                cc,
                                tx_write_set.as_ref(),
                            ) {
                                continue;
                            }
                            txn_state.record_check(
                                &ko.metadata.type_name,
                                ci,
                                ko.koid,
                                ko.properties.clone(),
                            );
                        }
                    }
                }
            }
            // MRFC-0060 Phase C3: ontology relationship validation.
            if req.referential_policy == ReferentialPolicy::Enforced {
                let ont = self.ontologies.read().unwrap();
                let mut req_rel_counts: HashMap<String, u32> = HashMap::new();
                for rel in &req.relationships {
                    *req_rel_counts.entry(rel.rel_type.clone()).or_insert(0) += 1;
                }
                let mut checked_outbound: HashSet<String> = HashSet::new();
                for rel in &req.relationships {
                    // this class's definition (or an ancestor's); with none, the name's first, whose
                    // domain check below refuses the write
                    let rel_def = ont
                        .resolve_relationship(&req.metadata.type_name, &rel.rel_type)
                        .or_else(|| ont.definition().relationships_named(&rel.rel_type).next());
                    if let Some(rel_def) = rel_def {
                        // Domain check.
                        if let Some(ref domain) = rel_def.domain {
                            if req.metadata.type_name != *domain
                                && !ont.is_subclass_of(&req.metadata.type_name, domain)
                            {
                                return Err(KError::InvalidObject(format!(
                                    "relationship '{}' domain mismatch: '{}' is not a '{}'",
                                    rel.rel_type, req.metadata.type_name, domain
                                )));
                            }
                        }
                        // Range check: resolve within-batch or from storage.
                        if let Some(ref range) = rel_def.range {
                            let target_type = if new_koids.contains(&rel.target) {
                                batch_types.get(&rel.target).cloned()
                            } else {
                                self.head_object(&rel.target)?
                                    .map(|ko| ko.metadata.type_name)
                            };
                            if let Some(ref tt) = target_type {
                                if tt != range && !ont.is_subclass_of(tt, range) {
                                    return Err(KError::InvalidObject(format!(
                                        "relationship '{}' range mismatch: target '{}' is not a '{}'",
                                        rel.rel_type, tt, range
                                    )));
                                }
                            }
                        }
                        let is_one_to_one = rel_def.cardinality == Some(Cardinality::OneToOne);
                        let is_one_to_many = rel_def.cardinality == Some(Cardinality::OneToMany);
                        let is_many_to_one = rel_def.cardinality == Some(Cardinality::ManyToOne);

                        // 1:1 and 1:N: inbound exclusivity across storage + batch.
                        if is_one_to_one || is_one_to_many {
                            let inbound = self
                                .relationships
                                .inbound(&rel.target, Some(&rel.rel_type))?;
                            let stored_conflict = inbound.iter().any(|(_, src)| src != &r.koid);
                            let batch_conflict = batch_inbound
                                .get(&(rel.target, rel.rel_type.clone()))
                                .map(|sources| sources.iter().any(|s| s != &r.koid))
                                .unwrap_or(false);
                            if stored_conflict || batch_conflict {
                                return Err(KError::InvalidObject(format!(
                                    "cardinality violated: target {} already has '{}' from another source",
                                    rel.target, rel.rel_type
                                )));
                            }
                        }

                        // Outbound-side checks: run once per unique rel_type per op.
                        if checked_outbound.insert(rel.rel_type.clone()) {
                            let req_count = *req_rel_counts.get(&rel.rel_type).unwrap_or(&0);
                            if (is_one_to_one || is_many_to_one) && req_count > 1 {
                                return Err(KError::InvalidObject(format!(
                                    "{} cardinality violated: {} '{}' relationships in request (max 1)",
                                    if is_one_to_one { "1:1" } else { "N:1" },
                                    req_count,
                                    rel.rel_type
                                )));
                            }
                            if let Some(max) = rel_def.max_count {
                                if req_count > max {
                                    return Err(KError::InvalidObject(format!(
                                        "max_count cardinality violated: {} '{}' relationships (max {})",
                                        req_count, rel.rel_type, max
                                    )));
                                }
                            }
                        }

                        // Track this relationship for intra-batch cardinality.
                        batch_inbound
                            .entry((rel.target, rel.rel_type.clone()))
                            .or_default()
                            .insert(r.koid);
                    }
                }
            }
            let kind = match (&req.origin, r.creating) {
                (Origin::Reason, _) | (Origin::SemanticEnrichment, _) => EventKind::ClaimAsserted,
                (_, true) => EventKind::Created,
                (_, false) => EventKind::Updated,
            };
            pending.push((
                r.koid,
                r.cur_v,
                ko,
                kind,
                req.origin.clone(),
                r.op.context.subject.name.clone(),
                req.note.clone(),
                // prev rels for the phase-3 index diff (unrelate sweep) —
                // mirror of commit_version's QA2-PROP-002 invariant.
                r.head
                    .as_ref()
                    .map(|h| h.relationships.clone())
                    .unwrap_or_default(),
            ));
        }

        // MRFC-0060 Phase C5: deferred constraint evaluation before commit.
        if !txn_state.is_empty() {
            let schemas = self.schemas.read().unwrap();
            let objects = &self.objects;
            let result = self.constraint_eval.evaluate_deferred(
                &txn_state,
                &schemas,
                |scope, tenant, type_name, pairs, exclude_koid| {
                    uniqueness_conflict(objects, scope, tenant, type_name, pairs, exclude_koid)
                },
                0, // pre-commit — timestamp assigned in Phase 3
            );
            self.record_events(
                result
                    .violations
                    .iter()
                    .chain(result.warnings.iter())
                    .cloned(),
            );
            result.into_kresult()?;
        }

        // Phase 3: assign one commit timestamp and sequential event sequence numbers.
        let commit_ts = self.hlc.now(self.clock.as_ref());
        let mut batch = WriteBatch::new();
        let mut events: Vec<KnowledgeEvent> = Vec::with_capacity(pending.len());
        let mut results = Vec::with_capacity(pending.len());
        let mut mem_committed: Vec<memory_evidence::PendingIdentityContribution> =
            if writer == Writer::MemoryEvidence && self.memory_scope_key.is_some() {
                Vec::with_capacity(pending.len())
            } else {
                Vec::new()
            };
        let mut prev_audit = pipe.audit;
        let mut prev_sig = pipe.prev_sig;
        let start_seq = pipe.seq;
        let mut auth_changes = BTreeMap::new();
        for (idx, (koid, cur_v, mut ko, kind, origin, actor, note, prev_rels)) in
            pending.into_iter().enumerate()
        {
            let seq = start_seq + idx as u64 + 1;
            ko.commit_ts = commit_ts;
            ko.event_refs.push(EventRef {
                seq,
                kind,
                commit_ts,
            });
            ko.validate()?;
            self.check_managed_memory_identity(resolved[idx].head.as_ref(), &ko)?;
            let payload = codec::encode_ko(&ko);
            if writer == Writer::MemoryEvidence {
                if let Some(cfg) = &self.memory_scope_key {
                    let contribution = memory_evidence::canonical_contribution_for_ko_with_size(
                        &ko,
                        payload.len() as u64,
                        cfg.key_version(),
                        cfg.key(),
                    )?;
                    mem_committed
                        .push(memory_evidence::PendingIdentityContribution { koid, contribution });
                }
            }
            let payload_hash = sha256(&payload);
            let signature = self.signing_key.map(|key| hmac_sha256(&key, &payload));
            let note_hash = note.as_deref().map(|t| sha256(t.as_bytes()));
            let audit = audit_hash_of(
                prev_audit,
                seq,
                &koid,
                ko.version,
                kind,
                commit_ts,
                &payload_hash,
                signature.as_ref(),
                &actor,
                None,
                note_hash.as_ref(),
            );
            let audit_signature = self.sign_audit_event(&prev_sig, &audit)?;
            let ke = KnowledgeEvent {
                seq,
                koid,
                version: ko.version,
                kind,
                origin,
                actor,
                commit_ts,
                payload_hash,
                prev_audit_hash: prev_audit,
                audit_hash: audit,
                signature,
                audit_signature,
                note,
                note_hash,
            };
            self.repo
                .put_object_version(&mut batch, &koid, commit_ts, &ko);
            self.repo
                .put_head(&mut batch, &koid, ko.version, commit_ts, ko.lifecycle.state);
            if let Some((at, targets)) =
                crate::knowledge::governance::review_decision_index_entries(&ko)
            {
                for target in targets {
                    self.repo
                        .write_review_decision_index(&mut batch, &target, at, &koid);
                }
            }
            // Relationship + type index maintenance — the same invariant
            // commit_version upholds (QA2-PROP-002): index rows are atoms of
            // the same batch as the version row, so the index can never
            // drift from the head, across a crash or otherwise.
            for rel in &ko.relationships {
                // a target this transaction writes has no head yet, but it is not erased
                if !new_koids.contains(&rel.target) && self.erased_target(&rel.target)? {
                    continue;
                }
                let (src, dst) = match rel.direction {
                    Direction::Outbound => (koid, rel.target),
                    Direction::Inbound => (rel.target, koid),
                };
                self.relationships
                    .write_index(&mut batch, &src, &rel.rel_type, &dst);
            }
            let mut removed: Vec<RelationshipRef> = prev_rels.to_vec();
            for rel in &ko.relationships {
                if let Some(i) = removed.iter().position(|p| p == rel) {
                    removed.swap_remove(i);
                }
            }
            for rel in &removed {
                let (src, dst) = match rel.direction {
                    Direction::Outbound => (koid, rel.target),
                    Direction::Inbound => (rel.target, koid),
                };
                self.relationships
                    .delete_index(&mut batch, &src, &rel.rel_type, &dst);
            }
            self.repo.write_type_index(
                &mut batch,
                ko.metadata.tenant.as_deref(),
                &ko.metadata.type_name,
                &koid,
            );
            self.repo
                .update_mcp_lookup(&mut batch, resolved[idx].head.as_ref(), Some(&ko))?;
            if writer == Writer::MemoryEvidence {
                self.repo.record_memory_evidence_writer(&mut batch, &koid);
                if self.field_crypto.is_none() && ko.metadata.type_name == MEMORY_EVIDENCE_TYPE {
                    if let Some(bytes) = memory_evidence::encode_memory_lexical(&ko)? {
                        self.repo.put_memory_lexical(&mut batch, &koid, bytes);
                    }
                }
            }
            if writer == Writer::SourceRegistry {
                self.repo
                    .record_source_registration_trust(&mut batch, &koid, ko.version)?;
                let active =
                    matches!(ko.properties.get("state"), Some(Value::Text(s)) if s == "active");
                self.repo.write_active_source_registration_index(
                    &mut batch,
                    ko.metadata.tenant.as_deref(),
                    &koid,
                    active,
                );
                if let Some(Value::Text(name)) = ko.properties.get("name") {
                    self.repo.write_source_registration_name(
                        &mut batch,
                        ko.metadata.tenant.as_deref(),
                        name,
                        &koid,
                    )?;
                }
            }
            if let Some((ref k, ref request)) = resolved[idx].idem {
                self.repo.put_idem(
                    &mut batch,
                    k,
                    &koid,
                    ko.version,
                    commit_ts,
                    crate::storage::repository::IDEM_KIND_REMEMBER,
                    Some(request),
                    None,
                );
            }
            self.stage_auth_change(
                &mut batch,
                &mut auth_changes,
                &ko,
                resolved[idx].head.as_ref(),
            );
            self.repo.put_event(&mut batch, seq, &ke);
            events.push(ke);
            prev_audit = audit;
            prev_sig = audit_signature.unwrap_or([0u8; 64]);
            results.push(Remembered {
                koid,
                version: cur_v + 1,
                commit_ts,
                journal_seq: seq,
            });
        }
        let final_seq = start_seq + events.len() as u64;
        self.repo
            .put_journal(&mut batch, final_seq, prev_audit, commit_ts);
        // AG-32b: the head watermark and the created tenants' usage rows
        // ride this batch (atomic with the events and the live counts).
        batch.put(USAGE_HEAD_KEY.to_vec(), usage_head(final_seq, commit_ts));
        let mut created_counts: HashMap<String, usize> = HashMap::new();
        for t in &created_tenants {
            let key = t.clone().unwrap_or_else(|| "default".into());
            *created_counts.entry(key).or_insert(0) += 1;
        }
        for (t, n) in created_counts {
            batch.put(
                usage_row_key(&t),
                (self.tenants.usage(&t) + n).to_le_bytes().to_vec(),
            );
        }
        if let Some(schema) = schema_row {
            let bytes = crate::knowledge::codec::encode_schema(schema);
            self.repo
                .put_schema_row(&mut batch, &schema.type_name, &bytes);
        }
        if let (Some(tid), Some(body)) = (txn_id, body.as_ref()) {
            txn::txn_park("pre_commit");
            self.repo
                .put_txn_record(&mut batch, tid, &txn::encode_txn_record(body, &results));
        }
        let mem_dirty_staged = if !mem_committed.is_empty() {
            self.stage_memory_identity_commit_locked(
                &mut batch,
                &mem_committed,
                start_seq,
                final_seq,
            )?
        } else {
            if writer == Writer::MemoryEvidence && self.memory_scope_key.is_none() {
                memory_evidence::stage_opt_out_watermark(&mut batch, final_seq);
            }
            0
        };
        let write_res = self.write_journal_batch(&pipe, &mut batch, &auth_changes);
        if mem_dirty_staged > 0 {
            let outcome = if write_res.is_ok() {
                memory_evidence::DirtyPublication::Persisted
            } else {
                memory_evidence::DirtyPublication::Failed
            };
            for _ in 0..mem_dirty_staged {
                self.memory_identity_metrics.record_dirty(outcome);
            }
        }
        let acknowledgement_error = write_res?;
        // AG-32: only a landed batch counts — the recorded retry returned
        // above, so a re-applied txn never double-records.
        for t in &created_tenants {
            self.tenants.record_create(t.as_deref());
        }
        if txn_id.is_some() {
            txn::txn_park("post_commit");
        }
        pipe.seq = final_seq;
        pipe.audit = prev_audit;
        pipe.prev_sig = prev_sig;
        for ke in events {
            self.broadcast(&ke);
        }
        drop(pipe);
        if let Some(error) = acknowledgement_error {
            return Err(error);
        }
        if replayed.is_empty() {
            Ok((results, false))
        } else {
            let mut combined: Vec<(usize, Remembered)> =
                Vec::with_capacity(replayed.len() + results.len());
            combined.extend(replayed);
            for (r, res) in resolved.iter().zip(results) {
                combined.push((r.op_idx, res));
            }
            combined.sort_by_key(|(idx, _)| *idx);
            Ok((combined.into_iter().map(|(_, r)| r).collect(), false))
        }
    }

    // ---- evolve (MRFC-0011 §6.3) -------------------------------------------

    pub fn evolve(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koid: &KOID,
        to: LifecycleState,
        origin: Origin,
        expected_version: Option<u64>,
        note: Option<String>,
    ) -> KResult<Evolved> {
        let ctx = ctx.into();
        let mut pipe = self.pipe.lock().unwrap();
        let head = self.head_object(koid)?.ok_or(KError::NotFound(*koid))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &head, Action::Evolve)?;
        memory_evidence::check_memory_head(&head)?;
        crate::knowledge::governance::check_governed_head(&head)?;
        // a record's state is discovery's to change, like its content
        if crate::knowledge::proposal::is_record_type(&head.metadata.type_name) {
            return Err(crate::knowledge::ontology::diagnostic_at(
                "ONT-SEC-001",
                Some(koid),
                "record",
            ));
        }
        let from = head.lifecycle.state;
        if !from.can_transition(to) {
            return Err(KError::InvalidState { from, to });
        }
        let cur_v = head.version;
        let expected = expected_version.unwrap_or(cur_v);
        if expected != cur_v {
            return Err(self.stale(&ctx.subject, Some(&head), *koid, expected, cur_v));
        }
        let mut ko = head.clone();
        ko.version = cur_v + 1;
        ko.lifecycle = Lifecycle {
            state: to,
            origin: origin.clone(),
        };
        // v0.3 K1: lifecycle transitions create evidence — append to the
        // append-only history before commit.
        ko.push_lifecycle_history(
            from,
            to,
            self.clock.millis(),
            &ctx.subject.name,
            note.as_deref(),
        );
        let (commit_ts, _seq) = self.commit_version(
            &mut pipe,
            ko,
            EventKind::LifecycleChanged,
            origin,
            &ctx.subject.name,
            note,
            None,
            Some(&head),
            None,
            SourceCommit::None,
        )?;
        Ok(Evolved {
            koid: *koid,
            version: cur_v + 1,
            commit_ts,
            state: to,
        })
    }

    // ---- epistemic transitions (v0.3 K1) -----------------------------------

    /// Move a KO's epistemic status under the constrained transition table.
    /// Appends to the append-only history extension, bumps the version, and
    /// lands an `EpistemicChanged` event in the audit chain. Transitions
    /// create evidence: the history entry records from/to, wall-clock,
    /// actor, and reason.
    ///
    /// Explicitly privileged epistemic transition (review P0-2). The
    /// `admin_` prefix is the contract: this bypasses the semantic ops'
    /// evidence validation, confidence accounting, and dependent sweeps, and
    /// is therefore reserved for an embedder's own admin surface (or
    /// multi-KO composite ops inside the crate, which use
    /// `transition_epistemic_locked` directly). NOT exposed through any
    /// protocol surface (MCP/REST/shell): agents must use the semantic ops
    /// (`observe`, `assert_knowledge`, `verify_knowledge`, `contradict`,
    /// `supersede`, `merge`, `invalidate`, `resolve_conflict`).
    ///
    /// v0.3 K2 supersession semantics: moving to `Superseded` ends the fact's
    /// validity now (stamps `valid_to` when absent) and, when `superseded_by`
    /// names the successor, records the `SUPERSEDES` edge on the superseded
    /// KO. Supersession lives on the epistemic path — the review's own
    /// doctrine keeps epistemic ("do we still hold this") orthogonal to
    /// lifecycle ("is this record maintained").
    pub fn admin_transition_epistemic(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koid: &KOID,
        to: EpistemicStatus,
        origin: Origin,
        superseded_by: Option<KOID>,
        expected_version: Option<u64>,
        reason: Option<String>,
    ) -> KResult<EpistemicChanged> {
        let ctx = ctx.into();
        let mut pipe = self.pipe.lock().unwrap();
        self.transition_epistemic_locked(
            &mut pipe,
            &ctx,
            koid,
            to,
            origin,
            superseded_by,
            expected_version,
            reason,
            None,
        )
    }

    /// admin_transition_epistemic() with the pipe lock already held — internal to
    /// composite knowledge ops (K4).
    pub(crate) fn transition_epistemic_locked(
        &self,
        pipe: &mut Pipeline,
        ctx: &KnowledgeContext,
        koid: &KOID,
        to: EpistemicStatus,
        origin: Origin,
        superseded_by: Option<KOID>,
        expected_version: Option<u64>,
        reason: Option<String>,
        predecessor_valid_to: Option<u64>,
    ) -> KResult<EpistemicChanged> {
        let head = self.head_object(koid)?.ok_or(KError::NotFound(*koid))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &head, Action::Write)?;
        memory_evidence::check_memory_head(&head)?;
        crate::knowledge::governance::check_governed_head(&head)?;
        let from = head.epistemic_status();
        if !from.can_transition(to) {
            return Err(KError::InvalidEpistemic { from, to });
        }
        let cur_v = head.version;
        let expected = expected_version.unwrap_or(cur_v);
        if expected != cur_v {
            return Err(self.stale(&ctx.subject, Some(&head), *koid, expected, cur_v));
        }
        // T-47: under an atomic-pair pin the close instant is the pair's
        // instant, not the wall clock — successor and supersession share it.
        let at = pipe
            .pair_pin
            .map(|ts| ts >> 16)
            .unwrap_or_else(|| self.clock.millis());
        let mut ko = head.clone();
        ko.version = cur_v + 1;
        ko.set_epistemic_status(to);
        if to == EpistemicStatus::Superseded {
            ko.close_valid_time(at)?;
            // T-65: an asserted closure instant (the correction op's tx,
            // corpus scale) lands on its own extension key read only by the
            // BETWEEN arm. Mirrors the close_valid_time collapse policy: a
            // closure before valid_from collapses to a zero-duration
            // interval, never an inverted one.
            if let Some(t) = predecessor_valid_to {
                let clamped = ko.valid_from().map(|f| f.max(t)).unwrap_or(t);
                ko.extensions.insert(
                    KnowledgeObject::EXT_VALID_TO_ASSERTED.into(),
                    Value::Int(clamped as i64),
                );
            }
            if let Some(target) = superseded_by {
                if self.head_object(&target)?.is_none() {
                    return Err(KError::InvalidObject(format!(
                        "superseded_by target not found: {}",
                        target.to_hex()
                    )));
                }
                ko.relationships.push(RelationshipRef {
                    rel_type: SUPERSEDES.into(),
                    target,
                    direction: Direction::Outbound,
                });
            }
        } else if superseded_by.is_some() {
            return Err(KError::InvalidObject(
                "'superseded_by' requires a transition to 'superseded'".into(),
            ));
        }
        ko.push_epistemic_history(from, to, at, &ctx.subject.name, reason.as_deref());
        let (commit_ts, _seq) = self.commit_version(
            pipe,
            ko,
            EventKind::EpistemicChanged,
            origin,
            &ctx.subject.name,
            reason,
            None,
            Some(&head),
            None,
            SourceCommit::None,
        )?;
        Ok(EpistemicChanged {
            koid: *koid,
            version: cur_v + 1,
            commit_ts,
            from,
            to,
        })
    }

    // ---- forget (MRFC-0011 §6.2) -------------------------------------------

    /// AK-7: content hashes of erased documents whose uploads the server has yet to remove.
    pub fn erased_document_shas(&self) -> KResult<Vec<String>> {
        self.repo.erased_doc_shas()
    }

    /// AK-7: the upload for this hash has been dealt with.
    pub fn clear_erased_document_sha(&self, sha: &str) -> KResult<()> {
        self.repo.clear_erased_doc(sha)
    }

    /// AK-7: does any live document, in any tenant and whatever its access rules, have this content hash? Read
    /// without authorization on purpose: an upload is removed only when no document at all still needs it.
    pub fn document_sha_in_use(&self, sha: &str) -> KResult<bool> {
        for koid in self.repo.scan_type("aikoql:document")? {
            if let Some(ko) = self.head_object(&koid)? {
                // a soft-deleted document is the user's trash (it can come back): it still needs its upload
                if matches!(ko.properties.get("sha256"), Some(Value::Text(s)) if s == sha) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// AK-7: every legally erased koid with its erase's journal seq.
    pub fn erasures(&self) -> KResult<Vec<(KOID, u64)>> {
        self.repo.erasures()
    }

    /// AK-7: the journal seq of the newest legal erase (0 = none); the server purges the bytes of erases up to it.
    pub fn last_erase_seq(&self) -> KResult<u64> {
        self.repo.last_erase_seq()
    }

    /// AK-7: an edge to an erased record stays out of the relationship index, though the writer's own list still
    /// names it; a record created again at that koid (a fixed id) has a head, and its edges index as usual.
    fn erased_target(&self, target: &KOID) -> KResult<bool> {
        Ok(self.head_object(target)?.is_none() && self.repo.get_tombstone(target)?.is_some())
    }

    pub fn forget(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koid: &KOID,
        mode: ForgetMode,
        expected_version: Option<u64>,
        note: Option<String>,
    ) -> KResult<Forgotten> {
        self.forget_locked(ctx, koid, mode, expected_version, note, None, false)
    }

    /// Tombstone or erase a recorded source table from the connector path.
    pub fn forget_source_schema(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koid: &KOID,
        mode: ForgetMode,
        expected_version: Option<u64>,
        note: Option<String>,
        _grant: &SourceSchemaGrant,
    ) -> KResult<Forgotten> {
        self.forget_locked(ctx, koid, mode, expected_version, note, None, true)
    }

    /// Erase many records (the scheduler's compaction): one scan of the idempotency rows for the whole batch instead
    /// of one per erase; each record otherwise exactly as `forget` with `ForgetMode::Erase`. A row written for one of
    /// these koids after the scan is not seen (a deleted record takes no new writes).
    pub fn erase_many(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koids: &[KOID],
    ) -> Vec<(KOID, KResult<Forgotten>)> {
        let ctx = ctx.into();
        let idem = match self.repo.idem_rows_by_koid() {
            Ok(m) => m,
            Err(e) => return koids.iter().map(|k| (*k, Err(e.clone()))).collect(),
        };
        koids
            .iter()
            .map(|k| {
                let result = self.forget_locked(
                    ctx.clone(),
                    k,
                    ForgetMode::Erase,
                    None,
                    None,
                    Some(&idem),
                    false,
                );
                (*k, result)
            })
            .collect()
    }

    fn forget_locked(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koid: &KOID,
        mode: ForgetMode,
        expected_version: Option<u64>,
        note: Option<String>,
        idem: Option<&std::collections::HashMap<KOID, Vec<Vec<u8>>>>,
        source_grant: bool,
    ) -> KResult<Forgotten> {
        let ctx = ctx.into();
        let mut pipe = self.pipe.lock().unwrap();
        let head = self.head_object(koid)?.ok_or(KError::NotFound(*koid))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &head, Action::Delete)?;
        if head.metadata.type_name == MEMORY_BATCH_TYPE && self.memory_writer_recorded(koid)? {
            return Err(KError::InvalidObject(
                "memory batch receipt is immutable".into(),
            ));
        }
        let recorded_source = is_recorded_source_type(&head.metadata.type_name);
        let trusted_source =
            recorded_source && self.repo.source_schema_trust_version(koid)?.is_some();
        if recorded_source != source_grant
            && !(recorded_source && !trusted_source && !source_grant && mode == ForgetMode::Erase)
        {
            return Err(KError::InvalidObject(
                "recorded source schemas require the connector writer".into(),
            ));
        }
        // a published version, its impact and its decision are the publication record (a store
        // written before governed writes could forget an ontology; only tests stand in for one)
        if self.govern_ontology_writes
            || head.metadata.type_name != crate::knowledge::ontology::ONTOLOGY_TYPE
        {
            crate::knowledge::governance::check_governed_head(&head)?;
        }
        let cur_v = head.version;
        let expected = expected_version.unwrap_or(cur_v);
        if expected != cur_v {
            return Err(self.stale(&ctx.subject, Some(&head), *koid, expected, cur_v));
        }
        match mode {
            ForgetMode::Tombstone => {
                let mut ko = head.clone();
                ko.version = cur_v + 1;
                ko.lifecycle = Lifecycle {
                    state: LifecycleState::Deleted,
                    origin: Origin::System,
                };
                // AG-32b: the delete's post-count rides the commit batch.
                let usage_row = {
                    let t = head
                        .metadata
                        .tenant
                        .clone()
                        .unwrap_or_else(|| "default".into());
                    Some((t.clone(), self.tenants.usage(&t).saturating_sub(1)))
                };
                let (commit_ts, _) = self.commit_version(
                    &mut pipe,
                    ko,
                    EventKind::Forgotten,
                    Origin::System,
                    &ctx.subject.name,
                    note,
                    None,
                    Some(&head),
                    usage_row.as_ref().map(|(t, n)| (t.as_str(), *n)),
                    if source_grant {
                        SourceCommit::NoIndex
                    } else {
                        SourceCommit::None
                    },
                )?;
                // AG-32: the forgotten KO leaves its tenant's live count.
                self.tenants.record_delete(head.metadata.tenant.as_deref());
                Ok(Forgotten {
                    koid: *koid,
                    version: cur_v + 1,
                    commit_ts,
                })
            }
            ForgetMode::Erase => {
                // Legal erasure: remove all versions + head; keep journal and a
                // hash-only stub so `prove` can still verify the chain (GDPR-class).
                // AK-7: the caller's note is free text that would stay in the journal, the WAL, the replication log and every archive: an erase records none.
                let note: Option<String> = None;
                let head_payload = codec::encode_ko(&head);
                let head_hash = sha256(&head_payload);
                let signature = self.signing_key.map(|key| hmac_sha256(&key, &head_payload));
                let mut types: BTreeSet<(Option<String>, String)> = BTreeSet::new();
                let versions: Vec<u64> = self
                    .repo
                    .scan_object_versions(koid)?
                    .into_iter()
                    .map(|(ts, v)| {
                        types.insert((v.metadata.tenant, v.metadata.type_name));
                        ts
                    })
                    .collect();
                let commit_ts = self.hlc.now(self.clock.as_ref());
                let seq = pipe.seq + 1;
                let note_hash = note.as_deref().map(|t| sha256(t.as_bytes()));
                let audit = audit_hash_of(
                    pipe.audit,
                    seq,
                    koid,
                    cur_v,
                    EventKind::Forgotten,
                    commit_ts,
                    &head_hash,
                    signature.as_ref(),
                    &ctx.subject.name,
                    None,
                    note_hash.as_ref(),
                );
                let audit_signature = self.sign_audit_event(&pipe.prev_sig, &audit)?;
                let ke = KnowledgeEvent {
                    seq,
                    koid: *koid,
                    version: cur_v,
                    kind: EventKind::Forgotten,
                    origin: Origin::System,
                    actor: ctx.subject.name.clone(),
                    commit_ts,
                    payload_hash: head_hash,
                    prev_audit_hash: pipe.audit,
                    audit_hash: audit,
                    signature,
                    audit_signature,
                    note,
                    note_hash,
                };
                let mut batch = WriteBatch::new();
                self.stage_memory_projection_cleanup(&mut batch, &head, seq, true)?;
                self.repo.put_event(&mut batch, seq, &ke);
                self.repo.put_journal(&mut batch, seq, audit, commit_ts);
                // AG-32b: the watermark and the erased tenant's post-count
                // ride this batch.
                batch.put(USAGE_HEAD_KEY.to_vec(), usage_head(seq, commit_ts));
                let t = head
                    .metadata
                    .tenant
                    .clone()
                    .unwrap_or_else(|| "default".into());
                batch.put(
                    usage_row_key(&t),
                    (self.tenants.usage(&t).saturating_sub(1))
                        .to_le_bytes()
                        .to_vec(),
                );
                self.repo.put_tombstone(&mut batch, koid, head_hash, seq);
                // AK-7: an erased document's upload is outside the store; record its hash so the server removes it,
                // whichever path erased it (an explicit forget or the scheduler's compaction)
                if head.metadata.type_name == "aikoql:document" {
                    if let Some(Value::Text(sha)) = head.properties.get("sha256") {
                        self.repo.put_erased_doc(&mut batch, sha);
                    }
                }
                // AK-7: the notes of the record's earlier writes (their hashes stay in the chain)
                for r in &head.event_refs {
                    self.repo.delete_note(&mut batch, r.seq);
                }
                self.repo.update_mcp_lookup(&mut batch, Some(&head), None)?;
                self.repo.delete_head(&mut batch, koid);
                if reserved_memory_type(&head.metadata.type_name) {
                    self.repo.delete_memory_evidence_writer(&mut batch, koid);
                }
                // R9: the head is gone — drop the type-index entries of every (tenant, type) it
                // ever had (a re-type leaves the old entry behind, and AK-7 leaves no row naming it)
                types.insert((
                    head.metadata.tenant.clone(),
                    head.metadata.type_name.clone(),
                ));
                for (tenant, ty) in &types {
                    self.repo
                        .delete_type_index(&mut batch, tenant.as_deref(), ty, koid);
                }
                if is_recorded_source_type(&head.metadata.type_name) {
                    self.repo.delete_source_schema_trust(&mut batch, koid);
                }
                if trusted_source && head.metadata.type_name == "aikoql:source-table" {
                    let mut identity = head.clone();
                    if let Some(fc) = &self.field_crypto {
                        self.decrypt_read(fc, head.metadata.tenant.as_deref(), &mut identity)?;
                    }
                    let Some(Value::Text(source)) = identity.properties.get("source") else {
                        return Err(KError::InvalidObject(
                            "source-table erase needs its recorded source".into(),
                        ));
                    };
                    self.repo.delete_source_table_index(
                        &mut batch,
                        head.metadata.tenant.as_deref(),
                        source,
                        koid,
                    )?;
                }
                for ts in versions {
                    self.repo.delete_object_version(&mut batch, koid, ts);
                }
                // AK-7: the edge index rows (both directions) and the idempotency rows name the koid too
                for (rel_type, dst) in self.relationships.outbound(koid, None)? {
                    self.relationships
                        .delete_index(&mut batch, koid, &rel_type, &dst);
                }
                for (rel_type, src) in self.relationships.inbound(koid, None)? {
                    self.relationships
                        .delete_index(&mut batch, &src, &rel_type, koid);
                }
                match idem {
                    Some(rows) => {
                        for key in rows.get(koid).into_iter().flatten() {
                            batch.del(key.clone());
                        }
                    }
                    None => {
                        self.repo.delete_idem_for(&mut batch, koid)?;
                    }
                }
                let staged_mem_dirty = if head.metadata.type_name == MEMORY_EVIDENCE_TYPE {
                    self.stage_memory_identity_erase_locked(
                        &mut batch,
                        &head,
                        seq.saturating_sub(1),
                        seq,
                    )?
                } else {
                    false
                };
                let mut auth_changes = BTreeMap::new();
                if is_auth_type(&head.metadata.type_name) {
                    self.repo.delete_auth_head(&mut batch, koid);
                    auth_changes.insert(*koid, None);
                }
                let write_res = self.write_journal_batch(&pipe, &mut batch, &auth_changes);
                if staged_mem_dirty {
                    let outcome = if write_res.is_ok() {
                        memory_evidence::DirtyPublication::Persisted
                    } else {
                        memory_evidence::DirtyPublication::Failed
                    };
                    self.memory_identity_metrics.record_dirty(outcome);
                }
                let acknowledgement_error = write_res?;
                // AG-32: legal erasure removes the head — its tenant's
                // live count follows.
                self.tenants.record_delete(head.metadata.tenant.as_deref());
                pipe.seq = seq;
                pipe.audit = audit;
                pipe.prev_sig = audit_signature.unwrap_or([0u8; 64]);
                self.broadcast(&ke);
                if let Some(error) = acknowledgement_error {
                    return Err(error);
                }
                Ok(Forgotten {
                    koid: *koid,
                    version: cur_v,
                    commit_ts,
                })
            }
        }
    }

    // ---- reads (snapshot-isolated, MRFC-0001 §8) ----------------------------

    /// Look up a KO by idempotency key. Returns (koid, version, commit_ts).
    ///
    /// Re-ingest uses this to convert exact-once creates into true updates:
    /// `remember` with an existing idempotency key replays the old write
    /// without storing anything, so an updater must resolve the key first and
    /// remember with an explicit `koid` instead.
    ///
    /// Resolves in the global namespace (tenant-less writes). Tenant-scoped
    /// callers must use [`Self::resolve_idempotency_scoped`] with the tenant
    /// the write carried — the two namespaces never collide (POC P3-009).
    pub fn resolve_idempotency(&self, key: &str) -> KResult<Option<(KOID, u64, u64)>> {
        self.resolve_idempotency_scoped(None, key)
    }

    /// Tenant-scoped idempotency resolution (T-52). The scope must match the
    /// `metadata.tenant` of the write that stored the key.
    pub fn resolve_idempotency_scoped(
        &self,
        tenant: Option<&str>,
        key: &str,
    ) -> KResult<Option<(KOID, u64, u64)>> {
        self.repo.get_idem(&idem_scope(tenant, key))
    }

    pub fn get(&self, ctx: impl Into<KnowledgeContext>, koid: &KOID) -> KResult<KnowledgeObject> {
        let ctx = ctx.into();
        let mut ko = self.head_object(koid)?.ok_or(KError::NotFound(*koid))?;
        let mut masker = {
            let auth = self.auth.read().unwrap();
            auth.authorize(&ctx.subject, &ko, Action::Read)?;
            auth.masker(&ctx.subject)
        };
        // Field-level decryption (MRFC-0020 Phase 3).
        if let Some(ref fc) = self.field_crypto {
            self.decrypt_read(fc, ctx.tenant.as_deref(), &mut ko)?;
        }
        masker.apply(&mut ko);
        Ok(ko)
    }

    /// SE2-M25 — batch KO lookups under one auth guard; the same rules as
    /// per-target `get` (a missing KO fails the whole batch with NotFound,
    /// per-object field decryption).
    pub fn get_many(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koids: &[KOID],
    ) -> KResult<Vec<KnowledgeObject>> {
        let ctx = ctx.into();
        let mut kos = self.objects.get_many(koids)?;
        let mut masker = {
            let auth = self.auth.read().unwrap();
            for ko in &kos {
                auth.authorize(&ctx.subject, ko, Action::Read)?;
            }
            auth.masker(&ctx.subject)
        };
        // Field-level decryption (MRFC-0020 Phase 3).
        if let Some(ref fc) = self.field_crypto {
            for ko in &mut kos {
                self.decrypt_read(fc, ctx.tenant.as_deref(), ko)?;
            }
        }
        for ko in &mut kos {
            masker.apply(ko);
        }
        Ok(kos)
    }

    pub fn get_at(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koid: &KOID,
        snap_ts: u64,
    ) -> KResult<KnowledgeObject> {
        let ctx = ctx.into();
        let mut ko = self
            .object_at(koid, snap_ts)?
            .ok_or(KError::NotFound(*koid))?;
        self.authorize_decrypt_and_mask(&ctx, &mut ko)?;
        Ok(ko)
    }

    /// Read the current head's type after the normal Read authorization check, without opening
    /// property ciphertext. Maintenance jobs use this to classify records whose fields they do
    /// not need; the caller receives no other metadata or field values.
    pub fn authorized_head_type_name(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koid: &KOID,
    ) -> KResult<String> {
        let ctx = ctx.into();
        let ko = self.head_object(koid)?.ok_or(KError::NotFound(*koid))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &ko, Action::Read)?;
        Ok(ko.metadata.type_name)
    }

    /// Classify a current head for legal-erasure replay after Delete authorization. Replay
    /// must choose the connector erase path for recorded sources, even when Read is denied.
    /// Returning only this bit avoids opening properties or exposing the type name.
    pub fn is_recorded_source_for_delete(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koid: &KOID,
    ) -> KResult<bool> {
        let ctx = ctx.into();
        let ko = self.head_object(koid)?.ok_or(KError::NotFound(*koid))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &ko, Action::Delete)?;
        Ok(is_recorded_source_type(&ko.metadata.type_name))
    }

    /// Expose only the mirror identity needed to clean up a Memory projection after erasure.
    pub fn memory_mirror_for_delete(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koid: &KOID,
    ) -> KResult<Option<MemoryMirrorIdentity>> {
        let ctx = ctx.into();
        let mut ko = self.head_object(koid)?.ok_or(KError::NotFound(*koid))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &ko, Action::Delete)?;
        if ko.metadata.type_name != "Memory" {
            return Ok(None);
        }
        if let (Some(crypto), Some(name @ Value::Bytes(_))) =
            (&self.field_crypto, ko.properties.get("name").cloned())
        {
            ko.properties.clear();
            ko.properties.insert("name".into(), name);
            self.decrypt_read(crypto, ctx.tenant.as_deref(), &mut ko)?;
        }
        match ko.properties.get("name") {
            Some(Value::Text(name)) => Ok(Some(MemoryMirrorIdentity {
                tenant: ko.metadata.tenant,
                owner: ko.security.owner,
                name: name.clone(),
            })),
            _ => Ok(None),
        }
    }

    // ---- v0.3 K2: temporal reads -------------------------------------------

    /// Current wall-clock millis from the kernel clock — "now" for valid-time
    /// evaluation. Distinct from HLC commit timestamps.
    pub fn clock_now(&self) -> u64 {
        self.clock.millis()
    }

    /// The HLC timestamp "now" — the snapshot pin for open-time scans
    /// (P5-M21, PR6 P0-08). The same source `begin_transaction` pins its
    /// snapshot from, so a scan opened here sees the same version set a
    /// transaction begun here would.
    pub fn snapshot_now(&self) -> u64 {
        self.hlc.now(self.clock.as_ref())
    }

    /// Point-in-time (transaction-time) read: the version this kernel had
    /// committed as of wall-clock `at_millis`. Packs to the HLC layout
    /// (`millis << 16 | counter`) with the counter filled to 0xFFFF, so
    /// the MVCC `<= snap` comparison selects the newest version committed
    /// at ANY point during that wall-clock millisecond — a version whose
    /// packed timestamp carries counter bits (a same-millis sibling commit)
    /// is still "at" that instant, and trace()/AS_OF round-trips; `Ok(None)`
    /// when the KO did not exist (or was not yet committed) by then.
    pub fn get_as_of(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koid: &KOID,
        at_millis: u64,
    ) -> KResult<Option<KnowledgeObject>> {
        let ctx = ctx.into();
        let snap = at_millis
            .checked_shl(16)
            .map(|s| s | 0xFFFF)
            .unwrap_or(u64::MAX);
        let Some(ko) = self.object_at(koid, snap)? else {
            return Ok(None);
        };
        // F12: AS_OF must honor valid-time closure — a KO whose validity
        // ended at/before the slice instant (e.g. superseded) is not part
        // of that transaction-time world. Half-open [valid_from, valid_to):
        // valid_to == at means the interval has already closed.
        if ko.valid_to().map(|t| t <= at_millis).unwrap_or(false) {
            return Ok(None);
        }
        let mut ko = ko;
        self.authorize_decrypt_and_mask(&ctx, &mut ko)?;
        Ok(Some(ko))
    }

    /// T-58 (P3-008 LOW): the journal-seq clock domain. The ke/ event at
    /// seq `n` pins the exact packed commit instant of the nth apply —
    /// `object_at` at that instant reconstructs the state a client reading
    /// health()["journal_seq"] right after the apply saw, with no wall-clock
    /// marker synthesis (no sleep loops, no collision footgun) and
    /// restart-safe (ke/ persists seq -> commit_ts). Seq 0 names the empty
    /// world before the first apply; a seq beyond the journal head names
    /// the current state.
    pub fn get_as_of_journal(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koid: &KOID,
        n: u64,
    ) -> KResult<Option<KnowledgeObject>> {
        let ctx = ctx.into();
        if n == 0 {
            return Ok(None);
        }
        let (snap, wall) = match self.repo.get_event(n)? {
            Some(ev) => (ev.commit_ts, ev.commit_ts >> 16),
            None if self.repo.journal_head()?.is_some() => (u64::MAX, self.snapshot_now() >> 16),
            None => return Ok(None),
        };
        let Some(ko) = self.object_at(koid, snap)? else {
            return Ok(None);
        };
        // F12, the same half-open rule as get_as_of: a row whose validity
        // ended at/before the slice instant is not part of that world.
        if ko.valid_to().map(|t| t <= wall).unwrap_or(false) {
            return Ok(None);
        }
        let mut ko = ko;
        self.authorize_decrypt_and_mask(&ctx, &mut ko)?;
        Ok(Some(ko))
    }

    /// All committed versions of `koid` in ascending commit order —
    /// historical reconstruction for the `HISTORICAL` query operator.
    /// Tombstone (Deleted) versions are skipped; each version is
    /// ACL-checked independently (a version's ACL may differ from the head).
    pub fn history(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koid: &KOID,
    ) -> KResult<Vec<(u64, KnowledgeObject)>> {
        let ctx = ctx.into();
        let snap = self.snapshot_now();
        let head = self.object_at(koid, snap)?.ok_or(KError::NotFound(*koid))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &head, Action::Read)?;
        let mut out = Vec::new();
        let versions = self.objects.scan_versions(koid)?;
        let auth = self.auth.read().unwrap();
        let mut masker = auth.masker(&ctx.subject);
        for (ts, mut ko) in versions {
            if ts > snap
                || ko.metadata.tenant != head.metadata.tenant
                || ko.lifecycle.state == LifecycleState::Deleted
            {
                continue;
            }
            if auth.authorize(&ctx.subject, &ko, Action::Read).is_err() {
                continue;
            }
            if let Some(ref fc) = self.field_crypto {
                self.decrypt_read(fc, ctx.tenant.as_deref(), &mut ko)?;
            }
            masker.apply(&mut ko);
            out.push((ts, ko));
        }
        Ok(out)
    }

    /// A bounded page of source-table schema revisions. Discovery writes these with one fixed
    /// tenant and security descriptor. Refuse a broken lineage before returning any later page;
    /// a numeric cursor is safe only while every scanned revision has that same access policy.
    /// Tombstones and legacy background enrichment versions are scanned but not returned.
    /// At most `limit + 1` revisions are examined per
    /// call; even the extra cursor probe passes the same invariant and authorization checks.
    pub fn source_schema_history_page(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koid: &KOID,
        before: Option<u64>,
        limit: usize,
    ) -> KResult<(Vec<(u64, KnowledgeObject)>, Option<u64>)> {
        if !(1..=100).contains(&limit) {
            return Err(KError::InvalidObject(
                "history page limit must be 1–100".into(),
            ));
        }
        let ctx = ctx.into();
        let snap = self.snapshot_now();
        let head = self.object_at(koid, snap)?.ok_or(KError::NotFound(*koid))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &head, Action::Read)?;
        let valid_schema = |ko: &KnowledgeObject| {
            ko.metadata.type_name == "aikoql:source-table"
                && ko.metadata.tenant == head.metadata.tenant
                && ko.security.owner == "system"
                && ko.security.acl.is_empty()
                && ko.security.classification.is_none()
        };
        if !valid_schema(&head) {
            return Err(KError::InvalidObject(
                "source schema history unavailable".into(),
            ));
        }
        let trusted_from = self
            .repo
            .source_schema_trust_version(koid)?
            .ok_or_else(|| KError::InvalidObject("source schema history unavailable".into()))?;
        let mut at = match before {
            Some(0) => return Ok((vec![], None)),
            Some(ts) => ts - 1,
            None => u64::MAX,
        }
        .min(snap);
        let mut out = Vec::new();
        let mut last_scanned = None;
        for index in 0..=limit {
            let Some((ts, mut ko)) = self.repo.get_version_at(koid, at)? else {
                return Ok((out, None));
            };
            if ko.version < trusted_from {
                return Ok((out, None));
            }
            if !valid_schema(&ko)
                || self
                    .auth
                    .read()
                    .unwrap()
                    .authorize(&ctx.subject, &ko, Action::Read)
                    .is_err()
            {
                return Err(KError::InvalidObject(
                    "source schema history unavailable".into(),
                ));
            }
            if index == limit {
                return Ok((out, last_scanned));
            }
            last_scanned = Some(ts);
            let recorded = match ko.event_refs.last() {
                Some(event) => self
                    .repo
                    .get_event(event.seq)?
                    .is_some_and(|e| e.actor == "source-discovery"),
                None => false,
            };
            if ko.lifecycle.state != LifecycleState::Deleted && recorded {
                if let Some(ref fc) = self.field_crypto {
                    self.decrypt_read(fc, ctx.tenant.as_deref(), &mut ko)?;
                }
                self.masker(&ctx.subject).apply(&mut ko);
                out.push((ts, ko));
            }
            at = match ts.checked_sub(1) {
                Some(earlier) => earlier,
                None => return Ok((out, None)),
            };
        }
        Ok((out, last_scanned))
    }

    /// Read old source-table revisions that predate connector provenance. This is a
    /// separate, read-only path: no old row is admitted into discovery or trusted
    /// indexes. Every examined revision must belong to the same tenant and source
    /// and pass its own read check. A mismatched lineage is refused in full.
    pub fn legacy_source_schema_history_page(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koid: &KOID,
        source: &str,
        before: Option<u64>,
        limit: usize,
    ) -> KResult<(Vec<(u64, KnowledgeObject)>, Option<u64>)> {
        if !(1..=100).contains(&limit) {
            return Err(KError::InvalidObject(
                "history page limit must be 1–100".into(),
            ));
        }
        let ctx = ctx.into();
        let snap = self.snapshot_now();
        let head = self.object_at(koid, snap)?.ok_or(KError::NotFound(*koid))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &head, Action::Read)?;
        if self.repo.source_schema_trust_version(koid)?.is_some() {
            return Err(KError::InvalidObject(
                "legacy schema history unavailable".into(),
            ));
        }
        let valid = |ko: &KnowledgeObject| {
            ko.metadata.type_name == "aikoql:source-table"
                && ko.metadata.tenant == ctx.tenant
                && matches!(ko.properties.get("source"), Some(Value::Text(s)) if s == source)
        };
        let readable = |mut ko: KnowledgeObject| -> KResult<KnowledgeObject> {
            self.auth
                .read()
                .unwrap()
                .authorize(&ctx.subject, &ko, Action::Read)?;
            if let Some(ref fc) = self.field_crypto {
                self.decrypt_read(fc, ctx.tenant.as_deref(), &mut ko)?;
            }
            if !valid(&ko) {
                return Err(KError::InvalidObject(
                    "legacy schema history unavailable".into(),
                ));
            }
            Ok(ko)
        };
        readable(head)?;
        let mut at = match before {
            Some(0) => return Ok((vec![], None)),
            Some(ts) => ts - 1,
            None => u64::MAX,
        }
        .min(snap);
        let mut out = Vec::new();
        let mut last_scanned = None;
        for index in 0..=limit {
            let Some((ts, ko)) = self.repo.get_version_at(koid, at)? else {
                return Ok((out, None));
            };
            let mut ko = readable(ko)?;
            if index == limit {
                return Ok((out, last_scanned));
            }
            last_scanned = Some(ts);
            if ko.lifecycle.state != LifecycleState::Deleted {
                self.masker(&ctx.subject).apply(&mut ko);
                out.push((ts, ko));
            }
            at = match ts.checked_sub(1) {
                Some(earlier) => earlier,
                None => return Ok((out, None)),
            };
        }
        Ok((out, last_scanned))
    }

    // ---- v0.3 K3: derivation (anti-CRUD-cosplay, review H4/H6) ---------------

    /// Derive a new KO from premise KOs. This is a real operation, not a
    /// property write: every premise must exist and be readable; the derived
    /// KO carries a first-class Derivation record (WHY / FROM WHAT / HOW /
    /// BY WHOM / WHEN), inbound DERIVED_FROM edges to each source (so
    /// `outbound_edges(src, "derived_from")` finds dependents), the canonical
    /// evidence trail when supplied, and a confidence context (explicit or
    /// baseline-derived from the sources — never silently full). Origin is
    /// Reason, so the epistemic baseline is Inferred.
    pub fn derive(&self, req: DeriveRequest) -> KResult<Remembered> {
        self.refuse_hidden_writes(
            &req.context.subject,
            req.context.tenant.as_deref(),
            &req.type_name,
            &req.properties,
        )?;
        let mut rels = Vec::with_capacity(req.sources.len());
        let mut src_conf: Vec<f32> = Vec::new();
        // Review P1-8 (Model B): a derivation with no explicit evidence
        // inherits the sources' evidence trails — the derived claim is backed
        // by the premises that produced it, and the Derivation record keeps
        // who/how/why. Strict decode: a corrupt source trail is an error,
        // not something to inherit silently (P2-6).
        let mut inherited_evidence: Vec<crate::knowledge::evidence::Evidence> = Vec::new();
        for s in &req.sources {
            let src = self.head_object(s)?.ok_or(KError::NotFound(*s))?;
            self.auth
                .read()
                .unwrap()
                .authorize(&req.context.subject, &src, Action::Read)?;
            rels.push(RelationshipRef {
                rel_type: DERIVED_FROM.into(),
                target: *s,
                direction: Direction::Inbound,
            });
            if let Some(c) = src.confidence_context() {
                src_conf.push(c.score);
            }
            if req.evidence.is_empty() {
                inherited_evidence.extend(src.strict_evidence()?);
            }
        }
        let at = self.clock_now();
        let derivation = Derivation {
            operation: req.operation,
            actor: req.actor,
            model: req.model,
            timestamp: at,
            sources: req.sources.clone(),
            reason: req.reason.clone(),
        };
        // Review P1-7: a caller-supplied confidence override crosses the
        // model boundary here — validated, never trusted.
        let confidence = match req.confidence {
            Some(c) => ConfidenceContext {
                verification_keys: c.verification_keys,
                ..ConfidenceContext::new(c.score, c.confirmations, c.last_verified)?
            },
            None => {
                if src_conf.is_empty() {
                    ConfidenceContext::new(0.0, 0, None).expect("0.0 is in range")
                } else {
                    ConfidenceContext::new(
                        src_conf.iter().sum::<f32>() / src_conf.len() as f32,
                        src_conf.len() as u32,
                        None,
                    )
                    .expect("mean of in-range scores is in range")
                }
            }
        };
        // T-66: a scoped caller's derived object is confined to its tenant
        // (hoisted — req.context moves into the create below).
        let caller_tenant = req.context.tenant.clone();
        let mut remember = RememberRequest::create(
            req.context,
            Metadata {
                type_name: req.type_name,
                tenant: caller_tenant,
                schema_version: 1,
                tags: vec![],
            },
        );
        remember.properties = req.properties;
        remember.relationships = rels;
        remember.origin = Origin::Reason;
        remember.note = req.reason.clone();
        remember.extensions.insert(
            KnowledgeObject::EXT_DERIVATION.into(),
            derivation_to_value(&derivation),
        );
        remember.extensions.insert(
            KnowledgeObject::EXT_CONFIDENCE.into(),
            confidence_to_value(&confidence),
        );
        if !req.evidence.is_empty() {
            remember.extensions.insert(
                KnowledgeObject::EXT_EVIDENCE.into(),
                KnowledgeObject::evidence_value(&req.evidence),
            );
        } else if !inherited_evidence.is_empty() {
            remember.extensions.insert(
                KnowledgeObject::EXT_EVIDENCE.into(),
                KnowledgeObject::evidence_value(&inherited_evidence),
            );
        }
        self.remember_trusted(remember)
    }

    // ---- find_similar (MRFC-0011 §6.4) --------------------------------------

    pub fn find_similar(&self, q: SimilarityQuery) -> KResult<Vec<ScoredKO>> {
        let mut masker = self.masker(&q.context.subject);
        // v0.3 K2 sibling of the QL Scan filter: similarity recall (vector +
        // BM25 text) also answers with current truth — expired facts stay out
        // of default-time results, and are filtered BEFORE top-k truncation so
        // they cannot steal slots from valid records. Temporal (AS_OF) plans
        // are scan-based and handle time themselves.
        let now = self.clock_now();
        let results = self
            .indexes
            .read()
            .unwrap()
            .as_ref()
            // justified: Kernel::open seeds Some(IndexCoordinator) (see open());
            // attach_indexes only swaps Some→Some
            .expect("kernel always has a coordinator")
            .search_valid_at(self, q, now)?;
        Ok(results
            .into_iter()
            .map(|mut s| {
                masker.apply(&mut s.ko);
                s
            })
            .collect())
    }

    /// Type-scoped text search via the IndexCoordinator (BM25 when maintainer
    /// is attached, Jaccard fallback otherwise). Returns `(koid, score,
    /// type_name, version)` tuples like the runtime's `RowSet::Scored`.
    /// Uses `subject` for ACL; callers should pass the same subject used in
    /// the preceding Scan operator.
    pub fn type_scoped_text_search(
        &self,
        subject: &Subject,
        query: &str,
        k: usize,
    ) -> KResult<Vec<(KOID, f32, String, u64)>> {
        let q = SimilarityQuery {
            context: KnowledgeContext::new(subject.clone()),
            filter: None,
            text: Some(query.to_string()),
            vector: None,
            embedding_model: None,
            k,
            fusion: Fusion::TextOnly,
        };
        self.find_similar(q).map(|results| {
            results
                .into_iter()
                .map(|s| {
                    (
                        s.ko.koid,
                        s.score,
                        s.ko.metadata.type_name.clone(),
                        s.ko.version,
                    )
                })
                .collect()
        })
    }

    // ---- type scanning ---------------------------------------------------

    /// Return all readable KOs of a given type (ACL-filtered).
    /// R9: walks the `type/` secondary index instead of
    /// the whole head space; the payload type re-check guards against stale
    /// index entries from type changes.
    pub fn scan_by_type(
        &self,
        subject: &Subject,
        type_name: &str,
    ) -> KResult<Vec<KnowledgeObject>> {
        self.scan_by_type_filtered(subject, type_name, None)
    }

    /// Scan by type with an optional epistemic-status filter (v0.3 K1).
    /// Legacy KOs answer via the fallback mapping, same as `epistemic_status()`.
    pub fn scan_by_type_filtered(
        &self,
        subject: &Subject,
        type_name: &str,
        status: Option<EpistemicStatus>,
    ) -> KResult<Vec<KnowledgeObject>> {
        let mut out = Vec::new();
        let mut masker = self.masker(subject);
        for koid in self.koids_for(subject, type_name)? {
            let Some(ko) = self.readable_object(subject, &mut masker, type_name, &koid)? else {
                continue;
            };
            if let Some(want) = status {
                if ko.epistemic_status() != want {
                    continue;
                }
            }
            out.push(ko);
        }
        Ok(out)
    }

    /// Whether `type_name` is a type `subject` may know of: a built-in `aikoql:` type, a
    /// registered schema, a catalog type,
    /// or a type with at least one object the subject can read, forgotten ones included (deleting
    /// every row never makes a type unknown). Another tenant's dynamic type is unknown, exactly
    /// like one that never existed. Schemas and catalog types are store-wide declarations only
    /// the operator makes (`register_schema` is refused to a tenant-scoped caller), so they are
    /// no signal of what another tenant holds.
    pub fn type_known_to(&self, subject: &Subject, type_name: &str) -> KResult<bool> {
        // built-in types, as the compiler counts them: the product defines that namespace, so
        // knowing one says nothing about any tenant
        if type_name == crate::knowledge::ontology::ONTOLOGY_TYPE
            || type_name.starts_with("aikoql:")
            || self.schemas.read().unwrap().get(type_name).is_some()
            || self.catalog_get_type(type_name)?.is_some()
        {
            return Ok(true);
        }
        let mut masker = self.masker(subject);
        for koid in self.koids_for(subject, type_name)? {
            let Some(ko) = self.head_object(&koid)? else {
                continue;
            };
            if self
                .readable_checks(subject, &mut masker, type_name, ko, true)?
                .is_some()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// T-64 (G-002): the temporal scan — `scan_by_type` minus the Deleted
    /// skip. AS_OF/HISTORICAL reconstruction needs tombstoned KOIDs yielded:
    /// the temporal layer filters per-version (AsOf drops the Deleted
    /// version at/after the tombstone instant, history() skips Deleted
    /// versions but lists pre-deletion ones). Head-row consumers (plain
    /// MATCH, BETWEEN) must apply their own Deleted guard — never feed
    /// this scan to them unfiltered.
    pub fn scan_by_type_temporal(
        &self,
        subject: &Subject,
        type_name: &str,
    ) -> KResult<Vec<KnowledgeObject>> {
        let mut out = Vec::new();
        let mut masker = self.masker(subject);
        for koid in self.koids_for(subject, type_name)? {
            let Some(ko) = self.head_object(&koid)? else {
                continue;
            };
            let Some(ko) = self.readable_checks(subject, &mut masker, type_name, ko, true)? else {
                continue;
            };
            out.push(ko);
        }
        Ok(out)
    }

    /// Look up current named memories, preserving the normal Read policy and field masking.
    pub fn named_memories(
        &self,
        subject: &Subject,
        name: &str,
        owner: Option<&str>,
    ) -> KResult<Vec<KnowledgeObject>> {
        let global = subject.tenant.is_none() && self.auth.read().unwrap().holds_admin(subject);
        let candidates = if self.field_crypto.is_none() && (!global || owner.is_some()) {
            self.repo
                .memory_name_candidates(subject.tenant.as_deref(), name, owner)?
        } else {
            None
        };
        let mut records = match candidates {
            Some(ids) => self.scan_by_type_range(subject, "Memory", &ids)?,
            None => self.scan_by_type(subject, "Memory")?,
        };
        records.retain(|ko| {
            matches!(ko.properties.get("name"), Some(Value::Text(value)) if value == name)
                && owner.is_none_or(|owner| {
                    ko.security.owner == owner && ko.metadata.tenant == subject.tenant
                })
        });
        Ok(records)
    }

    /// Find visible unresolved conflicts for the supplied set of claim IDs.
    pub fn open_conflicts_for(
        &self,
        subject: &Subject,
        claims: &[KOID],
    ) -> KResult<Vec<KnowledgeObject>> {
        if claims.is_empty() {
            return Ok(Vec::new());
        }
        let candidates = if self.field_crypto.is_none() {
            self.repo.conflict_candidates(claims)?
        } else {
            None
        };
        let mut records = match candidates {
            Some(ids) => self.scan_by_type_range(subject, "aikoql:conflict", &ids)?,
            None => self.scan_by_type(subject, "aikoql:conflict")?,
        };
        let global = subject.tenant.is_none() && self.auth.read().unwrap().holds_admin(subject);
        let claims: std::collections::BTreeSet<_> = claims.iter().map(KOID::to_hex).collect();
        records.retain(|ko| {
            (global || ko.metadata.tenant == subject.tenant)
                && matches!(ko.extensions.get("resolution"), Some(Value::Text(r)) if r == "unresolved")
                && ["claim_a", "claim_b"].iter().any(|field| {
                    matches!(ko.properties.get(*field), Some(Value::Text(id)) if claims.contains(id))
                })
        });
        Ok(records)
    }

    /// P5-M7: canonical scan for catalog metadata — walks ko/ heads (the
    /// authority), NOT the derived type index (catalog rows are deliberately
    /// never indexed there; write_type_index guards it). Catalog rows are
    /// few and metadata ops are rare, so the heads walk is fine.
    pub(crate) fn scan_catalog_rows(&self) -> KResult<Vec<KnowledgeObject>> {
        let mut out = Vec::new();
        for (koid, _version, ts, state) in self.repo.scan_heads()? {
            if state == LifecycleState::Deleted {
                continue;
            }
            if let Some(ko) = self.repo.get_object_version(&koid, ts)? {
                if crate::catalog::is_catalog_type(&ko.metadata.type_name) {
                    out.push(ko);
                }
            }
        }
        Ok(out)
    }

    /// The index-backed koid list for a type, unfiltered — the streaming
    /// scan's snapshot-at-open (P5-M4, ND-04): payload batches resolve from
    /// this list via `scan_by_type_range`, so memory follows the batch
    /// size, not the result cardinality.
    pub fn type_koids(&self, type_name: &str) -> KResult<Vec<KOID>> {
        self.repo.scan_type(type_name)
    }

    /// Return at most `limit` index candidates. Resolve authorized records
    /// separately through the snapshot range reader.
    pub fn type_koids_limit(&self, type_name: &str, limit: usize) -> KResult<Vec<KOID>> {
        self.repo.scan_type_limit(type_name, limit)
    }

    /// One page of the type index of `type_name`, unfiltered: at most
    /// `limit` entries after `after` (the previous page's `last`). A reader
    /// that must not pay for the whole index (every tenant's objects) walks
    /// it page by page and stops on an empty page.
    pub fn type_koids_page(
        &self,
        type_name: &str,
        after: Option<&[u8]>,
        limit: usize,
    ) -> KResult<crate::storage::repository::TypePage> {
        self.repo.scan_type_page(type_name, after, limit)
    }

    /// Bound candidate enumeration to the caller's type-index scope.
    /// An unscoped admin may read the global index; every other caller
    /// walks only its tenant (or the untenanted partition).
    pub fn type_koids_page_for(
        &self,
        subject: &Subject,
        type_name: &str,
        after: Option<&[u8]>,
        limit: usize,
    ) -> KResult<crate::storage::repository::TypePage> {
        match subject.tenant.as_deref() {
            None if self.auth.read().unwrap().holds_admin(subject) => {
                self.repo.scan_type_page(type_name, after, limit)
            }
            tenant => self
                .repo
                .scan_tenant_type_page(tenant, type_name, after, limit),
        }
    }

    /// One page of `tenant`'s type index of `type_name` (`None`: untenanted objects only): what
    /// a reader examines depends on that tenant's entries alone. Refuses while the index is not
    /// built (a standby or an in-place restore from before it), never answering empty.
    pub fn tenant_type_koids_page(
        &self,
        tenant: Option<&str>,
        type_name: &str,
        after: Option<&[u8]>,
        limit: usize,
    ) -> KResult<crate::storage::repository::TypePage> {
        self.repo
            .scan_tenant_type_page(tenant, type_name, after, limit)
    }

    /// An exact tenant/type page with a KOID cursor, for bounded read-only
    /// catalogs of records that predate a source-specific index.
    pub fn tenant_type_koids_after_page(
        &self,
        tenant: Option<&str>,
        type_name: &str,
        after: Option<&KOID>,
        limit: usize,
    ) -> KResult<crate::storage::repository::TypePage> {
        self.repo
            .scan_tenant_type_page_after_koid(tenant, type_name, after, limit)
    }

    /// Enforce type-wide read denials before enumerating a historical conflict partition.
    pub fn authorize_historical_conflict_scan(
        &self,
        subject: &Subject,
        tenant: &Option<String>,
    ) -> KResult<()> {
        self.auth
            .read()
            .unwrap()
            .check_type_read(subject, tenant, "aikoql:conflict")
    }

    /// Preflight a source-table catalog read before walking any index key. A
    /// deployed type-wide Read Deny applies even when this source has no rows,
    /// so the catalog cannot act as an existence oracle under that policy.
    pub fn authorize_source_schema_catalog(
        &self,
        subject: &Subject,
        tenant: Option<&str>,
    ) -> KResult<()> {
        self.auth.read().unwrap().authorize_parts(
            subject,
            &tenant.map(str::to_owned),
            KOID::ZERO,
            &SecurityDescriptor {
                owner: "system".into(),
                acl: vec![],
                classification: None,
            },
            "aikoql:source-table",
            Action::Read,
        )
    }

    /// One source's recorded table IDs; the index includes tombstoned heads.
    pub fn source_table_koids_page(
        &self,
        tenant: Option<&str>,
        source: &str,
        after: Option<&KOID>,
        limit: usize,
    ) -> KResult<crate::storage::repository::TypePage> {
        self.repo
            .scan_source_table_page(tenant, source, after, limit)
    }

    /// First revision written through the connector capability, if any.
    pub fn source_schema_trust_version(&self, koid: &KOID) -> KResult<Option<u64>> {
        self.repo.source_schema_trust_version(koid)
    }

    pub fn source_registration_trust_version(&self, koid: &KOID) -> KResult<Option<u64>> {
        self.repo.source_registration_trust_version(koid)
    }

    pub fn active_source_registration_page(
        &self,
        tenant: Option<&str>,
        after: Option<&KOID>,
        limit: usize,
    ) -> KResult<crate::storage::repository::TypePage> {
        self.repo
            .active_source_registration_page(tenant, after, limit)
    }

    pub fn source_registration_name_koid(
        &self,
        tenant: Option<&str>,
        name: &str,
    ) -> KResult<Option<KOID>> {
        self.repo.source_registration_name_koid(tenant, name)
    }

    /// Whether `tenant`'s type index holds `koid` under `type_name`: one point read, the same for
    /// another tenant's object and for one that never existed.
    pub fn tenant_type_contains(
        &self,
        tenant: Option<&str>,
        type_name: &str,
        koid: &KOID,
    ) -> KResult<bool> {
        self.repo.tenant_type_contains(tenant, type_name, koid)
    }

    /// Whether `subject` holds the admin role, directly or inherited (a role, never a name).
    pub(crate) fn holds_admin(&self, subject: &Subject) -> bool {
        self.auth.read().unwrap().holds_admin(subject)
    }

    /// The type-index koids `subject` could read, walked in its scope (the auth rule's): a
    /// tenant-scoped subject walks its tenant's entries, an unscoped one the untenanted entries,
    /// an unscoped admin the global index. Readers still re-check every object.
    pub fn koids_for(&self, subject: &Subject, type_name: &str) -> KResult<Vec<KOID>> {
        match subject.tenant.as_deref() {
            None if self.auth.read().unwrap().holds_admin(subject) => {
                self.repo.scan_type(type_name)
            }
            tenant => self.repo.scan_tenant_type(tenant, type_name),
        }
    }

    /// Resolve a koid slice into readable KOs with the SAME per-object
    /// filtering as `scan_by_type_filtered` (payload type re-check, Deleted
    /// skip, ACL) — the one place the read filters live (P5-M4, ND-04).
    pub fn scan_by_type_range(
        &self,
        subject: &Subject,
        type_name: &str,
        koids: &[KOID],
    ) -> KResult<Vec<KnowledgeObject>> {
        let mut out = Vec::new();
        let mut masker = self.masker(subject);
        for koid in koids {
            if let Some(ko) = self.readable_object(subject, &mut masker, type_name, koid)? {
                out.push(ko);
            }
        }
        Ok(out)
    }

    /// `scan_by_type_range` at a snapshot: every koid resolves to the newest
    /// version committed with `commit_ts <= snap_ts` (the `get_at` path), so
    /// a stream pinned at open serves ONE consistent snapshot — not the
    /// mixed-time set of live head reads (P5-M21, PR6 P0-08).
    pub fn scan_by_type_range_at(
        &self,
        subject: &Subject,
        type_name: &str,
        koids: &[KOID],
        snap_ts: u64,
    ) -> KResult<Vec<KnowledgeObject>> {
        let mut out = Vec::new();
        let mut masker = self.masker(subject);
        for koid in koids {
            if let Some(ko) =
                self.readable_object_at(subject, &mut masker, type_name, koid, snap_ts)?
            {
                out.push(ko);
            }
        }
        Ok(out)
    }

    /// Head read + the shared scan filters: payload type re-check (stale
    /// index entry from a type change), Deleted skip, ACL Read check.
    fn readable_object(
        &self,
        subject: &Subject,
        masker: &mut Masker,
        type_name: &str,
        koid: &KOID,
    ) -> KResult<Option<KnowledgeObject>> {
        let Some(ko) = self.head_object(koid)? else {
            return Ok(None);
        };
        self.readable_checks(subject, masker, type_name, ko, false)
    }

    /// Snapshot read (`object_at`) + the same shared scan filters.
    fn readable_object_at(
        &self,
        subject: &Subject,
        masker: &mut Masker,
        type_name: &str,
        koid: &KOID,
        snap_ts: u64,
    ) -> KResult<Option<KnowledgeObject>> {
        let Some(ko) = self.object_at(koid, snap_ts)? else {
            return Ok(None);
        };
        self.readable_checks(subject, masker, type_name, ko, false)
    }

    /// The shared scan filters — one place, both read modes.
    fn readable_checks(
        &self,
        subject: &Subject,
        masker: &mut Masker,
        type_name: &str,
        mut ko: KnowledgeObject,
        include_deleted: bool,
    ) -> KResult<Option<KnowledgeObject>> {
        if ko.metadata.type_name != type_name {
            return Ok(None); // stale index entry (type changed after indexing)
        }
        if ko.lifecycle.state == LifecycleState::Deleted && !include_deleted {
            return Ok(None);
        }
        if self
            .auth
            .read()
            .unwrap()
            .authorize(subject, &ko, Action::Read)
            .is_err()
        {
            return Ok(None);
        }
        if let Some(ref fc) = self.field_crypto {
            self.decrypt_read(fc, subject.tenant.as_deref(), &mut ko)?;
        }
        masker.apply(&mut ko);
        Ok(Some(ko))
    }

    /// Historical reads use the same authorize → decrypt → mask order as `get`.
    fn authorize_decrypt_and_mask(
        &self,
        ctx: &KnowledgeContext,
        ko: &mut KnowledgeObject,
    ) -> KResult<()> {
        let mut masker = {
            let auth = self.auth.read().unwrap();
            auth.authorize(&ctx.subject, ko, Action::Read)?;
            auth.masker(&ctx.subject)
        };
        if let Some(ref fc) = self.field_crypto {
            self.decrypt_read(fc, ctx.tenant.as_deref(), ko)?;
        }
        masker.apply(ko);
        Ok(())
    }

    /// Return all distinct type names from head objects. Linear scan;
    /// ponytail: add a type-name index if enumeration becomes frequent.
    pub fn list_types(&self) -> KResult<Vec<String>> {
        let mut types = std::collections::BTreeSet::new();
        for (koid, _version, _ts, state) in self.repo.scan_heads()? {
            if state == LifecycleState::Deleted {
                continue;
            }
            if let Some(ko) = self.head_object(&koid)? {
                // P5-M7: catalog rows are the database's own metadata, not
                // user types — never surfaced by list_types.
                if !crate::catalog::is_catalog_type(&ko.metadata.type_name) {
                    types.insert(ko.metadata.type_name);
                }
            }
        }
        Ok(types.into_iter().collect())
    }

    /// Scan all objects of `type_name` and return inferred constraint candidates
    /// (MRFC-0060 Phase C8). Installs no constraints — caller reviews and manually
    /// registers constraints via `register_schema()`.
    pub fn infer_constraints(
        &self,
        subject: &Subject,
        type_name: &str,
    ) -> KResult<Vec<InferenceCandidate>> {
        let schemas = self.schemas.read().unwrap();
        let schema = match schemas.get(type_name) {
            Some(s) => s.clone(),
            None => return Ok(Vec::new()),
        };
        drop(schemas); // release lock before scan
        let kos = self.scan_by_type(subject, type_name)?;
        let engine = InferenceEngine::new();
        Ok(engine.infer(&schema, &kos))
    }

    // ---- relationship index queries ---------------------------------------

    /// Return outbound edges from `koid` using the relationship index.
    /// Each result is `(rel_type, target_koid)`. When `rel_type_filter` is
    /// `Some`, only edges of that type are returned.
    ///
    /// This is a fast index-only scan — it does NOT load the source KO.
    /// Callers must still verify read access on returned targets separately.
    pub fn outbound_edges(
        &self,
        koid: &KOID,
        rel_type_filter: Option<&str>,
    ) -> KResult<Vec<(String, KOID)>> {
        self.relationships.outbound(koid, rel_type_filter)
    }

    /// Return inbound edges to `koid` using the relationship index.
    /// Each result is `(rel_type, source_koid)`.
    pub fn inbound_edges(
        &self,
        koid: &KOID,
        rel_type_filter: Option<&str>,
    ) -> KResult<Vec<(String, KOID)>> {
        self.relationships.inbound(koid, rel_type_filter)
    }

    /// The edges of `koid` in one direction that `subject` may see: both ends
    /// readable, and the edge's type hidden by neither end's rules (an edge
    /// is a property naming another object, so it is hidden both ways).
    pub fn readable_edges(
        &self,
        subject: &Subject,
        koid: &KOID,
        rel_type_filter: Option<&str>,
        direction: Direction,
    ) -> KResult<Vec<(String, KOID)>> {
        let auth = self.auth.read().unwrap();
        let me = self.head_object(koid)?.ok_or(KError::NotFound(*koid))?;
        auth.authorize(subject, &me, Action::Read)?;
        let edges = match direction {
            Direction::Outbound => self.outbound_edges(koid, rel_type_filter)?,
            Direction::Inbound => self.inbound_edges(koid, rel_type_filter)?,
        };
        let mut masker = auth.masker(subject);
        let mut out = Vec::with_capacity(edges.len());
        for (rel, other) in edges {
            if masker
                .mask_of(me.metadata.tenant.as_deref(), &me.metadata.type_name)
                .hides(&rel)
            {
                continue;
            }
            let Some(o) = self.head_object(&other)? else {
                continue;
            };
            if auth.authorize(subject, &o, Action::Read).is_err()
                || masker
                    .mask_of(o.metadata.tenant.as_deref(), &o.metadata.type_name)
                    .hides(&rel)
            {
                continue;
            }
            out.push((rel, other));
        }
        Ok(out)
    }

    // ---- trace / explain / prove (MRFC-0011 §6.5–6.7) ------------------------

    pub fn trace(&self, ctx: impl Into<KnowledgeContext>, koid: &KOID) -> KResult<Lineage> {
        let ctx = ctx.into();
        let head = self.head_object(koid)?.ok_or(KError::NotFound(*koid))?;
        // a hash over the full payload (and the chain and signatures built on
        // it) would let a guess at a hidden value be checked: withheld
        let masked = {
            let auth = self.auth.read().unwrap();
            auth.authorize(&ctx.subject, &head, Action::Read)?;
            auth.masker(&ctx.subject).masks(&head)
        };
        let mut versions = Vec::new();
        for (_ts, ko) in self.repo.scan_object_versions(koid)? {
            versions.push(VersionRecord {
                version: ko.version,
                commit_ts: ko.commit_ts,
                origin: ko.lifecycle.origin.clone(),
                state: ko.lifecycle.state,
                valid_from: ko.valid_from(),
            });
        }
        let mut events = Vec::new();
        for mut ke in self.repo.scan_events()? {
            if ke.koid == *koid {
                if masked {
                    ke.payload_hash = [0; 32];
                    ke.prev_audit_hash = [0; 32];
                    ke.audit_hash = [0; 32];
                    ke.signature = None;
                    ke.audit_signature = None;
                    ke.note = None;
                }
                events.push(ke);
            }
        }
        Ok(Lineage {
            koid: *koid,
            versions,
            events,
        })
    }

    pub fn explain(
        &self,
        ctx: impl Into<KnowledgeContext>,
        koid: &KOID,
        version: Option<u64>,
    ) -> KResult<Explanation> {
        let ctx = ctx.into();
        let ko = match version {
            None => self.head_object(koid)?.ok_or(KError::NotFound(*koid))?,
            Some(v) => {
                let mut found = None;
                for (_ts, ko) in self.repo.scan_object_versions(koid)? {
                    if ko.version == v {
                        found = Some(ko);
                        break;
                    }
                }
                found.ok_or(KError::NotFound(*koid))?
            }
        };
        let mut ko = ko;
        {
            let auth = self.auth.read().unwrap();
            auth.authorize(&ctx.subject, &ko, Action::Read)?;
            auth.masker(&ctx.subject).apply(&mut ko);
        }
        let (source, confidence) = match &ko.semantic {
            Some(s) => (s.source.clone(), s.confidence),
            // Semantic ops (assert/observe/supersede/verify) stamp evidence
            // into the kernel-managed EXT_EVIDENCE extension, not `semantic`
            // (P0-1). Surface its first record so provenance still answers
            // "why is this known?" for asserted claims.
            None => match ko.evidence().first() {
                Some(e) => (Some(e.source_artifact.clone()), Some(e.confidence)),
                None => (None, None),
            },
        };
        Ok(Explanation {
            koid: *koid,
            version: ko.version,
            origin: ko.lifecycle.origin.clone(),
            source,
            confidence,
            verified: ko.lifecycle.state == LifecycleState::Verified,
            evidence: ko
                .relationships
                .iter()
                .map(|r| (r.rel_type.clone(), r.target))
                .collect(),
            records: ko.evidence(),
            event_refs: ko.event_refs.clone(),
        })
    }

    pub fn prove(&self, ctx: impl Into<KnowledgeContext>, claim: &KOID) -> KResult<Proof> {
        // Device-eval N3: the walk scans the event rows snapshot-less and then
        // compares the chain tail against journal_head — a concurrent append
        // between the two used to report chain_valid=false on an untampered
        // chain (the semantic engine's catch-up writes continuously). Hold the
        // pipe lock so writers block and the walk sees a quiescent journal.
        // ponytail: writers stall for the full scan (ms at KB scale); shard
        // the pipe if prove ever sits on a hot path.
        let _pipe = self.pipe.lock().unwrap();
        let ctx = ctx.into();
        let head = match self.head_object(claim) {
            Ok(Some(h)) => h,
            Ok(None) => return Err(KError::NotFound(*claim)),
            Err(KError::Codec(_)) => {
                // undecodable payload is itself detectable tamper evidence
                return Ok(Proof {
                    claim: *claim,
                    events: 0,
                    chain_valid: false,
                    head_audit_hash: [0u8; 32],
                    signatures_verified: false,
                });
            }
            Err(e) => return Err(e),
        };
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &head, Action::Read)?;
        let mut prev = [0u8; 32];
        let mut valid = true;
        let mut count = 0u64;
        let mut signatures_verified = true;
        let mut signed_count = 0u64;
        for ke in self.repo.scan_events()? {
            let expect = audit_hash_of(
                prev,
                ke.seq,
                &ke.koid,
                ke.version,
                ke.kind,
                ke.commit_ts,
                &ke.payload_hash,
                ke.signature.as_ref(),
                &ke.actor,
                ke.note.as_deref(),
                ke.note_hash.as_ref(),
            );
            if expect != ke.audit_hash || ke.prev_audit_hash != prev {
                valid = false;
                break;
            }
            // payload integrity: object bytes still hash to the committed value.
            // After legal erasure (ForgetMode::Erase) per-version payloads are
            // gone BY DESIGN; a tombstone stub proves erasure was committed and
            // the audit-chain links above still protect the journal itself.
            match self.repo.get_object_version(&ke.koid, ke.commit_ts)? {
                Some(ko) => {
                    let bytes = codec::encode_ko(&ko);
                    if sha256(&bytes) != ke.payload_hash {
                        valid = false;
                        break;
                    }
                    if let Some(sig) = &ke.signature {
                        signed_count += 1;
                        if let Some(key) = self.signing_key {
                            if hmac_sha256(&key, &bytes) != *sig {
                                signatures_verified = false;
                            }
                        }
                    }
                }
                None => {
                    // P3-M7 — Audit KEs (job admissions, §10.2) carry
                    // KOID::ZERO and no object version by design; they are
                    // pure journal entries, protected by the chain link above.
                    if ke.kind != EventKind::Audit && self.repo.get_tombstone(&ke.koid)?.is_none() {
                        valid = false;
                        break;
                    }
                }
            }
            prev = ke.audit_hash;
            count += 1;
        }
        if valid {
            if let Some((_, audit, _)) = self.repo.journal_head()? {
                if audit != prev {
                    valid = false;
                }
            }
        }
        // the chain head commits to every payload: with the rest of a masked
        // object known, it checks a guess at a hidden value, as trace's hashes would
        if self.masker(&ctx.subject).binds() {
            prev = [0u8; 32];
        }
        Ok(Proof {
            claim: *claim,
            events: count,
            chain_valid: valid,
            head_audit_hash: prev,
            signatures_verified: self.signing_key.is_none()
                || (signatures_verified && signed_count > 0),
        })
    }

    // ---- durable CDC subscriptions (MRFC-0015 pre-work) ----------------------

    pub fn subscribe(
        &self,
        id: String,
        filter: EventFilter,
    ) -> KResult<mpsc::Receiver<KnowledgeEvent>> {
        self.events
            .lock()
            .unwrap()
            .subscribe(&self.repo, id, filter)
    }

    pub fn unsubscribe(&self, id: &str) -> KResult<()> {
        self.events.lock().unwrap().unsubscribe(&self.repo, id)
    }

    pub fn ack(&self, id: &str, seq: u64) -> KResult<()> {
        self.events.lock().unwrap().ack(&self.repo, id, seq)
    }

    pub fn replay(&self, id: &str) -> KResult<Vec<KnowledgeEvent>> {
        self.events.lock().unwrap().replay(&self.repo, id)
    }

    /// In-process notification channel (legacy; prefer `subscribe` for durability).
    ///
    /// R4: returns KResult — `subscribe` persists a durable subscription record
    /// via the repo, so a storage failure here must propagate, not panic.
    pub fn notify(&self, filter: EventFilter) -> KResult<mpsc::Receiver<KnowledgeEvent>> {
        let id = format!("__anon__{}", self.new_koid().to_hex());
        self.subscribe(id, filter)
    }

    /// Full journal scan (conformance + debugging).
    pub fn journal(&self) -> KResult<Vec<KnowledgeEvent>> {
        self.repo.scan_events()
    }

    /// The events after `seq`, by the journal's seek (no whole-journal scan).
    pub fn journal_after(&self, seq: u64) -> KResult<Vec<KnowledgeEvent>> {
        self.repo.scan_events_after(seq)
    }

    /// Exact restore ancestry check. Unlike the decoded journal, this
    /// compares immutable stored bytes without substituting erased note text.
    pub fn journal_event_wire_matches(&self, seq: u64, expected: &[u8]) -> KResult<bool> {
        self.repo.event_wire_matches(seq, expected)
    }

    pub fn journal_head(&self) -> KResult<(u64, [u8; 32])> {
        match self.repo.journal_head()? {
            Some((seq, audit, _)) => Ok((seq, audit)),
            None => Ok((0, [0u8; 32])),
        }
    }

    /// KSE-10: rebuild the derived indexes (relo/reli/type) from canonical
    /// ko/ heads. Repair op — repairs stale, missing, or corrupt derived
    /// rows in one atomic batch; canonical knowledge is never touched.
    pub fn rebuild_derived_indexes(&self) -> KResult<DerivedIndexRebuild> {
        self.repo.rebuild_derived_indexes()
    }

    // ---- Programs-as-KOs (MRFC-0030 Phase 7a) ----------------------------

    /// Deploy a Program KO. The program is aikoql stored as a Knowledge Object
    /// of type `aikoql:program`. Like any KO, it gets versioning, provenance,
    /// access control, and audit trail.
    pub fn deploy_program(
        &self,
        name: &str,
        body: &str,
        language: &str,
        subject: &Subject,
    ) -> KResult<Remembered> {
        let mut props = PropertyMap::new();
        props.insert("name".into(), Value::Text(name.to_string()));
        props.insert("body".into(), Value::Text(body.to_string()));
        props.insert("language".into(), Value::Text(language.to_string()));
        props.insert("version".into(), Value::Int(1));
        self.remember_trusted(RememberRequest {
            context: subject.clone().into(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: Some(format!("deploy-program-{}", name)),
            metadata: Metadata {
                type_name: "aikoql:program".into(),
                /* T-66: a scoped caller's created object is confined to its tenant */
                tenant: subject.tenant.clone(),
                schema_version: 1,
                tags: vec!["program".into(), "active-object".into()],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            security: Some(SecurityDescriptor {
                owner: subject.name.clone(),
                acl: vec![],
                classification: None,
            }),
            extensions: ExtensionMap::new(),
            origin: Origin::Human,
            note: Some(format!("Deployed program: {}", name)),
            referential_policy: ReferentialPolicy::Permissive,
        })
    }

    /// Update a Program KO to a new version (new body, incremented version counter).
    pub fn update_program(
        &self,
        koid: &KOID,
        new_body: &str,
        subject: &Subject,
    ) -> KResult<Remembered> {
        let ctx = KnowledgeContext::from(subject.clone());
        let ko = self.get(ctx, koid)?;
        if ko.metadata.type_name != "aikoql:program" {
            return Err(KError::InvalidObject("not a program".into()));
        }
        let cur_ver = match ko.properties.get("version") {
            Some(Value::Int(v)) => *v,
            _ => 1,
        };
        let mut props = ko.properties.clone();
        props.insert("body".into(), Value::Text(new_body.to_string()));
        props.insert("version".into(), Value::Int(cur_ver + 1));
        self.remember_trusted(RememberRequest {
            context: subject.clone().into(),
            koid: Some(*koid),
            expected_version: Some(ko.version),
            idempotency_key: Some(format!("update-program-{}", koid.to_hex())),
            metadata: ko.metadata.clone(),
            properties: props,
            semantic: None,
            relationships: ko.relationships.clone(),
            security: Some(ko.security.clone()),
            extensions: ko.extensions.clone(),
            origin: Origin::Human,
            note: Some(format!("Updated program to v{}", cur_ver + 1)),
            referential_policy: ReferentialPolicy::Permissive,
        })
    }

    /// List all deployed programs.
    pub fn list_programs(&self, subject: &Subject) -> KResult<Vec<KnowledgeObject>> {
        self.scan_by_type(subject, "aikoql:program")
    }

    // ---- Policy-as-KO (MRFC-0030 Phase 7b) --------------------------------

    /// Deploy a Policy KO. When evaluated, determines whether an action is allowed. Deployed
    /// policies bind every online caller — including admins — but never the process's own
    /// services (`Subject::internal`, e.g. `aikoql key migrate-governed`), which are held to
    /// no deployed policy, as the masker holds them to no property rule.
    pub fn deploy_policy(
        &self,
        name: &str,
        effect: &str,
        principal: &str,
        action: &str,
        resource_type: &str,
        condition: Option<&str>,
        subject: &Subject,
    ) -> KResult<Remembered> {
        let mut props = PropertyMap::new();
        props.insert("name".into(), Value::Text(name.to_string()));
        props.insert("effect".into(), Value::Text(effect.to_string()));
        props.insert("principal".into(), Value::Text(principal.to_string()));
        props.insert("action".into(), Value::Text(action.to_string()));
        props.insert(
            "resource_type".into(),
            Value::Text(resource_type.to_string()),
        );
        if let Some(c) = condition {
            props.insert("condition".into(), Value::Text(c.to_string()));
        }
        self.store_policy(name, props, subject)
    }

    /// `deploy_policy` with a property list: `properties` hides those
    /// properties of the type from the principal, `except_properties` every
    /// other one. Refused unless it can be enforced exactly as written (a
    /// rule that cannot hides every property of its type, so it is never
    /// stored by mistake).
    #[allow(clippy::too_many_arguments)]
    pub fn deploy_property_policy(
        &self,
        name: &str,
        effect: &str,
        principal: &str,
        action: &str,
        resource_type: &str,
        key: &str,
        names: &Value,
        subject: &Subject,
    ) -> KResult<Remembered> {
        let refuse = |why: &str| {
            Err(KError::InvalidObject(format!(
                "property policy {name}: {why}"
            )))
        };
        if key != "properties" && key != "except_properties" {
            return refuse("the list is properties or except_properties");
        }
        if !effect.eq_ignore_ascii_case("deny") {
            return refuse("a property list is only a deny");
        }
        if !(action == "*" || action.eq_ignore_ascii_case("read")) {
            return refuse("a property list hides only on read (action read or *)");
        }
        let ok = matches!(names, Value::List(xs) if !xs.is_empty()
            && xs.iter().all(|x| matches!(x, Value::Text(s) if !s.is_empty())));
        if !ok {
            return refuse("names must be a non-empty list of non-empty property names");
        }
        let mut props = PropertyMap::new();
        for (k, v) in [
            ("name", name),
            ("effect", effect),
            ("principal", principal),
            ("action", action),
            ("resource_type", resource_type),
        ] {
            props.insert(k.into(), Value::Text(v.to_string()));
        }
        props.insert(key.into(), names.clone());
        self.store_policy(name, props, subject)
    }

    fn store_policy(
        &self,
        name: &str,
        props: PropertyMap,
        subject: &Subject,
    ) -> KResult<Remembered> {
        let wanted = props.clone();
        let r = self.remember_trusted(RememberRequest {
            context: subject.clone().into(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: Some(format!("deploy-policy-{}", name)),
            metadata: Metadata {
                type_name: "aikoql:policy".into(),
                /* T-66: a scoped caller's created object is confined to its tenant */
                tenant: subject.tenant.clone(),
                schema_version: 1,
                tags: vec!["policy".into(), "active-object".into()],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            security: Some(SecurityDescriptor {
                owner: subject.name.clone(),
                acl: vec![],
                classification: None,
            }),
            extensions: ExtensionMap::new(),
            origin: Origin::Human,
            note: Some(format!("Deployed policy: {}", name)),
            referential_policy: ReferentialPolicy::Permissive,
        })?;
        // the name is the policy's identity: a second deploy replays the first,
        // so a different definition under it would be reported but not in force
        let head = self.head_object(&r.koid)?;
        if head
            .as_ref()
            .is_some_and(|h| h.lifecycle.state == LifecycleState::Deleted)
        {
            return Err(KError::InvalidObject(format!(
                "the policy named {name} was forgotten and its name stays retired: deploy it under another name"
            )));
        }
        let stored = head.map(|h| h.properties);
        if stored.as_ref() != Some(&wanted) {
            return Err(KError::InvalidObject(format!(
                "a policy named {name} already exists with another definition: forget it first, or use another name"
            )));
        }
        Ok(r)
    }

    /// Evaluate all applicable Policy KOs for a (principal, action, resource_type) tuple.
    /// Returns the first Deny or the first Allow found. Policies are evaluated in
    /// version-descending order (newest first).
    pub fn evaluate_policies(
        &self,
        principal: &str,
        action: &Action,
        resource_type: &str,
        subject: &Subject,
    ) -> KResult<Option<String>> {
        let policies = self.scan_by_type(subject, "aikoql:policy")?;
        for p in policies.iter() {
            let pol_principal = match p.properties.get("principal").and_then(|v| match v {
                Value::Text(s) => Some(s.as_str()),
                _ => None,
            }) {
                Some(s) => s,
                None => continue,
            };
            let pol_action = match p.properties.get("action").and_then(|v| match v {
                Value::Text(s) => Some(s.as_str()),
                _ => None,
            }) {
                Some(s) => s,
                None => continue,
            };
            let pol_resource = match p.properties.get("resource_type").and_then(|v| match v {
                Value::Text(s) => Some(s.as_str()),
                _ => None,
            }) {
                Some(s) => s,
                None => continue,
            };
            // Match: principal, action, resource_type must all match.
            if pol_principal != principal && pol_principal != "*" {
                continue;
            }
            let action_str = format!("{:?}", action);
            if pol_action != action_str && pol_action != "*" {
                continue;
            }
            if pol_resource != resource_type && pol_resource != "*" {
                continue;
            }
            let effect = match p.properties.get("effect").and_then(|v| match v {
                Value::Text(s) => Some(s.as_str()),
                _ => None,
            }) {
                Some(s) => s,
                None => continue,
            };
            if effect == "Deny" {
                return Ok(Some(format!("Denied by policy: {}", p.koid.to_hex())));
            }
            if effect == "Allow" {
                return Ok(None);
            } // Allowed, keep checking
        }
        Ok(Some("No matching policy found".into()))
    }

    // ---- Workflow-as-KO (MRFC-0030 Phase 7b) ------------------------------

    /// Deploy a Workflow KO — a DAG of Program KOs.
    pub fn deploy_workflow(
        &self,
        name: &str,
        steps_json: &str,
        subject: &Subject,
    ) -> KResult<Remembered> {
        let mut props = PropertyMap::new();
        props.insert("name".into(), Value::Text(name.to_string()));
        props.insert("steps".into(), Value::Text(steps_json.to_string()));
        self.remember_trusted(RememberRequest {
            context: subject.clone().into(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: Some(format!("deploy-workflow-{}", name)),
            metadata: Metadata {
                type_name: "aikoql:workflow".into(),
                /* T-66: a scoped caller's created object is confined to its tenant */
                tenant: subject.tenant.clone(),
                schema_version: 1,
                tags: vec!["workflow".into(), "active-object".into()],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            security: Some(SecurityDescriptor {
                owner: subject.name.clone(),
                acl: vec![],
                classification: None,
            }),
            extensions: ExtensionMap::new(),
            origin: Origin::Human,
            note: Some(format!("Deployed workflow: {}", name)),
            referential_policy: ReferentialPolicy::Permissive,
        })
    }

    // ---- Trigger-as-KO (MRFC-0030 Phase 7b) -------------------------------

    /// Deploy a Trigger KO — fires on matching KnowledgeEvents.
    pub fn deploy_trigger(
        &self,
        name: &str,
        event_kind: &str,
        type_filter: &str,
        program_koid: &str,
        subject: &Subject,
    ) -> KResult<Remembered> {
        let mut props = PropertyMap::new();
        props.insert("name".into(), Value::Text(name.to_string()));
        props.insert("event_kind".into(), Value::Text(event_kind.to_string()));
        props.insert("type_filter".into(), Value::Text(type_filter.to_string()));
        props.insert("program_koid".into(), Value::Text(program_koid.to_string()));
        self.remember_trusted(RememberRequest {
            context: subject.clone().into(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: Some(format!("deploy-trigger-{}", name)),
            metadata: Metadata {
                type_name: "aikoql:trigger".into(),
                /* T-66: a scoped caller's created object is confined to its tenant */
                tenant: subject.tenant.clone(),
                schema_version: 1,
                tags: vec!["trigger".into(), "active-object".into()],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            security: Some(SecurityDescriptor {
                owner: subject.name.clone(),
                acl: vec![],
                classification: None,
            }),
            extensions: ExtensionMap::new(),
            origin: Origin::Human,
            note: Some(format!("Deployed trigger: {}", name)),
            referential_policy: ReferentialPolicy::Permissive,
        })
    }

    // ---- Agent KO (MRFC-0030 Phase 7c) ------------------------------------

    /// Deploy an Agent KO — an AI agent definition with prompt, skills, tools, policies.
    pub fn deploy_agent(
        &self,
        name: &str,
        prompt: &str,
        skills_json: &str,
        tools_json: &str,
        policies_json: &str,
        subject: &Subject,
    ) -> KResult<Remembered> {
        let mut props = PropertyMap::new();
        props.insert("name".into(), Value::Text(name.to_string()));
        props.insert("prompt".into(), Value::Text(prompt.to_string()));
        props.insert("skills".into(), Value::Text(skills_json.to_string()));
        props.insert("tools".into(), Value::Text(tools_json.to_string()));
        props.insert("policies".into(), Value::Text(policies_json.to_string()));
        props.insert("version".into(), Value::Int(1));
        self.remember_trusted(RememberRequest {
            context: subject.clone().into(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: Some(format!("deploy-agent-{}", name)),
            metadata: Metadata {
                type_name: "aikoql:agent".into(),
                /* T-66: a scoped caller's created object is confined to its tenant */
                tenant: subject.tenant.clone(),
                schema_version: 1,
                tags: vec!["agent".into(), "active-object".into()],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            security: Some(SecurityDescriptor {
                owner: subject.name.clone(),
                acl: vec![],
                classification: None,
            }),
            extensions: ExtensionMap::new(),
            origin: Origin::Human,
            note: Some(format!("Deployed agent: {}", name)),
            referential_policy: ReferentialPolicy::Permissive,
        })
    }

    /// List all deployed agents.
    pub fn list_agents(&self, subject: &Subject) -> KResult<Vec<KnowledgeObject>> {
        self.scan_by_type(subject, "aikoql:agent")
    }

    // ---- Connector KO (MRFC-0030 Phase 7b) --------------------------------

    /// Deploy a Connector KO — external system import/export as a KO.
    pub fn deploy_connector(
        &self,
        name: &str,
        plugin: &str,
        config_json: &str,
        mapping_json: &str,
        subject: &Subject,
    ) -> KResult<Remembered> {
        let mut props = PropertyMap::new();
        props.insert("name".into(), Value::Text(name.to_string()));
        props.insert("plugin".into(), Value::Text(plugin.to_string()));
        props.insert("config".into(), Value::Text(config_json.to_string()));
        props.insert("mapping".into(), Value::Text(mapping_json.to_string()));
        self.remember_trusted(RememberRequest {
            context: subject.clone().into(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: Some(format!("deploy-connector-{}", name)),
            metadata: Metadata {
                type_name: "aikoql:connector".into(),
                /* T-66: a scoped caller's created object is confined to its tenant */
                tenant: subject.tenant.clone(),
                schema_version: 1,
                tags: vec!["connector".into(), "active-object".into()],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            security: Some(SecurityDescriptor {
                owner: subject.name.clone(),
                acl: vec![],
                classification: None,
            }),
            extensions: ExtensionMap::new(),
            origin: Origin::Human,
            note: Some(format!("Deployed connector: {}", name)),
            referential_policy: ReferentialPolicy::Permissive,
        })
    }

    /// List all deployed connectors.
    pub fn list_connectors(&self, subject: &Subject) -> KResult<Vec<KnowledgeObject>> {
        self.scan_by_type(subject, "aikoql:connector")
    }

    // ---- View KO (MRFC-0030 Phase 7b) -----------------------------------

    /// Deploy a View KO — a materialized query over the knowledge graph.
    pub fn deploy_view(
        &self,
        name: &str,
        query: &str,
        refresh_seconds: Option<i64>,
        subject: &Subject,
    ) -> KResult<Remembered> {
        let mut props = PropertyMap::new();
        props.insert("name".into(), Value::Text(name.to_string()));
        props.insert("query".into(), Value::Text(query.to_string()));
        if let Some(secs) = refresh_seconds {
            props.insert("refresh_seconds".into(), Value::Int(secs));
        }
        self.remember_trusted(RememberRequest {
            context: subject.clone().into(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: Some(format!("deploy-view-{}", name)),
            metadata: Metadata {
                type_name: "aikoql:view".into(),
                /* T-66: a scoped caller's created object is confined to its tenant */
                tenant: subject.tenant.clone(),
                schema_version: 1,
                tags: vec!["view".into(), "active-object".into()],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            security: Some(SecurityDescriptor {
                owner: subject.name.clone(),
                acl: vec![],
                classification: None,
            }),
            extensions: ExtensionMap::new(),
            origin: Origin::Human,
            note: Some(format!("Deployed view: {}", name)),
            referential_policy: ReferentialPolicy::Permissive,
        })
    }

    /// List all deployed views.
    pub fn list_views(&self, subject: &Subject) -> KResult<Vec<KnowledgeObject>> {
        self.scan_by_type(subject, "aikoql:view")
    }

    // ---- Report KO (MRFC-0030 Phase 7b) ---------------------------------

    /// Deploy a Report KO — compliance/analytics report over the knowledge graph.
    pub fn deploy_report(
        &self,
        name: &str,
        template: &str,
        format: &str,
        parameters_json: &str,
        subject: &Subject,
    ) -> KResult<Remembered> {
        let mut props = PropertyMap::new();
        props.insert("name".into(), Value::Text(name.to_string()));
        props.insert("template".into(), Value::Text(template.to_string()));
        props.insert("format".into(), Value::Text(format.to_string()));
        props.insert(
            "parameters".into(),
            Value::Text(parameters_json.to_string()),
        );
        self.remember_trusted(RememberRequest {
            context: subject.clone().into(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: Some(format!("deploy-report-{}", name)),
            metadata: Metadata {
                type_name: "aikoql:report".into(),
                /* T-66: a scoped caller's created object is confined to its tenant */
                tenant: subject.tenant.clone(),
                schema_version: 1,
                tags: vec!["report".into(), "active-object".into()],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            security: Some(SecurityDescriptor {
                owner: subject.name.clone(),
                acl: vec![],
                classification: None,
            }),
            extensions: ExtensionMap::new(),
            origin: Origin::Human,
            note: Some(format!("Deployed report: {}", name)),
            referential_policy: ReferentialPolicy::Permissive,
        })
    }

    /// List all deployed reports.
    pub fn list_reports(&self, subject: &Subject) -> KResult<Vec<KnowledgeObject>> {
        self.scan_by_type(subject, "aikoql:report")
    }

    // ---- Benchmark KO (MRFC-0030 Phase 7b) -------------------------------

    /// Deploy a Benchmark KO — versioned, replayable performance test.
    pub fn deploy_benchmark(
        &self,
        name: &str,
        target_query: &str,
        iterations: i64,
        warmup: Option<i64>,
        subject: &Subject,
    ) -> KResult<Remembered> {
        let mut props = PropertyMap::new();
        props.insert("name".into(), Value::Text(name.to_string()));
        props.insert("target_query".into(), Value::Text(target_query.to_string()));
        props.insert("iterations".into(), Value::Int(iterations));
        if let Some(w) = warmup {
            props.insert("warmup".into(), Value::Int(w));
        }
        self.remember_trusted(RememberRequest {
            context: subject.clone().into(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: Some(format!("deploy-benchmark-{}", name)),
            metadata: Metadata {
                type_name: "aikoql:benchmark".into(),
                /* T-66: a scoped caller's created object is confined to its tenant */
                tenant: subject.tenant.clone(),
                schema_version: 1,
                tags: vec!["benchmark".into(), "active-object".into()],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            security: Some(SecurityDescriptor {
                owner: subject.name.clone(),
                acl: vec![],
                classification: None,
            }),
            extensions: ExtensionMap::new(),
            origin: Origin::Human,
            note: Some(format!("Deployed benchmark: {}", name)),
            referential_policy: ReferentialPolicy::Permissive,
        })
    }

    /// List all deployed benchmarks.
    pub fn list_benchmarks(&self, subject: &Subject) -> KResult<Vec<KnowledgeObject>> {
        self.scan_by_type(subject, "aikoql:benchmark")
    }

    // ---- Document ingestion (MRFC-0050) ---------------------------------

    /// Deploy a document Knowledge Object from an ingested artifact.
    pub fn deploy_document(
        &self,
        filename: &str,
        mime_type: &str,
        sha256: &str,
        size_bytes: i64,
        page_count: i64,
        char_count: i64,
        status: &str,
        subject: &Subject,
    ) -> KResult<Remembered> {
        let mut props = PropertyMap::new();
        props.insert("filename".into(), Value::Text(filename.to_string()));
        props.insert("mime_type".into(), Value::Text(mime_type.to_string()));
        props.insert("sha256".into(), Value::Text(sha256.to_string()));
        props.insert("size_bytes".into(), Value::Int(size_bytes));
        props.insert("page_count".into(), Value::Int(page_count));
        props.insert("char_count".into(), Value::Int(char_count));
        props.insert("status".into(), Value::Text(status.into()));
        // R8: mark document-ingested content as untrusted
        let mut extensions = ExtensionMap::new();
        extensions.insert(
            KnowledgeObject::EXT_CONTENT_TRUST.into(),
            Value::Text(ContentTrust::Untrusted.as_str().into()),
        );
        self.remember_trusted(RememberRequest {
            context: subject.clone().into(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: Some(format!("deploy-document-{}", sha256)),
            metadata: Metadata {
                type_name: "aikoql:document".into(),
                /* T-66: a scoped caller's created object is confined to its tenant */
                tenant: subject.tenant.clone(),
                schema_version: 1,
                tags: vec!["document".into(), "ingestion".into()],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            security: Some(SecurityDescriptor {
                owner: subject.name.clone(),
                acl: vec![],
                classification: None,
            }),
            extensions,
            origin: Origin::Human,
            note: Some(format!("Ingested document: {}", filename)),
            referential_policy: ReferentialPolicy::Permissive,
        })
    }

    /// List all ingested documents.
    /// Record a new extraction result on an existing document (a re-upload
    /// after OCR became available): same KO, next version, CAS on the version
    /// just read. Content trust stays `Untrusted`, as at ingest.
    pub fn refresh_document_extraction(
        &self,
        koid: &KOID,
        page_count: i64,
        char_count: i64,
        status: &str,
        subject: &Subject,
    ) -> KResult<Remembered> {
        self.set_document_properties(
            koid,
            PropertyMap::from([
                ("page_count".into(), Value::Int(page_count)),
                ("char_count".into(), Value::Int(char_count)),
                ("status".into(), Value::Text(status.into())),
            ]),
            subject,
        )
    }

    /// Merge `updates` into a document's properties (batch progress, a new
    /// status): same KO, next version, CAS on the version just read.
    pub fn set_document_properties(
        &self,
        koid: &KOID,
        updates: PropertyMap,
        subject: &Subject,
    ) -> KResult<Remembered> {
        let ko = self.get(KnowledgeContext::from(subject.clone()), koid)?;
        self.refuse_hidden_writes(
            subject,
            ko.metadata.tenant.as_deref(),
            &ko.metadata.type_name,
            &updates,
        )?;
        let mut props = ko.properties.clone();
        props.extend(updates);
        let mut extensions = ExtensionMap::new();
        extensions.insert(
            KnowledgeObject::EXT_CONTENT_TRUST.into(),
            Value::Text(ContentTrust::Untrusted.as_str().into()),
        );
        let mut req = RememberRequest::update(subject.clone(), *koid, ko.metadata.clone());
        req.expected_version = Some(ko.version);
        req.properties = props;
        req.security = Some(ko.security.clone());
        req.extensions = extensions;
        self.remember_trusted(req)
    }

    pub fn list_documents(&self, subject: &Subject) -> KResult<Vec<KnowledgeObject>> {
        self.scan_by_type(subject, "aikoql:document")
    }

    // ---- ABI version (MRFC-0011 §9) --------------------------------------

    /// Return the ABI version of this kernel. Adapters can check this to
    /// refuse incompatible versions. Bumped on any breaking syscall change.
    pub fn abi_version(&self) -> u32 {
        // 2: events carry note_hash and the audit chain binds it instead of the note's text (AK-7)
        2
    }

    // ---- Offline-verifiable prove (MRFC-0011 §6.7) ------------------------

    /// Export the full audit chain for a claim so it can be independently
    /// verified without a running kernel. Returns all knowledge events
    /// in the journal plus the current head audit hash.
    pub fn prove_export(&self) -> KResult<OfflineProof> {
        let events = self.repo.scan_events()?;
        let (seq, audit) = self.journal_head()?;
        Ok(OfflineProof {
            abi_version: self.abi_version(),
            journal_seq: seq,
            head_audit_hash: audit,
            events,
        })
    }

    // ---- Class B syscalls (MRFC-0011 §5, §6.10-6.13) ----------------------
    // P3-M7: these are ASYNC — they admit a job and return a handle. The
    // computations themselves (`run_*`) stay private to the job worker, and
    // results re-enter the Class-A store ONLY via `approve_job` (§7).

    /// MRFC-0011 §10.2 — every Class-B job admission emits an audit KE in
    /// the hash-chained audit stream. No object version is written (the KE
    /// carries KOID::ZERO); the admission itself is what is being audited.
    pub(crate) fn record_audit(&self, note: &str) -> KResult<()> {
        let mut pipe = self.pipe.lock().unwrap();
        let commit_ts = self.hlc.now(self.clock.as_ref());
        let seq = pipe.seq + 1;
        let note_hash = sha256(note.as_bytes());
        let audit = audit_hash_of(
            pipe.audit,
            seq,
            &KOID::ZERO,
            0,
            EventKind::Audit,
            commit_ts,
            &[0u8; 32],
            None,
            "kernel",
            None,
            Some(&note_hash),
        );
        let audit_signature = self.sign_audit_event(&pipe.prev_sig, &audit)?;
        let ke = KnowledgeEvent {
            seq,
            koid: KOID::ZERO,
            version: 0,
            kind: EventKind::Audit,
            origin: Origin::System,
            actor: "kernel".into(),
            commit_ts,
            payload_hash: [0u8; 32],
            prev_audit_hash: pipe.audit,
            audit_hash: audit,
            signature: None,
            audit_signature,
            note: Some(note.into()),
            note_hash: Some(note_hash),
        };
        let mut batch = WriteBatch::new();
        self.repo.put_event(&mut batch, seq, &ke);
        self.repo.put_journal(&mut batch, seq, audit, commit_ts);
        // AG-32b: the watermark rides this batch too — every head advance.
        batch.put(USAGE_HEAD_KEY.to_vec(), usage_head(seq, commit_ts));
        let acknowledgement_error =
            self.write_journal_batch(&pipe, &mut batch, &BTreeMap::new())?;
        pipe.seq = seq;
        pipe.audit = audit;
        pipe.prev_sig = audit_signature.unwrap_or([0u8; 64]);
        self.broadcast(&ke);
        acknowledgement_error.map_or(Ok(()), Err)
    }

    /// M7a — submit a reasoning job (MRFC-0011 §6.10). Returns the handle
    /// immediately; poll with `job_status`, retrieve with `job_result`, and
    /// commit the claims with `approve_job`. Over the admission limit this
    /// is JOB_REJECTED (§8). P5-M20 (job004): the caller is part of the
    /// job's identity — serialized into the dedup hash before the rule —
    /// and the worker runs under the caller's context (tenant-confined).
    pub fn reason(
        &self,
        subject: &Subject,
        rule_type: &str,
        rule_props: PropertyMap,
    ) -> KResult<JobHandle> {
        let mut e = Enc::new();
        e.u8(JobKind::Reason.tag());
        enc_subject(&mut e, subject);
        e.hash256(&self.auth.read().unwrap().rules_digest());
        e.str(rule_type);
        codec::enc_map(&mut e, &rule_props);
        self.jobs.submit(
            self,
            JobKind::Reason,
            sha256(&e.buf),
            crate::jobs::JobWork::Reason {
                subject: subject.clone(),
                rule_type: rule_type.into(),
                rule_props,
            },
        )
    }

    /// M7b — submit an inference job (MRFC-0011 §6.11). The no-op AiProvider
    /// is legal: the default worker is the in-process similarity executor.
    pub fn infer(
        &self,
        subject: &Subject,
        type_name: &str,
        similarity_text: &str,
    ) -> KResult<JobHandle> {
        let mut e = Enc::new();
        e.u8(JobKind::Infer.tag());
        // a job answers as its subject: another subject's same input is another job
        enc_subject(&mut e, subject);
        e.hash256(&self.auth.read().unwrap().rules_digest());
        e.str(type_name);
        e.str(similarity_text);
        self.jobs.submit(
            self,
            JobKind::Infer,
            sha256(&e.buf),
            crate::jobs::JobWork::Infer {
                subject: subject.clone(),
                type_name: type_name.into(),
                text: similarity_text.into(),
            },
        )
    }

    /// M7b — submit a prediction job (MRFC-0011 §6.12).
    pub fn predict(
        &self,
        subject: &Subject,
        type_name: &str,
        target_props: &PropertyMap,
        k: usize,
    ) -> KResult<JobHandle> {
        let mut e = Enc::new();
        e.u8(JobKind::Predict.tag());
        // a job answers as its subject: another subject's same input is another job
        enc_subject(&mut e, subject);
        e.hash256(&self.auth.read().unwrap().rules_digest());
        e.str(type_name);
        codec::enc_map(&mut e, target_props);
        e.u64(k as u64);
        self.jobs.submit(
            self,
            JobKind::Predict,
            sha256(&e.buf),
            crate::jobs::JobWork::Predict {
                subject: subject.clone(),
                type_name: type_name.into(),
                props: target_props.clone(),
                k,
            },
        )
    }

    /// The persisted Class-B job table (status-tool surface).
    pub fn jobs(&self) -> KResult<Vec<JobRecord>> {
        self.jobs.list()
    }

    /// Poll one job (MRFC-0011 §6.10).
    pub fn job_status(&self, job_id: u64) -> KResult<JobStatus> {
        Ok(self.jobs.record(job_id)?.status)
    }

    /// cb001 — the job's claims. Only when Completed; a failed job surfaces
    /// its error here instead.
    pub fn job_result(&self, job_id: u64) -> KResult<Vec<KnowledgeObject>> {
        let rec = self.jobs.record(job_id)?;
        if rec.kind != JobKind::Reason {
            return Err(KError::UnsupportedOperation(format!(
                "job {job_id} is a {:?} job, not a reason job",
                rec.kind
            )));
        }
        let mut claims = crate::jobs::decode_reason_result(&self.jobs.result_blob(job_id)?)?;
        let mut masker = self.masker(&job_subject(&rec));
        claims.iter_mut().for_each(|c| masker.apply(c));
        Ok(claims)
    }

    /// M7b — an infer job's scored rows.
    pub fn infer_job_result(&self, job_id: u64) -> KResult<Vec<ScoredKO>> {
        let rec = self.jobs.record(job_id)?;
        if rec.kind != JobKind::Infer {
            return Err(KError::UnsupportedOperation(format!(
                "job {job_id} is a {:?} job, not an infer job",
                rec.kind
            )));
        }
        let mut rows = crate::jobs::decode_infer_result(&self.jobs.result_blob(job_id)?)?;
        let mut masker = self.masker(&job_subject(&rec));
        rows.iter_mut().for_each(|r| masker.apply(&mut r.ko));
        Ok(rows)
    }

    /// M7b — a predict job's merged property map.
    pub fn predict_job_result(&self, job_id: u64) -> KResult<PropertyMap> {
        let rec = self.jobs.record(job_id)?;
        if rec.kind != JobKind::Predict {
            return Err(KError::UnsupportedOperation(format!(
                "job {job_id} is a {:?} job, not a predict job",
                rec.kind
            )));
        }
        let (mut merged, ty) = crate::jobs::decode_predict_result(&self.jobs.result_blob(job_id)?)?;
        // a finished job answers under the rules in force now
        let mut masker = self.masker(&job_subject(&rec));
        let tenant = rec.subject_tenant.as_deref();
        merged.retain(|key, _| {
            key == "predicted_from_count" || !masker.query_hides(tenant, ty.as_deref(), key)
        });
        Ok(merged)
    }

    /// cb003 — the ONLY bridge from Class B to Class A (§7 Determinism Law):
    /// commit the job's claims through the normal remember path, stamped
    /// origin=Reason (the kernel stamps epistemic=Inferred, authority and
    /// scope by origin). Per-claim idempotency keys make a repeated
    /// approval exact-once.
    pub fn approve_job(&self, job_id: u64) -> KResult<Vec<Remembered>> {
        let rec = self.jobs.record(job_id)?;
        if rec.kind != JobKind::Reason {
            return Err(KError::UnsupportedOperation(format!(
                "job {job_id} is a {:?} job, not a reason job",
                rec.kind
            )));
        }
        if rec.status != JobStatus::Completed {
            return Err(KError::UnsupportedOperation(format!(
                "job {job_id} is {:?} — only completed jobs can be approved",
                rec.status
            )));
        }
        let claims = crate::jobs::decode_reason_result(&self.jobs.result_blob(job_id)?)?;
        let mut out = Vec::with_capacity(claims.len());
        for (i, c) in claims.iter().enumerate() {
            out.push(self.remember(RememberRequest {
                context: KnowledgeContext::new(Subject::with_roles("kernel-reason", &["admin"])),
                koid: None,
                expected_version: None,
                idempotency_key: Some(format!("job-{job_id}-{i}")),
                metadata: c.metadata.clone(),
                properties: c.properties.clone(),
                semantic: None,
                relationships: vec![],
                security: None,
                extensions: ExtensionMap::new(),
                origin: Origin::Reason,
                note: Some(format!("approved Class-B claim from job {job_id}")),
                referential_policy: ReferentialPolicy::Permissive,
            })?);
        }
        Ok(out)
    }

    /// M7 test hooks: admission bound (cb002) and worker park (cb002/cb004).
    pub fn set_max_running_jobs(&self, n: usize) {
        self.jobs.set_max_running(n);
    }
    pub fn set_job_park_ms(&self, ms: u64) {
        self.jobs.set_park_ms(ms);
    }

    // ---- Class-B computations (job workers only; never public) ------------

    /// The reason computation: scan objects matching the rule's conditions
    /// and produce provenance-tagged claims with `origin=Reason`. Class B —
    /// nothing here touches the Class-A store. P5-M20 (job004): the scan
    /// runs under the CALLER's context — a tenant-scoped caller sees only
    /// its tenant's objects (the claim shape is unchanged).
    pub(crate) fn run_reason(
        &self,
        subject: &Subject,
        rule_type: &str,
        rule_props: &PropertyMap,
    ) -> KResult<Vec<KnowledgeObject>> {
        let candidates = self.scan_by_type(subject, rule_type)?;
        let mut claims = Vec::new();
        for ko in candidates {
            let mut match_count = 0usize;
            for (key, expected) in rule_props {
                if let Some(v) = ko.properties.get(key) {
                    if v == expected {
                        match_count += 1;
                    }
                }
            }
            if match_count == rule_props.len() && !rule_props.is_empty() {
                let mut claim_props = ko.properties.clone();
                claim_props.insert("reasoned_from".into(), Value::Text(ko.koid.to_hex()));
                claims.push(KnowledgeObject {
                    koid: KOID::ZERO,
                    version: 0,
                    commit_ts: 0,
                    metadata: Metadata {
                        type_name: format!("{}-claim", rule_type),
                        /* T-66: a scoped caller's created object is confined to its tenant */
                        tenant: subject.tenant.clone(),
                        schema_version: 1,
                        tags: vec!["reasoned".into()],
                    },
                    properties: claim_props,
                    semantic: None,
                    relationships: vec![],
                    event_refs: vec![],
                    security: SecurityDescriptor {
                        owner: "kernel-reason".into(),
                        acl: vec![],
                        classification: None,
                    },
                    lifecycle: Lifecycle {
                        state: LifecycleState::Draft,
                        origin: Origin::Reason,
                    },
                    extensions: ExtensionMap::new(),
                });
            }
        }
        Ok(claims)
    }

    /// The infer computation: similarity matching against the committed
    /// store. Returns scored rows with provenance.
    pub(crate) fn run_infer(
        &self,
        subject: &Subject,
        type_name: &str,
        similarity_text: &str,
    ) -> KResult<Vec<ScoredKO>> {
        self.find_similar(SimilarityQuery {
            context: subject.clone().into(),
            filter: Some(PropertyFilter {
                type_name: Some(type_name.to_string()),
                required: vec![],
            }),
            text: Some(similarity_text.to_string()),
            vector: None,
            embedding_model: None,
            k: 10,
            fusion: Fusion::TextOnly,
        })
    }

    /// The predict computation: merge the top-k most similar objects'
    /// properties.
    pub(crate) fn run_predict(
        &self,
        subject: &Subject,
        type_name: &str,
        target_props: &PropertyMap,
        k: usize,
    ) -> KResult<PropertyMap> {
        let text: String = target_props
            .values()
            .map(|v| match v {
                Value::Text(s) => s.clone(),
                other => format!("{:?}", other),
            })
            .collect::<Vec<_>>()
            .join(" ");
        let similar = self.run_infer(subject, type_name, &text)?;
        let mut merged = PropertyMap::new();
        for scored in similar.iter().take(k) {
            for (key, val) in &scored.ko.properties {
                if !merged.contains_key(key) {
                    merged.insert(key.clone(), val.clone());
                }
            }
        }
        merged.insert(
            "predicted_from_count".into(),
            Value::Int(similar.len() as i64),
        );
        Ok(merged)
    }
}

/// The subject part of a job's input hash.
/// The subject a job ran under, as its record keeps it.
fn job_subject(rec: &crate::jobs::JobRecord) -> Subject {
    Subject::scoped(
        rec.subject_name.clone(),
        rec.subject_roles.clone(),
        rec.subject_tenant.clone(),
    )
}

fn enc_subject(e: &mut Enc, subject: &Subject) {
    e.str(&subject.name);
    e.u32(subject.roles.len() as u32);
    for r in &subject.roles {
        e.str(r);
    }
    e.opt_str(subject.tenant.as_deref());
}

/// AG-22: the default relevance/novelty split for [`mmr_rerank`].
pub const MMR_LAMBDA: f64 = 0.7;

/// AG-22: greedy MMR over an oversampled candidate list — pick at most
/// `k` hits by the best trade-off between relevance (score, normalized
/// to the top hit) and novelty (1 − max token-Jaccard to the already
/// picked). Pure reorder: scores are never invented. `lambda` 1.0
/// collapses to score order; 0.0 to pure novelty.
pub fn mmr_rerank(hits: Vec<ScoredKO>, k: usize, lambda: f64) -> Vec<ScoredKO> {
    // shortcut: the novelty signal is the index's own token view
    // (Jaccard on ko_text), not embedding cosine — the vector index
    // does not expose stored vectors; upgrade when the AG-61 eval
    // shows diversity still lacking.
    let lambda = lambda.clamp(0.0, 1.0);
    if k == 0 || hits.is_empty() {
        return Vec::new();
    }
    let top = hits.iter().map(|h| h.score as f64).fold(0.0f64, f64::max);
    let mut remaining: Vec<ScoredKO> = hits;
    let mut picked: Vec<ScoredKO> = Vec::new();
    while picked.len() < k && !remaining.is_empty() {
        let mut best = 0usize;
        let mut best_v = f64::NEG_INFINITY;
        for (i, h) in remaining.iter().enumerate() {
            let rel = if top > 0.0 { h.score as f64 / top } else { 0.0 };
            let novel = picked
                .iter()
                .map(|p| jaccard(&tokenize(&ko_text(&p.ko)), &tokenize(&ko_text(&h.ko))) as f64)
                .fold(0.0f64, f64::max);
            let v = lambda * rel - (1.0 - lambda) * novel;
            if v > best_v {
                best_v = v;
                best = i;
            }
        }
        picked.push(remaining.remove(best));
    }
    picked
}

/// An independently-verifiable proof bundle (MRFC-0011 §6.7).
#[derive(Clone, Debug)]
pub struct OfflineProof {
    pub abi_version: u32,
    pub journal_seq: u64,
    pub head_audit_hash: [u8; 32],
    pub events: Vec<KnowledgeEvent>,
}

// ---------------------------------------------------------------------------
// Scoring helpers now live in `crate::index`. Re-export here for the legacy
// unit tests in this module until those tests migrate to the index module.
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) use crate::knowledge::scoring::cosine; // jaccard/tokenize: file-scope import (line 32)

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

/// The proposal property naming the review policy in force when the proposal was made.
pub(crate) const PROPOSAL_POLICY: &str = "governance_policy";

/// The decision or certification property naming each piece of evidence's pinned version.
pub(crate) const EVIDENCE_VERSIONS: &str = "evidence_versions";

fn evidence_changed(koid: Option<&KOID>) -> KError {
    crate::knowledge::ontology::diagnostic_at("ONT-GOV-010", koid, "record")
}

#[cfg(test)]
thread_local! {
    /// Runs once, on this thread, right after a publication commits and before its result is built.
    /// Runs once, on this thread, after a publication's evidence is checked and before it commits.
    pub(crate) static BEFORE_PUBLICATION_COMMIT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static AFTER_PUBLICATION_COMMIT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Field ciphertext from before governed writes left in live governed heads (see
/// [`Kernel::legacy_ciphertext`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LegacyCiphertext {
    /// Legacy ontologies: the migration republishes them and the DEK roll waits for them.
    pub ontologies: Vec<KOID>,
    /// Other governed records with legacy ciphertext: readable by id under
    /// `[encryption.legacy_decrypt]`, kept under a retained generation; nothing waits for them.
    pub other: Vec<KOID>,
    /// Governed records with a value that starts like field ciphertext but that no retained key
    /// opens: left as they are, reported only.
    pub unopened: Vec<KOID>,
}

/// The tenants whose key a write before governed writes could have used for `ko`: its own, then
/// the default one a tenant-less caller encrypted under.
fn legacy_tenants(ko: &KnowledgeObject) -> Vec<String> {
    match &ko.metadata.tenant {
        Some(t) if t != "default" => vec![t.clone(), "default".into()],
        _ => vec!["default".into()],
    }
}

/// A governed record's legacy fields: each top-level value a retained key opens, with its
/// plaintext, and whether some other value starts like field ciphertext but opens under none.
fn legacy_fields(fc: &FieldCrypto, ko: &KnowledgeObject) -> (Vec<(String, Value)>, bool) {
    let tenants = legacy_tenants(ko);
    let tenants: Vec<&str> = tenants.iter().map(String::as_str).collect();
    let mut opened = Vec::new();
    let mut unopened = false;
    for (field, v) in &ko.properties {
        let Value::Bytes(b) = v else { continue };
        if b.first() != Some(&0x01) {
            continue;
        }
        match fc.open_field(&tenants, field, b) {
            Some(plain) => opened.push((field.clone(), plain)),
            None => unopened = true,
        }
    }
    (opened, unopened)
}

/// A registry writer must not turn caller-built properties into trusted provenance. The server
/// additionally checks the scope's allow-list and tests the live connector before calling it.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct KernelSourceConfig {
    name: String,
    kind: String,
    #[serde(default)]
    url_env: String,
    #[serde(default)]
    url_file: Option<String>,
    database: Option<String>,
    tenant: Option<String>,
    sample_limit: u64,
    max_containers: u64,
    timeout_secs: u64,
    import_max_rows: u64,
    profile_max_bytes: u64,
    exclude: BTreeMap<String, Vec<String>>,
    reveal: BTreeMap<String, Vec<String>>,
    admit_reserved: BTreeMap<String, Vec<String>>,
}

fn source_registration_looks_secret(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.contains("://")
        || s.split_once('@').is_some_and(|(user, _)| {
            user.rfind(':').is_some_and(|colon| {
                user.rfind(['/', '\\'])
                    .is_none_or(|separator| colon > separator)
            })
        })
        || [
            "password=",
            "passwd=",
            "pwd=",
            "secret=",
            "token=",
            "apikey=",
            "api_key=",
        ]
        .iter()
        .any(|word| lower.contains(word))
}

fn validate_source_registration_properties(
    subject: &Subject,
    name: &str,
    props: &PropertyMap,
) -> KResult<()> {
    use sha2::{Digest, Sha256};
    let bad = || KError::InvalidObject("invalid source registration properties".into());
    const KEYS: [&str; 9] = [
        "name",
        "kind",
        "connection",
        "config",
        "state",
        "operation",
        "actor",
        "fingerprint",
        "schema_version",
    ];
    if props.len() != KEYS.len() || props.keys().any(|key| !KEYS.contains(&key.as_str())) {
        return Err(bad());
    }
    let get = |key| match props.get(key) {
        Some(Value::Text(value)) => Some(value.as_str()),
        _ => None,
    };
    let kind = get("kind").ok_or_else(bad)?;
    if get("name") != Some(name)
        || !["postgres", "mongodb", "neo4j", "sqlite", "clickhouse"].contains(&kind)
        || get("actor") != Some(subject.name.as_str())
        || source_registration_looks_secret(&subject.name)
        || !matches!(props.get("schema_version"), Some(Value::Int(1)))
    {
        return Err(bad());
    }
    let state = get("state").ok_or_else(bad)?;
    let operation = get("operation").ok_or_else(bad)?;
    if !matches!(
        (state, operation),
        ("active", "register" | "update") | ("removed", "remove")
    ) {
        return Err(bad());
    }
    let connection = get("connection").ok_or_else(bad)?;
    let env = connection.strip_prefix("env:").filter(|word| {
        word.len() <= 128
            && word
                .bytes()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
            && word.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
    });
    let file = connection.strip_prefix("file:").filter(|path| {
        path.len() <= 4096
            && !path.chars().any(char::is_control)
            && std::path::Path::new(path).is_absolute()
            && !path
                .split(['/', '\\'])
                .any(|part| part == "." || part == "..")
    });
    if (env.is_none() && file.is_none()) || source_registration_looks_secret(connection) {
        return Err(bad());
    }
    let config = get("config")
        .filter(|s| s.len() <= 8 << 20)
        .ok_or_else(bad)?;
    let cfg: KernelSourceConfig = serde_json::from_str(config).map_err(|_| bad())?;
    if cfg.name != name
        || cfg.kind != kind
        || cfg.tenant.is_some()
        || (env.is_none() && !cfg.url_env.is_empty())
        || (env.is_some() && Some(cfg.url_env.as_str()) != env)
        || cfg.url_file.as_deref() != file
    {
        return Err(bad());
    }
    let plain =
        |s: &str| !s.is_empty() && s.chars().count() <= 128 && !s.chars().any(char::is_control);
    if cfg
        .database
        .as_deref()
        .is_some_and(|d| !plain(d) || source_registration_looks_secret(d))
    {
        return Err(bad());
    }
    if cfg.database.is_none() && ["mongodb", "clickhouse"].contains(&kind) {
        return Err(bad());
    }
    for (value, max) in [
        (cfg.sample_limit, 10_000),
        (cfg.max_containers, 100_000),
        (cfg.timeout_secs, 600),
        (cfg.import_max_rows, 100_000_000),
        (cfg.profile_max_bytes, 64 << 20),
    ] {
        if !(1..=max).contains(&value) {
            return Err(bad());
        }
    }
    for map in [&cfg.exclude, &cfg.reveal, &cfg.admit_reserved] {
        let mut count = map.len();
        if count > 10_000 {
            return Err(bad());
        }
        for (container, columns) in map {
            if !plain(container) || source_registration_looks_secret(container) {
                return Err(bad());
            }
            count = count.saturating_add(columns.len());
            if count > 10_000
                || columns
                    .iter()
                    .any(|v| !plain(v) || source_registration_looks_secret(v))
            {
                return Err(bad());
            }
        }
    }
    let digest = Sha256::digest(config.as_bytes());
    let fingerprint: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    if get("fingerprint") != Some(fingerprint.as_str()) {
        return Err(bad());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::store::MemoryEngine;
    use sha2::Digest;
    use std::collections::BTreeMap;

    #[test]
    fn source_secret_shape_keeps_windows_paths_but_rejects_domain_user_credentials() {
        assert!(!source_registration_looks_secret(
            r"file:C:\sources\dir@name\crm.url"
        ));
        assert!(source_registration_looks_secret(
            r"DOMAIN\user:password@host"
        ));
    }

    fn source_props(name: &str, state: &str, operation: &str) -> PropertyMap {
        let config = serde_json::json!({
            "name": name, "kind": "sqlite", "url_env": "SRC_REG_TEST", "database": null,
            "tenant": null, "sample_limit": 100, "max_containers": 500,
            "timeout_secs": 15, "import_max_rows": 10000, "profile_max_bytes": 1048576,
            "exclude": {}, "reveal": {}, "admit_reserved": {},
        })
        .to_string();
        let digest = sha2::Sha256::digest(config.as_bytes());
        let fingerprint: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
        let mut props = PropertyMap::new();
        for (key, value) in [
            ("name", name),
            ("kind", "sqlite"),
            ("connection", "env:SRC_REG_TEST"),
            ("config", config.as_str()),
            ("state", state),
            ("operation", operation),
            ("actor", "ops"),
            ("fingerprint", fingerprint.as_str()),
        ] {
            props.insert(key.into(), Value::Text(value.into()));
        }
        props.insert("schema_version".into(), Value::Int(1));
        props
    }

    fn kernel() -> (Kernel, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new(1_000));
        let k = Kernel::open(Arc::new(MemoryEngine::new()), clock.clone(), 42).unwrap();
        (k, clock)
    }

    fn meta(t: &str) -> Metadata {
        Metadata {
            type_name: t.into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        }
    }

    /// AIKOQL-001: a source registration's check runs under the commit lock, so no write can
    /// commit between it and the registration; a refusing check stores nothing.
    #[test]
    fn a_registration_check_runs_under_the_commit_lock_and_a_refusal_stores_nothing() {
        let (k, _) = kernel();
        let admin = Subject::with_roles("ops", &["admin"]);
        let props = |name: &str| source_props(name, "active", "register");
        let held = std::cell::Cell::new(false);
        k.write_source_registration_checked(&admin, "crm", 0, props("crm"), &|| {
            held.set(k.pipe.try_lock().is_err());
            Ok(())
        })
        .unwrap();
        let trusted = crate::knowledge::governance::source_registration_koid(None, "crm");
        assert_eq!(
            k.source_registration_trust_version(&trusted).unwrap(),
            Some(1)
        );
        assert_eq!(
            k.active_source_registration_page(None, None, 10)
                .unwrap()
                .koids,
            vec![trusted]
        );
        let removed = source_props("crm", "removed", "remove");
        k.write_source_registration_checked(&admin, "crm", 1, removed, &|| Ok(()))
            .unwrap();
        assert!(k
            .active_source_registration_page(None, None, 10)
            .unwrap()
            .koids
            .is_empty());
        assert!(held.get(), "the check ran while the commit lock was held");
        // a write every other check accepts: only the guard refuses it
        let ran = std::cell::Cell::new(false);
        let refused =
            k.write_source_registration_checked(&admin, "crm2", 0, props("crm2"), &|| {
                ran.set(true);
                Err(KError::InvalidObject("mapped".into()))
            });
        assert!(ran.get(), "the guard ran");
        assert!(
            matches!(&refused, Err(KError::InvalidObject(m)) if m == "mapped"),
            "the guard's refusal: {refused:?}"
        );
        let koid = crate::knowledge::governance::source_registration_koid(None, "crm2");
        assert_eq!(k.source_registration_trust_version(&koid).unwrap(), None);
        assert!(matches!(
            k.get(KnowledgeContext::from(admin.clone()), &koid),
            Err(KError::NotFound(_))
        ));
    }

    #[test]
    fn a_foreign_object_at_the_predictable_registration_id_cannot_block_a_tenant() {
        let (k, _) = kernel();
        let wanted = crate::knowledge::governance::source_registration_koid(Some("acme"), "crm");
        let foreign = Subject::with_roles("other", &["admin"]).in_tenant("other");
        let mut req = RememberRequest::create(
            foreign.clone(),
            Metadata {
                type_name: "Note".into(),
                tenant: Some("other".into()),
                schema_version: 1,
                tags: vec![],
            },
        );
        req.koid = Some(wanted);
        req.expected_version = Some(0);
        k.remember(req).unwrap();
        let admin = Subject::with_roles("ops", &["admin"]).in_tenant("acme");
        let props = source_props("crm", "active", "register");
        let reg = k
            .write_source_registration_checked(&admin, "crm", 0, props, &|| Ok(()))
            .unwrap();
        assert_ne!(reg.koid, wanted);
        assert_eq!(
            k.source_registration_name_koid(Some("acme"), "crm")
                .unwrap(),
            Some(reg.koid)
        );
        let keys = k.repo.engine().scan_page(b"srname/", None, 10).unwrap();
        assert_eq!(keys.len(), 1);
        assert!(!keys[0].0.windows(3).any(|w| w == b"crm"));
        assert_eq!(
            k.get(KnowledgeContext::from(foreign), &wanted)
                .unwrap()
                .metadata
                .type_name,
            "Note"
        );
        assert_eq!(
            k.active_source_registration_page(Some("acme"), None, 10)
                .unwrap()
                .koids,
            vec![reg.koid]
        );
    }

    #[test]
    fn a_source_writer_cannot_retype_an_unrelated_same_tenant_head() {
        let (k, _) = kernel();
        let wanted = crate::knowledge::governance::source_registration_koid(Some("acme"), "crm");
        let admin = Subject::with_roles("ops", &["admin"]).in_tenant("acme");
        let mut req = RememberRequest::create(
            admin.clone(),
            Metadata {
                type_name: "Note".into(),
                tenant: Some("acme".into()),
                schema_version: 1,
                tags: vec![],
            },
        );
        req.koid = Some(wanted);
        req.expected_version = Some(0);
        req.properties
            .insert("name".into(), Value::Text("crm".into()));
        k.remember(req).unwrap();
        let props = source_props("crm", "active", "register");
        assert!(k
            .write_source_registration_checked(&admin, "crm", 1, props.clone(), &|| Ok(()))
            .is_err());
        let reg = k
            .write_source_registration_checked(&admin, "crm", 0, props, &|| Ok(()))
            .unwrap();
        assert_ne!(reg.koid, wanted);
        assert_eq!(
            k.get(KnowledgeContext::from(admin), &wanted)
                .unwrap()
                .metadata
                .type_name,
            "Note"
        );
    }

    #[test]
    fn a_source_writer_refuses_caller_built_literal_credentials_and_config_mismatch() {
        let (k, _) = kernel();
        let admin = Subject::with_roles("ops", &["admin"]);
        let id = crate::knowledge::governance::source_registration_koid(None, "crm");
        let mut literal = source_props("crm", "active", "register");
        literal.insert(
            "connection".into(),
            Value::Text("postgres://user:secret@db".into()),
        );
        assert!(k
            .write_source_registration_checked(&admin, "crm", 0, literal, &|| Ok(()))
            .is_err());
        let mut mismatch = source_props("crm", "active", "register");
        mismatch.insert("connection".into(), Value::Text("env:OTHER".into()));
        assert!(k
            .write_source_registration_checked(&admin, "crm", 0, mismatch, &|| Ok(()))
            .is_err());
        let mut hidden = source_props("crm", "active", "register");
        let mut cfg: serde_json::Value = match hidden.get("config") {
            Some(Value::Text(s)) => serde_json::from_str(s).unwrap(),
            _ => panic!("test config"),
        };
        cfg["database"] = serde_json::json!("postgres://user:secret@db");
        let config = cfg.to_string();
        let digest = sha2::Sha256::digest(config.as_bytes());
        hidden.insert("config".into(), Value::Text(config));
        hidden.insert(
            "fingerprint".into(),
            Value::Text(digest[..8].iter().map(|b| format!("{b:02x}")).collect()),
        );
        assert!(k
            .write_source_registration_checked(&admin, "crm", 0, hidden, &|| Ok(()))
            .is_err());
        let mut nested = source_props("crm", "active", "register");
        let mut cfg: serde_json::Value = match nested.get("config") {
            Some(Value::Text(s)) => serde_json::from_str(s).unwrap(),
            _ => panic!("test config"),
        };
        cfg["exclude"] = serde_json::json!({"password=secret": ["field"]});
        let config = cfg.to_string();
        let digest = sha2::Sha256::digest(config.as_bytes());
        nested.insert("config".into(), Value::Text(config));
        nested.insert(
            "fingerprint".into(),
            Value::Text(digest[..8].iter().map(|b| format!("{b:02x}")).collect()),
        );
        assert!(k
            .write_source_registration_checked(&admin, "crm", 0, nested, &|| Ok(()))
            .is_err());
        let mut escaped = source_props("crm", "active", "register");
        let old = match escaped.get("config") {
            Some(Value::Text(s)) => s.clone(),
            _ => panic!("test config"),
        };
        let config = old.replacen(
            "\"database\":null",
            "\"database\":\"postgres\\u003a//user:secret@db\"",
            1,
        );
        let digest = sha2::Sha256::digest(config.as_bytes());
        escaped.insert("config".into(), Value::Text(config));
        escaped.insert(
            "fingerprint".into(),
            Value::Text(digest[..8].iter().map(|b| format!("{b:02x}")).collect()),
        );
        assert!(k
            .write_source_registration_checked(&admin, "crm", 0, escaped, &|| Ok(()))
            .is_err());
        let mut duplicate = source_props("crm", "active", "register");
        let old = match duplicate.get("config") {
            Some(Value::Text(s)) => s.clone(),
            _ => panic!("test config"),
        };
        let config = old.replacen('{', "{\"name\":\"wrong\",", 1);
        let digest = sha2::Sha256::digest(config.as_bytes());
        duplicate.insert("config".into(), Value::Text(config));
        duplicate.insert(
            "fingerprint".into(),
            Value::Text(digest[..8].iter().map(|b| format!("{b:02x}")).collect()),
        );
        assert!(k
            .write_source_registration_checked(&admin, "crm", 0, duplicate, &|| Ok(()))
            .is_err());
        assert_eq!(k.source_registration_trust_version(&id).unwrap(), None);
        assert!(matches!(
            k.get(KnowledgeContext::from(admin), &id),
            Err(KError::NotFound(_))
        ));
    }

    #[test]
    fn hlc_is_monotonic_under_same_and_regressing_clock() {
        let h = Hlc::new();
        let c = ManualClock::new(100);
        let a = h.now(&c);
        let b = h.now(&c);
        assert!(b > a);
        c.set(1); // regression
        let d = h.now(&c);
        assert!(d > b);
    }

    // --- P4-M7 (TDD-TIME-001) — time001: the six HLC property groups. ---

    /// (1) Clock rollback: the packed value keeps moving forward.
    #[test]
    fn time001_rollback_keeps_timestamps_forward() {
        let h = Hlc::new();
        let c = ManualClock::new(500);
        let a = h.now(&c);
        c.set(1); // wall clock regresses
        let b = h.now(&c);
        assert!(b > a, "regression must not move timestamps backwards");
    }

    /// (2) Same-ms commits: each now() bumps the counter.
    #[test]
    fn time001_same_ms_commits_bump_the_counter() {
        let h = Hlc::new();
        let c = ManualClock::new(700);
        let a = h.now(&c);
        let b = h.now(&c);
        assert_eq!(a >> 16, 700, "ms component comes from the clock");
        assert_eq!(b, a + 1, "counter increments within the same ms");
    }

    /// (3) Restart: starting_at(seed) keeps every new timestamp above the
    /// journal head, even when the wall clock reads behind the seed.
    #[test]
    fn time001_restart_reseeds_above_the_journal_head() {
        let seed = (900u64 << 16) | 0xFFFF;
        let h = Hlc::starting_at(seed);
        let c = ManualClock::new(900); // clock == seed's ms
        let a = h.now(&c);
        assert!(
            a > seed,
            "first post-restart timestamp exceeds the journal head"
        );
        let c2 = ManualClock::new(50); // clock far behind the seed
        let b = h.now(&c2);
        assert!(b > a, "behind-seed clocks keep the sequence monotone");
    }

    /// (4) Max counter: at 0xFFFF within one ms the counter exhausts and
    /// the value steps into the next ms slot (the documented overflow —
    /// forward, monotone, never backwards).
    #[test]
    fn time001_max_counter_overflows_forward_one_ms() {
        let h = Hlc::starting_at((1000u64 << 16) | 0xFFFF);
        let c = ManualClock::new(1000); // frozen at the same ms
        let a = h.now(&c);
        assert_eq!(a, 1001u64 << 16, "0xFFFF + 1 steps into ms+1");
        assert!(
            a > (1000u64 << 16) | 0xFFFF,
            "overflow never steps backwards"
        );
    }

    /// (5) Concurrent writers: with a frozen clock the mutex-serialized
    /// counter never resets — every value issued is distinct.
    #[test]
    fn time001_concurrent_writers_issue_distinct_timestamps() {
        let h = Arc::new(Hlc::starting_at(0));
        let c = Arc::new(ManualClock::new(42)); // frozen: counter path only
        let out = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let h = h.clone();
            let c = c.clone();
            let out = out.clone();
            handles.push(std::thread::spawn(move || {
                let mut mine = Vec::new();
                for _ in 0..250 {
                    mine.push(h.now(&*c));
                }
                for w in mine.windows(2) {
                    assert!(w[1] > w[0], "each writer's own sequence is monotone");
                }
                out.lock().unwrap().extend(mine);
            }));
        }
        for j in handles {
            j.join().unwrap();
        }
        let mut all = out.lock().unwrap().clone();
        all.sort_unstable();
        all.dedup();
        assert_eq!(
            all.len(),
            2000,
            "the frozen-ms counter never resets under contention"
        );
    }

    /// (6) Determinism: the same clock script yields the same timestamp
    /// sequence (conformance-replay requirement).
    #[test]
    fn time001_determinism_same_clock_script_same_timestamps() {
        let script = || {
            let h = Hlc::new();
            let c = ManualClock::new(5);
            let mut ts = Vec::new();
            for _ in 0..3 {
                ts.push(h.now(&c));
            }
            c.set(9);
            ts.push(h.now(&c));
            c.set(2); // regression
            ts.push(h.now(&c));
            ts
        };
        assert_eq!(
            script(),
            script(),
            "replay must reproduce timestamps exactly"
        );
    }

    #[test]
    fn create_then_head_and_snapshot_reads() {
        let (k, clock) = kernel();
        let alice = Subject::new("alice");
        let r = k
            .remember(RememberRequest::create(alice.clone(), meta("fact")))
            .unwrap();
        assert_eq!(r.version, 1);
        let head = k.get(&alice, &r.koid).unwrap();
        assert_eq!(head.version, 1);
        assert_eq!(head.lifecycle.state, LifecycleState::Draft);

        let snap = k.snapshot();
        clock.tick(5);
        let mut req = RememberRequest::update(alice.clone(), r.koid, meta("fact"));
        req.properties.insert("n".into(), Value::Int(2));
        k.remember(req).unwrap();
        let old = k.get_at(&alice, &r.koid, snap).unwrap();
        assert_eq!(old.version, 1);
        let new = k.get(&alice, &r.koid).unwrap();
        assert_eq!(new.version, 2);
    }

    #[test]
    fn source_schema_page_seeks_and_crosses_tombstones() {
        let (k, _) = kernel();
        let admin = Subject::with_roles("source-discovery", &["admin"]).internal();
        let fixed = SecurityDescriptor {
            owner: "system".into(),
            acl: vec![],
            classification: None,
        };
        let mut create = RememberRequest::create(admin.clone(), meta("aikoql:source-table"));
        create.security = Some(fixed.clone());
        create
            .properties
            .insert("source".into(), Value::Text("crm".into()));
        create
            .properties
            .insert("name".into(), Value::Text("customers".into()));
        let grant = SourceSchemaGrant::for_connector();
        let created = k.remember_source_schema(create, &grant).unwrap();
        let operator = Subject::with_roles("operator", &["admin"]);
        assert!(
            k.is_recorded_source_for_delete(&operator, &created.koid)
                .unwrap(),
            "recorded source replay must take the connector erase path"
        );
        for i in 2..=1001 {
            let mut req =
                RememberRequest::update(admin.clone(), created.koid, meta("aikoql:source-table"));
            req.properties.insert("n".into(), Value::Int(i));
            req.properties
                .insert("source".into(), Value::Text("crm".into()));
            req.properties
                .insert("name".into(), Value::Text("customers".into()));
            req.security = Some(fixed.clone());
            k.remember_source_schema(req, &grant).unwrap();
        }
        let (first, cursor) = k
            .source_schema_history_page(&admin, &created.koid, None, 20)
            .unwrap();
        assert_eq!(first.len(), 20);
        assert_eq!(first[0].1.version, 1001);
        assert_eq!(first[19].1.version, 982);
        let (second, _) = k
            .source_schema_history_page(&admin, &created.koid, cursor, 20)
            .unwrap();
        assert_eq!(second[0].1.version, 981);
        k.forget_source_schema(
            &admin,
            &created.koid,
            ForgetMode::Tombstone,
            None,
            None,
            &grant,
        )
        .unwrap();
        let (after_delete, cursor) = k
            .source_schema_history_page(&admin, &created.koid, None, 2)
            .unwrap();
        assert_eq!(after_delete.len(), 1);
        assert_eq!(after_delete[0].1.version, 1001);
        let (older, _) = k
            .source_schema_history_page(&admin, &created.koid, cursor, 2)
            .unwrap();
        assert_eq!(older[0].1.version, 1000);
    }

    #[test]
    fn source_schema_page_refuses_nonuniform_or_non_source_history() {
        let (k, _clock) = kernel();
        let admin = Subject::with_roles("source-discovery", &["admin"]).internal();
        let mut forged = RememberRequest::create(admin.clone(), meta("aikoql:source-table"));
        forged.security = Some(SecurityDescriptor {
            owner: "system".into(),
            acl: vec![AclEntry {
                principal: "bob".into(),
                action: Action::Read,
                effect: Effect::Allow,
            }],
            classification: None,
        });
        assert!(matches!(k.remember(forged), Err(KError::InvalidObject(_))));
        let fact = k
            .remember(RememberRequest::create(admin.clone(), meta("fact")))
            .unwrap();
        assert!(matches!(
            k.source_schema_history_page(&admin, &fact.koid, None, 1),
            Err(KError::InvalidObject(_))
        ));
    }

    #[test]
    fn source_schema_head_cannot_be_versioned_by_background_enrichment() {
        let (k, _) = kernel();
        let admin = Subject::with_roles("source-discovery", &["admin"]).internal();
        let mut req = RememberRequest::create(admin.clone(), meta("aikoql:source-table"));
        req.properties
            .insert("source".into(), Value::Text("crm".into()));
        req.properties
            .insert("name".into(), Value::Text("customers".into()));
        req.security = Some(SecurityDescriptor {
            owner: "system".into(),
            acl: vec![],
            classification: None,
        });
        let created = k
            .remember_source_schema(req, &SourceSchemaGrant::for_connector())
            .unwrap();
        let block = SemanticBlock {
            embedding_model: Some("mock".into()),
            embedding: Some(vec![0.1]),
            confidence: None,
            source: Some("semantic-engine".into()),
            summary: None,
        };
        assert!(matches!(
            k.attach_semantic(&admin, created.koid, block, Some(1)),
            Err(KError::InvalidObject(_))
        ));
        assert!(matches!(
            k.refresh_salience(&admin, &created.koid, 1, 1000),
            Err(KError::InvalidObject(_))
        ));
        assert_eq!(k.get(&admin, &created.koid).unwrap().version, 1);
    }

    #[test]
    fn source_schema_history_rejects_background_enrichment() {
        let (k, _) = kernel();
        let service = Subject::with_roles("source-discovery", &["admin"]).internal();
        let mut create = RememberRequest::create(service.clone(), meta("aikoql:source-table"));
        create.security = Some(SecurityDescriptor {
            owner: "system".into(),
            acl: vec![],
            classification: None,
        });
        create
            .properties
            .insert("source".into(), Value::Text("crm".into()));
        create
            .properties
            .insert("name".into(), Value::Text("customers".into()));
        let id = k
            .remember_source_schema(create, &SourceSchemaGrant::for_connector())
            .unwrap()
            .koid;
        let mut enriched = RememberRequest::update(
            Subject::with_roles("semantic-engine", &["admin"]),
            id,
            meta("aikoql:source-table"),
        );
        enriched.properties = k.get(&service, &id).unwrap().properties;
        enriched.semantic = Some(SemanticBlock {
            embedding_model: Some("legacy".into()),
            embedding: Some(vec![0.1]),
            confidence: None,
            source: Some("semantic-engine".into()),
            summary: None,
        });
        assert!(matches!(
            k.remember(enriched),
            Err(KError::InvalidObject(_))
        ));
        let (versions, _) = k
            .source_schema_history_page(&service, &id, None, 2)
            .unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].1.version, 1);
    }

    #[test]
    fn legacy_source_table_rows_require_connector_rediscovery() {
        let store = Arc::new(MemoryEngine::new());
        let clock = Arc::new(ManualClock::new(1_000));
        let k = Kernel::open(store.clone(), clock.clone(), 42).unwrap();
        let service = Subject::with_roles("source-discovery", &["admin"]).internal();
        let mut authentic = RememberRequest::create(service.clone(), meta("aikoql:source-table"));
        authentic
            .properties
            .insert("source".into(), Value::Text("crm".into()));
        authentic
            .properties
            .insert("name".into(), Value::Text("customers".into()));
        authentic.security = Some(SecurityDescriptor {
            owner: "system".into(),
            acl: vec![],
            classification: None,
        });
        let grant = SourceSchemaGrant::for_connector();
        let id = k.remember_source_schema(authentic, &grant).unwrap().koid;
        k.forget_source_schema(&service, &id, ForgetMode::Tombstone, Some(1), None, &grant)
            .unwrap();
        let admin = Subject::with_roles("caller", &["admin"]);
        let mut forged = RememberRequest::create(admin, meta("aikoql:source-table"));
        forged
            .properties
            .insert("source".into(), Value::Text("crm".into()));
        forged.security = Some(SecurityDescriptor {
            owner: "system".into(),
            acl: vec![],
            classification: None,
        });
        assert!(matches!(k.remember(forged), Err(KError::InvalidObject(_))));
        let mut legacy = WriteBatch::new();
        legacy.del(b"meta/source_table_trusted_index".to_vec());
        legacy.del([b"ssauth/".as_slice(), id.as_bytes()].concat());
        for (key, _) in store.scan(b"stable/").unwrap() {
            legacy.del(key);
        }
        store.write_batch(&legacy).unwrap();
        drop(k);
        let reopened = Kernel::open(store, clock, 99).unwrap();
        let page = reopened
            .source_table_koids_page(None, "crm", None, 10)
            .unwrap();
        assert!(page.koids.is_empty());
        assert!(matches!(
            reopened.source_schema_history_page(&service, &id, None, 10),
            Err(KError::InvalidObject(_))
        ));
        assert_eq!(
            reopened.get(&service, &id).unwrap().lifecycle.state,
            LifecycleState::Deleted
        );
        reopened
            .forget(&service, &id, ForgetMode::Erase, None, None)
            .unwrap();
        assert!(matches!(
            reopened.get(&service, &id),
            Err(KError::NotFound(_))
        ));
    }

    #[test]
    fn public_writer_cannot_spoof_source_table_actor_or_retype_recorded_table() {
        let (k, _clock) = kernel();
        let caller = Subject::with_roles("source-discovery", &["admin"]);
        let mut forged = RememberRequest::create(caller.clone(), meta("aikoql:source-table"));
        forged
            .properties
            .insert("source".into(), Value::Text("crm".into()));
        forged.security = Some(SecurityDescriptor {
            owner: "system".into(),
            acl: vec![],
            classification: None,
        });
        assert!(matches!(k.remember(forged), Err(KError::InvalidObject(_))));

        let service = caller.clone().internal();
        let mut recorded = RememberRequest::create(service, meta("aikoql:source-table"));
        recorded
            .properties
            .insert("source".into(), Value::Text("crm".into()));
        recorded
            .properties
            .insert("name".into(), Value::Text("customers".into()));
        recorded.security = Some(SecurityDescriptor {
            owner: "system".into(),
            acl: vec![],
            classification: None,
        });
        let id = k
            .remember_source_schema(recorded, &SourceSchemaGrant::for_connector())
            .unwrap()
            .koid;
        let mut retype =
            RememberRequest::create(Subject::with_roles("caller", &["admin"]), meta("fact"));
        retype.koid = Some(id);
        retype.expected_version = Some(1);
        assert!(matches!(
            k.remember(retype.clone()),
            Err(KError::InvalidObject(_))
        ));
        assert!(matches!(
            k.transact(vec![TransactionOp::new(caller.clone(), retype)]),
            Err(KError::InvalidObject(_))
        ));
        assert!(matches!(
            k.forget(&caller, &id, ForgetMode::Tombstone, Some(1), None),
            Err(KError::InvalidObject(_))
        ));
        assert!(matches!(
            k.evolve(
                &caller,
                &id,
                LifecycleState::Active,
                Origin::Human,
                Some(1),
                None
            ),
            Err(KError::InvalidObject(_))
        ));
        assert_eq!(k.get(&caller, &id).unwrap().version, 1);
    }

    #[test]
    fn durable_subscription_replay_and_ack() {
        let (k, _clock) = kernel();
        let alice = Subject::new("alice");
        let rx = k.subscribe("s1".into(), EventFilter::default()).unwrap();

        let r1 = k
            .remember(RememberRequest::create(alice.clone(), meta("fact")))
            .unwrap();
        let e1 = rx.recv().unwrap();
        assert_eq!(e1.koid, r1.koid);
        assert_eq!(e1.kind, EventKind::Created);

        k.ack("s1", e1.seq).unwrap();
        let replay = k.replay("s1").unwrap();
        assert!(replay.is_empty(), "acked events must not replay");

        let _r2 = k
            .remember(RememberRequest::create(alice.clone(), meta("fact")))
            .unwrap();
        let e2 = rx.recv().unwrap();
        assert!(e2.seq > e1.seq);

        // without acking e2, replay returns it
        let replay = k.replay("s1").unwrap();
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].seq, e2.seq);

        k.unsubscribe("s1").unwrap();
        assert!(k.replay("s1").is_err());
    }

    #[test]
    fn cross_agent_policy_allows_via_role_inheritance() {
        let (k, _clock) = kernel();
        let admin = Subject::with_roles("admin", &["admin"]);

        let mut senior = RememberRequest::create(admin.clone(), meta(ROLE_TYPE));
        senior
            .properties
            .insert("name".into(), Value::Text("senior".into()));
        senior
            .properties
            .insert("parents".into(), Value::List(vec![]));
        k.remember(senior).unwrap();

        let mut junior = RememberRequest::create(admin.clone(), meta(ROLE_TYPE));
        junior
            .properties
            .insert("name".into(), Value::Text("junior".into()));
        junior.properties.insert(
            "parents".into(),
            Value::List(vec![Value::Text("senior".into())]),
        );
        k.remember(junior).unwrap();

        let mut policy = RememberRequest::create(admin.clone(), meta(POLICY_TYPE));
        policy
            .properties
            .insert("target_type".into(), Value::Text("shared_note".into()));
        policy.properties.insert(
            "rules".into(),
            Value::List(vec![Value::Map(BTreeMap::from([
                ("principal".into(), Value::Text("senior".into())),
                ("action".into(), Value::Text("read".into())),
                ("effect".into(), Value::Text("allow".into())),
            ]))]),
        );
        k.remember(policy).unwrap();

        let alice = Subject::with_roles("alice", &["junior"]);
        let note = k
            .remember(RememberRequest::create(alice.clone(), meta("shared_note")))
            .unwrap();

        let bob = Subject::with_roles("bob", &["junior"]);
        let got = k.get(&bob, &note.koid).unwrap();
        assert_eq!(got.metadata.type_name, "shared_note");

        let carol = Subject::new("carol");
        assert!(matches!(
            k.get(&carol, &note.koid),
            Err(KError::AccessDenied { .. })
        ));
    }

    #[test]
    fn policy_deny_overrides_allow() {
        let (k, _clock) = kernel();
        let admin = Subject::with_roles("admin", &["admin"]);

        let mut employee = RememberRequest::create(admin.clone(), meta(ROLE_TYPE));
        employee
            .properties
            .insert("name".into(), Value::Text("employee".into()));
        employee
            .properties
            .insert("parents".into(), Value::List(vec![]));
        k.remember(employee).unwrap();

        let mut intern = RememberRequest::create(admin.clone(), meta(ROLE_TYPE));
        intern
            .properties
            .insert("name".into(), Value::Text("intern".into()));
        intern.properties.insert(
            "parents".into(),
            Value::List(vec![Value::Text("employee".into())]),
        );
        k.remember(intern).unwrap();

        let mut policy = RememberRequest::create(admin.clone(), meta(POLICY_TYPE));
        policy
            .properties
            .insert("target_type".into(), Value::Text("shared_note".into()));
        policy.properties.insert(
            "rules".into(),
            Value::List(vec![
                Value::Map(BTreeMap::from([
                    ("principal".into(), Value::Text("employee".into())),
                    ("action".into(), Value::Text("read".into())),
                    ("effect".into(), Value::Text("allow".into())),
                ])),
                Value::Map(BTreeMap::from([
                    ("principal".into(), Value::Text("intern".into())),
                    ("action".into(), Value::Text("read".into())),
                    ("effect".into(), Value::Text("deny".into())),
                ])),
            ]),
        );
        k.remember(policy).unwrap();

        let alice = Subject::with_roles("alice", &["employee"]);
        let note = k
            .remember(RememberRequest::create(alice.clone(), meta("shared_note")))
            .unwrap();
        assert!(k.get(&alice, &note.koid).is_ok());

        let bob = Subject::with_roles("bob", &["intern"]);
        assert!(matches!(
            k.get(&bob, &note.koid),
            Err(KError::AccessDenied { .. })
        ));
    }

    #[test]
    fn cross_agent_acl_with_role_inheritance() {
        let (k, _clock) = kernel();
        let alice = Subject::new("alice");
        let sec = SecurityDescriptor {
            owner: "alice".into(),
            acl: vec![AclEntry {
                principal: "senior".into(),
                action: Action::Read,
                effect: Effect::Allow,
            }],
            classification: None,
        };
        let mut req = RememberRequest::create(alice.clone(), meta("shared_note"));
        req.security = Some(sec);
        let note = k.remember(req).unwrap();

        let bob = Subject::with_roles("bob", &["senior"]);
        assert!(k.get(&bob, &note.koid).is_ok());

        let carol = Subject::with_roles("carol", &["junior"]);
        assert!(matches!(
            k.get(&carol, &note.koid),
            Err(KError::AccessDenied { .. })
        ));

        let admin = Subject::with_roles("admin", &["admin"]);
        let mut junior = RememberRequest::create(admin.clone(), meta(ROLE_TYPE));
        junior
            .properties
            .insert("name".into(), Value::Text("junior".into()));
        junior.properties.insert(
            "parents".into(),
            Value::List(vec![Value::Text("senior".into())]),
        );
        k.remember(junior).unwrap();

        assert!(k.get(&carol, &note.koid).is_ok());
    }

    /// POLICY-ENF: a deployed Deny is enforced, not advisory — it binds even
    /// the object's owner and an admin, covers creates, lifts when the policy
    /// is forgotten, and never reaches across tenants.
    #[test]
    fn a_deployed_deny_policy_blocks_the_action_itself() {
        let (k, _clock) = kernel();
        let agent = Subject::with_roles("assistant-1", &["admin"]).in_tenant("acme");
        let tmeta = |t: &str| Metadata {
            tenant: Some("acme".into()),
            ..meta(t)
        };
        let note = k
            .remember(RememberRequest::create(agent.clone(), tmeta("Note")))
            .unwrap();
        let pol = k
            .deploy_policy(
                "NoAgentDeletes",
                "Deny",
                "assistant-1",
                "Delete",
                "Note",
                None,
                &agent,
            )
            .unwrap();
        let denied = k.forget(&agent, &note.koid, ForgetMode::Tombstone, None, None);
        assert!(
            matches!(denied, Err(KError::AccessDenied { .. })),
            "a deny policy must block the owner-admin's delete: {denied:?}"
        );
        // a Write deny also blocks creating that type
        let wpol = k
            .deploy_policy("NoNotes", "deny", "*", "write", "Note", None, &agent)
            .unwrap();
        let created = k.remember(RememberRequest::create(agent.clone(), tmeta("Note")));
        assert!(
            matches!(created, Err(KError::AccessDenied { .. })),
            "a write deny must block a create: {created:?}"
        );
        // forgetting the policies lifts them at once (no reopen)
        k.forget(&agent, &wpol.koid, ForgetMode::Tombstone, None, None)
            .unwrap();
        k.forget(&agent, &pol.koid, ForgetMode::Tombstone, None, None)
            .unwrap();
        k.forget(&agent, &note.koid, ForgetMode::Tombstone, None, None)
            .unwrap();
        // another tenant's deny never binds acme's objects
        let other = Subject::with_roles("globex-admin", &["admin"]).in_tenant("globex");
        k.deploy_policy("GlobexNoDeletes", "Deny", "*", "*", "*", None, &other)
            .unwrap();
        let note2 = k
            .remember(RememberRequest::create(agent.clone(), tmeta("Note")))
            .unwrap();
        k.forget(&agent, &note2.koid, ForgetMode::Tombstone, None, None)
            .unwrap();
    }

    #[test]
    fn cosine_and_jaccard_behave() {
        assert!((cosine(&[1.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 1e-6);
        assert!(cosine(&[1.0, 0.0], &[0.0, 1.0]).abs() < 1e-6);
        assert_eq!(cosine(&[1.0], &[1.0, 2.0]), 0.0); // dim mismatch
        let a = tokenize("the agent remembered everything");
        let b = tokenize("agent remembered");
        let j = jaccard(&a, &b);
        assert!(j > 0.0 && j < 1.0);
    }

    fn ontology_with(classes: &[&str]) -> PropertyMap {
        let mut def = crate::knowledge::ontology::OntologyDef {
            namespace: "shop".into(),
            ..Default::default()
        };
        for c in classes {
            def.classes.insert(
                (*c).into(),
                crate::knowledge::ontology::ClassDef {
                    name: (*c).into(),
                    ..Default::default()
                },
            );
        }
        def.to_property_map()
    }

    #[test]
    fn a_publication_reports_the_version_it_committed_not_a_later_head() {
        use crate::knowledge::governance::Publication;
        let (k, _) = kernel();
        let admin = Subject::with_roles("alice", &["admin"]);
        let meta = || meta(crate::knowledge::ontology::ONTOLOGY_TYPE);
        let first = k
            .publish_ontology(Publication::direct(
                admin.clone(),
                None,
                0,
                meta(),
                ontology_with(&["A"]),
            ))
            .unwrap();
        let koid = first.koid;
        // a second publication commits between the first's commit and its result
        let other = k.clone_handle();
        let later = std::sync::Arc::new(std::sync::Mutex::new(None));
        let slot = later.clone();
        let who = admin.clone();
        AFTER_PUBLICATION_COMMIT.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                let p = Publication::direct(
                    who,
                    Some(koid),
                    2,
                    meta(),
                    ontology_with(&["A", "B", "C"]),
                );
                *slot.lock().unwrap() = Some(other.publish_ontology(p).unwrap());
            }))
        });
        let mine = k
            .publish_ontology(Publication::direct(
                admin,
                Some(koid),
                1,
                meta(),
                ontology_with(&["A", "B"]),
            ))
            .unwrap();
        let later = later
            .lock()
            .unwrap()
            .clone()
            .expect("the second publication ran");
        assert_eq!((mine.version, later.version), (2, 3));
        let decision = k.head_object(&mine.decision).unwrap().unwrap();
        assert_eq!(
            decision.properties.get("semantic_version"),
            Some(&Value::Text(mine.semantic_version.clone())),
            "mine {mine:?}, later {later:?}"
        );
        assert_ne!(mine.semantic_version, later.semantic_version);
    }

    #[test]
    fn evidence_changed_after_its_check_refuses_the_publication() {
        use crate::knowledge::governance::Publication;
        for forget in [false, true] {
            let (k, _) = kernel();
            let admin = Subject::with_roles("alice", &["admin"]);
            let mut r = RememberRequest::create(admin.clone(), meta("note"));
            r.properties
                .insert("text".into(), Value::Text("seen".into()));
            let e = k.remember(r).unwrap().koid;
            let other = k.clone_handle();
            let who = admin.clone();
            BEFORE_PUBLICATION_COMMIT.with(|h| {
                *h.borrow_mut() = Some(Box::new(move || {
                    if forget {
                        other
                            .forget(who, &e, ForgetMode::Tombstone, None, None)
                            .unwrap();
                    } else {
                        let mut u = RememberRequest::update(who, e, meta("note"));
                        u.properties
                            .insert("text".into(), Value::Text("changed".into()));
                        other.remember(u).unwrap();
                    }
                }))
            });
            let mut p = Publication::direct(
                admin,
                None,
                0,
                meta(crate::knowledge::ontology::ONTOLOGY_TYPE),
                ontology_with(&["A"]),
            );
            p.decision.evidence = vec![e];
            let err = k
                .publish_ontology(p)
                .expect_err("evidence changed under it");
            assert!(err.to_string().contains("ONT-GOV-010"), "{err}");
        }
    }

    #[test]
    fn a_policy_changed_before_the_commit_refuses_the_publication() {
        use crate::knowledge::governance::Publication;
        let (k, _) = kernel();
        let admin = Subject::with_roles("alice", &["admin"]);
        let def = |n: i64| {
            Value::Map(
                [("approvals".to_string(), Value::Int(n))]
                    .into_iter()
                    .collect(),
            )
        };
        k.deploy_governance_policy(&admin, "two-person", def(2))
            .unwrap();
        let other = k.clone_handle();
        let who = admin.clone();
        BEFORE_PUBLICATION_COMMIT.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                other
                    .deploy_governance_policy(&who, "two-person", def(3))
                    .unwrap();
            }))
        });
        let mut p = Publication::direct(
            admin,
            None,
            0,
            meta(crate::knowledge::ontology::ONTOLOGY_TYPE),
            ontology_with(&["A"]),
        );
        p.decision.policy = "two-person".into();
        let err = k
            .publish_ontology(p)
            .expect_err("the policy changed under it");
        assert!(err.to_string().contains("ONT-GOV-011"), "{err}");
    }

    fn test_import_req(
        k: &Kernel,
        koid: KOID,
        name: &str,
        idem: &str,
        expected_version: u64,
    ) -> RememberRequest {
        let subj = Subject::with_roles("importer", &["admin"]).internal();
        let mut props = PropertyMap::new();
        props.insert("name".into(), Value::Text(name.into()));
        let _ = k;
        RememberRequest {
            context: KnowledgeContext::from(subj),
            koid: Some(koid),
            expected_version: Some(expected_version),
            idempotency_key: Some(idem.into()),
            metadata: Metadata {
                type_name: "crm:item".into(),
                tenant: None,
                schema_version: 1,
                tags: vec!["imported".into(), "source:sqlite".into(), "src:crm".into()],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            security: None,
            extensions: ExtensionMap::new(),
            origin: Origin::Human,
            note: Some("batch parity test".into()),
            referential_policy: ReferentialPolicy::Permissive,
        }
    }

    #[test]
    fn remember_imported_batch_replays_same_key_and_rejects_payload_mismatch() {
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(1_000)),
            1,
        )
        .unwrap();
        let grant = ImportGrant::for_importer();
        let k1 = KOID(0x1001u128.to_be_bytes());
        let k2 = KOID(0x1002u128.to_be_bytes());

        let r1 = k
            .remember_imported_batch(
                vec![
                    test_import_req(&k, k1, "alpha", "run1-k1", 0),
                    test_import_req(&k, k2, "beta", "run1-k2", 0),
                ],
                &grant,
            )
            .expect("initial batch");
        assert_eq!(r1.len(), 2);
        assert_eq!(r1[0].koid, k1);
        assert_eq!(r1[1].koid, k2);

        // Exact same-key replay returns the original Remembered outcomes (no v2 created).
        let r2 = k
            .remember_imported_batch(
                vec![
                    test_import_req(&k, k1, "alpha", "run1-k1", 0),
                    test_import_req(&k, k2, "beta", "run1-k2", 0),
                ],
                &grant,
            )
            .expect("replay batch");
        assert_eq!(r2[0], r1[0]);
        assert_eq!(r2[1], r1[1]);
        assert_eq!(k.head_object(&k1).unwrap().unwrap().version, 1);

        // Same key targeting a different object or type must be rejected with IdempotencyConflict
        // (idem_fingerprint binds actor, tenants, type_name, tags, target koid, and importer flag;
        // properties are intentionally omitted per remember_locked_as contract).
        let err = k
            .remember_imported_batch(vec![test_import_req(&k, k2, "alpha", "run1-k1", 0)], &grant)
            .expect_err("target koid mismatch must conflict");
        assert!(matches!(err, KError::IdempotencyConflict(_)), "{err:?}");

        let mut wrong_type = test_import_req(&k, k1, "alpha", "run1-k1", 0);
        wrong_type.metadata.type_name = "crm:other".into();
        let err2 = k
            .remember_imported_batch(vec![wrong_type], &grant)
            .expect_err("type_name mismatch must conflict");
        assert!(matches!(err2, KError::IdempotencyConflict(_)), "{err2:?}");

        // Mixed replay + fresh write preserves exact caller order.
        let k3 = KOID(0x1003u128.to_be_bytes());
        let r3 = k
            .remember_imported_batch(
                vec![
                    test_import_req(&k, k3, "gamma", "run2-k3", 0),
                    test_import_req(&k, k1, "alpha", "run1-k1", 0),
                ],
                &grant,
            )
            .expect("mixed batch");
        assert_eq!(r3.len(), 2);
        assert_eq!(r3[0].koid, k3);
        assert_eq!(r3[0].version, 1);
        assert_eq!(r3[1], r1[0]);
    }

    #[test]
    fn remember_imported_batch_refuses_non_imported_target_before_version_check() {
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(2_000)),
            1,
        )
        .unwrap();
        let subj = Subject::with_roles("human", &["admin"]).internal();
        let koid = KOID(0x2001u128.to_be_bytes());
        k.remember(RememberRequest {
            context: KnowledgeContext::from(subj),
            koid: Some(koid),
            expected_version: Some(0),
            idempotency_key: None,
            metadata: Metadata {
                type_name: "crm:item".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![], // NOT imported
            },
            properties: PropertyMap::new(),
            semantic: None,
            relationships: vec![],
            security: None,
            extensions: ExtensionMap::new(),
            origin: Origin::Human,
            note: None,
            referential_policy: ReferentialPolicy::Permissive,
        })
        .expect("seed human object");

        // Deliberately pass wrong expected_version (99): ownership refusal must fire first.
        let grant = ImportGrant::for_importer();
        let err = k
            .remember_imported_batch(
                vec![test_import_req(&k, koid, "overwrite", "run-own-1", 99)],
                &grant,
            )
            .expect_err("must refuse non-imported target");
        assert!(
            matches!(
                err,
                KError::InvalidObject(ref m)
                    if m == crate::knowledge::system_columns::IMPORT_TARGET_REFUSED
            ),
            "expected IMPORT_TARGET_REFUSED before version check, got: {err:?}"
        );
    }
}
