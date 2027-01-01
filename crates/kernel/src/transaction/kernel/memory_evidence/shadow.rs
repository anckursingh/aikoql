//! P0·3C — Owner-scoped memory identity shadow index, backfill, parity verification,
//! transaction-local erasure staging, and canonical fallback.
//!
//! Builds on the merged PR #120 foundation (`identity.rs`, `identity_ops.rs`) without
//! altering live canonical object records or audit chains:
//! - **R8-04:** Allocates shadow generations from a **global** monotonic high-water
//!   counter (`mg/`) so rotating `key_version` or adding owners with the same name in
//!   different tenants can never reuse an earlier generation or collide on `mr/` keys.
//! - **R8-05:** Tracks a monotonic projection `revision` on `mm/` (`ShadowIndexMeta`,
//!   format byte `2`). `verify_memory_identity_shadow` revalidates both `journal_head()`
//!   and the full persisted `ShadowIndexMeta` (`generation`, `revision`, `phase`,
//!   `key_version`) under `self.pipe` immediately before publishing verified state or
//!   marking `Dirty`. Error/corruption paths apply the same `(generation, revision)` guard.
//! - **R8-06:** `build_memory_identity_shadow` writes **unverified** shadow state
//!   (`mc/` `verified: false`, `verified_at_head: 0`). Independent
//!   `verify_memory_identity_shadow` atomically publishes both `mc/` `verified: true`
//!   and updated `mm/` (`verified_at_head`, incremented `revision`) in one `WriteBatch`.
//! - **R8-07:** Extracts [`stage_memory_identity_erase_with_ctx`] (no `self.pipe` lock,
//!   no independent commit, reuses one [`IdentityMutationContext`] per generation for
//!   multi-object erasure, supports retired generations). The standalone
//!   `sync_memory_identity_erase` helper is restricted to `#[cfg(test)]`.
//! - **R8-08:** Measures `self.pipe` hold duration during shadow build via
//!   [`Kernel::build_memory_identity_shadow_timed`]. Bounded snapshot-based backfill
//!   with resumable generation progress belongs to the next integration milestone.
//! - **R9-04:** Scans the complete globally-unique `mr/ | fmt | gen` reverse inventory
//!   during verification (validating key length, scope, class, and duplicate KOIDs) so
//!   reverse-only orphans cannot escape parity verification.
//! - **R9-05:** Unifies the `self.pipe` publication fence (`journal_head`, `generation`,
//!   `revision`, `phase`, `key_version`) across codec-error, dirty, and success outcomes,
//!   and propagates dirty-write storage failures.
//! - **R9-06:** Propagates metadata and high-water read errors instead of falling back to
//!   default metadata.
//! - **R9-07:** Treats missing capacity rows (including empty classes) as strict parity
//!   failures.
//!
//! **Maturity:** Runtime-verified kernel API tested on real `Kernel` instances with
//! real on-disk `AikoqlStorageEngineV2` durable restart (`crates/runtime/tests/shadow_v2_restart.rs`).
//! Live wiring into `append_memory_evidence`, `forget`, and `search_memory_evidence`,
//! abrupt `SIGKILL` crash recovery, and large-scale benchmarks remain in the next
//! activation milestone.

use super::identity::{
    decode_capacity_value, decode_identity_key, encode_capacity_key, encode_capacity_value,
    encode_identity_key, encode_reverse_key, IndexPhase, MemoryRecordClass, OwnerCapacity,
    OwnerScope, ParityReport, PersistedOwnerScope, IDENTITY_FORMAT_V1, P_MEM_REVERSE,
};
use super::identity_ops::{
    compare_owner_inventory_with_reverse, decode_forward_value, decode_reverse_value,
    identity_prefix_for, DeleteExpectation, IdentityMutationContext, ReverseContribution,
};
use super::*;
use crate::storage::store::{StorageEngine, WriteBatch};
use std::collections::HashMap;
use std::time::Instant;

pub const P_MEM_META: &[u8] = b"mm/";
pub const P_MEM_GEN_HW: &[u8] = b"mg/";
pub const SHADOW_META_FORMAT_V2: u8 = 2;
pub(super) const MAX_DIRTY_REASON_BYTES: usize = 512;

/// Persisted lifecycle state for an owner's derived memory identity index (`mm/`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShadowIndexMeta {
    pub generation: u64,
    /// R8-05: monotonic projection revision bumped on every state transition.
    pub revision: u64,
    pub phase: IndexPhase,
    pub key_version: u32,
    pub verified_at_head: u64,
    pub dirty_reason: Option<String>,
}

impl Default for ShadowIndexMeta {
    fn default() -> Self {
        Self {
            generation: 0,
            revision: 0,
            phase: IndexPhase::Off,
            key_version: 0,
            verified_at_head: 0,
            dirty_reason: None,
        }
    }
}

/// Outcome of a shadow-aware memory identity point lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityLookupResult {
    pub koid: Option<KOID>,
    pub used_index: bool,
    pub fell_back: bool,
}

/// Outcome of running [`Kernel::verify_memory_identity_shadow`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShadowParityOutcome {
    pub generation: u64,
    pub revision: u64,
    pub evidence: ParityReport,
    pub receipts: ParityReport,
    pub capacity_ok: bool,
    pub marked_dirty: bool,
}

/// A fresh canonical identity check for one temporal posting generation.
pub struct TemporalIdentityProof {
    pub(super) pipeline: std::sync::Weak<Mutex<Pipeline>>,
    pub(super) scope: PersistedOwnerScope,
    pub(super) meta: ShadowIndexMeta,
    pub(super) evidence_count: u64,
    pub(super) evidence_bytes: u64,
}

impl TemporalIdentityProof {
    pub fn generation(&self) -> u64 {
        self.meta.generation
    }

    pub fn revision(&self) -> u64 {
        self.meta.revision
    }
}

impl ShadowParityOutcome {
    pub fn is_clean(&self) -> bool {
        self.evidence.is_clean()
            && self.receipts.is_clean()
            && self.capacity_ok
            && !self.marked_dirty
    }
}

/// Truncate a UTF-8 string strictly on a char boundary so its byte length is `<= max_bytes`.
pub(super) fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    s[..end].to_owned()
}

fn phase_to_byte(p: IndexPhase) -> u8 {
    match p {
        IndexPhase::Off => 0,
        IndexPhase::Build => 1,
        IndexPhase::Shadow => 2,
        IndexPhase::Canary => 3,
        IndexPhase::Active => 4,
        IndexPhase::Dirty => 5,
    }
}

fn phase_from_byte(b: u8) -> KResult<IndexPhase> {
    match b {
        0 => Ok(IndexPhase::Off),
        1 => Ok(IndexPhase::Build),
        2 => Ok(IndexPhase::Shadow),
        3 => Ok(IndexPhase::Canary),
        4 => Ok(IndexPhase::Active),
        5 => Ok(IndexPhase::Dirty),
        other => Err(KError::Codec(format!(
            "unknown shadow index phase byte {other}"
        ))),
    }
}

/// Encode the owner-scoped `mm/` metadata key: `mm/ | fmt | key_version BE32 | owner_token(32)`.
/// Never embeds raw tenant or owner strings in persisted storage keys.
pub fn encode_shadow_meta_key(scope: &PersistedOwnerScope) -> Vec<u8> {
    let mut out = Vec::with_capacity(P_MEM_META.len() + 1 + 4 + 32);
    out.extend_from_slice(P_MEM_META);
    out.push(IDENTITY_FORMAT_V1);
    out.extend_from_slice(&scope.key_version.to_be_bytes());
    out.extend_from_slice(&scope.owner_token);
    out
}

/// R8-04: Global monotonic generation high-water key (`mg/ | fmt`).
/// Shared across all owners and key versions so no two builds or key rotations can
/// allocate the same generation and collide on `mr/<fmt>/<gen>/<koid>`.
pub fn encode_global_gen_hw_key() -> Vec<u8> {
    let mut out = Vec::with_capacity(P_MEM_GEN_HW.len() + 1);
    out.extend_from_slice(P_MEM_GEN_HW);
    out.push(IDENTITY_FORMAT_V1);
    out
}

fn encode_gen_hw_value(generation: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 8);
    out.push(IDENTITY_FORMAT_V1);
    out.extend_from_slice(&generation.to_be_bytes());
    out
}

fn decode_gen_hw_value(raw: &[u8]) -> KResult<u64> {
    if raw.len() != 9 || raw[0] != IDENTITY_FORMAT_V1 {
        return Err(KError::Codec(
            "invalid shadow generation high-water value".into(),
        ));
    }
    Ok(u64::from_be_bytes(raw[1..9].try_into().unwrap()))
}

pub fn encode_shadow_meta_value(meta: &ShadowIndexMeta) -> KResult<Vec<u8>> {
    let reason_bytes = meta.dirty_reason.as_deref().unwrap_or("").as_bytes();
    if reason_bytes.len() > MAX_DIRTY_REASON_BYTES {
        return Err(invalid("shadow dirty_reason exceeds bound"));
    }
    if meta.generation == 0 && !matches!(meta.phase, IndexPhase::Off | IndexPhase::Dirty) {
        return Err(invalid(
            "shadow metadata with generation 0 must be Off or Dirty",
        ));
    }
    if matches!(meta.dirty_reason.as_deref(), Some("")) {
        return Err(invalid("shadow dirty_reason must not be empty"));
    }
    let mut out = Vec::with_capacity(1 + 8 + 8 + 1 + 4 + 8 + 1 + 4 + reason_bytes.len());
    out.push(SHADOW_META_FORMAT_V2);
    out.extend_from_slice(&meta.generation.to_be_bytes());
    out.extend_from_slice(&meta.revision.to_be_bytes());
    out.push(phase_to_byte(meta.phase));
    out.extend_from_slice(&meta.key_version.to_be_bytes());
    out.extend_from_slice(&meta.verified_at_head.to_be_bytes());
    match &meta.dirty_reason {
        None => out.push(0),
        Some(reason) => {
            out.push(1);
            out.extend_from_slice(&(reason.len() as u32).to_be_bytes());
            out.extend_from_slice(reason.as_bytes());
        }
    }
    Ok(out)
}

pub fn decode_shadow_meta_value(raw: &[u8]) -> KResult<ShadowIndexMeta> {
    let min_len = 1 + 8 + 8 + 1 + 4 + 8 + 1;
    if raw.len() < min_len {
        return Err(KError::Codec("truncated shadow index metadata".into()));
    }
    if raw[0] != SHADOW_META_FORMAT_V2 {
        return Err(KError::Codec(format!(
            "unsupported shadow index metadata version {}",
            raw[0]
        )));
    }
    let generation = u64::from_be_bytes(raw[1..9].try_into().unwrap());
    let revision = u64::from_be_bytes(raw[9..17].try_into().unwrap());
    let phase = phase_from_byte(raw[17])?;
    if generation == 0 && !matches!(phase, IndexPhase::Off | IndexPhase::Dirty) {
        return Err(KError::Codec(
            "shadow metadata with generation 0 must be Off or Dirty".into(),
        ));
    }
    let key_version = u32::from_be_bytes(raw[18..22].try_into().unwrap());
    let verified_at_head = u64::from_be_bytes(raw[22..30].try_into().unwrap());
    let has_reason = raw[30];
    let dirty_reason = match has_reason {
        0 => {
            if raw.len() != min_len {
                return Err(KError::Codec(
                    "trailing bytes in shadow index metadata".into(),
                ));
            }
            None
        }
        1 => {
            if raw.len() < min_len + 4 {
                return Err(KError::Codec(
                    "truncated dirty_reason length in shadow index metadata".into(),
                ));
            }
            let rlen = u32::from_be_bytes(raw[31..35].try_into().unwrap()) as usize;
            if rlen == 0 || rlen > MAX_DIRTY_REASON_BYTES || raw.len() != min_len + 4 + rlen {
                return Err(KError::Codec(
                    "invalid dirty_reason length or trailing bytes in shadow index metadata".into(),
                ));
            }
            let s = std::str::from_utf8(&raw[35..])
                .map_err(|e| KError::Codec(format!("invalid utf8 in dirty_reason: {e}")))?;
            Some(s.to_owned())
        }
        other => {
            return Err(KError::Codec(format!(
                "invalid dirty_reason tag {other} in shadow index metadata"
            )))
        }
    };
    Ok(ShadowIndexMeta {
        generation,
        revision,
        phase,
        key_version,
        verified_at_head,
        dirty_reason,
    })
}

