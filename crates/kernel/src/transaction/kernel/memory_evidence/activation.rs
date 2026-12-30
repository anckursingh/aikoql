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
    decode_capacity_value, encode_capacity_key, IndexPhase, MemoryRecordClass, OwnerCapacity,
    OwnerScope, PersistedOwnerScope,
};
use super::shadow::{
    encode_shadow_meta_key, encode_shadow_meta_value, read_shadow_meta, truncate_utf8_bytes,
    ShadowIndexMeta, MAX_DIRTY_REASON_BYTES,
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

    /// RED test: Once live activation is wired into `append_memory_evidence`, an Active
    /// owner appending new events MUST perform ZERO full canonical owner inventory scans.
    #[test]
    #[ignore = "RED: live activation wiring into append_memory_evidence pending GREEN commit"]
    fn red_active_index_new_event_performs_zero_canonical_scans() {
        let (k, _) = kernel_with_key();
        let a = alice();
        k.append_memory_evidence(a.clone(), "seed", vec![rec("s1", "e1", "seed")])
            .unwrap();
        let _built = k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        k.promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();

        let before = k.memory_identity_metrics().canonical_scans;
        k.append_memory_evidence(a.clone(), "new-1", vec![rec("s1", "e2", "brand new")])
            .unwrap();
        let after = k.memory_identity_metrics().canonical_scans;
        assert_eq!(
            after - before,
            0,
            "Active append must perform zero full canonical inventory scans"
        );
        assert!(k
            .verify_memory_identity_shadow(&a, 1, &KEY_V1)
            .unwrap()
            .is_clean());
    }

    /// RED test: Append -> Tombstone -> Erase MUST leave Active projection invalidated
    /// on Tombstone (preserving canonical semantics) and clean/absent after Erase.
    #[test]
    #[ignore = "RED: live activation wiring into forget_locked Tombstone/Erase pending GREEN commit"]
    fn red_append_tombstone_erase_maintains_projection_safety() {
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
}
