//! P0·3D — Controlled live activation types, guarded phase promotion, projection
//! fencing, bounded activation telemetry, and canonical-scan counters for owner-scoped
//! memory identity indexes.
//!
//! Incorporates all six senior-architect corrections before live wiring:
//! 1. Immutable `Arc<MemoryScopeKeyConfig>` on `Kernel` (default `None`), validated on
//!    construction, redacted in `Debug`, and propagated through `Kernel::clone_handle()`.
//! 2. Single [`MemoryInventoryStrategy`] resolved once per append attempt so verified
//!    `Active` owners perform zero full canonical inventory scans (neither for replay,
//!    new event detection, nor evidence/receipt capacity admission).
//! 3. Explicit `IndexPhase` read-authority semantics and guarded
//!    [`Kernel::promote_memory_identity_index`] (never allows `Dirty -> Active`).
//! 4. [`MemoryProjectionFence`] validated under `self.pipe` alongside `journal_head()`,
//!    with lock-free [`stage_identity_dirty_locked`] (no nested mutex or separate commit).
//! 5. Explicit `ForgetMode::Tombstone` invalidation and single-key / no-historical-gen
//!    activation boundary until retired-generation sweep lands.
//! 6. Conservative `check_indexed_capacity` admission + reused final canonical encoded
//!    payload length (`canonical_contribution_for_ko_with_size`).

use super::identity::{
    decode_capacity_value, decode_identity_key, encode_capacity_key, encode_identity_key,
    encode_reverse_key, IndexPhase, MemoryRecordClass, OwnerCapacity, OwnerScope,
    PersistedOwnerScope, IDENTITY_FORMAT_V1, P_MEM_REVERSE,
};
use super::identity_ops::{
    decode_forward_value, decode_reverse_value, identity_prefix_for, DeleteExpectation,
    IdentityMutationContext, ReverseContribution,
};
use super::postings::{
    decode_entity_posting_key, decode_posting_reverse_key, decode_time_posting_key,
    posting_scope_prefix, POSTING_PREFIXES, P_MEM_ENTITY, P_MEM_POSTING_REV, P_MEM_TIME,
};
use super::postings_ops::stage_posting_delete;
use super::shadow::{
    decode_hex_32, encode_global_gen_hw_key, encode_shadow_meta_key, encode_shadow_meta_value,
    read_shadow_meta, scope_prefix, truncate_utf8_bytes, ShadowIndexMeta, MAX_DIRTY_REASON_BYTES,
    P_MEM_META,
};
use super::*;
use crate::storage::store::WriteBatch;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

const INLINE_POSTING_ERASE_GENERATIONS: usize = 8;
const INLINE_POSTING_ERASE_ROWS: usize = 1_024;
const SCOPED_CLEANUP_PAGE_ROWS: usize = 256;
const MAX_SCOPED_CLEANUP_INVALIDATIONS: usize = 8;

enum ScopedCleanupPage {
    Absent,
    Progress,
    Invalidated,
    Finished,
}

// Version 1 markers have no cursor. Version 2 stores progress in the marker itself.
#[derive(Default, serde::Deserialize, serde::Serialize)]
struct ScopedCleanupCursor {
    registry_after: u64,
    legacy_generation: u64,
    generation: u64,
    registered: bool,
    family: usize,
    after: Vec<u8>,
}

impl ScopedCleanupCursor {
    fn decode(raw: &[u8]) -> KResult<Self> {
        let payload = raw
            .strip_prefix(&[2])
            .ok_or_else(|| KError::Codec("unknown scoped cleanup cursor format".into()))?;
        let cursor: Self = serde_json::from_slice(payload)
            .map_err(|err| KError::Codec(format!("invalid scoped cleanup cursor: {err}")))?;
        if cursor.family >= 6
            || (cursor.generation == 0
                && (cursor.registered || cursor.family != 0 || !cursor.after.is_empty()))
            || (cursor.registered && cursor.generation <= cursor.registry_after)
            || (!cursor.registered
                && cursor.generation != 0
                && cursor.generation != cursor.legacy_generation)
        {
            return Err(KError::Codec("inconsistent scoped cleanup cursor".into()));
        }
        Ok(cursor)
    }

    fn encode(&self) -> KResult<Vec<u8>> {
        let mut raw = vec![2];
        serde_json::to_writer(&mut raw, self).map_err(|err| {
            KError::Codec(format!("could not encode scoped cleanup cursor: {err}"))
        })?;
        Ok(raw)
    }
}

/// Prefix for durable cleanup-pending markers written when an erase encounters
/// unreadable `mm/` metadata (R11-02). Prevents the affected scope from regaining
/// authoritative status until rebuilt/verified.
const CLEANUP_PENDING_PREFIX: &[u8] = b"mx/";
const OWNER_GEN_PREFIX: &[u8] = b"gn/";
/// R13-03: Durable obligation to sweep for derived rows when scoped erasure cannot
/// establish completeness.
const UNCONFIGURED_ERASE_PREFIX: &[u8] = b"mu/";
/// R14-01: Store-level single-key activation binding (never stores raw key material).
const ACTIVATION_BINDING_KEY: &[u8] = b"mbd/";
const ACTIVATION_BINDING_FORMAT_V1: u8 = 1;
const ACTIVATION_BINDING_LEN: usize = 1 + 4 + 32;
/// R16-01: Durable store-wide flag set when the first `mbd/` binding is established
/// on a store that already contains legacy derived rows (`mr/`, `me/`, or `mb/`).
/// Protects every subsequent erasure across all owners and key versions with a `mu/`
/// obligation until legacy cleanup is completed.
const LEGACY_CLEANUP_REQUIRED: &[u8] = b"memory/identity/legacy-cleanup-required/v1";
/// P0·3G: Per-owner durable watermark tracking the latest journal sequence that
/// mutated canonical `MEMORY_EVIDENCE_TYPE` / `MEMORY_BATCH_TYPE` state for `scope`.
pub(crate) const P_OWNER_WATERMARK: &[u8] = b"mw/";
/// P0·3G: Store-wide durable watermark bumped whenever an **unconfigured** (opt-out)
/// handle mutates canonical memory evidence state without a scope key (R11-01).
pub(crate) const OPT_OUT_WATERMARK_KEY: &[u8] = b"mwo/";

pub(crate) fn encode_owner_watermark_key(scope: &PersistedOwnerScope) -> Vec<u8> {
    let mut out = Vec::with_capacity(P_OWNER_WATERMARK.len() + 4 + 32);
    out.extend_from_slice(P_OWNER_WATERMARK);
    out.extend_from_slice(&scope.key_version.to_be_bytes());
    out.extend_from_slice(&scope.owner_token);
    out
}

pub(crate) fn read_u64_watermark(engine: &dyn StorageEngine, key: &[u8]) -> KResult<u64> {
    match engine.get(key)? {
        None => Ok(0),
        Some(raw) if raw.len() == 8 => Ok(u64::from_be_bytes(raw.try_into().unwrap())),
        Some(_) => Err(KError::Codec("malformed memory owner watermark".into())),
    }
}

/// P0·3G: Authoritative owner-local watermark for `scope`. Advances on:
/// - any configured memory mutation touching `scope` (`mw/<scope>`), OR
/// - any unconfigured/opt-out memory mutation anywhere in the store (`mwo/`).
///
/// Unrelated non-memory writes and other owners' configured memory writes
/// do NOT advance this watermark.
pub(crate) fn effective_owner_watermark(
    engine: &dyn StorageEngine,
    scope: &PersistedOwnerScope,
) -> KResult<u64> {
    let own = read_u64_watermark(engine, &encode_owner_watermark_key(scope))?;
    let opt_out = read_u64_watermark(engine, OPT_OUT_WATERMARK_KEY)?;
    Ok(own.max(opt_out))
}

pub(crate) fn stage_owner_watermark(batch: &mut WriteBatch, scope: &PersistedOwnerScope, seq: u64) {
    batch.puts.push((
        encode_owner_watermark_key(scope),
        seq.to_be_bytes().to_vec(),
    ));
}

pub(crate) fn stage_opt_out_watermark(batch: &mut WriteBatch, seq: u64) {
    batch
        .puts
        .push((OPT_OUT_WATERMARK_KEY.to_vec(), seq.to_be_bytes().to_vec()));
}

/// R14-01: Store-level activation binding tying live `mm/` projections to one scope key
/// identity without ever persisting raw key bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ActivationBinding {
    pub format_version: u8,
    pub key_version: u32,
    pub key_identifier: [u8; 32],
}

impl ActivationBinding {
    pub(crate) fn from_key(key_version: u32, key: &[u8]) -> Self {
        let mut h = Sha256::new();
        h.update(b"aikoql/memory-scope-key-id/v1");
        h.update(key_version.to_be_bytes());
        h.update(key);
        let digest: [u8; 32] = h.finalize().into();
        Self {
            format_version: ACTIVATION_BINDING_FORMAT_V1,
            key_version,
            key_identifier: digest,
        }
    }

    pub(crate) fn matches_key(&self, key_version: u32, key: &[u8]) -> bool {
        let expected = Self::from_key(key_version, key);
        self.key_version == expected.key_version && self.key_identifier == expected.key_identifier
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(ACTIVATION_BINDING_LEN);
        out.push(self.format_version);
        out.extend_from_slice(&self.key_version.to_be_bytes());
        out.extend_from_slice(&self.key_identifier);
        out
    }

    pub(crate) fn decode(raw: &[u8]) -> KResult<Self> {
        if raw.len() != ACTIVATION_BINDING_LEN || raw[0] != ACTIVATION_BINDING_FORMAT_V1 {
            return Err(KError::Codec("invalid activation binding encoding".into()));
        }
        let key_version = u32::from_be_bytes(raw[1..5].try_into().unwrap());
        let mut key_identifier = [0u8; 32];
        key_identifier.copy_from_slice(&raw[5..37]);
        Ok(Self {
            format_version: raw[0],
            key_version,
            key_identifier,
        })
    }
}

pub(super) fn read_activation_binding(
    engine: &dyn StorageEngine,
) -> KResult<Option<ActivationBinding>> {
    match engine.get(ACTIVATION_BINDING_KEY)? {
        Some(raw) => Ok(Some(ActivationBinding::decode(&raw)?)),
        None => Ok(None),
    }
}

pub(super) fn stage_activation_binding(batch: &mut WriteBatch, key_version: u32, key: &[u8]) {
    let binding = ActivationBinding::from_key(key_version, key);
    batch
        .puts
        .push((ACTIVATION_BINDING_KEY.to_vec(), binding.encode()));
}

/// R17-01: Bounded check for derived rows left by any key or generation.
fn has_derived_rows(engine: &dyn StorageEngine) -> KResult<bool> {
    for prefix in [
        super::identity::P_MEM_REVERSE,
        super::identity::P_MEM_EVENT,
        super::identity::P_MEM_BATCH,
    ]
    .into_iter()
    .chain(POSTING_PREFIXES)
    {
        if !engine.scan_page(prefix, None, 1)?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_projection_state(engine: &dyn StorageEngine) -> KResult<bool> {
    Ok(!engine.scan_page(P_MEM_META, None, 1)?.is_empty() || has_derived_rows(engine)?)
}

/// R17-01: Stage a deduplicated durable `mu/<koid>` erase obligation in `batch`.
fn stage_mu_once(batch: &mut WriteBatch, koid: &KOID, final_seq: u64) {
    let mu_key = encode_unconfigured_erase_key(koid);
    if !batch.puts.iter().any(|(k, _)| k == &mu_key) {
        batch.puts.push((mu_key, final_seq.to_be_bytes().to_vec()));
    }
}

/// R16-01: Single centralized helper for establishing or validating the store-wide `mbd/`
/// binding. Used by **both** shadow building and promotion so neither path can bypass
/// store-wide legacy protection.
pub(super) fn stage_initial_activation_binding(
    engine: &dyn StorageEngine,
    batch: &mut WriteBatch,
    key_version: u32,
    domain_key: &[u8],
) -> KResult<bool> {
    if let Some(binding) = read_activation_binding(engine)? {
        if !binding.matches_key(key_version, domain_key) {
            return Err(invalid(
                "memory scope key does not match store activation binding",
            ));
        }
        return Ok(false);
    }
    if has_derived_rows(engine)? {
        batch.puts.push((LEGACY_CLEANUP_REQUIRED.to_vec(), vec![1]));
    }
    stage_activation_binding(batch, key_version, domain_key);
    Ok(true)
}

/// R14-02: Bounded maintenance budget for `Kernel::reconcile_unconfigured_memory_erases`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EraseRecoveryBudget {
    pub max_obligations: usize,
    pub max_rows: usize,
}

impl Default for EraseRecoveryBudget {
    fn default() -> Self {
        Self {
            max_obligations: 100,
            max_rows: 10_000,
        }
    }
}

/// R14-02 / R16-04: Outcome summary for `Kernel::reconcile_unconfigured_memory_erases`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EraseRecoveryReport {
    pub examined: usize,
    pub completed: usize,
    pub has_more: bool,
    pub generations_cleaned: usize,
}

/// R15-04: Durable recovery cursor key storing a stable target obligation set,
/// current scan phase, exclusive last key, and accumulated affected scopes/generations.
const RECOVERY_CURSOR_KEY: &[u8] = b"mup/";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EraseRecoveryPhase {
    Reverse = 0,
    EvidenceForward = 1,
    ReceiptForward = 2,
    PostingTime = 3,
    PostingEntity = 4,
    PostingReverse = 5,
}

impl EraseRecoveryPhase {
    fn from_byte(b: u8) -> KResult<Self> {
        match b {
            0 => Ok(Self::Reverse),
            1 => Ok(Self::EvidenceForward),
            2 => Ok(Self::ReceiptForward),
            3 => Ok(Self::PostingTime),
            4 => Ok(Self::PostingEntity),
            5 => Ok(Self::PostingReverse),
            _ => Err(KError::Codec("invalid erase recovery phase byte".into())),
        }
    }

    fn prefix(self) -> &'static [u8] {
        match self {
            Self::Reverse => super::identity::P_MEM_REVERSE,
            Self::EvidenceForward => identity_prefix_for(MemoryRecordClass::Evidence),
            Self::ReceiptForward => identity_prefix_for(MemoryRecordClass::Receipt),
            Self::PostingTime => P_MEM_TIME,
            Self::PostingEntity => P_MEM_ENTITY,
            Self::PostingReverse => P_MEM_POSTING_REV,
        }
    }

    fn next(self) -> Option<Self> {
        match self {
            Self::Reverse => Some(Self::EvidenceForward),
            Self::EvidenceForward => Some(Self::ReceiptForward),
            Self::ReceiptForward => Some(Self::PostingTime),
            Self::PostingTime => Some(Self::PostingEntity),
            Self::PostingEntity => Some(Self::PostingReverse),
            Self::PostingReverse => None,
        }
    }
}

#[derive(Clone, Debug)]
struct EraseRecoveryCursor {
    phase: EraseRecoveryPhase,
    last_key: Option<Vec<u8>>,
    target_koids: Vec<[u8; 16]>,
    cleaned_gens: std::collections::BTreeSet<u64>,
    affected_scopes: std::collections::BTreeMap<(u32, [u8; 32]), PersistedOwnerScope>,
}

impl EraseRecoveryCursor {
    fn new(target_koids: Vec<[u8; 16]>) -> Self {
        Self {
            phase: EraseRecoveryPhase::Reverse,
            last_key: None,
            target_koids,
            cleaned_gens: std::collections::BTreeSet::new(),
            affected_scopes: std::collections::BTreeMap::new(),
        }
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(1); // format v1
        out.push(self.phase as u8);
        let key_bytes = self.last_key.as_deref().unwrap_or(&[]);
        out.extend_from_slice(&(key_bytes.len() as u32).to_be_bytes());
        out.extend_from_slice(key_bytes);
        out.extend_from_slice(&(self.target_koids.len() as u32).to_be_bytes());
        for k in &self.target_koids {
            out.extend_from_slice(k);
        }
        out.extend_from_slice(&(self.cleaned_gens.len() as u32).to_be_bytes());
        for g in &self.cleaned_gens {
            out.extend_from_slice(&g.to_be_bytes());
        }
        out.extend_from_slice(&(self.affected_scopes.len() as u32).to_be_bytes());
        for scope in self.affected_scopes.values() {
            out.extend_from_slice(&scope.key_version.to_be_bytes());
            out.extend_from_slice(&scope.owner_token);
        }
        out
    }

    fn decode(raw: &[u8]) -> KResult<Self> {
        let mut pos = 0usize;
        let take = |n: usize, p: &mut usize| -> KResult<&[u8]> {
            let end = p
                .checked_add(n)
                .ok_or_else(|| KError::Codec("recovery cursor overflow".into()))?;
            let slice = raw
                .get(*p..end)
                .ok_or_else(|| KError::Codec("truncated recovery cursor".into()))?;
            *p = end;
            Ok(slice)
        };
        let fmt = take(1, &mut pos)?[0];
        if fmt != 1 {
            return Err(KError::Codec("unknown recovery cursor format".into()));
        }
        let phase = EraseRecoveryPhase::from_byte(take(1, &mut pos)?[0])?;
        let key_len = u32::from_be_bytes(take(4, &mut pos)?.try_into().unwrap()) as usize;
        let last_key = if key_len == 0 {
            None
        } else {
            let key = take(key_len, &mut pos)?.to_vec();
            if !key.starts_with(phase.prefix()) {
                return Err(KError::Codec(
                    "recovery cursor phase/key prefix mismatch".into(),
                ));
            }
            Some(key)
        };
        let target_count = u32::from_be_bytes(take(4, &mut pos)?.try_into().unwrap()) as usize;
        let target_bytes = target_count
            .checked_mul(16)
            .ok_or_else(|| KError::Codec("recovery target byte count overflow".into()))?;
        if target_count == 0 || target_bytes > raw.len().saturating_sub(pos) {
            return Err(KError::Codec("invalid recovery target inventory".into()));
        }
        let mut target_koids = Vec::new();
        target_koids
            .try_reserve_exact(target_count)
            .map_err(|_| KError::Codec("recovery target allocation failed".into()))?;
        for _ in 0..target_count {
            target_koids.push(take(16, &mut pos)?.try_into().unwrap());
        }
        let gen_count = u32::from_be_bytes(take(4, &mut pos)?.try_into().unwrap()) as usize;
        let gen_bytes = gen_count
            .checked_mul(8)
            .ok_or_else(|| KError::Codec("recovery generation byte count overflow".into()))?;
        if gen_bytes > raw.len().saturating_sub(pos) {
            return Err(KError::Codec(
                "invalid recovery generation inventory".into(),
            ));
        }
        let mut cleaned_gens = std::collections::BTreeSet::new();
        for _ in 0..gen_count {
            cleaned_gens.insert(u64::from_be_bytes(take(8, &mut pos)?.try_into().unwrap()));
        }
        let scope_count = u32::from_be_bytes(take(4, &mut pos)?.try_into().unwrap()) as usize;
        let scope_bytes = scope_count
            .checked_mul(36)
            .ok_or_else(|| KError::Codec("recovery scope byte count overflow".into()))?;
        if scope_bytes > raw.len().saturating_sub(pos) {
            return Err(KError::Codec("invalid recovery scope inventory".into()));
        }
        let mut affected_scopes = std::collections::BTreeMap::new();
        for _ in 0..scope_count {
            let key_version = u32::from_be_bytes(take(4, &mut pos)?.try_into().unwrap());
            let owner_token: [u8; 32] = take(32, &mut pos)?.try_into().unwrap();
            affected_scopes.insert(
                (key_version, owner_token),
                PersistedOwnerScope {
                    key_version,
                    owner_token,
                },
            );
        }
        if pos != raw.len() {
            return Err(KError::Codec(
                "trailing bytes in recovery cursor encoding".into(),
            ));
        }
        Ok(Self {
            phase,
            last_key,
            target_koids,
            cleaned_gens,
            affected_scopes,
        })
    }
}

pub(crate) fn encode_cleanup_pending_key(scope: &PersistedOwnerScope) -> Vec<u8> {
    let mut out = Vec::with_capacity(CLEANUP_PENDING_PREFIX.len() + 4 + 32);
    out.extend_from_slice(CLEANUP_PENDING_PREFIX);
    out.extend_from_slice(&scope.key_version.to_be_bytes());
    out.extend_from_slice(&scope.owner_token);
    out
}

pub(crate) fn encode_unconfigured_erase_key(koid: &KOID) -> Vec<u8> {
    let mut out = Vec::with_capacity(UNCONFIGURED_ERASE_PREFIX.len() + koid.0.len());
    out.extend_from_slice(UNCONFIGURED_ERASE_PREFIX);
    out.extend_from_slice(&koid.0);
    out
}

fn decode_unconfigured_erase_key(key: &[u8]) -> KResult<[u8; 16]> {
    key.strip_prefix(UNCONFIGURED_ERASE_PREFIX)
        .and_then(|id| id.try_into().ok())
        .ok_or_else(|| KError::Codec("malformed unconfigured erase obligation key".into()))
}

/// R13-02: Stage exactly one `mx/` cleanup-pending marker per scope in `batch`.
pub(crate) fn stage_cleanup_pending(batch: &mut WriteBatch, scope: &PersistedOwnerScope) {
    let key = encode_cleanup_pending_key(scope);
    if !batch.puts.iter().any(|(k, _)| k == &key) {
        batch.puts.push((key, vec![1]));
    }
}

/// R12-01: Durable owner-scoped generation inventory prefix: `gn/ | key_version BE32 | owner_token(32)`.
pub(crate) fn encode_owner_generation_prefix(scope: &PersistedOwnerScope) -> Vec<u8> {
    let mut out = Vec::with_capacity(OWNER_GEN_PREFIX.len() + 4 + 32);
    out.extend_from_slice(OWNER_GEN_PREFIX);
    out.extend_from_slice(&scope.key_version.to_be_bytes());
    out.extend_from_slice(&scope.owner_token);
    out
}

/// R12-01: Durable owner-scoped generation inventory key: `gn/ | key_version BE32 | owner_token(32) | gen BE64`.
pub(crate) fn encode_owner_generation_key(scope: &PersistedOwnerScope, generation: u64) -> Vec<u8> {
    let mut out = encode_owner_generation_prefix(scope);
    out.extend_from_slice(&generation.to_be_bytes());
    out
}

/// R12-01: Enumerate all registered generations for `scope` (including `current_gen` if > 0).
pub(crate) fn list_owner_generations(
    engine: &dyn StorageEngine,
    scope: &PersistedOwnerScope,
    current_gen: u64,
) -> KResult<Vec<u64>> {
    let prefix = encode_owner_generation_prefix(scope);
    let mut gens = std::collections::BTreeSet::new();
    if current_gen > 0 {
        gens.insert(current_gen);
    }
    for (k, _) in engine.scan(&prefix)? {
        if k.len() == prefix.len() + 8 {
            let gen = u64::from_be_bytes(k[prefix.len()..].try_into().unwrap());
            if gen > 0 {
                gens.insert(gen);
            }
        }
    }
    Ok(gens.into_iter().collect())
}

/// Compact derived identity contribution collected during canonical encoding inside
/// `transact_guarded` — avoids cloning full `KnowledgeObject`s under `self.pipe` (P2).
pub(crate) struct PendingIdentityContribution {
    pub koid: KOID,
    pub contribution: ReverseContribution,
}

/// Typed outcome of probing an `Active` forward identity index (R11-04).
#[derive(Debug)]
pub(crate) enum IdentityProbe {
    Hit(Box<KnowledgeObject>),
    Miss,
    Inconsistent(ProjectionFault),
}

/// Specific derived-state fault observed during an `Active` forward probe (R11-04).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProjectionFault {
    InvalidForwardEncoding,
    MissingCanonicalObject,
    WrongType,
    WrongOwner,
    WrongVersion,
    WrongIdentity,
    WrongDigest,
    MissingWriterMarker,
}

