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
    decode_capacity_value, encode_capacity_key, encode_capacity_value, encode_identity_key,
    IndexPhase, MemoryRecordClass, OwnerCapacity, OwnerScope, PersistedOwnerScope,
};
use super::identity_ops::{decode_forward_value, identity_prefix_for, IdentityMutationContext};
use super::shadow::{
    canonical_contribution_for_ko_with_size, encode_shadow_meta_key, encode_shadow_meta_value,
    read_shadow_meta, stage_memory_identity_erase_with_ctx, truncate_utf8_bytes, ShadowIndexMeta,
    MAX_DIRTY_REASON_BYTES,
};
use super::*;
use crate::storage::store::WriteBatch;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

/// Immutable, kernel-owned scope-key configuration for owner-scoped memory identity indexes.
///
/// Never prints key material in `Debug`, never invents a fallback key, and rejects
/// `key_version == 0` or an all-zero key.
pub struct MemoryScopeKeyConfig {
    pub key_version: u32,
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

    /// Phases where an absent forward lookup *may* be authoritative — still requires valid
    /// metadata, both verified capacities, and a current projection fence.
    pub fn permits_authoritative_negative(self) -> bool {
        matches!(self, Self::Active)
    }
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
    pub(crate) fn resolve_memory_inventory_strategy(
        &self,
        subject: &Subject,
    ) -> KResult<MemoryInventoryStrategy> {
        let Some(cfg) = &self.memory_scope_key else {
            return Ok(MemoryInventoryStrategy::Canonical);
        };
        let scope = OwnerScope::from_subject(subject).derive_persisted(cfg.key_version, cfg.key());
        let engine = self.repo.engine();
        let meta = match read_shadow_meta(engine, &scope) {
            Ok(m) => m,
            Err(_) => {
                self.memory_identity_metrics
                    .fallback_count
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(MemoryInventoryStrategy::Canonical);
            }
        };
        if meta.generation == 0
            || meta.key_version != cfg.key_version
            || !meta.phase.permits_authoritative_negative()
            || meta.verified_at_head == 0
        {
            return Ok(MemoryInventoryStrategy::Canonical);
        }
        let ev_key = encode_capacity_key(meta.generation, &scope, MemoryRecordClass::Evidence);
        let rc_key = encode_capacity_key(meta.generation, &scope, MemoryRecordClass::Receipt);
        let (Some(ev_raw), Some(rc_raw)) = (engine.get(&ev_key)?, engine.get(&rc_key)?) else {
            return Ok(MemoryInventoryStrategy::Canonical);
        };
        let (Ok(ev_cap), Ok(rc_cap)) = (
            decode_capacity_value(&ev_raw),
            decode_capacity_value(&rc_raw),
        ) else {
            return Ok(MemoryInventoryStrategy::Canonical);
        };
        if !ev_cap.verified || !rc_cap.verified {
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
    /// Rejects `Dirty -> Active` / `Off -> Active` / `Build -> Active` and requires
    /// `verified_at_head > 0` plus both verified `mc/` capacity rows before entering
    /// `Canary` or `Active`.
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
            if current.verified_at_head == 0 {
                return Err(invalid(
                    "cannot promote unverified memory identity projection; run verification first",
                ));
            }
            for class in [MemoryRecordClass::Evidence, MemoryRecordClass::Receipt] {
                let cap_key = encode_capacity_key(current.generation, &scope, class);
                let raw = engine
                    .get(&cap_key)?
                    .ok_or_else(|| invalid("missing capacity record for promotion"))?;
                let cap = decode_capacity_value(&raw)?;
                if !cap.verified {
                    return Err(invalid(
                        "capacity record is not verified; cannot promote projection",
                    ));
                }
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
        batch.puts.push((
            encode_shadow_meta_key(&scope),
            encode_shadow_meta_value(&promoted)?,
        ));
        engine.write_batch(&batch)?;
        Ok(promoted)
    }

    /// Validate a captured [`MemoryProjectionFence`] under `self.pipe`.
    pub(crate) fn check_projection_fence(&self, fence: &MemoryProjectionFence) -> KResult<()> {
        let current = read_shadow_meta(self.repo.engine(), &fence.scope)?;
        validate_projection_fence(&current, fence)
    }

    /// Direct point lookup through an `Active` verified forward index (`me/` or `mb/`).
    /// Increments `indexed_probes`. Returns `Ok(Some(ko))` only after validating the
    /// canonical head, writer marker, owner/tenant, and BOTH fresh + cached ACLs.
    /// Returns `Ok(None)` when the identity is absent (authoritative only when guarded by
    /// the caller's [`MemoryProjectionFence`]).
    pub(crate) fn indexed_point_lookup_ko(
        &self,
        subject: &Subject,
        fence: &MemoryProjectionFence,
        class: MemoryRecordClass,
        identity: &str,
    ) -> KResult<Option<KnowledgeObject>> {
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
            return Ok(None);
        };
        let fwd = decode_forward_value(&raw)?;
        let Some(ko) = self.head_object(&fwd.koid)? else {
            return Err(KError::InvalidObject(
                "memory identity index points to missing canonical object".into(),
            ));
        };
        let expected_type = match class {
            MemoryRecordClass::Evidence => MEMORY_EVIDENCE_TYPE,
            MemoryRecordClass::Receipt => MEMORY_BATCH_TYPE,
        };
        if ko.metadata.type_name != expected_type
            || ko.metadata.tenant != subject.tenant
            || ko.security.owner != subject.name
            || ko.version != fwd.version
            || !self.memory_writer_recorded(&fwd.koid)?
            || text_value(&ko.extensions, KEY) != Some(identity)
        {
            return Err(KError::InvalidObject(
                "memory identity index disagrees with canonical head".into(),
            ));
        }
        let fresh = AuthManager::load(&self.repo)?;
        fresh.authorize(subject, &ko, Action::Read)?;
        self.auth
            .read()
            .unwrap()
            .authorize(subject, &ko, Action::Read)?;
        Ok(Some(ko))
    }

    /// Stage derived `me/`/`mb/`/`mr/`/`mc/` + bumped `mm/` revision into the SAME
    /// `WriteBatch` as a `Writer::MemoryEvidence` canonical commit (called under `self.pipe`).
    /// Reuses each object's already-encoded canonical payload length (zero redundant encoding).
    /// Returns the number of `Dirty` transitions staged so the caller records
    /// `DirtyPublication` telemetry strictly after `write_batch` completes.
    pub(crate) fn stage_memory_identity_commit_locked(
        &self,
        batch: &mut WriteBatch,
        committed: &[(KnowledgeObject, u64)],
        final_seq: u64,
    ) -> KResult<usize> {
        let Some(cfg) = &self.memory_scope_key else {
            return Ok(0);
        };
        if committed.is_empty() {
            return Ok(0);
        }
        let engine = self.repo.engine();
        // Group by owner scope (a single append batch normally has one owner).
        let mut by_scope: std::collections::BTreeMap<
            (u32, [u8; 32]),
            Vec<&(KnowledgeObject, u64)>,
        > = std::collections::BTreeMap::new();
        for item in committed {
            let scope = OwnerScope {
                tenant: item.0.metadata.tenant.clone(),
                owner: item.0.security.owner.clone(),
            }
            .derive_persisted(cfg.key_version, cfg.key());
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
            // read_shadow_meta returns Ok(default) when mm/ is absent; Err is a real
            // store/codec/key-version error — fail closed so Active cannot drift silently.
            let meta = read_shadow_meta(engine, &scope)?;
            if meta.generation == 0
                || meta.key_version != cfg.key_version
                || !meta.phase.maintains_identity_index()
            {
                continue;
            }
            let stage_res: KResult<(WriteBatch, ShadowIndexMeta)> = (|| {
                let mut ctx = IdentityMutationContext::new(meta.generation);
                for (ko, payload_len) in &items {
                    let rc = canonical_contribution_for_ko_with_size(
                        ko,
                        *payload_len,
                        cfg.key_version,
                        cfg.key(),
                    )?;
                    ctx.put(engine, &ko.koid, rc)?;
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
                // Preserve verified flag on updated mc/ rows only if the previous projection was
                // already verified and we are executing atomically under self.pipe.
                if verified_at_head > 0 {
                    for class in [MemoryRecordClass::Evidence, MemoryRecordClass::Receipt] {
                        let cap_key = encode_capacity_key(meta.generation, &scope, class);
                        if let Some((_, val)) = local.puts.iter_mut().find(|(k, _)| *k == cap_key) {
                            let mut cap = decode_capacity_value(val)?;
                            cap.verified = true;
                            *val = encode_capacity_value(&cap);
                        }
                    }
                }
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
                Ok((local, next_meta))
            })();
            match stage_res {
                Ok((local, _)) => {
                    batch.puts.extend(local.puts);
                    batch.dels.extend(local.dels);
                }
                Err(err) => {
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
    ) -> KResult<bool> {
        let Some(cfg) = &self.memory_scope_key else {
            return Ok(false);
        };
        if head.metadata.type_name != MEMORY_EVIDENCE_TYPE {
            return Ok(false);
        }
        let scope = OwnerScope {
            tenant: head.metadata.tenant.clone(),
            owner: head.security.owner.clone(),
        }
        .derive_persisted(cfg.key_version, cfg.key());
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
    /// on a memory evidence object (called under `self.pipe`). If derived state is
    /// inconsistent, marks `mm/` `Dirty` in the same batch so legal erasure still succeeds.
    /// Returns `true` if a `Dirty` transition was staged (caller records telemetry after `write_batch`).
    pub(crate) fn stage_memory_identity_erase_locked(
        &self,
        batch: &mut WriteBatch,
        head: &KnowledgeObject,
        final_seq: u64,
    ) -> KResult<bool> {
        let Some(cfg) = &self.memory_scope_key else {
            return Ok(false);
        };
        if head.metadata.type_name != MEMORY_EVIDENCE_TYPE {
            return Ok(false);
        }
        let engine = self.repo.engine();
        let scope = OwnerScope {
            tenant: head.metadata.tenant.clone(),
            owner: head.security.owner.clone(),
        }
        .derive_persisted(cfg.key_version, cfg.key());
        let meta = match read_shadow_meta(engine, &scope) {
            Ok(m) => m,
            Err(_) => {
                // Legal erasure must not be blocked; record the metadata read failure.
                self.memory_identity_metrics
                    .record_dirty(DirtyPublication::Failed);
                return Ok(false);
            }
        };
        if meta.generation == 0
            || meta.key_version != cfg.key_version
            || !meta.phase.maintains_identity_index()
        {
            return Ok(false);
        }
        let mut ctx = IdentityMutationContext::new(meta.generation);
        match stage_memory_identity_erase_with_ctx(
            engine,
            &mut ctx,
            head,
            cfg.key_version,
            cfg.key(),
        ) {
            Ok(_) => {
                ctx.finalize(batch);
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
                    dirty_reason: None,
                };
                batch.puts.push((
                    encode_shadow_meta_key(&scope),
                    encode_shadow_meta_value(&next_meta)?,
                ));
                Ok(false)
            }
            Err(err) => {
                stage_identity_dirty_locked(batch, &scope, &meta, &err.to_string())?;
                Ok(true)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EvidenceMethod, ForgetMode, MemoryEngine};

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
        let a = alice();
        let op = operation(rec("s1", "cap1", "x").request(&a, "k1".into(), "d1".into()));
        let req_len = request_bytes(&op.request) as u64;

        let at_limit = OwnerCapacity {
            count: MAX_RECORDS as u64 - 1,
            encoded_bytes: MAX_SCAN_BYTES as u64 - req_len,
            verified: true,
            revision: 0,
        };
        assert!(check_indexed_capacity(&at_limit, std::slice::from_ref(&op)).is_ok());

        let over_count = OwnerCapacity {
            count: MAX_RECORDS as u64,
            encoded_bytes: 0,
            verified: true,
            revision: 0,
        };
        assert!(check_indexed_capacity(&over_count, std::slice::from_ref(&op)).is_err());

        let over_bytes = OwnerCapacity {
            count: 0,
            encoded_bytes: MAX_SCAN_BYTES as u64 - req_len + 1,
            verified: true,
            revision: 0,
        };
        assert!(check_indexed_capacity(&over_bytes, std::slice::from_ref(&op)).is_err());
    }
}
