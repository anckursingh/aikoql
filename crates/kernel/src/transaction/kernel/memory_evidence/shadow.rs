//! P0·3C — Owner-scoped memory identity shadow index, backfill, parity verification,
//! erasure sync, and canonical fallback.
//!
//! Builds on the merged PR #120 foundation (`identity.rs`, `identity_ops.rs`) without
//! altering live canonical object records or audit chains:
//! - Persists lifecycle metadata **per opaque `PersistedOwnerScope`** under `mm/`
//!   (`ShadowIndexMeta`) and an independent monotonic generation high-water counter
//!   under `mg/`. Deleting or resetting `mm/` can never reuse an earlier generation or
//!   overwrite a live generation's `mc/` capacity row with zero.
//! - Serializes `build_memory_identity_shadow`, `sync_memory_identity_erase`, and
//!   `mark_memory_identity_dirty` under the kernel commit lock (`self.pipe`), eliminating
//!   TOCTOU races between scan, head check, and batch write.
//! - Verifies parity via targeted per-owner point lookups on `mr/` (never scans all
//!   tenants' reverse rows), so one owner's corrupt `mr/` entry cannot abort or slow
//!   another owner's verification. Note: global orphan-`mr/` detection across owners
//!   requires scoping `mr/` by `PersistedOwnerScope` in a future key-layout revision.
//! - Derives every `ReverseContribution` from canonical stored `KnowledgeObject`s via
//!   [`canonical_contribution_for_ko`].
//! - Authorizes shadow fast-path reads against **both** freshly loaded persisted ACLs
//!   (`AuthManager::load(&self.repo)`) and the cached `self.auth` snapshot. ACL denial
//!   returns `Err` immediately without marking the shadow index `Dirty`.
//! - Fails closed on missing/corrupt `mm/` or derived rows by falling back to the
//!   canonical `owned_memory` scan.
//!
//! **Maturity:** Library/kernel API verified on real `Kernel` instances with cold
//! reopen and fault-injection tests; live wiring into `append_memory_evidence` and
//! `forget` belongs to the next activation PR.

use super::identity::{
    decode_capacity_value, decode_identity_key, encode_capacity_key, encode_capacity_value,
    encode_identity_key, encode_reverse_key, IndexPhase, MemoryRecordClass, OwnerCapacity,
    OwnerScope, ParityReport, PersistedOwnerScope, IDENTITY_FORMAT_V1,
};
use super::identity_ops::{
    compare_owner_inventory_with_reverse, decode_forward_value, decode_reverse_value,
    identity_prefix_for, DeleteExpectation, IdentityMutationContext, ReverseContribution,
};
use super::*;
use crate::storage::store::{StorageEngine, WriteBatch};
use std::collections::{BTreeSet, HashMap};

pub const P_MEM_META: &[u8] = b"mm/";
pub const P_MEM_GEN_HW: &[u8] = b"mg/";
const MAX_DIRTY_REASON_BYTES: usize = 512;

/// Persisted lifecycle state for an owner's derived memory identity index (`mm/`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShadowIndexMeta {
    pub generation: u64,
    pub phase: IndexPhase,
    pub key_version: u32,
    pub verified_at_head: u64,
    pub dirty_reason: Option<String>,
}