pub(super) fn decode_hex_32(hex: &str) -> KResult<[u8; 32]> {
    if hex.len() != 64 {
        return Err(KError::Codec(
            "memory digest extension must be 64 hex characters".into(),
        ));
    }
    let mut out = [0u8; 32];
    let bytes = hex.as_bytes();
    for i in 0..32 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> KResult<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(KError::Codec("non-hex character in memory digest".into())),
    }
}

/// Derive the canonical `ReverseContribution` directly from a stored `KnowledgeObject`,
/// reusing an already-encoded canonical payload length to avoid redundant serialization.
pub fn canonical_contribution_for_ko_with_size(
    ko: &KnowledgeObject,
    charged_bytes: u64,
    key_version: u32,
    domain_key: &[u8],
) -> KResult<ReverseContribution> {
    let class = match ko.metadata.type_name.as_str() {
        MEMORY_EVIDENCE_TYPE => MemoryRecordClass::Evidence,
        MEMORY_BATCH_TYPE => MemoryRecordClass::Receipt,
        other => {
            return Err(invalid(&format!(
                "object type '{other}' is not a memory evidence record"
            )))
        }
    };
    let identity = text_value(&ko.extensions, KEY)
        .ok_or_else(|| invalid("canonical memory object missing identity extension"))?
        .to_owned();
    let digest_hex = text_value(&ko.extensions, DIGEST)
        .ok_or_else(|| invalid("canonical memory object missing digest extension"))?;
    let digest = decode_hex_32(digest_hex)?;
    let scope = OwnerScope {
        tenant: ko.metadata.tenant.clone(),
        owner: ko.security.owner.clone(),
    }
    .derive_persisted(key_version, domain_key);
    Ok(ReverseContribution {
        class,
        version: ko.version,
        charged_bytes,
        digest,
        scope,
        identity,
    })
}

/// Derive the canonical `ReverseContribution` directly from a stored `KnowledgeObject`.
/// Never trusts caller-supplied identities, digests, byte sizes, or owner scopes.
pub fn canonical_contribution_for_ko(
    ko: &KnowledgeObject,
    key_version: u32,
    domain_key: &[u8],
) -> KResult<ReverseContribution> {
    let charged_bytes = codec::encode_ko(ko).len() as u64;
    canonical_contribution_for_ko_with_size(ko, charged_bytes, key_version, domain_key)
}

/// R8-07: Transaction-local erasure staging helper.
///
/// Does **not** acquire `self.pipe` and does **not** commit independently. Callers pass
/// a shared [`IdentityMutationContext`] per generation so multi-object erasure accumulates
/// exact capacity decrements and commits atomically alongside canonical erasure.
pub fn stage_memory_identity_erase_with_ctx(
    engine: &dyn StorageEngine,
    ctx: &mut IdentityMutationContext,
    ko: &KnowledgeObject,
    key_version: u32,
    domain_key: &[u8],
) -> KResult<bool> {
    let expected = canonical_contribution_for_ko(ko, key_version, domain_key)?;
    ctx.delete_with_expectation(engine, &ko.koid, &DeleteExpectation::Indexed(expected))
}

pub(super) fn scope_prefix(prefix: &[u8], generation: u64, scope: &PersistedOwnerScope) -> Vec<u8> {
    let mut out = Vec::with_capacity(prefix.len() + 1 + 8 + 4 + 32);
    out.extend_from_slice(prefix);
    out.push(IDENTITY_FORMAT_V1);
    out.extend_from_slice(&generation.to_be_bytes());
    out.extend_from_slice(&scope.key_version.to_be_bytes());
    out.extend_from_slice(&scope.owner_token);
    out
}

fn require_no_scope_cleanup(
    engine: &dyn StorageEngine,
    scope: &PersistedOwnerScope,
) -> KResult<()> {
    if engine
        .get(&super::activation::encode_cleanup_pending_key(scope))?
        .is_some()
    {
        return Err(KError::Retryable("memory identity cleanup pending".into()));
    }
    Ok(())
}

fn write_shadow_meta(
    engine: &dyn StorageEngine,
    scope: &PersistedOwnerScope,
    meta: &ShadowIndexMeta,
) -> KResult<()> {
    let mut batch = WriteBatch::default();
    batch.puts.push((
        encode_shadow_meta_key(scope),
        encode_shadow_meta_value(meta)?,
    ));
    engine.write_batch(&batch)
}

pub(super) fn read_shadow_meta(
    engine: &dyn StorageEngine,
    scope: &PersistedOwnerScope,
) -> KResult<ShadowIndexMeta> {
    match engine.get(&encode_shadow_meta_key(scope))? {
        Some(raw) => {
            let meta = decode_shadow_meta_value(&raw)?;
            if meta.generation > 0 && meta.key_version != scope.key_version {
                return Err(KError::Codec(
                    "shadow metadata key_version does not match scope key".into(),
                ));
            }
            Ok(meta)
        }
        None => Ok(ShadowIndexMeta::default()),
    }
}

fn read_global_gen_hw(engine: &dyn StorageEngine) -> KResult<u64> {
    match engine.get(&encode_global_gen_hw_key())? {
        Some(raw) => decode_gen_hw_value(&raw),
        None => Ok(0),
    }
}

/// R10-04: Checked insertion into canonical inventory so duplicate canonical identities
/// return a codec error instead of silently overwriting an earlier contribution.
fn insert_canonical_contribution(
    inventory: &mut HashMap<String, super::identity::IdentityContribution>,
    identity: String,
    contribution: super::identity::IdentityContribution,
) -> KResult<()> {
    use std::collections::hash_map::Entry;
    match inventory.entry(identity) {
        Entry::Vacant(slot) => {
            slot.insert(contribution);
            Ok(())
        }
        Entry::Occupied(_) => Err(KError::Codec("duplicate canonical memory identity".into())),
    }
}

type ReverseInventory = HashMap<KOID, ReverseContribution>;

/// R9-04: Enumerate the complete `mr/ | fmt | generation` reverse inventory for a
/// globally unique generation allocated through `mg/`. Validates key length, scope,
/// record class, and duplicate KOIDs so reverse-only orphans cannot escape verification.
pub(super) fn reverse_inventory_for_generation(
    engine: &dyn StorageEngine,
    generation: u64,
    scope: &PersistedOwnerScope,
) -> KResult<(ReverseInventory, ReverseInventory)> {
    let mut prefix = Vec::with_capacity(P_MEM_REVERSE.len() + 1 + 8);
    prefix.extend_from_slice(P_MEM_REVERSE);
    prefix.push(IDENTITY_FORMAT_V1);
    prefix.extend_from_slice(&generation.to_be_bytes());
    let mut evidence = HashMap::new();
    let mut receipts = HashMap::new();
    for (key, value) in engine.scan(&prefix)? {
        let suffix = key
            .strip_prefix(prefix.as_slice())
            .ok_or_else(|| KError::Codec("invalid reverse key prefix".into()))?;
        let bytes: [u8; 16] = suffix
            .try_into()
            .map_err(|_| KError::Codec("invalid reverse KOID key length".into()))?;
        let koid = KOID::from_bytes(bytes);
        let rc = decode_reverse_value(&value)?;
        if rc.scope != *scope {
            return Err(KError::Codec("reverse generation scope mismatch".into()));
        }
        let target = match rc.class {
            MemoryRecordClass::Evidence => &mut evidence,
            MemoryRecordClass::Receipt => &mut receipts,
        };
        if target.insert(koid, rc).is_some() {
            return Err(KError::Codec(
                "duplicate reverse contribution in generation".into(),
            ));
        }
    }
    Ok((evidence, receipts))
}

fn index_contributions_for_class(
    engine: &dyn StorageEngine,
    generation: u64,
    scope: &PersistedOwnerScope,
    class: MemoryRecordClass,
    reverse_inventory: &ReverseInventory,
) -> KResult<HashMap<String, super::identity::IdentityContribution>> {
    let prefix = identity_prefix_for(class);
    let scan_prefix = scope_prefix(prefix, generation, scope);
    let mut out = HashMap::new();
    for (k, v) in engine.scan(&scan_prefix)? {
        let (row_gen, row_scope, identity) = decode_identity_key(prefix, &k)?;
        if row_gen != generation || row_scope != *scope {
            continue;
        }
        let fwd = decode_forward_value(&v)?;
        let (charged_bytes, has_reverse) = match reverse_inventory.get(&fwd.koid) {
            Some(rc) => (rc.charged_bytes, true),
            None => (0, false),
        };
        out.insert(
            identity,
            super::identity::IdentityContribution {
                koid: fwd.koid,
                version: fwd.version,
                digest: fwd.digest,
                charged_bytes,
                has_reverse,
            },
        );
    }
    Ok(out)
}

/// R9-07: Strict capacity check — absent capacity rows fail parity even when expected
/// count and bytes are zero (never silently synthesizes missing persisted state).
fn check_capacity_counts(
    engine: &dyn StorageEngine,
    generation: u64,
    scope: &PersistedOwnerScope,
    class: MemoryRecordClass,
    expected_count: u64,
    expected_bytes: u64,
) -> KResult<Option<OwnerCapacity>> {
    let key = encode_capacity_key(generation, scope, class);
    let Some(raw) = engine.get(&key)? else {
        return Ok(None);
    };
    let cap = decode_capacity_value(&raw)?;
    if cap.count == expected_count && cap.encoded_bytes == expected_bytes {
        Ok(Some(cap))
    } else {
        Ok(None)
    }
}

impl Kernel {
    /// Read the persisted shadow memory identity lifecycle metadata (`mm/`) for `subject`.
    pub fn memory_identity_shadow_meta(
        &self,
        subject: &Subject,
        key_version: u32,
        domain_key: &[u8],
    ) -> KResult<ShadowIndexMeta> {
        let scope = OwnerScope::from_subject(subject).derive_persisted(key_version, domain_key);
        read_shadow_meta(self.repo.engine(), &scope)
    }

    /// Transition `subject`'s shadow memory identity index to `IndexPhase::Dirty`
    /// (fail-closed) under `self.pipe`, bumping `revision`.
    pub fn mark_memory_identity_dirty(
        &self,
        subject: &Subject,
        key_version: u32,
        domain_key: &[u8],
        reason: &str,
    ) -> KResult<ShadowIndexMeta> {
        let _pipe = self.pipe.lock().unwrap();
        let scope = OwnerScope::from_subject(subject).derive_persisted(key_version, domain_key);
        self.mark_scope_dirty_locked(&scope, None, reason)
    }

