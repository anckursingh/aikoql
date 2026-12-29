//! aikoql-kernel — the Knowledge Kernel for AI.
#![allow(clippy::len_without_is_empty)]
#![allow(clippy::should_implement_trait)]
#![allow(clippy::too_many_arguments)]
#![allow(clippy::type_complexity)]
//!
//! Increment 1 scope:
//! - `knowledge`: Knowledge Object Model (MRFC-0001) — canonical types, codec,
//!   lifecycle, error model.
//! - `storage`: `StorageEngine` abstraction + durable backends + the repository
//!   that hides key layout from the orchestrator.
//! - `transaction`: commit pipeline (atomic KO-version + Knowledge-Event batch,
//!   MVCC, OCC, HLC) and KS-ABI Class A syscalls (MRFC-0011).
//!
//! Determinism Law (MRFC-0011 §7): this crate performs no I/O beyond the
//! `StorageEngine` trait, reads no wall-clock time except via the injected
//! `Clock`, and calls no external services. Everything probabilistic lives
//! outside, in the (future) scheduler domain.

pub mod async_kernel;
mod catalog;
pub mod embedding;
pub mod eval;
pub mod event;
pub mod index;
pub mod ir;
pub mod jobs;
pub mod metric_exec;
pub mod object;
pub mod relationship;
pub mod routing;
pub mod statistics;

pub mod knowledge {
    pub mod acl_sync;
    pub mod authority;
    pub mod codec;
    pub mod decimal;
    pub mod definitions;
    pub mod diagnostics;
    pub mod event_history_v2;
    pub mod evidence;
    pub mod evolution;
    pub mod governance;
    pub mod kom;
    pub mod learning_loop;
    pub mod metric;
    pub(crate) mod metric_check;
    pub mod metric_eval;
    pub mod metric_plan;
    pub mod notify;
    pub mod ontology;
    pub mod ontology_health;
    pub mod proposal;
    pub mod scope;
    pub mod scoring;
    pub mod system_columns;
    pub mod validate;
}

pub mod storage;

pub mod transaction {
    pub mod kernel;
}

pub mod lifecycle;
pub mod security;
pub use security::auth::{masked_on_this_thread, PropertyMask};

// Compatibility shims for the pre-HLD module layout.
pub mod codec {
    pub use crate::knowledge::codec::*;
}
pub mod kom {
    pub use crate::knowledge::kom::*;
}
pub mod store {
    pub use crate::storage::store::*;
}
pub mod kernel {
    pub use crate::transaction::kernel::*;
}