impl ProjectionFault {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::InvalidForwardEncoding => "invalid forward encoding",
            Self::MissingCanonicalObject => "missing canonical object",
            Self::WrongType => "wrong canonical type",
            Self::WrongOwner => "wrong canonical owner or tenant",
            Self::WrongVersion => "canonical version mismatch",
            Self::WrongIdentity => "canonical identity mismatch",
            Self::WrongDigest => "canonical digest mismatch",
            Self::MissingWriterMarker => "missing memory writer marker",
        }
    }
}

/// Immutable, kernel-owned scope-key configuration for owner-scoped memory identity indexes.
///
/// Never prints key material in `Debug`, never invents a fallback key, and rejects
/// `key_version == 0` or an all-zero key.
pub struct MemoryScopeKeyConfig {
    key_version: u32,
    key: [u8; 32],
}

impl MemoryScopeKeyConfig {
    pub fn new(key_version: u32, key: [u8; 32]) -> KResult<Self> {
        if key_version == 0 {
            return Err(KError::InvalidObject(
                "memory scope key version must be positive".into(),
            ));
        }
        if key == [0u8; 32] {
            return Err(KError::InvalidObject("invalid memory scope key".into()));
        }
        Ok(Self { key_version, key })
    }

    pub fn key_version(&self) -> u32 {
        self.key_version
    }

    pub(crate) fn key(&self) -> &[u8; 32] {
        &self.key
    }
}

impl fmt::Debug for MemoryScopeKeyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemoryScopeKeyConfig")
            .field("key_version", &self.key_version)
            .field("key", &"<redacted>")
            .finish()
    }
}

/// Bounded operational counters for memory identity index activation (R10-03 + benchmarks).
/// Never uses owner names, identity strings, or KOIDs as labels.
#[derive(Default)]
pub struct MemoryIdentityMetrics {
    pub dirty_persisted: AtomicU64,
    pub dirty_superseded: AtomicU64,
    pub dirty_failed: AtomicU64,
    pub canonical_scans: AtomicU64,
    pub indexed_probes: AtomicU64,
    pub fallback_count: AtomicU64,
    pub fence_retries: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryIdentityMetricsSnapshot {
    pub dirty_persisted: u64,
    pub dirty_superseded: u64,
    pub dirty_failed: u64,
    pub canonical_scans: u64,
    pub indexed_probes: u64,
    pub fallback_count: u64,
    pub fence_retries: u64,
}

impl MemoryIdentityMetrics {
    pub fn snapshot(&self) -> MemoryIdentityMetricsSnapshot {
        MemoryIdentityMetricsSnapshot {
            dirty_persisted: self.dirty_persisted.load(Ordering::Relaxed),
            dirty_superseded: self.dirty_superseded.load(Ordering::Relaxed),
            dirty_failed: self.dirty_failed.load(Ordering::Relaxed),
            canonical_scans: self.canonical_scans.load(Ordering::Relaxed),
            indexed_probes: self.indexed_probes.load(Ordering::Relaxed),
            fallback_count: self.fallback_count.load(Ordering::Relaxed),
            fence_retries: self.fence_retries.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn record_dirty(&self, outcome: DirtyPublication) {
        match outcome {
            DirtyPublication::Persisted => self.dirty_persisted.fetch_add(1, Ordering::Relaxed),
            DirtyPublication::Superseded => self.dirty_superseded.fetch_add(1, Ordering::Relaxed),
            DirtyPublication::Failed => self.dirty_failed.fetch_add(1, Ordering::Relaxed),
        };
    }
}

/// Explicit outcome of attempting to persist `IndexPhase::Dirty`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DirtyPublication {
    Persisted,
    Superseded,
    Failed,
}

impl IndexPhase {
    /// Phases where derived identity/reverse/capacity writes are actively maintained.
    pub fn maintains_identity_index(self) -> bool {
        matches!(self, Self::Shadow | Self::Canary | Self::Active)
    }

    /// Phases that may contain derived identity/reverse/capacity rows which MUST be
    /// cleaned on canonical erasure (R11-02).
    pub fn requires_erasure_cleanup(self) -> bool {
        matches!(
            self,
            Self::Build | Self::Shadow | Self::Canary | Self::Active | Self::Dirty
        )
    }

    /// Phases where an absent forward lookup *may* be authoritative — still requires valid
    /// metadata, exact journal freshness, both verified capacities, and a current projection fence.
    pub fn permits_authoritative_negative(self) -> bool {
        matches!(self, Self::Active)
    }
}

/// R11-01: An `Active` projection is authoritative only when its verified journal watermark
/// equals `current_head` (proving continuous maintenance with zero bypassed writes).
fn projection_is_current(
    meta: &ShadowIndexMeta,
    current_head: u64,
    key_version: u32,
    evidence: &OwnerCapacity,
    receipt: &OwnerCapacity,
) -> bool {
    meta.generation > 0
        && meta.phase.permits_authoritative_negative()
        && meta.key_version == key_version
        && meta.verified_at_head != 0
        && meta.verified_at_head == current_head
        && evidence.verified
        && receipt.verified
}

/// R11-03: Require an existing, verified `mc/` capacity row during maintenance of an
/// already-verified projection. Never initializes missing capacity from zero.
pub(super) fn read_verified_capacity(
    engine: &dyn StorageEngine,
    generation: u64,
    scope: &PersistedOwnerScope,
    class: MemoryRecordClass,
) -> KResult<OwnerCapacity> {
    let key = encode_capacity_key(generation, scope, class);
    let raw = engine
        .get(&key)?
        .ok_or_else(|| invalid("missing verified capacity record"))?;
    let cap = decode_capacity_value(&raw)?;
    if !cap.verified {
        return Err(invalid("unverified capacity during live maintenance"));
    }
    Ok(cap)
}

/// R11-02 / R12-03: Stage derived index cleanup for `generation`.
/// - For **live** heads (`LifecycleState::Active` / non-deleted), validates against the
///   independent `canonical_contribution_for_ko` (catching corrupted reverse `charged_bytes`).
/// - For **tombstoned** heads (`LifecycleState::Deleted`), allows validated historical
///   reverse accounting only when `allow_historical` is true (already-invalidated `Dirty`
///   projection or retired historical generation cleanup).
fn stage_derived_cleanup(
    engine: &dyn StorageEngine,
    ctx: &mut IdentityMutationContext,
    generation: u64,
    head: &KnowledgeObject,
    expected_scope: &PersistedOwnerScope,
    expected_identity: &str,
    key_version: u32,
    domain_key: &[u8],
    allow_historical: bool,
) -> KResult<bool> {
    let rev_key = encode_reverse_key(generation, &head.koid);
    let Some(raw) = engine.get(&rev_key)? else {
        return Err(invalid("missing reverse contribution during erase"));
    };
    let stored = decode_reverse_value(&raw)?;
    if stored.scope != *expected_scope
        || stored.class != MemoryRecordClass::Evidence
        || stored.identity != expected_identity
    {
        return Err(invalid("erase contribution ownership mismatch"));
    }
    let expected = if head.lifecycle.state == LifecycleState::Deleted {
        if !allow_historical {
            return Err(invalid("historical erase requires invalidated projection"));
        }
        stored
    } else if allow_historical && stored.version != head.version {
        stored
    } else {
        canonical_contribution_for_ko(head, key_version, domain_key)?
    };
    ctx.delete_with_expectation(engine, &head.koid, &DeleteExpectation::Indexed(expected))
}

/// Commit-time fence protecting against projection changes independent of the canonical journal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MemoryProjectionFence {
    pub scope: PersistedOwnerScope,
    pub generation: u64,
    pub revision: u64,
    pub phase: IndexPhase,
    pub key_version: u32,
}

pub(crate) fn validate_projection_fence(
    current: &ShadowIndexMeta,
    expected: &MemoryProjectionFence,
) -> KResult<()> {
    if current.generation != expected.generation
        || current.revision != expected.revision
        || current.phase != expected.phase
        || current.key_version != expected.key_version
    {
        return Err(KError::Retryable(
            "memory identity projection changed".into(),
        ));
    }
    Ok(())
}

/// Single inventory strategy resolved once per `append_memory_evidence` attempt.
#[derive(Clone, Debug)]
pub(crate) enum MemoryInventoryStrategy {
    Canonical,
    Indexed {
        fence: MemoryProjectionFence,
        evidence_capacity: OwnerCapacity,
        receipt_capacity: OwnerCapacity,
    },
}

/// Conservative admission check mirroring `check_inventory_capacity` without scanning
/// canonical owner inventory.
pub(crate) fn check_indexed_capacity(
    existing: &OwnerCapacity,
    pending: &[TransactionOp],
) -> KResult<()> {
    let count = existing
        .count
        .checked_add(pending.len() as u64)
        .ok_or_else(|| invalid("capacity count overflow"))?;
    let bytes = pending
        .iter()
        .try_fold(existing.encoded_bytes, |total, op| {
            total
                .checked_add(request_bytes(&op.request) as u64)
                .ok_or_else(|| invalid("capacity byte overflow"))
        })?;
    if count > MAX_RECORDS as u64 || bytes > MAX_SCAN_BYTES as u64 {
        return Err(invalid("owner memory capacity exceeded"));
    }
    Ok(())
}

/// Lock-free `Dirty` staging helper safe to invoke inside `transact_guarded` or
/// `forget_locked` (acquires no mutex and performs no independent commit).
pub(crate) fn stage_identity_dirty_locked(
    batch: &mut WriteBatch,
    scope: &PersistedOwnerScope,
    meta: &ShadowIndexMeta,
    reason: &str,
) -> KResult<ShadowIndexMeta> {
    let mut dirty = meta.clone();
    dirty.phase = IndexPhase::Dirty;
    dirty.revision = dirty
        .revision
        .checked_add(1)
        .ok_or_else(|| KError::InvalidObject("memory projection revision overflow".into()))?;
    dirty.verified_at_head = 0;
    dirty.dirty_reason = Some(truncate_utf8_bytes(reason, MAX_DIRTY_REASON_BYTES));
    batch.puts.push((
        encode_shadow_meta_key(scope),
        encode_shadow_meta_value(&dirty)?,
    ));
    Ok(dirty)
}

fn allowed_promotion(from: IndexPhase, to: IndexPhase) -> bool {
    matches!(
        (from, to),
        (IndexPhase::Shadow, IndexPhase::Canary)
            | (IndexPhase::Shadow, IndexPhase::Active)
            | (IndexPhase::Canary, IndexPhase::Active)
            | (IndexPhase::Active, IndexPhase::Canary)
            | (IndexPhase::Active, IndexPhase::Shadow)
            | (IndexPhase::Canary, IndexPhase::Shadow)
    )
}

impl Kernel {
    /// Configure the immutable owner-scoped memory identity key.
    /// Must be called before publishing or cloning handles.
    pub fn with_memory_scope_key(mut self, config: MemoryScopeKeyConfig) -> Self {
        self.memory_scope_key = Some(Arc::new(config));
        self
    }

    pub fn memory_scope_key_version(&self) -> Option<u32> {
        self.memory_scope_key.as_ref().map(|c| c.key_version)
    }

    pub fn memory_identity_metrics(&self) -> MemoryIdentityMetricsSnapshot {
        self.memory_identity_metrics.snapshot()
    }

    /// Resolve the single inventory strategy for this owner once per append attempt.
    /// R11-01: Requires exact journal freshness (`meta.verified_at_head == current_head`).
    /// R11-02: Refuses authority when a durable `mx/` cleanup-pending marker exists.
    pub(crate) fn resolve_memory_inventory_strategy(
        &self,
        subject: &Subject,
        current_head: u64,
    ) -> KResult<MemoryInventoryStrategy> {
        let Some(cfg) = &self.memory_scope_key else {
            return Ok(MemoryInventoryStrategy::Canonical);
        };
        let scope = OwnerScope::from_subject(subject).derive_persisted(cfg.key_version, cfg.key());
        let engine = self.repo.engine();
        match read_activation_binding(engine) {
            Ok(Some(binding)) if !binding.matches_key(cfg.key_version, cfg.key()) => {
                self.memory_identity_metrics
                    .fallback_count
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(MemoryInventoryStrategy::Canonical);
            }
            Err(_) => {
                self.memory_identity_metrics
                    .fallback_count
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(MemoryInventoryStrategy::Canonical);
            }
            Ok(_) => {}
        }
        if engine.get(&encode_cleanup_pending_key(&scope))?.is_some() {
            self.memory_identity_metrics
                .fallback_count
                .fetch_add(1, Ordering::Relaxed);
            return Ok(MemoryInventoryStrategy::Canonical);
        }
        let meta = match read_shadow_meta(engine, &scope) {
            Ok(m) => m,
            Err(_) => {
                self.memory_identity_metrics
                    .fallback_count
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(MemoryInventoryStrategy::Canonical);
            }
        };
        let owner_wm = match effective_owner_watermark(engine, &scope) {
            Ok(w) => w,
            Err(_) => {
                self.memory_identity_metrics
                    .fallback_count
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(MemoryInventoryStrategy::Canonical);
            }
        };
        let _ = current_head;
        if meta.generation == 0
            || meta.key_version != cfg.key_version
            || !meta.phase.permits_authoritative_negative()
            || meta.verified_at_head == 0
            || meta.verified_at_head != owner_wm
        {
            return Ok(MemoryInventoryStrategy::Canonical);
        }
        let (Ok(ev_cap), Ok(rc_cap)) = (
            read_verified_capacity(engine, meta.generation, &scope, MemoryRecordClass::Evidence),
            read_verified_capacity(engine, meta.generation, &scope, MemoryRecordClass::Receipt),
        ) else {
            return Ok(MemoryInventoryStrategy::Canonical);
        };
        if !projection_is_current(&meta, owner_wm, cfg.key_version, &ev_cap, &rc_cap) {
            return Ok(MemoryInventoryStrategy::Canonical);
        }
        Ok(MemoryInventoryStrategy::Indexed {
            fence: MemoryProjectionFence {
                scope,
                generation: meta.generation,
                revision: meta.revision,
                phase: meta.phase,
                key_version: meta.key_version,
            },
            evidence_capacity: ev_cap,
            receipt_capacity: rc_cap,
        })
    }

    /// Explicit, guarded phase promotion (`Shadow -> Canary -> Active`, or safe demotion).
    /// Rejects `Dirty -> Active` / `Off -> Active` / `Build -> Active`, stale verification
    /// (`verified_at_head != journal_head`), pending cleanup markers (`mx/`), unresolved
    /// `mu/` obligations, mismatched `mbd/` activation binding (R14-01), and missing/
    /// unverified `mc/` capacity rows before entering `Canary` or `Active`.
    pub fn promote_memory_identity_index(
        &self,
        subject: &Subject,
        expected_generation: u64,
        expected_revision: u64,
        target: IndexPhase,
    ) -> KResult<ShadowIndexMeta> {
        let cfg = self
            .memory_scope_key
            .as_ref()
            .ok_or_else(|| invalid("memory scope key is not configured"))?;
        let _pipe = self.pipe.lock().unwrap();
        let engine = self.repo.engine();
        let existing_binding = read_activation_binding(engine)?;
        if let Some(binding) = existing_binding {
            if !binding.matches_key(cfg.key_version, cfg.key()) {
                return Err(invalid(
                    "memory scope key does not match store activation binding",
                ));
            }
        }
        let scope = OwnerScope::from_subject(subject).derive_persisted(cfg.key_version, cfg.key());
        let current = read_shadow_meta(engine, &scope)?;
        if current.generation != expected_generation
            || current.revision != expected_revision
            || current.key_version != cfg.key_version
        {
            return Err(KError::Retryable(
                "memory identity projection changed before promotion".into(),
            ));
        }
        if !allowed_promotion(current.phase, target) {
            return Err(invalid(&format!(
                "invalid memory identity phase transition {:?} -> {:?}",
                current.phase, target
            )));
        }
        if matches!(target, IndexPhase::Canary | IndexPhase::Active) {
            if engine.get(&encode_cleanup_pending_key(&scope))?.is_some() {
                return Err(invalid(
                    "cannot promote projection while cleanup is pending; reconcile and verify",
                ));
            }
            if !engine
                .scan_page(UNCONFIGURED_ERASE_PREFIX, None, 1)?
                .is_empty()
            {
                return Err(invalid(
                    "cannot promote projection while unconfigured erase obligations exist",
                ));
            }
            if current.verified_at_head == 0 {
                return Err(invalid(
                    "cannot promote unverified memory identity projection; run verification first",
                ));
            }
            let owner_wm = effective_owner_watermark(engine, &scope)?;
            if current.verified_at_head != owner_wm {
                return Err(KError::Retryable(
                    "projection requires fresh verification".into(),
                ));
            }
            for class in [MemoryRecordClass::Evidence, MemoryRecordClass::Receipt] {
                let _ = read_verified_capacity(engine, current.generation, &scope, class)?;
            }
        }
        let next_rev = current
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid("memory projection revision overflow"))?;
        let promoted = ShadowIndexMeta {
            generation: current.generation,
            revision: next_rev,
            phase: target,
            key_version: current.key_version,
            verified_at_head: current.verified_at_head,
            dirty_reason: None,
        };
        let mut batch = WriteBatch::default();
        if existing_binding.is_none() {
            stage_initial_activation_binding(engine, &mut batch, cfg.key_version, cfg.key())?;
        }
        batch.puts.push((
            encode_shadow_meta_key(&scope),
            encode_shadow_meta_value(&promoted)?,
        ));
        engine.write_batch(&batch)?;
        Ok(promoted)
    }

    /// Validate a captured [`MemoryProjectionFence`] under `self.pipe`.
    pub(crate) fn check_projection_fence(&self, fence: &MemoryProjectionFence) -> KResult<()> {
        let engine = self.repo.engine();
        if engine
            .get(&encode_cleanup_pending_key(&fence.scope))?
            .is_some()
        {
            return Err(KError::Retryable(
                "memory identity projection changed".into(),
            ));
        }
        let current = read_shadow_meta(engine, &fence.scope)?;
        validate_projection_fence(&current, fence)
    }

    /// Guarded invalidation when an `Active` probe detects derived-state inconsistency (R11-04).
    /// Acquires `self.pipe` and only marks `Dirty` if `(generation, revision)` still matches.
    pub(crate) fn invalidate_projection_on_fault(
        &self,
        fence: &MemoryProjectionFence,
        fault: ProjectionFault,
    ) {
        let _pipe = self.pipe.lock().unwrap();
        let _ = self.mark_scope_dirty_locked(
            &fence.scope,
            Some((fence.generation, fence.revision)),
            fault.as_str(),
        );
    }

    /// Direct point lookup through an `Active` verified forward index (`me/` or `mb/`).
    /// Increments `indexed_probes`. Returns typed [`IdentityProbe`] so inconsistent derived
    /// entries trigger guarded `Dirty` invalidation and canonical retry instead of leaving
    /// the index `Active` (R11-04). Preserves genuine storage and authorization errors.
    ///
    /// **R12-02 Integrity Contract:** An `IdentityProbe::Miss` is authoritative in O(1)
    /// only when `meta.verified_at_head == current_head` and the storage engine's CRC/WAL
    /// integrity holds (no public API deletes an isolated `me/`/`mb/` row). Independent
    /// parity verification (`verify_memory_identity_shadow`) immediately detects any
    /// out-of-band raw-KV deletion (`missing_identities > 0`) and invalidates the scope.
    pub(crate) fn indexed_point_lookup_ko(
        &self,
        subject: &Subject,
        fence: &MemoryProjectionFence,
        class: MemoryRecordClass,
        identity: &str,
    ) -> KResult<IdentityProbe> {
        self.memory_identity_metrics
            .indexed_probes
            .fetch_add(1, Ordering::Relaxed);
        let engine = self.repo.engine();
        let fwd_key = encode_identity_key(
            identity_prefix_for(class),
            fence.generation,
            &fence.scope,
            identity,
        );
        let Some(raw) = engine.get(&fwd_key)? else {
            return Ok(IdentityProbe::Miss);
        };
        let Ok(fwd) = decode_forward_value(&raw) else {
            return Ok(IdentityProbe::Inconsistent(
                ProjectionFault::InvalidForwardEncoding,
            ));
        };
        let Some(ko) = self.head_object(&fwd.koid)? else {
            return Ok(IdentityProbe::Inconsistent(
                ProjectionFault::MissingCanonicalObject,
            ));
        };
        let expected_type = match class {
            MemoryRecordClass::Evidence => MEMORY_EVIDENCE_TYPE,
            MemoryRecordClass::Receipt => MEMORY_BATCH_TYPE,
        };
        if ko.metadata.type_name != expected_type {
            return Ok(IdentityProbe::Inconsistent(ProjectionFault::WrongType));
        }
        if ko.metadata.tenant != subject.tenant || ko.security.owner != subject.name {
            return Ok(IdentityProbe::Inconsistent(ProjectionFault::WrongOwner));
        }
        if ko.version != fwd.version {
            return Ok(IdentityProbe::Inconsistent(ProjectionFault::WrongVersion));
        }
        if !self.memory_writer_recorded(&fwd.koid)? {
            return Ok(IdentityProbe::Inconsistent(
                ProjectionFault::MissingWriterMarker,
            ));
        }
        if text_value(&ko.extensions, KEY) != Some(identity) {
            return Ok(IdentityProbe::Inconsistent(ProjectionFault::WrongIdentity));
        }
        match text_value(&ko.extensions, DIGEST).and_then(|h| decode_hex_32(h).ok()) {
            Some(d) if d == fwd.digest => {}
            _ => return Ok(IdentityProbe::Inconsistent(ProjectionFault::WrongDigest)),
        }
        let fresh = AuthManager::load(&self.repo)?;
        fresh.authorize(subject, &ko, Action::Read)?;
        self.auth
            .read()
            .unwrap()
            .authorize(subject, &ko, Action::Read)?;
        Ok(IdentityProbe::Hit(Box::new(ko)))
    }