    /// Mark `scope` `Dirty` under `self.pipe`. When `expected` is `Some((gen, rev))`,
    /// refuses to overwrite a newer generation or revision (R8-05).
    pub(super) fn mark_scope_dirty_locked(
        &self,
        scope: &PersistedOwnerScope,
        expected: Option<(u64, u64)>,
        reason: &str,
    ) -> KResult<ShadowIndexMeta> {
        let engine = self.repo.engine();
        let mut meta = match read_shadow_meta(engine, scope) {
            Ok(m) => {
                if let Some((exp_gen, exp_rev)) = expected {
                    if m.generation != exp_gen || m.revision != exp_rev {
                        self.memory_identity_metrics
                            .record_dirty(super::activation::DirtyPublication::Superseded);
                        return Err(KError::Retryable(
                            "shadow metadata changed before marking dirty".into(),
                        ));
                    }
                }
                m
            }
            Err(err) => {
                self.memory_identity_metrics
                    .record_dirty(super::activation::DirtyPublication::Failed);
                if expected.is_some() {
                    return Err(KError::Retryable(
                        "shadow metadata unreadable; skipping guarded dirty write".into(),
                    ));
                }
                return Err(err);
            }
        };
        let safe_reason = truncate_utf8_bytes(reason, MAX_DIRTY_REASON_BYTES);
        meta.revision = meta
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid("shadow index revision overflow"))?;
        meta.phase = IndexPhase::Dirty;
        meta.key_version = scope.key_version;
        meta.dirty_reason = if safe_reason.is_empty() {
            Some("shadow index marked dirty".into())
        } else {
            Some(safe_reason)
        };
        if let Err(err) = write_shadow_meta(engine, scope, &meta) {
            self.memory_identity_metrics
                .record_dirty(super::activation::DirtyPublication::Failed);
            return Err(err);
        }
        self.memory_identity_metrics
            .record_dirty(super::activation::DirtyPublication::Persisted);
        Ok(meta)
    }

    /// Build a fresh globally-unique shadow generation for `subject` via
    /// [`IdentityMutationContext`].
    ///
    /// - **R8-04:** Allocates `next_gen` from the global `mg/` counter so key rotations
    ///   and multi-tenant owners never collide on `mr/`.
    /// - **R8-06:** Writes **unverified** shadow state (`mc/` `verified: false`,
    ///   `verified_at_head: 0`). Call [`Kernel::verify_memory_identity_shadow`] to run
    ///   independent parity verification and atomically publish `verified: true`.
    pub fn build_memory_identity_shadow(
        &self,
        subject: &Subject,
        key_version: u32,
        domain_key: &[u8],
    ) -> KResult<ShadowIndexMeta> {
        let (meta, _) =
            self.build_memory_identity_shadow_timed(subject, key_version, domain_key)?;
        Ok(meta)
    }

    /// R8-08: Same as [`Kernel::build_memory_identity_shadow`], also returning the
    /// measured `self.pipe` global writer-lock hold duration in microseconds.
    pub fn build_memory_identity_shadow_timed(
        &self,
        subject: &Subject,
        key_version: u32,
        domain_key: &[u8],
    ) -> KResult<(ShadowIndexMeta, u64)> {
        self.build_memory_identity_shadow_inner(subject, key_version, domain_key, || {}, || {})
    }

    fn build_memory_identity_shadow_inner<F: FnOnce(), G: FnOnce()>(
        &self,
        subject: &Subject,
        key_version: u32,
        domain_key: &[u8],
        during_unlocked_scan: F,
        before_reacquire: G,
    ) -> KResult<(ShadowIndexMeta, u64)> {
        let _pipe = self.pipe.lock().unwrap();
        let lock_start = Instant::now();
        let engine = self.repo.engine();
        let scope = OwnerScope::from_subject(subject).derive_persisted(key_version, domain_key);
        require_no_scope_cleanup(engine, &scope)?;
        // R9-06: Propagate actual metadata read/codec errors instead of silently resetting.
        let prev_meta = read_shadow_meta(engine, &scope)?;
        let prev_hw = read_global_gen_hw(engine)?;
        let next_gen = prev_meta
            .generation
            .max(prev_hw)
            .checked_add(1)
            .ok_or_else(|| invalid("shadow index generation overflow"))?;
        let build_rev = prev_meta
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid("shadow index revision overflow"))?;
        let shadow_rev = build_rev
            .checked_add(1)
            .ok_or_else(|| invalid("shadow index revision overflow"))?;
        let head = self.journal_head()?;

        // Refuse to reuse any capacity slot at next_gen (defense in depth).
        for class in [MemoryRecordClass::Evidence, MemoryRecordClass::Receipt] {
            if engine
                .get(&encode_capacity_key(next_gen, &scope, class))?
                .is_some()
            {
                return Err(invalid(
                    "shadow generation already contains capacity state; refusing reuse",
                ));
            }
        }

        // R15-01: Once a store is bound via mbd/, EVERY handle (including unconfigured handles)
        // must respect that binding.
        if let Some(binding) = super::activation::read_activation_binding(engine)? {
            if !binding.matches_key(key_version, domain_key) {
                return Err(invalid(
                    "memory scope key does not match store activation binding",
                ));
            }
        }
        // R15-01: A configured kernel must never build or persist a binding for a different key.
        if let Some(cfg) = self.memory_scope_key.as_ref() {
            if cfg.key_version() != key_version || cfg.key().as_slice() != domain_key {
                return Err(invalid(
                    "requested scope key differs from configured memory scope key",
                ));
            }
        }

        // Persist global high-water mark, owner generation entries (R12-01 + R14-03),
        // centralized mbd/ binding + legacy cleanup flag (R16-01), and Build phase atomically.
        let mut init = WriteBatch::default();
        init.puts
            .push((encode_global_gen_hw_key(), encode_gen_hw_value(next_gen)));
        if prev_meta.generation > 0 {
            init.puts.push((
                super::activation::encode_owner_generation_key(&scope, prev_meta.generation),
                vec![1],
            ));
        }
        if self.memory_scope_key.is_some() {
            super::activation::stage_initial_activation_binding(
                engine,
                &mut init,
                key_version,
                domain_key,
            )?;
        }
        init.puts.push((
            super::activation::encode_owner_generation_key(&scope, next_gen),
            vec![1],
        ));
        init.puts.push((
            encode_shadow_meta_key(&scope),
            encode_shadow_meta_value(&ShadowIndexMeta {
                generation: next_gen,
                revision: build_rev,
                phase: IndexPhase::Build,
                key_version,
                verified_at_head: 0,
                dirty_reason: None,
            })?,
        ));
        engine.write_batch(&init)?;
        let wm_start = super::activation::effective_owner_watermark(engine, &scope)?;
        let phase1_us = lock_start.elapsed().as_micros() as u64;
        // P0·3G / R8-08: Release the global writer lock during canonical scanning and
        // SHA-256 contribution derivation so unrelated writers proceed unimpeded.
        drop(_pipe);
        during_unlocked_scan();

        let build_result: KResult<WriteBatch> = (|| {
            let mut ctx = IdentityMutationContext::new(next_gen);
            for ty in [MEMORY_EVIDENCE_TYPE, MEMORY_BATCH_TYPE] {
                for ko in self.owned_memory(subject, ty)? {
                    if engine
                        .get(&encode_reverse_key(next_gen, &ko.koid))?
                        .is_some()
                    {
                        return Err(invalid(
                            "reverse key already exists at freshly allocated shadow generation",
                        ));
                    }
                    let rc = canonical_contribution_for_ko(&ko, key_version, domain_key)?;
                    ctx.put(engine, &ko.koid, rc)?;
                }
            }
            let mut batch = WriteBatch::default();
            ctx.finalize(&mut batch);

            // R8-06: Builder ALWAYS writes unverified capacity (`verified: false`) and
            // `verified_at_head: 0`. Independent parity verification promotes both atomically.
            for class in [MemoryRecordClass::Evidence, MemoryRecordClass::Receipt] {
                let cap_key = encode_capacity_key(next_gen, &scope, class);
                if let Some((_, val)) = batch.puts.iter_mut().find(|(k, _)| *k == cap_key) {
                    let mut cap = decode_capacity_value(val)?;
                    cap.verified = false;
                    *val = encode_capacity_value(&cap);
                } else {
                    let empty = OwnerCapacity {
                        count: 0,
                        encoded_bytes: 0,
                        revision: 0,
                        verified: false,
                    };
                    batch.puts.push((cap_key, encode_capacity_value(&empty)));
                }
            }

            let meta = ShadowIndexMeta {
                generation: next_gen,
                revision: shadow_rev,
                phase: IndexPhase::Shadow,
                key_version,
                verified_at_head: 0,
                dirty_reason: None,
            };
            batch.puts.push((
                encode_shadow_meta_key(&scope),
                encode_shadow_meta_value(&meta)?,
            ));
            Ok(batch)
        })();

        // Hook runs AFTER constructing the derived WriteBatch and BEFORE reacquiring self.pipe.
        before_reacquire();

        // Phase 3: Re-acquire global writer lock briefly to validate Build fence,
        // store activation binding (PR #126 P0), and owner watermark before publishing.
        let _pipe = self.pipe.lock().unwrap();
        let phase3_start = Instant::now();
        let _ = head;
        require_no_scope_cleanup(engine, &scope)?;
        let current = read_shadow_meta(engine, &scope)?;
        if current.generation != next_gen
            || current.revision != build_rev
            || current.phase != IndexPhase::Build
        {
            return Err(KError::Retryable(
                "shadow build generation superseded before publish".into(),
            ));
        }
        if let Some(binding) = super::activation::read_activation_binding(engine)? {
            if !binding.matches_key(key_version, domain_key) {
                self.mark_scope_dirty_locked(
                    &scope,
                    Some((next_gen, build_rev)),
                    "store binding changed during shadow build",
                )?;
                return Err(KError::Retryable(
                    "store binding changed during shadow build".into(),
                ));
            }
        }
        let res = match build_result {
            Ok(batch) => {
                let wm_now = super::activation::effective_owner_watermark(engine, &scope)?;
                if wm_now != wm_start {
                    self.mark_scope_dirty_locked(
                        &scope,
                        Some((next_gen, build_rev)),
                        "concurrent owner write during unlocked shadow build",
                    )?;
                    return Err(KError::Retryable(
                        "owner watermark changed during memory shadow build".into(),
                    ));
                }
                engine.write_batch(&batch)?;
                read_shadow_meta(engine, &scope)
            }
            Err(err) => {
                // R10-03: Propagate dirty-publication failure instead of silently discarding it.
                self.mark_scope_dirty_locked(
                    &scope,
                    Some((next_gen, build_rev)),
                    &err.to_string(),
                )?;
                Err(err)
            }
        };
        let elapsed_us = phase1_us.saturating_add(phase3_start.elapsed().as_micros() as u64);
        res.map(|m| (m, elapsed_us))
    }

    /// Run independent differential parity verification between canonical `owned_memory`
    /// and derived `me/`/`mb/`/`mr/`/`mc/` rows for `subject`.
    ///
    /// - **R8-05:** Revalidates both `journal_head()` and full `ShadowIndexMeta`
    ///   (`generation`, `revision`, `phase`, `key_version`) under `self.pipe` before
    ///   publishing verified state or marking `Dirty`.
    /// - **R8-06:** Atomically writes `mc/` `verified: true` rows and updated `mm/`
    ///   (`verified_at_head`, incremented `revision`) in one `WriteBatch`.
    pub fn verify_memory_identity_shadow(
        &self,
        subject: &Subject,
        key_version: u32,
        domain_key: &[u8],
    ) -> KResult<ShadowParityOutcome> {
        self.verify_memory_identity_shadow_inner(subject, key_version, domain_key, None, |_| {})
            .map(|(outcome, _)| outcome)
    }

    /// Check canonical identity parity and get a proof for the resulting revision.
    pub fn verify_memory_identity_for_temporal_postings(
        &self,
        subject: &Subject,
    ) -> KResult<TemporalIdentityProof> {
        let cfg = self.temporal_posting_config()?;
        let auth_epoch = self.temporal_posting_auth_epoch(subject)?;
        if !super::activation::read_activation_binding(self.repo.engine())?
            .is_some_and(|binding| binding.matches_key(cfg.key_version(), cfg.key()))
        {
            return Err(invalid(
                "temporal posting scope key does not match the store binding",
            ));
        }
        let (_, proof) = self.verify_memory_identity_shadow_inner(
            subject,
            cfg.key_version(),
            cfg.key(),
            Some(auth_epoch),
            |_| {},
        )?;
        proof.ok_or_else(|| invalid("canonical identity verification failed for temporal postings"))
    }

    #[cfg(test)]
    fn verify_memory_identity_shadow_with_hook<F: FnOnce(Option<&KError>)>(
        &self,
        subject: &Subject,
        key_version: u32,
        domain_key: &[u8],
        before_publish: F,
    ) -> KResult<ShadowParityOutcome> {
        self.verify_memory_identity_shadow_inner(
            subject,
            key_version,
            domain_key,
            None,
            before_publish,
        )
        .map(|(outcome, _)| outcome)
    }

    fn verify_memory_identity_shadow_inner<F: FnOnce(Option<&KError>)>(
        &self,
        subject: &Subject,
        key_version: u32,
        domain_key: &[u8],
        proof_auth_epoch: Option<u64>,
        before_publish: F,
    ) -> KResult<(ShadowParityOutcome, Option<TemporalIdentityProof>)> {
        let engine = self.repo.engine();
        let scope = OwnerScope::from_subject(subject).derive_persisted(key_version, domain_key);
        require_no_scope_cleanup(engine, &scope)?;
        let head_before = self.journal_head()?;
        let wm_before = super::activation::effective_owner_watermark(engine, &scope)?;
        let meta = read_shadow_meta(engine, &scope)?;
        if meta.generation == 0
            || meta.key_version != key_version
            || !matches!(
                meta.phase,
                IndexPhase::Shadow | IndexPhase::Canary | IndexPhase::Active
            )
        {
            return Err(invalid(
                "shadow memory identity index not active for requested key_version",
            ));
        }

        let verify_inner: KResult<(
            ParityReport,
            ParityReport,
            Option<OwnerCapacity>,
            Option<OwnerCapacity>,
        )> = (|| {
            let mut canonical_ev = HashMap::new();
            for ko in self.owned_memory(subject, MEMORY_EVIDENCE_TYPE)? {
                let rc = canonical_contribution_for_ko(&ko, key_version, domain_key)?;
                insert_canonical_contribution(
                    &mut canonical_ev,
                    rc.identity,
                    super::identity::IdentityContribution {
                        koid: ko.koid,
                        version: rc.version,
                        digest: rc.digest,
                        charged_bytes: rc.charged_bytes,
                        has_reverse: true,
                    },
                )?;
            }
            let mut canonical_rc = HashMap::new();
            for ko in self.owned_memory(subject, MEMORY_BATCH_TYPE)? {
                let rc = canonical_contribution_for_ko(&ko, key_version, domain_key)?;
                insert_canonical_contribution(
                    &mut canonical_rc,
                    rc.identity,
                    super::identity::IdentityContribution {
                        koid: ko.koid,
                        version: rc.version,
                        digest: rc.digest,
                        charged_bytes: rc.charged_bytes,
                        has_reverse: true,
                    },
                )?;
            }

            let (reverse_ev, reverse_rc) =
                reverse_inventory_for_generation(engine, meta.generation, &scope)?;
            let indexed_ev = index_contributions_for_class(
                engine,
                meta.generation,
                &scope,
                MemoryRecordClass::Evidence,
                &reverse_ev,
            )?;
            let ev_report = compare_owner_inventory_with_reverse(
                &scope,
                MemoryRecordClass::Evidence,
                &canonical_ev,
                &indexed_ev,
                &reverse_ev,
            )?;

            let indexed_rc = index_contributions_for_class(
                engine,
                meta.generation,
                &scope,
                MemoryRecordClass::Receipt,
                &reverse_rc,
            )?;
            let rc_report = compare_owner_inventory_with_reverse(
                &scope,
                MemoryRecordClass::Receipt,
                &canonical_rc,
                &indexed_rc,
                &reverse_rc,
            )?;

            let cap_ev = check_capacity_counts(
                engine,
                meta.generation,
                &scope,
                MemoryRecordClass::Evidence,
                ev_report.canonical_count,
                ev_report.canonical_bytes,
            )?;
            let cap_rc = check_capacity_counts(
                engine,
                meta.generation,
                &scope,
                MemoryRecordClass::Receipt,
                rc_report.canonical_count,
                rc_report.canonical_bytes,
            )?;
            Ok((ev_report, rc_report, cap_ev, cap_rc))
        })();

        // R10-01: Expose pending verification error to deterministic concurrency tests.
        before_publish(verify_inner.as_ref().err());

        // R9-05: Unified publication fence BEFORE interpreting codec-error, dirty, or success
        // results so a stale verifier can never mutate metadata for a newer snapshot.
        let _pipe = self.pipe.lock().unwrap();
        if proof_auth_epoch
            .is_some_and(|epoch| self.memory_auth_generation.load(Ordering::Acquire) != epoch)
        {
            return Err(KError::Retryable(
                "temporal identity verification authorization changed".into(),
            ));
        }
        require_no_scope_cleanup(engine, &scope)?;
        let current = read_shadow_meta(engine, &scope)?;
        let stale = self.journal_head()? != head_before
            || current.generation != meta.generation
            || current.revision != meta.revision
            || current.phase != meta.phase
            || current.key_version != meta.key_version;
        if stale {
            return Err(KError::Retryable(
                "shadow verification snapshot changed (stale verifier rejected)".into(),
            ));
        }

        let (ev_report, rc_report, cap_ev, cap_rc) = match verify_inner {
            Ok(vals) => vals,
            Err(err @ KError::Codec(_)) => {
                self.mark_scope_dirty_locked(
                    &scope,
                    Some((current.generation, current.revision)),
                    &err.to_string(),
                )?;
                return Err(err);
            }
            Err(err) => return Err(err),
        };

        let capacity_ok = cap_ev.is_some() && cap_rc.is_some();
        let clean = ev_report.is_clean() && rc_report.is_clean() && capacity_ok;
        if !clean {
            let dirty = self.mark_scope_dirty_locked(
                &scope,
                Some((current.generation, current.revision)),
                "shadow parity mismatch",
            )?;
            return Ok((
                ShadowParityOutcome {
                    generation: current.generation,
                    revision: dirty.revision,
                    evidence: ev_report,
                    receipts: rc_report,
                    capacity_ok,
                    marked_dirty: true,
                },
                None,
            ));
        }

        // R8-06: Atomically publish verified capacity rows AND verified metadata together.
        let next_rev = current
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid("shadow index revision overflow"))?;
        let mut ev_cap = cap_ev.unwrap();
        ev_cap.verified = true;
        let mut rc_cap = cap_rc.unwrap();
        rc_cap.verified = true;
        let verified_wm = if wm_before == 0 {
            head_before.0
        } else {
            wm_before
        };
        let updated_meta = ShadowIndexMeta {
            generation: current.generation,
            revision: next_rev,
            phase: current.phase,
            key_version: current.key_version,
            verified_at_head: verified_wm,
            dirty_reason: None,
        };
        let mut batch = WriteBatch::default();
        if wm_before == 0 {
            super::activation::stage_owner_watermark(&mut batch, &scope, verified_wm);
        }
        batch.puts.push((
            encode_capacity_key(current.generation, &scope, MemoryRecordClass::Evidence),
            encode_capacity_value(&ev_cap),
        ));
        batch.puts.push((
            encode_capacity_key(current.generation, &scope, MemoryRecordClass::Receipt),
            encode_capacity_value(&rc_cap),
        ));
        batch.puts.push((
            encode_shadow_meta_key(&scope),
            encode_shadow_meta_value(&updated_meta)?,
        ));
        engine.write_batch(&batch)?;

        let proof = proof_auth_epoch.map(|_| TemporalIdentityProof {
            pipeline: Arc::downgrade(&self.pipe),
            scope,
            meta: updated_meta,
            evidence_count: ev_report.canonical_count,
            evidence_bytes: ev_report.canonical_bytes,
        });
        Ok((
            ShadowParityOutcome {
                generation: current.generation,
                revision: next_rev,
                evidence: ev_report,
                receipts: rc_report,
                capacity_ok: true,
                marked_dirty: false,
            },
            proof,
        ))
    }

    /// Look up a memory identity (`Evidence` or `Receipt`) using the owner's shadow
    /// forward index when healthy, always verifying the canonical head object and both
    /// fresh persisted ACLs and cached ACLs.
    ///
    /// - ACL denial returns `Err` immediately without marking `mm/` `Dirty`.
    /// - Error/corruption `Dirty` transitions are guarded by `(generation, revision)` (R8-05).
    /// - **R8-09:** Missing forward records in `Shadow`, `Canary`, and `Active` fall back
    ///   to canonical scanning (no authoritative negative lookup until atomic maintenance
    ///   and verified freshness are active).
    pub fn lookup_memory_identity_with_fallback(
        &self,
        subject: &Subject,
        class: MemoryRecordClass,
        identity: &str,
        key_version: u32,
        domain_key: &[u8],
    ) -> KResult<IdentityLookupResult> {
        let engine = self.repo.engine();
        let scope = OwnerScope::from_subject(subject).derive_persisted(key_version, domain_key);
        let meta = if engine
            .get(&super::activation::encode_cleanup_pending_key(&scope))?
            .is_none()
        {
            read_shadow_meta(engine, &scope).ok()
        } else {
            None
        };
        let Some(meta) = meta else {
            let found = self.canonical_identity_lookup(subject, class, identity)?;
            return Ok(IdentityLookupResult {
                koid: found,
                used_index: false,
                fell_back: true,
            });
        };
        let usable = matches!(
            meta.phase,
            IndexPhase::Shadow | IndexPhase::Canary | IndexPhase::Active
        ) && meta.generation > 0
            && meta.key_version == key_version;

        if usable {
            let fwd_key = encode_identity_key(
                identity_prefix_for(class),
                meta.generation,
                &scope,
                identity,
            );
            match engine.get(&fwd_key)? {
                Some(raw) => match decode_forward_value(&raw) {
                    Ok(fwd) => {
                        if let Some(ko) = self.head_object(&fwd.koid)? {
                            let expected_type = match class {
                                MemoryRecordClass::Evidence => MEMORY_EVIDENCE_TYPE,
                                MemoryRecordClass::Receipt => MEMORY_BATCH_TYPE,
                            };
                            let shape_ok = self.memory_writer_recorded(&fwd.koid)?
                                && ko.metadata.type_name == expected_type
                                && ko.metadata.tenant == subject.tenant
                                && ko.security.owner == subject.name
                                && ko.version == fwd.version
                                && text_value(&ko.extensions, KEY) == Some(identity);
                            if shape_ok {
                                if let Ok(canon) =
                                    canonical_contribution_for_ko(&ko, key_version, domain_key)
                                {
                                    if canon.digest == fwd.digest {
                                        let fresh = AuthManager::load(&self.repo)?;
                                        fresh.authorize(subject, &ko, Action::Read)?;
                                        self.auth.read().unwrap().authorize(
                                            subject,
                                            &ko,
                                            Action::Read,
                                        )?;
                                        return Ok(IdentityLookupResult {
                                            koid: Some(fwd.koid),
                                            used_index: true,
                                            fell_back: false,
                                        });
                                    }
                                }
                            }
                        }
                        let _pipe = self.pipe.lock().unwrap();
                        let _ = self.mark_scope_dirty_locked(
                            &scope,
                            Some((meta.generation, meta.revision)),
                            "forward index disagreed with canonical head",
                        );
                    }
                    Err(_) => {
                        let _pipe = self.pipe.lock().unwrap();
                        let _ = self.mark_scope_dirty_locked(
                            &scope,
                            Some((meta.generation, meta.revision)),
                            "corrupt forward index value",
                        );
                    }
                },
                None => {
                    // R8-09: Missing forward entry in Shadow, Canary, OR Active always checks
                    // canonical storage rather than exposing an unverified negative result.
                    let found = self.canonical_identity_lookup(subject, class, identity)?;
                    if found.is_some() {
                        let _pipe = self.pipe.lock().unwrap();
                        let _ = self.mark_scope_dirty_locked(
                            &scope,
                            Some((meta.generation, meta.revision)),
                            "forward index missing live canonical identity",
                        );
                    }
                    return Ok(IdentityLookupResult {
                        koid: found,
                        used_index: false,
                        fell_back: true,
                    });
                }
            }
        }

        let found = self.canonical_identity_lookup(subject, class, identity)?;
        Ok(IdentityLookupResult {
            koid: found,
            used_index: false,
            fell_back: true,
        })
    }

    fn canonical_identity_lookup(
        &self,
        subject: &Subject,
        class: MemoryRecordClass,
        identity: &str,
    ) -> KResult<Option<KOID>> {
        let ty = match class {
            MemoryRecordClass::Evidence => MEMORY_EVIDENCE_TYPE,
            MemoryRecordClass::Receipt => MEMORY_BATCH_TYPE,
        };
        for ko in self.owned_memory(subject, ty)? {
            if text_value(&ko.extensions, KEY) == Some(identity) {
                return Ok(Some(ko.koid));
            }
        }
        Ok(None)
    }

    /// R8-07: Experimental standalone erasure sync restricted to tests so production code
    /// cannot commit derived cleanup independently of canonical erasure. Production callers
    /// MUST use [`stage_memory_identity_erase_with_ctx`] inside the canonical transaction.
    #[cfg(test)]
    pub(crate) fn sync_memory_identity_erase_for_test(
        &self,
        ko: &KnowledgeObject,
        key_version: u32,
        domain_key: &[u8],
    ) -> KResult<bool> {
        let _pipe = self.pipe.lock().unwrap();
        let engine = self.repo.engine();
        let expected = canonical_contribution_for_ko(ko, key_version, domain_key)?;
        let scope = expected.scope;
        let meta = read_shadow_meta(engine, &scope)?;
        if meta.generation == 0
            || meta.key_version != key_version
            || !matches!(
                meta.phase,
                IndexPhase::Shadow | IndexPhase::Canary | IndexPhase::Active
            )
        {
            return Ok(false);
        }
        let mut ctx = IdentityMutationContext::new(meta.generation);
        match stage_memory_identity_erase_with_ctx(engine, &mut ctx, ko, key_version, domain_key) {
            Ok(deleted) => {
                let mut batch = WriteBatch::default();
                ctx.finalize(&mut batch);
                if let Err(err) = engine.write_batch(&batch) {
                    let _ = self.mark_scope_dirty_locked(
                        &scope,
                        Some((meta.generation, meta.revision)),
                        &err.to_string(),
                    );
                    return Err(err);
                }
                Ok(deleted)
            }
            Err(err) => {
                let _ = self.mark_scope_dirty_locked(
                    &scope,
                    Some((meta.generation, meta.revision)),
                    &err.to_string(),
                );
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge::codec;
    use crate::transaction::kernel::memory_evidence::identity::encode_reverse_key;
    use crate::transaction::kernel::memory_evidence::identity_ops::{
        encode_forward_value, encode_reverse_value,
    };
    use crate::{EvidenceMethod, MemoryEngine};
    use std::sync::Barrier;

    const TEST_KEY: &[u8] = b"test-domain-key-p0-3c-0123456789";
    const TEST_KEY_VER: u32 = 1;

    fn test_kernel() -> (Kernel, Arc<MemoryEngine>) {
        let store = Arc::new(MemoryEngine::new());
        let k = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 9).unwrap();
        (k, store)
    }

    fn test_subject(tenant: &str, name: &str) -> Subject {
        let mut s = Subject::new(name);
        s.roles = vec!["agent".into()];
        s.tenant = Some(tenant.into());
        s
    }

    fn sample_record(source: &str, event_id: &str, content: &str) -> MemoryEvidenceRecord {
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
    fn pending_cleanup_fences_in_flight_build_and_verification() {
        let (kernel, store) = test_kernel();
        let alice = test_subject("tenant-a", "alice");
        let bob = test_subject("tenant-a", "bob");
        let mark_pending = |subject| {
            let scope = OwnerScope::from_subject(subject).derive_persisted(TEST_KEY_VER, TEST_KEY);
            let mut batch = WriteBatch::new();
            super::super::activation::stage_cleanup_pending(&mut batch, &scope);
            store.write_batch(&batch).unwrap();
        };

        kernel
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let verify =
            kernel.verify_memory_identity_shadow_with_hook(&alice, TEST_KEY_VER, TEST_KEY, |_| {
                mark_pending(&alice)
            });
        assert!(matches!(verify, Err(KError::Retryable(_))));
        assert!(kernel
            .verify_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .is_err());

        let build = kernel.build_memory_identity_shadow_inner(
            &bob,
            TEST_KEY_VER,
            TEST_KEY,
            || {},
            || mark_pending(&bob),
        );
        assert!(matches!(build, Err(KError::Retryable(_))));
        assert!(kernel
            .build_memory_identity_shadow(&bob, TEST_KEY_VER, TEST_KEY)
            .is_err());
    }

    #[test]
    fn shadow_meta_codec_roundtrips_and_rejects_corruption() {
        let meta = ShadowIndexMeta {
            generation: 7,
            revision: 12,
            phase: IndexPhase::Dirty,
            key_version: 2,
            verified_at_head: 42,
            dirty_reason: Some("parity mismatch".into()),
        };
        let enc = encode_shadow_meta_value(&meta).unwrap();
        assert_eq!(decode_shadow_meta_value(&enc).unwrap(), meta);

        let mut trailing = enc.clone();
        trailing.push(0);
        assert!(decode_shadow_meta_value(&trailing).is_err());

        let mut bad_phase = enc.clone();
        bad_phase[17] = 99;
        assert!(decode_shadow_meta_value(&bad_phase).is_err());

        let mut bad_ver = enc;
        bad_ver[0] = 1; // old v1 rejected cleanly
        assert!(decode_shadow_meta_value(&bad_ver).is_err());

        assert!(encode_shadow_meta_value(&ShadowIndexMeta {
            generation: 0,
            revision: 0,
            phase: IndexPhase::Shadow,
            key_version: 1,
            verified_at_head: 0,
            dirty_reason: None,
        })
        .is_err());

        assert!(encode_shadow_meta_value(&ShadowIndexMeta {
            generation: 1,
            revision: 1,
            phase: IndexPhase::Dirty,
            key_version: 1,
            verified_at_head: 0,
            dirty_reason: Some(String::new()),
        })
        .is_err());

        let multibyte = "é".repeat(400);
        let truncated = truncate_utf8_bytes(&multibyte, MAX_DIRTY_REASON_BYTES);
        assert!(truncated.len() <= MAX_DIRTY_REASON_BYTES);
        assert!(std::str::from_utf8(truncated.as_bytes()).is_ok());
    }

    /// R8-06: Builder writes unverified capacity & verified_at_head=0; independent verify
    /// promotes both atomically.
    #[test]
    fn r8_06_independent_capacity_verification_and_memory_engine_reopen() {
        let (k, store) = test_kernel();
        let alice = test_subject("tenant-a", "alice");
        k.append_memory_evidence(
            alice.clone(),
            "batch-1",
            vec![
                sample_record("src-1", "evt-1", "alpha"),
                sample_record("src-1", "evt-2", "beta"),
            ],
        )
        .unwrap();

        let (built, lock_us) = k
            .build_memory_identity_shadow_timed(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let _ = lock_us; // R8-08: measured pipe hold duration.
        assert_eq!(built.phase, IndexPhase::Shadow);
        assert_eq!(built.verified_at_head, 0);

        let scope = OwnerScope::from_subject(&alice).derive_persisted(TEST_KEY_VER, TEST_KEY);
        let cap_before = decode_capacity_value(
            &k.repo
                .engine()
                .get(&encode_capacity_key(
                    built.generation,
                    &scope,
                    MemoryRecordClass::Evidence,
                ))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert!(!cap_before.verified);

        let parity = k
            .verify_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        assert!(parity.is_clean());
        assert!(parity.revision > built.revision);

        // Cold reopen of Kernel over the same MemoryEngine preserves verified state.
        let reopened = Kernel::open(store, Arc::new(ManualClock::new(10_000)), 9).unwrap();
        let cap_after = decode_capacity_value(
            &reopened
                .repo
                .engine()
                .get(&encode_capacity_key(
                    built.generation,
                    &scope,
                    MemoryRecordClass::Evidence,
                ))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert!(cap_after.verified);
        assert_eq!(cap_after.count, 2);
        let meta_after = reopened
            .memory_identity_shadow_meta(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        assert!(meta_after.verified_at_head > 0);
        assert_eq!(meta_after.revision, parity.revision);
    }

    /// R8-04: Key rotation rebuild allocates a strictly newer global generation and never
    /// collides with existing `mr/` reverse entries from the previous key version.
    #[test]
    fn r8_04_key_rotation_full_index_build_isolated_without_mr_collision() {
        let (k, _store) = test_kernel();
        let alice = test_subject("tenant-a", "alice");
        k.append_memory_evidence(
            alice.clone(),
            "batch-rot",
            vec![sample_record("src-1", "evt-rot", "rotated payload")],
        )
        .unwrap();

        let meta_v1 = k
            .build_memory_identity_shadow(&alice, 1, b"domain-key-v1-012345678901234567")
            .unwrap();
        let meta_v2 = k
            .build_memory_identity_shadow(&alice, 2, b"domain-key-v2-987654321098765432")
            .unwrap();
        assert!(meta_v2.generation > meta_v1.generation);

        let p1 = k
            .verify_memory_identity_shadow(&alice, 1, b"domain-key-v1-012345678901234567")
            .unwrap();
        let p2 = k
            .verify_memory_identity_shadow(&alice, 2, b"domain-key-v2-987654321098765432")
            .unwrap();
        assert!(p1.is_clean(), "v1 parity: {p1:?}");
        assert!(p2.is_clean(), "v2 parity: {p2:?}");
    }

    /// R8-04: Same owner name across different tenants receives distinct scopes and
    /// globally distinct generations.
    #[test]
    fn r8_04_same_owner_name_across_different_tenants_isolated() {
        let (k, _store) = test_kernel();
        let alice_a = test_subject("tenant-a", "alice");
        let alice_b = test_subject("tenant-b", "alice");
        k.append_memory_evidence(
            alice_a.clone(),
            "b-a",
            vec![sample_record("src", "evt-same", "tenant a")],
        )
        .unwrap();
        k.append_memory_evidence(
            alice_b.clone(),
            "b-b",
            vec![sample_record("src", "evt-same", "tenant b")],
        )
        .unwrap();
        let m_a = k
            .build_memory_identity_shadow(&alice_a, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let m_b = k
            .build_memory_identity_shadow(&alice_b, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        assert_ne!(m_a.generation, m_b.generation);
        assert!(k
            .verify_memory_identity_shadow(&alice_a, TEST_KEY_VER, TEST_KEY)
            .unwrap()
            .is_clean());
        assert!(k
            .verify_memory_identity_shadow(&alice_b, TEST_KEY_VER, TEST_KEY)
            .unwrap()
            .is_clean());
        let ev_key = digest(&serde_json::json!([1, "src", "evt-same"]));
        let ra = k
            .lookup_memory_identity_with_fallback(
                &alice_a,
                MemoryRecordClass::Evidence,
                &ev_key,
                TEST_KEY_VER,
                TEST_KEY,
            )
            .unwrap();
        let rb = k
            .lookup_memory_identity_with_fallback(
                &alice_b,
                MemoryRecordClass::Evidence,
                &ev_key,
                TEST_KEY_VER,
                TEST_KEY,
            )
            .unwrap();
        assert!(ra.koid.is_some() && rb.koid.is_some() && ra.koid != rb.koid);
    }

    /// R8-05: Deterministic barrier test — concurrent rebuild invalidates stale verifier.
    #[test]
    fn r8_05_concurrent_verifier_and_rebuild_rejects_stale_verifier() {
        let (k, _store) = test_kernel();
        let k = Arc::new(k);
        let alice = test_subject("tenant-a", "alice");
        k.append_memory_evidence(
            alice.clone(),
            "b-r805",
            vec![sample_record("src", "e1", "payload")],
        )
        .unwrap();
        let gen1 = k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();

        let b1 = Arc::new(Barrier::new(2));
        let b2 = Arc::new(Barrier::new(2));
        let k_ver = k.clone();
        let a_ver = alice.clone();
        let b1_v = b1.clone();
        let b2_v = b2.clone();
        let t = std::thread::spawn(move || {
            k_ver.verify_memory_identity_shadow_with_hook(&a_ver, TEST_KEY_VER, TEST_KEY, |_| {
                b1_v.wait();
                b2_v.wait();
            })
        });
        b1.wait();
        let gen2 = k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        assert!(gen2.generation > gen1.generation);
        b2.wait();

        let err = t.join().unwrap().unwrap_err();
        assert!(matches!(err, KError::Retryable(_)), "got {err:?}");
        assert_eq!(
            k.memory_identity_shadow_meta(&alice, TEST_KEY_VER, TEST_KEY)
                .unwrap()
                .generation,
            gen2.generation
        );
    }

    /// R8-05: Deterministic barrier test — stale verifier cannot clear Dirty.
    #[test]
    fn r8_05_concurrent_verifier_and_dirty_does_not_clear_dirty() {
        let (k, _store) = test_kernel();
        let k = Arc::new(k);
        let alice = test_subject("tenant-a", "alice");
        k.append_memory_evidence(
            alice.clone(),
            "b-r805d",
            vec![sample_record("src", "e1", "payload")],
        )
        .unwrap();
        k.build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();

        let b1 = Arc::new(Barrier::new(2));
        let b2 = Arc::new(Barrier::new(2));
        let k_ver = k.clone();
        let a_ver = alice.clone();
        let b1_v = b1.clone();
        let b2_v = b2.clone();
        let t = std::thread::spawn(move || {
            k_ver.verify_memory_identity_shadow_with_hook(&a_ver, TEST_KEY_VER, TEST_KEY, |_| {
                b1_v.wait();
                b2_v.wait();
            })
        });
        b1.wait();
        k.mark_memory_identity_dirty(&alice, TEST_KEY_VER, TEST_KEY, "external fault")
            .unwrap();
        b2.wait();

        let err = t.join().unwrap().unwrap_err();
        assert!(matches!(err, KError::Retryable(_)), "got {err:?}");
        assert_eq!(
            k.memory_identity_shadow_meta(&alice, TEST_KEY_VER, TEST_KEY)
                .unwrap()
                .phase,
            IndexPhase::Dirty
        );
    }

    /// R8-09: Missing forward mapping in Canary falls back cleanly to canonical and marks Dirty.
    #[test]
    fn r8_09_missing_forward_in_canary_falls_back_to_canonical() {
        let (k, _store) = test_kernel();
        let alice = test_subject("tenant-a", "alice");
        k.append_memory_evidence(
            alice.clone(),
            "b-canary",
            vec![sample_record("src", "evt-can", "canary payload")],
        )
        .unwrap();
        let mut meta = k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let scope = OwnerScope::from_subject(&alice).derive_persisted(TEST_KEY_VER, TEST_KEY);
        meta.phase = IndexPhase::Canary;
        meta.revision += 1;
        write_shadow_meta(k.repo.engine(), &scope, &meta).unwrap();

        let ev_key = digest(&serde_json::json!([1, "src", "evt-can"]));
        let fwd_key = encode_identity_key(
            identity_prefix_for(MemoryRecordClass::Evidence),
            meta.generation,
            &scope,
            &ev_key,
        );
        let mut b = WriteBatch::default();
        b.dels.push(fwd_key);
        k.repo.engine().write_batch(&b).unwrap();

        let res = k
            .lookup_memory_identity_with_fallback(
                &alice,
                MemoryRecordClass::Evidence,
                &ev_key,
                TEST_KEY_VER,
                TEST_KEY,
            )
            .unwrap();
        assert!(res.koid.is_some());
        assert!(!res.used_index && res.fell_back);
        assert_eq!(
            k.memory_identity_shadow_meta(&alice, TEST_KEY_VER, TEST_KEY)
                .unwrap()
                .phase,
            IndexPhase::Dirty
        );
    }

    /// R8-07: Multi-object erasure reuses one IdentityMutationContext per generation and
    /// persists exact zeroed capacity across MemoryEngine reopen.
    #[test]
    fn r8_07_multi_object_erasure_accounting_and_reopen() {
        let (k, store) = test_kernel();
        let alice = test_subject("tenant-a", "alice");
        k.append_memory_evidence(
            alice.clone(),
            "b-multi",
            vec![
                sample_record("src", "m1", "one"),
                sample_record("src", "m2", "two"),
                sample_record("src", "m3", "three"),
            ],
        )
        .unwrap();
        let meta = k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let evs = k.owned_memory(&alice, MEMORY_EVIDENCE_TYPE).unwrap();
        assert_eq!(evs.len(), 3);

        let mut ctx = IdentityMutationContext::new(meta.generation);
        for ko in &evs {
            assert!(stage_memory_identity_erase_with_ctx(
                k.repo.engine(),
                &mut ctx,
                ko,
                TEST_KEY_VER,
                TEST_KEY
            )
            .unwrap());
        }
        let mut batch = WriteBatch::default();
        ctx.finalize(&mut batch);
        k.repo.engine().write_batch(&batch).unwrap();

        let reopened = Kernel::open(store, Arc::new(ManualClock::new(10_000)), 9).unwrap();
        let scope = OwnerScope::from_subject(&alice).derive_persisted(TEST_KEY_VER, TEST_KEY);
        let cap = decode_capacity_value(
            &reopened
                .repo
                .engine()
                .get(&encode_capacity_key(
                    meta.generation,
                    &scope,
                    MemoryRecordClass::Evidence,
                ))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cap.count, 0);
        assert_eq!(cap.encoded_bytes, 0);
    }

    #[test]
    fn p0_3c_corrupt_forward_marks_only_affected_owner_dirty_and_falls_back() {
        let (k, _store) = test_kernel();
        let alice = test_subject("tenant-a", "alice");
        let bob = test_subject("tenant-b", "bob");
        k.append_memory_evidence(
            alice.clone(),
            "batch-corrupt-a",
            vec![sample_record("src-1", "evt-c", "alice gamma")],
        )
        .unwrap();
        k.append_memory_evidence(
            bob.clone(),
            "batch-corrupt-b",
            vec![sample_record("src-1", "evt-c", "bob gamma")],
        )
        .unwrap();
        let meta_a = k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let _meta_b = k
            .build_memory_identity_shadow(&bob, TEST_KEY_VER, TEST_KEY)
            .unwrap();

        let ev_key = digest(&serde_json::json!([1, "src-1", "evt-c"]));
        let scope_a = OwnerScope::from_subject(&alice).derive_persisted(TEST_KEY_VER, TEST_KEY);
        let fwd_key = encode_identity_key(
            identity_prefix_for(MemoryRecordClass::Evidence),
            meta_a.generation,
            &scope_a,
            &ev_key,
        );

        let mut fwd =
            decode_forward_value(&k.repo.engine().get(&fwd_key).unwrap().unwrap()).unwrap();
        fwd.digest[0] ^= 0xff;
        let mut b = WriteBatch::default();
        b.puts.push((fwd_key, encode_forward_value(&fwd)));
        k.repo.engine().write_batch(&b).unwrap();

        let res_a = k
            .lookup_memory_identity_with_fallback(
                &alice,
                MemoryRecordClass::Evidence,
                &ev_key,
                TEST_KEY_VER,
                TEST_KEY,
            )
            .unwrap();
        assert!(res_a.koid.is_some());
        assert!(!res_a.used_index && res_a.fell_back);
        assert_eq!(
            k.memory_identity_shadow_meta(&alice, TEST_KEY_VER, TEST_KEY)
                .unwrap()
                .phase,
            IndexPhase::Dirty
        );
        assert_eq!(
            k.memory_identity_shadow_meta(&bob, TEST_KEY_VER, TEST_KEY)
                .unwrap()
                .phase,
            IndexPhase::Shadow
        );
    }

    #[test]
    fn p0_3c_erase_sync_rejects_corrupt_charged_bytes_and_skips_build_phase() {
        let (k, _store) = test_kernel();
        let alice = test_subject("tenant-a", "alice");
        k.append_memory_evidence(
            alice.clone(),
            "batch-erase",
            vec![
                sample_record("src-1", "evt-e1", "first"),
                sample_record("src-1", "evt-e2", "second"),
            ],
        )
        .unwrap();
        let meta = k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let ev_key = digest(&serde_json::json!([1, "src-1", "evt-e1"]));
        let koid = k
            .lookup_memory_identity_with_fallback(
                &alice,
                MemoryRecordClass::Evidence,
                &ev_key,
                TEST_KEY_VER,
                TEST_KEY,
            )
            .unwrap()
            .koid
            .unwrap();
        let ko = k.head_object(&koid).unwrap().unwrap();

        let scope = OwnerScope::from_subject(&alice).derive_persisted(TEST_KEY_VER, TEST_KEY);
        write_shadow_meta(
            k.repo.engine(),
            &scope,
            &ShadowIndexMeta {
                generation: meta.generation,
                revision: meta.revision + 1,
                phase: IndexPhase::Build,
                key_version: TEST_KEY_VER,
                verified_at_head: 0,
                dirty_reason: None,
            },
        )
        .unwrap();
        assert!(!k
            .sync_memory_identity_erase_for_test(&ko, TEST_KEY_VER, TEST_KEY)
            .unwrap());

        write_shadow_meta(k.repo.engine(), &scope, &meta).unwrap();
        let rev_key = encode_reverse_key(meta.generation, &koid);
        let mut rc =
            decode_reverse_value(&k.repo.engine().get(&rev_key).unwrap().unwrap()).unwrap();
        rc.charged_bytes += 1;
        let mut b = WriteBatch::default();
        b.puts.push((rev_key, encode_reverse_value(&rc)));
        k.repo.engine().write_batch(&b).unwrap();

        assert!(k
            .sync_memory_identity_erase_for_test(&ko, TEST_KEY_VER, TEST_KEY)
            .is_err());
        assert_eq!(
            k.memory_identity_shadow_meta(&alice, TEST_KEY_VER, TEST_KEY)
                .unwrap()
                .phase,
            IndexPhase::Dirty
        );
        assert_eq!(codec::encode_ko(&ko).len() as u64, rc.charged_bytes - 1);
    }

    #[test]
    fn p0_3c_generation_overflow_fails_closed() {
        let (k, _store) = test_kernel();
        let alice = test_subject("tenant-a", "alice");
        let mut batch = WriteBatch::default();
        batch
            .puts
            .push((encode_global_gen_hw_key(), encode_gen_hw_value(u64::MAX)));
        k.repo.engine().write_batch(&batch).unwrap();
        assert!(k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .is_err());
    }

    /// R9-04: Reverse-only orphan entries (evidence AND receipt) MUST be detected and mark Dirty.
    #[test]
    fn r9_04_reverse_only_orphan_evidence_and_receipt_detected() {
        for class in [MemoryRecordClass::Evidence, MemoryRecordClass::Receipt] {
            let (k, _store) = test_kernel();
            let alice = test_subject("tenant-a", "alice");
            k.append_memory_evidence(
                alice.clone(),
                "b-r904",
                vec![sample_record("src", "e1", "payload")],
            )
            .unwrap();
            let meta = k
                .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
                .unwrap();
            let scope = OwnerScope::from_subject(&alice).derive_persisted(TEST_KEY_VER, TEST_KEY);
            let orphan_koid = KOID::from_bytes([0xee; 16]);
            let orphan_rc = ReverseContribution {
                class,
                version: 1,
                charged_bytes: 128,
                digest: [0xaa; 32],
                scope,
                identity: "orphan-id".into(),
            };
            let mut batch = WriteBatch::default();
            batch.puts.push((
                encode_reverse_key(meta.generation, &orphan_koid),
                encode_reverse_value(&orphan_rc),
            ));
            k.repo.engine().write_batch(&batch).unwrap();

            let res = k
                .verify_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
                .unwrap();
            assert!(!res.is_clean(), "class {class:?} orphan must fail parity");
            assert!(res.marked_dirty);
            let report = match class {
                MemoryRecordClass::Evidence => &res.evidence,
                MemoryRecordClass::Receipt => &res.receipts,
            };
            assert!(
                report.orphan_identities > 0,
                "expected orphan_identities > 0 for {class:?}, got {report:?}"
            );
        }
    }

    /// R9-04: Wrong-scope reverse entry and malformed reverse key both fail verification.
    #[test]
    fn r9_04_reverse_wrong_scope_and_malformed_key_rejected() {
        // Case A: wrong scope.
        {
            let (k, _store) = test_kernel();
            let alice = test_subject("tenant-a", "alice");
            let bob = test_subject("tenant-b", "bob");
            k.append_memory_evidence(
                alice.clone(),
                "b-r904s",
                vec![sample_record("src", "e1", "payload")],
            )
            .unwrap();
            let meta = k
                .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
                .unwrap();
            let bob_scope = OwnerScope::from_subject(&bob).derive_persisted(TEST_KEY_VER, TEST_KEY);
            let foreign_koid = KOID::from_bytes([0xdd; 16]);
            let foreign_rc = ReverseContribution {
                class: MemoryRecordClass::Evidence,
                version: 1,
                charged_bytes: 64,
                digest: [0xbb; 32],
                scope: bob_scope,
                identity: "foreign-id".into(),
            };
            let mut batch = WriteBatch::default();
            batch.puts.push((
                encode_reverse_key(meta.generation, &foreign_koid),
                encode_reverse_value(&foreign_rc),
            ));
            k.repo.engine().write_batch(&batch).unwrap();
            assert!(k
                .verify_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
                .is_err());
        }

        // Case B: malformed reverse key length under the same generation prefix.
        {
            let (k, _store) = test_kernel();
            let alice = test_subject("tenant-a", "alice");
            k.append_memory_evidence(
                alice.clone(),
                "b-r904k",
                vec![sample_record("src", "e1", "payload")],
            )
            .unwrap();
            let meta = k
                .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
                .unwrap();
            let mut bad_key = Vec::new();
            bad_key.extend_from_slice(P_MEM_REVERSE);
            bad_key.push(IDENTITY_FORMAT_V1);
            bad_key.extend_from_slice(&meta.generation.to_be_bytes());
            bad_key.extend_from_slice(&[1, 2, 3]); // truncated KOID
            let mut batch = WriteBatch::default();
            batch.puts.push((bad_key, vec![]));
            k.repo.engine().write_batch(&batch).unwrap();
            assert!(k
                .verify_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
                .is_err());
        }
    }

    /// R9-05 / R10-01: Codec-error verification MUST observe KError::Codec before racing
    /// and cross the unified publication fence without dirtying a newer generation.
    #[test]
    fn r9_05_codec_error_verifier_cannot_dirty_new_generation() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (k, _store) = test_kernel();
        let k = Arc::new(k);
        let alice = test_subject("tenant-a", "alice");
        k.append_memory_evidence(
            alice.clone(),
            "b-r905",
            vec![sample_record("src", "e1", "payload")],
        )
        .unwrap();
        let gen1 = k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let ko = k
            .owned_memory(&alice, MEMORY_EVIDENCE_TYPE)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();

        // Corrupt an actual canonical KOID's reverse row in gen 1 so verify_inner errors.
        let mut batch = WriteBatch::default();
        batch.puts.push((
            encode_reverse_key(gen1.generation, &ko.koid),
            vec![0x00, 0x01],
        ));
        k.repo.engine().write_batch(&batch).unwrap();

        let saw_codec = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&saw_codec);
        let b1 = Arc::new(Barrier::new(2));
        let b2 = Arc::new(Barrier::new(2));
        let k_ver = k.clone();
        let a_ver = alice.clone();
        let b1_v = b1.clone();
        let b2_v = b2.clone();
        let t = std::thread::spawn(move || {
            k_ver.verify_memory_identity_shadow_with_hook(
                &a_ver,
                TEST_KEY_VER,
                TEST_KEY,
                |pending_err| {
                    observed.store(
                        matches!(pending_err, Some(KError::Codec(_))),
                        Ordering::SeqCst,
                    );
                    b1_v.wait();
                    b2_v.wait();
                },
            )
        });
        b1.wait();
        let gen2 = k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        assert!(gen2.generation > gen1.generation);
        b2.wait();

        let err = t.join().unwrap().unwrap_err();
        assert!(
            saw_codec.load(Ordering::SeqCst),
            "verifier must actually observe KError::Codec before racing"
        );
        assert!(matches!(err, KError::Retryable(_)), "got {err:?}");
        let meta_after = k
            .memory_identity_shadow_meta(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        assert_eq!(meta_after.generation, gen2.generation);
        assert_eq!(meta_after.revision, gen2.revision);
        assert_eq!(meta_after.phase, IndexPhase::Shadow);
    }

    /// R9-05 / R10-01: Codec-error verification observes KError::Codec and rejects a
    /// changed journal_head before marking Dirty.
    #[test]
    fn r9_05_codec_error_verifier_rejects_changed_journal_head() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (k, _store) = test_kernel();
        let k = Arc::new(k);
        let alice = test_subject("tenant-a", "alice");
        k.append_memory_evidence(
            alice.clone(),
            "b-r905j",
            vec![sample_record("src", "e1", "payload")],
        )
        .unwrap();
        let gen1 = k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let ko = k
            .owned_memory(&alice, MEMORY_EVIDENCE_TYPE)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();

        let mut batch = WriteBatch::default();
        batch.puts.push((
            encode_reverse_key(gen1.generation, &ko.koid),
            vec![0x00, 0x01],
        ));
        k.repo.engine().write_batch(&batch).unwrap();

        let saw_codec = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&saw_codec);
        let b1 = Arc::new(Barrier::new(2));
        let b2 = Arc::new(Barrier::new(2));
        let k_ver = k.clone();
        let a_ver = alice.clone();
        let b1_v = b1.clone();
        let b2_v = b2.clone();
        let t = std::thread::spawn(move || {
            k_ver.verify_memory_identity_shadow_with_hook(
                &a_ver,
                TEST_KEY_VER,
                TEST_KEY,
                |pending_err| {
                    observed.store(
                        matches!(pending_err, Some(KError::Codec(_))),
                        Ordering::SeqCst,
                    );
                    b1_v.wait();
                    b2_v.wait();
                },
            )
        });
        b1.wait();
        k.append_memory_evidence(
            alice.clone(),
            "b-r905j-2",
            vec![sample_record("src", "e2", "new write")],
        )
        .unwrap();
        b2.wait();

        let err = t.join().unwrap().unwrap_err();
        assert!(
            saw_codec.load(Ordering::SeqCst),
            "verifier must actually observe KError::Codec before racing"
        );
        assert!(matches!(err, KError::Retryable(_)), "got {err:?}");
        assert_eq!(
            k.memory_identity_shadow_meta(&alice, TEST_KEY_VER, TEST_KEY)
                .unwrap()
                .phase,
            IndexPhase::Shadow
        );
    }

    /// R10-01: Codec-error verifier racing with an external Dirty transition leaves the
    /// external Dirty generation, revision, phase, and reason completely intact.
    #[test]
    fn r10_01_codec_error_verifier_cannot_overwrite_external_dirty() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (k, _store) = test_kernel();
        let k = Arc::new(k);
        let alice = test_subject("tenant-a", "alice");
        k.append_memory_evidence(
            alice.clone(),
            "b-r1001",
            vec![sample_record("src", "e1", "payload")],
        )
        .unwrap();
        let gen1 = k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let ko = k
            .owned_memory(&alice, MEMORY_EVIDENCE_TYPE)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();

        let mut batch = WriteBatch::default();
        batch.puts.push((
            encode_reverse_key(gen1.generation, &ko.koid),
            vec![0x00, 0x01],
        ));
        k.repo.engine().write_batch(&batch).unwrap();

        let saw_codec = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&saw_codec);
        let b1 = Arc::new(Barrier::new(2));
        let b2 = Arc::new(Barrier::new(2));
        let k_ver = k.clone();
        let a_ver = alice.clone();
        let b1_v = b1.clone();
        let b2_v = b2.clone();
        let t = std::thread::spawn(move || {
            k_ver.verify_memory_identity_shadow_with_hook(
                &a_ver,
                TEST_KEY_VER,
                TEST_KEY,
                |pending_err| {
                    observed.store(
                        matches!(pending_err, Some(KError::Codec(_))),
                        Ordering::SeqCst,
                    );
                    b1_v.wait();
                    b2_v.wait();
                },
            )
        });
        b1.wait();
        let ext_dirty = k
            .mark_memory_identity_dirty(&alice, TEST_KEY_VER, TEST_KEY, "external dirty reason")
            .unwrap();
        b2.wait();

        let err = t.join().unwrap().unwrap_err();
        assert!(
            saw_codec.load(Ordering::SeqCst),
            "verifier must actually observe KError::Codec before racing"
        );
        assert!(matches!(err, KError::Retryable(_)), "got {err:?}");
        assert_eq!(
            k.memory_identity_shadow_meta(&alice, TEST_KEY_VER, TEST_KEY)
                .unwrap(),
            ext_dirty
        );
    }

    /// R9-06: Corrupt metadata causes build_memory_identity_shadow to fail and preserves
    /// the existing raw metadata bytes instead of silently resetting with unwrap_or_default().
    #[test]
    fn r9_06_shadow_build_rejects_corrupt_metadata_and_preserves_state() {
        let (k, _store) = test_kernel();
        let alice = test_subject("tenant-a", "alice");
        k.append_memory_evidence(
            alice.clone(),
            "b-r906",
            vec![sample_record("src", "e1", "payload")],
        )
        .unwrap();
        let scope = OwnerScope::from_subject(&alice).derive_persisted(TEST_KEY_VER, TEST_KEY);
        let corrupt = vec![0xde, 0xad, 0xbe, 0xef];
        let mut batch = WriteBatch::default();
        batch
            .puts
            .push((encode_shadow_meta_key(&scope), corrupt.clone()));
        k.repo.engine().write_batch(&batch).unwrap();

        assert!(k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .is_err());
        assert_eq!(
            k.repo
                .engine()
                .get(&encode_shadow_meta_key(&scope))
                .unwrap()
                .unwrap(),
            corrupt
        );
    }

    /// R9-07: Deleting an empty capacity row fails parity strictly (never silently synthesized).
    #[test]
    fn r9_07_absent_empty_capacity_row_fails_parity() {
        let (k, _store) = test_kernel();
        let alice = test_subject("tenant-a", "alice");
        let meta = k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let scope = OwnerScope::from_subject(&alice).derive_persisted(TEST_KEY_VER, TEST_KEY);
        let mut batch = WriteBatch::default();
        batch.dels.push(encode_capacity_key(
            meta.generation,
            &scope,
            MemoryRecordClass::Evidence,
        ));
        k.repo.engine().write_batch(&batch).unwrap();

        let res = k
            .verify_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        assert!(!res.capacity_ok);
        assert!(!res.is_clean());
        assert!(res.marked_dirty);
    }

    /// Test-only StorageEngine wrapper for R10-02 one-shot fault injection.
    struct ShadowFaultEngine {
        inner: MemoryEngine,
        fail_meta_read: std::sync::atomic::AtomicBool,
        fail_hw_read: std::sync::atomic::AtomicBool,
        fail_dirty_write: std::sync::atomic::AtomicBool,
    }

    impl ShadowFaultEngine {
        fn new() -> Self {
            Self {
                inner: MemoryEngine::new(),
                fail_meta_read: std::sync::atomic::AtomicBool::new(false),
                fail_hw_read: std::sync::atomic::AtomicBool::new(false),
                fail_dirty_write: std::sync::atomic::AtomicBool::new(false),
            }
        }
    }

    impl StorageEngine for ShadowFaultEngine {
        fn get(&self, key: &[u8]) -> KResult<Option<Vec<u8>>> {
            use std::sync::atomic::Ordering;
            if key.starts_with(P_MEM_META) && self.fail_meta_read.swap(false, Ordering::SeqCst) {
                return Err(KError::Retryable("injected metadata read failure".into()));
            }
            if key.starts_with(P_MEM_GEN_HW) && self.fail_hw_read.swap(false, Ordering::SeqCst) {
                return Err(KError::Retryable("injected high-water read failure".into()));
            }
            self.inner.get(key)
        }

        fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
            self.inner.scan(prefix)
        }

        fn scan_limit(&self, prefix: &[u8], limit: usize) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
            self.inner.scan_limit(prefix, limit)
        }

        fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
            use std::sync::atomic::Ordering;
            let writes_dirty = batch.puts.iter().any(|(key, value)| {
                key.starts_with(P_MEM_META)
                    && matches!(decode_shadow_meta_value(value), Ok(m) if m.phase == IndexPhase::Dirty)
            });
            if writes_dirty && self.fail_dirty_write.swap(false, Ordering::SeqCst) {
                return Err(KError::Retryable(
                    "injected dirty publication failure".into(),
                ));
            }
            self.inner.write_batch(batch)
        }
    }

    /// R10-02: Metadata read failure propagates and preserves existing metadata & high-water.
    #[test]
    fn r10_02_shadow_build_propagates_metadata_read_failure() {
        use std::sync::atomic::Ordering;
        let store = Arc::new(ShadowFaultEngine::new());
        let k = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 9).unwrap();
        let alice = test_subject("tenant-a", "alice");
        let original = k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let hw_key = encode_global_gen_hw_key();
        let hw_before = store.get(&hw_key).unwrap();

        store.fail_meta_read.store(true, Ordering::SeqCst);
        let result = k.build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY);
        assert!(matches!(
            result,
            Err(KError::Retryable(ref msg)) if msg == "injected metadata read failure"
        ));
        assert_eq!(
            k.memory_identity_shadow_meta(&alice, TEST_KEY_VER, TEST_KEY)
                .unwrap(),
            original
        );
        assert_eq!(store.get(&hw_key).unwrap(), hw_before);
    }

    /// R10-02: High-water read failure propagates and preserves existing metadata & high-water.
    #[test]
    fn r10_02_shadow_build_propagates_high_water_read_failure() {
        use std::sync::atomic::Ordering;
        let store = Arc::new(ShadowFaultEngine::new());
        let k = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 9).unwrap();
        let alice = test_subject("tenant-a", "alice");
        let original = k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let hw_key = encode_global_gen_hw_key();
        let hw_before = store.get(&hw_key).unwrap();

        store.fail_hw_read.store(true, Ordering::SeqCst);
        let result = k.build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY);
        assert!(matches!(
            result,
            Err(KError::Retryable(ref msg)) if msg == "injected high-water read failure"
        ));
        assert_eq!(
            k.memory_identity_shadow_meta(&alice, TEST_KEY_VER, TEST_KEY)
                .unwrap(),
            original
        );
        assert_eq!(store.get(&hw_key).unwrap(), hw_before);
    }

    /// R10-02: Dirty publication storage failure propagates, preserves metadata & capacity
    /// records, and a subsequent verification persists Dirty once the fault clears.
    #[test]
    fn r10_02_dirty_publication_storage_failure_is_propagated() {
        use std::sync::atomic::Ordering;
        let store = Arc::new(ShadowFaultEngine::new());
        let k = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 9).unwrap();
        let alice = test_subject("tenant-a", "alice");
        k.append_memory_evidence(
            alice.clone(),
            "b-r1002",
            vec![sample_record("src", "e1", "payload")],
        )
        .unwrap();
        let meta_before = k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let scope = OwnerScope::from_subject(&alice).derive_persisted(TEST_KEY_VER, TEST_KEY);
        let ev_cap_key =
            encode_capacity_key(meta_before.generation, &scope, MemoryRecordClass::Evidence);
        let rc_cap_key =
            encode_capacity_key(meta_before.generation, &scope, MemoryRecordClass::Receipt);
        let ev_cap_before = store.get(&ev_cap_key).unwrap();
        let rc_cap_before = store.get(&rc_cap_key).unwrap();

        // Corrupt an actual canonical KOID's reverse row.
        let ko = k
            .owned_memory(&alice, MEMORY_EVIDENCE_TYPE)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let mut batch = WriteBatch::default();
        batch.puts.push((
            encode_reverse_key(meta_before.generation, &ko.koid),
            vec![0x01, 0x02],
        ));
        store.write_batch(&batch).unwrap();

        store.fail_dirty_write.store(true, Ordering::SeqCst);
        let result = k.verify_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY);
        assert!(matches!(
            result,
            Err(KError::Retryable(ref msg)) if msg == "injected dirty publication failure"
        ));
        assert_eq!(
            k.memory_identity_shadow_meta(&alice, TEST_KEY_VER, TEST_KEY)
                .unwrap(),
            meta_before
        );
        assert_eq!(store.get(&ev_cap_key).unwrap(), ev_cap_before);
        assert_eq!(store.get(&rc_cap_key).unwrap(), rc_cap_before);

        // Once the injected failure clears, subsequent verify persists Dirty.
        assert!(k
            .verify_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .is_err());
        assert_eq!(
            k.memory_identity_shadow_meta(&alice, TEST_KEY_VER, TEST_KEY)
                .unwrap()
                .phase,
            IndexPhase::Dirty
        );
    }

    /// R10-04: Checked canonical inventory insertion rejects duplicate identities.
    #[test]
    fn r10_04_duplicate_canonical_identity_rejected() {
        let mut inv = HashMap::new();
        let c1 = super::super::identity::IdentityContribution {
            koid: KOID::from_bytes([1; 16]),
            version: 1,
            digest: [0x11; 32],
            charged_bytes: 100,
            has_reverse: true,
        };
        let c2 = super::super::identity::IdentityContribution {
            koid: KOID::from_bytes([2; 16]),
            version: 1,
            digest: [0x22; 32],
            charged_bytes: 100,
            has_reverse: true,
        };
        assert!(insert_canonical_contribution(&mut inv, "dup-id".into(), c1).is_ok());
        assert!(matches!(
            insert_canonical_contribution(&mut inv, "dup-id".into(), c2),
            Err(KError::Codec(_))
        ));
    }

    fn p0_3g_cfg() -> super::super::activation::MemoryScopeKeyConfig {
        let key: [u8; 32] = TEST_KEY.try_into().unwrap();
        super::super::activation::MemoryScopeKeyConfig::new(TEST_KEY_VER, key).unwrap()
    }

    fn p0_3g_subject(name: &str) -> Subject {
        let mut s = Subject::new(name);
        s.roles = vec!["agent".into()];
        s.tenant = Some(format!("tenant-{name}"));
        s
    }

    fn p0_3g_rec(source: &str, event_id: &str, content: &str) -> MemoryEvidenceRecord {
        MemoryEvidenceRecord {
            source_id: source.into(),
            event_id: Some(event_id.into()),
            content: content.into(),
            modality: "text".into(),
            observed_at_ms: Some(1_000),
            evidence: vec![Evidence::new(source, EvidenceMethod::HumanProvided)],
            ..Default::default()
        }
    }

    #[test]
    fn p0_3g_unrelated_owner_commits_during_unlocked_scan() {
        let store = Arc::new(MemoryEngine::new());
        let k = Kernel::open(store, Arc::new(ManualClock::new(10_000)), 7)
            .unwrap()
            .with_memory_scope_key(p0_3g_cfg());
        let alice = p0_3g_subject("alice");
        let bob = p0_3g_subject("bob");
        k.append_memory_evidence(
            alice.clone(),
            "a-seed",
            vec![p0_3g_rec("s1", "a1", "alpha")],
        )
        .unwrap();

        let k_bob = k.clone_handle();
        let bob_committed = std::sync::atomic::AtomicBool::new(false);
        let flag = &bob_committed;
        // Runs synchronously INSIDE Phase 2 after drop(_pipe); would deadlock if self.pipe were held.
        let (built, _lock_us) = k
            .build_memory_identity_shadow_inner(
                &alice,
                TEST_KEY_VER,
                TEST_KEY,
                || {
                    k_bob
                        .append_memory_evidence(
                            bob.clone(),
                            "b-mid",
                            vec![p0_3g_rec("sb", "b1", "beta")],
                        )
                        .unwrap();
                    flag.store(true, Ordering::SeqCst);
                },
                || {},
            )
            .expect("unrelated owner write during unlocked scan must not block or abort Alice");
        assert!(bob_committed.load(Ordering::SeqCst));
        assert_eq!(built.phase, IndexPhase::Shadow);
        let ver = k
            .verify_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        assert!(ver.is_clean());
        assert_eq!(ver.evidence.canonical_count, 1);
    }

    #[test]
    fn p0_3g_same_owner_mutation_during_unlocked_scan_prevents_stale_publish() {
        let store = Arc::new(MemoryEngine::new());
        let k = Kernel::open(store, Arc::new(ManualClock::new(10_000)), 7)
            .unwrap()
            .with_memory_scope_key(p0_3g_cfg());
        let alice = p0_3g_subject("alice");
        k.append_memory_evidence(
            alice.clone(),
            "a-seed",
            vec![p0_3g_rec("s1", "a1", "alpha")],
        )
        .unwrap();

        let k_mid = k.clone_handle();
        let a_mid = alice.clone();
        let err = k
            .build_memory_identity_shadow_inner(
                &alice,
                TEST_KEY_VER,
                TEST_KEY,
                || {
                    k_mid
                        .append_memory_evidence(a_mid, "a-mid", vec![p0_3g_rec("s1", "a2", "beta")])
                        .unwrap();
                },
                || {},
            )
            .unwrap_err();
        assert!(
            matches!(err, KError::Retryable(_)),
            "same-owner mutation during unlocked scan must reject stale publish, got: {err:?}"
        );
        let meta = k
            .memory_identity_shadow_meta(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        assert_eq!(meta.phase, IndexPhase::Dirty);
        assert_eq!(meta.verified_at_head, 0);
    }

    #[test]
    fn p0_3g_intervening_erase_during_unlocked_scan_cannot_resurrect_identity() {
        let store = Arc::new(MemoryEngine::new());
        let k = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 7)
            .unwrap()
            .with_memory_scope_key(p0_3g_cfg());
        let alice = p0_3g_subject("alice");
        k.append_memory_evidence(
            alice.clone(),
            "a-seed",
            vec![
                p0_3g_rec("s1", "keep", "keep"),
                p0_3g_rec("s1", "victim", "erase"),
            ],
        )
        .unwrap();
        let victim_koid = k
            .owned_memory(&alice, MEMORY_EVIDENCE_TYPE)
            .unwrap()
            .remove(0)
            .koid;

        let k_mid = k.clone_handle();
        let a_mid = alice.clone();
        // Run the erase in `before_reacquire` (AFTER the derived WriteBatch containing
        // the victim has already been constructed) to prove publication never resurrects it.
        let err = k
            .build_memory_identity_shadow_inner(
                &alice,
                TEST_KEY_VER,
                TEST_KEY,
                || {},
                || {
                    k_mid
                        .forget(&a_mid, &victim_koid, ForgetMode::Erase, None, None)
                        .unwrap();
                },
            )
            .unwrap_err();
        assert!(
            matches!(err, KError::Retryable(_)),
            "intervening erase after batch staging must abort stale publish, got: {err:?}"
        );
        assert!(matches!(
            k.get(alice.clone(), &victim_koid),
            Err(KError::NotFound(_))
        ));
        let meta = k
            .memory_identity_shadow_meta(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        assert_eq!(meta.phase, IndexPhase::Dirty);
        // No reverse entry for victim may exist in the aborted generation.
        assert!(store
            .scan(b"mr/")
            .unwrap()
            .iter()
            .all(|(key, _)| !key.ends_with(victim_koid.as_bytes())));
    }

    #[test]
    fn p0_3g_superseded_build_cannot_overwrite_newer_generation() {
        let store = Arc::new(MemoryEngine::new());
        let k = Kernel::open(store, Arc::new(ManualClock::new(10_000)), 7)
            .unwrap()
            .with_memory_scope_key(p0_3g_cfg());
        let alice = p0_3g_subject("alice");
        k.append_memory_evidence(
            alice.clone(),
            "a-seed",
            vec![p0_3g_rec("s1", "a1", "alpha")],
        )
        .unwrap();

        let k_mid = k.clone_handle();
        let a_mid = alice.clone();
        let newer_meta = std::sync::Mutex::new(None);
        let err = k
            .build_memory_identity_shadow_inner(
                &alice,
                TEST_KEY_VER,
                TEST_KEY,
                || {
                    let g2 = k_mid
                        .build_memory_identity_shadow(&a_mid, TEST_KEY_VER, TEST_KEY)
                        .unwrap();
                    *newer_meta.lock().unwrap() = Some(g2);
                },
                || {},
            )
            .unwrap_err();
        assert!(
            matches!(err, KError::Retryable(_)),
            "superseded build must reject overwriting newer generation, got: {err:?}"
        );
        let g2 = newer_meta.lock().unwrap().clone().unwrap();
        let current = k
            .memory_identity_shadow_meta(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        assert_eq!(current.generation, g2.generation);
        assert_eq!(current.revision, g2.revision);
        assert_eq!(current.phase, IndexPhase::Shadow);
    }

    fn assert_binding_change_rejected(k2_ver: u32, k2_bytes: [u8; 32]) {
        let store = Arc::new(MemoryEngine::new());
        // Start with an UNBOUND store (no mbd/ binding yet).
        let k_un = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 7).unwrap();
        let alice = p0_3g_subject("alice");
        k_un.append_memory_evidence(
            alice.clone(),
            "a-seed",
            vec![p0_3g_rec("s1", "a1", "alpha")],
        )
        .unwrap();
        let victim_koid = k_un
            .owned_memory(&alice, MEMORY_EVIDENCE_TYPE)
            .unwrap()
            .remove(0)
            .koid;

        let k1 = k_un.clone_handle().with_memory_scope_key(p0_3g_cfg());
        let k2_scope = OwnerScope::from_subject(&alice).derive_persisted(k2_ver, &k2_bytes);
        let k1_meta = std::sync::Mutex::new(None);
        let err = k_un
            .build_memory_identity_shadow_inner(
                &alice,
                k2_ver,
                &k2_bytes,
                || {
                    // During the unlocked K2 build, configured K1 establishes mbd/ = K1.
                    let m1 = k1
                        .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
                        .unwrap();
                    *k1_meta.lock().unwrap() = Some(m1);
                },
                || {},
            )
            .unwrap_err();
        assert!(
            matches!(&err, KError::Retryable(s) if s == "store binding changed during shadow build"),
            "expected binding-change Retryable, got: {err:?}"
        );

        let k2_meta = read_shadow_meta(store.as_ref(), &k2_scope).unwrap();
        assert_eq!(k2_meta.phase, IndexPhase::Dirty);
        let m1 = k1_meta.lock().unwrap().clone().unwrap();
        // No incompatible K2 generation reverse or forward entries may be published.
        assert!(store.scan(b"mr/").unwrap().iter().all(|(key, _)| {
            let gen = u64::from_be_bytes(key[4..12].try_into().unwrap());
            gen == m1.generation
        }));
        assert!(store.scan(b"me/").unwrap().iter().all(|(key, _)| {
            let gen = u64::from_be_bytes(key[4..12].try_into().unwrap());
            gen == m1.generation
        }));

        // K1 remains completely operational and erasing Alice leaves zero orphaned identities.
        let ver = k1
            .verify_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        assert!(ver.is_clean());
        k1.promote_memory_identity_index(&alice, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();
        k1.forget(&alice, &victim_koid, ForgetMode::Erase, None, None)
            .unwrap();
        assert!(store
            .scan(b"mr/")
            .unwrap()
            .iter()
            .all(|(key, _)| !key.ends_with(victim_koid.as_bytes())));
        assert!(store.scan(b"me/").unwrap().is_empty());
    }

    #[test]
    fn p0_3g_store_binding_change_different_key_version_rejected() {
        assert_binding_change_rejected(TEST_KEY_VER + 1, [0x88; 32]);
    }

    #[test]
    fn p0_3g_store_binding_change_same_version_different_key_rejected() {
        assert_binding_change_rejected(TEST_KEY_VER, [0x77; 32]);
    }
}