pub use crate::catalog::is_catalog_type;
pub use async_kernel::AsyncKernel;
pub use embedding::EmbeddingProvider;
pub use eval::{
    Contradiction, EvalContradictionQuery, EvalRecallQuery, EvalRecallReport, EvalStalenessQuery,
    EvalStalenessReport,
};
pub use index::{
    property::PropertyIndex,
    unified::{
        ConsistencyLevel, Index, IndexState, TextIndexAdapter, VectorIndexAdapter, VerifyReport,
    },
    BruteForceVectorIndex, IndexCoordinator, IndexMaintainerApi, IndexStatus, IndexStatusKind,
    NoopTextIndex, NoopVectorIndex, TextIndex, TokenTextIndex, VectorHealth, VectorIndex,
};
pub use jobs::{JobHandle, JobKind, JobRecord, JobScheduler, JobStatus, DEFAULT_MAX_RUNNING_JOBS};
pub use knowledge::authority::{Authority, AuthorityRanking};
pub use knowledge::definitions::{
    Aggregation, ConstraintCheck, ConstraintDef, ConstraintSeverity, DefinitionStatus,
    DimensionDef, DimensionLevel, MetricDef, OnEmpty, PeriodValue, RuleDef, SemanticRef, TermAlias,
    TermDef, TimeSemantics,
};
pub use knowledge::evidence::{Evidence, EvidenceMethod};
pub use knowledge::kom::{
    fnv1a64,
    AclEntry,
    Action,
    ArithOp,
    CardinalityConstraint,
    CheckConstraint,
    CheckExpression,
    CompareOp,
    ConfidenceContext,
    Conflict,
    ConflictDetector,
    ConflictResolution,
    ConstraintResult,
    ConstraintTiming,
    ConstraintViolation,
    ContentTrust,
    Derivation,
    Direction,
    DomainConstraint,
    Effect,
    EnforcementMode,
    EpistemicStatus,
    EventKind,
    EventRef,
    ExtensionMap,
    IdGen,
    InferenceCandidate,
    KError,
    KResult,
    KnowledgeEntity,
    KnowledgeEvent,
    KnowledgeObject,
    Lifecycle,
    LifecycleState,
    Metadata,
    MigrationReport,
    Origin,
    PropertyMap,
    PropertyTransform,
    ReferentialPolicy,
    RelationshipRef,
    Schema,
    SchemaMigration,
    SchemaProperty,
    SecurityDescriptor,
    SemanticBlock,
    TemporalConstraint,
    UniqueConstraint,
    UniquenessScope,
    Value,
    ViolationEvent,
    ViolationSeverity,
    // MRFC-0070 relationship types
    CALLS,
    CONSTRAINED_BY,
    CONTRADICTS,
    DEPENDS_ON,
    DERIVED_FROM,
    DOCUMENTED_BY,
    GOVERNED_BY,
    IMPLEMENTS,
    IMPORTS,
    KOID,
    KOID_LEN,
    RELATIONSHIP_TYPES,
    SUPERSEDES,
    TESTED_BY,
};
pub use knowledge::metric::MetricExpr;
pub use knowledge::ontology::{
    AssertDef, Cardinality, ClassDef, Extra, LinkDef, MappingEntry, OntologyDef, OntologyOrigin,
    OntologyRegistry, RelDef, RelKey,
};
pub use knowledge::scope::{Scope, ScopeResolver};
pub use statistics::Statistics;
pub use storage::store::{ConstraintCapabilities, MemoryEngine, StorageEngine, WriteBatch};
pub use transaction::kernel::{
    AssertionRequest, ClaimRequest, ClaimResult, Clock, ComplianceReport,
    ConflictResolutionOutcome, ConflictResolutionRequest, ContradictionRequest,
    ContradictionResult, ConversationMessage, DeriveRequest, EventFilter, Evolved,
    ExperienceRequest, Explanation, ForgetMode, Forgotten, Fusion, HandoffRequest, ImportGrant,
    IngestRequest, InvalidationRequest, InvalidationResult, Kernel, KnowledgeContext, Lineage,
    ManualClock, MemoryAppendResult, MemoryAssessmentPolicy, MemoryAssessmentQuery,
    MemoryAssessmentReference, MemoryAssessmentResult, MemoryCalibration, MemoryContextNode,
    MemoryContextQuery, MemoryContextRelation, MemoryContextResult, MemoryEvidenceQuery,
    MemoryEvidenceRecord, MemoryLexicalBackfill, MemoryLexicalBackfillQuery, MemoryScoredEvidence,
    MemorySearchDiagnostics, MemorySearchResult, MemorySourceHit, MemoryVector, MemoryVerdict,
    MergeRequest, MergeStrategy, ObservationRequest, OfflineProof, Proof, PropertyFilter,
    ReleaseRequest, RememberRequest, Remembered, ScoredKO, SimilarityQuery, SourceSchemaGrant,
    SplitRequest, SplitResult, Subject, SubscriptionRecord, SummarizeConversationRequest,
    SupersedeRequest, SupersedeResult, SystemClock, Transaction, TransactionOp, TxnMetrics,
    TxnMetricsSnapshot, VerificationRequest, VerificationResult, VersionRecord, MASKED_SCAN_CAP,
    MEMORY_BATCH_TYPE, MEMORY_EVIDENCE_TYPE,
};