    /// Stage derived `me/`/`mb/`/`mr/`/`mc/` + bumped `mm/` revision into the SAME
    /// `WriteBatch` as a `Writer::MemoryEvidence` canonical commit (called under `self.pipe`).
    /// Uses compact [`PendingIdentityContribution`]s (no full `KnowledgeObject` cloning, P2).
    ///
    /// - **R11-01:** If `meta.verified_at_head != 0 && meta.verified_at_head != previous_seq`,
    ///   invalidates the stale projection to `Dirty` instead of advancing its watermark.
    /// - **R11-03:** Validates both `mc/` rows via [`read_verified_capacity`] before extending
    ///   verified state and never initializes missing capacity from zero or forces `verified = true`.
    /// - **R11-05:** Propagates errors for `Active` projections so contradictory commits abort
    ///   instead of silently committing after an authoritative index decision.
    pub(crate) fn stage_memory_identity_commit_locked(
        &self,
        batch: &mut WriteBatch,
        committed: &[PendingIdentityContribution],
        previous_seq: u64,
        final_seq: u64,
    ) -> KResult<usize> {
        let Some(cfg) = &self.memory_scope_key else {
            return Ok(0);
        };
        if committed.is_empty() {
            return Ok(0);
        }
        let engine = self.repo.engine();
        // P0·3G: Configured handles whose key does not match the durable mbd/ binding
        // (or when the binding is absent/unreadable) MUST NOT maintain owner-local
        // watermarks; advance the store-wide opt-out watermark mwo/ instead.
        match read_activation_binding(engine) {
            Ok(Some(binding)) if binding.matches_key(cfg.key_version, cfg.key()) => {}
            _ => {
                stage_opt_out_watermark(batch, final_seq);
                return Ok(0);
            }
        }
        let mut by_scope: std::collections::BTreeMap<
            (u32, [u8; 32]),
            Vec<&PendingIdentityContribution>,
        > = std::collections::BTreeMap::new();
        for item in committed {
            let scope = item.contribution.scope;
            by_scope
                .entry((scope.key_version, scope.owner_token))
                .or_default()
                .push(item);
        }
        let mut dirty_staged = 0usize;
        for ((key_version, owner_token), items) in by_scope {
            let scope = PersistedOwnerScope {
                key_version,
                owner_token,
            };
            if engine.get(&encode_cleanup_pending_key(&scope))?.is_some() {
                stage_owner_watermark(batch, &scope, final_seq);
                continue;
            }
            // read_shadow_meta returns Ok(default) when mm/ is absent; Err is a real
            // store/codec/key-version error — fail closed so Active cannot drift silently.
            let meta = read_shadow_meta(engine, &scope)?;
            if meta.generation == 0
                || meta.key_version != cfg.key_version
                || !meta.phase.maintains_identity_index()
            {
                stage_owner_watermark(batch, &scope, final_seq);
                continue;
            }
            // P0·3G / R11-01: Never advance or re-certify a previously stale projection.
            // Compare against the owner-local watermark (max(mw/<scope>, mwo/)) so
            // unrelated non-memory writes and other owners' writes never dirty this scope.
            let _ = previous_seq;
            let owner_wm = effective_owner_watermark(engine, &scope)?;
            if meta.verified_at_head != 0 && meta.verified_at_head != owner_wm {
                stage_owner_watermark(batch, &scope, final_seq);
                let _ = stage_identity_dirty_locked(
                    batch,
                    &scope,
                    &meta,
                    "projection maintenance gap",
                )?;
                dirty_staged += 1;
                continue;
            }
            // R11-03: Validate existing verified capacity rows before extending verified state.
            // On missing/unverified capacity, invalidate to Dirty and retain canonical authority.
            if meta.verified_at_head > 0 {
                let cap_check = [MemoryRecordClass::Evidence, MemoryRecordClass::Receipt]
                    .into_iter()
                    .try_for_each(|class| {
                        read_verified_capacity(engine, meta.generation, &scope, class).map(|_| ())
                    });
                match cap_check {
                    Ok(()) => {}
                    Err(err @ KError::Store(_)) | Err(err @ KError::Retryable(_)) => {
                        return Err(err);
                    }
                    Err(err) => {
                        stage_owner_watermark(batch, &scope, final_seq);
                        let _ =
                            stage_identity_dirty_locked(batch, &scope, &meta, &err.to_string())?;
                        dirty_staged += 1;
                        continue;
                    }
                }
            }
            let stage_res: KResult<WriteBatch> = (|| {
                let mut ctx = IdentityMutationContext::new(meta.generation);
                for item in &items {
                    ctx.put(engine, &item.koid, item.contribution.clone())?;
                }
                let mut local = WriteBatch::default();
                ctx.finalize(&mut local);
                let next_rev = meta
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| invalid("memory projection revision overflow"))?;
                let verified_at_head = if meta.verified_at_head > 0 {
                    final_seq
                } else {
                    0
                };
                let next_meta = ShadowIndexMeta {
                    generation: meta.generation,
                    revision: next_rev,
                    phase: meta.phase,
                    key_version: meta.key_version,
                    verified_at_head,
                    dirty_reason: None,
                };
                local.puts.push((
                    encode_shadow_meta_key(&scope),
                    encode_shadow_meta_value(&next_meta)?,
                ));
                stage_owner_watermark(&mut local, &scope, final_seq);
                Ok(local)
            })();
            match stage_res {
                Ok(local) => {
                    batch.puts.extend(local.puts);
                    batch.dels.extend(local.dels);
                }
                Err(err) => {
                    // R11-05: For Active projections (which may have participated in authoritative
                    // uniqueness/capacity decisions), abort the commit instead of silently drifting.
                    if meta.phase == IndexPhase::Active {
                        return Err(err);
                    }
                    stage_owner_watermark(batch, &scope, final_seq);
                    let _ = stage_identity_dirty_locked(batch, &scope, &meta, &err.to_string())?;
                    dirty_staged += 1;
                }
            }
        }
        Ok(dirty_staged)
    }

    /// Stage `IndexPhase::Dirty` inside the SAME `WriteBatch` as a `ForgetMode::Tombstone`
    /// on a memory evidence object (called under `self.pipe`). Preserves canonical tombstone
    /// and replay semantics without breaking reverse-contribution version/byte invariants.
    /// Returns `true` if a `Dirty` transition was staged (caller records telemetry after `write_batch`).
    pub(crate) fn stage_memory_identity_tombstone_locked(
        &self,
        batch: &mut WriteBatch,
        head: &KnowledgeObject,
        final_seq: u64,
    ) -> KResult<bool> {
        if head.metadata.type_name != MEMORY_EVIDENCE_TYPE {
            return Ok(false);
        }
        let Some(cfg) = &self.memory_scope_key else {
            stage_opt_out_watermark(batch, final_seq);
            return Ok(false);
        };
        let engine = self.repo.engine();
        match read_activation_binding(engine) {
            Ok(Some(binding)) if binding.matches_key(cfg.key_version, cfg.key()) => {}
            _ => {
                stage_opt_out_watermark(batch, final_seq);
                return Ok(false);
            }
        }
        let scope = OwnerScope {
            tenant: head.metadata.tenant.clone(),
            owner: head.security.owner.clone(),
        }
        .derive_persisted(cfg.key_version, cfg.key());
        stage_owner_watermark(batch, &scope, final_seq);
        // Fail closed on real store/codec errors so Active cannot keep serving a tombstone.
        let meta = read_shadow_meta(self.repo.engine(), &scope)?;
        if meta.generation == 0
            || meta.key_version != cfg.key_version
            || !meta.phase.maintains_identity_index()
        {
            return Ok(false);
        }
        stage_identity_dirty_locked(batch, &scope, &meta, "memory evidence tombstoned")?;
        Ok(true)
    }

    /// Stage derived index cleanup into the SAME `WriteBatch` as a `ForgetMode::Erase`
    /// on a memory evidence object (called under `self.pipe`).
    /// - **R11-02:** Cleans derived entries across `Build | Shadow | Canary | Active | Dirty`
    ///   using validated historical reverse contributions (so tombstone-then-erase works).
    /// - **R11-02:** If `mm/` cannot be read, persists a durable `mx/` cleanup-pending marker
    ///   so the scope cannot regain authority while cleanup is outstanding, without blocking
    ///   legal erasure.
    /// - **R11-01:** Never advances `verified_at_head` when `meta.verified_at_head != previous_seq`.
    ///
    /// Returns `true` if a `Dirty` transition was staged (caller records telemetry after `write_batch`).
    pub(crate) fn stage_memory_identity_erase_locked(
        &self,
        batch: &mut WriteBatch,
        head: &KnowledgeObject,
        previous_seq: u64,
        final_seq: u64,
    ) -> KResult<bool> {
        if head.metadata.type_name != MEMORY_EVIDENCE_TYPE {
            return Ok(false);
        }
        let engine = self.repo.engine();
        // R16-01: While store-wide legacy cleanup is required, protect EVERY erasure across
        // all owners and key versions with a durable mu/<koid> obligation (deduplicated).
        if engine.get(LEGACY_CLEANUP_REQUIRED)?.is_some() {
            stage_mu_once(batch, &head.koid, final_seq);
        }
        let Some(cfg) = &self.memory_scope_key else {
            // P0·3G / R11-01: Advance the store-wide opt-out watermark so every
            // Active projection falls back canonically until re-verified.
            stage_opt_out_watermark(batch, final_seq);
            // R13-03: Metadata can be absent while orphaned derived rows remain.
            if has_projection_state(engine)? {
                stage_mu_once(batch, &head.koid, final_seq);
            }
            return Ok(false);
        };
        // R14-01 / R17-01: If a store-level activation binding exists and does NOT match the
        // configured key, OR is unreadable, OR is absent while derived rows exist (unbound legacy
        // store possibly containing multiple keys), record a durable mu/<koid> obligation.
        match read_activation_binding(engine) {
            Ok(Some(binding)) if !binding.matches_key(cfg.key_version, cfg.key()) => {
                stage_opt_out_watermark(batch, final_seq);
                stage_mu_once(batch, &head.koid, final_seq);
                return Ok(false);
            }
            Err(_) => {
                stage_opt_out_watermark(batch, final_seq);
                stage_mu_once(batch, &head.koid, final_seq);
                return Ok(false);
            }
            Ok(None) => {
                stage_opt_out_watermark(batch, final_seq);
                if has_derived_rows(engine)? {
                    stage_mu_once(batch, &head.koid, final_seq);
                }
            }
            Ok(Some(_)) => {}
        }
        let scope = OwnerScope {
            tenant: head.metadata.tenant.clone(),
            owner: head.security.owner.clone(),
        }
        .derive_persisted(cfg.key_version, cfg.key());
        if engine.get(&encode_cleanup_pending_key(&scope))?.is_some() {
            stage_mu_once(batch, &head.koid, final_seq);
            stage_owner_watermark(batch, &scope, final_seq);
            return Ok(false);
        }
        // A locator can identify its own rows, but absence or a stale locator cannot
        // prove completeness across scopes and generations. Keep the durable sweep.
        let mut postings_present = false;
        for family in POSTING_PREFIXES {
            if !engine.scan_page(family, None, 1)?.is_empty() {
                stage_mu_once(batch, &head.koid, final_seq);
                postings_present = true;
                break;
            }
        }
        let meta = match read_shadow_meta(engine, &scope) {
            Ok(m) => m,
            Err(_) => {
                // Legal erasure must not be blocked; persist a durable cleanup-pending marker
                // so this scope cannot regain authority until reconciled/rebuilt/verified.
                stage_cleanup_pending(batch, &scope);
                self.memory_identity_metrics
                    .record_dirty(DirtyPublication::Failed);
                return Ok(false);
            }
        };
        if meta.generation == 0 {
            // R14-01: Other key scopes and metadata-less orphans need key-independent recovery.
            if has_projection_state(engine)? {
                stage_mu_once(batch, &head.koid, final_seq);
            }
            return Ok(false);
        }
        if meta.key_version != cfg.key_version || !meta.phase.requires_erasure_cleanup() {
            return Ok(false);
        }
        let Some(identity) = text_value(&head.extensions, KEY) else {
            stage_cleanup_pending(batch, &scope);
            stage_identity_dirty_locked(
                batch,
                &scope,
                &meta,
                "erase target missing key extension",
            )?;
            return Ok(true);
        };
        // R12-01: Clean every registered generation (including retired/abandoned generations),
        // not only meta.generation.
        let generations = list_owner_generations(engine, &scope, meta.generation)?;
        if postings_present {
            let priority_order = std::iter::once(meta.generation).chain(
                generations
                    .iter()
                    .copied()
                    .filter(|&gen| gen != meta.generation),
            );
            let mut remaining = INLINE_POSTING_ERASE_ROWS;
            for gen in priority_order.take(INLINE_POSTING_ERASE_GENERATIONS) {
                if remaining < 2 {
                    break;
                }
                let before = batch.dels.len();
                // Missing, oversized, and unreadable locators stay covered by the queued sweep.
                if let Ok(true) =
                    stage_posting_delete(engine, batch, gen, &scope, &head.koid, remaining)
                {
                    remaining -= batch.dels.len() - before;
                }
            }
        }
        let mut current_ok = false;
        let mut current_err: Option<KError> = None;
        for gen in generations {
            let is_current = gen == meta.generation;
            let rev_key = encode_reverse_key(gen, &head.koid);
            if !is_current && engine.get(&rev_key)?.is_none() {
                // R13-02: Absence of reverse record does not prove the forward key is absent.
                let fwd_key = encode_identity_key(
                    identity_prefix_for(MemoryRecordClass::Evidence),
                    gen,
                    &scope,
                    identity,
                );
                match engine.get(&fwd_key)? {
                    None => continue,
                    Some(raw) => match decode_forward_value(&raw) {
                        Ok(fwd) if fwd.koid == head.koid => {
                            batch.dels.push(fwd_key);
                            continue;
                        }
                        Ok(_) => continue,
                        Err(_) => {
                            stage_cleanup_pending(batch, &scope);
                            self.memory_identity_metrics
                                .record_dirty(DirtyPublication::Failed);
                            continue;
                        }
                    },
                }
            }
            let allow_historical = !is_current || meta.phase == IndexPhase::Dirty;
            let mut ctx = IdentityMutationContext::new(gen);
            match stage_derived_cleanup(
                engine,
                &mut ctx,
                gen,
                head,
                &scope,
                identity,
                cfg.key_version,
                cfg.key(),
                allow_historical,
            ) {
                Ok(_) => {
                    ctx.finalize(batch);
                    if is_current {
                        current_ok = true;
                    }
                }
                Err(err) => {
                    if is_current {
                        current_err = Some(err);
                    } else {
                        // R13-02: Deduplicated durable cleanup obligation on historical failure.
                        stage_cleanup_pending(batch, &scope);
                        self.memory_identity_metrics
                            .record_dirty(DirtyPublication::Failed);
                    }
                }
            }
        }
        if let Some(err) = current_err {
            // R13-02: Current-generation cleanup failure MUST also persist mx/ so
            // reconcile_memory_identity_cleanup() can recover it later.
            stage_cleanup_pending(batch, &scope);
            stage_identity_dirty_locked(batch, &scope, &meta, &err.to_string())?;
            return Ok(true);
        }
        if !current_ok {
            return Ok(false);
        }
        let _ = previous_seq;
        let owner_wm = effective_owner_watermark(engine, &scope)?;
        let is_stale = meta.verified_at_head != 0 && meta.verified_at_head != owner_wm;
        stage_owner_watermark(batch, &scope, final_seq);
        if is_stale {
            stage_identity_dirty_locked(
                batch,
                &scope,
                &meta,
                "projection maintenance gap on erase",
            )?;
            return Ok(true);
        }
        let next_rev = meta
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid("memory projection revision overflow"))?;
        let next_meta = ShadowIndexMeta {
            generation: meta.generation,
            revision: next_rev,
            phase: meta.phase,
            key_version: meta.key_version,
            verified_at_head: if meta.verified_at_head > 0 {
                final_seq
            } else {
                0
            },
            dirty_reason: meta.dirty_reason,
        };
        batch.puts.push((
            encode_shadow_meta_key(&scope),
            encode_shadow_meta_value(&next_meta)?,
        ));
        Ok(false)
    }

    /// R13-03: Count durable key-independent `mu/` erase obligations.
    pub fn pending_memory_erase_obligations(&self) -> KResult<usize> {
        Ok(self.repo.engine().scan(UNCONFIGURED_ERASE_PREFIX)?.len())
    }

    /// R14-02: Bounded check for any outstanding `mu/` erase obligations.
    pub fn has_pending_memory_erases(&self) -> KResult<bool> {
        Ok(!self
            .repo
            .engine()
            .scan_page(UNCONFIGURED_ERASE_PREFIX, None, 1)?
            .is_empty())
    }

    /// R14-02: Bounded administrative recovery for key-independent `mu/` erase obligations.
    ///
    /// A new sweep selects erased KOIDs up to the obligation limit and keeps that set
    /// across restarts. Each call performs a bounded sweep of identity and temporal posting
    /// rows across generations and key versions without needing the original owner or key.
    /// Zero budgets are rounded up to one. The final batch marks affected projections
    /// Dirty and retires the selected obligations.
    pub fn reconcile_unconfigured_memory_erases(
        &self,
        budget: EraseRecoveryBudget,
    ) -> KResult<EraseRecoveryReport> {
        let max_obligations = budget.max_obligations.max(1);
        let max_rows = budget.max_rows.max(1);
        let _pipe = self.pipe.lock().unwrap();
        let engine = self.repo.engine();

        // R15-04: Load an in-flight durable recovery cursor or freeze a new target set from mu/.
        let mut cursor = match engine.get(RECOVERY_CURSOR_KEY)? {
            Some(raw) => EraseRecoveryCursor::decode(&raw)?,
            None => {
                let pending = engine.scan_page(UNCONFIGURED_ERASE_PREFIX, None, max_obligations)?;
                if pending.is_empty() {
                    return Ok(EraseRecoveryReport::default());
                }
                let target_koids = pending
                    .into_iter()
                    .map(|(key, _)| decode_unconfigured_erase_key(&key))
                    .collect::<KResult<Vec<_>>>()?;
                EraseRecoveryCursor::new(target_koids)
            }
        };

        let examined = cursor.target_koids.len();
        let target_set: std::collections::BTreeSet<[u8; 16]> =
            cursor.target_koids.iter().copied().collect();
        let mut rows_seen = 0usize;
        let mut all_phases_done = false;
        let mut batch = WriteBatch::default();

        while rows_seen < max_rows {
            let left = max_rows - rows_seen;
            let page_limit = left.min(256);
            let prefix = cursor.phase.prefix();
            let page = engine.scan_page(prefix, cursor.last_key.as_deref(), page_limit)?;
            if page.is_empty() {
                // Current phase reached EOF cleanly — advance to next phase or finalize.
                match cursor.phase.next() {
                    Some(next_phase) => {
                        cursor.phase = next_phase;
                        cursor.last_key = None;
                        continue;
                    }
                    None => {
                        all_phases_done = true;
                        break;
                    }
                }
            }
            rows_seen += page.len();
            let last_key = page.last().unwrap().0.clone();

            match cursor.phase {
                EraseRecoveryPhase::Reverse => {
                    // R15-02: Delete ONLY matching reverse (mr/) entries here; never speculatively
                    // delete a forward key derived from a potentially corrupted reverse value.
                    // R15-03: Propagate malformed reverse keys/values so mu/ is preserved.
                    for (k, v) in page {
                        if k.len() != prefix.len() + 1 + 8 + 16 {
                            return Err(KError::Codec("malformed reverse key in recovery".into()));
                        }
                        let koid_bytes: [u8; 16] = k[k.len() - 16..].try_into().unwrap();
                        if !target_set.contains(&koid_bytes) {
                            continue;
                        }
                        let gen = u64::from_be_bytes(
                            k[prefix.len() + 1..prefix.len() + 9].try_into().unwrap(),
                        );
                        let rc = decode_reverse_value(&v)?;
                        batch.dels.push(k);
                        cursor.cleaned_gens.insert(gen);
                        cursor
                            .affected_scopes
                            .insert((rc.scope.key_version, rc.scope.owner_token), rc.scope);
                    }
                }
                EraseRecoveryPhase::EvidenceForward | EraseRecoveryPhase::ReceiptForward => {
                    // R15-02: Delete forward (me/ or mb/) ONLY when its own decoded KOID matches
                    // a target obligation, and record its scope so forward-only orphans invalidate mm/.
                    // R15-03: Propagate malformed forward keys/values so mu/ is preserved.
                    for (k, v) in page {
                        let (gen, scope, _) = decode_identity_key(prefix, &k)?;
                        let fwd = decode_forward_value(&v)?;
                        if target_set.contains(&fwd.koid.0) {
                            batch.dels.push(k);
                            cursor.cleaned_gens.insert(gen);
                            cursor
                                .affected_scopes
                                .insert((scope.key_version, scope.owner_token), scope);
                        }
                    }
                }
                phase => {
                    // Forward-only rows can survive a missing or corrupt locator.
                    for (key, _) in page {
                        let (generation, scope, koid) = match phase {
                            EraseRecoveryPhase::PostingTime => {
                                let row = decode_time_posting_key(&key)?;
                                (row.generation, row.scope, row.koid)
                            }
                            EraseRecoveryPhase::PostingEntity => {
                                let row = decode_entity_posting_key(&key)?;
                                (row.generation, row.scope, row.koid)
                            }
                            EraseRecoveryPhase::PostingReverse => decode_posting_reverse_key(&key)?,
                            _ => unreachable!("identity phases handled above"),
                        };
                        if target_set.contains(&koid.0) {
                            batch.dels.push(key);
                            cursor.cleaned_gens.insert(generation);
                            cursor
                                .affected_scopes
                                .insert((scope.key_version, scope.owner_token), scope);
                        }
                    }
                }
            }

            cursor.last_key = Some(last_key);
        }

        let completed = if all_phases_done {
            // R15-03: Propagate metadata read errors so incomplete invalidation preserves mu/.
            for scope in cursor.affected_scopes.values() {
                let meta = read_shadow_meta(engine, scope)?;
                if meta.generation > 0 && meta.phase != IndexPhase::Dirty {
                    let _ = stage_identity_dirty_locked(
                        &mut batch,
                        scope,
                        &meta,
                        "reconciled unconfigured erase obligation",
                    )?;
                }
            }
            for koid_bytes in &cursor.target_koids {
                let mut mu_key = Vec::with_capacity(UNCONFIGURED_ERASE_PREFIX.len() + 16);
                mu_key.extend_from_slice(UNCONFIGURED_ERASE_PREFIX);
                mu_key.extend_from_slice(koid_bytes);
                batch.dels.push(mu_key);
            }
            batch.dels.push(RECOVERY_CURSOR_KEY.to_vec());
            examined
        } else {
            // R15-04: Persist updated cursor atomically with this page's deletions.
            batch
                .puts
                .push((RECOVERY_CURSOR_KEY.to_vec(), cursor.encode()));
            0
        };

        // R16-04: Compute has_more BEFORE write_batch so a post-commit read failure can never
        // make an already-committed recovery appear unsuccessful.
        let has_more = if all_phases_done {
            let mut after = None;
            loop {
                let page = engine.scan_page(UNCONFIGURED_ERASE_PREFIX, after.as_deref(), 1)?;
                let Some((key, _)) = page.into_iter().next() else {
                    break false;
                };
                if !target_set.contains(&decode_unconfigured_erase_key(&key)?) {
                    break true;
                }
                after = Some(key);
            }
        } else {
            true
        };

        engine.write_batch(&batch)?;
        Ok(EraseRecoveryReport {
            examined,
            completed,
            has_more,
            generations_cleaned: cursor.cleaned_gens.len(),
        })
    }

    /// Reconcile a durable `mx/` marker, releasing the writer mutex between page commits.
    /// Each successful page removes rows durably. The marker stays until every registered
    /// generation and the legacy metadata generation have been drained.
    /// Returns true if this call cleared the marker.
    pub fn reconcile_memory_identity_cleanup(&self, subject: &Subject) -> KResult<bool> {
        let cfg = self
            .memory_scope_key
            .as_ref()
            .ok_or_else(|| invalid("memory scope key is not configured"))?;
        let scope = OwnerScope::from_subject(subject).derive_persisted(cfg.key_version, cfg.key());
        let mut invalidations = 0;
        loop {
            match self.reconcile_memory_identity_cleanup_page(&scope)? {
                ScopedCleanupPage::Absent => return Ok(false),
                ScopedCleanupPage::Progress => invalidations = 0,
                ScopedCleanupPage::Invalidated => {
                    invalidations += 1;
                    if invalidations >= MAX_SCOPED_CLEANUP_INVALIDATIONS {
                        return Err(KError::Retryable(
                            "scoped cleanup repeatedly invalidated".into(),
                        ));
                    }
                }
                ScopedCleanupPage::Finished => return Ok(true),
            }
        }
    }

    fn reconcile_memory_identity_cleanup_page(
        &self,
        scope: &PersistedOwnerScope,
    ) -> KResult<ScopedCleanupPage> {
        let engine = self.repo.engine();
        let mx_key = encode_cleanup_pending_key(scope);
        let hw_key = encode_global_gen_hw_key();
        let high_water = engine.get(&hw_key)?;
        let Some(marker) = engine.get(&mx_key)? else {
            return Ok(ScopedCleanupPage::Absent);
        };
        let planned = Self::plan_scoped_cleanup_page(engine, scope, &mx_key, &marker);
        let _pipe = self.pipe.lock().unwrap();
        // Another cleanup may have advanced the marker. The generation high-water
        // also fences an old plan if cleanup completed and the scope was rebuilt.
        if engine.get(&mx_key)?.as_ref() != Some(&marker) || engine.get(&hw_key)? != high_water {
            return Ok(ScopedCleanupPage::Invalidated);
        }
        let (batch, progress) = planned?;
        engine.write_batch(&batch)?;
        Ok(progress)
    }

    fn validate_scoped_cleanup_key(key: &[u8], prefix: &[u8], family: usize) -> KResult<()> {
        let suffix = key
            .strip_prefix(prefix)
            .ok_or_else(|| KError::Codec("scoped cleanup key prefix mismatch".into()))?;
        match family {
            0 if suffix.len() == 16 => Ok(()),
            0 => Err(KError::Codec("invalid reverse KOID key length".into())),
            1 => decode_identity_key(identity_prefix_for(MemoryRecordClass::Evidence), key)
                .map(|_| ()),
            2 => decode_identity_key(identity_prefix_for(MemoryRecordClass::Receipt), key)
                .map(|_| ()),
            3 => decode_time_posting_key(key).map(|_| ()),
            4 => decode_entity_posting_key(key).map(|_| ()),
            5 => decode_posting_reverse_key(key).map(|_| ()),
            _ => Err(KError::Codec("invalid scoped cleanup key family".into())),
        }
    }

    fn scoped_cleanup_ranges(generation: u64, scope: &PersistedOwnerScope) -> [Vec<u8>; 6] {
        let reverse = [
            P_MEM_REVERSE,
            &[IDENTITY_FORMAT_V1],
            &generation.to_be_bytes(),
        ]
        .concat();
        let [time, entity, posting_reverse] =
            POSTING_PREFIXES.map(|family| posting_scope_prefix(family, generation, scope));
        [
            reverse,
            scope_prefix(
                identity_prefix_for(MemoryRecordClass::Evidence),
                generation,
                scope,
            ),
            scope_prefix(
                identity_prefix_for(MemoryRecordClass::Receipt),
                generation,
                scope,
            ),
            time,
            entity,
            posting_reverse,
        ]
    }

    fn require_empty_cleanup_ranges(engine: &dyn StorageEngine, ranges: &[Vec<u8>]) -> KResult<()> {
        for prefix in ranges {
            if !engine.scan_page(prefix, None, 1)?.is_empty() {
                return Err(KError::Codec(
                    "scoped cleanup cursor skipped remaining rows".into(),
                ));
            }
        }
        Ok(())
    }

    fn readable_cleanup_generation(
        engine: &dyn StorageEngine,
        scope: &PersistedOwnerScope,
    ) -> KResult<u64> {
        match read_shadow_meta(engine, scope) {
            Ok(meta) => Ok(meta.generation),
            Err(KError::Codec(_)) => Ok(0),
            Err(err) => Err(err),
        }
    }

    fn stage_scoped_capacity_deletes(
        batch: &mut WriteBatch,
        generation: u64,
        scope: &PersistedOwnerScope,
    ) {
        for class in [MemoryRecordClass::Evidence, MemoryRecordClass::Receipt] {
            batch.del(encode_capacity_key(generation, scope, class));
        }
    }

    fn plan_scoped_cleanup_page(
        engine: &dyn StorageEngine,
        scope: &PersistedOwnerScope,
        mx_key: &[u8],
        marker: &[u8],
    ) -> KResult<(WriteBatch, ScopedCleanupPage)> {
        let mut cursor = if marker == [1] {
            let legacy_generation = Self::readable_cleanup_generation(engine, scope)?;
            ScopedCleanupCursor {
                legacy_generation,
                ..Default::default()
            }
        } else {
            ScopedCleanupCursor::decode(marker)?
        };

        if cursor.generation != 0
            && engine
                .get(&encode_owner_generation_key(scope, cursor.generation))?
                .is_some()
                != cursor.registered
        {
            return Err(KError::Codec(
                "scoped cleanup generation registration changed".into(),
            ));
        }
        if cursor.generation == 0 {
            let registry_prefix = encode_owner_generation_prefix(scope);
            let after = (cursor.registry_after != 0)
                .then(|| encode_owner_generation_key(scope, cursor.registry_after));
            let registration = engine
                .scan_page(&registry_prefix, after.as_deref(), 1)?
                .into_iter()
                .next();
            if let Some((key, _)) = registration {
                let bytes = key
                    .strip_prefix(registry_prefix.as_slice())
                    .and_then(|suffix| suffix.try_into().ok())
                    .ok_or_else(|| KError::Codec("invalid cleanup generation key".into()))?;
                cursor.generation = u64::from_be_bytes(bytes);
                if cursor.generation <= cursor.registry_after {
                    return Err(KError::Codec("invalid cleanup generation order".into()));
                }
                cursor.registered = true;
            } else {
                cursor.generation = cursor.legacy_generation;
            }
        }

        let mut batch = WriteBatch::new();
        let generation = cursor.generation;
        if generation != 0 {
            let prefixes = Self::scoped_cleanup_ranges(generation, scope);
            for (family, prefix) in prefixes.iter().enumerate().skip(cursor.family) {
                let after = (family == cursor.family && !cursor.after.is_empty())
                    .then_some(cursor.after.as_slice());
                if let Some(after) = after {
                    Self::validate_scoped_cleanup_key(after, prefix, family)?;
                }
                let page = engine.scan_page(prefix, after, SCOPED_CLEANUP_PAGE_ROWS)?;
                if page.is_empty() {
                    continue;
                }
                let mut last_valid = after.map_or_else(Vec::new, <[u8]>::to_vec);
                for (key, value) in page {
                    if !key.starts_with(prefix) {
                        return Err(KError::Codec("scoped cleanup key prefix mismatch".into()));
                    }
                    let shape = Self::validate_scoped_cleanup_key(&key, prefix, family);
                    if family == 0 {
                        shape?;
                        if decode_reverse_value(&value)?.scope != *scope {
                            return Err(KError::Codec("reverse generation scope mismatch".into()));
                        }
                        last_valid.clone_from(&key);
                    } else if shape.is_ok() {
                        last_valid.clone_from(&key);
                    }
                    // Scope-prefixed rows can be removed even when their suffix
                    // is corrupt. Resume from the last structurally valid key.
                    batch.del(key);
                }
                cursor.family = family;
                cursor.after = last_valid;
                batch.put(mx_key.to_vec(), cursor.encode()?);
                return Ok((batch, ScopedCleanupPage::Progress));
            }
            // The seek records progress; it cannot prove the earlier rows are gone.
            Self::require_empty_cleanup_ranges(engine, &prefixes)?;
            Self::stage_scoped_capacity_deletes(&mut batch, generation, scope);
        }
        if cursor.registered {
            batch.del(encode_owner_generation_key(scope, generation));
            let next = ScopedCleanupCursor {
                registry_after: generation,
                legacy_generation: if cursor.legacy_generation == generation {
                    0
                } else {
                    cursor.legacy_generation
                },
                ..Default::default()
            };
            batch.put(mx_key.to_vec(), next.encode()?);
            return Ok((batch, ScopedCleanupPage::Progress));
        }
        let registry_prefix = encode_owner_generation_prefix(scope);
        if !engine.scan_page(&registry_prefix, None, 1)?.is_empty() {
            return Err(KError::Codec(
                "scoped cleanup cursor skipped a generation".into(),
            ));
        }
        let metadata_generation = Self::readable_cleanup_generation(engine, scope)?;
        if metadata_generation != 0 && metadata_generation != generation {
            let prefixes = Self::scoped_cleanup_ranges(metadata_generation, scope);
            Self::require_empty_cleanup_ranges(engine, &prefixes)?;
            Self::stage_scoped_capacity_deletes(&mut batch, metadata_generation, scope);
        }
        batch.put(
            encode_shadow_meta_key(scope),
            encode_shadow_meta_value(&ShadowIndexMeta {
                generation: 0,
                revision: 1,
                phase: IndexPhase::Dirty,
                key_version: scope.key_version,
                verified_at_head: 0,
                dirty_reason: Some("cleanup reconciled; rebuild required".into()),
            })?,
        );
        batch.del(mx_key.to_vec());
        Ok((batch, ScopedCleanupPage::Finished))
    }
}