impl Default for ShadowIndexMeta {
    fn default() -> Self {
        Self {
            generation: 0,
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
    pub evidence: ParityReport,
    pub receipts: ParityReport,
    pub capacity_ok: bool,
    pub marked_dirty: bool,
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
fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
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

/// Encode the owner-scoped monotonic generation high-water key:
/// `mg/ | fmt | key_version BE32 | owner_token(32)`.
pub fn encode_shadow_gen_hw_key(scope: &PersistedOwnerScope) -> Vec<u8> {
    let mut out = Vec::with_capacity(P_MEM_GEN_HW.len() + 1 + 4 + 32);
    out.extend_from_slice(P_MEM_GEN_HW);
    out.push(IDENTITY_FORMAT_V1);
    out.extend_from_slice(&scope.key_version.to_be_bytes());
    out.extend_from_slice(&scope.owner_token);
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
    let mut out = Vec::with_capacity(1 + 8 + 1 + 4 + 8 + 1 + 4 + reason_bytes.len());
    out.push(IDENTITY_FORMAT_V1);
    out.extend_from_slice(&meta.generation.to_be_bytes());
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
    let min_len = 1 + 8 + 1 + 4 + 8 + 1;
    if raw.len() < min_len {
        return Err(KError::Codec("truncated shadow index metadata".into()));
    }
    if raw[0] != IDENTITY_FORMAT_V1 {
        return Err(KError::Codec(format!(
            "unsupported shadow index metadata version {}",
            raw[0]
        )));
    }
    let generation = u64::from_be_bytes(raw[1..9].try_into().unwrap());
    let phase = phase_from_byte(raw[9])?;
    if generation == 0 && !matches!(phase, IndexPhase::Off | IndexPhase::Dirty) {
        return Err(KError::Codec(
            "shadow metadata with generation 0 must be Off or Dirty".into(),
        ));
    }
    let key_version = u32::from_be_bytes(raw[10..14].try_into().unwrap());
    let verified_at_head = u64::from_be_bytes(raw[14..22].try_into().unwrap());
    let has_reason = raw[22];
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
            let rlen = u32::from_be_bytes(raw[23..27].try_into().unwrap()) as usize;
            if rlen == 0 || rlen > MAX_DIRTY_REASON_BYTES || raw.len() != min_len + 4 + rlen {
                return Err(KError::Codec(
                    "invalid dirty_reason length or trailing bytes in shadow index metadata".into(),
                ));
            }
            let s = std::str::from_utf8(&raw[27..])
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
        phase,
        key_version,
        verified_at_head,
        dirty_reason,
    })
}

fn decode_hex_32(hex: &str) -> KResult<[u8; 32]> {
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

/// Derive the canonical `ReverseContribution` directly from a stored `KnowledgeObject`.
/// Never trusts caller-supplied identities, digests, byte sizes, or owner scopes.
pub fn canonical_contribution_for_ko(
    ko: &KnowledgeObject,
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
    let charged_bytes = codec::encode_ko(ko).len() as u64;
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

fn scope_prefix(prefix: &[u8], generation: u64, scope: &PersistedOwnerScope) -> Vec<u8> {
    let mut out = Vec::with_capacity(prefix.len() + 1 + 8 + 4 + 32);
    out.extend_from_slice(prefix);
    out.push(IDENTITY_FORMAT_V1);
    out.extend_from_slice(&generation.to_be_bytes());
    out.extend_from_slice(&scope.key_version.to_be_bytes());
    out.extend_from_slice(&scope.owner_token);
    out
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

fn read_shadow_meta(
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

fn read_gen_hw(engine: &dyn StorageEngine, scope: &PersistedOwnerScope) -> KResult<u64> {
    match engine.get(&encode_shadow_gen_hw_key(scope))? {
        Some(raw) => decode_gen_hw_value(&raw),
        None => Ok(0),
    }
}

fn index_contributions_for_class(
    engine: &dyn StorageEngine,
    generation: u64,
    scope: &PersistedOwnerScope,
    class: MemoryRecordClass,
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
        let rev_key = encode_reverse_key(generation, &fwd.koid);
        let (charged_bytes, has_reverse) = match engine.get(&rev_key)? {
            Some(rv) => (decode_reverse_value(&rv)?.charged_bytes, true),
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

/// Point-read reverse entries strictly for KOIDs referenced by this owner's canonical
/// and forward sets. Never scans other tenants' or owners' `mr/` rows.
fn reverse_entries_for_koids(
    engine: &dyn StorageEngine,
    generation: u64,
    koids: &BTreeSet<KOID>,
) -> KResult<HashMap<KOID, ReverseContribution>> {
    let mut out = HashMap::new();
    for koid in koids {
        let key = encode_reverse_key(generation, koid);
        if let Some(raw) = engine.get(&key)? {
            let rc = decode_reverse_value(&raw)?;
            out.insert(*koid, rc);
        }
    }
    Ok(out)
}

fn verify_capacity_row(
    engine: &dyn StorageEngine,
    generation: u64,
    scope: &PersistedOwnerScope,
    class: MemoryRecordClass,
    expected_count: u64,
    expected_bytes: u64,
) -> KResult<bool> {
    let key = encode_capacity_key(generation, scope, class);
    let Some(raw) = engine.get(&key)? else {
        return Ok(expected_count == 0 && expected_bytes == 0);
    };
    let cap = decode_capacity_value(&raw)?;
    Ok(cap.verified && cap.count == expected_count && cap.encoded_bytes == expected_bytes)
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
    /// (fail-closed) under the kernel commit lock so every subsequent lookup for that
    /// owner falls back to canonical scanning without affecting any other owner.
    pub fn mark_memory_identity_dirty(
        &self,
        subject: &Subject,
        key_version: u32,
        domain_key: &[u8],
        reason: &str,
    ) -> KResult<ShadowIndexMeta> {
        let _pipe = self.pipe.lock().unwrap();
        let scope = OwnerScope::from_subject(subject).derive_persisted(key_version, domain_key);
        self.mark_scope_dirty_locked(&scope, reason)
    }

    fn mark_scope_dirty_locked(
        &self,
        scope: &PersistedOwnerScope,
        reason: &str,
    ) -> KResult<ShadowIndexMeta> {
        let engine = self.repo.engine();
        let mut meta = match read_shadow_meta(engine, scope) {
            Ok(m) => m,
            Err(_) => ShadowIndexMeta {
                generation: read_gen_hw(engine, scope).unwrap_or(0),
                phase: IndexPhase::Dirty,
                key_version: scope.key_version,
                verified_at_head: 0,
                dirty_reason: None,
            },
        };
        let safe_reason = truncate_utf8_bytes(reason, MAX_DIRTY_REASON_BYTES);
        meta.phase = IndexPhase::Dirty;
        meta.key_version = scope.key_version;
        meta.dirty_reason = if safe_reason.is_empty() {
            Some("shadow index marked dirty".into())
        } else {
            Some(safe_reason)
        };
        write_shadow_meta(engine, scope, &meta)?;
        Ok(meta)
    }

    /// Build a fresh monotonically-numbered shadow generation for `subject`'s canonical
    /// memory evidence and batch receipts via [`IdentityMutationContext`].
    ///
    /// Serialized under `self.pipe`. Allocates `next_gen` from the independent `mg/`
    /// high-water counter (never reuses a generation even if `mm/` was reset/deleted).
    /// Transitions that owner's `mm/` row through `Build` -> `Shadow` (or `Dirty` on
    /// error). Never modifies canonical `KnowledgeObject` records or audit chains.
    pub fn build_memory_identity_shadow(
        &self,
        subject: &Subject,
        key_version: u32,
        domain_key: &[u8],
    ) -> KResult<ShadowIndexMeta> {
        let _pipe = self.pipe.lock().unwrap();
        let engine = self.repo.engine();
        let scope = OwnerScope::from_subject(subject).derive_persisted(key_version, domain_key);
        let prev_meta_gen = read_shadow_meta(engine, &scope)
            .map(|m| m.generation)
            .unwrap_or(0);
        let prev_hw = read_gen_hw(engine, &scope)?;
        let next_gen = prev_meta_gen
            .max(prev_hw)
            .checked_add(1)
            .ok_or_else(|| invalid("shadow index generation overflow"))?;
        let head = self.journal_head()?;

        // Refuse to overwrite a pre-existing capacity row at next_gen (defense in depth).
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

        // Persist the new monotonic high-water mark and Build phase together.
        let mut init = WriteBatch::default();
        init.puts.push((
            encode_shadow_gen_hw_key(&scope),
            encode_gen_hw_value(next_gen),
        ));
        init.puts.push((
            encode_shadow_meta_key(&scope),
            encode_shadow_meta_value(&ShadowIndexMeta {
                generation: next_gen,
                phase: IndexPhase::Build,
                key_version,
                verified_at_head: 0,
                dirty_reason: None,
            })?,
        ));
        engine.write_batch(&init)?;

        let build_result: KResult<WriteBatch> = (|| {
            let mut ctx = IdentityMutationContext::new(next_gen);
            for ty in [MEMORY_EVIDENCE_TYPE, MEMORY_BATCH_TYPE] {
                for ko in self.owned_memory(subject, ty)? {
                    let rc = canonical_contribution_for_ko(&ko, key_version, domain_key)?;
                    ctx.put(engine, &ko.koid, rc)?;
                }
            }
            let mut batch = WriteBatch::default();
            ctx.finalize(&mut batch);

            // Mark verified on every touched capacity row emitted in this clean build.
            for class in [MemoryRecordClass::Evidence, MemoryRecordClass::Receipt] {
                let cap_key = encode_capacity_key(next_gen, &scope, class);
                if let Some((_, val)) = batch.puts.iter_mut().find(|(k, _)| *k == cap_key) {
                    let mut cap = decode_capacity_value(val)?;
                    cap.verified = true;
                    *val = encode_capacity_value(&cap);
                } else {
                    let empty = OwnerCapacity {
                        count: 0,
                        encoded_bytes: 0,
                        revision: 0,
                        verified: true,
                    };
                    batch.puts.push((cap_key, encode_capacity_value(&empty)));
                }
            }

            let meta = ShadowIndexMeta {
                generation: next_gen,
                phase: IndexPhase::Shadow,
                key_version,
                verified_at_head: head.0,
                dirty_reason: None,
            };
            batch.puts.push((
                encode_shadow_meta_key(&scope),
                encode_shadow_meta_value(&meta)?,
            ));
            Ok(batch)
        })();

        match build_result {
            Ok(batch) => {
                if self.journal_head()? != head {
                    let _ = self
                        .mark_scope_dirty_locked(&scope, "concurrent write during shadow build");
                    return Err(KError::Retryable(
                        "journal head changed during memory shadow build".into(),
                    ));
                }
                engine.write_batch(&batch)?;
                read_shadow_meta(engine, &scope)
            }
            Err(err) => {
                let _ = self.mark_scope_dirty_locked(&scope, &err.to_string());
                Err(err)
            }
        }
    }

    /// Run differential parity verification between canonical `owned_memory` and derived
    /// `me/`/`mb/`/`mr/`/`mc/` rows for `subject` using per-owner point reads on `mr/`.
    ///
    /// Returns `KError::Retryable` if `journal_head()` changes during verification instead
    /// of falsely marking a healthy shadow `Dirty`. Marks only `subject`'s `mm/` row
    /// `Dirty` on real mismatch or codec corruption.
    pub fn verify_memory_identity_shadow(
        &self,
        subject: &Subject,
        key_version: u32,
        domain_key: &[u8],
    ) -> KResult<ShadowParityOutcome> {
        let engine = self.repo.engine();
        let scope = OwnerScope::from_subject(subject).derive_persisted(key_version, domain_key);
        let head_before = self.journal_head()?;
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

        let verify_inner: KResult<ShadowParityOutcome> = (|| {
            let mut canonical_ev = HashMap::new();
            let mut ev_koids = BTreeSet::new();
            for ko in self.owned_memory(subject, MEMORY_EVIDENCE_TYPE)? {
                let rc = canonical_contribution_for_ko(&ko, key_version, domain_key)?;
                ev_koids.insert(ko.koid);
                canonical_ev.insert(
                    rc.identity,
                    super::identity::IdentityContribution {
                        koid: ko.koid,
                        version: rc.version,
                        digest: rc.digest,
                        charged_bytes: rc.charged_bytes,
                        has_reverse: true,
                    },
                );
            }
            let mut canonical_rc = HashMap::new();
            let mut rc_koids = BTreeSet::new();
            for ko in self.owned_memory(subject, MEMORY_BATCH_TYPE)? {
                let rc = canonical_contribution_for_ko(&ko, key_version, domain_key)?;
                rc_koids.insert(ko.koid);
                canonical_rc.insert(
                    rc.identity,
                    super::identity::IdentityContribution {
                        koid: ko.koid,
                        version: rc.version,
                        digest: rc.digest,
                        charged_bytes: rc.charged_bytes,
                        has_reverse: true,
                    },
                );
            }

            let indexed_ev = index_contributions_for_class(
                engine,
                meta.generation,
                &scope,
                MemoryRecordClass::Evidence,
            )?;
            for ic in indexed_ev.values() {
                ev_koids.insert(ic.koid);
            }
            let reverse_ev = reverse_entries_for_koids(engine, meta.generation, &ev_koids)?;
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
            )?;
            for ic in indexed_rc.values() {
                rc_koids.insert(ic.koid);
            }
            let reverse_rc = reverse_entries_for_koids(engine, meta.generation, &rc_koids)?;
            let rc_report = compare_owner_inventory_with_reverse(
                &scope,
                MemoryRecordClass::Receipt,
                &canonical_rc,
                &indexed_rc,
                &reverse_rc,
            )?;

            let cap_ev_ok = verify_capacity_row(
                engine,
                meta.generation,
                &scope,
                MemoryRecordClass::Evidence,
                ev_report.canonical_count,
                ev_report.canonical_bytes,
            )?;
            let cap_rc_ok = verify_capacity_row(
                engine,
                meta.generation,
                &scope,
                MemoryRecordClass::Receipt,
                rc_report.canonical_count,
                rc_report.canonical_bytes,
            )?;
            let capacity_ok = cap_ev_ok && cap_rc_ok;

            Ok(ShadowParityOutcome {
                generation: meta.generation,
                evidence: ev_report,
                receipts: rc_report,
                capacity_ok,
                marked_dirty: false,
            })
        })();

        let mut outcome = match verify_inner {
            Ok(o) => o,
            Err(err @ KError::Codec(_)) => {
                let _pipe = self.pipe.lock().unwrap();
                let _ = self.mark_scope_dirty_locked(&scope, &err.to_string());
                return Err(err);
            }
            Err(err) => return Err(err),
        };

        if self.journal_head()? != head_before {
            return Err(KError::Retryable(
                "journal head changed during shadow parity verification".into(),
            ));
        }

        let _pipe = self.pipe.lock().unwrap();
        let clean =
            outcome.evidence.is_clean() && outcome.receipts.is_clean() && outcome.capacity_ok;
        if !clean {
            self.mark_scope_dirty_locked(&scope, "shadow parity mismatch")?;
            outcome.marked_dirty = true;
        } else {
            let mut updated = meta;
            updated.verified_at_head = head_before.0;
            write_shadow_meta(engine, &scope, &updated)?;
        }

        Ok(outcome)
    }

    /// Look up a memory identity (`Evidence` or `Receipt`) using the owner's shadow
    /// forward index when healthy, always verifying the canonical head object and both
    /// fresh persisted ACLs and cached ACLs.
    ///
    /// ACL denial returns `Err` immediately without marking the shadow index `Dirty`.
    /// Corrupt `mm/` or derived rows fall back cleanly to the canonical `owned_memory` scan.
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
        let meta = match read_shadow_meta(engine, &scope) {
            Ok(m) => m,
            Err(_) => {
                // Corrupt mm/ row: fail open to canonical scan (never serve corrupt index state).
                let found = self.canonical_identity_lookup(subject, class, identity)?;
                return Ok(IdentityLookupResult {
                    koid: found,
                    used_index: false,
                    fell_back: true,
                });
            }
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
                                        // Check fresh persisted ACL AND cached ACL.
                                        // ACL denial returns Err without marking mm/ Dirty.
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
                            "forward index disagreed with canonical head",
                        );
                    }
                    Err(_) => {
                        let _pipe = self.pipe.lock().unwrap();
                        let _ = self.mark_scope_dirty_locked(&scope, "corrupt forward index value");
                    }
                },
                None => {
                    if meta.phase == IndexPhase::Shadow {
                        // In shadow mode, double-check canonical absence so a missing
                        // forward entry can never hide a live record.
                        let found = self.canonical_identity_lookup(subject, class, identity)?;
                        if found.is_some() {
                            let _pipe = self.pipe.lock().unwrap();
                            let _ = self.mark_scope_dirty_locked(
                                &scope,
                                "forward index missing live canonical identity",
                            );
                            return Ok(IdentityLookupResult {
                                koid: found,
                                used_index: false,
                                fell_back: true,
                            });
                        }
                    }
                    return Ok(IdentityLookupResult {
                        koid: None,
                        used_index: true,
                        fell_back: false,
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

    /// Synchronize the erasure of a canonical memory object in that owner's active shadow
    /// generation using [`IdentityMutationContext::delete_with_expectation`]
    /// (`DeleteExpectation::Indexed`).
    ///
    /// Serialized under `self.pipe`. Only runs in `Shadow | Canary | Active` (skips
    /// `Off | Build | Dirty`). On any validation or write failure, marks only that
    /// owner's `mm/` row `Dirty` and returns the error.
    pub fn sync_memory_identity_erase(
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
        match ctx.delete_with_expectation(engine, &ko.koid, &DeleteExpectation::Indexed(expected)) {
            Ok(deleted) => {
                let mut batch = WriteBatch::default();
                ctx.finalize(&mut batch);
                if let Err(err) = engine.write_batch(&batch) {
                    let _ = self.mark_scope_dirty_locked(&scope, &err.to_string());
                    return Err(err);
                }
                Ok(deleted)
            }
            Err(err) => {
                let _ = self.mark_scope_dirty_locked(&scope, &err.to_string());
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
    fn shadow_meta_codec_roundtrips_and_rejects_corruption() {
        let meta = ShadowIndexMeta {
            generation: 7,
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
        bad_phase[9] = 99;
        assert!(decode_shadow_meta_value(&bad_phase).is_err());

        let mut bad_ver = enc;
        bad_ver[0] = 2;
        assert!(decode_shadow_meta_value(&bad_ver).is_err());

        // generation 0 with Shadow phase must be rejected.
        assert!(encode_shadow_meta_value(&ShadowIndexMeta {
            generation: 0,
            phase: IndexPhase::Shadow,
            key_version: 1,
            verified_at_head: 0,
            dirty_reason: None,
        })
        .is_err());

        // empty dirty_reason must be rejected.
        assert!(encode_shadow_meta_value(&ShadowIndexMeta {
            generation: 1,
            phase: IndexPhase::Dirty,
            key_version: 1,
            verified_at_head: 0,
            dirty_reason: Some(String::new()),
        })
        .is_err());

        // Multibyte UTF-8 truncation respects char boundaries and byte bound.
        let multibyte = "é".repeat(400); // 800 bytes
        let truncated = truncate_utf8_bytes(&multibyte, MAX_DIRTY_REASON_BYTES);
        assert!(truncated.len() <= MAX_DIRTY_REASON_BYTES);
        assert!(std::str::from_utf8(truncated.as_bytes()).is_ok());
    }

    #[test]
    fn p0_3c_build_parity_lookup_reopen_and_cross_tenant_isolation() {
        let (k, store) = test_kernel();
        let alice = test_subject("tenant-a", "alice");
        let bob = test_subject("tenant-b", "bob");

        let res = k
            .append_memory_evidence(
                alice.clone(),
                "batch-1",
                vec![
                    sample_record("src-1", "evt-1", "alpha observation"),
                    sample_record("src-1", "evt-2", "beta observation"),
                ],
            )
            .unwrap();
        assert_eq!(res.inserted, 2);
        k.append_memory_evidence(
            bob.clone(),
            "batch-b1",
            vec![sample_record("src-1", "evt-1", "bob private observation")],
        )
        .unwrap();

        let ev_key = digest(&serde_json::json!([1, "src-1", "evt-1"]));
        let pre = k
            .lookup_memory_identity_with_fallback(
                &alice,
                MemoryRecordClass::Evidence,
                &ev_key,
                TEST_KEY_VER,
                TEST_KEY,
            )
            .unwrap();
        assert!(pre.koid.is_some());
        assert!(!pre.used_index && pre.fell_back);

        let target_koid = pre.koid.unwrap();
        let proof_before = format!("{:?}", k.prove(&alice, &target_koid).unwrap());

        let meta_a = k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let meta_b = k
            .build_memory_identity_shadow(&bob, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        assert_eq!(meta_a.generation, 1);
        assert_eq!(meta_b.generation, 1);
        assert_eq!(meta_a.phase, IndexPhase::Shadow);
        assert_eq!(meta_b.phase, IndexPhase::Shadow);

        // Cold reopen of Kernel over the same backing engine preserves mm/ + mg/ + me/ + mb/ + mc/ + mr/.
        let reopened = Kernel::open(store, Arc::new(ManualClock::new(10_000)), 9).unwrap();

        let parity_a = reopened
            .verify_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let parity_b = reopened
            .verify_memory_identity_shadow(&bob, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        assert!(parity_a.is_clean(), "alice parity: {parity_a:?}");
        assert!(parity_b.is_clean(), "bob parity: {parity_b:?}");
        assert_eq!(parity_a.evidence.canonical_count, 2);
        assert_eq!(parity_a.receipts.canonical_count, 1);
        assert_eq!(parity_b.evidence.canonical_count, 1);
        assert_eq!(parity_b.receipts.canonical_count, 1);

        let post_a = reopened
            .lookup_memory_identity_with_fallback(
                &alice,
                MemoryRecordClass::Evidence,
                &ev_key,
                TEST_KEY_VER,
                TEST_KEY,
            )
            .unwrap();
        let post_b = reopened
            .lookup_memory_identity_with_fallback(
                &bob,
                MemoryRecordClass::Evidence,
                &ev_key,
                TEST_KEY_VER,
                TEST_KEY,
            )
            .unwrap();
        assert_eq!(post_a.koid, Some(target_koid));
        assert!(post_a.used_index && !post_a.fell_back);
        assert!(post_b.koid.is_some() && post_b.koid != Some(target_koid));
        assert!(post_b.used_index && !post_b.fell_back);

        let rotated = reopened
            .lookup_memory_identity_with_fallback(
                &alice,
                MemoryRecordClass::Evidence,
                &ev_key,
                TEST_KEY_VER + 1,
                TEST_KEY,
            )
            .unwrap();
        assert_eq!(rotated.koid, Some(target_koid));
        assert!(!rotated.used_index && rotated.fell_back);

        assert_eq!(
            format!("{:?}", reopened.prove(&alice, &target_koid).unwrap()),
            proof_before
        );
    }

    #[test]
    fn p0_3c_blocker1_corrupt_other_owner_reverse_does_not_break_verification() {
        let (k, _store) = test_kernel();
        let alice = test_subject("tenant-a", "alice");
        let bob = test_subject("tenant-b", "bob");
        k.append_memory_evidence(
            alice.clone(),
            "batch-iso-a",
            vec![sample_record("src-1", "evt-a", "alice record")],
        )
        .unwrap();
        k.append_memory_evidence(
            bob.clone(),
            "batch-iso-b",
            vec![sample_record("src-1", "evt-b", "bob record")],
        )
        .unwrap();
        k.build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let meta_b = k
            .build_memory_identity_shadow(&bob, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let ev_b = digest(&serde_json::json!([1, "src-1", "evt-b"]));
        let bob_koid = k
            .lookup_memory_identity_with_fallback(
                &bob,
                MemoryRecordClass::Evidence,
                &ev_b,
                TEST_KEY_VER,
                TEST_KEY,
            )
            .unwrap()
            .koid
            .unwrap();

        // Inject garbage into Bob's mr/ row at generation 1.
        let mut batch = WriteBatch::default();
        batch.puts.push((
            encode_reverse_key(meta_b.generation, &bob_koid),
            vec![0xde, 0xad],
        ));
        k.repo.engine().write_batch(&batch).unwrap();

        // Alice's verification MUST remain completely unaffected and clean!
        let parity_a = k
            .verify_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        assert!(
            parity_a.is_clean(),
            "alice parity broken by bob: {parity_a:?}"
        );
    }

    #[test]
    fn p0_3c_blocker2_reset_mm_does_not_reuse_generation_or_zero_capacity() {
        let (k, _store) = test_kernel();
        let alice = test_subject("tenant-a", "alice");
        k.append_memory_evidence(
            alice.clone(),
            "batch-gen",
            vec![sample_record("src-1", "evt-g", "gen record")],
        )
        .unwrap();
        let meta1 = k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        assert_eq!(meta1.generation, 1);

        // Simulate mm/ being deleted/reset while mg/ and gen-1 derived rows survive.
        let scope = OwnerScope::from_subject(&alice).derive_persisted(TEST_KEY_VER, TEST_KEY);
        let mut batch = WriteBatch::default();
        batch.dels.push(encode_shadow_meta_key(&scope));
        k.repo.engine().write_batch(&batch).unwrap();

        // Rebuild MUST advance to generation 2 (never reuse generation 1).
        let meta2 = k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        assert_eq!(meta2.generation, 2);
        let parity = k
            .verify_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        assert!(
            parity.is_clean(),
            "expected clean parity at gen 2: {parity:?}"
        );
        assert_eq!(parity.evidence.canonical_count, 1);
    }

    #[test]
    fn p0_3c_high6_multibyte_long_error_reason_still_marks_dirty() {
        let (k, _store) = test_kernel();
        let alice = test_subject("tenant-a", "alice");
        k.append_memory_evidence(
            alice.clone(),
            "batch-mb",
            vec![sample_record("src-1", "evt-m", "mb record")],
        )
        .unwrap();
        k.build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let huge_reason = "日本語エラー".repeat(120);
        let dirty = k
            .mark_memory_identity_dirty(&alice, TEST_KEY_VER, TEST_KEY, &huge_reason)
            .unwrap();
        assert_eq!(dirty.phase, IndexPhase::Dirty);
        assert!(dirty.dirty_reason.unwrap().len() <= MAX_DIRTY_REASON_BYTES);
    }

    #[test]
    fn p0_3c_med8_corrupt_mm_row_falls_back_cleanly_to_canonical() {
        let (k, _store) = test_kernel();
        let alice = test_subject("tenant-a", "alice");
        k.append_memory_evidence(
            alice.clone(),
            "batch-mm",
            vec![sample_record("src-1", "evt-mm", "mm record")],
        )
        .unwrap();
        k.build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .unwrap();
        let scope = OwnerScope::from_subject(&alice).derive_persisted(TEST_KEY_VER, TEST_KEY);
        let mut batch = WriteBatch::default();
        batch
            .puts
            .push((encode_shadow_meta_key(&scope), vec![0xff, 0xee]));
        k.repo.engine().write_batch(&batch).unwrap();

        let ev_key = digest(&serde_json::json!([1, "src-1", "evt-mm"]));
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
        let res_b = k
            .lookup_memory_identity_with_fallback(
                &bob,
                MemoryRecordClass::Evidence,
                &ev_key,
                TEST_KEY_VER,
                TEST_KEY,
            )
            .unwrap();
        assert!(res_b.used_index && !res_b.fell_back);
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

        // In Build phase, sync_memory_identity_erase returns Ok(false) without mutating state.
        let scope = OwnerScope::from_subject(&alice).derive_persisted(TEST_KEY_VER, TEST_KEY);
        write_shadow_meta(
            k.repo.engine(),
            &scope,
            &ShadowIndexMeta {
                generation: meta.generation,
                phase: IndexPhase::Build,
                key_version: TEST_KEY_VER,
                verified_at_head: 0,
                dirty_reason: None,
            },
        )
        .unwrap();
        assert!(!k
            .sync_memory_identity_erase(&ko, TEST_KEY_VER, TEST_KEY)
            .unwrap());

        // Restore Shadow phase, corrupt reverse charged_bytes by 1 byte.
        write_shadow_meta(k.repo.engine(), &scope, &meta).unwrap();
        let rev_key = encode_reverse_key(meta.generation, &koid);
        let mut rc =
            decode_reverse_value(&k.repo.engine().get(&rev_key).unwrap().unwrap()).unwrap();
        rc.charged_bytes += 1;
        let mut b = WriteBatch::default();
        b.puts.push((rev_key, encode_reverse_value(&rc)));
        k.repo.engine().write_batch(&b).unwrap();

        assert!(k
            .sync_memory_identity_erase(&ko, TEST_KEY_VER, TEST_KEY)
            .is_err());
        assert_eq!(
            k.memory_identity_shadow_meta(&alice, TEST_KEY_VER, TEST_KEY)
                .unwrap()
                .phase,
            IndexPhase::Dirty
        );
        let fallback = k
            .lookup_memory_identity_with_fallback(
                &alice,
                MemoryRecordClass::Evidence,
                &ev_key,
                TEST_KEY_VER,
                TEST_KEY,
            )
            .unwrap();
        assert_eq!(fallback.koid, Some(koid));
        assert!(fallback.fell_back);
        assert_eq!(codec::encode_ko(&ko).len() as u64, rc.charged_bytes - 1);
    }

    #[test]
    fn p0_3c_generation_overflow_fails_closed() {
        let (k, _store) = test_kernel();
        let alice = test_subject("tenant-a", "alice");
        let scope = OwnerScope::from_subject(&alice).derive_persisted(TEST_KEY_VER, TEST_KEY);
        let mut batch = WriteBatch::default();
        batch.puts.push((
            encode_shadow_gen_hw_key(&scope),
            encode_gen_hw_value(u64::MAX),
        ));
        k.repo.engine().write_batch(&batch).unwrap();
        assert!(k
            .build_memory_identity_shadow(&alice, TEST_KEY_VER, TEST_KEY)
            .is_err());
    }
}