#[cfg(test)]
mod tests {
    use super::super::postings::encode_posting_reverse_key;
    use super::super::postings_ops::stage_posting_put;
    use super::*;
    use crate::{EvidenceMethod, ForgetMode, MemoryEngine};
    use std::sync::Mutex;

    const KEY_V1: [u8; 32] = [0x42; 32];

    fn kernel_with_key() -> (Kernel, Arc<MemoryEngine>) {
        let store = Arc::new(MemoryEngine::new());
        let cfg = MemoryScopeKeyConfig::new(1, KEY_V1).unwrap();
        let k = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11)
            .unwrap()
            .with_memory_scope_key(cfg);
        (k, store)
    }

    fn alice() -> Subject {
        let mut s = Subject::new("alice");
        s.roles = vec!["agent".into()];
        s.tenant = Some("tenant-a".into());
        s
    }

    fn rec(source: &str, event_id: &str, content: &str) -> MemoryEvidenceRecord {
        MemoryEvidenceRecord {
            source_id: source.into(),
            event_id: Some(event_id.into()),
            content: content.into(),
            modality: "text".into(),
            observed_at_ms: Some(1000),
            evidence: vec![Evidence::new(source, EvidenceMethod::HumanProvided)],
            ..Default::default()
        }
    }

    #[test]
    fn scope_key_config_validates_redacts_and_propagates_through_clone_handle() {
        assert!(MemoryScopeKeyConfig::new(0, KEY_V1).is_err());
        assert!(MemoryScopeKeyConfig::new(1, [0u8; 32]).is_err());
        let cfg = MemoryScopeKeyConfig::new(3, KEY_V1).unwrap();
        let dbg = format!("{cfg:?}");
        assert!(dbg.contains("redacted"));
        assert!(!dbg.contains("66, 66"));

        let (k, _) = kernel_with_key();
        let h = k.clone_handle();
        assert_eq!(k.memory_scope_key_version(), Some(1));
        assert_eq!(h.memory_scope_key_version(), Some(1));
    }

    #[test]
    fn promote_rejects_dirty_and_unverified_transitions() {
        let (k, _) = kernel_with_key();
        let a = alice();
        let built = k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        // Unverified Shadow cannot promote to Active.
        assert!(k
            .promote_memory_identity_index(&a, built.generation, built.revision, IndexPhase::Active)
            .is_err());
        // Verify -> Shadow (verified) -> Active succeeds.
        let verified = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let active = k
            .promote_memory_identity_index(
                &a,
                verified.generation,
                verified.revision,
                IndexPhase::Active,
            )
            .unwrap();
        assert_eq!(active.phase, IndexPhase::Active);
        assert!(active.revision > verified.revision);
        // Mark Dirty -> Dirty -> Active MUST be rejected.
        let dirty = k
            .mark_memory_identity_dirty(&a, 1, &KEY_V1, "fault")
            .unwrap();
        assert!(k
            .promote_memory_identity_index(&a, dirty.generation, dirty.revision, IndexPhase::Active)
            .is_err());
    }

    /// Verified: An Active owner appending new events performs ZERO full canonical owner
    /// inventory scans and stays clean on parity verification.
    #[test]
    fn active_index_new_event_performs_zero_canonical_scans() {
        let (k, _) = kernel_with_key();
        let a = alice();
        k.append_memory_evidence(a.clone(), "seed", vec![rec("s1", "e1", "seed")])
            .unwrap();
        let _built = k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k.promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();

        let before = k.memory_identity_metrics();
        k.append_memory_evidence(a.clone(), "new-1", vec![rec("s1", "e2", "brand new")])
            .unwrap();
        let after = k.memory_identity_metrics();
        assert_eq!(
            after.canonical_scans - before.canonical_scans,
            0,
            "Active append must perform zero full canonical inventory scans"
        );
        assert!(
            after.indexed_probes > before.indexed_probes,
            "Active append must probe the forward index directly"
        );
        assert!(k
            .verify_memory_identity_shadow(&a, 1, &KEY_V1)
            .unwrap()
            .is_clean());
    }

    /// Verified: Append -> Tombstone -> Erase leaves Active projection Dirty on Tombstone
    /// (preserving canonical semantics) and succeeds cleanly on Erase.
    #[test]
    fn append_tombstone_erase_maintains_projection_safety() {
        let (k, _) = kernel_with_key();
        let a = alice();
        k.append_memory_evidence(a.clone(), "b-te", vec![rec("s1", "e-te", "lifecycle")])
            .unwrap();
        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k.promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();

        let koid = k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap()[0].koid;
        k.forget(&a, &koid, ForgetMode::Tombstone, None, None)
            .unwrap();
        assert_eq!(
            k.memory_identity_shadow_meta(&a, 1, &KEY_V1).unwrap().phase,
            IndexPhase::Dirty
        );
        k.forget(&a, &koid, ForgetMode::Erase, None, None).unwrap();
    }

    #[test]
    fn projection_fence_rejects_generation_and_revision_changes() {
        let (k, _) = kernel_with_key();
        let a = alice();
        let scope = OwnerScope::from_subject(&a).derive_persisted(1, &KEY_V1);
        let fence = MemoryProjectionFence {
            scope,
            generation: 2,
            revision: 5,
            phase: IndexPhase::Active,
            key_version: 1,
        };
        let matching = ShadowIndexMeta {
            generation: 2,
            revision: 5,
            phase: IndexPhase::Active,
            key_version: 1,
            verified_at_head: 10,
            dirty_reason: None,
        };
        assert!(validate_projection_fence(&matching, &fence).is_ok());

        let mut gen_changed = matching.clone();
        gen_changed.generation = 3;
        assert!(matches!(
            validate_projection_fence(&gen_changed, &fence),
            Err(KError::Retryable(_))
        ));

        let mut rev_changed = matching.clone();
        rev_changed.revision = 6;
        assert!(matches!(
            validate_projection_fence(&rev_changed, &fence),
            Err(KError::Retryable(_))
        ));

        let mut phase_changed = matching;
        phase_changed.phase = IndexPhase::Dirty;
        assert!(matches!(
            validate_projection_fence(&phase_changed, &fence),
            Err(KError::Retryable(_))
        ));

        // Verify live kernel check_projection_fence detects revision bump with no journal write.
        k.append_memory_evidence(a.clone(), "pf-seed", vec![rec("s1", "pf1", "seed")])
            .unwrap();
        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let active = k
            .promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();
        let live_fence = MemoryProjectionFence {
            scope,
            generation: active.generation,
            revision: active.revision,
            phase: active.phase,
            key_version: active.key_version,
        };
        assert!(k.check_projection_fence(&live_fence).is_ok());
        // Demote without touching the canonical journal.
        k.promote_memory_identity_index(&a, active.generation, active.revision, IndexPhase::Shadow)
            .unwrap();
        assert!(matches!(
            k.check_projection_fence(&live_fence),
            Err(KError::Retryable(_))
        ));
    }

    #[test]
    fn active_500_record_batch_avoids_canonical_scans_and_verifies_clean() {
        let (k, _) = kernel_with_key();
        let a = alice();
        k.append_memory_evidence(a.clone(), "b500-seed", vec![rec("s1", "e0", "seed")])
            .unwrap();
        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k.promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();

        let batch: Vec<_> = (1..=500)
            .map(|i| rec("s1", &format!("e{i}"), &format!("payload-{i}")))
            .collect();
        let before = k.memory_identity_metrics();
        let res = k.append_memory_evidence(a.clone(), "b500", batch).unwrap();
        let after = k.memory_identity_metrics();
        assert_eq!(res.inserted, 500);
        assert_eq!(res.deduplicated, 0);
        assert_eq!(
            after.canonical_scans - before.canonical_scans,
            0,
            "500-record Active batch must perform zero canonical inventory scans"
        );
        assert!(k
            .verify_memory_identity_shadow(&a, 1, &KEY_V1)
            .unwrap()
            .is_clean());
    }

    #[test]
    fn erase_after_projection_becomes_dirty_still_succeeds() {
        let (k, _) = kernel_with_key();
        let a = alice();
        k.append_memory_evidence(a.clone(), "b-dirty-erase", vec![rec("s1", "ede", "bye")])
            .unwrap();
        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k.promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();
        let koid = k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap()[0].koid;
        let dirty = k
            .mark_memory_identity_dirty(&a, 1, &KEY_V1, "simulated fault")
            .unwrap();
        assert_eq!(dirty.phase, IndexPhase::Dirty);
        assert!(k.memory_identity_metrics().dirty_persisted >= 1);
        k.forget(&a, &koid, ForgetMode::Erase, None, None).unwrap();
        assert!(k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap().is_empty());
    }

    #[test]
    fn active_same_batch_duplicate_matching_and_conflicting_digest() {
        let (k, _) = kernel_with_key();
        let a = alice();
        k.append_memory_evidence(a.clone(), "dup-seed", vec![rec("s1", "d0", "seed")])
            .unwrap();
        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k.promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();

        let before = k.memory_identity_metrics().canonical_scans;
        // Same-batch identical duplicate deduplicates cleanly.
        let r = k
            .append_memory_evidence(
                a.clone(),
                "dup-ok",
                vec![rec("s1", "d1", "same"), rec("s1", "d1", "same")],
            )
            .unwrap();
        assert_eq!(r.inserted, 1);
        assert_eq!(r.deduplicated, 1);
        // Same-batch conflicting duplicate fails cleanly.
        let err = k
            .append_memory_evidence(
                a.clone(),
                "dup-bad",
                vec![rec("s1", "d2", "one"), rec("s1", "d2", "two")],
            )
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("event identity already used with different content"));
        // Cross-batch replay of existing event with conflicting content also fails cleanly.
        let err2 = k
            .append_memory_evidence(a.clone(), "dup-cross", vec![rec("s1", "d1", "mutated")])
            .unwrap_err();
        assert!(err2
            .to_string()
            .contains("event identity already used with different content"));
        assert_eq!(k.memory_identity_metrics().canonical_scans - before, 0);
        assert!(k
            .verify_memory_identity_shadow(&a, 1, &KEY_V1)
            .unwrap()
            .is_clean());
    }

    #[test]
    fn failed_atomic_commit_leaves_canonical_and_derived_state_unchanged() {
        struct FailNextWriteBatch {
            inner: Arc<MemoryEngine>,
            fail_next: std::sync::atomic::AtomicBool,
        }

        impl crate::storage::store::StorageEngine for FailNextWriteBatch {
            fn get(&self, key: &[u8]) -> KResult<Option<Vec<u8>>> {
                self.inner.get(key)
            }
            fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
                self.inner.scan(prefix)
            }
            fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
                if self.fail_next.swap(false, Ordering::SeqCst) {
                    return Err(KError::Store("injected atomic commit failure".into()));
                }
                self.inner.write_batch(batch)
            }
            fn scan_from(&self, prefix: &[u8], start: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
                self.inner.scan_from(prefix, start)
            }
            fn scan_page(
                &self,
                prefix: &[u8],
                after: Option<&[u8]>,
                limit: usize,
            ) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
                self.inner.scan_page(prefix, after, limit)
            }
        }

        let inner = Arc::new(MemoryEngine::new());
        let faulty = Arc::new(FailNextWriteBatch {
            inner: inner.clone(),
            fail_next: std::sync::atomic::AtomicBool::new(false),
        });
        let cfg = MemoryScopeKeyConfig::new(1, KEY_V1).unwrap();
        let k = Kernel::open(faulty.clone(), Arc::new(ManualClock::new(10_000)), 11)
            .unwrap()
            .with_memory_scope_key(cfg);
        let a = alice();
        k.append_memory_evidence(a.clone(), "fa-seed", vec![rec("s1", "fa1", "seed")])
            .unwrap();
        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let active = k
            .promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();

        faulty.fail_next.store(true, Ordering::SeqCst);
        let err = k
            .append_memory_evidence(a.clone(), "fa-fail", vec![rec("s1", "fa2", "nope")])
            .unwrap_err();
        assert!(matches!(err, KError::Store(_)));

        let meta_after = k.memory_identity_shadow_meta(&a, 1, &KEY_V1).unwrap();
        assert_eq!(meta_after.revision, active.revision);
        assert_eq!(k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap().len(), 1);
        assert!(k
            .verify_memory_identity_shadow(&a, 1, &KEY_V1)
            .unwrap()
            .is_clean());
    }

    #[test]
    fn active_dirty_rebuild_verify_active_lifecycle() {
        let (k, _) = kernel_with_key();
        let a = alice();
        k.append_memory_evidence(a.clone(), "cyc-1", vec![rec("s1", "c1", "one")])
            .unwrap();
        let b1 = k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let v1 = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k.promote_memory_identity_index(&a, v1.generation, v1.revision, IndexPhase::Active)
            .unwrap();

        let dirty = k
            .mark_memory_identity_dirty(&a, 1, &KEY_V1, "cycle fault")
            .unwrap();
        assert_eq!(dirty.phase, IndexPhase::Dirty);
        // Appends continue via canonical fallback while Dirty.
        k.append_memory_evidence(a.clone(), "cyc-2", vec![rec("s1", "c2", "two")])
            .unwrap();
        // Rebuild -> new generation -> verify -> promote back to Active.
        let b2 = k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        assert!(b2.generation > b1.generation);
        let v2 = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        assert!(v2.is_clean());
        let active2 = k
            .promote_memory_identity_index(&a, v2.generation, v2.revision, IndexPhase::Active)
            .unwrap();
        assert_eq!(active2.phase, IndexPhase::Active);
        assert_eq!(active2.generation, b2.generation);

        let before = k.memory_identity_metrics().canonical_scans;
        k.append_memory_evidence(a.clone(), "cyc-3", vec![rec("s1", "c3", "three")])
            .unwrap();
        assert_eq!(k.memory_identity_metrics().canonical_scans - before, 0);
        assert!(k
            .verify_memory_identity_shadow(&a, 1, &KEY_V1)
            .unwrap()
            .is_clean());
    }

    #[test]
    fn indexed_and_canonical_capacity_boundary_equivalence() {
        let (k, store) = kernel_with_key();
        let a = alice();
        // Seed one real committed KnowledgeObject so we compare real encoded sizes.
        k.append_memory_evidence(a.clone(), "cap-seed", vec![rec("s1", "cap0", "hello")])
            .unwrap();
        let inv = k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap();
        let encoded_bytes: u64 = inv.iter().map(|ko| codec::encode_ko(ko).len() as u64).sum();
        let cap = OwnerCapacity {
            count: inv.len() as u64,
            encoded_bytes,
            verified: true,
            revision: 1,
        };
        let op = operation(rec("s1", "cap1", "x").request(&a, "k1".into(), "d1".into()));
        let canonical = check_inventory_capacity(&inv, std::slice::from_ref(&op));
        let indexed = check_indexed_capacity(&cap, std::slice::from_ref(&op));
        assert_eq!(canonical.is_ok(), indexed.is_ok());

        // Over-count boundary: both refuse when count reaches MAX_RECORDS.
        let mut at_max = Vec::with_capacity(MAX_RECORDS);
        for _ in 0..MAX_RECORDS {
            at_max.push(inv[0].clone());
        }
        let max_bytes: u64 = at_max
            .iter()
            .map(|ko| codec::encode_ko(ko).len() as u64)
            .sum();
        let max_cap = OwnerCapacity {
            count: at_max.len() as u64,
            encoded_bytes: max_bytes,
            verified: true,
            revision: 1,
        };
        assert_eq!(
            check_inventory_capacity(&at_max, std::slice::from_ref(&op)).is_ok(),
            check_indexed_capacity(&max_cap, std::slice::from_ref(&op)).is_ok()
        );
        assert!(check_indexed_capacity(&max_cap, std::slice::from_ref(&op)).is_err());
        let _ = store;
    }

    #[test]
    fn r11_01_active_index_rejects_stale_state_after_opt_out_write() {
        let store = Arc::new(MemoryEngine::new());
        let cfg = MemoryScopeKeyConfig::new(1, KEY_V1).unwrap();
        let a = alice();

        // 1. Build, verify, and activate index.
        let k1 = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11)
            .unwrap()
            .with_memory_scope_key(cfg);
        k1.append_memory_evidence(a.clone(), "b1", vec![rec("s1", "e1", "first")])
            .unwrap();
        k1.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k1.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k1.promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();

        // 2. Reopen WITHOUT scope key and append event E2 through canonical path.
        let k_opt_out =
            Kernel::open(store.clone(), Arc::new(ManualClock::new(20_000)), 11).unwrap();
        k_opt_out
            .append_memory_evidence(a.clone(), "b2", vec![rec("s1", "e2", "second")])
            .unwrap();

        // 3. Reopen WITH original scope key and replay E2 under a DIFFERENT batch ID.
        let k2 = Kernel::open(store.clone(), Arc::new(ManualClock::new(30_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        let before = k2.memory_identity_metrics().canonical_scans;
        let res = k2
            .append_memory_evidence(a.clone(), "b3", vec![rec("s1", "e2", "second")])
            .unwrap();
        // MUST fall back to canonical and deduplicate (never admit a duplicate!).
        assert_eq!(res.inserted, 0);
        assert_eq!(res.deduplicated, 1);
        assert!(k2.memory_identity_metrics().canonical_scans > before);
        assert_eq!(k2.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap().len(), 2);
    }

    #[test]
    fn r11_01_stale_projection_cannot_be_recertified_by_append() {
        let store = Arc::new(MemoryEngine::new());
        let a = alice();
        let k = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        k.append_memory_evidence(a.clone(), "s1", vec![rec("s1", "e1", "one")])
            .unwrap();
        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k.promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();

        // Unconfigured reopen advances canonical journal past verified_at_head.
        let k_un = Kernel::open(store.clone(), Arc::new(ManualClock::new(20_000)), 11).unwrap();
        k_un.append_memory_evidence(a.clone(), "s2", vec![rec("s1", "e2", "two")])
            .unwrap();

        // Configured reopen appends E3: MUST mark stale projection Dirty instead of advancing watermark.
        let k2 = Kernel::open(store.clone(), Arc::new(ManualClock::new(30_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        k2.append_memory_evidence(a.clone(), "s3", vec![rec("s1", "e3", "three")])
            .unwrap();
        let meta = k2.memory_identity_shadow_meta(&a, 1, &KEY_V1).unwrap();
        assert_eq!(meta.phase, IndexPhase::Dirty);
        assert_eq!(meta.verified_at_head, 0);
    }

    #[test]
    fn r11_01_promote_rejects_stale_verification() {
        let store = Arc::new(MemoryEngine::new());
        let a = alice();
        let k = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        k.append_memory_evidence(a.clone(), "ps1", vec![rec("s1", "e1", "one")])
            .unwrap();
        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();

        // Advance journal via unconfigured handle after verify.
        let k_un = Kernel::open(store.clone(), Arc::new(ManualClock::new(20_000)), 11).unwrap();
        k_un.append_memory_evidence(a.clone(), "ps2", vec![rec("s1", "e2", "two")])
            .unwrap();

        let err = k
            .promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap_err();
        assert!(matches!(err, KError::Retryable(_)));
    }

    #[test]
    fn r11_02_direct_tombstone_and_dirty_erase_clean_raw_derived_rows() {
        for mode in ["direct", "tombstone", "dirty"] {
            let (k, store) = kernel_with_key();
            let a = alice();
            let scope = OwnerScope::from_subject(&a).derive_persisted(1, &KEY_V1);
            k.append_memory_evidence(a.clone(), "er-b", vec![rec("s1", "er-e", "bye")])
                .unwrap();
            k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
            let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
            let active = k
                .promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
                .unwrap();
            let ko = k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap().remove(0);
            let identity = text_value(&ko.extensions, KEY).unwrap();
            let fwd_key = encode_identity_key(
                identity_prefix_for(MemoryRecordClass::Evidence),
                active.generation,
                &scope,
                identity,
            );
            let rev_key = encode_reverse_key(active.generation, &ko.koid);
            let cap_key =
                encode_capacity_key(active.generation, &scope, MemoryRecordClass::Evidence);
            assert!(store.get(&fwd_key).unwrap().is_some());
            assert!(store.get(&rev_key).unwrap().is_some());

            match mode {
                "tombstone" => {
                    k.forget(&a, &ko.koid, ForgetMode::Tombstone, None, None)
                        .unwrap();
                }
                "dirty" => {
                    k.mark_memory_identity_dirty(&a, 1, &KEY_V1, "pre-erase dirty")
                        .unwrap();
                }
                _ => {}
            }
            k.forget(&a, &ko.koid, ForgetMode::Erase, None, None)
                .unwrap();
            assert!(
                store.get(&fwd_key).unwrap().is_none(),
                "mode={mode}: forward key must be physically deleted on erase"
            );
            assert!(
                store.get(&rev_key).unwrap().is_none(),
                "mode={mode}: reverse key must be physically deleted on erase"
            );
            let cap = decode_capacity_value(&store.get(&cap_key).unwrap().unwrap()).unwrap();
            assert_eq!(cap.count, 0, "mode={mode}: capacity count must be 0");
            assert_eq!(
                cap.encoded_bytes, 0,
                "mode={mode}: capacity bytes must be 0"
            );
        }
    }

    #[test]
    fn r11_02_unreadable_meta_during_erase_writes_cleanup_pending_marker() {
        let (k, store) = kernel_with_key();
        let a = alice();
        let scope = OwnerScope::from_subject(&a).derive_persisted(1, &KEY_V1);
        k.append_memory_evidence(a.clone(), "mx-b", vec![rec("s1", "mx-e", "bye")])
            .unwrap();
        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k.promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();
        let ko = k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap().remove(0);

        // Corrupt mm/ metadata before erase.
        let mut corrupt = WriteBatch::default();
        corrupt
            .puts
            .push((encode_shadow_meta_key(&scope), vec![0xFF, 0x01]));
        store.write_batch(&corrupt).unwrap();

        k.forget(&a, &ko.koid, ForgetMode::Erase, None, None)
            .unwrap();
        assert!(store
            .get(&encode_cleanup_pending_key(&scope))
            .unwrap()
            .is_some());
        assert!(matches!(
            k.resolve_memory_inventory_strategy(&a, k.journal_head().unwrap().0)
                .unwrap(),
            MemoryInventoryStrategy::Canonical
        ));
    }

    #[test]
    fn r11_03_missing_capacity_cannot_be_recertified_by_append() {
        for missing_class in [MemoryRecordClass::Evidence, MemoryRecordClass::Receipt] {
            let (k, store) = kernel_with_key();
            let a = alice();
            let scope = OwnerScope::from_subject(&a).derive_persisted(1, &KEY_V1);
            k.append_memory_evidence(a.clone(), "mc-seed", vec![rec("s1", "m1", "one")])
                .unwrap();
            k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
            let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
            let active = k
                .promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
                .unwrap();

            // Delete one verified mc/ capacity row.
            let cap_key = encode_capacity_key(active.generation, &scope, missing_class);
            let mut del = WriteBatch::default();
            del.dels.push(cap_key.clone());
            store.write_batch(&del).unwrap();

            // Append falls back to Canonical and MUST mark the projection Dirty instead of
            // initializing capacity from zero and re-certifying it verified!
            k.append_memory_evidence(a.clone(), "mc-after", vec![rec("s1", "m2", "two")])
                .unwrap();
            let meta = k.memory_identity_shadow_meta(&a, 1, &KEY_V1).unwrap();
            assert_eq!(
                meta.phase,
                IndexPhase::Dirty,
                "missing {missing_class:?} capacity must invalidate projection to Dirty"
            );
            assert_eq!(meta.verified_at_head, 0);
        }
    }

    #[test]
    fn r11_04_corrupt_forward_entry_invalidates_projection_and_falls_back_canonically() {
        let (k, store) = kernel_with_key();
        let a = alice();
        let scope = OwnerScope::from_subject(&a).derive_persisted(1, &KEY_V1);
        k.append_memory_evidence(a.clone(), "cf-b1", vec![rec("s1", "cf1", "one")])
            .unwrap();
        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let active = k
            .promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();
        let ko = k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap().remove(0);
        let identity = text_value(&ko.extensions, KEY).unwrap();
        let fwd_key = encode_identity_key(
            identity_prefix_for(MemoryRecordClass::Evidence),
            active.generation,
            &scope,
            identity,
        );
        let mut corrupt = WriteBatch::default();
        corrupt.puts.push((fwd_key, vec![0xDE, 0xAD]));
        store.write_batch(&corrupt).unwrap();

        let res = k
            .append_memory_evidence(a.clone(), "cf-b2", vec![rec("s1", "cf1", "one")])
            .unwrap();
        assert_eq!(res.inserted, 0);
        assert_eq!(res.deduplicated, 1);
        assert_eq!(
            k.memory_identity_shadow_meta(&a, 1, &KEY_V1).unwrap().phase,
            IndexPhase::Dirty
        );
        assert!(k.memory_identity_metrics().fallback_count >= 1);
    }

    #[test]
    fn r12_07_tenant_isolation_and_replay_off_vs_active_differential() {
        let run = |activate: bool| {
            let store = Arc::new(MemoryEngine::new());
            let k = if activate {
                Kernel::open(store, Arc::new(ManualClock::new(10_000)), 11)
                    .unwrap()
                    .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap())
            } else {
                Kernel::open(store, Arc::new(ManualClock::new(10_000)), 11).unwrap()
            };
            let a = alice();
            let mut b = Subject::new("alice");
            b.roles = vec!["agent".into()];
            b.tenant = Some("tenant-b".into());

            let r1 = k
                .append_memory_evidence(a.clone(), "p-b1", vec![rec("s1", "shared", "alpha")])
                .unwrap();
            // Seed tenant B BEFORE verifying & promoting tenant A so tenant A's replay and
            // conflict genuinely execute on the Active indexed path.
            let r_b = k
                .append_memory_evidence(b, "p-b1", vec![rec("s1", "shared", "beta")])
                .unwrap();
            if activate {
                k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
                let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
                k.promote_memory_identity_index(
                    &a,
                    ver.generation,
                    ver.revision,
                    IndexPhase::Active,
                )
                .unwrap();
            }
            let before = k.memory_identity_metrics();
            let replay = k
                .append_memory_evidence(a.clone(), "p-b1", vec![rec("s1", "shared", "alpha")])
                .unwrap();
            let after_replay = k.memory_identity_metrics();
            if activate {
                assert!(
                    after_replay.indexed_probes > before.indexed_probes,
                    "Active replay must probe the forward index"
                );
                assert_eq!(
                    after_replay.canonical_scans, before.canonical_scans,
                    "Active replay must perform zero canonical inventory scans"
                );
            }
            let conflict = k
                .append_memory_evidence(a, "p-b2", vec![rec("s1", "shared", "mutated")])
                .is_err();
            (r1, r_b, replay, conflict)
        };
        assert_eq!(run(false), run(true));
    }

    #[test]
    fn r12_01_erase_removes_identity_from_all_generations() {
        let (k, store) = kernel_with_key();
        let a = alice();
        let scope = OwnerScope::from_subject(&a).derive_persisted(1, &KEY_V1);

        k.append_memory_evidence(a.clone(), "mg-b1", vec![rec("s1", "mg-e1", "secret")])
            .unwrap();
        let g1 = k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let g2 = k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        assert!(g2.generation > g1.generation);
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k.promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();

        let ko = k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap().remove(0);
        let identity = text_value(&ko.extensions, KEY).unwrap();
        let g1_fwd = encode_identity_key(
            identity_prefix_for(MemoryRecordClass::Evidence),
            g1.generation,
            &scope,
            identity,
        );
        let g1_rev = encode_reverse_key(g1.generation, &ko.koid);
        let g2_fwd = encode_identity_key(
            identity_prefix_for(MemoryRecordClass::Evidence),
            g2.generation,
            &scope,
            identity,
        );
        let g2_rev = encode_reverse_key(g2.generation, &ko.koid);
        assert!(store.get(&g1_fwd).unwrap().is_some());
        assert!(store.get(&g1_rev).unwrap().is_some());
        assert!(store.get(&g2_fwd).unwrap().is_some());
        assert!(store.get(&g2_rev).unwrap().is_some());

        k.forget(&a, &ko.koid, ForgetMode::Erase, None, None)
            .unwrap();
        // Assert BOTH historical G1 and current G2 physical keys are gone BEFORE any rebuild.
        assert!(
            store.get(&g1_fwd).unwrap().is_none(),
            "G1 forward key survived erase"
        );
        assert!(
            store.get(&g1_rev).unwrap().is_none(),
            "G1 reverse key survived erase"
        );
        assert!(
            store.get(&g2_fwd).unwrap().is_none(),
            "G2 forward key survived erase"
        );
        assert!(
            store.get(&g2_rev).unwrap().is_none(),
            "G2 reverse key survived erase"
        );
    }

    #[test]
    fn r12_02_deleted_active_forward_detected_by_verify_and_invalidated() {
        let (k, store) = kernel_with_key();
        let a = alice();
        let scope = OwnerScope::from_subject(&a).derive_persisted(1, &KEY_V1);

        k.append_memory_evidence(a.clone(), "mf-b1", vec![rec("s1", "mf-e1", "one")])
            .unwrap();
        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let active = k
            .promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();
        let ko = k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap().remove(0);
        let identity = text_value(&ko.extensions, KEY).unwrap();
        let fwd_key = encode_identity_key(
            identity_prefix_for(MemoryRecordClass::Evidence),
            active.generation,
            &scope,
            identity,
        );
        let mut del = WriteBatch::default();
        del.dels.push(fwd_key);
        store.write_batch(&del).unwrap();

        let report = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        assert!(!report.is_clean());
        assert_eq!(report.evidence.missing_identities, 1);
        assert_eq!(
            k.memory_identity_shadow_meta(&a, 1, &KEY_V1).unwrap().phase,
            IndexPhase::Dirty
        );
        // Once invalidated, replay falls back to canonical and deduplicates.
        let res = k
            .append_memory_evidence(a, "mf-b2", vec![rec("s1", "mf-e1", "one")])
            .unwrap();
        assert_eq!(res.inserted, 0);
        assert_eq!(res.deduplicated, 1);
    }

    #[test]
    fn r12_03_live_erase_rejects_corrupt_reverse_byte_charge() {
        let (k, store) = kernel_with_key();
        let a = alice();
        let scope = OwnerScope::from_subject(&a).derive_persisted(1, &KEY_V1);

        k.append_memory_evidence(
            a.clone(),
            "bc-b1",
            vec![rec("s1", "bc-1", "first"), rec("s1", "bc-2", "second")],
        )
        .unwrap();
        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let active = k
            .promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();

        let objs = k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap();
        assert_eq!(objs.len(), 2);
        let target = &objs[0];
        let rev_key = encode_reverse_key(active.generation, &target.koid);
        let mut rc = decode_reverse_value(&store.get(&rev_key).unwrap().unwrap()).unwrap();
        rc.charged_bytes += 1; // Subtle 1-byte corruption that would still pass arithmetic underflow check.
        let mut corrupt = WriteBatch::default();
        corrupt
            .puts
            .push((rev_key, super::identity_ops::encode_reverse_value(&rc)));
        store.write_batch(&corrupt).unwrap();

        // Legal erasure succeeds, AND the independent canonical check invalidates the projection
        // to Dirty AND persists a durable mx/ cleanup obligation so reconciliation can recover it.
        k.forget(&a, &target.koid, ForgetMode::Erase, None, None)
            .unwrap();
        assert_eq!(
            k.memory_identity_shadow_meta(&a, 1, &KEY_V1).unwrap().phase,
            IndexPhase::Dirty
        );
        assert!(
            store
                .get(&encode_cleanup_pending_key(&scope))
                .unwrap()
                .is_some(),
            "R13-02: failed current-generation cleanup must persist mx/ obligation"
        );
        // Reconciling clears mx/ and physically removes the old reverse record.
        let old_rev = encode_reverse_key(active.generation, &target.koid);
        assert!(store.get(&old_rev).unwrap().is_some());
        assert!(k.reconcile_memory_identity_cleanup(&a).unwrap());
        assert!(store.get(&old_rev).unwrap().is_none());
        assert!(store
            .get(&encode_cleanup_pending_key(&scope))
            .unwrap()
            .is_none());
    }

    #[test]
    fn r12_04_cleanup_pending_marker_recovery_and_promotion() {
        let (k, store) = kernel_with_key();
        let a = alice();
        let scope = OwnerScope::from_subject(&a).derive_persisted(1, &KEY_V1);

        k.append_memory_evidence(a.clone(), "rc-b1", vec![rec("s1", "rc-e1", "bye")])
            .unwrap();
        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k.promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();
        let ko = k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap().remove(0);
        let old_reverse = encode_reverse_key(ver.generation, &ko.koid);
        assert!(store.get(&old_reverse).unwrap().is_some());

        let posting =
            super::super::postings::encode_posting_reverse_key(ver.generation, &scope, &ko.koid);
        let other_scope =
            OwnerScope::from_subject(&Subject::new("other")).derive_persisted(1, &KEY_V1);
        let other_posting = super::super::postings::encode_posting_reverse_key(
            ver.generation,
            &other_scope,
            &ko.koid,
        );

        // Corrupt mm/ metadata before erase -> writes durable mx/ marker.
        let mut corrupt = WriteBatch::default();
        corrupt
            .puts
            .push((encode_shadow_meta_key(&scope), vec![0xFF, 0x01]));
        corrupt.puts.push((posting.clone(), vec![]));
        corrupt.puts.push((other_posting.clone(), vec![]));
        store.write_batch(&corrupt).unwrap();
        k.forget(&a, &ko.koid, ForgetMode::Erase, None, None)
            .unwrap();
        assert!(store
            .get(&encode_cleanup_pending_key(&scope))
            .unwrap()
            .is_some());

        // Reconcile clears mx/, deletes old reverse (mr/) records BEFORE any rebuild,
        // and resets mm/ to Dirty so a clean rebuild/verify/promote succeeds.
        assert!(k.reconcile_memory_identity_cleanup(&a).unwrap());
        assert!(
            store.get(&old_reverse).unwrap().is_none(),
            "R13-01: reconciliation left an erased reverse record"
        );
        assert!(store
            .get(&encode_cleanup_pending_key(&scope))
            .unwrap()
            .is_none());
        assert!(store.get(&posting).unwrap().is_none());
        assert!(store.get(&other_posting).unwrap().is_some());
        assert!(!k.reconcile_memory_identity_cleanup(&a).unwrap());

        assert!(k.has_pending_memory_erases().unwrap());
        let report = k
            .reconcile_unconfigured_memory_erases(EraseRecoveryBudget::default())
            .unwrap();
        assert_eq!(report.completed, 1);
        assert!(store.get(&other_posting).unwrap().is_none());

        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let v2 = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        assert!(v2.is_clean());
        let promoted = k
            .promote_memory_identity_index(&a, v2.generation, v2.revision, IndexPhase::Active)
            .unwrap();
        assert_eq!(promoted.phase, IndexPhase::Active);
    }

    #[test]
    fn scoped_cleanup_rejects_well_formed_cursors_that_skip_live_rows() {
        for case in ["seek", "family", "registry", "legacy metadata"] {
            let (kernel, store) = kernel_with_key();
            let owner = alice();
            let scope = OwnerScope::from_subject(&owner).derive_persisted(1, &KEY_V1);
            let generation = kernel
                .build_memory_identity_shadow(&owner, 1, &KEY_V1)
                .unwrap()
                .generation;
            let first = posting_keys(generation, scope, KOID(1u128.to_be_bytes()))[0].clone();
            let last = posting_keys(generation, scope, KOID(2u128.to_be_bytes()))[0].clone();
            let marker = encode_cleanup_pending_key(&scope);
            let registration = encode_owner_generation_key(&scope, generation);
            let capacity = encode_capacity_key(generation, &scope, MemoryRecordClass::Evidence);
            let cursor = match case {
                "seek" => ScopedCleanupCursor {
                    generation,
                    registered: true,
                    family: 3,
                    after: last.clone(),
                    ..Default::default()
                },
                "family" => ScopedCleanupCursor {
                    generation,
                    registered: true,
                    family: 4,
                    ..Default::default()
                },
                "registry" => ScopedCleanupCursor {
                    registry_after: generation,
                    ..Default::default()
                },
                _ => ScopedCleanupCursor::default(),
            }
            .encode()
            .unwrap();
            let mut fixtures = WriteBatch::new();
            fixtures.put(marker.clone(), cursor.clone());
            fixtures.put(first.clone(), Vec::new());
            if case == "legacy metadata" {
                fixtures.del(registration.clone());
            }
            store.write_batch(&fixtures).unwrap();

            let result = kernel.reconcile_memory_identity_cleanup(&owner);
            assert!(
                matches!(result, Err(KError::Codec(_))),
                "{case}: {result:?}"
            );
            drop(kernel);
            let reopened = Kernel::open(store.clone(), Arc::new(ManualClock::new(20_000)), 11)
                .unwrap()
                .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
            assert_eq!(store.get(&marker).unwrap(), Some(cursor));
            assert!(store.get(&first).unwrap().is_some(), "{case}");
            assert!(store.get(&capacity).unwrap().is_some(), "{case}");
            assert_eq!(
                store.get(&registration).unwrap().is_some(),
                case != "legacy metadata"
            );

            let mut reset = WriteBatch::new();
            reset.put(marker.clone(), vec![1]);
            store.write_batch(&reset).unwrap();
            assert!(reopened.reconcile_memory_identity_cleanup(&owner).unwrap());
            assert!(store.get(&first).unwrap().is_none());
            assert!(store.get(&capacity).unwrap().is_none());
            assert!(store.get(&marker).unwrap().is_none());
        }
    }

    #[test]
    fn scoped_cleanup_clears_capacity_of_readable_unregistered_metadata() {
        let (kernel, store) = kernel_with_key();
        let owner = alice();
        let scope = OwnerScope::from_subject(&owner).derive_persisted(1, &KEY_V1);
        let generation = kernel
            .build_memory_identity_shadow(&owner, 1, &KEY_V1)
            .unwrap()
            .generation;
        let marker = encode_cleanup_pending_key(&scope);
        let mut fixture = WriteBatch::new();
        fixture.del(encode_owner_generation_key(&scope, generation));
        fixture.put(
            marker.clone(),
            ScopedCleanupCursor::default().encode().unwrap(),
        );
        store.write_batch(&fixture).unwrap();

        let capacities = [MemoryRecordClass::Evidence, MemoryRecordClass::Receipt]
            .map(|class| encode_capacity_key(generation, &scope, class));
        for key in &capacities {
            assert!(store.get(key).unwrap().is_some());
        }
        assert!(kernel.reconcile_memory_identity_cleanup(&owner).unwrap());
        for key in capacities {
            assert!(store.get(&key).unwrap().is_none());
        }
        assert!(store.get(&marker).unwrap().is_none());
    }

    type CleanupScanHook = Box<dyn Fn(&[u8]) -> KResult<()> + Send + Sync>;

    #[derive(Default)]
    struct CleanupHookEngine {
        inner: MemoryEngine,
        before_page: Option<CleanupScanHook>,
    }

    impl StorageEngine for CleanupHookEngine {
        fn get(&self, key: &[u8]) -> KResult<Option<Vec<u8>>> {
            self.inner.get(key)
        }
        fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
            self.inner.scan(prefix)
        }
        fn scan_page(
            &self,
            prefix: &[u8],
            after: Option<&[u8]>,
            limit: usize,
        ) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
            if let Some(hook) = &self.before_page {
                hook(prefix)?;
            }
            self.inner.scan_page(prefix, after, limit)
        }
        fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
            self.inner.write_batch(batch)
        }
    }

    fn register_cleanup_fixture(
        engine: Arc<CleanupHookEngine>,
    ) -> (Kernel, Subject, Vec<u8>, Vec<u8>) {
        let kernel = Kernel::open(engine.clone(), Arc::new(ManualClock::new(10_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        let owner = alice();
        let scope = OwnerScope::from_subject(&owner).derive_persisted(1, &KEY_V1);
        let gen = kernel
            .build_memory_identity_shadow(&owner, 1, &KEY_V1)
            .unwrap()
            .generation;
        let marker = encode_cleanup_pending_key(&scope);
        let row = posting_keys(gen, scope, KOID(1u128.to_be_bytes()))[0].clone();
        let mut fixture = WriteBatch::new();
        fixture.put(marker.clone(), vec![1]);
        fixture.put(row.clone(), Vec::new());
        engine.write_batch(&fixture).unwrap();
        (kernel, owner, marker, row)
    }

    #[test]
    fn scoped_cleanup_stops_after_repeated_unrelated_builds() {
        use std::sync::{atomic::AtomicUsize, Mutex};

        let driver = Arc::new(Mutex::new(None::<Kernel>));
        let allocations = Arc::new(AtomicUsize::new(0));
        let driver_hook = driver.clone();
        let allocations_hook = allocations.clone();
        let engine = Arc::new(CleanupHookEngine {
            inner: MemoryEngine::new(),
            before_page: Some(Box::new(move |prefix| {
                if prefix.starts_with(P_MEM_TIME) {
                    let driver = driver_hook.lock().unwrap();
                    if let Some(kernel) = driver
                        .as_ref()
                        .filter(|_| allocations_hook.load(Ordering::SeqCst) < 10)
                    {
                        let n = allocations_hook.fetch_add(1, Ordering::SeqCst);
                        let other = Subject::new(&format!("other-{n}"));
                        kernel.build_memory_identity_shadow(&other, 1, &KEY_V1)?;
                    }
                }
                Ok(())
            })),
        });
        let (kernel, owner, marker, row) = register_cleanup_fixture(engine.clone());
        *driver.lock().unwrap() = Some(kernel.clone_handle());
        let result = kernel.reconcile_memory_identity_cleanup(&owner);
        driver.lock().unwrap().take();
        assert!(matches!(result, Err(KError::Retryable(_))), "{result:?}");
        assert_eq!(allocations.load(Ordering::SeqCst), 8);
        assert_eq!(engine.get(&marker).unwrap(), Some(vec![1]));
        assert!(engine.get(&row).unwrap().is_some());
        assert!(kernel.reconcile_memory_identity_cleanup(&owner).unwrap());
        assert!(engine.get(&row).unwrap().is_none());
    }

    #[test]
    fn scoped_cleanup_scan_allows_a_cloned_writer_to_finish() {
        use std::sync::{mpsc, Mutex};
        use std::time::Duration;

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let pause = Arc::new(Mutex::new(None::<(mpsc::Sender<()>, mpsc::Receiver<()>)>));
        let pause_hook = pause.clone();
        let engine = Arc::new(CleanupHookEngine {
            inner: MemoryEngine::new(),
            before_page: Some(Box::new(move |prefix| {
                if prefix.starts_with(P_MEM_TIME) {
                    let pause = pause_hook.lock().unwrap().take();
                    if let Some((entered, release)) = pause {
                        entered.send(()).unwrap();
                        release.recv().unwrap();
                    }
                }
                Ok(())
            })),
        });
        let (kernel, owner, marker, row) = register_cleanup_fixture(engine.clone());
        *pause.lock().unwrap() = Some((entered_tx, release_rx));
        let cleaner = kernel.clone_handle();
        let cleanup = std::thread::spawn(move || cleaner.reconcile_memory_identity_cleanup(&owner));
        let timeout = Duration::from_secs(10);
        entered_rx
            .recv_timeout(timeout)
            .expect("cleanup did not reach the held scan");
        let (done_tx, done_rx) = mpsc::channel();
        let writer = kernel.clone_handle();
        let writer_thread = std::thread::spawn(move || {
            let result = writer.append_memory_evidence(
                Subject::new("other-writer"),
                "while-paused",
                vec![rec("source", "new", "new")],
            );
            done_tx.send(result).unwrap();
        });

        let written_while_paused = done_rx.recv_timeout(timeout);
        release_tx.send(()).unwrap();
        writer_thread.join().unwrap();
        assert!(cleanup.join().unwrap().unwrap());
        assert_eq!(
            written_while_paused
                .expect("writer blocked behind scan")
                .unwrap()
                .inserted,
            1
        );
        assert!(engine.get(&marker).unwrap().is_none());
        assert!(engine.get(&row).unwrap().is_none());
    }

    #[test]
    fn scoped_cleanup_commits_small_pages_and_resumes_after_write_failure() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};

        #[derive(Default)]
        struct MeteredCleanup {
            inner: MemoryEngine,
            watch: AtomicBool,
            fail_entity_page: AtomicBool,
            posting_batches: AtomicUsize,
            time_starts: std::sync::Mutex<std::collections::BTreeSet<Vec<u8>>>,
        }

        impl StorageEngine for MeteredCleanup {
            fn get(&self, key: &[u8]) -> KResult<Option<Vec<u8>>> {
                self.inner.get(key)
            }

            fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
                if self.watch.load(Ordering::SeqCst)
                    && [
                        b"gn/".as_slice(),
                        b"mr/",
                        b"me/",
                        b"mb/",
                        b"mt/",
                        b"mte/",
                        b"mp/",
                    ]
                    .iter()
                    .any(|family| prefix.starts_with(family))
                {
                    return Err(KError::Store("full scoped recovery scan".into()));
                }
                self.inner.scan(prefix)
            }

            fn scan_page(
                &self,
                prefix: &[u8],
                after: Option<&[u8]>,
                limit: usize,
            ) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
                if self.watch.load(Ordering::SeqCst)
                    && limit > 1
                    && prefix.starts_with(P_MEM_TIME)
                    && after.is_none()
                {
                    assert!(
                        self.time_starts.lock().unwrap().insert(prefix.to_vec()),
                        "cleanup restarted a chronological range"
                    );
                }
                self.inner.scan_page(prefix, after, limit.min(97))
            }

            fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
                if self.watch.load(Ordering::SeqCst) {
                    assert!(batch.dels.len() <= 256, "oversized scoped recovery batch");
                    if batch.dels.iter().any(|key| key.starts_with(P_MEM_ENTITY))
                        && self.fail_entity_page.swap(false, Ordering::SeqCst)
                    {
                        return Err(KError::Store("injected entity cleanup failure".into()));
                    }
                    if batch
                        .dels
                        .iter()
                        .any(|key| POSTING_PREFIXES.iter().any(|p| key.starts_with(p)))
                    {
                        self.posting_batches.fetch_add(1, Ordering::SeqCst);
                    }
                }
                self.inner.write_batch(batch)
            }
        }

        let engine = Arc::new(MeteredCleanup::default());
        let open = || {
            Kernel::open(engine.clone(), Arc::new(ManualClock::new(10_000)), 11)
                .unwrap()
                .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap())
        };
        let kernel = open();
        let owner = alice();
        let scope = OwnerScope::from_subject(&owner).derive_persisted(1, &KEY_V1);
        let other_scope =
            OwnerScope::from_subject(&Subject::new("other")).derive_persisted(1, &KEY_V1);
        kernel
            .append_memory_evidence(
                owner.clone(),
                "scoped-recovery",
                vec![rec("s1", "erase", "erase")],
            )
            .unwrap();
        let first = kernel
            .build_memory_identity_shadow(&owner, 1, &KEY_V1)
            .unwrap()
            .generation;
        let second = kernel
            .build_memory_identity_shadow(&owner, 1, &KEY_V1)
            .unwrap()
            .generation;
        let target = kernel.owned_memory(&owner, MEMORY_EVIDENCE_TYPE).unwrap()[0].koid;
        let mut fixture = WriteBatch::new();
        // Keep current-generation metadata valid but omit its registry row to exercise legacy recovery.
        fixture.del(encode_owner_generation_key(&scope, second));
        let unrelated = posting_keys(first, other_scope, target);
        for key in &unrelated {
            fixture.put(key.clone(), Vec::new());
        }
        let mut target_keys = Vec::new();
        for generation in [first, second] {
            for id in 0u128..300 {
                target_keys.extend(posting_keys(generation, scope, KOID(id.to_be_bytes())));
            }
        }
        // The exact scoped prefix proves ownership even if a posting key's suffix is corrupt.
        let mut malformed_row = posting_keys(first, scope, KOID(300u128.to_be_bytes()))[0].clone();
        malformed_row.push(0xFF);
        target_keys.push(malformed_row);
        for key in &target_keys {
            fixture.put(key.clone(), Vec::new());
        }
        // A corrupt historical forward contribution raises mx/ through the real erase entry point.
        let record = kernel
            .owned_memory(&owner, MEMORY_EVIDENCE_TYPE)
            .unwrap()
            .remove(0);
        let identity = text_value(&record.extensions, KEY).unwrap();
        let reverse = encode_reverse_key(first, &target);
        fixture.del(reverse);
        fixture.put(
            encode_identity_key(
                identity_prefix_for(MemoryRecordClass::Evidence),
                first,
                &scope,
                identity,
            ),
            vec![0xFF],
        );
        engine.write_batch(&fixture).unwrap();
        kernel
            .forget(&owner, &target, ForgetMode::Erase, None, None)
            .unwrap();

        let marker = encode_cleanup_pending_key(&scope);
        let registered = encode_owner_generation_key(&scope, first);
        assert!(engine.get(&marker).unwrap().is_some());
        engine.fail_entity_page.store(true, Ordering::SeqCst);
        engine.watch.store(true, Ordering::SeqCst);
        let err = kernel
            .reconcile_memory_identity_cleanup(&owner)
            .unwrap_err();
        assert!(
            matches!(err, KError::Store(message) if message == "injected entity cleanup failure")
        );
        assert!(engine.posting_batches.load(Ordering::SeqCst) > 0);
        assert!(engine.get(&marker).unwrap().is_some());
        assert!(engine.get(&registered).unwrap().is_some());
        assert!(engine.get(&target_keys[1]).unwrap().is_some());

        let saved = engine.get(&marker).unwrap().unwrap();
        let mut malformed = ScopedCleanupCursor::decode(&saved).unwrap();
        malformed.after.push(0xFF);
        let malformed = malformed.encode().unwrap();
        let mut fixture = WriteBatch::new();
        fixture.put(marker.clone(), malformed.clone());
        engine.write_batch(&fixture).unwrap();
        assert!(matches!(
            kernel.reconcile_memory_identity_cleanup(&owner),
            Err(KError::Codec(_))
        ));
        assert_eq!(engine.get(&marker).unwrap(), Some(malformed));
        assert!(engine.get(&registered).unwrap().is_some());
        assert!(engine.get(&target_keys[1]).unwrap().is_some());
        let mut fixture = WriteBatch::new();
        fixture.put(marker.clone(), saved);
        engine.write_batch(&fixture).unwrap();

        drop(kernel);
        let kernel = open();
        let other = Subject::new("other");
        for (writer, event) in [(&owner, "between-pages"), (&other, "other-owner")] {
            let append = kernel
                .append_memory_evidence(writer.clone(), event, vec![rec("s1", event, "keep")])
                .unwrap();
            assert_eq!(append.inserted, 1);
        }
        let current = kernel.owned_memory(&owner, MEMORY_EVIDENCE_TYPE).unwrap();
        assert_eq!(current.len(), 1);
        let canonical = &current[0];
        let identity = text_value(&canonical.extensions, KEY).unwrap();
        let lookup = kernel
            .lookup_memory_identity_with_fallback(
                &owner,
                MemoryRecordClass::Evidence,
                identity,
                1,
                &KEY_V1,
            )
            .unwrap();
        assert_eq!(lookup.koid, Some(canonical.koid));
        assert!(lookup.fell_back);
        assert!(engine
            .get(&encode_reverse_key(second, &canonical.koid))
            .unwrap()
            .is_none());

        assert!(kernel.reconcile_memory_identity_cleanup(&owner).unwrap());
        assert!(!kernel.reconcile_memory_identity_cleanup(&owner).unwrap());
        for key in target_keys {
            assert!(engine.get(&key).unwrap().is_none());
        }
        for key in unrelated {
            assert!(engine.get(&key).unwrap().is_some());
        }
        assert!(engine.get(&registered).unwrap().is_none());
    }

    #[test]
    fn r13_01_reconciliation_failure_preserves_cleanup_marker_and_gn() {
        let (k, store) = kernel_with_key();
        let a = alice();
        let scope = OwnerScope::from_subject(&a).derive_persisted(1, &KEY_V1);

        k.append_memory_evidence(a.clone(), "rf-b1", vec![rec("s1", "rf-e1", "bye")])
            .unwrap();
        let built = k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k.promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();
        let ko = k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap().remove(0);

        // Corrupt reverse record so reverse_inventory_for_generation fails during reconciliation.
        let rev_key = encode_reverse_key(built.generation, &ko.koid);
        let mut corrupt = WriteBatch::default();
        corrupt.puts.push((rev_key.clone(), vec![0xDE, 0xAD]));
        store.write_batch(&corrupt).unwrap();
        k.forget(&a, &ko.koid, ForgetMode::Erase, None, None)
            .unwrap();
        assert!(store
            .get(&encode_cleanup_pending_key(&scope))
            .unwrap()
            .is_some());

        // Reconciliation MUST fail and preserve BOTH mx/ and gn/.
        assert!(k.reconcile_memory_identity_cleanup(&a).is_err());
        assert!(store
            .get(&encode_cleanup_pending_key(&scope))
            .unwrap()
            .is_some());
        assert!(store
            .get(&encode_owner_generation_key(&scope, built.generation))
            .unwrap()
            .is_some());
    }

    #[test]
    fn r13_02_historical_missing_reverse_checks_and_deletes_forward_identity() {
        let (k, store) = kernel_with_key();
        let a = alice();
        let scope = OwnerScope::from_subject(&a).derive_persisted(1, &KEY_V1);

        k.append_memory_evidence(a.clone(), "hm-b1", vec![rec("s1", "hm-e1", "secret")])
            .unwrap();
        let g1 = k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let _g2 = k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k.promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();
        let ko = k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap().remove(0);
        let identity = text_value(&ko.extensions, KEY).unwrap();

        // Remove ONLY G1's reverse key, leaving G1's forward key pointing to ko.koid.
        let g1_rev = encode_reverse_key(g1.generation, &ko.koid);
        let g1_fwd = encode_identity_key(
            identity_prefix_for(MemoryRecordClass::Evidence),
            g1.generation,
            &scope,
            identity,
        );
        let mut del = WriteBatch::default();
        del.dels.push(g1_rev);
        store.write_batch(&del).unwrap();
        assert!(store.get(&g1_fwd).unwrap().is_some());

        k.forget(&a, &ko.koid, ForgetMode::Erase, None, None)
            .unwrap();
        assert!(
            store.get(&g1_fwd).unwrap().is_none(),
            "historical forward key must be deleted even when historical reverse key is absent"
        );
    }

    #[test]
    fn r13_03_erase_without_config_preserves_obligation_and_blocks_promotion() {
        let store = Arc::new(MemoryEngine::new());
        let a = alice();

        // Build, verify, and promote with key configured.
        let k_cfg = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        k_cfg
            .append_memory_evidence(a.clone(), "uc-b1", vec![rec("s1", "uc-e1", "secret")])
            .unwrap();
        k_cfg.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k_cfg.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k_cfg
            .promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();
        let ko = k_cfg
            .owned_memory(&a, MEMORY_EVIDENCE_TYPE)
            .unwrap()
            .remove(0);

        let scope = OwnerScope::from_subject(&a).derive_persisted(1, &KEY_V1);
        let identity = text_value(&ko.extensions, KEY).unwrap();
        let old_fwd = encode_identity_key(
            identity_prefix_for(MemoryRecordClass::Evidence),
            ver.generation,
            &scope,
            identity,
        );
        let old_rev = encode_reverse_key(ver.generation, &ko.koid);
        assert!(store.get(&old_fwd).unwrap().is_some());
        assert!(store.get(&old_rev).unwrap().is_some());

        // Erase via unconfigured kernel handle -> MUST record durable mu/ obligation.
        let k_un = Kernel::open(store.clone(), Arc::new(ManualClock::new(20_000)), 11).unwrap();
        k_un.forget(&a, &ko.koid, ForgetMode::Erase, None, None)
            .unwrap();
        assert!(store
            .get(&encode_unconfigured_erase_key(&ko.koid))
            .unwrap()
            .is_some());
        assert!(k_cfg.has_pending_memory_erases().unwrap());
        assert_eq!(k_cfg.pending_memory_erase_obligations().unwrap(), 1);

        // Promotion MUST be rejected while unconfigured erase obligations remain unresolved.
        let k2 = Kernel::open(store.clone(), Arc::new(ManualClock::new(30_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        k2.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let v2 = k2.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        assert!(k2
            .promote_memory_identity_index(&a, v2.generation, v2.revision, IndexPhase::Active)
            .is_err());

        // R14-02: Recovery removes old forward & reverse entries, clears mu/, and is idempotent.
        let report = k2
            .reconcile_unconfigured_memory_erases(EraseRecoveryBudget {
                max_obligations: 100,
                max_rows: 10_000,
            })
            .unwrap();
        assert_eq!(report.completed, 1);
        assert!(!report.has_more);
        assert!(!k2.has_pending_memory_erases().unwrap());
        assert!(store.get(&old_fwd).unwrap().is_none());
        assert!(store.get(&old_rev).unwrap().is_none());
        assert_eq!(
            k2.reconcile_unconfigured_memory_erases(EraseRecoveryBudget::default())
                .unwrap()
                .examined,
            0
        );

        // Rebuild, verify, and promote successfully after recovery.
        k2.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let v3 = k2.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        assert!(v3.is_clean());
        let promoted = k2
            .promote_memory_identity_index(&a, v3.generation, v3.revision, IndexPhase::Active)
            .unwrap();
        assert_eq!(promoted.phase, IndexPhase::Active);
    }

    #[test]
    fn r14_01_configured_key_change_without_rebuild_preserves_and_cleans_obligation() {
        let store = Arc::new(MemoryEngine::new());
        let a = alice();
        let key_v2 = [0x99; 32];
        let scope_v1 = OwnerScope::from_subject(&a).derive_persisted(1, &KEY_V1);

        let k1 = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        k1.append_memory_evidence(a.clone(), "kr-b1", vec![rec("s1", "kr-e1", "secret")])
            .unwrap();
        k1.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let v1 = k1.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k1.promote_memory_identity_index(&a, v1.generation, v1.revision, IndexPhase::Active)
            .unwrap();
        let ko = k1.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap().remove(0);
        let identity = text_value(&ko.extensions, KEY).unwrap();
        let v1_fwd = encode_identity_key(
            identity_prefix_for(MemoryRecordClass::Evidence),
            v1.generation,
            &scope_v1,
            identity,
        );
        let v1_rev = encode_reverse_key(v1.generation, &ko.koid);

        // Restart with K2 (different key_version) and erase E WITHOUT building a K2 generation.
        let k2 = Kernel::open(store.clone(), Arc::new(ManualClock::new(20_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(2, key_v2).unwrap());
        k2.forget(&a, &ko.koid, ForgetMode::Erase, None, None)
            .unwrap();
        assert!(store
            .get(&encode_unconfigured_erase_key(&ko.koid))
            .unwrap()
            .is_some());

        // Recovery cleans K1's forward and reverse records WITHOUT needing K1!
        let report = k2
            .reconcile_unconfigured_memory_erases(EraseRecoveryBudget::default())
            .unwrap();
        assert_eq!(report.completed, 1);
        assert!(!report.has_more);
        assert!(store.get(&v1_fwd).unwrap().is_none());
        assert!(store.get(&v1_rev).unwrap().is_none());
    }

    #[test]
    fn r14_01_configured_key_change_with_rebuild_rejected() {
        let store = Arc::new(MemoryEngine::new());
        let a = alice();
        let key_v2 = [0x99; 32];

        let k1 = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        k1.append_memory_evidence(a.clone(), "krb-b1", vec![rec("s1", "krb-e1", "secret")])
            .unwrap();
        k1.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let v1 = k1.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k1.promote_memory_identity_index(&a, v1.generation, v1.revision, IndexPhase::Active)
            .unwrap();

        let k2 = Kernel::open(store, Arc::new(ManualClock::new(20_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(2, key_v2).unwrap());
        assert!(k2.build_memory_identity_shadow(&a, 2, &key_v2).is_err());
    }

    #[test]
    fn r14_01_same_version_different_key_cannot_abandon_derived_rows() {
        let store = Arc::new(MemoryEngine::new());
        let a = alice();
        let alt_key_v1 = [0x77; 32];
        let scope_v1 = OwnerScope::from_subject(&a).derive_persisted(1, &KEY_V1);

        let k1 = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        k1.append_memory_evidence(a.clone(), "sk-b1", vec![rec("s1", "sk-e1", "secret")])
            .unwrap();
        k1.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let v1 = k1.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k1.promote_memory_identity_index(&a, v1.generation, v1.revision, IndexPhase::Active)
            .unwrap();
        let ko = k1.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap().remove(0);
        let v1_rev = encode_reverse_key(v1.generation, &ko.koid);
        let identity = text_value(&ko.extensions, KEY).unwrap();
        let v1_fwd = encode_identity_key(
            identity_prefix_for(MemoryRecordClass::Evidence),
            v1.generation,
            &scope_v1,
            identity,
        );

        let k_alt = Kernel::open(store.clone(), Arc::new(ManualClock::new(20_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, alt_key_v1).unwrap());
        assert!(k_alt
            .build_memory_identity_shadow(&a, 1, &alt_key_v1)
            .is_err());
        k_alt
            .forget(&a, &ko.koid, ForgetMode::Erase, None, None)
            .unwrap();
        assert!(store
            .get(&encode_unconfigured_erase_key(&ko.koid))
            .unwrap()
            .is_some());
        let report = k_alt
            .reconcile_unconfigured_memory_erases(EraseRecoveryBudget::default())
            .unwrap();
        assert_eq!(report.completed, 1);
        assert!(store.get(&v1_rev).unwrap().is_none());
        assert!(store.get(&v1_fwd).unwrap().is_none());
    }

    #[test]
    fn r14_02_failed_unconfigured_recovery_preserves_obligation() {
        let store = Arc::new(MemoryEngine::new());
        let a = alice();

        let k1 = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        k1.append_memory_evidence(a.clone(), "fr-b1", vec![rec("s1", "fr-e1", "secret")])
            .unwrap();
        let g1 = k1.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let v1 = k1.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k1.promote_memory_identity_index(&a, v1.generation, v1.revision, IndexPhase::Active)
            .unwrap();
        let ko = k1.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap().remove(0);

        let k_un = Kernel::open(store.clone(), Arc::new(ManualClock::new(20_000)), 11).unwrap();
        k_un.forget(&a, &ko.koid, ForgetMode::Erase, None, None)
            .unwrap();

        // Corrupt reverse value so recovery fails and MUST preserve mu/.
        let rev_key = encode_reverse_key(g1.generation, &ko.koid);
        let mut corrupt = WriteBatch::default();
        corrupt.puts.push((rev_key, vec![0xBA, 0xAD]));
        store.write_batch(&corrupt).unwrap();
        assert!(k1
            .reconcile_unconfigured_memory_erases(EraseRecoveryBudget::default())
            .is_err());
        assert!(k1.has_pending_memory_erases().unwrap());
    }

    #[test]
    fn r14_02_unrelated_owner_can_promote_after_recovery() {
        let a = alice();
        let mut c = Subject::new("charlie");
        c.roles = vec!["agent".into()];
        c.tenant = Some("tenant-c".into());

        let k_un = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            11,
        )
        .unwrap();
        let k = k_un
            .clone_handle()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        k.append_memory_evidence(a.clone(), "uo-a1", vec![rec("s1", "uo-e1", "a")])
            .unwrap();
        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let va = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k.promote_memory_identity_index(&a, va.generation, va.revision, IndexPhase::Active)
            .unwrap();
        let ko_a = k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap().remove(0);

        k_un.forget(&a, &ko_a.koid, ForgetMode::Erase, None, None)
            .unwrap();
        k.append_memory_evidence(c.clone(), "uo-c1", vec![rec("s1", "uo-c-e1", "c")])
            .unwrap();
        k.build_memory_identity_shadow(&c, 1, &KEY_V1).unwrap();
        let vc = k.verify_memory_identity_shadow(&c, 1, &KEY_V1).unwrap();
        // Blocked before recovery.
        assert!(k
            .promote_memory_identity_index(&c, vc.generation, vc.revision, IndexPhase::Active)
            .is_err());
        // Recovery clears mu/ so unrelated owner C can promote cleanly.
        let report = k
            .reconcile_unconfigured_memory_erases(EraseRecoveryBudget::default())
            .unwrap();
        assert_eq!(report.completed, 1);
        assert!(!report.has_more);
        let promoted = k
            .promote_memory_identity_index(&c, vc.generation, vc.revision, IndexPhase::Active)
            .unwrap();
        assert_eq!(promoted.phase, IndexPhase::Active);
    }

    #[test]
    fn r14_03_pre_generation_registry_erase_cleans_historical_rows() {
        let (k, store) = kernel_with_key();
        let a = alice();
        let scope = OwnerScope::from_subject(&a).derive_persisted(1, &KEY_V1);

        k.append_memory_evidence(a.clone(), "pg-b1", vec![rec("s1", "pg-e1", "legacy")])
            .unwrap();
        let g1 = k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        // Simulate pre-gn/ state by deleting G1's gn/ registration row.
        let mut del_gn = WriteBatch::default();
        del_gn
            .dels
            .push(encode_owner_generation_key(&scope, g1.generation));
        store.write_batch(&del_gn).unwrap();
        assert!(store
            .get(&encode_owner_generation_key(&scope, g1.generation))
            .unwrap()
            .is_none());

        // Rebuild G2 -> MUST automatically re-register pre-gn/ G1 inside gn/.
        let g2 = k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        assert!(store
            .get(&encode_owner_generation_key(&scope, g1.generation))
            .unwrap()
            .is_some());
        let v2 = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k.promote_memory_identity_index(&a, v2.generation, v2.revision, IndexPhase::Active)
            .unwrap();

        let ko = k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap().remove(0);
        let identity = text_value(&ko.extensions, KEY).unwrap();
        let g1_fwd = encode_identity_key(
            identity_prefix_for(MemoryRecordClass::Evidence),
            g1.generation,
            &scope,
            identity,
        );
        let g1_rev = encode_reverse_key(g1.generation, &ko.koid);
        let g2_rev = encode_reverse_key(g2.generation, &ko.koid);
        assert!(store.get(&g1_fwd).unwrap().is_some());
        assert!(store.get(&g1_rev).unwrap().is_some());
        assert!(store.get(&g2_rev).unwrap().is_some());

        k.forget(&a, &ko.koid, ForgetMode::Erase, None, None)
            .unwrap();
        assert!(store.get(&g1_fwd).unwrap().is_none());
        assert!(store.get(&g1_rev).unwrap().is_none());
        assert!(store.get(&g2_rev).unwrap().is_none());
    }

    #[test]
    fn r15_01_unconfigured_handle_cannot_bypass_bound_store() {
        let store = Arc::new(MemoryEngine::new());
        let a = alice();
        let key_v2 = [0x99; 32];

        let base = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11).unwrap();
        let unconfigured = base.clone_handle();
        let configured = base.with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        configured
            .append_memory_evidence(a.clone(), "bp-b1", vec![rec("s1", "bp-e1", "secret")])
            .unwrap();
        configured
            .build_memory_identity_shadow(&a, 1, &KEY_V1)
            .unwrap();
        let v1 = configured
            .verify_memory_identity_shadow(&a, 1, &KEY_V1)
            .unwrap();
        configured
            .promote_memory_identity_index(&a, v1.generation, v1.revision, IndexPhase::Active)
            .unwrap();

        // Unconfigured handle MUST NOT be able to build a K2 shadow on a K1-bound store.
        assert!(unconfigured
            .build_memory_identity_shadow(&a, 2, &key_v2)
            .is_err());
    }

    #[test]
    fn r15_01_first_build_rejects_mismatched_configured_key() {
        let (k, _) = kernel_with_key();
        let a = alice();
        let wrong_key = [0x55; 32];
        k.append_memory_evidence(a.clone(), "fb-b1", vec![rec("s1", "fb-e1", "one")])
            .unwrap();
        assert!(k.build_memory_identity_shadow(&a, 2, &wrong_key).is_err());
        assert!(k.build_memory_identity_shadow(&a, 1, &wrong_key).is_err());
    }

    #[test]
    fn r15_01_unreadable_binding_disables_indexed_authority_and_preserves_erase_obligation() {
        let (k, store) = kernel_with_key();
        let a = alice();
        k.append_memory_evidence(a.clone(), "ub-b1", vec![rec("s1", "ub-e1", "secret")])
            .unwrap();
        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let v1 = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k.promote_memory_identity_index(&a, v1.generation, v1.revision, IndexPhase::Active)
            .unwrap();
        let ko = k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap().remove(0);

        let mut corrupt = WriteBatch::default();
        corrupt
            .puts
            .push((ACTIVATION_BINDING_KEY.to_vec(), vec![0xFF, 0x00]));
        store.write_batch(&corrupt).unwrap();

        assert!(matches!(
            k.resolve_memory_inventory_strategy(&a, k.journal_head().unwrap().0)
                .unwrap(),
            MemoryInventoryStrategy::Canonical
        ));
        k.forget(&a, &ko.koid, ForgetMode::Erase, None, None)
            .unwrap();
        assert!(store
            .get(&encode_unconfigured_erase_key(&ko.koid))
            .unwrap()
            .is_some());
    }

    #[test]
    fn r15_02_recovery_never_deletes_another_live_identity() {
        let store = Arc::new(MemoryEngine::new());
        let a = alice();
        let scope = OwnerScope::from_subject(&a).derive_persisted(1, &KEY_V1);

        let k = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        k.append_memory_evidence(
            a.clone(),
            "nd-b1",
            vec![rec("s1", "ev-a", "alpha"), rec("s1", "ev-b", "beta")],
        )
        .unwrap();
        let built = k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let v1 = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k.promote_memory_identity_index(&a, v1.generation, v1.revision, IndexPhase::Active)
            .unwrap();

        let objs = k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap();
        let (ko_a, ko_b) = (&objs[0], &objs[1]);
        let id_b = text_value(&ko_b.extensions, KEY).unwrap();
        let rev_a_key = encode_reverse_key(built.generation, &ko_a.koid);
        let fwd_b_key = encode_identity_key(
            identity_prefix_for(MemoryRecordClass::Evidence),
            built.generation,
            &scope,
            id_b,
        );

        // Corrupt reverse A so its stored identity points to B!
        let mut rc_a = decode_reverse_value(&store.get(&rev_a_key).unwrap().unwrap()).unwrap();
        rc_a.identity = id_b.to_string();
        let mut corrupt = WriteBatch::default();
        corrupt.puts.push((
            rev_a_key.clone(),
            super::identity_ops::encode_reverse_value(&rc_a),
        ));
        store.write_batch(&corrupt).unwrap();

        // Erase A through unconfigured handle -> creates mu/<A>.
        let k_un = Kernel::open(store.clone(), Arc::new(ManualClock::new(20_000)), 11).unwrap();
        k_un.forget(&a, &ko_a.koid, ForgetMode::Erase, None, None)
            .unwrap();

        let report = k
            .reconcile_unconfigured_memory_erases(EraseRecoveryBudget::default())
            .unwrap();
        assert_eq!(report.completed, 1);
        assert!(
            store.get(&rev_a_key).unwrap().is_none(),
            "A's reverse record must be removed"
        );
        assert!(
            store.get(&fwd_b_key).unwrap().is_some(),
            "R15-02: recovery MUST NEVER delete live object B's forward identity"
        );
    }

    #[test]
    fn r15_03_malformed_forward_orphan_preserves_obligation() {
        let store = Arc::new(MemoryEngine::new());
        let a = alice();
        let scope = OwnerScope::from_subject(&a).derive_persisted(1, &KEY_V1);

        let k = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        k.append_memory_evidence(a.clone(), "mf-b1", vec![rec("s1", "mf-e1", "one")])
            .unwrap();
        let built = k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let v1 = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k.promote_memory_identity_index(&a, v1.generation, v1.revision, IndexPhase::Active)
            .unwrap();
        let ko = k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap().remove(0);

        let k_un = Kernel::open(store.clone(), Arc::new(ManualClock::new(20_000)), 11).unwrap();
        k_un.forget(&a, &ko.koid, ForgetMode::Erase, None, None)
            .unwrap();

        // Inject a malformed forward row that cannot be decoded.
        let bad_fwd = encode_identity_key(
            identity_prefix_for(MemoryRecordClass::Evidence),
            built.generation,
            &scope,
            "corrupt-orphan",
        );
        let mut corrupt = WriteBatch::default();
        corrupt.puts.push((bad_fwd, vec![0xDE, 0xAD]));
        store.write_batch(&corrupt).unwrap();

        assert!(k
            .reconcile_unconfigured_memory_erases(EraseRecoveryBudget::default())
            .is_err());
        assert!(k.has_pending_memory_erases().unwrap());
    }

    fn posting_keys(generation: u64, scope: PersistedOwnerScope, koid: KOID) -> [Vec<u8>; 3] {
        use super::super::postings::{
            encode_entity_posting_key, encode_posting_reverse_key, encode_time_posting_key,
            EntityPostingKey, EntityToken, SourceToken, TemporalPostingKey,
        };

        [
            encode_time_posting_key(&TemporalPostingKey {
                generation,
                scope,
                source_token: SourceToken([1; 32]),
                observed_ms: 1000,
                koid,
            }),
            encode_entity_posting_key(&EntityPostingKey {
                generation,
                scope,
                entity_token: EntityToken([2; 32]),
                observed_ms: 1000,
                koid,
            }),
            encode_posting_reverse_key(generation, &scope, &koid),
        ]
    }

    #[derive(Default)]
    struct PostingEraseStore {
        inner: MemoryEngine,
        reject_posting_erase_for: Mutex<Option<KOID>>,
        locator_probes: Mutex<Vec<Vec<u8>>>,
        posting_delete_counts: Mutex<Vec<usize>>,
        unreadable_locator: Mutex<Option<Vec<u8>>>,
    }

    impl StorageEngine for PostingEraseStore {
        fn get(&self, key: &[u8]) -> KResult<Option<Vec<u8>>> {
            if key.starts_with(P_MEM_POSTING_REV) {
                self.locator_probes.lock().unwrap().push(key.to_vec());
            }
            let mut fault = self.unreadable_locator.lock().unwrap();
            if fault.as_deref() == Some(key) {
                fault.take();
                return Err(KError::Store("injected locator read failure".into()));
            }
            self.inner.get(key)
        }
        fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
            self.inner.scan(prefix)
        }
        fn scan_page(
            &self,
            prefix: &[u8],
            after: Option<&[u8]>,
            limit: usize,
        ) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
            self.inner.scan_page(prefix, after, limit)
        }
        fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
            let posting_deletes: Vec<_> = batch
                .dels
                .iter()
                .filter(|key| {
                    POSTING_PREFIXES
                        .iter()
                        .any(|prefix| key.starts_with(prefix))
                })
                .collect();
            if !posting_deletes.is_empty() {
                if let Some(target) = self.reject_posting_erase_for.lock().unwrap().take() {
                    let head = [b"head/".as_slice(), target.as_bytes()].concat();
                    let obligation = encode_unconfigured_erase_key(&target);
                    assert!(
                        batch.dels.contains(&head),
                        "missing canonical head deletion"
                    );
                    assert!(batch.puts.iter().any(|(key, _)| key == &obligation));
                    assert!(batch.puts.iter().any(|(key, _)| key == b"meta/journal"));
                    for prefix in POSTING_PREFIXES {
                        assert!(
                            posting_deletes.iter().any(|key| {
                                key.starts_with(prefix) && key.ends_with(target.as_bytes())
                            }),
                            "missing target posting deletion for {prefix:?}"
                        );
                    }
                    return Err(KError::Store("injected posting erase batch failure".into()));
                }
                self.posting_delete_counts
                    .lock()
                    .unwrap()
                    .push(posting_deletes.len());
            }
            self.inner.write_batch(batch)
        }
    }

    #[test]
    fn configured_erase_probes_eight_generations_current_first() {
        assert_inline_posting_erase(
            &[1; 10],
            &[9, 0, 1, 2, 3, 4, 5, 6],
            &[9, 0, 1, 2, 3, 4, 5, 6],
            24,
        );
    }

    #[test]
    fn configured_erase_shares_the_row_budget_across_generations() {
        // The current locator costs 1,021 rows. Four cannot fit; three can.
        assert_inline_posting_erase(&[2, 1, 1_019], &[2, 0, 1], &[2, 1], 1_024);
    }

    #[test]
    fn configured_erase_defers_a_single_oversized_locator() {
        assert_inline_posting_erase(&[1_023], &[0], &[], 0);
    }

    fn assert_inline_posting_erase(
        entity_counts: &[usize],
        probed: &[usize],
        erased_inline: &[usize],
        expected_deletes: usize,
    ) {
        let store = Arc::new(PostingEraseStore::default());
        let kernel = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        let owner = alice();
        let other_owner = Subject::new("other");
        for subject in [&owner, &other_owner] {
            kernel
                .append_memory_evidence(
                    subject.clone(),
                    "posting-erase-budget",
                    vec![rec("source", "ev", "evidence")],
                )
                .unwrap();
        }
        let target = kernel.owned_memory(&owner, MEMORY_EVIDENCE_TYPE).unwrap()[0].koid;
        let live = kernel
            .owned_memory(&other_owner, MEMORY_EVIDENCE_TYPE)
            .unwrap()[0]
            .koid;
        let scope = OwnerScope::from_subject(&owner).derive_persisted(1, &KEY_V1);
        let other_scope = OwnerScope::from_subject(&other_owner).derive_persisted(1, &KEY_V1);
        let mut generations = Vec::new();
        for _ in entity_counts {
            let built = kernel
                .build_memory_identity_shadow(&owner, 1, &KEY_V1)
                .unwrap();
            generations.push(built.generation);
        }
        let verified = kernel
            .verify_memory_identity_shadow(&owner, 1, &KEY_V1)
            .unwrap();
        assert_eq!(Some(&verified.generation), generations.last());
        assert!(generations.windows(2).all(|pair| pair[0] < pair[1]));
        kernel
            .promote_memory_identity_index(
                &owner,
                verified.generation,
                verified.revision,
                IndexPhase::Active,
            )
            .unwrap();

        let mut target_postings = Vec::new();
        for (&generation, &count) in generations.iter().zip(entity_counts) {
            let labels: Vec<_> = (0..count).map(|id| format!("entity-{id:04}")).collect();
            let labels: Vec<_> = labels.iter().map(String::as_str).collect();
            let mut batch = WriteBatch::new();
            stage_posting_put(
                &mut batch, generation, &scope, "source", 1000, &target, &labels,
            );
            assert_eq!(batch.puts.len(), count + 2);
            store.write_batch(&batch).unwrap();
            target_postings.push(batch.puts);
        }
        let mut control = WriteBatch::new();
        stage_posting_put(
            &mut control,
            verified.generation,
            &other_scope,
            "source",
            1000,
            &live,
            &["entity-0000"],
        );
        store.write_batch(&control).unwrap();

        store.locator_probes.lock().unwrap().clear();
        store.posting_delete_counts.lock().unwrap().clear();
        kernel
            .forget(&owner, &target, ForgetMode::Erase, None, None)
            .unwrap();

        let expected_probes: Vec<_> = probed
            .iter()
            .map(|&index| encode_posting_reverse_key(generations[index], &scope, &target))
            .collect();
        assert_eq!(*store.locator_probes.lock().unwrap(), expected_probes);
        let expected_counts = if expected_deletes == 0 {
            vec![]
        } else {
            vec![expected_deletes]
        };
        assert_eq!(
            *store.posting_delete_counts.lock().unwrap(),
            expected_counts
        );
        assert!(matches!(kernel.get(owner, &target), Err(KError::NotFound(id)) if id == target));
        let obligation = encode_unconfigured_erase_key(&target);
        assert!(store.get(&obligation).unwrap().is_some());
        for (index, postings) in target_postings.iter().enumerate() {
            for (key, value) in postings {
                let expected = (!erased_inline.contains(&index)).then_some(value);
                assert_eq!(
                    store.get(key).unwrap().as_ref(),
                    expected,
                    "generation index {index}, key {key:?}"
                );
            }
        }
        for (key, value) in &control.puts {
            assert_eq!(store.get(key).unwrap().as_ref(), Some(value));
        }

        let report = kernel
            .reconcile_unconfigured_memory_erases(EraseRecoveryBudget::default())
            .unwrap();
        assert_eq!(report.completed, 1);
        assert!(!report.has_more);
        assert!(store.get(&obligation).unwrap().is_none());
        for (key, _) in target_postings.iter().flatten() {
            assert!(
                store.get(key).unwrap().is_none(),
                "posting survived recovery: {key:?}"
            );
        }
        for (key, value) in &control.puts {
            assert_eq!(store.get(key).unwrap().as_ref(), Some(value));
        }
    }

    #[test]
    fn configured_erase_atomically_removes_known_generation_postings() {
        let store = Arc::new(PostingEraseStore::default());
        let kernel = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        let owner = alice();
        let other_owner = Subject::new("other");
        let scope = OwnerScope::from_subject(&owner).derive_persisted(1, &KEY_V1);
        let other_scope = OwnerScope::from_subject(&other_owner).derive_persisted(1, &KEY_V1);
        kernel
            .append_memory_evidence(
                owner.clone(),
                "erase-postings",
                vec![rec("source", "ev", "target")],
            )
            .unwrap();
        kernel
            .append_memory_evidence(
                other_owner.clone(),
                "keep-postings",
                vec![rec("source", "ev", "keep")],
            )
            .unwrap();
        let target = kernel.owned_memory(&owner, MEMORY_EVIDENCE_TYPE).unwrap()[0].koid;
        let live = kernel
            .owned_memory(&other_owner, MEMORY_EVIDENCE_TYPE)
            .unwrap()[0]
            .koid;
        let historical = kernel
            .build_memory_identity_shadow(&owner, 1, &KEY_V1)
            .unwrap()
            .generation;
        let corrupt = kernel
            .build_memory_identity_shadow(&owner, 1, &KEY_V1)
            .unwrap()
            .generation;
        let unavailable = kernel
            .build_memory_identity_shadow(&owner, 1, &KEY_V1)
            .unwrap()
            .generation;
        let active = kernel
            .build_memory_identity_shadow(&owner, 1, &KEY_V1)
            .unwrap()
            .generation;
        let verified = kernel
            .verify_memory_identity_shadow(&owner, 1, &KEY_V1)
            .unwrap();
        kernel
            .promote_memory_identity_index(
                &owner,
                verified.generation,
                verified.revision,
                IndexPhase::Active,
            )
            .unwrap();

        let mut fixture = WriteBatch::new();
        for generation in [historical, active] {
            stage_posting_put(
                &mut fixture,
                generation,
                &scope,
                "source",
                1000,
                &target,
                &["Cedar"],
            );
        }
        let known: Vec<_> = fixture.puts.iter().map(|(key, _)| key.clone()).collect();
        let mut unreadable = WriteBatch::new();
        stage_posting_put(
            &mut unreadable,
            unavailable,
            &scope,
            "source",
            1000,
            &target,
            &["Cedar"],
        );
        let failed_locator = unreadable.puts.last().unwrap().0.clone();
        let mut deferred: Vec<_> = unreadable.puts.iter().map(|(key, _)| key.clone()).collect();
        fixture.puts.extend(unreadable.puts);
        let invalid = posting_keys(corrupt, scope, target);
        for key in &invalid {
            fixture.put(key.clone(), Vec::new());
        }
        deferred.extend(invalid);
        let orphan = posting_keys(active, scope, target)[0].clone();
        assert!(
            !known.contains(&orphan),
            "fixture needs a forward row not named by its locator"
        );
        fixture.put(orphan.clone(), Vec::new());

        let mut control = WriteBatch::new();
        stage_posting_put(
            &mut control,
            active,
            &other_scope,
            "source",
            1000,
            &live,
            &["Cedar"],
        );
        let live_keys: Vec<_> = control.puts.iter().map(|(key, _)| key.clone()).collect();
        fixture.puts.extend(control.puts);
        let record = kernel
            .owned_memory(&owner, MEMORY_EVIDENCE_TYPE)
            .unwrap()
            .remove(0);
        let identity = text_value(&record.extensions, KEY).unwrap();
        fixture.del(encode_reverse_key(historical, &target));
        fixture.del(encode_identity_key(
            identity_prefix_for(MemoryRecordClass::Evidence),
            historical,
            &scope,
            identity,
        ));
        store.write_batch(&fixture).unwrap();

        let head = kernel.journal_head().unwrap();
        *store.reject_posting_erase_for.lock().unwrap() = Some(target);
        let failed = kernel.forget(&owner, &target, ForgetMode::Erase, None, None);
        assert!(
            matches!(failed, Err(KError::Store(message)) if message == "injected posting erase batch failure")
        );
        assert_eq!(kernel.journal_head().unwrap(), head);
        assert!(kernel.get(owner.clone(), &target).is_ok());
        assert!(!kernel.has_pending_memory_erases().unwrap());
        for key in &known {
            assert!(store.get(key).unwrap().is_some());
        }

        *store.unreadable_locator.lock().unwrap() = Some(failed_locator);
        kernel
            .erase_many(owner.clone(), &[target])
            .remove(0)
            .1
            .unwrap();
        assert!(store.unreadable_locator.lock().unwrap().is_none());
        assert!(matches!(kernel.get(owner, &target), Err(KError::NotFound(id)) if id == target));
        assert!(kernel.has_pending_memory_erases().unwrap());
        for key in known {
            assert!(
                store.get(&key).unwrap().is_none(),
                "known posting survived erase"
            );
        }
        for key in deferred.iter().chain([&orphan]).chain(&live_keys) {
            assert!(store.get(key).unwrap().is_some());
        }

        let result = kernel
            .reconcile_unconfigured_memory_erases(EraseRecoveryBudget::default())
            .unwrap();
        assert_eq!(result.completed, 1);
        for key in deferred.iter().chain([&orphan]) {
            assert!(store.get(key).unwrap().is_none());
        }
        for key in live_keys {
            assert!(store.get(&key).unwrap().is_some());
        }
    }

    #[test]
    fn short_storage_pages_keep_recovery_rows_and_unselected_work_visible() {
        struct ShortPages(MemoryEngine);

        impl StorageEngine for ShortPages {
            fn get(&self, key: &[u8]) -> KResult<Option<Vec<u8>>> {
                self.0.get(key)
            }

            fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
                self.0.scan(prefix)
            }

            fn scan_page(
                &self,
                prefix: &[u8],
                after: Option<&[u8]>,
                limit: usize,
            ) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
                self.0.scan_page(prefix, after, limit.min(1))
            }

            fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
                self.0.write_batch(batch)
            }
        }

        let store = Arc::new(ShortPages(MemoryEngine::new()));
        let k = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11).unwrap();
        let owner = alice();
        let scope = OwnerScope::from_subject(&owner).derive_persisted(1, &KEY_V1);
        k.append_memory_evidence(
            owner.clone(),
            "short-pages",
            vec![
                rec("s1", "one", "live"),
                rec("s1", "two", "first"),
                rec("s1", "three", "second"),
            ],
        )
        .unwrap();
        let mut ids: Vec<_> = k
            .owned_memory(&owner, MEMORY_EVIDENCE_TYPE)
            .unwrap()
            .into_iter()
            .map(|object| object.koid)
            .collect();
        ids.sort();
        let [live, second, first] = ids.try_into().unwrap();
        let live_keys = posting_keys(1, scope, live);
        let first_keys = posting_keys(1, scope, first);
        let second_keys = posting_keys(1, scope, second);
        let mut fixture = WriteBatch::new();
        for key in live_keys.iter().chain(&first_keys).chain(&second_keys) {
            fixture.put(key.clone(), Vec::new());
        }
        store.write_batch(&fixture).unwrap();

        k.forget(&owner, &first, ForgetMode::Erase, None, None)
            .unwrap();
        let initial = k
            .reconcile_unconfigured_memory_erases(EraseRecoveryBudget {
                max_obligations: 1,
                max_rows: 1,
            })
            .unwrap();
        assert_eq!(initial.completed, 0);
        // The newer obligation sorts before the target already frozen in the cursor.
        k.forget(&owner, &second, ForgetMode::Erase, None, None)
            .unwrap();
        let budget = EraseRecoveryBudget {
            max_obligations: 1,
            max_rows: 16,
        };
        let report = k.reconcile_unconfigured_memory_erases(budget).unwrap();
        assert_eq!(report.completed, 1);
        for key in first_keys {
            assert!(
                store.get(&key).unwrap().is_none(),
                "short page skipped an erased row"
            );
        }
        assert!(report.has_more, "short obligation page hid pending work");
        assert!(store
            .get(&encode_unconfigured_erase_key(&second))
            .unwrap()
            .is_some());
        assert_eq!(
            k.reconcile_unconfigured_memory_erases(budget)
                .unwrap()
                .completed,
            1
        );
        for key in second_keys {
            assert!(store.get(&key).unwrap().is_none());
        }
        for key in live_keys {
            assert!(store.get(&key).unwrap().is_some());
        }
        assert!(!k.has_pending_memory_erases().unwrap());
    }

    #[test]
    fn configured_erase_queues_forward_orphans_with_active_or_corrupt_metadata() {
        for corrupt_meta in [false, true] {
            let (k, store) = kernel_with_key();
            let owner = alice();
            let scope = OwnerScope::from_subject(&owner).derive_persisted(1, &KEY_V1);
            k.append_memory_evidence(
                owner.clone(),
                "configured-orphans",
                vec![rec("s1", "one", "target"), rec("s1", "two", "live")],
            )
            .unwrap();
            k.build_memory_identity_shadow(&owner, 1, &KEY_V1).unwrap();
            let verified = k.verify_memory_identity_shadow(&owner, 1, &KEY_V1).unwrap();
            k.promote_memory_identity_index(
                &owner,
                verified.generation,
                verified.revision,
                IndexPhase::Active,
            )
            .unwrap();
            let rows = k.owned_memory(&owner, MEMORY_EVIDENCE_TYPE).unwrap();
            let [target, live] = [rows[0].koid, rows[1].koid];
            let [target_time, target_entity, _] = posting_keys(verified.generation, scope, target);
            // Put the control in an unrelated owner scope so it survives scoped cleanup.
            let other_scope =
                OwnerScope::from_subject(&Subject::new("other")).derive_persisted(1, &KEY_V1);
            let [live_time, live_entity, _] = posting_keys(verified.generation, other_scope, live);
            let mut fixture = WriteBatch::new();
            for key in [&target_time, &target_entity, &live_time, &live_entity] {
                fixture.put(key.clone(), Vec::new());
            }
            if corrupt_meta {
                fixture.put(encode_shadow_meta_key(&scope), vec![0xFF]);
                fixture.del(encode_owner_generation_key(&scope, verified.generation));
            }
            store.write_batch(&fixture).unwrap();

            k.forget(&owner, &target, ForgetMode::Erase, None, None)
                .unwrap();
            assert!(
                k.has_pending_memory_erases().unwrap(),
                "forward orphan has no recovery obligation"
            );
            if corrupt_meta {
                assert!(k.reconcile_memory_identity_cleanup(&owner).unwrap());
                assert!(
                    k.has_pending_memory_erases().unwrap(),
                    "scoped cleanup retired key-independent work"
                );
            }
            let report = k
                .reconcile_unconfigured_memory_erases(EraseRecoveryBudget::default())
                .unwrap();
            assert_eq!(report.completed, 1);
            assert!(!report.has_more);
            for key in [target_time, target_entity] {
                assert!(store.get(&key).unwrap().is_none());
            }
            for key in [live_time, live_entity] {
                assert!(store.get(&key).unwrap().is_some());
            }
        }
    }

    #[test]
    fn erasing_posting_only_orphans_queues_key_independent_cleanup() {
        for configured in [false, true] {
            let (k, store) = kernel_with_key();
            let owner = alice();
            k.append_memory_evidence(owner.clone(), "orphan", vec![rec("s1", "e1", "memory")])
                .unwrap();
            let target = k.owned_memory(&owner, MEMORY_EVIDENCE_TYPE).unwrap()[0].koid;
            let scope = OwnerScope::from_subject(&owner).derive_persisted(1, &KEY_V1);
            let posting = super::super::postings::encode_posting_reverse_key(1, &scope, &target);
            let mut fixtures = WriteBatch::default();
            stage_activation_binding(&mut fixtures, 1, &KEY_V1);
            fixtures.puts.push((posting.clone(), vec![]));
            store.write_batch(&fixtures).unwrap();
            assert!(store.scan(P_MEM_META).unwrap().is_empty());

            let eraser = if configured {
                k
            } else {
                Kernel::open(store.clone(), Arc::new(ManualClock::new(20_000)), 11).unwrap()
            };
            eraser
                .forget(&owner, &target, ForgetMode::Erase, None, None)
                .unwrap();
            assert!(eraser.has_pending_memory_erases().unwrap());
            assert_eq!(
                eraser
                    .reconcile_unconfigured_memory_erases(EraseRecoveryBudget::default())
                    .unwrap()
                    .completed,
                1
            );
            assert!(store.get(&posting).unwrap().is_none());
        }
    }

    #[test]
    fn r15_04_recovery_makes_progress_with_one_row_budget_and_restart() {
        let store = Arc::new(MemoryEngine::new());
        let a = alice();
        let scope = OwnerScope::from_subject(&a).derive_persisted(1, &KEY_V1);

        let k = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        let batch: Vec<_> = (0..10)
            .map(|i| rec("s1", &format!("p-{i}"), &format!("payload-{i}")))
            .collect();
        k.append_memory_evidence(a.clone(), "prog-b1", batch)
            .unwrap();
        let built = k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let v1 = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k.promote_memory_identity_index(&a, v1.generation, v1.revision, IndexPhase::Active)
            .unwrap();
        let target = k.owned_memory(&a, MEMORY_EVIDENCE_TYPE).unwrap().remove(5);
        let target_id = text_value(&target.extensions, KEY).unwrap();
        let target_fwd = encode_identity_key(
            identity_prefix_for(MemoryRecordClass::Evidence),
            built.generation,
            &scope,
            target_id,
        );
        let target_rev = encode_reverse_key(built.generation, &target.koid);

        use super::super::postings::{
            encode_entity_posting_key, encode_posting_reverse_key, encode_time_posting_key,
            EntityPostingKey, EntityToken, SourceToken, TemporalPostingKey, P_MEM_ENTITY,
        };

        let time_key = |koid| {
            encode_time_posting_key(&TemporalPostingKey {
                generation: built.generation,
                scope,
                source_token: SourceToken([1; 32]),
                observed_ms: 1000,
                koid,
            })
        };
        let entity_key = |koid| {
            encode_entity_posting_key(&EntityPostingKey {
                generation: built.generation,
                scope,
                entity_token: EntityToken([2; 32]),
                observed_ms: 1000,
                koid,
            })
        };
        let target_rows = [time_key(target.koid), entity_key(target.koid)];
        let live = k
            .owned_memory(&a, MEMORY_EVIDENCE_TYPE)
            .unwrap()
            .into_iter()
            .find(|obj| obj.koid != target.koid)
            .unwrap()
            .koid;
        let live_rows = [time_key(live), entity_key(live)];
        let target_locator = encode_posting_reverse_key(built.generation + 1, &scope, &target.koid);
        let mut postings = WriteBatch::default();
        for row in target_rows
            .iter()
            .chain(&live_rows)
            .chain([&target_locator])
        {
            postings.puts.push((row.clone(), vec![]));
        }
        // The target has forward-only rows in the current generation. Its retired
        // generation locator is corrupt, so recovery must use the keys themselves.
        store.write_batch(&postings).unwrap();

        let k_un = Kernel::open(store.clone(), Arc::new(ManualClock::new(20_000)), 11).unwrap();
        k_un.forget(&a, &target.koid, ForgetMode::Erase, None, None)
            .unwrap();

        // Repeatedly call recovery with max_rows = 1 and reopen kernel between iterations.
        let mut finished = false;
        for step in 0..100 {
            let kr =
                Kernel::open(store.clone(), Arc::new(ManualClock::new(30_000 + step)), 11).unwrap();
            let report = kr
                .reconcile_unconfigured_memory_erases(EraseRecoveryBudget {
                    max_obligations: 1,
                    max_rows: 1,
                })
                .unwrap();
            if report.completed == 1 {
                assert!(!report.has_more);
                finished = true;
                break;
            }
        }
        assert!(finished, "1-row budget recovery must eventually complete");
        assert!(store.get(&target_fwd).unwrap().is_none());
        assert!(store.get(&target_rev).unwrap().is_none());
        assert!(store.get(RECOVERY_CURSOR_KEY).unwrap().is_none());
        for row in target_rows.iter().chain([&target_locator]) {
            assert!(store.get(row).unwrap().is_none(), "erased posting survived");
        }
        for row in live_rows {
            assert!(
                store.get(&row).unwrap().is_some(),
                "unrelated posting removed"
            );
        }
        assert_ne!(P_MEM_ENTITY, CLEANUP_PENDING_PREFIX);
    }

    #[test]
    fn r14_03_multiple_legacy_generations_are_not_abandoned() {
        let store = Arc::new(MemoryEngine::new());
        let a = alice();
        let scope = OwnerScope::from_subject(&a).derive_persisted(1, &KEY_V1);

        // Create G1 and G2 on an unbound kernel, then strip BOTH gn/ entries to simulate
        // multiple historical generations predating gn/.
        let k_un = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11).unwrap();
        k_un.append_memory_evidence(a.clone(), "ml-b1", vec![rec("s1", "ml-e1", "legacy")])
            .unwrap();
        let g1 = k_un.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let g2 = k_un.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let mut del_gn = WriteBatch::default();
        del_gn
            .dels
            .push(encode_owner_generation_key(&scope, g1.generation));
        del_gn
            .dels
            .push(encode_owner_generation_key(&scope, g2.generation));
        store.write_batch(&del_gn).unwrap();

        // First configured rebuild (G3) binds mbd/ AND sets store-wide LEGACY_CLEANUP_REQUIRED.
        let k_cfg = Kernel::open(store.clone(), Arc::new(ManualClock::new(20_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        let g3 = k_cfg.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        assert!(store.get(LEGACY_CLEANUP_REQUIRED).unwrap().is_some());

        let ko = k_cfg
            .owned_memory(&a, MEMORY_EVIDENCE_TYPE)
            .unwrap()
            .remove(0);
        let g1_rev = encode_reverse_key(g1.generation, &ko.koid);
        let g2_rev = encode_reverse_key(g2.generation, &ko.koid);
        let g3_rev = encode_reverse_key(g3.generation, &ko.koid);
        k_cfg
            .forget(&a, &ko.koid, ForgetMode::Erase, None, None)
            .unwrap();
        assert!(store
            .get(&encode_unconfigured_erase_key(&ko.koid))
            .unwrap()
            .is_some());
        let report = k_cfg
            .reconcile_unconfigured_memory_erases(EraseRecoveryBudget::default())
            .unwrap();
        assert_eq!(report.completed, 1);
        assert!(store.get(&g1_rev).unwrap().is_none());
        assert!(store.get(&g2_rev).unwrap().is_none());
        assert!(store.get(&g3_rev).unwrap().is_none());
    }

    #[test]
    fn r16_01_first_binding_protects_all_legacy_owners_and_keys() {
        let store = Arc::new(MemoryEngine::new());
        let a = alice();
        let mut b = Subject::new("bob");
        b.roles = vec!["agent".into()];
        b.tenant = Some("tenant-b".into());
        let key_v2 = [0x88; 32];

        // Unbound store contains legacy projections for Alice (K1) and Bob (K2).
        let k_un = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11).unwrap();
        k_un.append_memory_evidence(a.clone(), "lo-a", vec![rec("s1", "ea", "alpha")])
            .unwrap();
        k_un.append_memory_evidence(b.clone(), "lo-b", vec![rec("s1", "eb", "beta")])
            .unwrap();
        let _ga = k_un.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let gb = k_un.build_memory_identity_shadow(&b, 2, &key_v2).unwrap();

        // First binding triggered by Alice (K1) sets LEGACY_CLEANUP_REQUIRED globally.
        let k1 = Kernel::open(store.clone(), Arc::new(ManualClock::new(20_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        k1.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        assert!(store.get(LEGACY_CLEANUP_REQUIRED).unwrap().is_some());

        // Erasing Bob's record (different owner AND different key K2) MUST stage mu/
        // and recovery cleans Bob's historical K2 reverse record without needing K2.
        let ko_b = k1.owned_memory(&b, MEMORY_EVIDENCE_TYPE).unwrap().remove(0);
        let gb_rev = encode_reverse_key(gb.generation, &ko_b.koid);
        assert!(store.get(&gb_rev).unwrap().is_some());
        k1.forget(&b, &ko_b.koid, ForgetMode::Erase, None, None)
            .unwrap();
        assert!(store
            .get(&encode_unconfigured_erase_key(&ko_b.koid))
            .unwrap()
            .is_some());
        let report = k1
            .reconcile_unconfigured_memory_erases(EraseRecoveryBudget::default())
            .unwrap();
        assert_eq!(report.completed, 1);
        assert!(store.get(&gb_rev).unwrap().is_none());
    }

    #[test]
    fn r16_01_promotion_cannot_bypass_legacy_migration() {
        let store = Arc::new(MemoryEngine::new());
        let a = alice();

        // Create and verify shadow on an UNBOUND store (no mbd/ yet).
        let k_un = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11).unwrap();
        k_un.append_memory_evidence(a.clone(), "pm-a", vec![rec("s1", "pm-e1", "alpha")])
            .unwrap();
        k_un.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k_un.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();

        // First binding happens through PROMOTION -> MUST still set LEGACY_CLEANUP_REQUIRED.
        let k_cfg = Kernel::open(store.clone(), Arc::new(ManualClock::new(20_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        let active = k_cfg
            .promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();
        assert_eq!(active.phase, IndexPhase::Active);
        assert!(store.get(LEGACY_CLEANUP_REQUIRED).unwrap().is_some());
    }

    #[test]
    fn r16_03_recovery_cursor_rejects_excessive_target_count_and_phase_mismatch() {
        // 1. Excessive target_count with truncated payload must fail cleanly without panicking/OOM.
        let mut bogus = vec![1u8, 0u8]; // fmt=1, phase=Reverse
        bogus.extend_from_slice(&0u32.to_be_bytes()); // last_key len = 0
        bogus.extend_from_slice(&(u32::MAX / 2).to_be_bytes()); // huge target_count
        assert!(matches!(
            EraseRecoveryCursor::decode(&bogus),
            Err(KError::Codec(_))
        ));

        // 2. Zero target_count must be rejected.
        let mut empty = vec![1u8, 0u8];
        empty.extend_from_slice(&0u32.to_be_bytes());
        empty.extend_from_slice(&0u32.to_be_bytes());
        assert!(matches!(
            EraseRecoveryCursor::decode(&empty),
            Err(KError::Codec(_))
        ));

        // 3. Phase/key prefix mismatch (phase=Reverse, key starts with "me/") must be rejected.
        let mut mismatch = vec![1u8, 0u8]; // phase=Reverse ("mr/")
        mismatch.extend_from_slice(&3u32.to_be_bytes());
        mismatch.extend_from_slice(b"me/");
        mismatch.extend_from_slice(&1u32.to_be_bytes());
        mismatch.extend_from_slice(&[0x11; 16]);
        mismatch.extend_from_slice(&0u32.to_be_bytes());
        mismatch.extend_from_slice(&0u32.to_be_bytes());
        assert!(matches!(
            EraseRecoveryCursor::decode(&mismatch),
            Err(KError::Codec(_))
        ));
    }

    #[test]
    fn r17_01_unbound_k1_k2_erase_with_k1_before_binding_cleans_k2() {
        let store = Arc::new(MemoryEngine::new());
        let a = alice();
        let key_v2 = [0x88; 32];

        // 1. Build unbound shadow generations with K1 and K2 for the same owner.
        let k_un = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11).unwrap();
        k_un.append_memory_evidence(
            a.clone(),
            "r17-1",
            vec![rec("s1", "r17-e1", "first"), rec("s1", "r17-e2", "second")],
        )
        .unwrap();
        let g1 = k_un.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let g2 = k_un.build_memory_identity_shadow(&a, 2, &key_v2).unwrap();
        assert!(read_activation_binding(store.as_ref()).unwrap().is_none());

        let target = k_un
            .owned_memory(&a, MEMORY_EVIDENCE_TYPE)
            .unwrap()
            .remove(0);
        let g1_rev = encode_reverse_key(g1.generation, &target.koid);
        let g2_rev = encode_reverse_key(g2.generation, &target.koid);
        assert!(store.get(&g1_rev).unwrap().is_some());
        assert!(store.get(&g2_rev).unwrap().is_some());

        // 2. Restart with K1 configured, and erase BEFORE rebuilding or promoting.
        let k1 = Kernel::open(store.clone(), Arc::new(ManualClock::new(20_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        k1.forget(&a, &target.koid, ForgetMode::Erase, None, None)
            .unwrap();

        // 3. Because the store was unbound with derived rows, mu/<koid> MUST be staged.
        let mu_key = encode_unconfigured_erase_key(&target.koid);
        assert!(store.get(&mu_key).unwrap().is_some());

        // 4. Bounded recovery must clean BOTH K1 and K2 reverse entries without needing K2.
        let report = k1
            .reconcile_unconfigured_memory_erases(EraseRecoveryBudget::default())
            .unwrap();
        assert_eq!(report.completed, 1);
        assert!(!report.has_more);
        assert!(store.get(&mu_key).unwrap().is_none());
        assert!(store.get(&g1_rev).unwrap().is_none());
        assert!(store.get(&g2_rev).unwrap().is_none());
    }

    #[test]
    fn r17_02_failed_recovery_page_commit_preserves_cursor_and_recovers() {
        struct FailOnDeleteKey {
            inner: Arc<MemoryEngine>,
            armed: std::sync::Mutex<Option<Vec<u8>>>,
            hit: std::sync::atomic::AtomicBool,
        }

        impl crate::storage::store::StorageEngine for FailOnDeleteKey {
            fn get(&self, key: &[u8]) -> KResult<Option<Vec<u8>>> {
                self.inner.get(key)
            }
            fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
                self.inner.scan(prefix)
            }
            fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
                let mut armed = self.armed.lock().unwrap();
                if armed.as_ref().is_some_and(|key| batch.dels.contains(key)) {
                    assert!(
                        batch
                            .puts
                            .iter()
                            .any(|(k, _)| k.as_slice() == RECOVERY_CURSOR_KEY),
                        "failed batch must be an intermediate page that both deletes the target and advances mup/"
                    );
                    armed.take();
                    self.hit.store(true, Ordering::SeqCst);
                    return Err(KError::Store("injected recovery page failure".into()));
                }
                drop(armed);
                self.inner.write_batch(batch)
            }
            fn scan_from(&self, prefix: &[u8], start: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
                self.inner.scan_from(prefix, start)
            }
            fn scan_page(
                &self,
                prefix: &[u8],
                after: Option<&[u8]>,
                limit: usize,
            ) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
                self.inner.scan_page(prefix, after, limit)
            }
        }

        let inner = Arc::new(MemoryEngine::new());
        let faulty = Arc::new(FailOnDeleteKey {
            inner: inner.clone(),
            armed: std::sync::Mutex::new(None),
            hit: std::sync::atomic::AtomicBool::new(false),
        });
        let a = alice();
        let k_cfg = Kernel::open(faulty.clone(), Arc::new(ManualClock::new(10_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        k_cfg
            .append_memory_evidence(
                a.clone(),
                "r17-2",
                vec![
                    rec("s1", "rp-1", "one"),
                    rec("s1", "rp-2", "two"),
                    rec("s1", "rp-3", "three"),
                    rec("s1", "rp-4", "four"),
                ],
            )
            .unwrap();
        let g1 = k_cfg.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();

        let target = k_cfg
            .owned_memory(&a, MEMORY_EVIDENCE_TYPE)
            .unwrap()
            .into_iter()
            .max_by_key(|o| encode_reverse_key(g1.generation, &o.koid))
            .unwrap();
        let rev_key = encode_reverse_key(g1.generation, &target.koid);
        let rev_raw = inner.get(&rev_key).unwrap().unwrap();
        let rev_val = decode_reverse_value(&rev_raw).unwrap();
        let fwd_key = encode_identity_key(
            identity_prefix_for(rev_val.class),
            g1.generation,
            &rev_val.scope,
            &rev_val.identity,
        );
        assert!(inner.get(&rev_key).unwrap().is_some());
        assert!(inner.get(&fwd_key).unwrap().is_some());

        // Erase via unconfigured handle so mu/<koid> is recorded without removing derived keys.
        let k_un = Kernel::open(faulty.clone(), Arc::new(ManualClock::new(20_000)), 11).unwrap();
        k_un.forget(&a, &target.koid, ForgetMode::Erase, None, None)
            .unwrap();
        let mu_key = encode_unconfigured_erase_key(&target.koid);
        assert!(inner.get(&mu_key).unwrap().is_some());

        let page_budget = EraseRecoveryBudget {
            max_obligations: 100,
            max_rows: 1,
        };

        // Arm failure specifically for the intermediate page batch that deletes rev_key.
        *faulty.armed.lock().unwrap() = Some(rev_key.clone());
        let mut cursor_before_fail = None;
        let mut saw_error = false;
        for _ in 0..16 {
            let prev_cursor = inner.get(RECOVERY_CURSOR_KEY).unwrap();
            match k_cfg.reconcile_unconfigured_memory_erases(page_budget) {
                Ok(r) => {
                    assert!(
                        r.has_more,
                        "expected failure before recovery completed without hitting target deletion batch"
                    );
                }
                Err(err) => {
                    assert!(matches!(err, KError::Store(_)));
                    cursor_before_fail = prev_cursor;
                    saw_error = true;
                    break;
                }
            }
        }
        assert!(saw_error);
        assert!(faulty.hit.load(Ordering::SeqCst));
        let cursor_before_fail = cursor_before_fail
            .expect("durable recovery cursor must already exist before the failed deletion page");

        // Cursor bytes, mu/ obligation, and physical target rev/fwd rows must all be preserved.
        let cursor_after_fail = inner
            .get(RECOVERY_CURSOR_KEY)
            .unwrap()
            .expect("recovery cursor must survive failed deletion page commit");
        assert_eq!(cursor_after_fail, cursor_before_fail);
        assert!(inner.get(&mu_key).unwrap().is_some());
        assert!(inner.get(&rev_key).unwrap().is_some());
        assert!(inner.get(&fwd_key).unwrap().is_some());

        // Reopen fresh handle and finish recovery page-by-page.
        let k_reopen = Kernel::open(faulty.clone(), Arc::new(ManualClock::new(30_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        let mut total_completed = 0usize;
        for _ in 0..64 {
            let r = k_reopen
                .reconcile_unconfigured_memory_erases(page_budget)
                .unwrap();
            total_completed += r.completed;
            if !r.has_more {
                break;
            }
        }
        assert_eq!(total_completed, 1);
        assert!(inner.get(&mu_key).unwrap().is_none());
        assert!(inner.get(RECOVERY_CURSOR_KEY).unwrap().is_none());
        assert!(inner.get(&rev_key).unwrap().is_none());
        assert!(inner.get(&fwd_key).unwrap().is_none());
    }
}
